//! Environment refresh control exchange, cache preparation, cleanup, and exec tests.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::common::{
    SERVER_READY_FRAME, STARTUP_SOCKET_PATH, control_request_payload, encode_base_environment,
};
use crate::harness::{
    ProcessGuard, RunningClient, SERVER_BIN, Server, WAIT_TIMEOUT,
    assert_log_lines_timestamp_order, assert_success, client, count_occurrences, frame, host_shell,
    process_exists, raw_handshake, read_test_frame, server_hello_payload, wait_for_path,
    wait_for_server_exit, wait_for_stderr_contains,
};
use crate::support::polling::wait_until;
use crate::support::process::run_command as run_test_command;
use crate::support::workspace::{Workspace, find_program_on_path};
use crate::wire;

const LOADED_ENV: &str = "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT";
const BASE_ENV: &str = "__NIX_MOAT_BASE_ENVIRONMENT";

fn active_fingerprint_json(value: &str) -> String {
    serde_json::to_string(&serde_json::json!({
        "state": "active",
        "fingerprint": value
    }))
    .expect("active fingerprint JSON should serialize")
}

fn sh_quote_text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn sh_quote(value: &Path) -> String {
    sh_quote_text(&value.display().to_string())
}

fn accept_with_deadline(listener: &UnixListener, context: &str) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("test startup listener should accept nonblocking");
    wait_until(
        WAIT_TIMEOUT,
        Duration::from_millis(5),
        &format!("{context}; expected startup handshake connection within deadline"),
        || match listener.accept() {
            Ok((stream, _)) => Ok(stream),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Err("no startup handshake connection before deadline".to_owned())
            }
            Err(error) => panic!("{context}; startup listener accept failed: {error}"),
        },
    )
}

fn install_copied_server(workspace: &Workspace) -> PathBuf {
    let directory = workspace.root().join("server-runtime");
    fs::create_dir_all(&directory)
        .unwrap_or_else(|error| panic!("server runtime directory {directory:?} failed: {error}"));
    let target = directory.join("moat-server");
    fs::copy(SERVER_BIN, &target)
        .unwrap_or_else(|error| panic!("copying server binary to {target:?} failed: {error}"));
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("marking copied server executable failed: {error}"));
    target
}

fn install_fake_launcher(server_bin: &Path, body: &str) -> PathBuf {
    let directory = server_bin
        .parent()
        .expect("copied server path should have a parent directory");
    let directory = directory.to_path_buf();
    let path = directory.join("moat-launcher");
    let contents = format!("#!{}\n{body}\n", host_shell().display());
    fs::write(&path, contents)
        .unwrap_or_else(|error| panic!("fake launcher {path:?} should be writable: {error}"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("fake launcher {path:?} should be executable: {error}"));
    path
}

#[derive(Debug, PartialEq, Eq)]
enum TestControlOutcome {
    Current,
    RefreshAccepted,
    Failed(String),
}

fn parse_control_response(payload: &[u8]) -> TestControlOutcome {
    let Some((&status, rest)) = payload.split_first() else {
        panic!("control response payload is empty");
    };
    match status {
        0 => {
            assert!(
                rest.is_empty(),
                "current response had trailing bytes: {rest:?}"
            );
            TestControlOutcome::Current
        }
        1 => {
            assert!(
                rest.is_empty(),
                "refresh response had trailing bytes: {rest:?}"
            );
            TestControlOutcome::RefreshAccepted
        }
        2 => {
            assert!(rest.len() >= 4, "failure response missing length: {rest:?}");
            let length = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
            let length = usize::try_from(length).expect("failure message length should fit usize");
            assert_eq!(
                rest.len() - 4,
                length,
                "failure response message length mismatch"
            );
            let message = String::from_utf8(rest[4..].to_vec())
                .expect("failure response message should be UTF-8");
            TestControlOutcome::Failed(message)
        }
        other => panic!("unknown control response status {other}"),
    }
}

fn read_control_response(stream: &mut UnixStream) -> TestControlOutcome {
    let (kind, payload) = read_test_frame(stream)
        .expect("test should read control response")
        .expect("server must send control response before closing");
    assert_eq!(
        kind,
        wire::KIND_CONTROL_RESPONSE,
        "expected control response frame kind 0x{:02x}; actual 0x{kind:02x}",
        wire::KIND_CONTROL_RESPONSE
    );
    parse_control_response(&payload)
}

fn open_control_request(root: &Path, desired: Option<&str>) -> UnixStream {
    let (mut stream, (kind, payload)) = raw_handshake(root, wire::VERSION);
    assert_eq!(
        kind,
        wire::KIND_SERVER_HELLO,
        "expected server hello kind; actual 0x{kind:02x}"
    );
    assert_eq!(
        payload,
        server_hello_payload(wire::VERSION),
        "expected server hello version {}; actual {payload:?}",
        wire::VERSION
    );
    stream
        .write_all(&frame(
            wire::KIND_CONTROL_REQUEST,
            &control_request_payload(desired),
        ))
        .expect("control request frame should be writable");
    stream
}

fn parse_env_file(path: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    let bytes = fs::read(path)
        .unwrap_or_else(|error| panic!("environment log {path:?} should be readable: {error}"));
    let mut entries = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(index) = line.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        entries.push((line[..index].to_vec(), line[index + 1..].to_vec()));
    }
    entries
}

