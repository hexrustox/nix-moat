//! `probes` forwarding integration tests.

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::harness::{
    POLL_INTERVAL, ProcessGuard, Server, WAIT_TIMEOUT, assert_exit_code, assert_log_line_format,
    assert_success, bind_fake_server, client, client_hello_payload, command_payload,
    connect_with_timeout, controlled_pipe, decode_exit_status_payload, exit_status_payload, frame,
    frame_header, host_shell, raw_handshake, read_command_on_stream, read_pid_file,
    read_test_frame, server_handshake_on_stream, server_hello_payload, wait_for_path,
    wait_for_path_within, wait_for_stderr_contains, wait_for_stderr_occurrences,
    wait_until_process_gone, zombie_children_of,
};
use crate::support::polling::wait_until;
use crate::support::process::{
    ChildIo, OutputTarget, RunningChild, StdinInput, run_command, run_command_with_stdin,
};
use crate::support::workspace::Workspace;
use crate::wire;

fn spawn_stalled_handshake_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let mut stream = connect_with_timeout(&root);
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("stalled handshake stream should accept read timeout");
        let started = Instant::now();
        stream
            .write_all(&frame_header(wire::KIND_CLIENT_HELLO, 20))
            .expect("stalled handshake header should be writable");
        wait_for_stream_close(&mut stream, &context);
        started.elapsed()
    })
}

fn spawn_stalled_command_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let (mut stream, _) = raw_handshake(&root, wire::VERSION);
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("stalled command stream should accept read timeout");
        let started = Instant::now();
        let mut partial = frame_header(wire::KIND_COMMAND, 10);
        partial.extend_from_slice(b"ab");
        stream
            .write_all(&partial)
            .expect("stalled command bytes should be writable");
        wait_for_stream_close(&mut stream, &context);
        started.elapsed()
    })
}

fn spawn_slow_drip_request_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let mut stream = connect_with_timeout(&root);
        let started = Instant::now();
        let hello = frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        );
        for byte in &hello {
            if stream.write_all(&[*byte]).is_err() {
                return started.elapsed();
            }
            thread::sleep(Duration::from_millis(200));
        }
        let response = read_test_frame(&mut stream)
            .expect("slow-drip client should read server hello")
            .expect("server must send hello after a complete slow-drip handshake");
        assert_eq!(
            response.0,
            wire::KIND_SERVER_HELLO,
            "{context}; input: slow-drip handshake; expected: server hello kind 0x{:02x}; actual kind: 0x{:02x}",
            wire::KIND_SERVER_HELLO,
            response.0
        );
        let command = frame(wire::KIND_COMMAND, &[0_u8; 64]);
        for byte in &command {
            if stream.write_all(&[*byte]).is_err() {
                return started.elapsed();
            }
            thread::sleep(Duration::from_millis(200));
        }
        started.elapsed()
    })
}

fn wait_for_stream_close(stream: &mut UnixStream, context: &str) {
    let mut buffer = [0_u8; 64];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(bytes) => panic!(
                "{context}; expected server to close stalled connection without frames; actual {bytes} bytes"
            ),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => panic!(
                "{context}; failed reading stalled connection while waiting for close: {error}"
            ),
        }
    }
}

