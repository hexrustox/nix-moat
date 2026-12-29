//! `server_process_cleanup` forwarding integration tests.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::harness::{
    PanicRelease, ProcessGuard, RunningClient, Server, assert_log_lines_timestamp_order,
    assert_process_gone, assert_success, client, command_payload, decode_exit_status_payload,
    frame, frame_header, host_shell, process_exists, process_stat, raw_handshake, read_pid_file,
    read_test_frame, signal_test_process, wait_for_path, wait_for_server_exit,
    wait_for_stderr_contains, wait_until_process_gone, zombie_children_of,
};
use crate::support::process::{run_command, run_command_with_timeout};
use crate::support::workspace::Workspace;
use crate::wire;

fn parse_process_pair_line(line: &str, label: &str, context: &str) -> (u32, u32) {
    let fields: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(
        fields.len(),
        3,
        "{context}; expected '<{label}> <pid> <pgrp>'; actual line: {line:?}"
    );
    assert_eq!(
        fields[0], label,
        "{context}; expected line label {label:?}; actual line: {line:?}"
    );
    let pid = fields[1].parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected pid in line {line:?}; actual error: {error}")
    });
    let pgrp = fields[2].parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected pgrp in line {line:?}; actual error: {error}")
    });
    (pid, pgrp)
}

#[test]
fn server_runs_command_in_own_process_group_and_reaps_background_members() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "inspect-process-group",
        &host_shell(),
        r#"read -r self_pid self_comm self_state self_ppid self_pgrp self_rest < /proc/self/stat
printf 'self %s %s\n' "$self_pid" "$self_pgrp"
sleep 30 >/dev/null 2>&1 &
bg=$!
read -r bg_pid bg_comm bg_state bg_ppid bg_pgrp bg_rest < "/proc/$bg/stat"
printf 'bg %s %s\n' "$bg_pid" "$bg_pgrp"
printf '%s\n' "$bg" > bg.pid"#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: command prints its own and background process group ids";

    let output = run_command_with_timeout(
        client(&workspace, &root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );

    assert_success(&output, context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "{context}; expected two process identity lines; actual stdout: {stdout:?}"
    );
    let (self_pid, self_pgrp) = parse_process_pair_line(lines[0], "self", context);
    let (_background_pid, background_pgrp) = parse_process_pair_line(lines[1], "bg", context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);

    assert_eq!(
        self_pgrp, self_pid,
        "{context}; expected forwarded command pid {self_pid} to lead its own process group; actual pgid: {self_pgrp}"
    );
    assert_eq!(
        background_pgrp, self_pgrp,
        "{context}; expected background pid {background_pid} to share the forwarded command process group {self_pgrp}; actual pgid: {background_pgrp}"
    );
    assert_process_gone(
        background_pid,
        &format!(
            "{context}; background group member must be terminated and reaped before client exits"
        ),
    );
    assert_process_gone(
        self_pid,
        &format!("{context}; direct child must be reaped before client exits"),
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
}

#[test]
fn server_drains_background_output_and_completes_cleanup_before_exit_frame() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "ordered-background-cleanup", &host_shell(), r#"sh -c 'cleanup() { sleep 0.2; printf "late-background\n"; exit 0; }; trap cleanup TERM; : > bg.ready; i=0; while [ "$i" -lt 40 ]; do sleep 0.05; i=$((i+1)); done' &
echo $! > bg.pid
while [ ! -e bg.ready ]; do sleep 0.01; done
printf 'parent-done\n'"#);
    let server = Server::start(&workspace, &root);
    let context = "input: background group member writes output on SIGTERM before exiting";

    let output = run_command_with_timeout(
        client(&workspace, &root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );

    assert_success(&output, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);
    assert_eq!(
        output.stdout, b"parent-done\nlate-background\n",
        "{context}; expected background output to be drained before the exit frame reaches the client; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_process_gone(
        background_pid,
        &format!("{context}; background group member must be cleaned up before exit frame is sent"),
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
}

#[test]
fn server_escalates_process_group_cleanup_to_sigkill_after_grace_period() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "ignore-sigterm-background",
        &host_shell(),
        r#"sh -c 'trap "" TERM; : > bg.ready; while :; do sleep 1; done' >/dev/null 2>&1 &
echo $! > bg.pid
while [ ! -e bg.ready ]; do sleep 0.01; done"#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: background group member ignores SIGTERM";

    let started = Instant::now();
    let output = run_command_with_timeout(
        client(&workspace, &root).current_dir(&root).arg(&script),
        Duration::from_secs(8),
        context,
    );
    let elapsed = started.elapsed();

    assert_success(&output, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "{context}; expected cleanup to wait about 2s after SIGTERM before SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "{context}; expected cleanup to finish promptly after SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert_process_gone(
        background_pid,
        &format!(
            "{context}; background group member must be SIGKILLed and reaped before client exits"
        ),
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
    wait_for_stderr_contains(
        &server,
        "did not exit after SIGTERM; sent SIGKILL",
        &format!("{context}; expected SIGKILL escalation cleanup log"),
    );
    let stderr = server.stderr_text();
    assert!(
        stderr.contains("WARNING moat-server: command 0: process group"),
        "{context}; expected command-scoped escalation warning; actual stderr: {stderr:?}"
    );
    assert_log_lines_timestamp_order(&stderr);
}

#[test]
fn server_is_subreaper_and_escaped_setsid_daemon_does_not_block_output_drain() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "escaped-setsid-daemon",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 10' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
printf 'parent-done\n'"#,
    );
    let server = Server::start(&workspace, &root);
    let context = "input: setsid daemon inherits forwarded command output pipes";

    let output = run_command_with_timeout(
        client(&workspace, &root).current_dir(&root).arg(&script),
        Duration::from_secs(4),
        context,
    );

    assert_success(&output, context);
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _guard = ProcessGuard::new(daemon_pid);
    assert_eq!(
        output.stdout, b"parent-done\n",
        "{context}; expected command exit without waiting for escaped daemon output pipe; actual: {:?}",
        output.stdout
    );
    assert!(
        process_exists(daemon_pid),
        "{context}; expected escaped setsid daemon {daemon_pid} alive; actual process_exists: {process_exists_daemon}",
        process_exists_daemon = process_exists(daemon_pid)
    );
    let stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped daemon")
    });
    assert_eq!(
        stat.ppid,
        server.pid(),
        "{context}; expected escaped daemon to be reparented to subreaper server pid {}; actual ppid: {}",
        server.pid(),
        stat.ppid
    );
    assert_eq!(
        stat.pgrp, daemon_pid,
        "{context}; expected setsid daemon {daemon_pid} to leave the command process group and lead its own group; actual pgid: {}",
        stat.pgrp
    );

    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(5),
        &format!("{context}; server must reap escaped reparented descendant after it exits"),
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
}

