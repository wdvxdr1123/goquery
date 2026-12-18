//! Workspace metadata and the single owner of document/module mutations.
mod configuration;
mod dependencies;
mod discovery;
mod disk_changes;
mod events;
mod file_events;
mod goenv;
mod graph;
mod language;
mod location;
mod modules;
mod nested;
mod packages;
mod sdk;
mod shared;
mod source;
mod state;
mod views;
pub(crate) use events::WorkspaceEvent;
pub(crate) use location::{path, uri};
pub(crate) use packages::production_file;
pub(crate) use shared::{SessionEnv, SharedCache};
pub(crate) use state::Workspace;
pub(crate) use views::BuildView;

#[cfg(test)]
pub(crate) struct TempMod {
    root: std::path::PathBuf,
}

#[cfg(test)]
impl TempMod {
    pub(crate) fn new(label: &str, files: &[(&str, &str)]) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("goquery-test-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        Self { root }
    }

    pub(crate) fn workspace(&self) -> Workspace {
        let mut ws = Workspace::default();
        ws.initialize(&serde_json::json!({
            "rootUri": uri(&self.root),
            "initializationOptions": {
                "goroot": "",
                "fileWatch": false,
            }
        }))
        .unwrap();
        ws
    }
}

#[cfg(test)]
impl Drop for TempMod {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
