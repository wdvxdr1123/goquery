//! Per-session environment snapshots and bounded daemon-shared caches.
//!
//! In standalone stdio mode, `SessionEnv::from_process()` captures the local
//! process environment once and `SharedCache` is absent (zero lock overhead).
//! In shared daemon mode (`-remote=auto` / `serve -listen=...`), each client
//! forwards its own `SessionEnv` during the connection handshake so sessions
//! with different `GOOS`/`GOARCH`/`GOROOT`/`PATH` never interfere, while
//! immutable disk-backed [`IndexedFile`] stubs and `go env` probe results are
//! shared across sessions via weak references and strict entry budgets.
use super::goenv::GoEnv;
use crate::index::{DiskStamp, IndexedFile};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

/// Hard cap on tracked weak stub entries in the daemon-shared index.
pub(crate) const MAX_SHARED_STUBS: usize = 65_536;
/// Hard cap on cached `go env` probe results keyed by client toolchain env.
pub(crate) const MAX_SHARED_GOENV: usize = 16;

/// Environment snapshot owned by one LSP session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionEnv {
    pub(crate) goos: Option<String>,
    pub(crate) goarch: Option<String>,
    pub(crate) cgo_enabled: Option<String>,
    pub(crate) goexperiment: Option<String>,
    pub(crate) goroot: Option<PathBuf>,
    pub(crate) gomodcache: Option<PathBuf>,
    pub(crate) gopath: Option<String>,
    pub(crate) gowork: Option<String>,
    pub(crate) goenv: Option<PathBuf>,
    pub(crate) path: Option<String>,
    pub(crate) home: Option<PathBuf>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) disable_diag: bool,
    pub(crate) trace_lsp: bool,
    pub(crate) trace_queries: bool,
    pub(crate) trace_modules: bool,
    pub(crate) trace_edits: bool,
}