fn env_value(entries: &[(Vec<u8>, Vec<u8>)], key: &[u8]) -> Option<Vec<u8>> {
    entries
        .iter()
        .find(|(entry_key, _)| entry_key == key)
        .map(|(_, value)| value.clone())
}

#[test]
fn matching_reconcile_is_silent_no_op_without_cache_work_or_replacement() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server_bin = install_copied_server(&workspace);
    let launcher_marker = workspace.root().join("launcher-invoked");
    install_fake_launcher(
        &server_bin,
        &format!(
            "printf 'invoked\\n' > {}\nexit 0",
            sh_quote(&launcher_marker)
        ),
    );
    let base = encode_base_environment(&[(b"BASE_MARKER".as_slice(), b"base-value".as_slice())]);
    let loaded = active_fingerprint_json("loaded-fingerprint");
    let server = Server::start_program_with(
        &workspace,
        &root,
        &server_bin,
        &[(LOADED_ENV, &loaded), (BASE_ENV, &base)],
        Stdio::null(),
    );
    let original_pid = server.pid();
    let context = "input: reconcile request matching loaded fingerprint";

    let mut stream = open_control_request(&root, Some("loaded-fingerprint"));
    let outcome = read_control_response(&mut stream);
    drop(stream);

    assert_eq!(
        outcome,
        TestControlOutcome::Current,
        "{context}; expected: current response; actual: {outcome:?}"
    );
    assert!(
        !launcher_marker.exists(),
        "{context}; expected: no cache-preparation launcher invocation; actual marker exists"
    );
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "{context}; expected: only the startup readiness log; actual stderr: {stderr:?}"
    );
    assert!(
        lines[0].contains("INFO moat-server: listening on '.nix-moat/server.sock'"),
        "{context}; expected: startup log only; actual: {stderr:?}"
    );
    assert_eq!(
        server.pid(),
        original_pid,
        "{context}; expected: server process unchanged"
    );
    assert!(
        server.socket.exists(),
        "{context}; expected: command socket remains present"
    );

    let script = workspace.install_script_in(&root, "after-noop", &host_shell(), "printf 'ok\\n'");
    let output = run_test_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "client should run after no-op reconcile",
    );
    assert_success(
        &output,
        &format!("{context}; follow-up command should succeed"),
    );
    assert_eq!(
        output.stdout, b"ok\n",
        "{context}; follow-up command stdout mismatch"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies failed preparation diagnostics, old server preservation, and active command survival"
)]
fn failed_preparation_logs_one_error_and_preserves_old_server_and_active_commands() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server_bin = install_copied_server(&workspace);
    let prep_marker = workspace.root().join("prep-invoked");
    let run_marker = workspace.root().join("run-invoked");
    install_fake_launcher(
        &server_bin,
        &format!(
            r#"if [ "${{1-}}" = "--prepare-cache" ]; then
  printf 'refusing cache preparation\n' >&2
  : > {}
  exit 1
fi
: > {}
exit 0"#,
            sh_quote(&prep_marker),
            sh_quote(&run_marker)
        ),
    );
    let base = encode_base_environment(&[(b"BASE_MARKER".as_slice(), b"base-value".as_slice())]);
    let loaded = active_fingerprint_json("loaded-fingerprint");
    let mut server = Server::start_program_with(
        &workspace,
        &root,
        &server_bin,
        &[
            (LOADED_ENV, &loaded),
            (BASE_ENV, &base),
            ("STALE_DEVSHELL_MARKER", "stale-value"),
        ],
        Stdio::null(),
    );
    let original_pid = server.pid();
    let context = "input: mismatched reconcile whose cache preparation fails";

    let release = root.join("release-active-command");
    let active_script = workspace.install_script_in(
        &root,
        "active-command",
        &host_shell(),
        &format!(
            r#": > started
printf '%s' "$$" > active.pid
while [ ! -e {} ]; do sleep 0.01; done
printf 'finished\n'"#,
            sh_quote(&release)
        ),
    );
    let mut active_command = client(&workspace, &root);
    active_command.current_dir(&root).arg(&active_script);
    let active = RunningClient::spawn(active_command, context);
    wait_for_path(&root.join("started"), context);
    let active_pid = fs::read_to_string(root.join("active.pid"))
        .expect("active pid file should be readable")
        .trim()
        .parse::<u32>()
        .expect("active pid should be numeric");
    let _guard = ProcessGuard::new(active_pid);

    let mut stream = open_control_request(&root, Some("new-fingerprint"));
    let outcome = read_control_response(&mut stream);
    drop(stream);

    let failure_message = match &outcome {
        TestControlOutcome::Failed(message) => message.clone(),
        other => panic!("{context}; expected: failure response; actual: {other:?}"),
    };
    assert!(
        failure_message.contains("refusing cache preparation")
            && failure_message.contains("exited with status 1"),
        "{context}; expected: failure response carries launcher stderr and status; actual: {failure_message:?}"
    );
    assert!(
        prep_marker.exists(),
        "{context}; expected: cache-preparation invocation occurred"
    );
    assert!(
        !run_marker.exists(),
        "{context}; expected: server did not exec sibling launcher after failed preparation"
    );
    assert_eq!(
        server.pid(),
        original_pid,
        "{context}; expected: original server process still running"
    );
    assert!(
        server
            .child
            .try_wait()
            .expect("server status should be readable")
            .is_none(),
        "{context}; expected: server process still alive"
    );
    assert!(
        server.socket.exists(),
        "{context}; expected: command socket remains present"
    );
    assert!(
        process_exists(active_pid),
        "{context}; expected: active forwarded command still running"
    );

    fs::write(&release, b"release\n").expect("release marker should be writable");
    let active_result = active.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(
        &active_result,
        &format!("{context}; active command should complete after failed preparation"),
    );
    assert_eq!(
        active_result.stdout, b"finished\n",
        "{context}; active command stdout mismatch"
    );

    let follow_up =
        workspace.install_script_in(&root, "after-failure", &host_shell(), "printf 'ok\\n'");
    let output = run_test_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "client should run after failed refresh",
    );
    assert_success(
        &output,
        &format!("{context}; old server should keep serving new commands"),
    );
    assert_eq!(
        output.stdout, b"ok\n",
        "{context}; follow-up command stdout mismatch"
    );

    wait_for_stderr_contains(
        &server,
        "failed to refresh moat devshell environment",
        context,
    );
    let stderr = server.stderr_text();
    assert_eq!(
        count_occurrences(
            stderr.as_bytes(),
            b"failed to refresh moat devshell environment"
        ),
        1,
        "{context}; expected: exactly one ERROR log for failed preparation; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("accepted moat devshell environment refresh"),
        "{context}; expected: no accepted refresh log after failure; actual stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("ERROR moat-server: failed to refresh moat devshell environment:")
            && stderr.contains("refusing cache preparation"),
        "{context}; expected: ERROR log includes failure cause; actual stderr: {stderr:?}"
    );
    for line in stderr.lines() {
        crate::harness::assert_log_line_format(line);
    }
    assert_log_lines_timestamp_order(&stderr);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies preparation-before-interrupt ordering, cleanup, exec, socket removal, and cleared base environment"
)]
fn refresh_prepares_before_interrupting_then_cleans_up_execs_and_clears_environment() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server_bin = install_copied_server(&workspace);
    let prep_started = workspace.root().join("prep-started");
    let prep_release = workspace.root().join("prep-release");
    let prep_env_log = workspace.root().join("prep-env.log");
    let run_started = workspace.root().join("run-started");
    let run_release = workspace.root().join("run-release");
    let run_env_log = workspace.root().join("run-env.log");
    let run_pid_log = workspace.root().join("run-pid.log");
    let modes_log = workspace.root().join("modes.log");
    let cwd_log = workspace.root().join("cwd.log");
    let env_path = find_program_on_path("env")
        .expect("host env command should exist")
        .with_file_name("env");
    let sleep_path = find_program_on_path("sleep")
        .expect("host sleep command should exist")
        .with_file_name("sleep");
    install_fake_launcher(
        &server_bin,
        &format!(
            r#"mode=run
if [ "${{1-}}" = "--prepare-cache" ]; then mode=prepare; fi
printf '%s\n' "$mode" >> {}
pwd >> {}
if [ "$mode" = prepare ]; then
  {} > {}
  : > {}
  while [ ! -e {} ]; do {} 0.01; done
  exit 0
fi
printf '%s\n' "$$" > {}
{} > {}
: > {}
while [ ! -e {} ]; do {} 0.01; done
exit 42"#,
            sh_quote(&modes_log),
            sh_quote(&cwd_log),
            sh_quote(&env_path),
            sh_quote(&prep_env_log),
            sh_quote(&prep_started),
            sh_quote(&prep_release),
            sh_quote(&sleep_path),
            sh_quote(&run_pid_log),
            sh_quote(&env_path),
            sh_quote(&run_env_log),
            sh_quote(&run_started),
            sh_quote(&run_release),
            sh_quote(&sleep_path),
        ),
    );
    let base = encode_base_environment(&[
        (b"BASE_MARKER".as_slice(), b"base-value".as_slice()),
        (b"BASE_RAW".as_slice(), [b'v', 0xff, 0xfe, b'x'].as_slice()),
    ]);
    let loaded = active_fingerprint_json("loaded-fingerprint");
    let mut server = Server::start_program_with(
        &workspace,
        &root,
        &server_bin,
        &[
            (LOADED_ENV, &loaded),
            (BASE_ENV, &base),
            ("STALE_DEVSHELL_MARKER", "stale-value"),
        ],
        Stdio::null(),
    );
    let original_pid = server.pid();
    let context = "input: mismatched reconcile with successful cache preparation";

    let term_marker = root.join("active-command-terminated");
    let active_script = workspace.install_script_in(
        &root,
        "active-command",
        &host_shell(),
        &format!(
            r#"trap 'printf "term\n" > {}; exit 0' TERM
printf '%s' "$$" > active.pid
: > active.started
while :; do {} 0.05; done"#,
            sh_quote(&term_marker),
            sh_quote(&sleep_path),
        ),
    );
    let mut active_command = client(&workspace, &root);
    active_command.current_dir(&root).arg(&active_script);
    let active = RunningClient::spawn(active_command, context);
    wait_for_path(&root.join("active.started"), context);
    let active_pid = fs::read_to_string(root.join("active.pid"))
        .expect("active pid file should be readable")
        .trim()
        .parse::<u32>()
        .expect("active pid should be numeric");
    let _guard = ProcessGuard::new(active_pid);

    let mut stream = open_control_request(&root, Some("new-fingerprint"));
    wait_for_path(&prep_started, context);
    assert!(
        process_exists(active_pid),
        "{context}; expected: active command remains while cache preparation is in progress"
    );
    assert!(
        !term_marker.exists(),
        "{context}; expected: active command not interrupted before preparation finishes"
    );
    assert!(
        server.socket.exists(),
        "{context}; expected: old server socket remains during preparation"
    );
    let during_prep_script = workspace.install_script_in(
        &root,
        "during-prep",
        &host_shell(),
        "printf 'during-prep\\n'",
    );
    let during_prep = run_test_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg(&during_prep_script),
        "old server should serve while preparation runs",
    );
    assert_success(
        &during_prep,
        &format!("{context}; expected: old server serves commands during preparation"),
    );
    assert_eq!(
        during_prep.stdout, b"during-prep\n",
        "{context}; command during preparation stdout mismatch"
    );

    fs::write(&prep_release, b"release\n").expect("prep release marker should be writable");
    let outcome = read_control_response(&mut stream);
    drop(stream);
    assert_eq!(
        outcome,
        TestControlOutcome::RefreshAccepted,
        "{context}; expected: refresh accepted response after preparation"
    );

    wait_for_path(&run_started, context);
    let started_at = Instant::now();
    let connect_result = UnixStream::connect(&server.socket);
    let connect_error = connect_result.expect_err(
        "new connection during refresh window must fail rather than hang or run stale environment",
    );
    assert!(
        matches!(
            connect_error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ),
        "{context}; expected: new connection fails cleanly; actual error: {connect_error:?}"
    );
    assert!(
        started_at.elapsed() < Duration::from_secs(1),
        "{context}; expected: new connection failure is immediate; actual elapsed: {:?}",
        started_at.elapsed()
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected: command socket removed before exec"
    );
    assert!(
        !process_exists(active_pid),
        "{context}; expected: active command terminated and reaped before exec"
    );
    assert!(
        term_marker.exists(),
        "{context}; expected: active command received existing shutdown signal"
    );
    let active_result = active.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(
        &active_result,
        &format!("{context}; active command should end through shutdown cleanup"),
    );

    let exec_pid = fs::read_to_string(&run_pid_log)
        .expect("run pid log should be readable")
        .trim()
        .parse::<u32>()
        .expect("run pid should be numeric");
    assert_eq!(
        exec_pid, original_pid,
        "{context}; expected: replacement launcher execs in the same server process"
    );

    let modes = fs::read_to_string(&modes_log).expect("modes log should be readable");
    assert_eq!(
        modes, "prepare\nrun\n",
        "{context}; expected: cache preparation then in-place launcher exec"
    );
    let cwds = fs::read_to_string(&cwd_log).expect("cwd log should be readable");
    let expected_root = root.display().to_string();
    assert_eq!(
        cwds.lines().collect::<Vec<_>>(),
        vec![expected_root.as_str(), expected_root.as_str()],
        "{context}; expected: preparation and replacement launcher run in project root"
    );

    for (label, env_log) in [
        ("cache preparation", &prep_env_log),
        ("replacement launcher", &run_env_log),
    ] {
        let entries = parse_env_file(env_log);
        assert_eq!(
            env_value(&entries, b"BASE_MARKER"),
            Some(b"base-value".to_vec()),
            "{context}; {label} must observe captured base environment values; actual env: {entries:?}"
        );
        assert_eq!(
            env_value(&entries, b"BASE_RAW"),
            Some(vec![b'v', 0xff, 0xfe, b'x']),
            "{context}; {label} must observe raw non-UTF-8 base bytes; actual env: {entries:?}"
        );
        for absent in [
            b"STALE_DEVSHELL_MARKER".as_slice(),
            b"__NIX_MOAT_BASE_ENVIRONMENT".as_slice(),
            b"__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT".as_slice(),
        ] {
            assert_eq!(
                env_value(&entries, absent),
                None,
                "{context}; {label} must not observe variable {:?}; actual env: {entries:?}",
                String::from_utf8_lossy(absent)
            );
        }
    }

    fs::write(&run_release, b"release\n").expect("run release marker should be writable");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(5), context);
    assert_eq!(
        status.code(),
        Some(42),
        "{context}; expected: exec'd replacement launcher exit status 42; actual: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let stderr = server.stderr_text();
    wait_for_stderr_contains(
        &server,
        "accepted moat devshell environment refresh",
        context,
    );
    for line in stderr.lines() {
        crate::harness::assert_log_line_format(line);
    }
    assert_log_lines_timestamp_order(&stderr);
    assert_eq!(
        count_occurrences(
            stderr.as_bytes(),
            b"accepted moat devshell environment refresh"
        ),
        1,
        "{context}; expected: exactly one INFO accepted refresh log; actual stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("INFO moat-server: accepted moat devshell environment refresh"),
        "{context}; expected: INFO accepted refresh log; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("failed to refresh moat devshell environment"),
        "{context}; expected: no failure log on successful refresh; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("shutting down on signal"),
        "{context}; expected: refresh does not use signal shutdown log; actual stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("during shutdown signal 15"),
        "{context}; expected: active command outcome records existing shutdown cleanup; actual stderr: {stderr:?}"
    );
}

