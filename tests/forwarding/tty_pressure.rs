//! `tty_pressure` forwarding integration tests for TTY flow control,
//! liveness, cleanup, output draining, and server logging under pressure.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::harness::{
    POLL_INTERVAL, PanicRelease, ProcessGuard, SERVER_READ_TIMEOUT, Server, WAIT_TIMEOUT,
    assert_contains, assert_log_lines_timestamp_order, assert_not_contains, assert_success,
    bind_fake_server, client, collect_data, decode_exit_status_payload, exit_status_payload, frame,
    host_shell, process_exists, process_stat, raw_handshake, raw_session, read_pid_file,
    read_test_frame, server_handshake_on_stream, signal_test_process, tty_command_payload,
    wait_for_path, wait_for_path_within, wait_for_server_exit, wait_for_stderr_contains,
    wait_until_process_gone, zombie_children_of,
};
use crate::pty_harness::{Pty, spawn_with_pty};
use crate::support::polling::wait_until;
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

fn server_pty_fds(server_pid: u32) -> Vec<String> {
    let mut fds = Vec::new();
    let Ok(entries) = fs::read_dir(format!("/proc/{server_pid}/fd")) else {
        return fds;
    };
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy().into_owned();
        if target == "/dev/ptmx" || target.starts_with("/dev/pts/") {
            fds.push(target);
        }
    }
    fds.sort();
    fds
}

fn wait_for_no_server_pty_fds(server: &Server, context: &str) {
    let wait_context = format!(
        "{context}; input: server pid {}; expected no open PTY descriptors",
        server.pid()
    );
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let fds = server_pty_fds(server.pid());
        if fds.is_empty() {
            Ok(())
        } else {
            Err(format!("actual open PTY descriptors: {fds:?}"))
        }
    });
}