#[test]
fn server_rejects_malformed_probe_timeout_at_startup_with_operational_log() {
    for value in [
        "abc",
        "-1",
        "1.5",
        "999999999999999999999999999999999999999",
    ] {
        let workspace = Workspace::new();
        let root = workspace.create_project("project");
        let mut server = Server::spawn_with(
            &workspace,
            &root,
            &[("__NIX_MOAT_PROBE_TIMEOUT", value)],
            Stdio::null(),
        );
        let context = format!("input: __NIX_MOAT_PROBE_TIMEOUT={value:?}");
        let status = wait_until(
            Duration::from_secs(5),
            POLL_INTERVAL,
            &format!("{context}; expected server to fail startup within 5s"),
            || match server.child.try_wait() {
                Ok(Some(status)) => Ok(status),
                Ok(None) => Err(format!("still running; stderr: {:?}", server.stderr_text())),
                Err(error) => panic!("{context}; status read error: {error}"),
            },
        );
        assert!(
            !status.success(),
            "{context}; expected nonzero exit status; actual: {status:?}, stderr: {:?}",
            server.stderr_text()
        );
        let stderr = server.stderr_text();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "{context}; expected one startup failure line; actual stderr: {stderr:?}"
        );
        assert_log_line_format(lines[0]);
        assert!(
            lines[0].contains("ERROR moat-server: failed to start moat server:")
                && lines[0].contains(
                    "read probe timeout configuration: invalid probe timeout: expected a non-negative integer number of seconds"
                ),
            "{context}; expected operational startup failure log with specific validation cause; actual stderr: {stderr:?}"
        );
        assert!(
            !stderr.contains("__NIX_MOAT_PROBE_TIMEOUT")
                && !stderr.contains(&format!(" {value}"))
                && !stderr.contains(&format!("'{value}'"))
                && !stderr.contains(&format!("\"{value}\"")),
            "{context}; startup log must not include environment names or values; actual stderr: {stderr:?}"
        );
        assert!(
            !server.socket.exists() && !root.join(".nix-moat").exists(),
            "{context}; expected socket {:?} and .nix-moat absent after invalid probe timeout; actual socket exists: {}, .nix-moat exists: {}",
            server.socket,
            server.socket.exists(),
            root.join(".nix-moat").exists()
        );
    }
}

#[test]
fn server_rejects_empty_probe_timeout_at_startup_before_filesystem_work() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let mut server = Server::spawn_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "")],
        Stdio::null(),
    );
    let context = "input: zero-byte __NIX_MOAT_PROBE_TIMEOUT";
    let status = wait_until(
        Duration::from_secs(5),
        POLL_INTERVAL,
        &format!("{context}; expected server to fail startup within 5s"),
        || match server.child.try_wait() {
            Ok(Some(status)) => Ok(status),
            Ok(None) => Err(format!("still running; stderr: {:?}", server.stderr_text())),
            Err(error) => panic!("{context}; status read error: {error}"),
        },
    );
    assert!(
        !status.success(),
        "{context}; expected nonzero exit status; actual: {status:?}, stderr: {:?}",
        server.stderr_text()
    );
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "{context}; expected one startup failure line; actual stderr: {stderr:?}"
    );
    assert_log_line_format(lines[0]);
    assert!(
        lines[0].contains("ERROR moat-server: failed to start moat server:")
            && lines[0].contains("read probe timeout configuration: value is empty"),
        "{context}; expected uniform empty-value startup failure log; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("__NIX_MOAT_PROBE_TIMEOUT"),
        "{context}; startup log must not include environment names; actual stderr: {stderr:?}"
    );
    assert!(
        !server.socket.exists() && !root.join(".nix-moat").exists(),
        "{context}; expected socket {:?} and .nix-moat absent after empty probe timeout; actual socket exists: {}, .nix-moat exists: {}",
        server.socket,
        server.socket.exists(),
        root.join(".nix-moat").exists()
    );
}

#[test]
fn server_removes_probe_timeout_from_forwarded_command_environment() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-owned-environment",
        &host_shell(),
        concat!(
            "printf 'timeout=%s\\n' \"${__NIX_MOAT_PROBE_TIMEOUT-unset}\"\n",
            "printf 'unowned=%s\\n' \"${__NIX_MOAT_CLIENT_CONFIG-unset}\"\n",
        ),
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[
            ("__NIX_MOAT_PROBE_TIMEOUT", "1"),
            ("__NIX_MOAT_CLIENT_CONFIG", "server-inherited"),
        ],
        Stdio::null(),
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run against server with probe timeout",
    );
    let context = "input: server started with __NIX_MOAT_PROBE_TIMEOUT=1 and unowned __NIX_MOAT_CLIENT_CONFIG";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"timeout=unset\nunowned=server-inherited\n",
        "{context}; expected server-owned probe timeout removed and unowned variable kept; actual stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn server_ignores_legacy_namespace_probe_timeout() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "legacy-probe-noop", &host_shell(), "exit 0");
    let _server = Server::start_with(
        &workspace,
        &root,
        &[
            ("NIX_MOAT_PROBE_TIMEOUT", "not-a-number"),
            ("NIX_MOAT_CLIENT_CONFIG", "legacy-inherited"),
        ],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run against server started with legacy variables",
    );
    assert_success(
        &output,
        "input: server started with malformed legacy probe timeout; expected legacy name ignored and default timeout used",
    );
}

