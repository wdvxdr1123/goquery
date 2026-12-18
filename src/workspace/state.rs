//! Compact workspace ownership and package-directory metadata lookup.
use super::packages::PackageNames;
use super::shared::{SessionEnv, SharedCache};

use crate::fxhash::FxHasher;
use crate::index::{DiskStamp, IndexedFile};
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// State for an editor-owned document: whether the buffer was modified since it
/// last matched disk, plus the disk identity observed at that point. The disk
/// reconciliation only reloads a buffer from disk while it is clean (an agent/shell edit
/// arrived without editor events).
#[derive(Default)]
pub(super) struct OpenState {
    pub(super) dirty: bool,
    pub(super) stamp: Option<DiskStamp>,
    /// The overlay was replaced by newer disk content without a client
    /// notification; publish diagnostics for it without a document version.
    pub(super) external_reload: bool,
}

/// Debug switches are sampled once when the server workspace is constructed.
/// Queries and module refreshes only read these flags, never the environment.
pub(crate) struct TraceConfig {
    pub(crate) queries: bool,
    pub(crate) modules: bool,
    pub(crate) edits: bool,
}

impl TraceConfig {
    pub(crate) fn from_env(env: &SessionEnv) -> Self {
        Self {
            queries: env.trace_queries,
            modules: env.trace_modules,
            edits: env.trace_edits,
        }
    }
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self::from_env(&SessionEnv::from_process())
    }
}

pub struct Workspace {
    pub(crate) env: SessionEnv,
    pub(super) shared: Option<Arc<SharedCache>>,
    pub(crate) trace: TraceConfig,
    pub(crate) files: BTreeMap<PathBuf, Arc<IndexedFile>>,
    pub(crate) modules: HashMap<PathBuf, String>,
    /// Event-owned language metadata; one scalar per admitted module.
    pub(super) module_go_versions: HashMap<PathBuf, u16>,
    pub(super) sdk_go_version: Option<u16>,
    pub(crate) package_names: PackageNames,
    pub(super) open: HashMap<PathBuf, String>,
    /// Dirty/stamp bookkeeping for event-triggered disk reconciliation.
    pub(super) open_state: HashMap<PathBuf, OpenState>,
    /// Disk identities of go.mod/go.work manifests seeded during module planning
    /// and updated on targeted manifest events.
    pub(super) manifest_stamps: HashMap<PathBuf, DiskStamp>,
    /// Disk identities of recently checked non-indexable Go files (e.g. a tag
    /// change was checked and still excluded); bounded in reconciliation.
    pub(super) unindexed_stamps: HashMap<PathBuf, DiskStamp>,
    pub(super) file_watch_enabled: bool,
    pub(super) file_watch_limits: super::file_events::WatchLimits,
    pub(super) file_watch_excludes: std::sync::Arc<super::file_events::WatchExcludes>,
    pub(super) watch_signal: std::sync::Arc<tokio::sync::Notify>,
    pub(super) file_watch: Option<super::file_events::FileWatch>,
    /// Bounded cache of recently saved editor files for suppressing watcher echoes.
    pub(super) recent_editor_saves: super::file_events::RecentEditorSaves,
    pub(super) roots: Vec<PathBuf>,
    pub(super) folders: Vec<PathBuf>,
    pub(super) main_modules: std::collections::HashSet<PathBuf>,
    pub(super) compiler_checkout: bool,
    /// Digest of the last installed module plan; unchanged manifests skip the
    /// expensive root walk and dependency/SDK reload.
    pub(super) plan_digest: Option<u64>,
    pub(super) module_cache: Option<PathBuf>,
    pub(super) dependency_packages: std::collections::HashSet<PathBuf>,
    pub(super) sdk_root: Option<PathBuf>,
    pub(super) sdk_packages: std::collections::HashSet<PathBuf>,
    pub(super) sdk_vendor: std::collections::HashSet<String>,
    pub(super) sdk_cmd_vendor: std::collections::HashSet<String>,
    pub(super) sdk_vendor_digest: u64,
    pub(super) excluded_modules: Vec<PathBuf>,
    pub(super) build_target: crate::buildconstraint::Target,
    /// Precomputed digest of `build_target` + `cgo_disabled` for O(1) shared stub lookup.
    pub(super) build_context_digest: u64,
    /// Fixed preferred-port contexts built once during initialization.
    pub(super) view_targets: Vec<crate::buildconstraint::Target>,
    /// Sampled once from CGO_ENABLED at initialization: cgo-disabled builds
    /// exclude files importing "C", mirroring the Go build context.
    pub(super) cgo_disabled: bool,
    /// Open buffers admitted outside the build/discovery scope (gopls' orphaned
    /// files). They answer semantic queries against themselves but never join a
    /// real package view or workspace-wide scans.
    pub(super) detached: std::collections::HashSet<PathBuf>,
    /// Additional views for nested modules under a workspace root, keyed by the
    /// nested module root. Their files never become main-view sources.
    pub(super) nested_modules: HashMap<PathBuf, String>,
    /// Package directories loaded for the additional views (bounded).
    pub(super) nested_directories: std::collections::HashSet<PathBuf>,
    /// Files indexed only for an additional view. They are marked detached so
    /// workspace-wide scans, symbols and package views keep excluding them.
    pub(super) nested_files: std::collections::HashSet<PathBuf>,
    pub(super) nested_bytes: usize,
    pub(crate) completion_config: crate::features::CompletionConfig,
    /// gopls uses the hover content preference for signature documentation too.
    pub(crate) signature_plaintext: bool,
    pub(crate) semantic_config: crate::features::SemanticConfig,
    pub(crate) document_highlight_enabled: bool,
    pub(crate) diagnostics_on_save: bool,
    /// Client announced hierarchicalDocumentSymbolSupport at initialization.
    pub(crate) hierarchical_document_symbols: bool,
    /// Client supports dynamic registration of `workspace/didChangeWatchedFiles`.
    /// External edits (agent/shell writes) only reach the server when registered.
    pub(crate) watched_files_dynamic: bool,
    /// Client document versions for open buffers; closed files stay absent.
    pub(super) versions: HashMap<PathBuf, i32>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self::with_session(SessionEnv::from_process(), None)
    }
}

