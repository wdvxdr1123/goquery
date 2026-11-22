//! Bounded read-ahead for cancellation while tower-lsp executes handlers in order.
use super::transport::ProcessStatus;
use futures::future::BoxFuture;
use futures::task::AtomicWaker;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Instant;
use tower::Service;
use tower_lsp::jsonrpc::{Id, Request, Response};

const MAX_ADMITTED_MESSAGES: usize = 8;
const READ_AHEAD_BYTES: usize = 1024 * 1024;
const MAX_TRACKED_DIAGNOSTIC_FILES: usize = 1024;

tokio::task_local! {
    pub(super) static CANCELLATION: Option<Arc<AtomicBool>>;
    pub(super) static MUTATION_EPOCH: Option<u64>;
}

struct ActiveDiagnostic {
    file: PathBuf,
    origin: Option<PathBuf>,
    epoch: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct DiagnosticState {
    next_epoch: u64,
    global_epoch: u64,
    file_epochs: HashMap<PathBuf, u64>,
    file_order: VecDeque<PathBuf>,
    active: Option<ActiveDiagnostic>,
}

/// Tracks workspace-mutation epochs so stale push-diagnostic runs abort
/// cooperatively when a newer edit, close, or disk/workspace change arrives.
#[derive(Default)]
pub(super) struct DiagnosticCancel {
    state: Mutex<DiagnosticState>,
}

impl DiagnosticCancel {
    pub(super) fn bump_file(&self, file: PathBuf) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.next_epoch = state.next_epoch.saturating_add(1);
        let epoch = state.next_epoch;
        if !state.file_epochs.contains_key(&file) {
            if state.file_order.len() >= MAX_TRACKED_DIAGNOSTIC_FILES
                && let Some(oldest) = state.file_order.pop_front()
            {
                state.file_epochs.remove(&oldest);
            }
            state.file_order.push_back(file.clone());
        }
        state.file_epochs.insert(file.clone(), epoch);
        if let Some(active) = &state.active
            && active.epoch < epoch
            && (active.file == file || active.origin.as_deref() == Some(file.as_path()))
        {
            active.cancel.store(true, Ordering::Relaxed);
        }
        epoch
    }

    pub(super) fn bump_global(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.next_epoch = state.next_epoch.saturating_add(1);
        let epoch = state.next_epoch;
        state.global_epoch = epoch;
        if let Some(active) = &state.active
            && active.epoch < epoch
        {
            active.cancel.store(true, Ordering::Relaxed);
        }
        epoch
    }

    pub(super) fn current_epoch(&self) -> u64 {
        self.state.lock().unwrap().next_epoch
    }

    pub(super) fn is_superseded(&self, origin: Option<&Path>, expected_epoch: u64) -> bool {
        let state = self.state.lock().unwrap();
        if state.global_epoch > expected_epoch {
            return true;
        }
        origin.is_some_and(|file| {
            state
                .file_epochs
                .get(file)
                .is_some_and(|&epoch| epoch > expected_epoch)
        })
    }

    pub(super) fn begin_file(
        &self,
        file: &Path,
        origin: Option<&Path>,
        expected_epoch: u64,
    ) -> Option<Arc<AtomicBool>> {
        let mut state = self.state.lock().unwrap();
        let file_epoch = state.file_epochs.get(file).copied().unwrap_or(0);
        let origin_epoch = origin
            .and_then(|o| state.file_epochs.get(o).copied())
            .unwrap_or(0);
        if state.global_epoch > expected_epoch
            || file_epoch > expected_epoch
            || origin_epoch > expected_epoch
        {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        state.active = Some(ActiveDiagnostic {
            file: file.to_path_buf(),
            origin: origin.map(Path::to_path_buf),
            epoch: expected_epoch,
            cancel: cancel.clone(),
        });
        Some(cancel)
    }

    pub(super) fn finish_file(&self, cancel: &Arc<AtomicBool>) {
        let mut state = self.state.lock().unwrap();
        if state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(&active.cancel, cancel))
        {
            state.active = None;
        }
    }
}

#[derive(Default)]
struct Admission {
    messages: AtomicUsize,
    bytes: AtomicUsize,
    ready: AtomicWaker,
}

struct Slot {
    admission: Arc<Admission>,
    bytes: usize,
    cancellation: Option<Arc<AtomicBool>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(flag) = &self.cancellation {
            flag.store(true, Ordering::Relaxed);
        }
        self.admission.messages.fetch_sub(1, Ordering::Relaxed);
        self.admission
            .bytes
            .fetch_sub(self.bytes, Ordering::Relaxed);
        self.admission.ready.wake();
    }
}

