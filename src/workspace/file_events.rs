//! Filesystem notifications carry a bounded coalesced batch of changed file and
//! directory paths; updates are applied strictly to the reported paths and local
//! subtrees through the usual typed workspace update path without full rescans.
use super::{Workspace, discovery};
use crate::index::DiskStamp;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const RECURSIVE_ROOTS: bool = cfg!(any(windows, target_os = "macos"));
/// Maximum deduplicated event paths retained in one debounced watch batch.
/// Excess paths beyond this cap are dropped with a warning rather than
/// triggering a full-workspace scan.
pub(super) const MAX_PENDING_WATCH_PATHS: usize = 1024;
/// Short retention window for suppressing watcher echoes caused by editor saves.
const RECENT_EDITOR_SAVE_TTL: Duration = Duration::from_secs(2);
/// Maximum number of recent editor saves tracked for echo suppression.
const MAX_RECENT_EDITOR_SAVES: usize = 128;

/// Coalesced paths drained from the native watcher after debounce settles.
#[derive(Debug, Default)]
pub(crate) struct WatchBatch {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) overflowed: bool,
}

impl WatchBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty() && !self.overflowed
    }
}

#[derive(Default)]
struct PendingWatchEvents {
    paths: Vec<PathBuf>,
    overflowed: bool,
}

impl PendingWatchEvents {
    fn push_path(&mut self, path: PathBuf) {
        if self.paths.contains(&path) {
            return;
        }
        if self.paths.len() >= MAX_PENDING_WATCH_PATHS {
            self.overflowed = true;
            return;
        }
        self.paths.push(path);
    }

    fn take(&mut self) -> WatchBatch {
        let paths = std::mem::take(&mut self.paths);
        let overflowed = std::mem::replace(&mut self.overflowed, false);
        WatchBatch { paths, overflowed }
    }
}

struct RecentEditorSave {
    path: PathBuf,
    stamp: DiskStamp,
    recorded_at: Instant,
}

/// Bounded cache of recently saved editor files so OS watcher echoes with the
/// same disk identity do not trigger redundant reconciliation, while external
/// post-save edits (e.g. `gofmt`) still go through because their stamp differs.
#[derive(Default)]
pub(super) struct RecentEditorSaves {
    entries: Vec<RecentEditorSave>,
}

impl RecentEditorSaves {
    pub(super) fn record(&mut self, path: PathBuf, stamp: DiskStamp) {
        if stamp.modified.is_none() {
            return;
        }
        let now = Instant::now();
        self.prune_expired(now);
        self.entries.retain(|entry| entry.path != path);
        self.entries.push(RecentEditorSave {
            path,
            stamp,
            recorded_at: now,
        });
        if self.entries.len() > MAX_RECENT_EDITOR_SAVES {
            self.entries.remove(0);
        }
    }

    pub(super) fn is_echo(&mut self, path: &Path, current: DiskStamp) -> bool {
        if current.modified.is_none() {
            return false;
        }
        let now = Instant::now();
        self.prune_expired(now);
        self.entries
            .iter()
            .any(|entry| entry.path == path && entry.stamp == current)
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|entry| {
            now.saturating_duration_since(entry.recorded_at) <= RECENT_EDITOR_SAVE_TTL
        });
    }
}

pub(super) fn is_watched_source_or_manifest(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "go")
        || path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "go.mod" || name == "go.work")
}

/// Map a path reported by the OS watcher back into the workspace root spelling
/// (needed on macOS where FSEvents reports `/private/var` for `/var`).
fn map_watched_path(roots: &[(PathBuf, PathBuf)], path: &Path) -> Option<PathBuf> {
    roots.iter().find_map(|(callback_root, workspace_root)| {
        path.strip_prefix(callback_root).ok().map(|relative| {
            if callback_root == workspace_root {
                path.to_path_buf()
            } else {
                workspace_root.join(relative)
            }
        })
    })
}

fn is_structural_directory_event(kind: &EventKind) -> bool {
    match kind {
        EventKind::Create(_)
        | EventKind::Remove(_)
        | EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Any
        | EventKind::Other => true,
        // On macOS FSEvents, directory-level Modify events can coalesce child
        // changes; on Windows/Linux, child file writes also emit Modify on the
        // existing parent directory alongside the child file event itself.
        EventKind::Modify(_) => cfg!(target_os = "macos"),
        EventKind::Access(_) => false,
    }
}