#[test]
fn replacement_server_announces_readiness_through_startup_handshake_socket() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server_bin = install_copied_server(&workspace);
    let env_path = find_program_on_path("env")
        .expect("host env command should exist")
        .with_file_name("env");
    let base = encode_base_environment(&[(b"BASE_MARKER".as_slice(), b"base-value".as_slice())]);
    let old_loaded = active_fingerprint_json("old-fingerprint");
    let new_loaded = active_fingerprint_json("new-fingerprint");
    install_fake_launcher(
        &server_bin,
        &format!(
            r#"if [ "${{1-}}" = "--prepare-cache" ]; then
  exit 0
fi
exec {} -i BASE_MARKER=base-value {}={} {}={} {}"#,
            sh_quote(&env_path),
            sh_quote_text(LOADED_ENV),
            sh_quote_text(&new_loaded),
            sh_quote_text(BASE_ENV),
            sh_quote_text(&base),
            sh_quote(&server_bin),
        ),
    );
    let _server = Server::start_program_with(
        &workspace,
        &root,
        &server_bin,
        &[(LOADED_ENV, &old_loaded), (BASE_ENV, &base)],
        Stdio::null(),
    );
    let context = "input: successful refresh replacing the old server";
    let startup_socket = root.join(STARTUP_SOCKET_PATH);
    let listener = UnixListener::bind(&startup_socket)
        .unwrap_or_else(|error| panic!("startup listener {startup_socket:?} failed: {error}"));

    let mut stream = open_control_request(&root, Some("new-fingerprint"));
    let outcome = read_control_response(&mut stream);
    drop(stream);
    assert_eq!(
        outcome,
        TestControlOutcome::RefreshAccepted,
        "{context}; expected: old server accepts refresh after cache preparation"
    );

    let mut ready_stream = accept_with_deadline(&listener, context);
    ready_stream
        .set_nonblocking(false)
        .expect("startup handshake stream should switch to blocking");
    ready_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("startup handshake stream should accept read timeout");
    let mut frame_bytes = Vec::new();
    ready_stream
        .read_to_end(&mut frame_bytes)
        .expect("startup handshake stream should be readable");
    assert_eq!(
        frame_bytes, SERVER_READY_FRAME,
        "{context}; expected: replacement server announces readiness through startup handshake socket"
    );

    let mut second = open_control_request(&root, Some("new-fingerprint"));
    let second_outcome = read_control_response(&mut second);
    drop(second);
    assert_eq!(
        second_outcome,
        TestControlOutcome::Current,
        "{context}; expected: replacement server loaded the new fingerprint"
    );

    let script = workspace.install_script_in(
        &root,
        "after-replacement",
        &host_shell(),
        "printf 'replacement-serving\\n'",
    );
    let output = run_test_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "client should run against replacement server",
    );
    assert_success(
        &output,
        &format!("{context}; expected: replacement server serves forwarded commands"),
    );
    assert_eq!(
        output.stdout, b"replacement-serving\n",
        "{context}; replacement server command stdout mismatch"
    );
}

