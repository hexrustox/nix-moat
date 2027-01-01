//! `tty` forwarding integration tests.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crate::harness::{
    POLL_INTERVAL, PanicRelease, SERVER_READ_TIMEOUT, Server, WAIT_TIMEOUT, assert_contains,
    assert_empty_stdout, assert_exit_code, assert_not_contains, assert_success, bind_fake_server,
    client, collect_data, controlled_pipe, count_occurrences, credit_payload, error_payload,
    exit_status_payload, frame, host_shell, ignore_job_control_signals, process_stat,
    raw_exit_code, raw_handshake, raw_session, read_command_on_stream, read_test_frame,
    server_handshake_on_stream, server_hello_payload, signal_test_process, tty_command_payload,
    wait_for_path, wait_for_stderr_contains, window_size_payload,
};
use crate::pty_harness::{Pty, spawn_with_pty};
use crate::support::polling::wait_until;
use crate::support::process::{
    ChildIo, OutputTarget, RunningChild, StdinInput, run_command, run_command_with_stdin_timeout,
};
use crate::support::workspace::Workspace;
use crate::wire;

fn terminal_is_raw(termios: &libc::termios) -> bool {
    let lflag = termios.c_lflag;
    lflag & (libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN) == 0
}

fn termios_matches(left: &libc::termios, right: &libc::termios) -> bool {
    left.c_iflag == right.c_iflag
        && left.c_oflag == right.c_oflag
        && left.c_cflag == right.c_cflag
        && left.c_lflag == right.c_lflag
        && left.c_cc == right.c_cc
}

fn assert_termios_matches(actual: &libc::termios, expected: &libc::termios, context: &str) {
    assert_eq!(
        actual.c_iflag, expected.c_iflag,
        "{context}; expected saved iflag 0x{:x}; actual: 0x{:x}",
        expected.c_iflag, actual.c_iflag
    );
    assert_eq!(
        actual.c_oflag, expected.c_oflag,
        "{context}; expected saved oflag 0x{:x}; actual: 0x{:x}",
        expected.c_oflag, actual.c_oflag
    );
    assert_eq!(
        actual.c_cflag, expected.c_cflag,
        "{context}; expected saved cflag 0x{:x}; actual: 0x{:x}",
        expected.c_cflag, actual.c_cflag
    );
    assert_eq!(
        actual.c_lflag, expected.c_lflag,
        "{context}; expected saved lflag 0x{:x}; actual: 0x{:x}",
        expected.c_lflag, actual.c_lflag
    );
    assert_eq!(
        actual.c_cc, expected.c_cc,
        "{context}; expected saved control characters; actual: {:?}",
        actual.c_cc
    );
}

fn wait_for_terminal_raw(pty: &Pty, context: &str) {
    let wait_context =
        format!("{context}; expected local PTY to enter raw mode within {WAIT_TIMEOUT:?}");
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let current = pty.termios(context);
        if terminal_is_raw(&current) {
            Ok(())
        } else {
            Err(format!("actual lflag: 0x{:x}", current.c_lflag))
        }
    });
}

fn wait_for_terminal_restored(pty: &Pty, saved: &libc::termios, context: &str) {
    let wait_context =
        format!("{context}; expected local PTY to restore saved termios within {WAIT_TIMEOUT:?}");
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let current = pty.termios(context);
        if termios_matches(&current, saved) {
            Ok(())
        } else {
            Err(format!(
                "actual iflag: 0x{:x}, oflag: 0x{:x}, cflag: 0x{:x}, lflag: 0x{:x}",
                current.c_iflag, current.c_oflag, current.c_cflag, current.c_lflag
            ))
        }
    });
}

fn server_open_fd_count(server: &Server, context: &str) -> usize {
    let path = format!("/proc/{}/fd", server.pid());
    let entries = fs::read_dir(&path).unwrap_or_else(|error| {
        panic!(
            "{context}; expected server file descriptor directory {path} to be readable; actual error: {error}"
        )
    });
    entries
        .map(|entry| {
            entry.unwrap_or_else(|error| {
                panic!(
                    "{context}; expected server file descriptor entry under {path}; actual error: {error}"
                )
            });
        })
        .count()
}

fn wait_for_server_open_fds_at_most(server: &Server, baseline: usize, context: &str) {
    let wait_context = format!(
        "{context}; input: server pid {} open file descriptors; expected: at most {baseline} within {WAIT_TIMEOUT:?}",
        server.pid()
    );
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let count = server_open_fd_count(server, context);
        if count <= baseline {
            Ok(())
        } else {
            Err(format!("actual open file descriptors: {count}"))
        }
    });
}

fn filled_pipe(context: &str) -> (std::fs::File, std::fs::File) {
    let pipe = controlled_pipe(context);
    let fd = pipe.writer.as_raw_fd();
    // SAFETY: `fd` is an open pipe descriptor and `F_GETFL` only reads its
    // status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "{context}; expected F_GETFL success; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `fd` is open and `flags` came from `F_GETFL`; `F_SETFL` adds
    // `O_NONBLOCK` so the test can fill the pipe to capacity.
    let nonblocking = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(
        nonblocking,
        0,
        "{context}; expected nonblocking pipe setup success; actual result: {nonblocking}, error: {}",
        io::Error::last_os_error()
    );
    let filler = [b'x'; 4096];
    let mut filled_bytes = 0_usize;
    loop {
        // SAFETY: `fd` is an open pipe write descriptor and `filler` is a
        // valid readable slice for the supplied length.
        let result = unsafe { libc::write(fd, filler.as_ptr().cast(), filler.len()) };
        if result > 0 {
            filled_bytes +=
                usize::try_from(result).expect("filled pipe byte count should fit in usize");
            continue;
        }
        assert!(
            result != 0,
            "{context}; expected pipe fill progress; actual wrote 0 bytes"
        );
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => break,
            _ => panic!(
                "{context}; expected pipe fill success after {filled_bytes} bytes; actual error: {error}"
            ),
        }
    }
    assert!(
        filled_bytes > 0,
        "{context}; expected filled pipe to contain bytes; actual filled: {filled_bytes}"
    );
    // SAFETY: `fd` is open and `flags` was returned by `F_GETFL`; `F_SETFL`
    // restores the original blocking mode for the spawned client.
    let blocking = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
    assert_eq!(
        blocking,
        0,
        "{context}; expected blocking pipe restore success; actual result: {blocking}, error: {}",
        io::Error::last_os_error()
    );
    (pipe.reader, pipe.writer)
}

