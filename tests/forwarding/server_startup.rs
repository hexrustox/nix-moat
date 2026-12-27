//! `server_startup` forwarding integration tests.

use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Stdio;

use crate::common::{SERVER_READY_FRAME, STARTUP_SOCKET_PATH};
use crate::harness::{
    POLL_INTERVAL, Server, WAIT_TIMEOUT, assert_success, client, host_shell, raw_exchange,
};
use crate::support::polling::wait_until;
use crate::support::process::run_command;
use crate::support::workspace::Workspace;

fn assert_mode(path: &Path, expected: u32, context: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("{context}: metadata for {path:?} failed: {error}"));
    let actual = metadata.permissions().mode() & 0o777;
    assert_eq!(
        actual, expected,
        "{context}; path: {path:?}; expected: {expected:04o}; actual: {actual:04o}"
    );
}

#[test]
fn server_creates_private_moat_directory_gitignore_and_socket() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let root_gitignore = root.join(".gitignore");
    fs::write(&root_gitignore, "keep-root-gitignore\n")
        .expect("test root .gitignore should be writable");

    let server = Server::start(&workspace, &root);

    let moat_dir = root.join(".nix-moat");
    let metadata = fs::symlink_metadata(&moat_dir)
        .unwrap_or_else(|error| panic!("expected .nix-moat at {moat_dir:?}: {error}"));
    let is_directory = metadata.is_dir();
    assert!(
        is_directory,
        "input: .nix-moat path {moat_dir:?}; expected: directory; actual is_dir: {is_directory}"
    );
    assert_mode(&moat_dir, 0o700, "moat directory must be private");

    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect("server should create .nix-moat/.gitignore");
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "expected .nix-moat/.gitignore to contain a '*' line; actual: {gitignore:?}"
    );

    let socket_metadata = fs::symlink_metadata(&server.socket)
        .unwrap_or_else(|error| panic!("expected socket at {:?}: {error}", server.socket));
    assert!(
        socket_metadata.file_type().is_socket(),
        "expected {:?} to be a Unix socket; actual file type: {:?}",
        server.socket,
        socket_metadata.file_type()
    );
    assert_mode(&server.socket, 0o600, "server socket must be private");

    let actual_root_gitignore =
        fs::read_to_string(&root_gitignore).expect("root .gitignore should remain readable");
    let expected_root_gitignore = "keep-root-gitignore\n";
    assert_eq!(
        actual_root_gitignore, expected_root_gitignore,
        "server must not modify the project root .gitignore; path: {root_gitignore:?}; expected: {expected_root_gitignore:?}; actual: {actual_root_gitignore:?}"
    );
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "empty readiness connections should only produce the readiness log; actual stderr: {stderr:?}"
    );
    assert!(
        lines[0].contains("INFO moat-server: listening on '.nix-moat/server.sock'"),
        "expected readiness log line; actual stderr: {stderr:?}"
    );
}

#[test]
fn server_sends_framed_ready_after_binding_and_securing_command_socket() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat");
    let startup_socket = root.join(STARTUP_SOCKET_PATH);
    let listener =
        UnixListener::bind(&startup_socket).expect("test should bind startup handshake socket");

    let server = Server::spawn_with(&workspace, &root, &[], Stdio::null());
    let mut stream = accept_with_deadline(
        &listener,
        "input: server startup handshake; expected: server connects to startup socket",
    );
    let socket_metadata = fs::symlink_metadata(&server.socket).unwrap_or_else(|error| {
        panic!(
            "input: server sends startup handshake; expected command socket {:?} to exist; actual error: {error}",
            server.socket
        )
    });
    assert!(
        socket_metadata.file_type().is_socket(),
        "input: server startup handshake; expected command socket {:?} to be a Unix socket; actual file type: {:?}",
        server.socket,
        socket_metadata.file_type()
    );
    assert_mode(
        &server.socket,
        0o600,
        "input: server startup handshake; expected command socket secured before handshake",
    );

    let mut frame = Vec::new();
    stream
        .read_to_end(&mut frame)
        .expect("input: accepted startup connection; expected: readable server-ready frame");

    assert_eq!(
        frame, SERVER_READY_FRAME,
        "input: server ready startup frame; expected bytes: {SERVER_READY_FRAME:?}; actual: {frame:?}"
    );
}

