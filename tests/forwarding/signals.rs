//! `signals` forwarding integration tests.

use std::fs;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::harness::{
    POLL_INTERVAL, PanicRelease, ProcessGuard, ProcessStat, RunningClient, Server, WAIT_TIMEOUT,
    assert_contains, assert_success, bind_fake_server, client, controlled_pipe, credit_payload,
    exit_status_payload, frame, host_shell, ignore_job_control_signals, process_stat,
    read_command_on_stream, read_pid_file, read_test_frame, server_handshake_on_stream,
    signal_test_process, wait_for_path, wait_for_stderr_contains, wait_until_process_gone,
};
use crate::support::polling::wait_until;
use crate::support::process::{ChildIo, OutputTarget, RunningChild, StdinInput, run_command};
use crate::support::workspace::Workspace;
use crate::wire;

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

fn wait_for_file_occurrences(path: &Path, needle: &str, minimum: usize, context: &str) -> String {
    let wait_context = format!(
        "{context}; input: file {path:?}; expected: contains {needle:?} at least {minimum} times within {WAIT_TIMEOUT:?}"
    );
    wait_until(
        WAIT_TIMEOUT,
        POLL_INTERVAL,
        &wait_context,
        || match fs::read_to_string(path) {
            Ok(contents) => {
                let count = contents.matches(needle).count();
                if count >= minimum {
                    Ok(contents)
                } else {
                    Err(format!("occurrences: {count}; file contents: {contents:?}"))
                }
            }
            Err(error) => Err(format!("file read error: {error}")),
        },
    )
}

fn wait_for_process_state<F>(
    pid: u32,
    description: &str,
    predicate: F,
    context: &str,
) -> ProcessStat
where
    F: Fn(&str) -> bool,
{
    let wait_context = format!(
        "{context}; input: process {pid}; expected state: {description} within {WAIT_TIMEOUT:?}"
    );
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        if let Some(stat) = process_stat(pid)
            && predicate(&stat.state)
        {
            Ok(stat)
        } else {
            Err(format!(
                "actual /proc/{pid}/stat: {:?}",
                fs::read_to_string(format!("/proc/{pid}/stat")).ok()
            ))
        }
    })
}

fn assert_terminated_by_signal(output: &Output, expected: i32, context: &str) {
    assert_eq!(
        output.status.signal(),
        Some(expected),
        "{context}; expected: terminated by signal {expected}; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_mirrors_child_signal_termination() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "signal-command",
        &host_shell(),
        "printf 'before-signal\\n'\nkill -TERM $$",
    );
    let server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    let context = "input: child terminates itself with SIGTERM";
    assert_terminated_by_signal(&output, 15, context);
    assert_eq!(
        output.stdout, b"before-signal\n",
        "{context}; pre-signal output must be delivered before mirroring signal; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected no diagnostics on mirrored signal; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "signal",
        &format!("{context}; server must log signal termination"),
    );
}

#[test]
fn client_forwards_catchable_signal_to_child_process_group_and_subprocesses() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "forward-signal-group",
        &host_shell(),
        r#"trap 'printf "shell-usr1\n" >> signals.log' USR1
trap 'printf "shell-term\n" >> signals.log; exit 0' TERM
sh -c 'trap "printf \"sub-usr1\\n\" >> signals.log; exit 0" USR1
printf "%s\n" "$$" > sub.pid
: > sub.ready
while :; do sleep 0.05; done' &
i=0
while [ ! -e sub.ready ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
: > ready
while :; do sleep 0.05; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: SIGUSR1 then SIGTERM sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let signals_log = root.join("signals.log");

    signal_test_process(running.pid(), "USR1");
    wait_for_file_contains(&signals_log, "shell-usr1", context);
    let contents = wait_for_file_contains(&signals_log, "sub-usr1", context);
    assert!(
        contents.contains("shell-usr1"),
        "{context}; expected forwarded SIGUSR1 to reach both child shell and subprocess; actual log: {contents:?}"
    );

    signal_test_process(running.pid(), "TERM");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let final_log = wait_for_file_contains(&signals_log, "shell-term", context);
    assert!(
        final_log.contains("shell-usr1") && final_log.contains("sub-usr1"),
        "{context}; previous signal records must remain; actual log: {final_log:?}"
    );
}

#[test]
fn client_forwards_sigwinch_as_signal_in_non_tty_mode() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "stream-sigwinch",
        &host_shell(),
        r#"trap 'printf "winch\n" >> winch.log' WINCH