#[test]
fn server_probes_idle_connection_after_default_ten_seconds_when_probe_timeout_unset() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "default-timeout-cat", &host_shell(), "exec cat");
    let _server = Server::start(&workspace, &root);
    let (mut stream, _) = raw_handshake(&root, wire::VERSION);
    let started = Instant::now();
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("raw stream should accept default timeout read timeout");

    let (probe_kind, probe_payload) = read_test_frame(&mut stream)
        .expect("raw client should read default idle probe")
        .expect("server with unset probe timeout must send an idle probe");
    let elapsed = started.elapsed();
    let context = "input: __NIX_MOAT_PROBE_TIMEOUT unset; idle session with exec cat";
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "{context}; expected probe frame after default probe timeout; actual kind: 0x{probe_kind:02x}"
    );
    assert!(
        probe_payload.is_empty(),
        "{context}; expected empty probe payload; actual: {probe_payload:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(9),
        "{context}; expected probe not before the 10s default timeout; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "{context}; expected probe within the 15s read window; actual elapsed: {elapsed:?}"
    );

    stream
        .write_all(&frame(wire::KIND_STDIN_EOF, &[]))
        .expect("raw stdin EOF frame should be writable");
    stream
        .write_all(&frame(wire::KIND_PONG, &[]))
        .expect("raw pong frame should be writable");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("raw stream should accept short read timeout");
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after default-timeout probe")
            .expect("server must send exit status after stdin EOF");
        match kind {
            wire::KIND_PROBE => {
                stream
                    .write_all(&frame(wire::KIND_PONG, &[]))
                    .expect("raw client should answer probe");
            }
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "{context}; expected normal exit status kind; actual: {status_kind}"
                );
                assert_eq!(
                    value, 0,
                    "{context}; expected cat exit status 0; actual: {value}"
                );
                break;
            }
            other => {
                panic!(
                    "{context}; unexpected server frame kind 0x{other:02x} after default-timeout probe"
                );
            }
        }
    }
}

#[test]
fn server_sends_probe_after_connection_is_idle_for_probe_timeout() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "idle-cat", &host_shell(), "exec cat");
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );
    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: raw handshake; expected server hello kind; actual: {hello_kind:?}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "input: raw handshake; expected matching server hello payload; actual: {hello_payload:?}"
    );
    let started = Instant::now();
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("raw stream should accept read timeout");

    let (probe_kind, probe_payload) = read_test_frame(&mut stream)
        .expect("raw client should read idle probe")
        .expect("idle server must send a probe frame");
    let elapsed = started.elapsed();
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "input: idle session with probe timeout 1s; expected probe frame; actual kind: 0x{probe_kind:02x}"
    );
    assert!(
        probe_payload.is_empty(),
        "input: idle probe; expected empty payload; actual: {probe_payload:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "input: probe timeout 1s; expected probe not before ~1s; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "input: probe timeout 1s; expected probe within 5s; actual elapsed: {elapsed:?}"
    );

    stream
        .write_all(&frame(wire::KIND_STDIN_EOF, &[]))
        .expect("raw stdin EOF frame should be writable");
    let exit_code = loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after probe")
            .expect("server must send exit status after stdin EOF");
        match kind {
            wire::KIND_PROBE => {
                stream
                    .write_all(&frame(wire::KIND_PONG, &[]))
                    .expect("raw client should answer probe");
            }
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "input: idle cat before stdin EOF; expected normal exit status kind; actual: {status_kind}"
                );
                break value;
            }
            other => {
                panic!("input: idle cat after probe; unexpected server frame kind 0x{other:02x}")
            }
        }
    };
    assert_eq!(
        exit_code, 0,
        "input: idle cat terminated by stdin EOF; expected exit code 0; actual: {exit_code:?}"
    );
}

