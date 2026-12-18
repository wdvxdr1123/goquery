//! Multi-process shared daemon (`serve -listen=...`) and thin stdio forwarder
//! (`-remote=auto` / `-remote=<addr>`), modeled after `gopls -remote=auto`.
//!
//! Each editor window launches a tiny forwarder process that connects to one
//! user+binary-scoped daemon over a local IPC channel (Windows Named Pipe,
//! Unix Domain Socket, or explicit loopback TCP). Before handing the byte
//! stream to `tower-lsp`, the forwarder sends one bounded JSON handshake line
//! carrying its [`SessionEnv`] snapshot and binary fingerprint so sessions with
//! distinct `GOOS`/`GOARCH`/`GOROOT`/`PATH` remain strictly isolated while
//! sharing immutable disk-backed [`IndexedFile`] stubs and `go env` probes.
use super::session::serve_with_context;
use crate::fxhash::FxHasher;
use crate::workspace::{SessionEnv, SharedCache};
use futures::future::{Either, select};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::Instant;

const HANDSHAKE_VERSION: u64 = 1;
/// Hard cap on the one-line JSON handshake frame in either direction.
const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
/// Maximum simultaneous editor sessions served by one daemon process.
const MAX_CONCURRENT_SESSIONS: usize = 64;
/// Default idle timeout passed by `-remote=auto` when spawning a daemon.
pub(crate) const DEFAULT_AUTO_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum wait while `-remote=auto` connects to a freshly spawned daemon.
const AUTO_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Retry interval while waiting for a freshly spawned daemon to bind.
const AUTO_CONNECT_RETRY: Duration = Duration::from_millis(20);
/// Grace period for draining stdout after the editor closes stdin.
const FORWARD_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Safe upper bound for Unix domain socket paths: macOS `sockaddr_un.sun_path`
/// is 104 bytes including the NUL terminator (Linux is 108), and macOS
/// `$TMPDIR` (`/var/folders/.../T/`) can be long in sandboxed environments.
#[cfg(any(unix, test))]
const MAX_UNIX_SOCKET_BYTES: usize = 100;
/// Age threshold after which an orphaned Unix bind lockfile may be reclaimed.
#[cfg(unix)]
const STALE_BIND_LOCK_AGE: Duration = Duration::from_secs(5);