#[test]
fn server_shutdown_terminates_reaps_and_releases_pty_while_output_is_credit_blocked() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-shutdown-credit-blocked",
        &host_shell(),
        &format!(
            r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > started
head -c {} /dev/zero | tr '\0' a"#,
            wire::OUTPUT_BYTES_OVER_WINDOW
        ),
    );
    let mut server = Server::start(&workspace, &root);
    let context = "input: raw TTY command blocked on output credit, then server shutdown";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");
    wait_for_path(&root.join("started"), context);

    let mut received = Vec::new();
    while received.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read initial TTY output")
            .expect("server must send initial TTY output up to the credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "{context}; expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        received.extend_from_slice(&payload);
    }
    assert_eq!(
        received.len(),
        wire::INITIAL_CREDIT,
        "{context}; expected exactly the initial credit window before blocking; actual bytes: {}",
        received.len()
    );

    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(6),
        &format!("{context}; expected shutdown not to hang on blocked output credit"),
    );

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server shutdown exit 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; shutdown must terminate and reap the TTY command process"),
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        &format!("{context}; shutdown must terminate and reap the TTY command background group"),
    );
    drop(stream);
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let stderr = server.stderr_text();
    assert_contains(
        stderr.as_bytes(),
        "shutting down on signal 15",
        &format!("{context}; expected shutdown signal log"),
    );
    assert_log_lines_timestamp_order(&stderr);
    assert!(
        !stderr.contains("failed to start") && !stderr.contains("internal failure"),
        "{context}; shutdown cleanup should not log spurious failures; actual stderr: {stderr:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks initial window, blocking, replenishment, and exit"
)]
fn server_bounds_tty_output_to_initial_credit_until_client_grants_more() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let source = root.join("tty-output.bin");
    let token = b"TTY-OUTPUT-SECRET-148";
    let mut payload = token.to_vec();
    payload.extend(
        (0..(wire::OUTPUT_BYTES_OVER_WINDOW - token.len()))
            .map(|index| u8::try_from((index * 29 + 7) % 94 + 32).expect("pattern byte fits u8")),
    );
    fs::write(&source, &payload).expect("test should write TTY output source");
    let script =
        workspace.install_script_in(&root, "tty-output-window", &host_shell(), "cat \"$1\"");
    let server = Server::start(&workspace, &root);
    let context = "input: raw TTY command producing output beyond the credit window";
    let (mut stream, (hello_kind, _)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes(), source.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");

    let mut received = Vec::new();
    while received.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read TTY output")
            .expect("server must send output up to the initial credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "{context}; expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        received.extend_from_slice(&payload);
    }
    assert_eq!(
        received.len(),
        wire::INITIAL_CREDIT,
        "{context}; expected exactly the initial credit window before blocking; actual bytes: {}",
        received.len()
    );

    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("raw stream should accept short read timeout");
    match read_test_frame(&mut stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!(
            "{context}; expected no frame after credit exhaustion; actual read result: {other:?}"
        ),
    }
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("raw stream should restore read timeout");

    stream
        .write_all(&frame(
            wire::KIND_CREDIT,
            &u32::try_from(wire::INITIAL_CREDIT)
                .expect("initial credit fits in u32")
                .to_le_bytes(),
        ))
        .expect("raw credit frame should be writable");

    let exit_code = loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after credit grant")
            .expect("server must send exit status after credited TTY output");
        match kind {
            wire::KIND_STDOUT_DATA => received.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "{context}; expected normal exit status after output; actual kind: {status_kind}"
                );
                break value;
            }
            wire::KIND_STDERR_DATA => {
                panic!("{context}; TTY mode must not emit stderr data frames")
            }
            other => panic!("{context}; unexpected frame kind 0x{other:02x} after credit grant"),
        }
    };
    assert_eq!(
        exit_code, 0,
        "{context}; expected exit code 0 after draining output; actual: {exit_code}"
    );
    assert_eq!(
        received,
        payload,
        "{context}; expected complete ordered TTY output; actual length: {}, expected length: {}",
        received.len(),
        payload.len()
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        token,
        &format!("{context}; terminal output must not reach server logs"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks initial TTY input window, blocking, replenishment, and recorded bytes"
)]
fn server_bounds_tty_input_to_credit_and_resumes_when_child_reads() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let recorded = root.join("recorded-tty-input.bin");
    let total = wire::INITIAL_CREDIT + 96 * 1024;
    let token = b"TTY-INPUT-SECRET-148";
    let mut input_payload = token.to_vec();
    input_payload.extend(
        (0..(total - token.len()))
            .map(|index| u8::try_from((index * 37 + 11) % 94 + 32).expect("pattern byte fits u8")),
    );
    let script = workspace.install_script_in(
        &root,
        "tty-input-window",
        &host_shell(),
        r#"stty raw -echo
: > started
while [ ! -e go ]; do sleep 0.01; done
head -c "$1" > "$2""#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw TTY client sends stdin beyond initial credit while child is blocked";

    let (mut stream, (hello_kind, _)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    let total_arg = total.to_string();
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[
                    script.as_os_str().as_bytes(),
                    total_arg.as_bytes(),
                    recorded.as_os_str().as_bytes(),
                ],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");
    wait_for_path(&root.join("started"), context);

    for chunk in input_payload[..wire::INITIAL_CREDIT].chunks(wire::MAX_PAYLOAD) {
        stream
            .write_all(&frame(wire::KIND_STDIN_DATA, chunk))
            .expect("stdin frames up to initial credit should be writable");
    }
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("raw stream should accept short read timeout");
    match read_test_frame(&mut stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!(
            "{context}; expected no credit grant while PTY input is blocked; actual read result: {other:?}"
        ),
    }
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("raw stream should restore read timeout");

    fs::write(root.join("go"), b"").expect("test should release child stdin reader");
    let mut sent = wire::INITIAL_CREDIT;
    let mut credit = 0_usize;
    let mut stdout = Vec::new();
    loop {
        let (kind, frame_payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after releasing child reader")
            .expect("server must send credit or exit status after child reads");
        match kind {
            wire::KIND_CREDIT => {
                let bytes: [u8; 4] = frame_payload
                    .try_into()
                    .unwrap_or_else(|_| panic!("{context}; expected 4-byte credit payload"));
                credit = credit.saturating_add(
                    usize::try_from(u32::from_le_bytes(bytes))
                        .expect("credit byte count should fit in usize"),
                );
                while sent < total && credit > 0 {
                    let length = credit.min(total - sent).min(wire::MAX_PAYLOAD);
                    stream
                        .write_all(&frame(
                            wire::KIND_STDIN_DATA,
                            &input_payload[sent..sent + length],
                        ))
                        .expect("credited stdin frame should be writable");
                    sent += length;
                    credit -= length;
                }
            }
            wire::KIND_STDOUT_DATA => stdout.extend_from_slice(&frame_payload),
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&frame_payload),
                    (0, 0),
                    "{context}; expected normal exit status 0 after child reads all input"
                );
                break;
            }
            other => panic!("{context}; unexpected frame kind 0x{other:02x}"),
        }
    }
    assert_eq!(
        sent, total,
        "{context}; expected to send the full payload within granted credit; sent: {sent}, total: {total}"
    );
    assert!(
        stdout.is_empty(),
        "{context}; raw echo was disabled, expected no terminal output; actual: {:?}",
        String::from_utf8_lossy(&stdout)
    );
    let actual = fs::read(&recorded).expect("test should read recorded TTY stdin");
    assert_eq!(
        actual,
        input_payload,
        "{context}; expected byte-exact TTY stdin; actual length: {}, expected length: {}",
        actual.len(),
        input_payload.len()
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        token,
        &format!("{context}; terminal input must not reach server logs"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
}

#[test]
fn tty_exit_status_is_sent_only_after_pending_output_drains() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let source = root.join("pending-tty-output.bin");
    let token = b"TTY-PENDING-EXIT-148";
    let mut payload = token.to_vec();
    payload.extend(
        (0..(40_000 - token.len()))
            .map(|index| u8::try_from((index * 31 + 13) % 94 + 32).expect("pattern byte fits u8")),
    );
    fs::write(&source, &payload).expect("test should write pending TTY output");
    let script = workspace.install_script_in(
        &root,
        "tty-pending-exit",
        &host_shell(),
        "cat \"$1\"\nexit 7",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY command with pending output then exit 7";
    let response = raw_session(
        &root,
        &[frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes(), source.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        )],
    );

    let exit_index = response
        .iter()
        .position(|(kind, _)| *kind == wire::KIND_EXIT_STATUS)
        .unwrap_or_else(|| {
            panic!("{context}; expected exit status frame; actual frames: {response:?}")
        });
    assert_eq!(
        exit_index,
        response.len() - 1,
        "{context}; expected exit status frame after all output; actual frames: {response:?}"
    );
    assert!(
        response[..exit_index]
            .iter()
            .all(|(kind, _)| *kind == wire::KIND_STDOUT_DATA),
        "{context}; expected only stdout data before exit status; actual frames: {response:?}"
    );
    let output = collect_data(&response, wire::KIND_STDOUT_DATA);
    assert_eq!(
        output,
        payload,
        "{context}; expected complete pending output before exit status; actual length: {}, expected length: {}",
        output.len(),
        payload.len()
    );
    let (status_kind, value) = decode_exit_status_payload(&response[exit_index].1);
    assert_eq!(
        (status_kind, value),
        (0, 7),
        "{context}; expected exit status code 7; actual: ({status_kind}, {value})"
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        token,
        &format!("{context}; terminal output must not reach server logs"),
    );
    wait_for_stderr_contains(
        &server,
        "exited with status 7",
        &format!("{context}; expected normal command outcome log"),
    );
}