#[test]
fn server_completes_and_shuts_down_when_escaped_daemon_holds_full_stdin_pipe() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "escaped-setsid-stdin-holder",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
: > child-ready
while [ ! -e exit-child ]; do
  sleep 0.01
done
sleep 0.2
printf 'done\n'"#,
    );
    let mut server = Server::start(&workspace, &root);
    let context =
        "input: escaped setsid daemon holds full child stdin pipe while client sends 256 KiB stdin";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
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
    wait_for_path(&root.join("daemon.pid"), context);
    wait_for_path(&root.join("child-ready"), context);

    let input = vec![b'i'; wire::INITIAL_CREDIT];
    for chunk in input.chunks(wire::MAX_PAYLOAD) {
        stream
            .write_all(&frame(wire::KIND_STDIN_DATA, chunk))
            .expect("stdin data frames should be writable up to initial credit");
    }
    fs::write(root.join("exit-child"), b"go\n").expect("test should release direct child exit");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("command completion stream should accept timeout");
    let mut stdout = Vec::new();
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames while command completes")
            .expect("server must send exit status instead of hanging on blocked stdin");
        match kind {
            wire::KIND_STDOUT_DATA => stdout.extend_from_slice(&payload),
            wire::KIND_CREDIT => {}
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "{context}; expected exit status (0, 0); actual payload: {payload:?}"
                );
                break;
            }
            other => panic!(
                "{context}; expected stdout, credit, or exit status frame; actual kind: 0x{other:02x}"
            ),
        }
    }
    assert_eq!(
        stdout,
        b"done\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"done\n"),
        String::from_utf8_lossy(&stdout)
    );
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    assert!(
        process_exists(daemon_pid),
        "{context}; expected escaped daemon {daemon_pid} alive until server shutdown; actual /proc/{daemon_pid}/stat: {:?}",
        fs::read_to_string(format!("/proc/{daemon_pid}/stat")).ok()
    );

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(6), context);
    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server shutdown exit 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(5),
        &format!("{context}; server shutdown must clean up escaped stdin holder"),
    );
}