#[derive(Default)]
pub(super) struct WatchExcludes(pub Option<regex::RegexSet>);

impl WatchExcludes {
    /// Match directory prefixes relative to the first covering workspace root.
    /// Roots themselves remain watched; filenames are never tested as directories.
    pub(super) fn matches(&self, roots: &[PathBuf], path: &Path, directory: bool) -> bool {
        let Some(directory) = (if directory { Some(path) } else { path.parent() }) else {
            return false;
        };
        let Some(relative) = roots
            .iter()
            .find_map(|root| directory.strip_prefix(root).ok())
        else {
            return false;
        };
        let mut prefix = String::new();
        for component in relative.components() {
            if discovery::ignored_directory(component.as_os_str()) {
                return true;
            }
            if self.0.is_some() {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(&component.as_os_str().to_string_lossy());
                if self
                    .0
                    .as_ref()
                    .is_some_and(|patterns| patterns.is_match(&prefix))
                {
                    return true;
                }
            }
        }
        false
    }
}

pub(super) struct WatchLimits {
    pub roots: usize,
    pub directories: usize,
    pub entries: usize,
}

impl Default for WatchLimits {
    fn default() -> Self {
        Self {
            roots: 128,
            directories: 4096,
            entries: 20000,
        }
    }
}

pub(super) struct FileWatch {
    _watcher: Option<RecommendedWatcher>,
    roots: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    pending: Arc<Mutex<PendingWatchEvents>>,
    healthy: Arc<AtomicBool>,
}

impl Workspace {
    pub(crate) fn file_watch_enabled(&self) -> bool {
        self.file_watch_enabled
    }