#[test]
fn server_rejects_malformed_control_request_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server = Server::start(&workspace, &root);
    let context = "input: malformed control request frame payload";

    let responses =
        crate::harness::raw_session(&root, &[frame(wire::KIND_CONTROL_REQUEST, b"\x02")]);
    assert!(
        responses.is_empty(),
        "{context}; expected: no response frames for malformed control request; actual: {responses:?}"
    );
    wait_for_stderr_contains(&server, "malformed frame", context);
    let script = workspace.install_script_in(
        &root,
        "after-malformed-control",
        &host_shell(),
        "printf 'still-serving\\n'",
    );
    let output = run_test_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "client should run after malformed control request",
    );
    assert_success(
        &output,
        &format!("{context}; expected: server keeps serving after malformed control frame"),
    );
    assert_eq!(
        output.stdout, b"still-serving\n",
        "{context}; follow-up command stdout mismatch"
    );
}

#[test]
fn server_rejects_previous_protocol_version_before_control_exchange() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server = Server::start(&workspace, &root);
    let context = format!(
        "input: previous protocol version {} client hello",
        wire::VERSION - 1
    );

    let (mut stream, (kind, payload)) = raw_handshake(&root, wire::VERSION - 1);
    assert_eq!(
        kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected: server hello kind; actual: 0x{kind:02x}"
    );
    assert_eq!(
        payload,
        server_hello_payload(wire::VERSION),
        "{context}; expected: server advertises current version {}; actual: {payload:?}",
        wire::VERSION
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("stream should accept read timeout");
    let mut trailing = Vec::new();
    stream
        .read_to_end(&mut trailing)
        .expect("mismatched connection should close");
    assert!(
        trailing.is_empty(),
        "{context}; expected: server closes before accepting control frames; actual trailing bytes: {trailing:?}"
    );
    wait_until(
        WAIT_TIMEOUT,
        Duration::from_millis(5),
        &format!("{context}; expected: mismatch log within deadline"),
        || {
            let stderr = server.stderr_text();
            if stderr.contains(&format!(
                "client protocol version {} does not match server version {}",
                wire::VERSION - 1,
                wire::VERSION
            )) {
                Ok(())
            } else {
                Err(format!("actual stderr: {stderr:?}"))
            }
        },
    );
}