#[test]
fn server_disconnect_during_credit_blocked_output_terminates_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "credit-blocked-output",
        &host_shell(),
        &format!(
            r#"printf '%s\n' "$$" > child.pid
: > started
head -c {} /dev/zero
while [ ! -e release ]; do sleep 0.05; done"#,
            wire::OUTPUT_BYTES_OVER_WINDOW
        ),
    );
    let server = Server::start(&workspace, &root);
    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: credit-blocked output disconnect; expected server hello frame; actual: {hello_kind:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("credit-blocked output test should write command");
    wait_for_path(
        &root.join("started"),
        "input: credit-blocked output command before disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let mut received = 0_usize;
    while received < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("credit-blocked output test should read initial stdout")
            .expect("server must send stdout up to the initial credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "input: credit-blocked output; expected stdout data frame; actual kind: 0x{kind:02x}"
        );
        received += payload.len();
    }

    drop(stream);
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect while output is credit-blocked; expected child group to be terminated and reaped promptly",
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        "input: client disconnect while output is credit-blocked; expected cleanup not to hang on credit backpressure",
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: credit-blocked output disconnect; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-credit-blocked",
        &host_shell(),
        "printf 'after-credit\\n'",
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after credit-blocked disconnect",
    );
    assert_success(
        &output,
        "input: follow-up command after credit-blocked disconnect",
    );
    assert_eq!(
        output.stdout, b"after-credit\n",
        "input: follow-up command after credit-blocked disconnect; expected stdout; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_disconnect_terminates_process_group_promptly_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "wait-for-disconnect",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&workspace, &root);
    let mut client_command = client(&workspace, &root);
    client_command.current_dir(&root).arg(&script);
    let running_client = RunningClient::spawn(
        client_command,
        "input: long-running command before disconnect",
    );

    wait_for_path(
        &root.join("started"),
        "input: command before client disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let background_pid = read_pid_file(&root.join("bg.pid"), "input: background process pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    let child_stat = process_stat(child_pid).unwrap_or_else(|| {
        panic!("input: command before disconnect; expected /proc/{child_pid}/stat to exist")
    });
    assert_eq!(
        child_stat.pgrp, child_pid,
        "input: command process {child_pid}; expected it to lead its own process group; actual pgid: {}",
        child_stat.pgrp
    );
    let background_stat = process_stat(background_pid).unwrap_or_else(|| {
        panic!(
            "input: background process {background_pid}; expected /proc/{background_pid}/stat to exist"
        )
    });
    assert_eq!(
        background_stat.pgrp, child_pid,
        "input: background process {background_pid}; expected it to share command process group {child_pid}; actual pgid: {}",
        background_stat.pgrp
    );

    let disconnect_started = Instant::now();
    running_client.kill();
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect; command process must be terminated and reaped promptly",
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        "input: client disconnect; background process must be terminated and reaped promptly",
    );
    assert!(
        disconnect_started.elapsed() < Duration::from_secs(4),
        "input: client disconnect; expected cleanup to finish well before probe timeout; actual elapsed: {:?}",
        disconnect_started.elapsed()
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: client disconnect; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
    let stderr = server.stderr_text();
    assert!(
        !stderr.contains("rejected") && !stderr.contains("failed") && !stderr.contains("error"),
        "input: clean client disconnect; expected no spurious error logs; actual stderr: {stderr:?}"
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-disconnect",
        &host_shell(),
        "printf 'still-serving\\n'",
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after disconnect",
    );
    assert_success(
        &output,
        "input: follow-up command after client disconnect; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"still-serving\n",
        "input: follow-up command after client disconnect; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"still-serving\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_disconnect_cleanup_does_not_hang_on_escaped_pipe_holder() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "disconnect-with-pipe-holder",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&workspace, &root);
    let mut client_command = client(&workspace, &root);
    client_command.current_dir(&root).arg(&script);
    let running_client =
        RunningClient::spawn(client_command, "input: command with escaped pipe holder");
    wait_for_path(
        &root.join("started"),
        "input: command with escaped pipe holder before disconnect",
    );
    wait_for_path(
        &root.join("daemon.pid"),
        "input: escaped daemon before client disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), "input: escaped daemon pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    let daemon_stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("input: escaped daemon {daemon_pid}; expected /proc/{daemon_pid}/stat to exist")
    });
    assert_eq!(
        daemon_stat.pgrp, daemon_pid,
        "input: escaped daemon {daemon_pid}; expected it to lead its own process group; actual pgid: {}",
        daemon_stat.pgrp
    );

    running_client.kill();
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect with escaped pipe holder; command group must be terminated promptly",
    );
    assert!(
        process_exists(daemon_pid),
        "input: escaped setsid daemon {daemon_pid}; expected: alive after disconnect; actual process_exists: {}",
        process_exists(daemon_pid)
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        "input: disconnect cleanup with escaped pipe holder; expected connection cleanup to finish without hanging on inherited output pipes",
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-pipe-holder",
        &host_shell(),
        "printf 'served\\n'",
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after disconnected pipe holder",
    );
    assert_success(
        &output,
        "input: follow-up command after disconnect with escaped pipe holder",
    );
    assert_eq!(
        output.stdout, b"served\n",
        "input: follow-up command after disconnect with escaped pipe holder; expected stdout; actual: {:?}",
        output.stdout
    );

    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: disconnect cleanup with escaped pipe holder; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(4),
        "input: escaped daemon after test; expected server to reap reparented descendant",
    );
}