impl Workspace {
    pub(crate) fn with_session(env: SessionEnv, shared: Option<Arc<SharedCache>>) -> Self {
        let trace = TraceConfig::from_env(&env);
        Self {
            env,
            shared,
            trace,
            files: BTreeMap::new(),
            modules: HashMap::new(),
            module_go_versions: HashMap::new(),
            sdk_go_version: None,
            package_names: PackageNames::default(),
            open: HashMap::new(),
            open_state: HashMap::new(),
            manifest_stamps: HashMap::new(),
            unindexed_stamps: HashMap::new(),
            file_watch_enabled: false,
            file_watch_limits: super::file_events::WatchLimits::default(),
            file_watch_excludes: Arc::new(super::file_events::WatchExcludes::default()),
            watch_signal: Arc::new(tokio::sync::Notify::new()),
            file_watch: None,
            recent_editor_saves: super::file_events::RecentEditorSaves::default(),
            roots: Vec::new(),
            folders: Vec::new(),
            main_modules: std::collections::HashSet::new(),
            compiler_checkout: false,
            plan_digest: None,
            module_cache: None,
            dependency_packages: std::collections::HashSet::new(),
            sdk_root: None,
            sdk_packages: std::collections::HashSet::new(),
            sdk_vendor: std::collections::HashSet::new(),
            sdk_cmd_vendor: std::collections::HashSet::new(),
            sdk_vendor_digest: 0,
            excluded_modules: Vec::new(),
            build_target: crate::buildconstraint::Target::default(),
            build_context_digest: 0,
            view_targets: Vec::new(),
            cgo_disabled: false,
            detached: std::collections::HashSet::new(),
            nested_modules: HashMap::new(),
            nested_directories: std::collections::HashSet::new(),
            nested_files: std::collections::HashSet::new(),
            nested_bytes: 0,
            completion_config: crate::features::CompletionConfig::default(),
            signature_plaintext: false,
            semantic_config: crate::features::SemanticConfig::default(),
            document_highlight_enabled: false,
            diagnostics_on_save: false,
            hierarchical_document_symbols: false,
            watched_files_dynamic: false,
            versions: HashMap::new(),
        }
    }

