//! Targeted disk reconciliation triggered by filesystem notifications.
//!
//! The LSP client may not send `didChangeWatchedFiles` (some agent harnesses and
//! clients never register for it). Reconciliation checks only the paths reported
//! by the OS watcher—and, for structural directory events, only the affected
//! directory subtree or its tracked descendants—without ever falling back to a
//! full-workspace walk. Open buffers are only reloaded from disk while they are
//! clean (no editor `didChange` since the last sync), so unsaved editor edits
//! stay authoritative.

use super::file_events::{MAX_PENDING_WATCH_PATHS, WatchBatch};
use super::{Workspace, discovery};
use crate::index::DiskStamp;
use std::collections::HashSet;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Paths reported by one reconciliation; the backend applies them as one bounded batch.
pub(super) const MAX_DISK_CHANGES: usize = 4096;
/// Entries visited across local directory subtree scans within one watch batch.
const MAX_LOCAL_DIR_ENTRIES: usize = 4096;
/// Recently checked non-indexable files remembered between reconciliations.
const MAX_UNINDEXED_STAMPS: usize = 2048;

fn is_manifest_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "go.mod" || name == "go.work")
}

impl Workspace {
    /// Reconcile a drained native file-watch batch without walking the whole
    /// workspace. File paths are checked directly (suppressing recent editor
    /// save echoes); directory creation/rename/removal events inspect only the
    /// affected subtree or tracked descendants.
    ///
    /// Returns `(changed_paths, needs_watch_refresh)`.
    pub(crate) fn reconcile_watch_batch(&mut self, batch: WatchBatch) -> (Vec<PathBuf>, bool) {
        if batch.overflowed {
            eprintln!(
                "file watching: event batch exceeded {MAX_PENDING_WATCH_PATHS} paths; \
                 dropping excess events"
            );
        }
        if batch.paths.is_empty() {
            return (Vec::new(), false);
        }
        let scan_started = std::time::Instant::now();
        let mut changed: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut suppressed_echoes = 0usize;
        let mut needs_watch_refresh = false;
        let mut local_walked = 0usize;

        for path in batch.paths {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if path.is_dir() {
                if self.file_watch_excluded(&path, true)
                    || self.in_ignored_directory(&path)
                    || self.in_unselected_nested_module(&path, false)
                {
                    continue;
                }
                needs_watch_refresh = true;
                self.reconcile_directory(
                    &path,
                    &mut changed,
                    &mut seen,
                    &mut suppressed_echoes,
                    &mut local_walked,
                );
                continue;
            }
            if self.file_watch_excluded(&path, false) {
                continue;
            }
            let is_manifest = is_manifest_path(&path);
            let is_go = path.extension().is_some_and(|ext| ext == "go");
            if !is_manifest && !is_go {
                if self.reconcile_removed_subtree(&path, &mut changed, &mut seen) {
                    needs_watch_refresh = true;
                }
                continue;
            }
            let current_stamp = DiskStamp::of(&path);
            if current_stamp.is_none()
                && self.reconcile_removed_subtree(&path, &mut changed, &mut seen)
            {
                needs_watch_refresh = true;
            }
            self.reconcile_file_path(
                path,
                current_stamp,
                is_manifest,
                &mut changed,
                &mut seen,
                &mut suppressed_echoes,
            );
        }

        if self.trace.edits {
            if !changed.is_empty() {
                eprintln!(
                    "disk reconciliation (targeted): {} changed path(s) in {} ms, first {:?}",
                    changed.len(),
                    scan_started.elapsed().as_millis(),
                    changed.iter().take(5).collect::<Vec<_>>()
                );
            } else if suppressed_echoes > 0 {
                eprintln!(
                    "disk reconciliation (targeted): suppressed {suppressed_echoes} editor save echo(es)"
                );
            }
        }
        (changed, needs_watch_refresh)
    }

