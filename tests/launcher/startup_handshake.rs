//! Startup handshake listener behavior for the launcher.

use std::fs;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;

use crate::common::launcher_state_frame;
use crate::harness::{
    GENERATING_CACHE_PHRASE, MOAT_DEV_SHELL_FINGERPRINT, POLL_INTERVAL, Workspace, assert_success,
};
use crate::support::polling::wait_until_default;

fn bind_startup_listener(project: &Path) -> UnixListener {
    let moat_dir = project.join(".nix-moat");
    fs::create_dir_all(&moat_dir)
        .unwrap_or_else(|error| panic!("failed to create moat directory {moat_dir:?}: {error}"));
    UnixListener::bind(moat_dir.join("startup.sock"))
        .unwrap_or_else(|error| panic!("failed to bind test startup socket: {error}"))
}

#[test]
fn cache_miss_sends_one_launcher_state_frame_before_snapshot_creation() {
    let workspace = Workspace::new();
    let listener = bind_startup_listener(&workspace.project);
    let marker = workspace.root().join("state-frame-received");
    let marker_for_thread = marker.clone();
    let acceptor = thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("test startup listener should accept nonblocking");
        let mut stream = wait_until_default(
            POLL_INTERVAL,
            "input: cache miss launch; expected: moat-launcher connects to startup socket within 30s",
            || match listener.accept() {
                Ok((stream, _)) => Ok(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    Err("no connection before deadline".to_owned())
                }
                Err(error) => panic!(
                    "input: cache miss startup listener accept; expected: success; actual error: {error}"
                ),
            },
        );
        stream
            .set_nonblocking(false)
            .expect("accepted startup connection should switch to blocking");
        let mut frame = Vec::new();
        stream
            .read_to_end(&mut frame)
            .expect("test should read the launcher state frame");
        fs::write(&marker_for_thread, "received\n")
            .expect("test should record the received launcher state frame");
        (listener, frame)
    });

    let output = workspace
        .launcher()
        .env("FAKE_STATE_RECEIVED_MARKER", &marker)
        .env(
            "FAKE_NIX_BEFORE_HOOK",
            r#"if [ "$1" = "flake" ] && [ "$2" = "archive" ]; then
  count=0
  while [ ! -e "$FAKE_STATE_RECEIVED_MARKER" ]; do
    count=$((count + 1))
    if [ "$count" -ge 3000 ]; then
      printf 'launcher state frame was not received before snapshot creation\n' >&2
      exit 1
    fi
    sleep 0.01
  done
fi"#,
        )
        .run("moat-launcher should run");

    assert_success(
        &output,
        "input: cache miss with startup listener; expected: state frame before snapshot creation and exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache miss; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache miss with startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
    let (listener, frame) = acceptor
        .join()
        .expect("input: cache miss startup acceptor; expected: thread completion; actual: panic");
    let expected_frame = launcher_state_frame(GENERATING_CACHE_PHRASE);
    assert_eq!(
        frame, expected_frame,
        "input: cache miss launcher state; expected frame bytes: {expected_frame:?}; actual: {frame:?}"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: cache miss after first state frame; expected: no second connection; actual: connection accepted"
        ),
        Err(error) => panic!(
            "input: cache miss extra-frame check; expected: WouldBlock; actual error: {error}"
        ),
    }
}

#[test]
fn cache_miss_without_startup_listener_still_starts_moat_server() {
    let workspace = Workspace::new();
    let output = workspace.launcher().run("moat-launcher should run");

    assert_success(
        &output,
        "input: cache miss with no startup listener; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache miss with no startup listener; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache miss with no startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
}

#[test]
fn cache_hit_sends_no_launcher_state_frame() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let listener = bind_startup_listener(&workspace.project);

    let output = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &output,
        "input: cache hit with startup listener; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache hit; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache hit with startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: cache hit with startup listener; expected: no connection; actual: connection accepted"
        ),
        Err(error) => panic!(
            "input: cache hit extra-frame check; expected: WouldBlock; actual error: {error}"
        ),
    }
}

#[test]
fn cache_miss_ignores_unconnectable_startup_socket() {
    let workspace = Workspace::new();
    let listener = bind_startup_listener(&workspace.project);
    drop(listener);

    let output = workspace.launcher().run("moat-launcher should run");

    assert_success(
        &output,
        "input: stale startup socket connect failure; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: stale startup socket connect failure; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: stale startup socket connect failure; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
}
