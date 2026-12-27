//! `tty` forwarding integration tests.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

use crate::harness::{
    Server, WAIT_TIMEOUT, assert_contains, assert_empty_stdout, assert_exit_code,
    assert_not_contains, assert_success, bind_fake_server, client, collect_data, frame, host_shell,
    raw_exit_code, raw_handshake, raw_session, read_test_frame, server_handshake_on_stream,
    server_hello_payload, tty_command_payload, wait_for_stderr_contains, window_size_payload,
};
use crate::pty_harness::Pty;
use crate::support::process::{ChildIo, OutputTarget, RunningChild, StdinInput, run_command};
use crate::support::workspace::Workspace;
use crate::wire;

fn spawn_with_pty(mut command: Command, pty: &Pty, context: &str) -> RunningChild {
    let stdin = pty.slave_stdio(context);
    let stdout = pty.slave_stdio(context);
    RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(stdin),
            stdout: OutputTarget::Stdio(stdout),
            stderr: OutputTarget::Capture,
        },
        context,
    )
}

fn apply_open_file_limit(command: &mut Command, limit: libc::rlim_t) {
    use std::os::unix::process::CommandExt;

    let configure_limit = move || {
        let rlimit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        // SAFETY: `rlimit` is a valid initialized limit structure and
        // `RLIMIT_NOFILE` is a valid resource identifier.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const rlimit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the pre-exec closure only calls async-signal-safe libc functions
    // and captures a plain integer limit.
    unsafe {
        command.pre_exec(configure_limit);
    }
}

#[test]
fn client_automatically_runs_command_in_pty_with_terminal_streams_and_merged_output() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-tty",
        &host_shell(),
        concat!(
            "for fd in 0 1 2; do\n",
            "  if [ -t \"$fd\" ]; then printf 'tty%s ' \"$fd\"; else printf 'notty%s ' \"$fd\"; fi\n",
            "done\n",
            "printf 'out-marker'\n",
            "printf 'err-marker' >&2",
        ),
    );
    let server = Server::start(&workspace, &root);
    let context = "input: stdin and stdout attached to a test PTY";
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    let output = child.wait_for(WAIT_TIMEOUT, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"err-marker", context);

    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &transcript,
        "tty0 tty1 tty2 ",
        &format!("{context}; all child standard streams must be terminals"),
    );
    assert_contains(
        &transcript,
        "out-marker",
        &format!("{context}; child stdout must reach terminal output"),
    );
    assert_contains(
        &transcript,
        "err-marker",
        &format!("{context}; child stderr must merge into terminal output"),
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"out-marker",
        &format!("{context}; terminal output must not reach server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"err-marker",
        &format!("{context}; merged terminal error output must not reach server logs"),
    );
}

#[test]
fn tty_session_applies_initial_terminal_size_before_child_executes() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "report-terminal-size",
        &host_shell(),
        "printf 'size='; stty size",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: test PTY configured to 37 rows by 91 columns";
    let pty = Pty::open(context);
    pty.set_window_size(37, 91, context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    let output = child.wait_for(WAIT_TIMEOUT, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"size=37 91", context);

    assert_success(&output, context);
    assert_contains(
        &transcript,
        "size=37 91",
        &format!("{context}; child must observe the client's initial terminal dimensions"),
    );
    assert!(
        server.stderr_bytes().is_empty()
            || !String::from_utf8_lossy(&server.stderr_bytes()).contains("37 91"),
        "{context}; terminal dimensions and output must not be logged; actual server stderr: {:?}",
        server.stderr_text()
    );
}

#[test]
fn tty_session_uses_remote_line_discipline_and_echo() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "read-one-line",
        &host_shell(),
        "IFS= read -r line\nprintf 'GOT:%s' \"$line\"",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw local PTY sends editable line then newline";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    pty.set_raw(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    // Workflow: send a line whose erase character is interpreted remotely.
    pty.write_all(b"abX\x7f\n", context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"GOT:ab", context);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    pty.restore_termios(&saved_termios, context);
    assert_success(&output, context);
    assert_contains(
        &transcript,
        "abX",
        &format!("{context}; remote PTY must echo terminal input"),
    );
    assert_contains(
        &transcript,
        "GOT:ab",
        &format!("{context}; remote line discipline must apply the erase character"),
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"abX",
        &format!("{context}; terminal input must not reach server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"GOT:ab",
        &format!("{context}; terminal output must not reach server logs"),
    );
}