    fn reconcile_file_path(
        &mut self,
        path: PathBuf,
        current_stamp: Option<DiskStamp>,
        is_manifest: bool,
        changed: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
        suppressed_echoes: &mut usize,
    ) {
        if changed.len() >= MAX_DISK_CHANGES || seen.contains(&path) {
            return;
        }
        if let Some(stamp) = current_stamp
            && self.recent_editor_saves.is_echo(&path, stamp)
        {
            *suppressed_echoes += 1;
            return;
        }

        if is_manifest {
            if self.in_watched_manifest_scope(&path)
                && self.manifest_stamps.get(&path).copied() != current_stamp
                && seen.insert(path.clone())
            {
                changed.push(path);
            }
            return;
        }

        // Clean open buffers reload from disk when their disk identity moves.
        // Dirty buffers remain editor-owned.
        if let Some(state) = self.open_state.get(&path)
            && !state.dirty
            && let Some(stamp) = current_stamp
            && Some(stamp) != state.stamp
            && let Some(source) = Self::read_source(&path)
        {
            self.open.insert(path.clone(), source);
            if let Some(state) = self.open_state.get_mut(&path) {
                state.stamp = Some(stamp);
                state.external_reload = true;
            }
            if seen.insert(path.clone()) {
                changed.push(path.clone());
            }
        }

        if let Some(stub) = self.files.get(&path) {
            if self.disk_change_scope(&path)
                && current_stamp != stub.stamp
                && seen.insert(path.clone())
            {
                changed.push(path);
            }
        } else if let Some(stamp) = current_stamp
            && self.discoverable(&path)
            && !self.in_unselected_nested_module(&path, false)
        {
            if self.unindexed_stamps.get(&path) == Some(&stamp) {
                return;
            }
            if self.indexed_file(&path).is_some() {
                if seen.insert(path.clone()) {
                    changed.push(path);
                }
            } else {
                if self.unindexed_stamps.len() >= MAX_UNINDEXED_STAMPS {
                    self.unindexed_stamps.clear();
                }
                self.unindexed_stamps.insert(path, stamp);
            }
        }
    }

    /// Reconcile a single reported directory subtree (e.g. newly created or
    /// renamed-in directory) within `MAX_LOCAL_DIR_ENTRIES`, without walking
    /// unrelated workspace roots.
    fn reconcile_directory(
        &mut self,
        dir: &Path,
        changed: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
        suppressed_echoes: &mut usize,
        local_walked: &mut usize,
    ) {
        let mut visited: HashSet<PathBuf> = HashSet::new();
        let nested_manifests = std::cell::RefCell::new(Vec::new());
        let mut found_files: Vec<(PathBuf, Option<DiskStamp>, bool)> = Vec::new();
        for entry in WalkDir::new(dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() {
                    return true;
                }
                if discovery::ignored_directory(entry.file_name())
                    || self.file_watch_excluded(entry.path(), true)
                {
                    return false;
                }
                let manifest = entry.path().join("go.mod");
                if !self.modules.contains_key(entry.path()) && manifest.is_file() {
                    nested_manifests.borrow_mut().push(manifest);
                    return false;
                }
                true
            })
            .filter_map(Result::ok)
        {
            *local_walked += 1;
            if *local_walked > MAX_LOCAL_DIR_ENTRIES || changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let is_manifest = is_manifest_path(path);
            let is_go = path.extension().is_some_and(|ext| ext == "go");
            if !is_manifest && !is_go {
                continue;
            }
            let stamp = entry
                .metadata()
                .ok()
                .map(|meta| DiskStamp::from_metadata(&meta));
            let owned = path.to_path_buf();
            visited.insert(owned.clone());
            found_files.push((owned, stamp, is_manifest));
        }

        for manifest in nested_manifests.into_inner() {
            let stamp = DiskStamp::of(&manifest);
            visited.insert(manifest.clone());
            found_files.push((manifest, stamp, true));
        }

        for (path, stamp, is_manifest) in found_files {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            self.reconcile_file_path(path, stamp, is_manifest, changed, seen, suppressed_echoes);
        }