fn wait_for_client_state(
    pid: u32,
    description: &str,
    predicate: impl Fn(&str) -> bool,
    context: &str,
) {
    let wait_context = format!(
        "{context}; input: process {pid}; expected state: {description} within {WAIT_TIMEOUT:?}"
    );
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &wait_context,
        || match process_stat(pid).map(|stat| stat.state) {
            Some(state) if predicate(&state) => Ok(()),
            actual => Err(format!("actual process state: {actual:?}")),
        },
    );
}

fn wait_for_file_contains(path: &Path, needle: &str, context: &str) -> String {
    let wait_context = format!(
        "{context}; input: file {path:?}; expected: contains {needle:?} within {WAIT_TIMEOUT:?}"
    );
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &wait_context,
        || match fs::read_to_string(path) {
            Ok(contents) if contents.contains(needle) => Ok(contents),
            Ok(contents) => Err(format!("file contents: {contents:?}")),
            Err(error) => Err(format!("file read error: {error}")),
        },
    )
}

fn configure_controlling_terminal(command: &mut Command) {
    let configure_session = || {
        // SAFETY: `setsid` takes no arguments and creates a new session for
        // the forked client so the PTY slave can become its controlling
        // terminal.
        if unsafe { libc::setsid() } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: stdin is the PTY slave and `TIOCSCTTY` with argument zero
        // makes it this session's controlling terminal.
        if unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the pre-exec closure runs after fork before exec and only calls
    // async-signal-safe libc process and terminal functions.
    unsafe {
        command.pre_exec(configure_session);
    }
}

fn spawn_with_pty_session(mut command: Command, pty: &Pty, context: &str) -> RunningChild {
    configure_controlling_terminal(&mut command);
    spawn_with_pty(command, pty, context)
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
fn tty_session_enters_raw_mode_for_remote_echo_and_restores_on_normal_exit() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "read-line-raw",
        &host_shell(),
        "IFS= read -r line\nprintf 'GOT:%s\\n' \"$line\"",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: cooked local PTY attached to interactive client";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    assert_eq!(
        saved_termios.c_lflag & (libc::ECHO | libc::ICANON | libc::ISIG),
        libc::ECHO | libc::ICANON | libc::ISIG,
        "{context}; precondition expected cooked local PTY with ECHO, ICANON, and ISIG; actual lflag: 0x{:x}",
        saved_termios.c_lflag
    );
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    wait_for_terminal_raw(&pty, context);
    pty.write_all(b"typed-line\n", context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"GOT:typed-line", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);
    pty.read_available(&mut transcript, context);

    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        count_occurrences(&transcript, b"typed-line"),
        2,
        "{context}; expected one remote echo plus one command-output occurrence with no local echo; actual transcript: {:?}",
        String::from_utf8_lossy(&transcript)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after normal exit"),
    );
}

#[test]
fn tty_session_restores_terminal_before_runtime_failure_diagnostic() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let (command_seen_tx, command_seen_rx) = mpsc::channel::<()>();
    let (send_error_tx, send_error_rx) = mpsc::channel::<()>();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        command_seen_tx
            .send(())
            .expect("fake server should report command receipt");
        send_error_rx
            .recv_timeout(WAIT_TIMEOUT)
            .expect("fake server should receive error-frame release");
        stream
            .write_all(&frame(
                wire::KIND_ERROR,
                &error_payload(0, "runtime failure"),
            ))
            .expect("fake server should send runtime error frame");
        let mut discarded = Vec::new();
        let _ = stream.read_to_end(&mut discarded);
    });
    let context = "input: runtime failure in TTY mode while client stderr pipe is full";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let (mut stderr_reader, stderr_writer) = filled_pipe(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(pty.slave_stdio(context)),
            stdout: OutputTarget::Stdio(pty.slave_stdio(context)),
            stderr: OutputTarget::Stdio(Stdio::from(stderr_writer)),
        },
        context,
    );
    drop(command);

    command_seen_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("client should send command frame");
    wait_for_terminal_raw(&pty, context);
    send_error_tx
        .send(())
        .expect("test should release fake server error frame");
    wait_for_terminal_restored(
        &pty,
        &saved_termios,
        &format!("{context}; while failure diagnostic write is blocked"),
    );

    let mut diagnostic = Vec::new();
    stderr_reader
        .read_to_end(&mut diagnostic)
        .expect("test should read blocked failure diagnostic");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    fake.join()
        .expect("fake runtime failure server should finish");

    assert_exit_code(&output, 1, context);
    assert_contains(
        &diagnostic,
        "moat: cannot run '/bin/true': runtime failure",
        &format!("{context}; expected structured runtime diagnostic after terminal restore"),
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after runtime failure"),
    );
}

#[test]
fn tty_session_restores_terminal_before_mirroring_child_signal() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-mirror-signal",
        &host_shell(),
        "printf 'ready-to-signal\\n'\nIFS= read -r _\nkill -TERM $$",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: interactive TTY child terminates itself with SIGTERM";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    wait_for_terminal_raw(&pty, context);
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"ready-to-signal", context);
    pty.write_all(b"\n", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);

    assert_eq!(
        output.status.signal(),
        Some(libc::SIGTERM),
        "{context}; expected client terminated by SIGTERM; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after mirrored signal termination"),
    );
}

#[test]
fn tty_session_restores_terminal_on_self_stop_and_reapplies_raw_on_resume() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-self-stop",
        &host_shell(),
        r#"trap 'printf "tstp\n" >> job.log' TSTP
trap 'printf "cont\n" >> job.log' CONT
: > ready
while [ ! -e stop ]; do :; done"#,
    );
    let _server = Server::start_ignoring_job_control_signals(&workspace, &root);
    let context = "input: SIGTSTP then SIGCONT sent to interactive client";
    let _stop_guard = PanicRelease::new(root.join("stop"));
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    ignore_job_control_signals(&mut command);
    let child = spawn_with_pty(command, &pty, context);
    let pty = pty;
    let client_pid = child.pid();
    wait_for_path(&root.join("ready"), context);
    wait_for_terminal_raw(&pty, context);

    signal_test_process(client_pid, "TSTP");
    wait_for_client_state(
        client_pid,
        "stopped (T)",
        |state| state == "T",
        &format!("{context}; after SIGTSTP"),
    );
    wait_for_file_contains(
        &root.join("job.log"),
        "tstp",
        &format!("{context}; forwarded SIGTSTP must reach child"),
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; while client is stopped"),
    );

    signal_test_process(client_pid, "CONT");
    wait_for_client_state(
        client_pid,
        "running or sleeping after SIGCONT",
        |state| state != "T",
        &format!("{context}; after SIGCONT"),
    );
    wait_for_terminal_raw(&pty, &format!("{context}; after SIGCONT"));
    let job_log = wait_for_file_contains(
        &root.join("job.log"),
        "cont",
        &format!("{context}; forwarded SIGCONT must reach child after resume"),
    );
    assert!(
        job_log.contains("tstp") && job_log.contains("cont"),
        "{context}; expected job log to record forwarded TSTP and CONT; actual: {job_log:?}"
    );

    fs::write(root.join("stop"), b"").expect("test should create stop marker");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after resume and normal exit"),
    );
}