fn accept_with_deadline(listener: &UnixListener, context: &str) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("dummy listener should become nonblocking");
    let wait_context = format!("{context}; expected client connection within 10s");
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &wait_context,
        || match listener.accept() {
            Ok((stream, _address)) => Ok(stream),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Err("no client connection before deadline".to_owned())
            }
            Err(error) => panic!("{context}; dummy listener failed to accept client: {error}"),
        },
    )
}

#[test]
fn server_starts_when_startup_handshake_connect_is_undeliverable() {
    for (label, create_stale_socket) in [("missing listener", false), ("stale socket", true)] {
        let workspace = Workspace::new();
        let root = workspace.create_project("project");
        if create_stale_socket {
            let moat_dir = root.join(".nix-moat");
            fs::create_dir(&moat_dir).unwrap_or_else(|error| {
                panic!("input: {label}; expected: .nix-moat to be creatable; actual error: {error}")
            });
            let listener =
                UnixListener::bind(root.join(STARTUP_SOCKET_PATH)).unwrap_or_else(|error| {
                    panic!(
                        "input: {label}; expected: stale socket bind success; actual error: {error}"
                    )
                });
            drop(listener);
        }
        let script = workspace.install_script_in(
            &root,
            "after-undeliverable-startup-handshake",
            &host_shell(),
            "printf 'served\\n'",
        );
        let server = Server::start(&workspace, &root);

        let output = run_command(
            client(&workspace, &root).current_dir(&root).arg(&script),
            "moat client should run",
        );

        let context =
            format!("input: {label} startup handshake connect; expected: server starts and serves");
        assert_success(&output, &context);
        assert_eq!(
            output.stdout,
            b"served\n",
            "{context}; expected child stdout on client stdout: {:?}; actual: {:?}",
            String::from_utf8_lossy(b"served\n"),
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            server.stdout_bytes().is_empty(),
            "{context}; child output must not be mirrored to server stdout; actual: {:?}",
            server.stdout_bytes()
        );
    }
}

#[test]
fn server_replaces_stale_socket_and_preserves_existing_gitignore_content() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat directory");
    fs::write(moat_dir.join(".gitignore"), "custom-entry\n")
        .expect("test should create existing .gitignore");
    let stale_socket = moat_dir.join("server.sock");
    let stale_listener =
        UnixListener::bind(&stale_socket).expect("test should create stale socket file");
    drop(stale_listener);
    let stale_metadata = fs::symlink_metadata(&stale_socket);
    assert!(
        stale_metadata.is_ok(),
        "precondition: expected stale socket path {stale_socket:?} to exist; actual: {stale_metadata:?}"
    );

    let server = Server::start(&workspace, &root);
    assert_mode(
        &moat_dir,
        0o700,
        "existing moat directory must be tightened to private mode",
    );
    let script = workspace.install_script_in(
        &root,
        "after-stale",
        &host_shell(),
        "printf 'stale-replaced\\n'",
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    assert_success(
        &output,
        &format!("input: script {script:?}; server must replace the stale socket and serve"),
    );
    assert_eq!(
        output.stdout,
        b"stale-replaced\n",
        "input: command after stale socket replacement; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"stale-replaced\n"),
        String::from_utf8_lossy(&output.stdout)
    );
    assert_mode(&server.socket, 0o600, "replacement socket must be private");

    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect("server should keep existing .gitignore readable");
    assert!(
        gitignore.lines().any(|line| line == "custom-entry"),
        "existing .gitignore content must be preserved; actual: {gitignore:?}"
    );
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "existing .gitignore must be ensured to contain '*'; actual: {gitignore:?}"
    );
}