        // Check tracked descendants under `dir` absent from the local walk
        // (for example files deleted inside a coalesced directory event).
        let missing_indexed: Vec<PathBuf> = self
            .files
            .range::<Path, _>((Bound::Included(dir), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(dir))
            .filter(|(path, stub)| {
                path.as_path() != dir
                    && !visited.contains(path.as_path())
                    && self.disk_change_scope(path)
                    && DiskStamp::of(path) != stub.stamp
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in missing_indexed {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if seen.insert(path.clone()) {
                changed.push(path);
            }
        }
        let missing_manifests: Vec<PathBuf> = self
            .manifest_stamps
            .keys()
            .filter(|path| {
                path.as_path() != dir
                    && path.starts_with(dir)
                    && !visited.contains(path.as_path())
                    && DiskStamp::of(path).is_none()
            })
            .cloned()
            .collect();
        for path in missing_manifests {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if seen.insert(path.clone()) {
                changed.push(path);
            }
        }
    }

    /// Reconcile tracked descendants of a removed or renamed-out directory in
    /// O(log N + K) without walking the workspace. Returns `true` when `dir`
    /// owned at least one tracked descendant.
    fn reconcile_removed_subtree(
        &mut self,
        dir: &Path,
        changed: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
    ) -> bool {
        let mut had_descendants = false;

        let indexed: Vec<PathBuf> = self
            .files
            .range::<Path, _>((Bound::Included(dir), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(dir))
            .filter(|(path, _)| path.as_path() != dir)
            .inspect(|_| had_descendants = true)
            .filter(|(path, stub)| {
                self.disk_change_scope(path) && DiskStamp::of(path) != stub.stamp
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in indexed {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if seen.insert(path.clone()) {
                changed.push(path);
            }
        }

        let manifests: Vec<PathBuf> = self
            .manifest_stamps
            .keys()
            .filter(|path| path.as_path() != dir && path.starts_with(dir))
            .inspect(|_| had_descendants = true)
            .filter(|path| DiskStamp::of(path).is_none())
            .cloned()
            .collect();
        for path in manifests {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if seen.insert(path.clone()) {
                changed.push(path);
            }
        }

        let mut reload: Vec<(PathBuf, DiskStamp)> = Vec::new();
        for (file, state) in &self.open_state {
            if file.as_path() == dir || !file.starts_with(dir) {
                continue;
            }
            had_descendants = true;
            if state.dirty || self.file_watch_excluded(file, false) {
                continue;
            }
            if let Some(stamp) = DiskStamp::of(file)
                && Some(stamp) != state.stamp
            {
                reload.push((file.clone(), stamp));
            }
        }
        for (file, stamp) in reload {
            if changed.len() >= MAX_DISK_CHANGES {
                break;
            }
            if let Some(source) = Self::read_source(&file) {
                self.open.insert(file.clone(), source);
                if let Some(state) = self.open_state.get_mut(&file) {
                    state.stamp = Some(stamp);
                    state.external_reload = true;
                }
                if seen.insert(file.clone()) {
                    changed.push(file);
                }
            }
        }

        had_descendants
    }

    fn in_ignored_directory(&self, dir: &Path) -> bool {
        self.roots.iter().any(|root| {
            dir.strip_prefix(root).ok().is_some_and(|relative| {
                relative
                    .components()
                    .any(|part| discovery::ignored_directory(part.as_os_str()))
            })
        })
    }

    fn in_watched_manifest_scope(&self, path: &Path) -> bool {
        if self.manifest_stamps.contains_key(path) {
            return true;
        }
        self.roots.iter().any(|root| {
            path.strip_prefix(root).ok().is_some_and(|relative| {
                relative.parent().is_none_or(|parent| {
                    parent
                        .components()
                        .all(|part| !discovery::ignored_directory(part.as_os_str()))
                })
            })
        }) && !self.in_unselected_nested_module(path, true)
    }

    /// Mirrors discovery rules: directories under a nested unselected `go.mod`
    /// are not traversed. When `allow_module_root_manifest` is true, the nested
    /// module's own `go.mod` itself stays eligible.
    fn in_unselected_nested_module(&self, file: &Path, allow_module_root_manifest: bool) -> bool {
        let Some(root) = self.roots.iter().find(|root| file.starts_with(root)) else {
            return false;
        };
        let mut dir = if file.is_dir() {
            Some(file)
        } else {
            file.parent()
        };
        if allow_module_root_manifest {
            dir = dir.and_then(Path::parent);
        }
        while let Some(current) = dir {
            if current == root || !current.starts_with(root) {
                break;
            }
            if !self.modules.contains_key(current) && current.join("go.mod").is_file() {
                return true;
            }
            dir = current.parent();
        }
        false
    }

    /// Record the post-apply disk identities so one change is not reported twice,
    /// and drop manifest stamps that left the workspace.
    pub(crate) fn confirm_disk_paths(&mut self, paths: &[PathBuf]) {
        for path in paths {
            let name = path.file_name().and_then(|name| name.to_str());
            if name != Some("go.mod") && name != Some("go.work") {
                continue;
            }
            match DiskStamp::of(path) {
                Some(stamp) => {
                    self.manifest_stamps.insert(path.clone(), stamp);
                }
                None => {
                    self.manifest_stamps.remove(path);
                }
            }
        }
        self.manifest_stamps.retain(|manifest, _| {
            self.roots.iter().any(|root| manifest.starts_with(root))
                || self
                    .folders
                    .iter()
                    .any(|folder| manifest.starts_with(folder))
        });
    }

    /// Whether this indexed path belongs to the editable workspace rather than an
    /// SDK/dependency mount (which the agent corpus does not edit). A workspace
    /// whose root is the SDK source itself still reconciles its own folder.
    fn disk_change_scope(&self, file: &Path) -> bool {
        if self.file_watch_excluded(file, false) {
            return false;
        }
        let in_workspace_folder = self.folders.iter().any(|folder| file.starts_with(folder));
        if self
            .module_cache
            .as_ref()
            .is_some_and(|cache| file.starts_with(cache))
            && !in_workspace_folder
        {
            return false;
        }
        if self
            .sdk_source_root()
            .is_some_and(|sdk| file.starts_with(sdk))
            && !in_workspace_folder
        {
            return false;
        }
        file.parent().is_some_and(|parent| {
            !self.sdk_packages.contains(parent) && !self.dependency_packages.contains(parent)
        })
    }
}