#[test]
fn tty_keyboard_generated_signals_reach_remote_foreground_process_group() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-keyboard-signals",
        &host_shell(),
        r#"trap 'printf "int\n" >> signals.log' INT
trap 'printf "tstp\n" >> signals.log' TSTP
trap 'printf "quit\n" >> signals.log' QUIT
: > ready
while [ ! -e stop ]; do :; done"#,
    );
    let _server = Server::start_ignoring_job_control_signals(&workspace, &root);
    let context = "input: local PTY sends Ctrl-C, Ctrl-Z, and Ctrl-\\ bytes";
    let _stop_guard = PanicRelease::new(root.join("stop"));
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    ignore_job_control_signals(&mut command);
    let child = spawn_with_pty(command, &pty, context);
    let client_pid = child.pid();
    wait_for_path(&root.join("ready"), context);
    wait_for_terminal_raw(&pty, context);
    let signals_log = root.join("signals.log");

    // Workflow: raw keystrokes reach the remote PTY line discipline, which
    // signals the remote foreground process group for each control byte.
    pty.write_all(&[0x03], context);
    wait_for_file_contains(
        &signals_log,
        "int",
        &format!("{context}; Ctrl-C must reach the remote foreground process group"),
    );
    assert!(
        process_stat(client_pid).is_some_and(|stat| stat.state != "T" && stat.state != "Z"),
        "{context}; client must stay alive after keyboard Ctrl-C; actual stat: {:?}",
        process_stat(client_pid).map(|stat| stat.state)
    );

    pty.write_all(&[0x1a], context);
    wait_for_file_contains(
        &signals_log,
        "tstp",
        &format!("{context}; Ctrl-Z must reach the remote foreground process group"),
    );
    assert!(
        process_stat(client_pid).is_some_and(|stat| stat.state != "T" && stat.state != "Z"),
        "{context}; client must not self-stop after keyboard Ctrl-Z; actual stat: {:?}",
        process_stat(client_pid).map(|stat| stat.state)
    );

    pty.write_all(&[0x1c], context);
    wait_for_file_contains(
        &signals_log,
        "quit",
        &format!("{context}; Ctrl-\\ must reach the remote foreground process group"),
    );
    let log = fs::read_to_string(&signals_log).expect("signals log should be readable");
    assert!(
        log.contains("int") && log.contains("tstp") && log.contains("quit"),
        "{context}; expected remote child log to record all keyboard signals; actual: {log:?}"
    );

    fs::write(root.join("stop"), b"").expect("test should create stop marker");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after keyboard signal session"),
    );
}

#[test]
fn tty_external_catchable_signal_is_forwarded_to_child_process_group() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-external-signals",
        &host_shell(),
        r#"trap 'printf "usr1\n" >> external.log' USR1
: > ready
while :; do :; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: external SIGUSR1 and SIGTERM sent to interactive client";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let pty = pty;
    let client_pid = child.pid();
    wait_for_path(&root.join("ready"), context);
    wait_for_terminal_raw(&pty, context);
    let external_log = root.join("external.log");

    signal_test_process(client_pid, "USR1");
    let log = wait_for_file_contains(
        &external_log,
        "usr1",
        &format!("{context}; forwarded SIGUSR1 must reach child in TTY mode"),
    );
    assert!(
        log.contains("usr1"),
        "{context}; expected child log to record external SIGUSR1; actual: {log:?}"
    );
    assert!(
        process_stat(client_pid).is_some_and(|stat| stat.state != "T" && stat.state != "Z"),
        "{context}; client must remain alive after external SIGUSR1; actual stat: {:?}",
        process_stat(client_pid).map(|stat| stat.state)
    );

    signal_test_process(client_pid, "TERM");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGTERM),
        "{context}; expected forwarded SIGTERM to terminate child and mirror to client; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected no diagnostic on mirrored signal; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after external signal termination"),
    );
}

#[test]
fn tty_session_restores_terminal_on_broken_stdout_pipe_before_sigpipe() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-broken-stdout",
        &host_shell(),
        r": > ready