#[test]
fn tty_signal_result_is_sent_only_after_pending_output_drains() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let source = root.join("pending-signal-output.bin");
    let token = b"TTY-PENDING-SIGNAL-148";
    let mut payload = token.to_vec();
    payload.extend(
        (0..(32_000 - token.len()))
            .map(|index| u8::try_from((index * 17 + 3) % 94 + 32).expect("pattern byte fits u8")),
    );
    fs::write(&source, &payload).expect("test should write pending signal output");
    let script = workspace.install_script_in(
        &root,
        "tty-pending-signal",
        &host_shell(),
        "cat \"$1\"\nkill -TERM $$",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY command with pending output then SIGTERM to itself";
    let response = raw_session(
        &root,
        &[frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes(), source.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        )],
    );

    let exit_index = response
        .iter()
        .position(|(kind, _)| *kind == wire::KIND_EXIT_STATUS)
        .unwrap_or_else(|| {
            panic!("{context}; expected exit status frame; actual frames: {response:?}")
        });
    assert_eq!(
        exit_index,
        response.len() - 1,
        "{context}; expected signal result after all output; actual frames: {response:?}"
    );
    let output = collect_data(&response, wire::KIND_STDOUT_DATA);
    assert_eq!(
        output,
        payload,
        "{context}; expected complete pending output before signal result; actual length: {}, expected length: {}",
        output.len(),
        payload.len()
    );
    let (status_kind, value) = decode_exit_status_payload(&response[exit_index].1);
    assert_eq!(
        (status_kind, value),
        (
            1,
            u32::try_from(libc::SIGTERM).expect("SIGTERM fits in u32")
        ),
        "{context}; expected signal status SIGTERM; actual: ({status_kind}, {value})"
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        token,
        &format!("{context}; terminal output must not reach server logs"),
    );
    wait_for_stderr_contains(
        &server,
        "terminated by signal 15",
        &format!("{context}; expected signal command outcome log"),
    );
}