trap 'printf "term\n" >> winch.log; exit 0' TERM
: > ready
while :; do sleep 0.05; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: SIGWINCH then SIGTERM sent to non-TTY moat client";
    let running = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let winch_log = root.join("winch.log");

    signal_test_process(running.pid(), "WINCH");
    let contents = wait_for_file_contains(
        &winch_log,
        "winch",
        &format!("{context}; non-TTY SIGWINCH must remain a forwarded signal"),
    );
    assert!(
        contents.contains("winch"),
        "{context}; expected child log to record forwarded SIGWINCH; actual: {contents:?}"
    );

    signal_test_process(running.pid(), "TERM");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
}

#[test]
fn client_forwards_job_control_signals_before_stopping_and_forwards_cont_on_resume() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "job-control-signals",
        &host_shell(),
        r#"trap 'printf "tstp\n" >> job.log' TSTP
trap 'printf "ttin\n" >> job.log' TTIN
trap 'printf "ttou\n" >> job.log' TTOU
trap 'printf "cont\n" >> job.log' CONT
trap 'printf "term\n" >> job.log; exit 0' TERM
: > ready
while [ ! -e stop ]; do :; done"#,
    );
    let _server = Server::start_ignoring_job_control_signals(&workspace, &root);
    let context = "input: SIGTSTP/SIGTTIN/SIGTTOU then SIGCONT sent to moat client";
    let _stop_guard = PanicRelease::new(root.join("stop"));

    let running = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command.current_dir(&root).arg(&script);
            ignore_job_control_signals(&mut command);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let client_pid = running.pid();
    let job_log = root.join("job.log");

    for (round, (signal, label)) in [("TSTP", "tstp"), ("TTIN", "ttin"), ("TTOU", "ttou")]
        .into_iter()
        .enumerate()
    {
        let round_context = format!("{context}; round {}", round + 1);
        signal_test_process(client_pid, signal);
        wait_for_process_state(
            client_pid,
            "stopped (T)",
            |state| state == "T",
            &format!("{round_context} after {signal}"),
        );
        wait_for_file_contains(
            &job_log,
            label,
            &format!("{round_context}; forwarded {signal} must reach child"),
        );
        let still_stopped = process_stat(client_pid)
            .expect("stopped client must have readable /proc stat")
            .state;
        assert_eq!(
            still_stopped, "T",
            "{round_context}; client must remain stopped after forwarding {signal} until SIGCONT; actual: {still_stopped:?}"
        );

        signal_test_process(client_pid, "CONT");
        wait_for_process_state(
            client_pid,
            "running or sleeping after SIGCONT",
            |state| state != "T",
            &format!("{round_context} after SIGCONT"),
        );
        wait_for_file_occurrences(
            &job_log,
            "cont",
            round + 1,
            &format!("{round_context}; forwarded SIGCONT must reach child after resume"),
        );
    }

    fs::write(root.join("stop"), b"").expect("test should create stop marker");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let final_log = fs::read_to_string(&job_log).expect("job log should remain readable");
    assert!(
        final_log.contains("tstp")
            && final_log.contains("ttin")
            && final_log.contains("ttou")
            && final_log.matches("cont").count() >= 3,
        "{context}; final child log must record each job-control signal and CONT; actual log: {final_log:?}"
    );
}

#[test]
fn client_does_not_forward_client_internal_sigchld_or_sigpipe() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "excluded-signals",
        &host_shell(),
        r#"trap 'printf "chld\n" >> excluded.log' CHLD
trap 'printf "pipe\n" >> excluded.log' PIPE
trap 'printf "usr1\n" >> excluded.log; exit 0' USR1
: > ready
while :; do :; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: SIGCHLD and SIGPIPE then SIGUSR1 sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let excluded_log = root.join("excluded.log");

    signal_test_process(running.pid(), "CHLD");
    signal_test_process(running.pid(), "PIPE");
    signal_test_process(running.pid(), "USR1");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let log = wait_for_file_contains(&excluded_log, "usr1", context);
    assert_eq!(
        log, "usr1\n",
        "{context}; expected child log {:?}; actual child log: {log:?}",
        "usr1\n"
    );
}

#[test]
fn client_signal_forwarding_is_isolated_per_connection() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "signal-isolation",
        &host_shell(),
        r#"trap 'printf "usr1\n" >> "$1"' USR1