#[test]
fn tty_session_mirrors_exit_status_after_output_drains() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-exit-status",
        &host_shell(),
        "printf 'before-tty-exit'\nexit 7",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: command prints then exits 7 in TTY mode";
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    let output = child.wait_for(WAIT_TIMEOUT, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"before-tty-exit", context);

    assert_exit_code(&output, 7, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &transcript,
        "before-tty-exit",
        &format!("{context}; pending terminal output must drain before exit status"),
    );
}

#[test]
fn tty_session_mirrors_terminating_signal_after_output_drains() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-signal",
        &host_shell(),
        "printf 'before-tty-signal'\nkill -TERM $$",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: command prints then terminates itself with SIGTERM in TTY mode";
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    let output = child.wait_for(WAIT_TIMEOUT, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"before-tty-signal", context);

    assert_eq!(
        output.status.signal(),
        Some(libc::SIGTERM),
        "{context}; expected client terminated by SIGTERM; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &transcript,
        "before-tty-signal",
        &format!("{context}; pending terminal output must drain before signal mirroring"),
    );
}

#[test]
fn non_tty_client_keeps_separate_streams_and_non_terminal_checks() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-non-tty",
        &host_shell(),
        concat!(
            "for fd in 0 1 2; do\n",
            "  if [ -t \"$fd\" ]; then printf 'tty%s ' \"$fd\"; else printf 'notty%s ' \"$fd\"; fi\n",
            "done\n",
            "printf 'out-marker'\n",
            "printf 'err-marker' >&2",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: piped stdin/stdout/stderr with no TTY";

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        context,
    );

    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"notty0 notty1 notty2 out-marker",
        "{context}; expected non-terminal stdout stream with only stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.stderr,
        b"err-marker",
        "{context}; expected separate stderr stream; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_rejects_stderr_frame_in_tty_session() {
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
        let rows = u16::from_le_bytes([terminal[1], terminal[2]]);
        let cols = u16::from_le_bytes([terminal[3], terminal[4]]);
        assert_eq!(
            (rows, cols),
            (21, 77),
            "input: test PTY dimensions 21x77; expected command frame rows/cols (21, 77); actual: ({rows}, {cols})"
        );
        stream
            .write_all(&frame(wire::KIND_STDERR_DATA, b"unexpected-stderr"))
            .expect("fake TTY server should send stderr frame");
    });

    let context = "input: fake server sends stderr frame during TTY session";
    let pty = Pty::open(context);
    pty.set_window_size(21, 77, context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = spawn_with_pty(command, &pty, context);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    fake.join()
        .expect("fake TTY stderr frame server should finish");

    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot interpret stderr frame from moat server:",
        &format!("{context}; expected structured TTY stderr-frame diagnostic"),
    );
    assert_contains(
        &output.stderr,
        "stderr frames are not valid in a TTY session",
        &format!("{context}; expected diagnostic naming the TTY-mode restriction"),
    );
}