#[test]
fn tty_master_hangup_ends_output_cleanly_and_still_reports_exit() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-master-hangup",
        &host_shell(),
        r"printf 'TTY-HANGUP-MARKER-148'
exec 0<&- 1>&- 2>&-
sleep 0.2
exit 0",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY command closes all PTY slave streams before exiting";
    let response = raw_session(
        &root,
        &[frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        )],
    );

    let exit_index = response
        .iter()
        .position(|(kind, _)| *kind == wire::KIND_EXIT_STATUS)
        .unwrap_or_else(|| {
            panic!(
                "{context}; expected exit status frame after hangup; actual frames: {response:?}"
            )
        });
    assert_eq!(
        exit_index,
        response.len() - 1,
        "{context}; expected exit status after hangup output; actual frames: {response:?}"
    );
    let output = collect_data(&response, wire::KIND_STDOUT_DATA);
    assert_contains(
        &output,
        "TTY-HANGUP-MARKER-148",
        &format!("{context}; expected output written before PTY hangup"),
    );
    let (status_kind, value) = decode_exit_status_payload(&response[exit_index].1);
    assert_eq!(
        (status_kind, value),
        (0, 0),
        "{context}; expected normal exit status 0 after PTY hangup; actual: ({status_kind}, {value})"
    );
    assert!(
        response
            .iter()
            .all(|(kind, _)| *kind == wire::KIND_STDOUT_DATA || *kind == wire::KIND_EXIT_STATUS),
        "{context}; PTY hangup must end output cleanly without error frames; actual frames: {response:?}"
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"TTY-HANGUP-MARKER-148",
        &format!("{context}; terminal output must not reach server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"ERROR",
        &format!("{context}; PTY hangup must not log an error"),
    );
    assert_not_contains(
        &server_stderr,
        b"failed",
        &format!("{context}; PTY hangup must not log a failure"),
    );
    wait_for_stderr_contains(
        &server,
        "exited with status 0",
        &format!("{context}; expected normal command outcome log"),
    );
}