/// Parsed top-level execution mode from CLI arguments.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CliMode {
    /// Standalone single-process stdio mode (default, backward compatible).
    Stdio,
    /// Thin stdio forwarder attached to a shared daemon (`-remote=...`).
    Forward {
        target: RemoteTarget,
        timeout: Duration,
        logfile: Option<PathBuf>,
    },
    /// Shared multi-session daemon (`serve -listen=...`).
    Daemon {
        address: ListenAddress,
        timeout: Option<Duration>,
    },
    /// Request an active shared daemon to shut down (`remote shutdown`).
    Shutdown { target: RemoteTarget },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteTarget {
    Auto,
    Explicit(ListenAddress),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListenAddress {
    #[cfg(windows)]
    Pipe(String),
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(SocketAddr),
}

impl ListenAddress {
    fn parse(spec: &str) -> Result<Self, String> {
        if spec.is_empty() {
            return Err("empty remote/listen address".into());
        }
        if let Some(rest) = spec.strip_prefix("tcp;") {
            let addr: SocketAddr = rest
                .parse()
                .map_err(|err| format!("invalid tcp address {rest:?}: {err}"))?;
            return Ok(Self::Tcp(addr));
        }
        #[cfg(windows)]
        if let Some(rest) = spec.strip_prefix("pipe;") {
            if rest.is_empty() {
                return Err("empty named pipe name".into());
            }
            let name = if rest.starts_with(r"\\.\pipe\") {
                rest.to_owned()
            } else {
                format!(r"\\.\pipe\{rest}")
            };
            return Ok(Self::Pipe(name));
        }
        #[cfg(unix)]
        if let Some(rest) = spec.strip_prefix("unix;") {
            if rest.is_empty() {
                return Err("empty unix socket path".into());
            }
            return Ok(Self::Unix(PathBuf::from(rest)));
        }
        if let Ok(addr) = spec.parse::<SocketAddr>() {
            return Ok(Self::Tcp(addr));
        }
        Err(format!("unsupported address {spec:?}"))
    }

    fn to_cli_spec(&self) -> String {
        match self {
            #[cfg(windows)]
            Self::Pipe(name) => format!("pipe;{name}"),
            #[cfg(unix)]
            Self::Unix(path) => format!("unix;{}", path.display()),
            Self::Tcp(addr) => format!("tcp;{addr}"),
        }
    }
}

/// Parses CLI arguments using `gopls`-compatible flags while keeping unknown
/// benign editor flags (e.g. `-mode=stdio`) non-fatal for standalone stdio.
pub(crate) fn parse_cli<I>(args: I) -> Result<CliMode, String>
where
    I: IntoIterator<Item = OsString>,
{
    let raw: Vec<String> = args
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let mut subcommand: Option<&str> = None;
    let mut remote: Option<RemoteTarget> = None;
    let mut listen: Option<String> = None;
    let mut listen_timeout: Option<Option<Duration>> = None;
    let mut remote_timeout: Option<Duration> = None;
    let mut logfile: Option<PathBuf> = None;
    let mut shutdown_action = false;

    let mut i = 0usize;
    while i < raw.len() {
        let arg = &raw[i];
        if !arg.starts_with('-') {
            if subcommand.is_none() {
                match arg.as_str() {
                    "serve" => subcommand = Some("serve"),
                    "remote" => subcommand = Some("remote"),
                    _ => {}
                }
            } else if subcommand == Some("remote") && arg == "shutdown" {
                shutdown_action = true;
            }
            i += 1;
            continue;
        }

        let trimmed = arg.trim_start_matches('-');
        let (name, inline_val) = match trimmed.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (trimmed, None),
        };
        let mut take_value = |flag_name: &str| -> Result<String, String> {
            if let Some(value) = inline_val {
                return Ok(value.to_owned());
            }
            if i + 1 >= raw.len() {
                return Err(format!("flag -{flag_name} requires a value"));
            }
            i += 1;
            Ok(raw[i].clone())
        };

        match name {
            "remote" => {
                let value = take_value("remote")?;
                remote = Some(if value == "auto" {
                    RemoteTarget::Auto
                } else {
                    RemoteTarget::Explicit(ListenAddress::parse(&value)?)
                });
            }
            "listen" => {
                listen = Some(take_value("listen")?);
            }
            "listen.timeout" => {
                let value = take_value("listen.timeout")?;
                let parsed = parse_duration(&value)?;
                listen_timeout = Some((!parsed.is_zero()).then_some(parsed));
            }
            "remote.listen.timeout" => {
                let value = take_value("remote.listen.timeout")?;
                remote_timeout = Some(parse_duration(&value)?);
            }
            "logfile" | "remote.logfile" => {
                let value = take_value(name)?;
                if !value.is_empty() {
                    logfile = Some(PathBuf::from(value));
                }
            }
            "mode" => {
                let _ = take_value("mode")?;
            }
            _ => {
                // Ignore unknown flags for compatibility with editors that pass
                // generic gopls flags (e.g. -rpc.trace).
            }
        }
        i += 1;
    }

    if subcommand == Some("remote") {
        if !shutdown_action {
            return Err("unsupported remote subcommand (expected `remote shutdown`)".into());
        }
        return Ok(CliMode::Shutdown {
            target: remote.unwrap_or(RemoteTarget::Auto),
        });
    }

    if let Some(listen_spec) = listen {
        let address = if listen_spec == "auto" {
            auto_address().map_err(|err| format!("derive auto listen address: {err}"))?
        } else {
            ListenAddress::parse(&listen_spec)?
        };
        return Ok(CliMode::Daemon {
            address,
            timeout: listen_timeout.flatten(),
        });
    }

    if let Some(target) = remote {
        return Ok(CliMode::Forward {
            target,
            timeout: remote_timeout.unwrap_or(DEFAULT_AUTO_TIMEOUT),
            logfile,
        });
    }

    Ok(CliMode::Stdio)
}