while [ ! -e go ]; do sleep 0.01; done
while :; do printf 'flood\n'; done",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: TTY client with terminal stdin and closed stdout pipe";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let pipe = controlled_pipe(context);
    let stdout_reader = pipe.reader;
    let stdout_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("-t").arg(&script);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(pty.slave_stdio(context)),
            stdout: OutputTarget::Stdio(Stdio::from(stdout_writer)),
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);
    drop(stdout_reader);
    wait_for_path(&root.join("ready"), context);
    wait_for_terminal_raw(&pty, context);
    fs::write(root.join("go"), b"").expect("test should release flooding child");

    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGPIPE),
        "{context}; expected client terminated by SIGPIPE; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected no structured diagnostic on broken stdout; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after SIGPIPE re-raise"),
    );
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
fn client_sends_window_size_frame_on_sigwinch_in_tty_session() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let command_seen = Arc::new(AtomicBool::new(false));
    let fake_command_seen = Arc::clone(&command_seen);
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, _payload) = read_test_frame(&mut stream)
            .expect("fake resize server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake resize server expected command frame kind 0x{:02x}; actual: 0x{kind:02x}",
            wire::KIND_COMMAND
        );
        fake_command_seen.store(true, Ordering::Release);

        let (resize_kind, resize_payload) = read_test_frame(&mut stream)
            .expect("fake resize server should read frame after SIGWINCH")
            .expect("client must send a frame after SIGWINCH");
        assert_eq!(
            resize_kind,
            wire::KIND_WINDOW_SIZE,
            "input: SIGWINCH in TTY mode; expected window-size frame kind 0x{:02x}; actual kind: 0x{resize_kind:02x}",
            wire::KIND_WINDOW_SIZE
        );
        assert_eq!(
            resize_payload.len(),
            4,
            "input: window-size frame; expected 4-byte payload; actual: {resize_payload:?}"
        );
        let rows = u16::from_le_bytes([resize_payload[0], resize_payload[1]]);
        let cols = u16::from_le_bytes([resize_payload[2], resize_payload[3]]);
        assert_eq!(
            (rows, cols),
            (42, 132),
            "input: resized test PTY 42x132; expected resize rows/cols (42, 132); actual: ({rows}, {cols})"
        );
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake resize server should send exit status");
    });

    let context = "input: client resized from 24x80 to 42x132 in TTY mode";
    let pty = Pty::open(context);
    pty.set_window_size(24, 80, context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = spawn_with_pty(command, &pty, context);
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!("{context}; expected fake server to receive command before resize"),
        || {
            if command_seen.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err("command frame not received yet".to_owned())
            }
        },
    );
    pty.set_window_size(42, 132, context);
    signal_test_process(child.pid(), "WINCH");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    fake.join().expect("fake resize server should finish");

    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn resizing_client_terminal_updates_running_command_and_signals_foreground_group() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "resize-running-tty",
        &host_shell(),
        concat!(
            "trap 'printf \"winch\\n\" >> \"$1\"' WINCH\n",
            "printf 'initial='; stty size\n",
            "printf 'ready'\n",
            "while [ ! -e \"$2\" ]; do sleep 0.05; done\n",
            "printf 'final='; stty size",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let winch_log = root.join("winch.log");
    let release = root.join("release");
    let context = "input: client PTY resized from 24x80 to 45x132 while child runs";
    let pty = Pty::open(context);
    pty.set_window_size(24, 80, context);
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg(&script)
        .arg(&winch_log)
        .arg(&release);
    let child = spawn_with_pty_session(command, &pty, context);
    let mut pty = pty;
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"initial=24 80", context);

    // Workflow: resize the client terminal, await the foreground command's
    // SIGWINCH, then let the same child process report its updated size.
    pty.set_window_size(45, 132, context);
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!("{context}; expected child WINCH trap to record signal at {winch_log:?}"),
        || match fs::read_to_string(&winch_log) {
            Ok(contents) if contents.contains("winch") => Ok(()),
            Ok(contents) => Err(format!("winch log contents: {contents:?}")),
            Err(error) => Err(format!("winch log read error: {error}")),
        },
    );
    fs::write(&release, b"").expect("test should create release marker");
    pty.read_until_contains(&mut transcript, b"final=45 132", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);

    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "fake-server workflow checks exhausted stdin credit then client resize while blocked"
)]
fn client_sends_resize_frame_while_stdin_credit_is_exhausted() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let credit_exhausted = Arc::new(AtomicBool::new(false));
    let extra_input_written = Arc::new(AtomicBool::new(false));
    let ready_for_resize = Arc::new(AtomicBool::new(false));
    let server_credit_exhausted = Arc::clone(&credit_exhausted);
    let server_extra_input_written = Arc::clone(&extra_input_written);
    let server_ready_for_resize = Arc::clone(&ready_for_resize);
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake resize server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake resize server expected command frame kind 0x{:02x}; actual: 0x{kind:02x}",
            wire::KIND_COMMAND
        );
        assert!(
            payload.len() >= 5 && payload[payload.len() - 5] == 1,
            "input: client TTY command payload; expected TTY flag 1; actual tail: {:?}",
            payload.get(payload.len().saturating_sub(5)..)
        );

        let mut received = 0_usize;
        while received < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake resize server should read stdin frames")
                .expect("client must forward stdin up to its credit window");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "input: stdin before credit exhaustion; expected stdin data kind 0x{:02x}; actual: 0x{kind:02x}",
                wire::KIND_STDIN_DATA
            );
            received += payload.len();
        }
        assert_eq!(
            received,
            wire::INITIAL_CREDIT,
            "input: client initial stdin credit; expected {} bytes; actual: {received}",
            wire::INITIAL_CREDIT
        );
        server_credit_exhausted.store(true, Ordering::Release);
        wait_until(
            WAIT_TIMEOUT,
            POLL_INTERVAL,
            "fake resize server expected test to supply extra stdin beyond credit",
            || {
                if server_extra_input_written.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err("extra stdin bytes not written yet".to_owned())
                }
            },
        );

        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("fake resize stream should accept short read timeout");
        match read_test_frame(&mut stream) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            other => panic!(
                "input: extra stdin beyond exhausted credit; expected client to block without sending; actual: {other:?}"
            ),
        }
        stream
            .set_read_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake resize stream should restore read timeout");
        server_ready_for_resize.store(true, Ordering::Release);

        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake resize server should read frame after SIGWINCH")
            .expect("client must send a resize frame while input is blocked");
        assert_eq!(
            kind,
            wire::KIND_WINDOW_SIZE,
            "input: SIGWINCH while stdin credit exhausted; expected window-size frame kind 0x{:02x}; actual kind: 0x{kind:02x}",
            wire::KIND_WINDOW_SIZE
        );
        assert_eq!(
            payload,
            window_size_payload(60, 160),
            "input: resized test PTY 60x160; expected window-size payload {:?}; actual: {payload:?}",
            window_size_payload(60, 160)
        );
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(3)))
            .expect("fake resize server should send exit status");
    });

    let context = "input: client fills stdin credit then resizes to 60x160 in TTY mode";
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    pty.set_raw(context);
    pty.set_window_size(24, 80, context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = spawn_with_pty(command, &pty, context);
    pty.write_all(&vec![b'x'; wire::INITIAL_CREDIT], context);
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!("{context}; expected client to exhaust stdin credit"),
        || {
            if credit_exhausted.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err("stdin credit window not exhausted yet".to_owned())
            }
        },
    );
    pty.write_all(&[b'x'; 64], context);
    extra_input_written.store(true, Ordering::Release);
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!("{context}; expected fake server to await resize under backpressure"),
        || {
            if ready_for_resize.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err("fake server not ready for resize check yet".to_owned())
            }
        },
    );
    pty.set_window_size(60, 160, context);
    signal_test_process(child.pid(), "WINCH");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    fake.join().expect("fake resize server should finish");
    pty.restore_termios(&saved_termios, context);

    assert_exit_code(&output, 3, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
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

    let context = "input: fake server sends stderr frame in TTY mode";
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
        "stderr frames are not valid in TTY mode",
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
fn server_applies_partial_initial_tty_dimensions_before_child_starts() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "partial-initial-size",
        &host_shell(),
        "printf 'size='; stty size",
    );
    let _server = Server::start(&workspace, &root);

    for (rows, cols, expected) in [(0_u16, 80_u16, "size=0 80"), (24_u16, 0_u16, "size=24 0")] {
        let context = format!("input: raw TTY command with partial initial size {rows}x{cols}");
        let responses = raw_session(
            &root,
            &[frame(
                wire::KIND_COMMAND,
                &tty_command_payload(
                    &[script.as_os_str().as_bytes()],
                    root.as_os_str().as_bytes(),
                    &[],
                    rows,
                    cols,
                ),
            )],
        );
        let stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
        assert_contains(
            &stdout,
            expected,
            &format!(
                "{context}; expected initial rows and columns to be applied even when one dimension is zero"
            ),
        );
        assert_eq!(
            raw_exit_code(&responses),
            Some(0),
            "{context}; expected exit status 0; actual: {:?}",
            raw_exit_code(&responses)
        );
    }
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
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks resize under output backpressure and then drains and exits"
)]
fn server_applies_window_size_frame_while_output_credit_is_exhausted() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-resize-under-backpressure",
        &host_shell(),
        concat!(
            "trap 'stty size > \"$1\"; : > \"$2\"' WINCH\n",
            ": > \"$3\"\n",
            "head -c 400000 /dev/zero &\n",
            "while [ ! -e \"$4\" ]; do sleep 0.05; done\n",
            "wait\n",
        ),
    );
    let resized = root.join("resized-size");
    let winch_seen = root.join("winch-seen");
    let trap_ready = root.join("trap-ready");
    let release = root.join("release");
    let _server = Server::start(&workspace, &root);
    let context = "input: raw TTY client exhausts output credit then sends resize frame";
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
                &[
                    script.as_os_str().as_bytes(),
                    resized.as_os_str().as_bytes(),
                    winch_seen.as_os_str().as_bytes(),
                    trap_ready.as_os_str().as_bytes(),
                    release.as_os_str().as_bytes(),
                ],
                root.as_os_str().as_bytes(),
                &[],
                24,
                80,
            ),
        ))
        .expect("raw TTY command should be writable");
    wait_for_path(&trap_ready, context);

    let mut output = Vec::new();
    while output.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw TTY client should read initial output")
            .expect("server must send output up to the initial credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "{context}; expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        output.extend_from_slice(&payload);
    }
    assert_eq!(
        output.len(),
        wire::INITIAL_CREDIT,
        "{context}; expected exactly the initial credit window; actual bytes: {}",
        output.len()
    );

    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("raw TTY stream should accept short read timeout");
    match read_test_frame(&mut stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!(
            "{context}; expected no server frames while output credit is exhausted; actual: {other:?}"
        ),
    }
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("raw TTY stream should restore read timeout");

    stream
        .write_all(&frame(
            wire::KIND_WINDOW_SIZE,
            &window_size_payload(33, 111),
        ))
        .expect("resize frame should be writable while output credit is exhausted");
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &format!(
            "{context}; expected child WINCH trap to record resized dimensions and completion marker"
        ),
        || {
            if !winch_seen.exists() {
                return Err(format!("missing WINCH trap marker {winch_seen:?}"));
            }
            match fs::read_to_string(&resized) {
                Ok(contents) if contents.trim() == "33 111" => Ok(()),
                Ok(contents) => Err(format!("resized-size contents: {contents:?}")),
                Err(error) => Err(format!("resized-size read error: {error}")),
            }
        },
    );

    stream
        .write_all(&frame(
            wire::KIND_CREDIT,
            &credit_payload(u32::try_from(wire::INITIAL_CREDIT).expect("credit fits in u32")),
        ))
        .expect("credit frame should be writable after resize");
    fs::write(&release, b"").expect("test should release the shell loop");
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw TTY client should read remaining output")
            .expect("server must deliver exit status after remaining output");
        match kind {
            wire::KIND_STDOUT_DATA => output.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    payload,
                    exit_status_payload(0),
                    "{context}; expected exit status 0; actual payload: {payload:?}"
                );
                break;
            }
            other => panic!("{context}; unexpected frame kind 0x{other:02x} after credit grant"),
        }
    }
    assert_eq!(
        output.len(),
        400_000,
        "{context}; expected all 400000 output bytes after credit grant; actual: {}",
        output.len()
    );
    assert!(
        output.iter().all(|byte| *byte == 0),
        "{context}; expected only zero output bytes; actual nonzero count: {}",
        output.iter().filter(|byte| **byte != 0).count()
    );
}