trap 'printf "term\n" >> "$1"; exit 0' TERM
: > "$2"
while [ ! -e "$3" ]; do sleep 0.05; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: two concurrent clients with long-running children";
    let first_log = root.join("first.log");
    let second_log = root.join("second.log");
    let first_ready = root.join("first.ready");
    let second_ready = root.join("second.ready");
    let first_client = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command
                .current_dir(&root)
                .arg(&script)
                .arg(&first_log)
                .arg(&first_ready)
                .arg(root.join("never-first"));
            command
        },
        context,
    );
    let second_client = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command
                .current_dir(&root)
                .arg(&script)
                .arg(&second_log)
                .arg(&second_ready)
                .arg(root.join("never-second"));
            command
        },
        context,
    );
    wait_for_path(&first_ready, context);
    wait_for_path(&second_ready, context);

    signal_test_process(first_client.pid(), "USR1");
    wait_for_file_contains(&first_log, "usr1", context);

    signal_test_process(first_client.pid(), "TERM");
    signal_test_process(second_client.pid(), "TERM");
    let first_output = first_client.wait(Instant::now() + Duration::from_secs(10), context);
    let second_output = second_client.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&first_output, context);
    assert_success(&second_output, context);

    let first_contents = fs::read_to_string(&first_log).expect("first connection log should exist");
    assert!(
        first_contents.contains("usr1"),
        "{context}; expected first client's child to receive SIGUSR1; actual first log: {first_contents:?}"
    );
    let second_contents = fs::read_to_string(&second_log).unwrap_or_default();
    assert!(
        !second_contents.contains("usr1"),
        "{context}; SIGUSR1 from first client must not reach second client's child group; actual second log: {second_contents:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts fake server, streams blocked stdin, signals mid-stream, and verifies exact bytes"
)]
fn client_interleaves_signal_frames_between_stdin_chunks_preserving_stdin_order() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT + 64 * 1024 + 1234))
        .map(|index| u8::try_from((index * 41 + 13) % 251).expect("pattern byte fits u8"))
        .collect();
    let expected_payload = payload.clone();
    let (pid_tx, pid_rx) = mpsc::channel::<u32>();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        let mut received_stdin = Vec::new();
        let mut signals = Vec::new();
        let mut signal_sent = false;
        let mut bytes_before_signal = None;
        let mut saw_stdin_after_signal = false;
        loop {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read client frame")
                .expect("client must send frames until stdin EOF");
            match kind {
                wire::KIND_STDIN_DATA => {
                    if bytes_before_signal.is_some() {
                        saw_stdin_after_signal = true;
                    }
                    received_stdin.extend_from_slice(&payload);
                    if !signal_sent {
                        let pid = pid_rx
                            .recv_timeout(Duration::from_secs(10))
                            .expect("test should send client pid before stdin arrives");
                        signal_test_process(pid, "USR1");
                        signal_sent = true;
                    }
                }
                wire::KIND_SIGNAL => {
                    let bytes: [u8; 4] = payload.as_slice().try_into().unwrap_or_else(|_| {
                        panic!("expected 4-byte signal payload; actual: {payload:?}")
                    });
                    let signal = i32::from_le_bytes(bytes);
                    signals.push(signal);
                    if signal == libc::SIGUSR1 {
                        bytes_before_signal = Some(received_stdin.len());
                        stream
                            .write_all(&frame(wire::KIND_CREDIT, &credit_payload(128 * 1024)))
                            .expect("fake server should grant stdin credit after signal frame");
                    }
                }
                wire::KIND_STDIN_EOF => break,
                wire::KIND_PONG => {}
                other => panic!("unexpected client frame kind 0x{other:02x}"),
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status after stdin EOF");
        assert_eq!(
            received_stdin,
            expected_payload,
            "input: {} byte patterned stdin with interleaved signal; expected exact stdin order",
            expected_payload.len()
        );
        assert!(
            signals.contains(&libc::SIGUSR1),
            "input: SIGUSR1 sent while stdin streaming; expected signal frame; actual signals: {signals:?}"
        );
        let signal_offset =
            bytes_before_signal.expect("fake server must observe SIGUSR1 frame before stdin EOF");
        assert!(
            signal_offset > 0 && signal_offset < expected_payload.len(),
            "input: SIGUSR1 during stdin; expected signal frame between stdin chunks; actual offset: {signal_offset}, payload length: {}",
            expected_payload.len()
        );
        assert!(
            saw_stdin_after_signal,
            "input: SIGUSR1 during stdin; expected: stdin data frames after signal frame (true); actual saw_stdin_after_signal: {saw_stdin_after_signal}"
        );
    });

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("/bin/true");
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Bytes(payload),
            stdout: OutputTarget::Stdio(Stdio::null()),
            stderr: OutputTarget::Capture,
        },
        "moat client should spawn",
    );
    pid_tx
        .send(child.pid())
        .expect("test should publish client pid to fake server");
    fake.join().expect("fake interleaving server should finish");
    let output = child.wait_for(
        WAIT_TIMEOUT,
        "input: signal interleaving during stdin; expected client to exit within 10s",
    );
    assert!(
        output.status.success(),
        "input: signal interleaving during stdin; expected exit 0; actual status: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "input: signal interleaving during stdin; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_exits_sigpipe_and_server_terminates_group_when_stdout_pipe_breaks() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "broken-stdout",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > ready
while [ ! -e go ]; do sleep 0.01; done
while :; do printf 'flood\n'; done"#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: client stdout pipe read end closed while command floods stdout";

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    // Controlled stdout pipe so the read end can close before the command
    // floods output, exercising SIGPIPE through the shared child handle.
    let pipe = controlled_pipe(context);
    let stdout_reader = pipe.reader;
    let stdout_writer = pipe.writer;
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
    drop(stdout_reader);
    wait_for_path(&root.join("ready"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    fs::write(root.join("go"), b"").expect("test should release command output");

    let output = child.wait_for(
        WAIT_TIMEOUT,
        &format!("{context}; expected client to exit after broken stdout within 10s"),
    );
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
    wait_until_process_gone(child_pid, Duration::from_secs(4), context);
    wait_until_process_gone(background_pid, Duration::from_secs(4), context);
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!("{context}; expected server to terminate child group on disconnect"),
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-broken-stdout",
        &host_shell(),
        "printf 'served\\n'",
    );
    let after = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after broken stdout disconnect",
    );
    assert_success(&after, context);
    assert_eq!(
        after.stdout, b"served\n",
        "{context}; server must keep serving after broken stdout cleanup; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_exits_sigpipe_and_server_terminates_group_when_stderr_pipe_breaks() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "broken-stderr",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > ready
while [ ! -e go ]; do sleep 0.01; done
while :; do printf 'flood\n' >&2; done"#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: client stderr pipe read end closed while command floods stderr";

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    // Controlled stderr pipe so the read end can close before the command
    // floods stderr, exercising SIGPIPE through the shared child handle.
    let pipe = controlled_pipe(context);
    let stderr_reader = pipe.reader;
    let stderr_writer = pipe.writer;
    let child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Capture,
            stderr: OutputTarget::Stdio(Stdio::from(stderr_writer)),
        },
        "moat client should spawn",
    );
    drop(command);
    drop(stderr_reader);
    let child_pid_marker = root.join("child.pid");
    let ready = root.join("ready");
    wait_for_path(&ready, context);
    let child_pid = read_pid_file(&child_pid_marker, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    fs::write(root.join("go"), b"").expect("test should release command output");

    let output = child.wait_for(
        WAIT_TIMEOUT,
        &format!("{context}; expected client to exit after broken stderr within 10s"),
    );
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGPIPE),
        "{context}; expected client terminated by SIGPIPE; actual status: {:?}, stdout: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
    wait_until_process_gone(child_pid, Duration::from_secs(4), context);
    wait_until_process_gone(background_pid, Duration::from_secs(4), context);
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!("{context}; expected server to terminate child group on disconnect"),
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-broken-stderr",
        &host_shell(),
        "printf 'served\\n'",
    );
    let after = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after broken stderr disconnect",
    );
    assert_success(&after, context);
    assert_eq!(
        after.stdout, b"served\n",
        "{context}; server must keep serving after broken stderr cleanup; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_forwards_catchable_synchronous_fatal_signal() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "forward-segv",
        &host_shell(),
        r#"trap 'printf "shell-segv\n" >> segv.log; exit 0' SEGV
: > ready
while :; do :; done"#,
    );
    let _server = Server::start(&workspace, &root);
    let context = "input: SIGSEGV sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&workspace, &root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    signal_test_process(running.pid(), "SEGV");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let log = wait_for_file_contains(&root.join("segv.log"), "shell-segv", context);
    assert!(
        log.contains("shell-segv"),
        "{context}; expected client to forward SIGSEGV to child and remain alive; actual child log: {log:?}"
    );
}