/// Parses Go-style durations (`60s`, `1m`, `500ms`, `2m30s`, `0`).
pub(crate) fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    if text == "0" {
        return Ok(Duration::ZERO);
    }
    if text.is_empty() {
        return Err("empty duration".into());
    }
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let mut total_ms: u128 = 0;
    while pos < bytes.len() {
        let num_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == num_start {
            return Err(format!("invalid duration {text:?}"));
        }
        let value: u128 = text[num_start..pos]
            .parse()
            .map_err(|_| format!("invalid duration {text:?}"))?;
        let unit_start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let unit = &text[unit_start..pos];
        let mult_ms: u128 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => return Err(format!("unsupported duration unit {unit:?} in {text:?}")),
        };
        total_ms = total_ms
            .checked_add(value.saturating_mul(mult_ms))
            .ok_or_else(|| format!("duration overflow in {text:?}"))?;
    }
    let millis = u64::try_from(total_ms).map_err(|_| format!("duration too large: {text:?}"))?;
    Ok(Duration::from_millis(millis))
}

fn format_duration_ms(duration: Duration) -> String {
    let ms = duration.as_millis();
    if ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000)
    } else {
        format!("{ms}ms")
    }
}

/// Deterministic user+binary fingerprint so upgraded binaries never attach to
/// an older daemon and different OS users stay isolated.
fn binary_fingerprint() -> io::Result<u64> {
    let exe = std::env::current_exe()?;
    let canonical = std::fs::canonicalize(&exe).unwrap_or(exe);
    let metadata = std::fs::metadata(&canonical)?;
    let mut hasher = FxHasher::default();
    canonical.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    if let Ok(modified) = metadata.modified()
        && let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        since.as_nanos().hash(&mut hasher);
    }
    if let Some(user) =
        std::env::var_os(if cfg!(windows) { "USERNAME" } else { "USER" }).or_else(|| {
            (!cfg!(windows))
                .then(|| std::env::var_os("LOGNAME"))
                .flatten()
        })
    {
        user.hash(&mut hasher);
    }
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        home.hash(&mut hasher);
    }
    Ok(hasher.finish())
}

/// Picks the first candidate directory whose resulting socket path stays within
/// Darwin's 104-byte `sun_path` limit (using 100 bytes for margin), falling
/// back to a short `/tmp`-rooted directory when `$XDG_RUNTIME_DIR` or macOS
/// `$TMPDIR` is too long.
#[cfg(any(unix, test))]
fn select_unix_socket_path(
    candidates: &[Option<PathBuf>],
    fallback_dir: &Path,
    filename: &str,
) -> PathBuf {
    for candidate in candidates.iter().flatten() {
        let path = candidate.join(filename);
        if path.as_os_str().len() <= MAX_UNIX_SOCKET_BYTES {
            return path;
        }
    }
    fallback_dir.join(filename)
}

fn auto_address() -> io::Result<ListenAddress> {
    let fp = binary_fingerprint()?;
    #[cfg(windows)]
    {
        Ok(ListenAddress::Pipe(format!(r"\\.\pipe\goquery-{fp:016x}")))
    }
    #[cfg(unix)]
    {
        let filename = format!("goquery-{fp:016x}.sock");
        let xdg = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
        let tmp = Some(std::env::temp_dir()).filter(|path| path.is_dir());
        let mut user_hasher = FxHasher::default();
        if let Some(user) = std::env::var_os("USER").or_else(|| std::env::var_os("LOGNAME")) {
            user.hash(&mut user_hasher);
        }
        if let Some(home) = std::env::var_os("HOME") {
            home.hash(&mut user_hasher);
        }
        let user_tag = user_hasher.finish() as u32;
        let fallback = PathBuf::from(format!("/tmp/gq-{user_tag:08x}"));
        let path = select_unix_socket_path(&[xdg, tmp], &fallback, &filename);
        Ok(ListenAddress::Unix(path))
    }
}