pub(super) struct ProtocolExtensions<S> {
    inner: Arc<Mutex<S>>,
    status: Arc<ProcessStatus>,
    admission: Arc<Admission>,
    pending: Vec<(Id, Weak<AtomicBool>)>,
    diagnostics: Arc<DiagnosticCancel>,
    trace: bool,
}

struct RequestTiming {
    admitted: Instant,
    method: String,
    id: Option<String>,
}

impl RequestTiming {
    fn new(request: &Request, cancelled: Option<&Id>) -> Self {
        Self {
            admitted: Instant::now(),
            method: request.method().chars().take(80).collect(),
            id: cancelled.or(request.id()).map(|id| match id {
                Id::String(id) => id.chars().take(64).collect(),
                Id::Number(id) => id.to_string(),
                Id::Null => "null".into(),
            }),
        }
    }

    fn finish(self, started: Instant, response: Option<&Response>) {
        let queued = (started - self.admitted).as_secs_f64() * 1000.0;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let error = response
            .and_then(Response::error)
            .map(|error| error.code.code());
        eprintln!(
            "lsp method={:?} id={:?} queue_ms={queued:.3} handler_ms={elapsed:.3} error={error:?}",
            self.method, self.id
        );
    }
}

impl<S> ProtocolExtensions<S> {
    pub(super) fn new(
        inner: S,
        status: Arc<ProcessStatus>,
        diagnostics: Arc<DiagnosticCancel>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
            status,
            admission: Arc::new(Admission::default()),
            pending: Vec::new(),
            diagnostics,
            trace: std::env::var_os("GOQUERY_TRACE_LSP").is_some(),
        }
    }
}

impl<S> Service<Request> for ProtocolExtensions<S>
where
    S: Service<Request, Response = Option<Response>> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.admission.ready.register(cx.waker());
        if self.admission.messages.load(Ordering::Relaxed) >= MAX_ADMITTED_MESSAGES
            || self.admission.bytes.load(Ordering::Relaxed) >= READ_AHEAD_BYTES
        {
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        self.pending.retain(|(_, flag)| flag.strong_count() != 0);
        let cancelled = if request.method() == "$/cancelRequest" && request.id().is_none() {
            request
                .params()
                .and_then(|params| params.get("id"))
                .and_then(|id| Id::deserialize(id).ok())
        } else {
            None
        };
        if let Some(id) = &cancelled {
            for (_, flag) in self.pending.iter().filter(|(pending, _)| pending == id) {
                if let Some(flag) = flag.upgrade() {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        }
        let cancellation = request.id().map(|id| {
            let flag = Arc::new(AtomicBool::new(false));
            self.pending.push((id.clone(), Arc::downgrade(&flag)));
            flag
        });
        let mutation_epoch = match request.method() {
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose" => request
                .params()
                .and_then(|params| params.get("textDocument"))
                .and_then(|doc| doc.get("uri"))
                .and_then(crate::workspace::path)
                .map(|file| self.diagnostics.bump_file(file)),
            "workspace/didChangeWatchedFiles" | "workspace/didChangeWorkspaceFolders" => {
                Some(self.diagnostics.bump_global())
            }
            _ => None,
        };
        let initialize = request.method() == "initialize";
        let timing = self
            .trace
            .then(|| RequestTiming::new(&request, cancelled.as_ref()));
        if request.method() == "exit" {
            self.status.exit();
        }
        // LimitedInput supplies one frame at a time. A single frame can cross
        // the byte threshold, after which the next decoded frame must wait.
        let bytes = self.status.frame_bytes.load(Ordering::Relaxed);
        self.admission.messages.fetch_add(1, Ordering::Relaxed);
        self.admission.bytes.fetch_add(bytes, Ordering::Relaxed);
        let slot = Slot {
            admission: self.admission.clone(),
            bytes,
            cancellation: cancellation.clone(),
        };
        let inner = self.inner.clone();
        Box::pin(CANCELLATION.scope(
            cancellation,
            MUTATION_EPOCH.scope(mutation_epoch, async move {
                let _slot = slot;
                let started = timing.as_ref().map(|_| Instant::now());
                // Defer tower-lsp routing until this handler reaches the head of
                // the queue, including lifecycle transitions performed by call().
                poll_fn(|cx| inner.lock().unwrap().poll_ready(cx)).await?;
                let future = inner.lock().unwrap().call(request);
                let response = future.await?;
                if let Some((timing, started)) = timing.zip(started) {
                    timing.finish(started, response.as_ref());
                }
                Ok(response.map(|response| {
                    if !initialize {
                        return response;
                    }
                    let (id, result) = response.into_parts();
                    // lsp-types 0.94.1 omits this implemented capability.
                    Response::from_parts(
                        id,
                        result.map(|mut result| {
                            result["capabilities"]["typeHierarchyProvider"] = true.into();
                            result
                        }),
                    )
                }))
            }),
        ))
    }
}
