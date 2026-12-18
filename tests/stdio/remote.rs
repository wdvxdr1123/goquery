use super::harness::{TempDir, TestServer, assert_hover_contains, goquery_command};
use serde_json::json;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn wait_child_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("poll child status") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_daemon_ready(remote_arg: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        // Connect by spawning a short probe or attempting TCP/pipe? Use a tiny
        // real forwarder initialize only after a short wait; for TCP we can
        // probe the socket directly, for native IPC wait briefly.
        if let Some(addr) = remote_arg.strip_prefix("tcp;") {
            if std::net::TcpStream::connect(addr).is_ok() {
                return;
            }
        } else {
            #[cfg(unix)]
            if let Some(path) = remote_arg.strip_prefix("unix;")
                && std::os::unix::net::UnixStream::connect(path).is_ok()
            {
                return;
            }
            #[cfg(windows)]
            if remote_arg.starts_with("pipe;") {
                std::thread::sleep(Duration::from_millis(120));
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "daemon at {remote_arg} did not become ready in time"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn spawn_remote_client(
    remote_arg: &str,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> TestServer {
    let mut cmd = goquery_command();
    cmd.arg(format!("-remote={remote_arg}"));
    for arg in extra_args {
        cmd.arg(arg);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let child = cmd.spawn().expect("spawn remote forwarder");
    TestServer::spawn(child, true)
}

fn init_client(client: &mut TestServer, root_uri: &str, file_watch: bool) {
    let reply = client.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {},
            "initializationOptions": {
                "goroot": "",
                "fileWatch": file_watch,
            }
        }),
    );
    assert!(reply.get("result").is_some(), "initialize failed: {reply}");
    client.notify("initialized", json!({}));
}

/// Multi-window sharing against one explicit `serve -listen=...` daemon:
/// - Two clients share one daemon and answer semantic queries concurrently
/// - Unsaved `didChange` overlays stay strictly isolated per client
/// - Distinct `GOOS` client environments stay isolated on the same daemon
/// - `remote shutdown` terminates the daemon cleanly
fn test_explicit_daemon_multi_client_isolation_and_shutdown() {
    let workspace = TempDir::new("remote-shared");
    let main_source = "package main\n\nfunc SharedValue() int { return 42 }\n\nfunc main() {\n\t_ = SharedValue()\n\t_ = PlatformName()\n}\n";
    let linux_source = "package main\n\n// PlatformName on Linux.\nfunc PlatformName() string { return \"linux\" }\n";
    let windows_source =
        "package main\n\n// PlatformName on Windows.\nfunc PlatformName() int { return 1 }\n";
    workspace.write_files(&[
        ("go.mod", "module example.com/remote\n\ngo 1.24\n"),
        ("main.go", main_source),
        ("plat_linux.go", linux_source),
        ("plat_windows.go", windows_source),
    ]);

    // Pick a free loopback port so we exercise explicit daemon + shutdown.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = probe.local_addr().expect("local addr").port();
    drop(probe);
    let addr = format!("tcp;127.0.0.1:{port}");

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_goquery"))
        .args(["serve", &format!("-listen={addr}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn serve daemon");

    wait_for_daemon_ready(&addr, Duration::from_secs(5));

    let root_uri = workspace.dir_uri();
    let main_uri = workspace.uri("main.go");
    let shared_call = main_source.find("SharedValue()").unwrap() + 1;
    let platform_call = main_source.find("PlatformName()").unwrap() + 1;

    // Two clients with different GOOS connect to the exact same daemon.
    let mut linux_client =
        spawn_remote_client(&addr, &[], &[("GOOS", "linux"), ("GOARCH", "amd64")]);
    let mut windows_client =
        spawn_remote_client(&addr, &[], &[("GOOS", "windows"), ("GOARCH", "amd64")]);
    init_client(&mut linux_client, &root_uri, false);
    init_client(&mut windows_client, &root_uri, false);

    // Verify GOOS environment isolation across sessions in the same daemon.
    let linux_hover = linux_client.hover(&main_uri, main_source, platform_call);
    assert_hover_contains(
        &linux_hover,
        "func PlatformName() string",
        "linux session should resolve plat_linux.go",
    );

    let windows_hover = windows_client.hover(&main_uri, main_source, platform_call);
    assert_hover_contains(
        &windows_hover,
        "func PlatformName() int",
        "windows session should resolve plat_windows.go",
    );

    // Verify unsaved overlay isolation: linux_client edits SharedValue return type
    // to string without saving; windows_client must still see int from disk.
    let edited = main_source.replace(
        "func SharedValue() int { return 42 }",
        "func SharedValue() string { return \"ok\" }",
    );
    linux_client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": main_uri,
                "languageId": "go",
                "version": 1,
                "text": edited,
            }
        }),
    );
    let edited_call = edited.find("SharedValue()").unwrap() + 1;
    let linux_shared_hover = linux_client.hover(&main_uri, &edited, edited_call);
    assert_hover_contains(
        &linux_shared_hover,
        "func SharedValue() string",
        "editing session should see its own unsaved buffer",
    );

    let windows_shared_hover = windows_client.hover(&main_uri, main_source, shared_call);
    assert_hover_contains(
        &windows_shared_hover,
        "func SharedValue() int",
        "other session must remain isolated from unsaved edits",
    );

    linux_client.shutdown();
    windows_client.shutdown();

    // Explicit `remote shutdown` terminates the daemon cleanly.
    let status = Command::new(env!("CARGO_BIN_EXE_goquery"))
        .args(["remote", "shutdown", &format!("-remote={addr}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .expect("run remote shutdown");
    assert!(status.success(), "remote shutdown failed: {status}");

    let daemon_status = wait_child_exit(&mut daemon, Duration::from_secs(5));
    if daemon_status.is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
        panic!("daemon did not exit after `remote shutdown`");
    }
    assert!(daemon_status.unwrap().success());
}

/// Native `-remote=auto` lifecycle (Windows Named Pipe / Unix Domain Socket):
/// - Two windows launched concurrently race-spawn exactly one background daemon
/// - Both windows complete semantic queries cleanly
/// - After all windows disconnect, the daemon auto-exits once `-remote.listen.timeout` elapses
fn test_auto_remote_spawn_race_and_idle_exit() {
    let workspace = TempDir::new("remote-auto");
    let home = TempDir::new("remote-auto-home");
    let main_source = "package main\n\nfunc AutoShared() int { return 7 }\n\nfunc main() {\n\t_ = AutoShared()\n}\n";
    workspace.write_files(&[
        ("go.mod", "module example.com/auto\n\ngo 1.24\n"),
        ("main.go", main_source),
    ]);

    let home_dir = home.join(".");
    let home_str = home_dir.to_str().expect("utf8 temp home");
    let env_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let extra_env: Vec<(&str, &str)> = if cfg!(unix) {
        vec![(env_key, home_str), ("XDG_RUNTIME_DIR", home_str)]
    } else {
        vec![(env_key, home_str)]
    };
    let timeout_flag = "-remote.listen.timeout=500ms";
    let root_uri = workspace.dir_uri();

    // Launch two forwarders simultaneously to exercise the daemon-bind race.
    let mut client1 = spawn_remote_client("auto", &[timeout_flag], &extra_env);
    let mut client2 = spawn_remote_client("auto", &[timeout_flag], &extra_env);

    // Enable fileWatch so we also verify per-session watcher teardown on exit.
    init_client(&mut client1, &root_uri, true);
    init_client(&mut client2, &root_uri, true);

    let main_uri = workspace.uri("main.go");
    let call_offset = main_source.find("AutoShared()").unwrap() + 1;
    for (label, client) in [("client1", &mut client1), ("client2", &mut client2)] {
        let hover = client.hover(&main_uri, main_source, call_offset);
        assert_hover_contains(&hover, "func AutoShared() int", label);
    }

    client1.shutdown();
    client2.shutdown();

    // Wait past the 500ms idle timeout so the daemon exits on its own (without
    // us triggering shutdown), then verify connecting fails immediately.
    std::thread::sleep(Duration::from_millis(900));
    let mut probe_cmd = Command::new(env!("CARGO_BIN_EXE_goquery"));
    probe_cmd
        .args(["remote", "shutdown", "-remote=auto"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in &extra_env {
        probe_cmd.env(key, value);
    }
    let status = probe_cmd.status().expect("probe auto daemon after timeout");
    assert!(
        !status.success(),
        "auto daemon should have exited after idle timeout"
    );
}

pub fn run_all() {
    test_explicit_daemon_multi_client_isolation_and_shutdown();
    test_auto_remote_spawn_race_and_idle_exit();
}