fn resolve_target(target: &RemoteTarget) -> io::Result<ListenAddress> {
    match target {
        RemoteTarget::Auto => auto_address(),
        RemoteTarget::Explicit(address) => Ok(address.clone()),
    }
}

/// Unified bidirectional async stream over Named Pipe, Unix Socket, or TCP.
enum IpcStream {
    #[cfg(windows)]
    PipeServer(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    PipeClient(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    Tcp(TcpStream),
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

enum IpcListener {
    #[cfg(windows)]
    Pipe {
        name: String,
        next: tokio::net::windows::named_pipe::NamedPipeServer,
    },
    #[cfg(unix)]
    Unix {
        path: PathBuf,
        listener: tokio::net::UnixListener,
    },
    Tcp(TcpListener),
}

#[cfg(unix)]
impl Drop for IpcListener {
    fn drop(&mut self) {
        if let Self::Unix { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
struct FileGuard(PathBuf);

#[cfg(unix)]
impl Drop for FileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Acquires an exclusive lockfile for stale Unix socket cleanup so concurrent
/// `-remote=auto` daemon startups on macOS/Linux can never unlink each other's
/// freshly bound live socket.
#[cfg(unix)]
fn acquire_bind_lock(path: &Path) -> io::Result<FileGuard> {
    let lock_path = path.with_extension("lock");
    for attempt in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return Ok(FileGuard(lock_path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt == 0 => {
                let stale = std::fs::metadata(&lock_path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_some_and(|age| age >= STALE_BIND_LOCK_AGE);
                if stale {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another daemon is binding the unix socket",
                ));
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "another daemon is binding the unix socket",
    ))
}

#[cfg(unix)]
fn bind_unix_listener(path: &Path) -> io::Result<IpcListener> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    match tokio::net::UnixListener::bind(path) {
        Ok(listener) => {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            return Ok(IpcListener::Unix {
                path: path.to_path_buf(),
                listener,
            });
        }
        Err(err) if err.kind() != io::ErrorKind::AddrInUse => return Err(err),
        Err(_) => {}
    }

    // Existing path collided: only remove it under an exclusive lockfile after
    // confirming no live daemon is listening.
    let _lock = acquire_bind_lock(path)?;
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "daemon already listening on unix socket",
            ));
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            let _ = std::fs::remove_file(path);
        }
        Err(err) => return Err(err),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(IpcListener::Unix {
        path: path.to_path_buf(),
        listener,
    })
}

impl IpcListener {
    async fn bind(address: &ListenAddress) -> io::Result<Self> {
        match address {
            #[cfg(windows)]
            ListenAddress::Pipe(name) => {
                use tokio::net::windows::named_pipe::ServerOptions;
                let next = ServerOptions::new()
                    .first_pipe_instance(true)
                    .reject_remote_clients(true)
                    .create(name)?;
                Ok(Self::Pipe {
                    name: name.clone(),
                    next,
                })
            }
            #[cfg(unix)]
            ListenAddress::Unix(path) => bind_unix_listener(path),
            ListenAddress::Tcp(addr) => Ok(Self::Tcp(TcpListener::bind(addr).await?)),
        }
    }

    async fn accept(&mut self) -> io::Result<IpcStream> {
        match self {
            #[cfg(windows)]
            Self::Pipe { name, next } => {
                use tokio::net::windows::named_pipe::ServerOptions;
                next.connect().await?;
                let replacement = ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(name.as_str())?;
                let connected = std::mem::replace(next, replacement);
                Ok(IpcStream::PipeServer(connected))
            }
            #[cfg(unix)]
            Self::Unix { listener, .. } => {
                let (stream, _) = listener.accept().await?;
                Ok(IpcStream::Unix(stream))
            }
            Self::Tcp(listener) => {
                let (stream, _) = listener.accept().await?;
                let _ = stream.set_nodelay(true);
                Ok(IpcStream::Tcp(stream))
            }
        }
    }
}

async fn connect_once(address: &ListenAddress) -> io::Result<IpcStream> {
    match address {
        #[cfg(windows)]
        ListenAddress::Pipe(name) => {
            use tokio::net::windows::named_pipe::ClientOptions;
            const ERROR_PIPE_BUSY: i32 = 231;
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match ClientOptions::new().open(name) {
                    Ok(client) => return Ok(IpcStream::PipeClient(client)),
                    Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        if Instant::now() >= deadline {
                            return Err(err);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        #[cfg(unix)]
        ListenAddress::Unix(path) => {
            // macOS can return EAGAIN/WouldBlock briefly when concurrent
            // windows connect faster than accept() drains the listen queue.
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match tokio::net::UnixStream::connect(path).await {
                    Ok(stream) => return Ok(IpcStream::Unix(stream)),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(err);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        ListenAddress::Tcp(addr) => {
            let stream = TcpStream::connect(addr).await?;
            let _ = stream.set_nodelay(true);
            Ok(IpcStream::Tcp(stream))
        }
    }
}

fn spawn_detached_daemon(
    address: &ListenAddress,
    timeout: Duration,
    logfile: Option<&Path>,
) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    command
        .arg("serve")
        .arg(format!("-listen={}", address.to_cli_spec()))
        .arg(format!("-listen.timeout={}", format_duration_ms(timeout)))
        .stdin(Stdio::null())
        .stdout(Stdio::null());

    if let Some(path) = logfile {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        command.stderr(Stdio::from(file));
    } else {
        command.stderr(Stdio::null());
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let _child = command.spawn()?;
    Ok(())
}

async fn connect_or_spawn(
    target: &RemoteTarget,
    timeout: Duration,
    logfile: Option<&Path>,
) -> io::Result<IpcStream> {
    let address = resolve_target(target)?;
    if let Ok(stream) = connect_once(&address).await {
        return Ok(stream);
    }
    if !matches!(target, RemoteTarget::Auto) {
        return connect_once(&address).await;
    }

    // Spawn a detached daemon and race-retry until the winning instance binds.
    spawn_detached_daemon(&address, timeout, logfile)?;
    let deadline = Instant::now() + AUTO_CONNECT_TIMEOUT;
    loop {
        match connect_once(&address).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(err);
                }
                tokio::time::sleep(AUTO_CONNECT_RETRY).await;
            }
        }
    }
}

async fn write_json_line(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() >= MAX_HANDSHAKE_BYTES {
        return Err(io::Error::other("handshake frame exceeds budget"));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// Reads one newline-terminated JSON frame directly from a raw stream without
/// over-reading past `\n` so subsequent LSP bytes remain untouched.
async fn read_json_line_unbuffered(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Value> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        let n = reader.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed connection during handshake",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        if line.len() >= MAX_HANDSHAKE_BYTES {
            return Err(io::Error::other("handshake response exceeds budget"));
        }
        line.push(byte[0]);
    }
    serde_json::from_slice(&line).map_err(io::Error::other)
}

async fn read_json_line_buffered(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
) -> io::Result<Value> {
    let mut line = Vec::with_capacity(256);
    let mut limited = reader.take(MAX_HANDSHAKE_BYTES as u64 + 1);
    let n = limited.read_until(b'\n', &mut line).await?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "client disconnected before handshake",
        ));
    }
    if line.len() > MAX_HANDSHAKE_BYTES || !line.ends_with(b"\n") {
        return Err(io::Error::other("handshake request exceeds budget"));
    }
    serde_json::from_slice(&line).map_err(io::Error::other)
}

async fn perform_client_handshake(
    stream: &mut IpcStream,
    op: &str,
    env: Option<&SessionEnv>,
) -> io::Result<()> {
    let fp = format!("{:016x}", binary_fingerprint()?);
    let mut payload = json!({
        "v": HANDSHAKE_VERSION,
        "op": op,
        "fp": fp,
    });
    if let Some(env) = env {
        payload["env"] = env.to_json();
    }
    write_json_line(stream, &payload).await?;
    let reply = read_json_line_unbuffered(stream).await?;
    if reply["ok"].as_bool() == Some(true) {
        return Ok(());
    }
    let message = reply["error"]
        .as_str()
        .unwrap_or("daemon rejected handshake");
    Err(io::Error::other(message.to_owned()))
}

/// Runs the thin stdio forwarder (`-remote=auto` / `-remote=<addr>`).
pub(crate) async fn run_forward(
    target: RemoteTarget,
    timeout: Duration,
    logfile: Option<PathBuf>,
) -> i32 {
    let mut stream = match connect_or_spawn(&target, timeout, logfile.as_deref()).await {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("connect remote daemon: {error}");
            return 1;
        }
    };
    let env = SessionEnv::from_process();
    if let Err(error) = perform_client_handshake(&mut stream, "session", Some(&env)).await {
        eprintln!("remote daemon handshake: {error}");
        return 1;
    }

    let (mut ipc_read, mut ipc_write) = tokio::io::split(stream);
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let mut to_daemon = Box::pin(async move {
        let res = tokio::io::copy(&mut stdin, &mut ipc_write).await;
        let _ = ipc_write.shutdown().await;
        res
    });
    let mut from_daemon = Box::pin(async move {
        let res = tokio::io::copy(&mut ipc_read, &mut stdout).await;
        let _ = stdout.flush().await;
        res
    });

    match select(&mut from_daemon, &mut to_daemon).await {
        Either::Left((res, _)) => i32::from(res.is_err()),
        Either::Right((res, _)) => {
            let _ = tokio::time::timeout(FORWARD_DRAIN_TIMEOUT, &mut from_daemon).await;
            i32::from(res.is_err())
        }
    }
}

/// Sends a graceful shutdown request to the target daemon (`remote shutdown`).
pub(crate) async fn run_shutdown(target: RemoteTarget) -> i32 {
    let address = match resolve_target(&target) {
        Ok(address) => address,
        Err(error) => {
            eprintln!("resolve remote daemon: {error}");
            return 1;
        }
    };
    let mut stream = match connect_once(&address).await {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("connect remote daemon: {error}");
            return 1;
        }
    };
    if let Err(error) = perform_client_handshake(&mut stream, "shutdown", None).await {
        eprintln!("remote daemon shutdown: {error}");
        return 1;
    }
    0
}

