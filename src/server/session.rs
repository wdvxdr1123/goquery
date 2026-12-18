//! tower-lsp owns framing, lifecycle, standard routing and custom-method registration.
use super::backend::Backend;
use super::scheduling::{DiagnosticCancel, ProtocolExtensions};
use super::transport::{LimitedInput, ProcessStatus};
use super::worker::Worker;
use crate::workspace::{SessionEnv, SharedCache};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tower_lsp::{LspService, Server};

pub(crate) async fn serve(input: impl AsyncRead + Unpin, output: impl AsyncWrite) -> i32 {
    serve_with_context(input, output, SessionEnv::from_process(), None).await
}

pub(crate) async fn serve_with_context(
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite,
    env: SessionEnv,
    shared: Option<Arc<SharedCache>>,
) -> i32 {
    let status = Arc::new(ProcessStatus::default());
    let diagnostics = Arc::new(DiagnosticCancel::default());
    let diagnostics_enabled = !env.disable_diag;
    let trace_lsp = env.trace_lsp;
    let worker = match Worker::start(env, shared) {
        Ok(worker) => worker,
        Err(error) => {
            eprintln!("start workspace worker: {error}");
            return 1;
        }
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (service, socket) = LspService::build(|client| {
        Backend::new(
            client,
            status.clone(),
            worker,
            diagnostics.clone(),
            diagnostics_enabled,
            shutdown_rx.clone(),
        )
    })
    .custom_method(
        "goquery/embedding/supertypes",
        Backend::embedding_supertypes,
    )
    .custom_method("goquery/embedding/subtypes", Backend::embedding_subtypes)
    .finish();
    let service = ProtocolExtensions::new(service, status.clone(), diagnostics.clone(), trace_lsp);
    let input = LimitedInput::new(BufReader::new(input), status.clone());
    Server::new(input, output, socket)
        .concurrency_level(1)
        .serve(service)
        .await;
    // Stop per-session background tasks (file watcher, delayed dependency
    // diagnostics) so the workspace worker thread exits promptly in daemon mode.
    let _ = shutdown_tx.send(true);
    diagnostics.bump_global();
    status.code()
}