impl SessionEnv {
    /// Captures the current process environment once.
    pub(crate) fn from_process() -> Self {
        let var = |key: &str| std::env::var(key).ok();
        let path_var = |key: &str| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        Self {
            goos: var("GOOS"),
            goarch: var("GOARCH"),
            cgo_enabled: var("CGO_ENABLED"),
            goexperiment: var("GOEXPERIMENT"),
            goroot: path_var("GOROOT"),
            gomodcache: path_var("GOMODCACHE"),
            gopath: var("GOPATH"),
            gowork: var("GOWORK"),
            goenv: path_var("GOENV"),
            path: var("PATH"),
            home: path_var(home_key),
            cwd: std::env::current_dir().ok(),
            disable_diag: std::env::var_os("GOQUERY_DISABLE_DIAG").is_some(),
            trace_lsp: std::env::var_os("GOQUERY_TRACE_LSP").is_some(),
            trace_queries: std::env::var_os("GOQUERY_TRACE_QUERIES").is_some(),
            trace_modules: std::env::var_os("GOQUERY_TRACE_MODULES").is_some(),
            trace_edits: std::env::var_os("GOQUERY_TRACE_EDITS").is_some(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let path_str = |path: &Option<PathBuf>| {
            path.as_deref()
                .map(|value| value.to_string_lossy().into_owned())
        };
        json!({
            "goos": self.goos,
            "goarch": self.goarch,
            "cgo_enabled": self.cgo_enabled,
            "goexperiment": self.goexperiment,
            "goroot": path_str(&self.goroot),
            "gomodcache": path_str(&self.gomodcache),
            "gopath": self.gopath,
            "gowork": self.gowork,
            "goenv": path_str(&self.goenv),
            "path": self.path,
            "home": path_str(&self.home),
            "cwd": path_str(&self.cwd),
            "disable_diag": self.disable_diag,
            "trace_lsp": self.trace_lsp,
            "trace_queries": self.trace_queries,
            "trace_modules": self.trace_modules,
            "trace_edits": self.trace_edits,
        })
    }

    pub(crate) fn from_json(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("env must be a JSON object".into());
        };
        let opt_string = |key: &str| -> Result<Option<String>, String> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(format!("env.{key} must be a string")),
            }
        };
        let opt_path = |key: &str| -> Result<Option<PathBuf>, String> {
            Ok(opt_string(key)?
                .filter(|value| !value.is_empty())
                .map(PathBuf::from))
        };
        let flag = |key: &str| -> Result<bool, String> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(enabled)) => Ok(*enabled),
                Some(_) => Err(format!("env.{key} must be a boolean")),
            }
        };
        Ok(Self {
            goos: opt_string("goos")?,
            goarch: opt_string("goarch")?,
            cgo_enabled: opt_string("cgo_enabled")?,
            goexperiment: opt_string("goexperiment")?,
            goroot: opt_path("goroot")?,
            gomodcache: opt_path("gomodcache")?,
            gopath: opt_string("gopath")?,
            gowork: opt_string("gowork")?,
            goenv: opt_path("goenv")?,
            path: opt_string("path")?,
            home: opt_path("home")?,
            cwd: opt_path("cwd")?,
            disable_diag: flag("disable_diag")?,
            trace_lsp: flag("trace_lsp")?,
            trace_queries: flag("trace_queries")?,
            trace_modules: flag("trace_modules")?,
            trace_edits: flag("trace_edits")?,
        })
    }

    pub(crate) fn first_gopath(&self) -> Option<PathBuf> {
        let gopath = self.gopath.as_deref()?;
        std::env::split_paths(gopath).next()
    }

    pub(crate) fn find_executable(&self, names: &[&str]) -> Option<PathBuf> {
        let path = self.path.as_deref()?;
        std::env::split_paths(path).find_map(|directory| {
            names
                .iter()
                .map(|name| directory.join(name))
                .find(|candidate| candidate.is_file())
        })
    }

    pub(crate) fn go_installation_on_path(&self) -> Option<PathBuf> {
        let path = self.path.as_deref()?;
        let binary_name = if cfg!(windows) { "go.exe" } else { "go" };
        std::env::split_paths(path).find_map(|directory| {
            directory
                .join(binary_name)
                .is_file()
                .then(|| directory.parent().map(Path::to_path_buf))
                .flatten()
        })
    }

    pub(super) fn go_env_key(&self) -> GoEnvKey {
        GoEnvKey {
            path: self.path.clone(),
            goroot: self.goroot.clone(),
            gomodcache: self.gomodcache.clone(),
            gopath: self.gopath.clone(),
            goenv: self.goenv.clone(),
            home: self.home.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct GoEnvKey {
    path: Option<String>,
    goroot: Option<PathBuf>,
    gomodcache: Option<PathBuf>,
    gopath: Option<String>,
    goenv: Option<PathBuf>,
    home: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct StubCacheKey {
    pub(super) path: PathBuf,
    pub(super) stamp: DiskStamp,
    pub(super) context_digest: u64,
}

/// Process-wide cache shared across LSP sessions inside one `serve` daemon.
///
/// Stubs are stored strictly as [`Weak`] references: while multiple windows
/// index the same SDK, module-cache, or unmodified workspace file with the same
/// [`DiskStamp`] and build context, they share one [`Arc<IndexedFile>`]. When
/// the last window referencing a project closes, its stubs drop immediately
/// with no stale retention.
#[derive(Default)]
pub(crate) struct SharedCache {
    stubs: Mutex<HashMap<StubCacheKey, Weak<IndexedFile>>>,
    go_env: Mutex<HashMap<GoEnvKey, GoEnv>>,
}

impl SharedCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn get_stub(&self, key: &StubCacheKey) -> Option<Arc<IndexedFile>> {
        let stubs = self.stubs.lock().unwrap_or_else(|e| e.into_inner());
        stubs.get(key).and_then(Weak::upgrade)
    }

    pub(super) fn insert_stub(&self, key: StubCacheKey, stub: &Arc<IndexedFile>) {
        let mut stubs = self.stubs.lock().unwrap_or_else(|e| e.into_inner());
        if stubs.len() >= MAX_SHARED_STUBS && !stubs.contains_key(&key) {
            stubs.retain(|_, weak| weak.strong_count() > 0);
            if stubs.len() >= MAX_SHARED_STUBS {
                return;
            }
        }
        stubs.insert(key, Arc::downgrade(stub));
    }

    pub(super) fn get_go_env(&self, key: &GoEnvKey) -> Option<GoEnv> {
        let cache = self.go_env.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(key).cloned()
    }

    pub(super) fn insert_go_env(&self, key: GoEnvKey, value: GoEnv) {
        let mut cache = self.go_env.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_SHARED_GOENV && !cache.contains_key(&key) {
            return;
        }
        cache.insert(key, value);
    }

    #[cfg(test)]
    pub(crate) fn live_stub_count(&self) -> usize {
        let mut stubs = self.stubs.lock().unwrap_or_else(|e| e.into_inner());
        stubs.retain(|_, weak| weak.strong_count() > 0);
        stubs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{TempMod, Workspace, uri};

    #[test]
    fn shared_cache_deduplicates_stubs_isolates_build_context_and_reclaims_on_drop() {
        let fixture = TempMod::new(
            "shared-cache",
            &[
                ("go.mod", "module example.com/shared\n\ngo 1.24\n"),
                ("main.go", "package main\nfunc Common() int { return 1 }\n"),
                (
                    "plat_linux.go",
                    "package main\nfunc Platform() string { return \"linux\" }\n",
                ),
                (
                    "plat_windows.go",
                    "package main\nfunc Platform() string { return \"windows\" }\n",
                ),
            ],
        );
        let shared = Arc::new(SharedCache::new());
        let main_path = fixture.root.join("main.go");

        let env_win = SessionEnv {
            goos: Some("windows".into()),
            goarch: Some("amd64".into()),
            ..Default::default()
        };

        let env_linux = SessionEnv {
            goos: Some("linux".into()),
            goarch: Some("amd64".into()),
            ..Default::default()
        };

        let init = serde_json::json!({
            "rootUri": uri(&fixture.root),
            "initializationOptions": {
                "goroot": "",
                "fileWatch": false,
            }
        });

        let mut ws1 = Workspace::with_session(env_win.clone(), Some(Arc::clone(&shared)));
        ws1.initialize(&init).unwrap();

        let mut ws2 = Workspace::with_session(env_win, Some(Arc::clone(&shared)));
        ws2.initialize(&init).unwrap();

        let stub1 = ws1.files.get(&main_path).expect("ws1 main.go");
        let stub2 = ws2.files.get(&main_path).expect("ws2 main.go");
        assert!(
            Arc::ptr_eq(stub1, stub2),
            "same disk file and build context should share one Arc<IndexedFile>"
        );

        let mut ws_linux = Workspace::with_session(env_linux, Some(Arc::clone(&shared)));
        ws_linux.initialize(&init).unwrap();
        let stub_linux = ws_linux.files.get(&main_path).expect("ws_linux main.go");
        assert!(
            !Arc::ptr_eq(stub1, stub_linux),
            "different GOOS build contexts must not share build-context stubs"
        );
        assert!(
            ws_linux
                .files
                .contains_key(&fixture.root.join("plat_linux.go"))
        );
        assert!(
            !ws_linux
                .files
                .contains_key(&fixture.root.join("plat_windows.go"))
        );
        assert!(
            ws1.files
                .contains_key(&fixture.root.join("plat_windows.go"))
        );
        assert!(!ws1.files.contains_key(&fixture.root.join("plat_linux.go")));
        assert!(shared.live_stub_count() >= 4);

        drop(ws1);
        drop(ws2);
        drop(ws_linux);
        assert_eq!(
            shared.live_stub_count(),
            0,
            "dropping all workspaces must immediately reclaim weak shared stubs"
        );
    }
}