#[test]
fn server_terminates_process_group_when_client_misses_probe() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "liveness-pgroup",
        &host_shell(),
        "echo $$ > child.pid\nsleep 30 >/dev/null 2>&1 &\necho $! > bg.pid\nwait",
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );
    let (mut stream, _) = raw_handshake(&root, wire::VERSION);
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("child.pid"), "liveness command should start");
    wait_for_path(
        &root.join("bg.pid"),
        "liveness background command should start",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "liveness direct child");
    let background_pid = read_pid_file(&root.join("bg.pid"), "liveness background child");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("raw stream should accept read timeout");
    let (probe_kind, _) = read_test_frame(&mut stream)
        .expect("raw client should read liveness probe")
        .expect("liveness probe must arrive");
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "input: idle command with timeout 1s; expected first frame to be probe; actual kind: 0x{probe_kind:02x}"
    );

    let after_probe = Instant::now();
    let closed = match read_test_frame(&mut stream) {
        Ok(None) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            true
        }
        other => panic!(
            "input: missing pong after probe; expected server to close connection; actual: {other:?}"
        ),
    };
    let elapsed = after_probe.elapsed();
    assert!(
        closed,
        "input: missing pong after probe; expected: closed connection (true); actual closed: {closed}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "input: missing pong after probe timeout 1s; expected another full timeout before closing; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "input: missing pong after probe timeout 1s; expected close within 4s; actual elapsed: {elapsed:?}"
    );

    wait_until_process_gone(
        background_pid,
        Duration::from_secs(5),
        "missing pong must terminate background process group member",
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(5),
        "missing pong must terminate direct child",
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: missing pong cleanup; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
    wait_for_stderr_contains(
        &server,
        "liveness timeout",
        "server must log liveness timeout cleanup",
    );
}