#[test]
fn tty_client_answers_probes_and_backpressures_while_pty_output_is_blocked() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let output_length = wire::INITIAL_CREDIT * 2 + 1234;
    let script = workspace.install_script_in(
        &root,
        "tty-blocked-output-liveness",
        &host_shell(),
        &format!(
            r"(sleep 2.5; : > liveness-survived) &
: > output-started
head -c {output_length} /dev/zero | tr '\0' a
: > output-done
wait"
        ),
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );
    let context = "input: TTY client stdout PTY not drained while child streams large output";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    wait_for_path(&root.join("output-started"), context);
    wait_for_path_within(
        &root.join("liveness-survived"),
        Duration::from_secs(6),
        &format!("{context}; client must answer server probes while TTY output is credit-blocked"),
    );
    let done_before_drain = root.join("output-done").exists();
    assert!(
        !done_before_drain,
        "{context}; expected child output blocked while client stdout PTY is not drained; actual output-done exists: {done_before_drain}"
    );

    let mut transcript = Vec::new();
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!("{context}; expected all {output_length} bytes after draining PTY master"),
        || {
            pty.read_available(&mut transcript, context);
            if transcript.len() >= output_length {
                Ok(())
            } else {
                Err(format!(
                    "actual drained bytes: {}, first unexpected byte: {:?}",
                    transcript.len(),
                    transcript.iter().find(|byte| **byte != b'a')
                ))
            }
        },
    );
    let output = child.wait_for(
        WAIT_TIMEOUT,
        &format!("{context}; moat client should exit after output drains"),
    );

    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        transcript.len(),
        output_length,
        "{context}; expected exactly {output_length} bytes of terminal output; actual: {}",
        transcript.len()
    );
    let unexpected = transcript.iter().position(|byte| *byte != b'a');
    assert!(
        unexpected.is_none(),
        "{context}; expected all 'a' terminal output bytes; actual first mismatch at {unexpected:?}"
    );
    wait_for_path(
        &root.join("output-done"),
        &format!("{context}; child must resume after output drains"),
    );
    let server_stderr = server.stderr_text();
    assert!(
        !server_stderr.contains("liveness timeout"),
        "{context}; live client probes must prevent liveness timeout; actual server stderr: {server_stderr:?}"
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
    wait_for_no_server_pty_fds(&server, context);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fake-server workflow verifies TTY command frame, stdin window, blocking, pong, and exit"
)]
fn tty_client_answers_probe_while_tty_stdin_credit_is_blocked() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake TTY server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake TTY server expected command frame kind 0x{:02x}; actual: 0x{kind:02x}",
            wire::KIND_COMMAND
        );
        assert!(
            payload.len() >= 5,
            "input: client TTY command payload; expected at least 5 terminal bytes; actual length: {}",
            payload.len()
        );
        let terminal = &payload[payload.len() - 5..];
        assert_eq!(
            terminal[0], 1,
            "input: client command frame from PTY; expected TTY flag 1; actual: {}",
            terminal[0]
        );

        let mut received = 0_usize;
        while received < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake TTY server should read stdin frame")
                .expect("client must send TTY stdin data up to initial credit");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected TTY stdin data frame; actual kind: 0x{kind:02x}"
            );
            received += payload.len();
        }
        assert_eq!(
            received,
            wire::INITIAL_CREDIT,
            "client must send exactly the initial TTY stdin credit window; actual bytes: {received}"
        );
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("fake server stream should accept short read timeout");
        match read_test_frame(&mut stream) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Ok(Some((kind, payload))) => panic!(
                "client sent data beyond the granted TTY stdin credit: kind 0x{kind:02x}, {} bytes",
                payload.len()
            ),
            other => panic!(
                "expected TTY client to block on stdin credit; actual read result: {other:?}"
            ),
        }
        stream
            .set_read_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake server stream should restore read timeout");

        stream
            .write_all(&frame(wire::KIND_PROBE, &[]))
            .expect("fake server should probe while TTY stdin is credit-blocked");
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake TTY server should read probe response")
            .expect("client must answer probe while TTY stdin is credit-blocked");
        match kind {
            wire::KIND_PONG => {
                assert!(
                    payload.is_empty(),
                    "input: TTY probe response; expected empty pong; actual: {payload:?}"
                );
            }
            wire::KIND_STDIN_DATA => panic!(
                "client sent TTY stdin data beyond granted credit: {} bytes",
                payload.len()
            ),
            other => {
                panic!("unexpected TTY client frame kind 0x{other:02x} while waiting for pong")
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(6)))
            .expect("fake server should send exit status after pong");
    });

    let context = "input: TTY client with PTY stdin sends exactly initial credit plus one byte";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = spawn_with_pty(command, &pty, context);
    pty.write_all(&vec![b'b'; wire::INITIAL_CREDIT + 1], context);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    fake.join()
        .expect("fake TTY stdin probe server should finish without panicking");
    assert_eq!(
        output.status.code(),
        Some(6),
        "{context}; expected exit status 6 from fake server; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn tty_client_stdin_producer_backpressures_and_preserves_bytes() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let recorded = root.join("recorded-client-tty-input.bin");
    let go = root.join("go");
    let total = wire::INITIAL_CREDIT * 2 + 1234;
    let token = b"TTY-CLIENT-INPUT-SECRET-148";
    let mut input_payload = token.to_vec();
    input_payload.extend(
        (0..(total - token.len()))
            .map(|index| u8::try_from((index * 37 + 11) % 94 + 32).expect("pattern byte fits u8")),
    );
    let script = workspace.install_script_in(
        &root,
        "tty-client-input-backpressure",
        &host_shell(),
        r#"stty raw -echo
: > started
while [ ! -e "$1" ]; do sleep 0.01; done
head -c "$2" > "$3""#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: real TTY client stdin producer blocked while remote child is not reading";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    let total_arg = total.to_string();
    command
        .current_dir(&root)
        .arg(&script)
        .arg(&go)
        .arg(&total_arg)
        .arg(&recorded);
    let child = spawn_with_pty(command, &pty, context);

    wait_for_path(&root.join("started"), context);
    thread::scope(|scope| {
        let (done_tx, done_rx) = mpsc::channel();
        let writer_pty = &pty;
        let payload_ref = &input_payload;
        scope.spawn(move || {
            writer_pty.write_all(payload_ref, context);
            let _ = done_tx.send(());
        });
        match done_rx.recv_timeout(Duration::from_millis(300)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) => panic!(
                "{context}; stdin producer completed before remote child read input; expected flow-control backpressure"
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{context}; stdin producer disappeared before reporting completion")
            }
        }
        fs::write(&go, b"").expect("test should release remote child input reader");
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|error| {
                panic!(
                    "{context}; stdin producer should complete after child starts reading: {error}"
                )
            });
    });

    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = fs::read(&recorded).expect("test should read recorded client TTY stdin");
    assert_eq!(
        actual,
        input_payload,
        "{context}; expected byte-exact TTY stdin; actual length: {}, expected length: {}",
        actual.len(),
        input_payload.len()
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        token,
        &format!("{context}; terminal input must not reach server logs"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
    wait_for_no_server_pty_fds(&server, context);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies TTY process-group limits, missed probes, cleanup, PTY release, and recovery"
)]
fn tty_liveness_timeout_terminates_process_group_and_releases_pty() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-liveness-pgroup",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
while :; do sleep 0.05; done"#,
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-liveness",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );
    let context = "input: raw TTY command that never answers liveness probes";

    let (mut stream, (hello_kind, _)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");
    wait_for_path(&root.join("child.pid"), context);
    wait_for_path(&root.join("bg.pid"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    let child_stat = process_stat(child_pid)
        .unwrap_or_else(|| panic!("{context}; expected /proc/{child_pid}/stat for TTY command"));
    assert_eq!(
        child_stat.pgrp, child_pid,
        "{context}; expected TTY command pid {child_pid} to lead its own process group; actual pgid: {}",
        child_stat.pgrp
    );
    let background_stat = process_stat(background_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{background_pid}/stat for TTY background member")
    });
    assert_eq!(
        background_stat.pgrp, child_pid,
        "{context}; expected TTY background pid {background_pid} to share group {child_pid}; actual pgid: {}",
        background_stat.pgrp
    );

    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("raw stream should accept read timeout");
    let (probe_kind, probe_payload) = read_test_frame(&mut stream)
        .expect("raw TTY client should read liveness probe")
        .expect("liveness probe must arrive");
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "{context}; expected probe frame; actual kind: 0x{probe_kind:02x}"
    );
    assert!(
        probe_payload.is_empty(),
        "{context}; expected empty probe payload; actual: {probe_payload:?}"
    );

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
            "{context}; expected server to close connection after missed pong; actual: {other:?}"
        ),
    };
    assert!(
        closed,
        "{context}; expected closed connection after liveness timeout"
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(5),
        &format!("{context}; liveness timeout must terminate the TTY command"),
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(5),
        &format!("{context}; liveness timeout must terminate TTY background group member"),
    );
    wait_for_stderr_contains(
        &server,
        "liveness timeout",
        &format!("{context}; expected liveness timeout outcome log"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
    wait_for_no_server_pty_fds(&server, context);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        &format!("{context}; follow-up command after TTY liveness timeout"),
    );
    assert_success(&output, &format!("{context}; server must keep serving"));
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; expected follow-up stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn tty_liveness_timeout_cleanup_does_not_hang_on_escaped_slave_holder() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-liveness-escaped-slave",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
printf '%s\n' "$$" > child.pid
while :; do sleep 0.05; done"#,
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-liveness-escaped",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );
    let context = "input: raw TTY command times out with escaped descendant holding PTY slave";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");
    wait_for_path(&root.join("child.pid"), context);
    wait_for_path(&root.join("daemon.pid"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    let daemon_stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped TTY descendant")
    });
    assert_eq!(
        daemon_stat.pgrp, daemon_pid,
        "{context}; expected escaped daemon {daemon_pid} to lead its own process group; actual pgid: {}",
        daemon_stat.pgrp
    );

    wait_for_stderr_contains(
        &server,
        "liveness timeout",
        &format!("{context}; liveness timeout cleanup must finish without hanging on PTY slave"),
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; liveness timeout must terminate and reap the TTY command"),
    );
    assert!(
        process_exists(daemon_pid),
        "{context}; escaped setsid daemon {daemon_pid} should remain alive after liveness timeout as in byte-stream mode; actual process_exists: {}",
        process_exists(daemon_pid)
    );
    wait_for_no_server_pty_fds(&server, context);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        &format!("{context}; follow-up command after escaped-slave liveness timeout"),
    );
    assert_success(&output, &format!("{context}; server must keep serving"));
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; expected follow-up stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );

    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(4),
        &format!("{context}; server must reap escaped descendant after it exits"),
    );
}