struct SessionGuard {
    active: Arc<AtomicUsize>,
    activity: Arc<Notify>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        self.activity.notify_one();
    }
}

async fn wait_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let ctrl_c = pin!(tokio::signal::ctrl_c());
        if let Some(ref mut term) = sigterm {
            let _ = select(ctrl_c, pin!(term.recv())).await;
        } else {
            let _ = ctrl_c.await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending::<()>().await,
    }
}

enum DaemonEvent {
    Stop,
    IdleTimeout,
    Activity,
    Accepted(io::Result<IpcStream>),
}

/// Runs the shared multi-session daemon (`serve -listen=...`).
pub(crate) async fn run_daemon(address: ListenAddress, timeout: Option<Duration>) -> i32 {
    let expected_fp = match binary_fingerprint() {
        Ok(fp) => format!("{fp:016x}"),
        Err(error) => {
            eprintln!("compute daemon fingerprint: {error}");
            return 1;
        }
    };
    let mut listener = match IpcListener::bind(&address).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("bind daemon listener: {error}");
            return 1;
        }
    };

    let shared = Arc::new(SharedCache::new());
    let active = Arc::new(AtomicUsize::new(0));
    let activity = Arc::new(Notify::new());
    let shutdown = Arc::new(Notify::new());
    let mut idle_deadline = timeout.map(|duration| Instant::now() + duration);
    let mut signal_fut = Box::pin(wait_termination_signal());

    loop {
        let is_idle = active.load(Ordering::Acquire) == 0;
        let effective_deadline = if is_idle { idle_deadline } else { None };
        let event = {
            let mut shutdown_fut = pin!(shutdown.notified());
            let mut idle_fut = pin!(sleep_until_optional(effective_deadline));
            let mut activity_fut = pin!(activity.notified());
            let mut accept_fut = pin!(listener.accept());
            std::future::poll_fn(|cx| {
                if shutdown_fut.as_mut().poll(cx).is_ready()
                    || signal_fut.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(DaemonEvent::Stop);
                }
                if effective_deadline.is_some() && idle_fut.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(DaemonEvent::IdleTimeout);
                }
                if activity_fut.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(DaemonEvent::Activity);
                }
                if let Poll::Ready(res) = accept_fut.as_mut().poll(cx) {
                    return Poll::Ready(DaemonEvent::Accepted(res));
                }
                Poll::Pending
            })
            .await
        };

        match event {
            DaemonEvent::Stop => break,
            DaemonEvent::IdleTimeout => {
                if active.load(Ordering::Acquire) == 0 {
                    break;
                }
            }
            DaemonEvent::Activity => {
                if active.load(Ordering::Acquire) == 0 {
                    idle_deadline = timeout.map(|duration| Instant::now() + duration);
                } else {
                    idle_deadline = None;
                }
            }
            DaemonEvent::Accepted(accepted) => {
                let stream = match accepted {
                    Ok(stream) => stream,
                    Err(error) => {
                        eprintln!("daemon accept: {error}");
                        continue;
                    }
                };
                let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                idle_deadline = None;
                let guard = SessionGuard {
                    active: Arc::clone(&active),
                    activity: Arc::clone(&activity),
                };
                let shared = Arc::clone(&shared);
                let shutdown = Arc::clone(&shutdown);
                let expected_fp = expected_fp.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    handle_connection(stream, current, &expected_fp, shared, shutdown).await;
                });
            }
        }
    }

    drop(listener);
    0
}