#[test]
fn server_rejects_window_size_frame_before_command_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let follow_up = workspace.install_script_in(
        &root,
        "after-precommand-window-size",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start(&workspace, &root);
    let context = "input: window-size frame before command frame";

    let responses = raw_session(
        &root,
        &[frame(wire::KIND_WINDOW_SIZE, &window_size_payload(24, 80))],
    );
    assert!(
        responses.is_empty(),
        "{context}; misplaced pre-command resize frame must close without response; actual: {responses:?}"
    );
    wait_for_stderr_contains(
        &server,
        "expected command or control request frame",
        &format!("{context}; server must log rejected pre-command frame"),
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &output,
        "server must keep serving after pre-command window-size frame",
    );
    assert_eq!(
        output.stdout,
        b"served\n",
        "{context}; follow-up command must run; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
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
        &format!(
            "client protocol version 1 does not match server version {}",
            wire::VERSION
        ),
        &format!("{context}; server must log strict version mismatch"),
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
        "window size frame is not valid in byte-stream mode",
        &format!("{context}; server must reject window-size frame in byte-stream mode"),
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
fn server_reports_pty_preparation_failure_and_keeps_serving() {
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
    let context = "input: TTY command when server cannot prepare PTY under fd limit";
    let baseline_open_fds = server_open_fd_count(&server, context);
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let child = spawn_with_pty(command, &pty, context);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_exit_code(&output, 1, context);
    assert_contains(
        &output.stderr,
        "moat: cannot run '",
        &format!("{context}; PTY preparation failure must use structured runtime diagnostic"),
    );
    wait_for_stderr_contains(
        &server,
        "failed to start: cannot prepare PTY",
        &format!("{context}; server must log PTY preparation failure"),
    );
    wait_for_server_open_fds_at_most(
        &server,
        baseline_open_fds,
        &format!("{context}; failed connection must release its file descriptors"),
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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "workflow checks automatic, forced, explicit, non-TTY, and unset host TERM cases"
)]
fn tty_mode_implicitly_forwards_host_term_unless_overridden() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "show-term", &host_shell(), "printf '%s' \"$TERM\"");
    let server = Server::start_with(
        &workspace,
        &root,
        &[("TERM", "MOAT-147-SERVER-TERM")],
        Stdio::null(),
    );
    let context = "input: host TERM in automatic, forced, explicit, and non-TTY modes";

    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .env("TERM", "MOAT-147-HOST-TERM")
        .arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"MOAT-147-HOST-TERM", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, &format!("{context}; automatic TTY"));
    assert!(
        output.stderr.is_empty(),
        "{context}; automatic TTY expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-147-HOST-TERM")
            .arg("--tty")
            .arg(&script),
        "moat client should run",
    );
    assert_success(&output, &format!("{context}; forced TTY"));
    assert_eq!(
        output.stdout,
        b"MOAT-147-HOST-TERM",
        "{context}; forced TTY expected host TERM in child environment; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; forced TTY expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-147-HOST-TERM")
            .arg("-t")
            .arg("-e")
            .arg("TERM=MOAT-147-EXPLICIT-TERM")
            .arg(&script),
        "moat client should run",
    );
    assert_success(&output, &format!("{context}; explicit override"));
    assert_eq!(
        output.stdout,
        b"MOAT-147-EXPLICIT-TERM",
        "{context}; explicit -e TERM must take precedence over implicit host TERM; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; explicit override expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-147-HOST-TERM")
            .arg(&script),
        "moat client should run",
    );
    assert_success(&output, &format!("{context}; non-TTY"));
    assert_eq!(
        output.stdout,
        b"MOAT-147-SERVER-TERM",
        "{context}; non-TTY mode must not implicitly forward host TERM; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; non-TTY expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env_remove("TERM")
            .arg("-t")
            .arg(&script),
        "moat client should run",
    );
    assert_success(&output, &format!("{context}; unset host TERM"));
    assert_eq!(
        output.stdout,
        b"MOAT-147-SERVER-TERM",
        "{context}; unset host TERM must not add a TERM override; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; unset host TERM expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let server_stderr = server.stderr_bytes();
    for token in [
        b"MOAT-147-HOST-TERM".as_slice(),
        b"MOAT-147-EXPLICIT-TERM".as_slice(),
        b"MOAT-147-SERVER-TERM".as_slice(),
    ] {
        assert_not_contains(
            &server_stderr,
            token,
            &format!(
                "{context}; server logs must not include TERM value {:?}",
                String::from_utf8_lossy(token)
            ),
        );
    }
}