#[test]
fn tty_disconnect_during_credit_blocked_output_terminates_and_releases_pty() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "tty-credit-blocked-disconnect",
        &host_shell(),
        &format!(
            r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > started
head -c {} /dev/zero | tr '\0' a
while [ ! -e release ]; do sleep 0.05; done"#,
            wire::OUTPUT_BYTES_OVER_WINDOW
        ),
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-disconnect",
        &host_shell(),
        "printf 'still-serving\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw TTY client disconnects while output is credit-blocked";

    let (mut stream, (hello_kind, _)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &tty_command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command frame should be writable");
    wait_for_path(&root.join("started"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    let mut received = Vec::new();
    while received.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw TTY client should read initial output")
            .expect("server must send initial output up to the credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "{context}; expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        received.extend_from_slice(&payload);
    }

    drop(stream);
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; disconnect must terminate and reap the TTY command"),
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        &format!("{context}; disconnect must terminate TTY background group member"),
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!("{context}; expected disconnect cleanup log"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
    wait_for_no_server_pty_fds(&server, context);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        &format!("{context}; follow-up command after TTY disconnect"),
    );
    assert_success(&output, &format!("{context}; server must keep serving"));
    assert_eq!(
        output.stdout,
        b"still-serving\n",
        "{context}; expected follow-up stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn tty_disconnect_cleanup_does_not_hang_on_escaped_slave_holder() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "tty-disconnect-escaped-slave",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release ]; do sleep 0.05; done"#,
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-disconnect-escaped",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY client disconnects while escaped descendant holds PTY slave";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let running_client = spawn_with_pty(command, &pty, context);

    wait_for_path(&root.join("started"), context);
    wait_for_path(&root.join("daemon.pid"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    let daemon_stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped TTY descendant")
    });
    assert_eq!(
        daemon_stat.pgrp, daemon_pid,
        "{context}; expected escaped daemon {daemon_pid} to lead its own process group; actual pgid: {}",
        daemon_stat.pgrp
    );

    running_client.kill();
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; command group must be terminated promptly on disconnect"),
    );
    assert!(
        process_exists(daemon_pid),
        "{context}; escaped setsid daemon {daemon_pid} should remain alive after disconnect as in byte-stream mode; actual process_exists: {}",
        process_exists(daemon_pid)
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!(
            "{context}; disconnect cleanup must finish without hanging on inherited PTY slave"
        ),
    );
    wait_for_no_server_pty_fds(&server, context);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        &format!("{context}; follow-up command after escaped-slave disconnect"),
    );
    assert_success(&output, &format!("{context}; server must keep serving"));
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; expected follow-up stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );

    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(4),
        &format!("{context}; server must reap escaped descendant after it exits"),
    );
}