    pub(crate) fn file_watch_signal(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.watch_signal)
    }

    pub(super) fn file_watch_excluded(&self, path: &Path, directory: bool) -> bool {
        self.file_watch_excludes
            .matches(&self.roots, path, directory)
    }
    pub(crate) fn file_watch_active(&self) -> bool {
        self.file_watch
            .as_ref()
            .is_some_and(|watch| watch.healthy.load(Ordering::Relaxed))
    }

    pub(crate) fn take_file_changes(&self) -> WatchBatch {
        self.file_watch
            .as_ref()
            .and_then(|watch| watch.pending.lock().ok().map(|mut pending| pending.take()))
            .unwrap_or_default()
    }

    /// Refresh roots after module/folder changes. On platforms with per-directory
    /// watches, also discover newly created directories after reconciliation.
    pub(crate) fn refresh_file_watch(&mut self, reconcile: bool) {
        if !self.file_watch_enabled {
            self.file_watch = None;
            return;
        }
        if let Some(watch) = &self.file_watch
            && watch.roots == self.roots
            && (!self.file_watch_active() || RECURSIVE_ROOTS || !reconcile)
        {
            return;
        }
        let paths = self.file_watch_paths();
        if self.file_watch_active()
            && let (Some(watch), Ok(paths)) = (&self.file_watch, &paths)
            && watch.roots == self.roots
            && watch.paths == *paths
        {
            return;
        }
        let pending = Arc::new(Mutex::new(PendingWatchEvents::default()));
        let healthy = Arc::new(AtomicBool::new(false));
        let callback_pending = Arc::clone(&pending);
        let callback_healthy = Arc::clone(&healthy);
        let signal = Arc::clone(&self.watch_signal);
        let excludes = Arc::clone(&self.file_watch_excludes);
        let roots = self.roots.clone();
        // FSEvents resolves watched paths (notably /var -> /private/var).
        let callback_roots: Vec<(PathBuf, PathBuf)> = roots
            .iter()
            .map(|root| {
                #[cfg(target_os = "macos")]
                let observed = root.canonicalize().unwrap_or_else(|_| root.clone());
                #[cfg(not(target_os = "macos"))]
                let observed = root.clone();
                (observed, root.clone())
            })
            .collect();
        let exclude_roots = roots.clone();
        let result = paths.and_then(|paths| {
            let mut watcher = RecommendedWatcher::new(
                move |result: notify::Result<notify::Event>| match result {
                    Ok(event) => {
                        if event.need_rescan() {
                            eprintln!(
                                "file watching: kernel event queue overflow; skipping full rescan"
                            );
                        }
                        if matches!(event.kind, EventKind::Access(_)) || event.paths.is_empty() {
                            return;
                        }
                        let explicit_folder = matches!(
                            event.kind,
                            EventKind::Create(CreateKind::Folder)
                                | EventKind::Remove(RemoveKind::Folder)
                        );
                        let may_be_removed_dir = matches!(
                            event.kind,
                            EventKind::Remove(_)
                                | EventKind::Modify(ModifyKind::Name(_))
                                | EventKind::Any
                        );
                        let mut woke = false;
                        if let Ok(mut pending) = callback_pending.lock() {
                            for raw_path in &event.paths {
                                let Some(ws_path) = map_watched_path(&callback_roots, raw_path)
                                else {
                                    continue;
                                };
                                let is_existing_dir = raw_path.is_dir();
                                let directory = explicit_folder || is_existing_dir;
                                if excludes.matches(&exclude_roots, &ws_path, directory) {
                                    continue;
                                }
                                if directory {
                                    if explicit_folder || is_structural_directory_event(&event.kind)
                                    {
                                        pending.push_path(ws_path);
                                        woke = true;
                                    }
                                    continue;
                                }
                                if is_watched_source_or_manifest(&ws_path) {
                                    pending.push_path(ws_path);
                                    woke = true;
                                } else if may_be_removed_dir && !raw_path.exists() {
                                    // A removed/renamed non-Go path could be either a deleted
                                    // directory or an atomic-save temp file. Forward it so the
                                    // workspace can check in O(log N) whether it owns tracked
                                    // descendants.
                                    pending.push_path(ws_path);
                                    woke = true;
                                }
                            }
                        }
                        if woke {
                            signal.notify_one();
                        }
                    }
                    Err(error) => {
                        if callback_healthy.swap(false, Ordering::Relaxed) {
                            eprintln!("file watching failed; disk polling is disabled: {error}");
                        }
                    }
                },
                notify::Config::default().with_follow_symlinks(false),
            )
            .map_err(|error| error.to_string())?;
            let mode = if RECURSIVE_ROOTS {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            // Set before registration so an asynchronous error cannot be lost.
            healthy.store(true, Ordering::Relaxed);
            for path in &paths {
                watcher
                    .watch(path, mode)
                    .map_err(|error| error.to_string())?;
            }
            Ok((watcher, paths))
        });
        let (watcher, paths) = match result {
            Ok((watcher, paths)) => (Some(watcher), paths),
            Err(error) => {
                healthy.store(false, Ordering::Relaxed);
                eprintln!("file watching unavailable; disk polling is disabled: {error}");
                (None, Vec::new())
            }
        };
        self.file_watch = Some(FileWatch {
            _watcher: watcher,
            roots,
            paths,
            pending,
            healthy,
        });
    }

    fn file_watch_paths(&self) -> Result<Vec<PathBuf>, String> {
        // Module planning sorts roots. A recursive ancestor also covers nested
        // module roots; avoid duplicate watches and duplicate discovery budgets.
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in &self.roots {
            if self.file_watch_excluded(root, true) {
                continue;
            }
            if roots.last().is_some_and(|parent| root.starts_with(parent)) {
                continue;
            }
            let limit = self.file_watch_limits.roots;
            if limit != 0 && roots.len() >= limit {
                return Err(format!(
                    "fileWatchMaxRoots={limit} exceeded; increase it or use 0 for unlimited"
                ));
            }
            roots.push(root.clone());
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            Ok(roots)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let mut paths = Vec::new();
            let mut entries = 0usize;
            for root in &roots {
                for entry in walkdir::WalkDir::new(root)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|entry| {
                        entry.depth() == 0
                            || !entry.file_type().is_dir()
                            || !self.file_watch_excluded(entry.path(), true)
                    })
                {
                    let entry = entry.map_err(|error| error.to_string())?;
                    let limit = self.file_watch_limits.entries;
                    if limit != 0 && entries >= limit {
                        return Err(format!(
                            "fileWatchMaxEntries={limit} exceeded; increase it or use 0 for unlimited"
                        ));
                    }
                    entries = entries.saturating_add(1);
                    if entry.file_type().is_dir() {
                        let limit = self.file_watch_limits.directories;
                        if limit != 0 && paths.len() >= limit {
                            return Err(format!(
                                "fileWatchMaxDirectories={limit} exceeded; increase it or use 0 for unlimited"
                            ));
                        }
                        paths.push(entry.into_path());
                    }
                }
            }
            paths.sort();
            paths.dedup();
            Ok(paths)
        }
    }
}