#[test]
fn tty_mode_honors_cwd_and_raw_environment_overrides() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let subdir = root.join("nested").join("tty-work");
    fs::create_dir_all(&subdir).expect("nested TTY working directory should be creatable");
    let script = workspace.install_script_in(
        &root,
        "inspect-tty-cwd-env",
        &host_shell(),
        "pwd -P\nprintf 'env=%s\\n' \"$MOAT_TTY_MODE_ENV\"",
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: TTY mode with --cwd relative path and -e environment override";
    let pty = Pty::open(context);
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg("--cwd")
        .arg("nested/tty-work")
        .arg("-e")
        .arg("MOAT_TTY_MODE_ENV=from-tty-override")
        .arg(&script);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"env=from-tty-override", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);

    let expected_cwd = fs::canonicalize(&subdir).expect("nested cwd should canonicalize");
    assert_success(&output, context);
    assert_contains(
        &transcript,
        &expected_cwd.to_string_lossy(),
        &format!("{context}; expected child cwd {expected_cwd:?} in terminal output"),
    );
    assert_contains(
        &transcript,
        "env=from-tty-override",
        &format!("{context}; expected raw environment override in child environment"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_forced_tty_with_piped_stdin_delivers_eof_once_and_drains_output() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-stdin-eof",
        &host_shell(),
        concat!(
            "if [ -t 0 ]; then printf 'TTY-IN '; fi\n",
            "cat\n",
            "printf 'AFTER-EOF'",
        ),
    );
    let server = Server::start(&workspace, &root);
    let context = "input: -t with piped stdin then client stdin EOF";

    let output = run_command_with_stdin_timeout(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("-t")
            .arg(&script),
        StdinInput::Bytes(b"piped-line\n".to_vec()),
        WAIT_TIMEOUT,
        context,
    );

    assert_success(&output, context);
    assert_contains(
        &output.stdout,
        "TTY-IN ",
        &format!("{context}; forced TTY must run the child on a PTY"),
    );
    assert_contains(
        &output.stdout,
        "piped-line",
        &format!("{context}; child must receive piped stdin before EOF"),
    );
    assert_contains(
        &output.stdout,
        "AFTER-EOF",
        &format!("{context}; child must observe EOF and drain output after it"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"piped-line",
        &format!("{context}; terminal input must not reach server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"AFTER-EOF",
        &format!("{context}; terminal output must not reach server logs"),
    );
}

#[test]
fn client_forced_tty_with_piped_stdin_uses_remote_current_veof() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "change-veof",
        &host_shell(),
        concat!(
            "stty eof '^X'\n",
            ": > \"$1\"\n",
            "cat > \"$2\"\n",
            "printf 'AFTER-CURRENT-VEOF'",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: -t with piped stdin after child changes remote VEOF to ^X";
    let ready = root.join("veof-ready");
    let recorded = root.join("veof-recorded");
    let pipe = controlled_pipe(context);
    let mut stdin_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg("-t")
        .arg(&script)
        .arg(&ready)
        .arg(&recorded);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(Stdio::from(pipe.reader)),
            stdout: OutputTarget::Capture,
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);
    wait_for_path(&ready, context);
    stdin_writer
        .write_all(b"first-chunk\n")
        .unwrap_or_else(|error| panic!("{context}; failed to write piped stdin: {error}"));
    drop(stdin_writer);

    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert_contains(
        &output.stdout,
        "AFTER-CURRENT-VEOF",
        &format!("{context}; client stdin EOF must use the PTY's current VEOF character"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = fs::read(&recorded).expect("test should read recorded TTY stdin");
    assert_eq!(
        actual,
        b"first-chunk\n",
        "{context}; child must receive piped bytes before EOF; actual: {:?}",
        String::from_utf8_lossy(&actual)
    );
}

#[test]
fn server_ignores_tty_stdin_frames_after_eof_and_drains_output() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "record-tty-stdin",
        &host_shell(),
        concat!("cat > \"$1\"\n", "printf 'AFTER-IGNORED-FRAMES'"),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: raw TTY command with stdin data after EOF frame";
    let recorded = root.join("recorded-stdin");
    let payload = tty_command_payload(
        &[
            script.as_os_str().as_bytes(),
            recorded.as_os_str().as_bytes(),
        ],
        root.as_os_str().as_bytes(),
        &[],
        24,
        80,
    );

    let responses = raw_session(
        &root,
        &[
            frame(wire::KIND_COMMAND, &payload),
            frame(wire::KIND_STDIN_DATA, b"first\n"),
            frame(wire::KIND_STDIN_EOF, &[]),
            frame(wire::KIND_STDIN_DATA, b"later\n"),
        ],
    );

    assert_eq!(
        raw_exit_code(&responses),
        Some(0),
        "{context}; expected exit status 0 after EOF and drained output; actual: {:?}",
        raw_exit_code(&responses)
    );
    let output = collect_data(&responses, wire::KIND_STDOUT_DATA);
    assert_contains(
        &output,
        "AFTER-IGNORED-FRAMES",
        &format!("{context}; output must still drain after stdin EOF"),
    );
    assert_not_contains(
        &output,
        b"later",
        &format!("{context}; stdin frames after EOF must be ignored"),
    );
    assert!(
        responses
            .iter()
            .all(|(kind, _)| *kind != wire::KIND_STDERR_DATA),
        "{context}; TTY mode must not emit stderr data frames; actual frames: {responses:?}"
    );
    let actual = fs::read(&recorded).expect("test should read recorded TTY stdin");
    assert_eq!(
        actual,
        b"first\n",
        "{context}; child must receive only data before EOF; actual: {:?}",
        String::from_utf8_lossy(&actual)
    );
}

#[test]
fn client_tty_option_forces_pty_with_redirected_streams_and_merges_output() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-forced-tty",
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
    let context = "input: --tty forces TTY mode with piped stdin and captured stdout/stderr";

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--tty")
            .arg(&script),
        "moat client should run",
    );

    assert_success(&output, context);
    assert_contains(
        &output.stdout,
        "tty0 tty1 tty2 ",
        &format!("{context}; forced TTY must run the child with all streams on a PTY"),
    );
    assert_contains(
        &output.stdout,
        "out-marker",
        &format!("{context}; child stdout must reach client stdout"),
    );
    assert_contains(
        &output.stdout,
        "err-marker",
        &format!("{context}; child stderr must merge into client stdout"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr in TTY mode; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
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
        &format!("{context}; merged terminal stderr must not reach server logs"),
    );
}

#[test]
fn client_forced_tty_with_terminal_stdin_and_redirected_stdout_enters_and_restores_raw() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-redirected-stdout",
        &host_shell(),
        concat!(
            ": > \"$1\"\n",
            "while [ ! -e \"$2\" ]; do sleep 0.01; done\n",
            "printf 'VERBATIM-STDOUT-BYTES'",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: -t with terminal stdin and redirected stdout";
    let ready = root.join("ready");
    let go = root.join("go");
    let _release_guard = PanicRelease::new(go.clone());
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg("-t")
        .arg(&script)
        .arg(&ready)
        .arg(&go);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(pty.slave_stdio(context)),
            stdout: OutputTarget::Capture,
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);

    wait_for_path(&ready, context);
    wait_for_terminal_raw(&pty, context);
    fs::write(&go, b"").expect("test should release redirected-stdout child");
    let output = child.wait_for(WAIT_TIMEOUT, context);

    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"VERBATIM-STDOUT-BYTES",
        "{context}; expected verbatim terminal bytes on redirected stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after normal exit"),
    );
}