#[test]
fn tty_server_shutdown_relays_signal_drains_output_and_cleans_process_group() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-shutdown-command",
        &host_shell(),
        r#"trap 'printf "pty-term-cleanup-148"; : > received; exit 0' TERM
printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > started
while :; do sleep 0.05; done"#,
    );
    let mut server = Server::start(&workspace, &root);
    let context = "input: active TTY command during server SIGTERM shutdown";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let client_child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    wait_for_path(&root.join("started"), context);
    wait_for_path(&root.join("child.pid"), context);
    wait_for_path(&root.join("bg.pid"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(6),
        &format!("{context}; expected server shutdown after TTY command cleanup"),
    );
    let client_output = client_child.wait_for(
        WAIT_TIMEOUT,
        &format!("{context}; TTY client should receive cleanup output and exit"),
    );
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"pty-term-cleanup-148", context);

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server exit 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    assert_success(&client_output, context);
    assert!(
        client_output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&client_output.stderr)
    );
    assert_contains(
        &transcript,
        "pty-term-cleanup-148",
        &format!("{context}; expected trap output drained before exit result"),
    );
    assert_eq!(
        fs::read(root.join("received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; expected TTY command trap to receive shutdown signal"
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; shutdown must terminate and reap the TTY command"),
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        &format!("{context}; shutdown must terminate TTY background group member"),
    );
    let stderr = server.stderr_text();
    assert_contains(
        stderr.as_bytes(),
        "shutting down on signal 15",
        &format!("{context}; expected shutdown log"),
    );
    assert_contains(
        stderr.as_bytes(),
        "during shutdown signal 15",
        &format!("{context}; expected shutdown signal in TTY command outcome"),
    );
    assert_not_contains(
        stderr.as_bytes(),
        b"pty-term-cleanup-148",
        &format!("{context}; terminal output must not reach server logs"),
    );
    assert_log_lines_timestamp_order(&stderr);
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket removed"
    );
}