#[test]
fn live_client_answers_probes_while_stdout_blocked_and_survives() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let source = root.join("blocked-liveness-output.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 2 + 1234))
        .map(|index| u8::try_from((index * 19 + 5) % 251).expect("pattern byte fits u8"))
        .collect();
    fs::write(&source, &payload).expect("test should write blocked output source");
    let script = workspace.install_script_in(
        &root,
        "stdout-blocked-liveness",
        &host_shell(),
        concat!(
            ": > output.started\n",
            "(sleep 2.5; : > liveness-survived) &\n",
            "cat \"$1\"\n",
            "wait\n"
        ),
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );

    let pipe = controlled_pipe("blocked stdout liveness probe");
    let mut stdout = pipe.reader;
    let stdout_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script).arg(&source);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Stdio(Stdio::from(stdout_writer)),
            stderr: OutputTarget::Capture,
        },
        "moat client should spawn",
    );
    drop(command);
    wait_for_path(
        &root.join("output.started"),
        "blocked-output liveness command should start",
    );
    wait_for_path_within(
        &root.join("liveness-survived"),
        Duration::from_secs(6),
        "client must answer probes while stdout is blocked so command survives past 2 probe intervals",
    );

    let mut actual = Vec::new();
    stdout
        .read_to_end(&mut actual)
        .expect("test should drain blocked client stdout");
    let output = child.wait_for(
        WAIT_TIMEOUT,
        "moat client should finish after stdout drains",
    );
    assert_success(
        &output,
        "input: client survived probes with blocked stdout then drained",
    );
    assert_eq!(
        actual,
        payload,
        "input: {} blocked stdout bytes; expected complete ordered payload; actual length: {}",
        payload.len(),
        actual.len()
    );
    assert!(
        output.stderr.is_empty(),
        "input: blocked stdout liveness; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_answers_probe_while_stdin_credit_blocked() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        let mut received = 0_usize;
        while received < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read stdin frame")
                .expect("client must send stdin data up to initial credit");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data frame; actual kind: 0x{kind:02x}"
            );
            received += payload.len();
        }
        assert_eq!(
            received,
            wire::INITIAL_CREDIT,
            "client must stop stdin data at initial credit before probe; actual: {received:?}"
        );
        stream
            .write_all(&frame(wire::KIND_PROBE, &[]))
            .expect("fake server should probe while stdin is credit-blocked");
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read client pong")
            .expect("client must answer probe while stdin is credit-blocked");
        match kind {
            wire::KIND_PONG => assert!(
                payload.is_empty(),
                "input: stdin-blocked probe response; expected empty pong; actual: {payload:?}"
            ),
            wire::KIND_STDIN_DATA => panic!(
                "client sent stdin data beyond granted credit: {} bytes",
                payload.len()
            ),
            other => {
                panic!("unexpected client frame kind 0x{other:02x} while waiting for pong")
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(6)))
            .expect("fake server should send exit status after pong");
    });

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let output = run_command_with_stdin(
        &mut command,
        StdinInput::Bytes(vec![b'b'; 256 * 16 * 1024]),
        "moat client should exit after fake server exit frame",
    );
    fake.join()
        .expect("fake stdin-blocked probe server should finish");
    assert_exit_code(
        &output,
        6,
        "input: probe while stdin credit-blocked then exit 6",
    );
    assert!(
        output.stderr.is_empty(),
        "input: stdin-blocked probe; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one concurrent workflow checks fixed handshake and command timeouts for enabled and disabled probing"
)]
fn handshake_and_command_read_timeouts_are_fixed_ten_seconds_independent_of_probe_config() {
    let disabled_workspace = Workspace::new();
    let disabled_root = disabled_workspace.create_project("project");
    let disabled_server = Server::start_with(
        &disabled_workspace,
        &disabled_root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "0")],
        Stdio::null(),
    );
    let enabled_workspace = Workspace::new();
    let enabled_root = enabled_workspace.create_project("project");
    let enabled_server = Server::start_with(
        &enabled_workspace,
        &enabled_root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );

    for (root, label) in [
        (&disabled_root, "probe disabled"),
        (&enabled_root, "probe timeout 1s"),
    ] {
        let mut clean = connect_with_timeout(root);
        clean
            .shutdown(Shutdown::Write)
            .expect("clean EOF test connection should half-close");
        let mut response = Vec::new();
        clean
            .read_to_end(&mut response)
            .expect("clean EOF test connection should close");
        assert!(
            response.is_empty(),
            "input: {label} clean EOF before any byte; expected empty response; actual: {response:?}"
        );
    }

    let disabled_handshake =
        spawn_stalled_handshake_close(&disabled_root, "input: probe disabled incomplete handshake");
    let disabled_command = spawn_stalled_command_close(
        &disabled_root,
        "input: probe disabled incomplete command frame",
    );
    let enabled_handshake = spawn_stalled_handshake_close(
        &enabled_root,
        "input: probe timeout 1s incomplete handshake",
    );
    let enabled_command = spawn_stalled_command_close(
        &enabled_root,
        "input: probe timeout 1s incomplete command frame",
    );
    let slow_drip_workspace = Workspace::new();
    let slow_drip_root = slow_drip_workspace.create_project("project");
    let slow_drip_server = Server::start_with(
        &slow_drip_workspace,
        &slow_drip_root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "0")],
        Stdio::null(),
    );
    let slow_drip = spawn_slow_drip_request_close(
        &slow_drip_root,
        "input: probe disabled slow-drip handshake and command frame",
    );

    let idle_script = disabled_workspace.install_script_in(
        &disabled_root,
        "no-probe-cat",
        &host_shell(),
        "exec cat",
    );
    let (mut idle_stream, _) = raw_handshake(&disabled_root, wire::VERSION);
    idle_stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[idle_script.as_os_str().as_bytes()],
                disabled_root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("idle command frame should be writable");
    idle_stream
        .set_read_timeout(Some(Duration::from_millis(10_600)))
        .expect("idle stream should accept long read timeout");
    let idle_started = Instant::now();
    match read_test_frame(&mut idle_stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        Ok(Some((kind, payload))) => panic!(
            "input: __NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected no probe; actual frame kind 0x{kind:02x} with {} bytes",
            payload.len()
        ),
        Ok(None) => panic!(
            "input: __NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected connection open; actual closed"
        ),
        Err(error) => panic!(
            "input: __NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected no probe; actual error: {error}"
        ),
    }
    let idle_elapsed = idle_started.elapsed();
    assert!(
        idle_elapsed >= Duration::from_millis(10_300),
        "input: __NIX_MOAT_PROBE_TIMEOUT=0; expected no probe through 10s default interval; actual wait: {idle_elapsed:?}"
    );
    idle_stream
        .write_all(&frame(wire::KIND_STDIN_EOF, &[]))
        .expect("idle stdin EOF frame should be writable");
    idle_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("idle stream should restore read timeout");
    loop {
        let (kind, payload) = read_test_frame(&mut idle_stream)
            .expect("idle stream should read exit status")
            .expect("idle cat should exit after stdin EOF");
        match kind {
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "input: idle cat with probing disabled; expected exit status 0; actual: {:?}",
                    decode_exit_status_payload(&payload)
                );
                break;
            }
            wire::KIND_PROBE => {
                idle_stream
                    .write_all(&frame(wire::KIND_PONG, &[]))
                    .expect("idle stream should answer unexpected post-wait probe");
            }
            other => {
                panic!("input: idle cat with probing disabled; unexpected frame kind 0x{other:02x}")
            }
        }
    }

    for (handle, label) in [
        (disabled_handshake, "probe disabled incomplete handshake"),
        (disabled_command, "probe disabled incomplete command frame"),
        (enabled_handshake, "probe timeout 1s incomplete handshake"),
        (enabled_command, "probe timeout 1s incomplete command frame"),
        (
            slow_drip,
            "probe disabled slow-drip handshake and command frame",
        ),
    ] {
        let elapsed = handle
            .join()
            .unwrap_or_else(|_| panic!("input: {label}; stalled-connection watcher panicked"));
        assert!(
            elapsed >= Duration::from_secs(8),
            "input: {label}; expected fixed 10s total deadline not shortened by probe config; actual elapsed: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(14),
            "input: {label}; expected fixed 10s total deadline to close connection promptly; actual elapsed: {elapsed:?}"
        );
    }
    wait_for_stderr_contains(
        &slow_drip_server,
        "read timed out waiting for command or control request frame",
        "input: probe disabled slow-drip handshake and command frame; expected deadline timeout log",
    );

    for (server, label) in [
        (&disabled_server, "probe disabled server"),
        (&enabled_server, "probe timeout 1s server"),
    ] {
        wait_for_stderr_occurrences(
            server,
            b"read timed out waiting for",
            2,
            &format!("input: {label}; expected both handshake and command read timeouts logged"),
        );
        let stderr = server.stderr_text();
        let rejected: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("rejected connection:"))
            .collect();
        assert_eq!(
            rejected.len(),
            2,
            "input: {label}; expected exactly the two timeout rejections and silent clean EOF; actual stderr: {stderr:?}"
        );
        assert!(
            rejected
                .iter()
                .all(|line| { line.contains("rejected connection: read timed out waiting for") }),
            "input: {label}; expected timeout rejections only; actual stderr: {stderr:?}"
        );
    }
}