#[test]
fn client_forced_tty_with_piped_stdin_and_terminal_stdout_leaves_terminal_unchanged() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-piped-stdin-terminal-stdout",
        &host_shell(),
        concat!(
            ": > \"$1\"\n",
            "while [ ! -e \"$2\" ]; do sleep 0.01; done\n",
            "if [ -t 0 ]; then printf 'TTY0 '; fi\n",
            "printf 'STDOUT-MARKER'",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: -t with piped stdin and terminal stdout";
    let ready = root.join("ready");
    let go = root.join("go");
    let _release_guard = PanicRelease::new(go.clone());
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let pipe = controlled_pipe(context);
    let _stdin_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg("-t")
        .arg(&script)
        .arg(&ready)
        .arg(&go);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(Stdio::from(pipe.reader)),
            stdout: OutputTarget::Stdio(pty.slave_stdio(context)),
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);

    wait_for_path(&ready, context);
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; while piped-stdin session is running"),
    );
    fs::write(&go, b"").expect("test should release piped-stdin child");
    let mut pty = pty;
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"STDOUT-MARKER", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);

    assert_success(&output, context);
    assert_contains(
        &transcript,
        "TTY0 STDOUT-MARKER",
        &format!("{context}; forced TTY must run child on a PTY and deliver output to stdout"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after normal exit"),
    );
}

#[test]
fn client_forced_tty_writes_fake_server_output_verbatim_to_redirected_stdout() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let expected = b"raw-stdout\r\n\x00\xff-tail".to_vec();
    let frame_bytes = expected.clone();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake verbatim TTY server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake verbatim TTY server expected command frame kind 0x{:02x}; actual kind: 0x{kind:02x}",
            wire::KIND_COMMAND
        );
        assert!(
            payload.len() >= 5,
            "input: forced TTY command payload; expected at least 5 terminal bytes; actual length: {}",
            payload.len()
        );
        let terminal = &payload[payload.len() - 5..];
        assert_eq!(
            terminal,
            &[1, 0, 0, 0, 0],
            "input: -t with redirected streams; expected TTY flag 1 and unspecified size 0x0; actual terminal bytes: {terminal:?}"
        );
        stream
            .write_all(&frame(wire::KIND_STDOUT_DATA, &frame_bytes))
            .expect("fake verbatim TTY server should send raw stdout bytes");
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake verbatim TTY server should send exit status");
    });
    let context = "input: -t with redirected stdout receives arbitrary server bytes";

    let output = run_command_with_stdin_timeout(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("-t")
            .arg("/bin/true"),
        StdinInput::Bytes(Vec::new()),
        WAIT_TIMEOUT,
        context,
    );
    fake.join()
        .expect("fake verbatim TTY server should finish without panicking");

    assert_success(&output, context);
    assert_eq!(
        output.stdout, expected,
        "{context}; expected verbatim bytes on redirected stdout; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_no_tty_option_suppresses_pty_and_raw_mode_when_attached_to_terminal() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "tty-no-tty-attached",
        &host_shell(),
        concat!(
            ": > \"$1\"\n",
            "while [ ! -e \"$2\" ]; do sleep 0.01; done\n",
            "for fd in 0 1 2; do\n",
            "  if [ -t \"$fd\" ]; then printf 'tty%s ' \"$fd\"; else printf 'notty%s ' \"$fd\"; fi\n",
            "done\n",
            "printf 'out-marker'\n",
            "printf 'err-marker' >&2",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: --no-tty with stdin and stdout attached to a terminal";
    let ready = root.join("ready");
    let go = root.join("go");
    let _release_guard = PanicRelease::new(go.clone());
    let pty = Pty::open(context);
    let saved_termios = pty.termios(context);
    let mut command = client(&workspace, &root);
    command
        .current_dir(&root)
        .arg("--no-tty")
        .arg(&script)
        .arg(&ready)
        .arg(&go);
    let child = spawn_with_pty(command, &pty, context);
    let mut pty = pty;

    wait_for_path(&ready, context);
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; while --no-tty session is running"),
    );
    fs::write(&go, b"").expect("test should release --no-tty child");
    let mut transcript = Vec::new();
    pty.read_until_contains(&mut transcript, b"notty0 notty1 notty2 out-marker", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);

    assert_success(&output, context);
    assert_eq!(
        output.stderr,
        b"err-marker",
        "{context}; --no-tty must keep separate stderr stream; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_not_contains(
        &transcript,
        b"err-marker",
        &format!("{context}; stderr must not merge into stdout in --no-tty mode"),
    );
    assert_termios_matches(
        &pty.termios(context),
        &saved_termios,
        &format!("{context}; after normal exit"),
    );
}