#[test]
fn tty_server_shutdown_cleans_escaped_descendant_holding_pty_slave() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-shutdown-escaped-daemon",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
printf 'parent-done-148'"#,
    );
    let mut server = Server::start(&workspace, &root);
    let context = "input: escaped TTY descendant holds PTY slave across command exit and shutdown";
    let pty = Pty::open(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let client_child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    let client_output = client_child.wait_for(
        WAIT_TIMEOUT,
        &format!("{context}; command must exit even though escaped descendant holds PTY slave"),
    );
    assert_success(&client_output, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"parent-done-148", context);
    assert_contains(
        &transcript,
        "parent-done-148",
        &format!("{context}; expected parent output before exiting"),
    );
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    assert!(
        process_exists(daemon_pid),
        "{context}; escaped setsid daemon {daemon_pid} should remain alive after command exit"
    );
    let daemon_stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped TTY descendant")
    });
    assert_eq!(
        daemon_stat.ppid,
        server.pid(),
        "{context}; expected escaped daemon reparented to server pid {}; actual ppid: {}",
        server.pid(),
        daemon_stat.ppid
    );
    wait_for_no_server_pty_fds(&server, context);

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(8),
        &format!("{context}; expected shutdown cleanup of escaped TTY descendant"),
    );

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server exit 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(4),
        &format!("{context}; server shutdown must terminate escaped TTY descendant"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children; actual: {:?}",
        zombie_children_of(server.pid())
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket removed"
    );
    let stderr = server.stderr_text();
    assert_contains(
        stderr.as_bytes(),
        "escaped descendant processes required server cleanup:",
        &format!("{context}; expected escaped-descendant cleanup intervention log"),
    );
    assert_not_contains(
        stderr.as_bytes(),
        b"parent-done-148",
        &format!("{context}; terminal output must not reach server logs"),
    );
    assert_log_lines_timestamp_order(&stderr);
}