#[test]
fn server_truncated_frame_during_command_terminates_group_and_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = workspace.install_script_in(
        &root,
        "truncated-frame-command",
        &host_shell(),
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&workspace, &root);
    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: truncated command frame; expected server hello frame; actual: {hello_kind:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("truncated command frame test should write command");
    wait_for_path(
        &root.join("started"),
        "input: command running before truncated frame",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let _child_guard = ProcessGuard::new(child_pid);

    stream
        .write_all(&frame_header(wire::KIND_STDIN_DATA, 10))
        .expect("truncated frame header should be writable");
    stream
        .write_all(b"ab")
        .expect("partial frame payload should be writable");
    drop(stream);

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: truncated frame during command; expected child group to be terminated and reaped promptly",
    );
    wait_for_stderr_contains(
        &server,
        "rejected frame during command: truncated frame",
        "input: truncated frame during command; expected protocol rejection log",
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: truncated frame during command; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );

    let follow_up = workspace.install_script_in(
        &root,
        "after-truncated-frame",
        &host_shell(),
        "printf 'after-truncated\\n'",
    );
    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after truncated command frame",
    );
    assert_success(
        &output,
        "input: follow-up command after truncated frame during command",
    );
    assert_eq!(
        output.stdout, b"after-truncated\n",
        "input: follow-up command after truncated frame during command; expected stdout; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_cleans_up_command_immediately_on_client_socket_eof() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "eof-pgroup",
        &host_shell(),
        "echo $$ > child.pid\nsleep 30 >/dev/null 2>&1 &\necho $! > bg.pid\nwait",
    );
    let follow_up = workspace.install_script_in(
        &root,
        "after-eof-cleanup",
        &host_shell(),
        "printf 'served\\n'",
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_PROBE_TIMEOUT", "30")],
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
    wait_for_path(&root.join("child.pid"), "eof command should start");
    wait_for_path(&root.join("bg.pid"), "eof background command should start");
    let child_pid = read_pid_file(&root.join("child.pid"), "eof direct child");
    let background_pid = read_pid_file(&root.join("bg.pid"), "eof background child");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    drop(stream);

    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        "clean client socket EOF must immediately terminate background process group member without waiting for 30s probe timeout",
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "clean client socket EOF must immediately terminate direct child without waiting for 30s probe timeout",
    );
    let zombies = zombie_children_of(server.pid());
    assert!(
        zombies.is_empty(),
        "input: clean EOF cleanup; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.pid()
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected",
        "server must log clean client disconnect cleanup",
    );

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run after EOF cleanup",
    );
    assert_success(&output, "server must keep serving after client EOF cleanup");
    assert_eq!(
        output.stdout, b"served\n",
        "follow-up command must run after client EOF cleanup; actual: {:?}",
        output.stdout
    );
}