#[test]
fn client_conflicting_tty_flags_fail_with_usage_error_exit_two() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("conflict-marker");
    let script = workspace.install_script_in(
        &root,
        "must-not-run-conflicting-tty",
        &host_shell(),
        ": > \"$1\"",
    );
    let cases: [(&str, &[&str]); 3] = [
        ("short force then suppress", &["-t", "-T"]),
        ("short suppress then force", &["-T", "-t"]),
        ("long force and suppress", &["--tty", "--no-tty"]),
    ];

    for (label, flags) in cases {
        let context = format!("input: {label} ({})", flags.join(" "));
        let output = run_command(
            client(&workspace, &root)
                .current_dir(&root)
                .args(flags)
                .arg(&script)
                .arg(&marker),
            "moat client should run",
        );
        assert_exit_code(&output, 2, &context);
        assert_empty_stdout(&output, &context);
        assert_contains(
            &output.stderr,
            "error:",
            &format!("{context}; expected clap error prefix"),
        );
        assert_contains(
            &output.stderr,
            "cannot be used with",
            &format!("{context}; expected conflicting-option diagnostic"),
        );
        assert_contains(
            &output.stderr,
            "--tty",
            &format!("{context}; expected long --tty option in conflict diagnostic"),
        );
        assert_contains(
            &output.stderr,
            "--no-tty",
            &format!("{context}; expected long --no-tty option in conflict diagnostic"),
        );
        assert_contains(
            &output.stderr,
            "Usage: moat",
            &format!("{context}; expected clap usage line"),
        );
        assert_contains(
            &output.stderr,
            "For more information, try '--help'.",
            &format!("{context}; expected clap help hint"),
        );
        assert_not_contains(
            &output.stderr,
            b"moat: ",
            &format!("{context}; expected no structured runtime diagnostic"),
        );
        assert!(
            !marker.exists(),
            "{context}; expected command not to run before conflict rejection; actual marker exists: {}",
            marker.exists()
        );
    }
}

#[test]
fn client_parses_tty_options_only_before_command() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-tty-args",
        &host_shell(),
        concat!(
            "for fd in 0 1 2; do\n",
            "  if [ -t \"$fd\" ]; then printf 'tty%s ' \"$fd\"; else printf 'notty%s ' \"$fd\"; fi\n",
            "done\n",
            "for arg do printf '[%s]' \"$arg\"; done",
        ),
    );
    let _server = Server::start(&workspace, &root);

    let context = "input: --tty before command with -T and --no-tty after command";
    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--tty")
            .arg(&script)
            .arg("-T")
            .arg("--no-tty"),
        "moat client should run",
    );
    assert_success(&output, context);
    assert_contains(
        &output.stdout,
        "tty0 tty1 tty2 ",
        &format!("{context}; expected --tty before command to force TTY mode"),
    );
    assert_contains(
        &output.stdout,
        "[-T][--no-tty]",
        &format!("{context}; expected TTY-like arguments after command forwarded verbatim"),
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let context = "input: -T before command with -t and --tty after command";
    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("-T")
            .arg(&script)
            .arg("-t")
            .arg("--tty"),
        "moat client should run",
    );
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"notty0 notty1 notty2 [-t][--tty]",
        "{context}; expected -T before command to suppress TTY while forwarding later flags; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "workflow verifies automatic TTY requires both terminal streams for stdin-terminal and stdout-terminal cases"
)]
fn client_automatic_tty_requires_both_stdin_and_stdout_terminals() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-auto-tty-streams",
        &host_shell(),
        concat!(
            ": > \"$1\"\n",
            "while [ ! -e \"$2\" ]; do sleep 0.01; done\n",
            "for fd in 0 1 2; do\n",
            "  if [ -t \"$fd\" ]; then printf 'tty%s ' \"$fd\"; else printf 'notty%s ' \"$fd\"; fi\n",
            "done\n",
            "printf 'out-marker'\n",
            "printf 'err-marker' >&2",
        ),
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: automatic TTY selection with only one terminal stream";

    let ready = root.join("stdin-terminal-ready");
    let go = root.join("stdin-terminal-go");
    let _release_guard = PanicRelease::new(go.clone());
    let stdin_pty = Pty::open(context);
    let saved_termios = stdin_pty.termios(context);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script).arg(&ready).arg(&go);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(stdin_pty.slave_stdio(context)),
            stdout: OutputTarget::Capture,
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);
    wait_for_path(&ready, context);
    assert_termios_matches(
        &stdin_pty.termios(context),
        &saved_termios,
        &format!("{context}; stdin terminal with redirected stdout must not enter raw mode"),
    );
    fs::write(&go, b"").expect("test should release stdin-terminal command");
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"notty0 notty1 notty2 out-marker",
        "{context}; stdin-only terminal must stay in byte-stream mode; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.stderr,
        b"err-marker",
        "{context}; byte-stream mode must keep separate stderr; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_termios_matches(
        &stdin_pty.termios(context),
        &saved_termios,
        &format!("{context}; stdin terminal after stream-mode exit"),
    );

    let ready = root.join("stdout-terminal-ready");
    let go = root.join("stdout-terminal-go");
    let _release_guard = PanicRelease::new(go.clone());
    let stdout_pty = Pty::open(context);
    let saved_termios = stdout_pty.termios(context);
    let pipe = controlled_pipe(context);
    let _stdin_writer = pipe.writer;
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script).arg(&ready).arg(&go);
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(Stdio::from(pipe.reader)),
            stdout: OutputTarget::Stdio(stdout_pty.slave_stdio(context)),
            stderr: OutputTarget::Capture,
        },
        context,
    );
    drop(command);
    wait_for_path(&ready, context);
    assert_termios_matches(
        &stdout_pty.termios(context),
        &saved_termios,
        &format!("{context}; stdout terminal with piped stdin must not change local termios"),
    );
    fs::write(&go, b"").expect("test should release stdout-terminal command");
    let mut stdout_pty = stdout_pty;
    let mut transcript = Vec::new();
    stdout_pty.read_until_contains(&mut transcript, b"notty0 notty1 notty2 out-marker", context);
    let output = child.wait_for(WAIT_TIMEOUT, context);
    assert_success(&output, context);
    assert_eq!(
        output.stderr,
        b"err-marker",
        "{context}; stdout-only terminal must stay in byte-stream mode with separate stderr; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_not_contains(
        &transcript,
        b"err-marker",
        &format!("{context}; stream-mode stderr must not merge into terminal stdout"),
    );
    assert_termios_matches(
        &stdout_pty.termios(context),
        &saved_termios,
        &format!("{context}; stdout terminal after stream-mode exit"),
    );
}