async fn handle_connection(
    stream: IpcStream,
    concurrent_sessions: usize,
    expected_fp: &str,
    shared: Arc<SharedCache>,
    shutdown: Arc<Notify>,
) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let request = match read_json_line_buffered(&mut reader).await {
        Ok(request) => request,
        Err(error) => {
            let _ = write_json_line(
                &mut write_half,
                &json!({"ok": false, "error": error.to_string()}),
            )
            .await;
            return;
        }
    };

    if request["v"].as_u64() != Some(HANDSHAKE_VERSION) {
        let _ = write_json_line(
            &mut write_half,
            &json!({"ok": false, "error": "incompatible daemon handshake version"}),
        )
        .await;
        return;
    }
    if request["fp"].as_str() != Some(expected_fp) {
        let _ = write_json_line(
            &mut write_half,
            &json!({"ok": false, "error": "daemon binary fingerprint mismatch"}),
        )
        .await;
        return;
    }

    match request["op"].as_str() {
        Some("shutdown") => {
            let _ = write_json_line(&mut write_half, &json!({"ok": true})).await;
            let _ = write_half.shutdown().await;
            // Wait briefly for the client to observe EOF after reading the reply
            // so Windows named pipes never tear down before the reply is read.
            let mut sink = [0u8; 16];
            let _ = tokio::time::timeout(Duration::from_millis(200), reader.read(&mut sink)).await;
            shutdown.notify_one();
        }
        Some("session") => {
            if concurrent_sessions > MAX_CONCURRENT_SESSIONS {
                let _ = write_json_line(
                    &mut write_half,
                    &json!({"ok": false, "error": "daemon session limit reached"}),
                )
                .await;
                return;
            }
            let env = match SessionEnv::from_json(&request["env"]) {
                Ok(env) => env,
                Err(error) => {
                    let _ = write_json_line(&mut write_half, &json!({"ok": false, "error": error}))
                        .await;
                    return;
                }
            };
            if write_json_line(&mut write_half, &json!({"ok": true}))
                .await
                .is_err()
            {
                return;
            }
            let _code = serve_with_context(reader, write_half, env, Some(shared)).await;
        }
        _ => {
            let _ = write_json_line(
                &mut write_half,
                &json!({"ok": false, "error": "unknown daemon operation"}),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn cli_parsing_modes() {
        assert_eq!(parse_cli(args(&[])).unwrap(), CliMode::Stdio);
        assert_eq!(parse_cli(args(&["-mode=stdio"])).unwrap(), CliMode::Stdio);
        assert_eq!(parse_cli(args(&["serve"])).unwrap(), CliMode::Stdio);
        assert_eq!(
            parse_cli(args(&["-remote=auto"])).unwrap(),
            CliMode::Forward {
                target: RemoteTarget::Auto,
                timeout: DEFAULT_AUTO_TIMEOUT,
                logfile: None,
            }
        );
        assert_eq!(
            parse_cli(args(&["--remote", "auto", "-remote.listen.timeout=5s"])).unwrap(),
            CliMode::Forward {
                target: RemoteTarget::Auto,
                timeout: Duration::from_secs(5),
                logfile: None,
            }
        );
        assert_eq!(
            parse_cli(args(&[
                "serve",
                "-listen=tcp;127.0.0.1:9999",
                "-listen.timeout=1500ms"
            ]))
            .unwrap(),
            CliMode::Daemon {
                address: ListenAddress::Tcp("127.0.0.1:9999".parse().unwrap()),
                timeout: Some(Duration::from_millis(1500)),
            }
        );
        assert_eq!(
            parse_cli(args(&["serve", "-listen=tcp;127.0.0.1:9999"])).unwrap(),
            CliMode::Daemon {
                address: ListenAddress::Tcp("127.0.0.1:9999".parse().unwrap()),
                timeout: None,
            }
        );
        assert_eq!(
            parse_cli(args(&["remote", "shutdown", "-remote=auto"])).unwrap(),
            CliMode::Shutdown {
                target: RemoteTarget::Auto,
            }
        );
        assert!(parse_cli(args(&["-listen.timeout=bogus"])).is_err());
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("0s").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("60s").unwrap(), Duration::from_secs(60));
        assert_eq!(parse_duration("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10d").is_err());
    }

    #[test]
    fn unix_socket_path_respects_darwin_sun_path_limit() {
        let filename = "goquery-0123456789abcdef.sock";
        let normal_macos_tmp = PathBuf::from("/var/folders/ab/cdefghijklmnopqrstuvwxyz123456/T");
        let fallback = PathBuf::from("/tmp/gq-12345678");
        assert_eq!(
            select_unix_socket_path(&[None, Some(normal_macos_tmp.clone())], &fallback, filename),
            normal_macos_tmp.join(filename),
        );

        let overlong_tmp = PathBuf::from(format!("/var/folders/{}/T", "x".repeat(80)));
        let chosen = select_unix_socket_path(&[Some(overlong_tmp)], &fallback, filename);
        assert_eq!(chosen, fallback.join(filename));
        assert!(chosen.as_os_str().len() <= MAX_UNIX_SOCKET_BYTES);
    }
}