    pub(crate) fn env(&self) -> &SessionEnv {
        &self.env
    }

    pub(super) fn refresh_build_context_digest(&mut self) {
        let mut hasher = FxHasher::default();
        self.build_target.hash(&mut hasher);
        self.cgo_disabled.hash(&mut hasher);
        self.build_context_digest = hasher.finish();
    }

    pub(super) fn refresh_sdk_vendor_digest(&mut self) {
        let mut hasher = FxHasher::default();
        let mut std_vendor: Vec<&str> = self.sdk_vendor.iter().map(String::as_str).collect();
        std_vendor.sort_unstable();
        std_vendor.hash(&mut hasher);
        let mut cmd_vendor: Vec<&str> = self.sdk_cmd_vendor.iter().map(String::as_str).collect();
        cmd_vendor.sort_unstable();
        cmd_vendor.hash(&mut hasher);
        self.sdk_vendor_digest = hasher.finish();
    }

    pub(super) fn stub_context_digest(&self, file: &Path) -> u64 {
        let mut hasher = FxHasher::default();
        self.build_context_digest.hash(&mut hasher);
        if let Some(owner) = self.sdk_owner(file) {
            1u8.hash(&mut hasher);
            owner.hash(&mut hasher);
            self.sdk_vendor_digest.hash(&mut hasher);
        } else {
            0u8.hash(&mut hasher);
        }
        hasher.finish()
    }
    pub(crate) fn document_version(&self, file: &Path) -> Option<i32> {
        self.versions.get(file).copied()
    }

    /// Version to attach to a published diagnostics notification. After an
    /// external disk reload the client's version still describes the stale
    /// buffer, so omit the version rather than claiming it matches.
    pub(crate) fn publish_version(&self, file: &Path, external_sync: bool) -> Option<i32> {
        if external_sync
            && self
                .open_state
                .get(file)
                .is_some_and(|state| state.external_reload)
        {
            None
        } else {
            self.document_version(file)
        }
    }

    /// Configured SDK source root (`<goroot>/src`), from the `goroot` option,
    /// `go env GOROOT`, `GOROOT` or the installation layout of `go` on `PATH`.
    pub(crate) fn sdk_root_path(&self) -> Option<&Path> {
        self.sdk_root.as_deref()
    }

    pub(crate) fn set_document_version(&mut self, file: &Path, version: Option<i32>) {
        if let Some(version) = version {
            self.versions.insert(file.to_owned(), version);
        } else {
            self.versions.remove(file);
        }
    }

    pub(crate) fn is_detached(&self, file: &Path) -> bool {
        self.detached.contains(file)
    }

    pub(super) fn is_mounted_directory(&self, directory: &Path) -> bool {
        self.sdk_packages.contains(directory) || self.dependency_packages.contains(directory)
    }

    pub(crate) fn is_mounted_dependency_file(&self, file: &Path) -> bool {
        file.parent()
            .is_some_and(|directory| self.is_mounted_directory(directory))
            && !self.roots.iter().any(|root| file.starts_with(root))
    }

    pub(crate) fn package_files_in_view<'a>(
        &'a self,
        file: &Path,
        view: super::BuildView<'a>,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a IndexedFile)> + use<'a> {
        let file = self
            .files
            .get_key_value(file)
            .map_or(Path::new(""), |(file, _)| file.as_path());
        let scope = self
            .files
            .get_key_value(file)
            .map(|(path, stub)| (path.parent(), stub.package.as_str()));
        // Path ordering keeps a package subtree contiguous. Narrow by directory
        // before checking the package clause, without a duplicate file index.
        let directory = scope
            .and_then(|(directory, _)| directory)
            .unwrap_or(Path::new(""));
        // An orphan may use compatible admitted siblings; real packages never
        // observe declarations admitted only for an orphan view.
        self.files
            .range::<Path, _>((Bound::Included(directory), Bound::Unbounded))
            .take_while(move |(path, _)| path.starts_with(directory))
            .filter(move |(path, stub)| {
                view.visible(self, path)
                    && scope.is_some_and(|(directory, package)| {
                        path.parent() == directory && stub.package == package
                    })
            })
            .map(|(path, stub)| (path, stub.as_ref()))
    }
}