#[test]
fn server_runs_raw_tty_command_with_initial_size_and_merged_stdout_only() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "raw-tty-command",
        &host_shell(),
        concat!(
            "printf 'out-marker'\n",
            "printf 'err-marker' >&2\n",
            "printf 'size='; stty size",
        ),
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw protocol v2 TTY command with 31x121 terminal";
    let payload = tty_command_payload(
        &[script.as_os_str().as_bytes()],
        root.as_os_str().as_bytes(),
        &[],
        31,
        121,
    );

    let responses = raw_session(&root, &[frame(wire::KIND_COMMAND, &payload)]);

    assert!(
        responses
            .iter()
            .all(|(kind, _)| *kind != wire::KIND_STDERR_DATA),
        "{context}; TTY mode must never emit stderr frames; actual frames: {responses:?}"
    );
    let stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
    assert_contains(
        &stdout,
        "out-marker",
        &format!("{context}; expected child stdout in merged terminal stream"),
    );
    assert_contains(
        &stdout,
        "err-marker",
        &format!("{context}; expected child stderr in merged terminal stream"),
    );
    assert_contains(
        &stdout,
        "size=31 121",
        &format!("{context}; expected initial window size before exec"),
    );
    assert_eq!(
        raw_exit_code(&responses),
        Some(0),
        "{context}; expected exit status 0; actual: {:?}",
        raw_exit_code(&responses)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"out-marker",
        &format!("{context}; terminal output must not be logged"),
    );
    assert_not_contains(
        &server_stderr,
        b"err-marker",
        &format!("{context}; merged terminal stderr must not be logged"),
    );
}

#[test]
fn server_applies_window_size_frame_before_queued_stdin_in_tty_session() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-resize-raw",
        &host_shell(),
        concat!(
            "printf 'size1='; stty size\n",
            "IFS= read -r line\n",
            "printf 'size2='; stty size",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: raw TTY client sends initial size then resize frame before stdin";
    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind; actual: 0x{hello_kind:02x}"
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
        .expect("raw TTY command should be writable");

    let mut responses = Vec::new();
    let mut stdout = Vec::new();
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw TTY client should read initial output")
            .expect("server must send initial terminal output");
        if kind == wire::KIND_STDOUT_DATA {
            stdout.extend_from_slice(&payload);
        }
        responses.push((kind, payload));
        if stdout
            .windows(b"size1=24 80".len())
            .any(|w| w == b"size1=24 80")
        {
            break;
        }
    }

    stream
        .write_all(&frame(wire::KIND_WINDOW_SIZE, &window_size_payload(12, 40)))
        .expect("resize frame should be writable");
    stream
        .write_all(&frame(wire::KIND_STDIN_DATA, b"go\n"))
        .expect("stdin frame after resize should be writable");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("raw TTY write side should shut down");
    loop {
        match read_test_frame(&mut stream) {
            Ok(Some(response)) => {
                if response.0 == wire::KIND_STDOUT_DATA {
                    stdout.extend_from_slice(&response.1);
                }
                responses.push(response);
            }
            Ok(None) => break,
            Err(error) => panic!("{context}; failed reading remaining TTY frames: {error}"),
        }
    }

    assert_contains(
        &stdout,
        "size2=12 40",
        &format!("{context}; window-size frame must update the PTY before following stdin"),
    );
    assert_eq!(
        raw_exit_code(&responses),
        Some(0),
        "{context}; expected exit status 0; actual: {:?}",
        raw_exit_code(&responses)
    );
}