#[test]
fn server_and_client_use_relative_socket_for_long_project_root_paths() {
    let workspace = Workspace::new();
    let root = workspace.create_project(
        "project/component-one-is-long/component-two-is-long/component-three-is-long/component-four-is-long",
    );
    let root_length = root.as_os_str().as_bytes().len();
    assert!(
        root_length > 108,
        "precondition: expected project root path length > 108; actual length: {root_length}"
    );
    let script =
        workspace.install_script_in(&root, "long-path", &host_shell(), "printf 'long-ok\\n'");

    let server = Server::start(&workspace, &root);
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    assert_success(
        &output,
        "client and server must work via relative socket in long root",
    );
    assert_eq!(
        output.stdout, b"long-ok\n",
        "command must execute under long project root and return output to client; actual: {:?}",
        output.stdout
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "input: mirrored child output check; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn server_handles_empty_connections_harmlessly() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "after-empty",
        &host_shell(),
        "printf 'after-empty\\n'",
    );
    let server = Server::start(&workspace, &root);

    let empty_response = raw_exchange(&root, b"");
    assert!(
        empty_response.is_empty(),
        "input: empty EOF connection; expected: no response bytes; actual: {empty_response:?}"
    );
    {
        let stream = UnixStream::connect(&server.socket).expect("empty probe should connect");
        drop(stream);
    }
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "input: empty connections; expected only readiness log; actual stderr: {stderr:?}"
    );
    assert!(
        lines[0].contains("INFO moat-server: listening on '.nix-moat/server.sock'"),
        "input: empty connections; expected readiness log; actual stderr: {stderr:?}"
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(
        &output,
        "input: valid command; server must serve after empty connections",
    );
    assert_eq!(
        output.stdout,
        b"after-empty\n",
        "input: valid command after empty connections; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-empty\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn project_roots_are_isolated_from_each_other() {
    let workspace = Workspace::new();
    let root_a = workspace.create_project("project-a");
    let root_b = workspace.create_project("project-b");
    let script_a = workspace.install_script_in(
        &root_a,
        "run-a",
        &host_shell(),
        "pwd -P\nprintf '%s\\n' \"$MOAT_ENV\"\n: > marker-a",
    );
    let script_b = workspace.install_script_in(
        &root_b,
        "run-b",
        &host_shell(),
        "pwd -P\nprintf '%s\\n' \"$MOAT_ENV\"\n: > marker-b",
    );
    let server_a = Server::start_with(&workspace, &root_a, &[("MOAT_ENV", "A")], Stdio::null());
    let server_b = Server::start_with(&workspace, &root_b, &[("MOAT_ENV", "B")], Stdio::null());

    let output_a = run_command(
        client(&workspace, &root_a)
            .current_dir(&root_a)
            .arg(&script_a),
        "client for root A should run",
    );
    let output_b = run_command(
        client(&workspace, &root_b)
            .current_dir(&root_b)
            .arg(&script_b),
        "client for root B should run",
    );

    assert_success(
        &output_a,
        &format!("input: script {script_a:?} in root {root_a:?}; root A command should succeed"),
    );
    assert_success(
        &output_b,
        &format!("input: script {script_b:?} in root {root_b:?}; root B command should succeed"),
    );
    let canonical_a = fs::canonicalize(&root_a).expect("root A should canonicalize");
    let canonical_b = fs::canonicalize(&root_b).expect("root B should canonicalize");
    let expected_a = format!("{}\nA\n", canonical_a.display());
    let expected_b = format!("{}\nB\n", canonical_b.display());
    assert_eq!(
        output_a.stdout,
        expected_a.as_bytes(),
        "input: root A {root_a:?}; expected client A stdout: {expected_a:?}; actual: {:?}",
        output_a.stdout
    );
    assert_eq!(
        output_b.stdout,
        expected_b.as_bytes(),
        "input: root B {root_b:?}; expected client B stdout: {expected_b:?}; actual: {:?}",
        output_b.stdout
    );
    assert!(
        server_a.stdout_bytes().is_empty() && server_b.stdout_bytes().is_empty(),
        "input: both project roots; expected: empty server stdout for both; actual server A stdout={:?}, server B stdout={:?}",
        String::from_utf8_lossy(&server_a.stdout_bytes()),
        String::from_utf8_lossy(&server_b.stdout_bytes())
    );
    let a_marker_in_a = root_a.join("marker-a").exists();
    let a_marker_in_b = root_b.join("marker-a").exists();
    assert!(
        a_marker_in_a && !a_marker_in_b,
        "input: root A command; expected marker-a only in root A (true) and absent from root B (false); actual in root A: {a_marker_in_a}, in root B: {a_marker_in_b}"
    );
    let b_marker_in_b = root_b.join("marker-b").exists();
    let b_marker_in_a = root_a.join("marker-b").exists();
    assert!(
        b_marker_in_b && !b_marker_in_a,
        "input: root B command; expected marker-b only in root B (true) and absent from root A (false); actual in root B: {b_marker_in_b}, in root A: {b_marker_in_a}"
    );
}