#[test]
fn server_rejects_protocol_v1_client_as_incompatible_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "after-v1-client",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw client hello protocol version 1";

    let (stream, (hello_kind, hello_payload)) = raw_handshake(&root, 1);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "{context}; mismatched client must receive current server version; actual: {hello_payload:?}"
    );
    drop(stream);
    wait_for_stderr_contains(
        &server,
        "client protocol version 1 does not match server version 2",
        &format!("{context}; server must log v2 strict mismatch"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after rejecting protocol v1 client",
    );
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_rejects_invalid_command_tty_flag_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "after-invalid-tty-flag",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: raw command frame with terminal mode flag 2";
    let mut payload = tty_command_payload(
        &[script.as_os_str().as_bytes()],
        root.as_os_str().as_bytes(),
        &[],
        24,
        80,
    );
    let flag_index = payload.len() - 5;
    payload[flag_index] = 2;

    let responses = raw_session(&root, &[frame(wire::KIND_COMMAND, &payload)]);
    assert!(
        responses.is_empty(),
        "{context}; invalid TTY command must close connection without response; actual: {responses:?}"
    );
    wait_for_stderr_contains(
        &server,
        "command frame terminal mode flag is invalid",
        &format!("{context}; server must log malformed TTY flag"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(&output, "server must keep serving after invalid TTY flag");
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_rejects_malformed_window_size_in_tty_session_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let long_script = workspace.install_script_in(
        &root,
        "tty-malformed-window",
        &host_shell(),
        "printf 'running'\nwhile :; do sleep 0.05; done",
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-window-size",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY command followed by malformed window-size frame";
    let command = frame(
        wire::KIND_COMMAND,
        &tty_command_payload(
            &[long_script.as_os_str().as_bytes()],
            root.as_os_str().as_bytes(),
            &[],
            24,
            80,
        ),
    );

    let responses = raw_session(&root, &[command, frame(wire::KIND_WINDOW_SIZE, b"abc")]);
    assert!(
        raw_exit_code(&responses).is_none(),
        "{context}; malformed TTY frame must not deliver exit status; actual responses: {responses:?}"
    );
    wait_for_stderr_contains(
        &server,
        "malformed frame: window size payload length is invalid",
        &format!("{context}; server must log malformed window-size payload safely"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after malformed TTY window-size frame",
    );
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_rejects_misplaced_window_size_frame_in_stream_mode_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let long_script = workspace.install_script_in(
        &root,
        "stream-misplaced-window",
        &host_shell(),
        "printf 'running'\nwhile :; do sleep 0.05; done",
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-misplaced-window",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: stream-mode command followed by window-size frame";

    let responses = raw_session(
        &root,
        &[
            frame(
                wire::KIND_COMMAND,
                &crate::harness::command_payload(
                    &[long_script.as_os_str().as_bytes()],
                    root.as_os_str().as_bytes(),
                    &[],
                ),
            ),
            frame(wire::KIND_WINDOW_SIZE, &window_size_payload(24, 80)),
        ],
    );
    assert!(
        raw_exit_code(&responses).is_none(),
        "{context}; misplaced TTY frame must not deliver exit status; actual responses: {responses:?}"
    );
    wait_for_stderr_contains(
        &server,
        "window size frame is not valid in stream mode",
        &format!("{context}; server must reject window-size frame in stream mode"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after misplaced window-size frame",
    );
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_rejects_sigwinch_signal_frame_in_tty_session_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let long_script = workspace.install_script_in(
        &root,
        "tty-sigwinch-signal",
        &host_shell(),
        "printf 'running'\nwhile :; do sleep 0.05; done",
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-tty-sigwinch",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: TTY command followed by SIGWINCH signal frame";

    let responses = raw_session(
        &root,
        &[
            frame(
                wire::KIND_COMMAND,
                &tty_command_payload(
                    &[long_script.as_os_str().as_bytes()],
                    root.as_os_str().as_bytes(),
                    &[],
                    24,
                    80,
                ),
            ),
            frame(wire::KIND_SIGNAL, &libc::SIGWINCH.to_le_bytes()),
        ],
    );
    assert!(
        raw_exit_code(&responses).is_none(),
        "{context}; signal SIGWINCH frame must not deliver exit status; actual responses: {responses:?}"
    );
    wait_for_stderr_contains(
        &server,
        "SIGWINCH signal frame is not valid in TTY mode",
        &format!("{context}; server must reject signal frame for resize in TTY mode"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after TTY SIGWINCH signal frame",
    );
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_reports_pty_allocation_failure_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "pty-failure-command",
        &host_shell(),
        "printf 'never\\n'",
    );
    let server = Server::start_configured(&workspace, &root, &[], Stdio::null(), |command| {
        apply_open_file_limit(command, 10);
    });
    let context = "input: TTY command when server cannot open PTY slave under fd limit";
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_exit_code(&output, 1, context);
    assert_contains(
        &output.stderr,
        "moat: cannot run '",
        &format!("{context}; PTY allocation failure must use structured runtime diagnostic"),
    );
    wait_for_stderr_contains(
        &server,
        "failed to start: cannot allocate PTY",
        &format!("{context}; server must log PTY allocation failure"),
    );

    let (stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; server must still accept connections after PTY failure; actual kind: 0x{hello_kind:02x}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "{context}; follow-up handshake must carry current protocol version; actual: {hello_payload:?}"
    );
    drop(stream);
}
