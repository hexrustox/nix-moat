//! `server_shutdown` forwarding integration tests.

use std::fs;
use std::time::{Duration, Instant};

use crate::harness::{
    ProcessGuard, RunningClient, Server, assert_contains, assert_exit_code,
    assert_log_lines_timestamp_order, assert_not_contains, assert_process_gone, assert_success,
    client, count_occurrences, host_shell, process_stat, read_pid_file, signal_test_process,
    wait_for_path, wait_for_server_exit, zombie_children_of,
};
use crate::support::process::{run_command, run_command_with_timeout};
use crate::support::workspace::Workspace;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts two long-lived commands and verifies complete server shutdown"
)]
fn server_shuts_down_on_sigterm_relaying_signal_cleaning_up_and_removing_socket() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let first_script = workspace.install_script_in(
        &root,
        "sigterm-first",
        &host_shell(),
        r#"trap 'printf "term-cleanup-first\n"; : > first.received; exit 0' TERM
printf '%s\n' "$$" > first.pid
: > first.started
while :; do sleep 0.05; done"#,
    );
    let second_script = workspace.install_script_in(
        &root,
        "sigterm-second",
        &host_shell(),
        r#"trap 'printf "term-cleanup-second\n"; : > second.received; exit 0' TERM
printf '%s\n' "$$" > second.pid
: > second.started
while :; do sleep 0.05; done"#,
    );
    let mut server = Server::start(&workspace, &root);

    // Workflow: start two long-lived commands, then ask the server to shut down.
    let mut first_command = client(&workspace, &root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first SIGTERM command");
    let mut second_command = client(&workspace, &root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second SIGTERM command");
    wait_for_path(&root.join("first.started"), "input: first SIGTERM started");
    wait_for_path(
        &root.join("second.started"),
        "input: second SIGTERM started",
    );
    let first_pid = read_pid_file(&root.join("first.pid"), "input: first SIGTERM pid");
    let second_pid = read_pid_file(&root.join("second.pid"), "input: second SIGTERM pid");
    let _first_guard = ProcessGuard::new(first_pid);
    let _second_guard = ProcessGuard::new(second_pid);

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(5),
        "input: SIGTERM server shutdown",
    );
    let context = "input: SIGTERM server shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let first_result = first.wait(Instant::now() + Duration::from_secs(5), context);
    let second_result = second.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(&first_result, &format!("{context}; first command client"));
    assert_success(&second_result, &format!("{context}; second command client"));
    assert_eq!(
        first_result.stdout, b"term-cleanup-first\n",
        "{context}; first command trap output must be drained before server exit; actual: {:?}",
        first_result.stdout
    );
    assert_eq!(
        second_result.stdout, b"term-cleanup-second\n",
        "{context}; second command trap output must be drained before server exit; actual: {:?}",
        second_result.stdout
    );
    assert_eq!(
        fs::read(root.join("first.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; first command must receive SIGTERM; actual: {:?}",
        fs::read(root.join("first.received")).ok().as_deref()
    );
    assert_eq!(
        fs::read(root.join("second.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; second command must receive SIGTERM; actual: {:?}",
        fs::read(root.join("second.received")).ok().as_deref()
    );
    assert_process_gone(first_pid, &format!("{context}; first command process"));
    assert_process_gone(second_pid, &format!("{context}; second command process"));
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let server_stderr = server.stderr_text();
    assert_contains(
        server_stderr.as_bytes(),
        "shutting down on signal 15",
        &format!("{context}; server must log shutdown signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 15",
        &format!("{context}; server must record shutdown termination in command outcomes"),
    );
    assert!(
        !server_stderr.contains("shutdown complete"),
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    assert_log_lines_timestamp_order(&server_stderr);
    let follow_up = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "follow-up client should run and fail to connect",
    );
    assert_exit_code(
        &follow_up,
        1,
        &format!("{context}; connection after server exit must not be served"),
    );
    assert_contains(
        &follow_up.stderr,
        "cannot connect to socket",
        &format!("{context}; connection after server exit must be refused"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts two long-lived commands and verifies complete server shutdown"
)]
fn server_shuts_down_on_sigint_relaying_signal_cleaning_up_and_removing_socket() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let first_script = workspace.install_script_in(
        &root,
        "sigint-first",
        &host_shell(),
        r#"trap 'printf "int-cleanup-first\n"; : > first.received; exit 0' INT
printf '%s\n' "$$" > first.pid
: > first.started
while :; do sleep 0.05; done"#,
    );
    let second_script = workspace.install_script_in(
        &root,
        "sigint-second",
        &host_shell(),
        r#"trap 'printf "int-cleanup-second\n"; : > second.received; exit 0' INT
printf '%s\n' "$$" > second.pid
: > second.started
while :; do sleep 0.05; done"#,
    );
    let mut server = Server::start(&workspace, &root);

    // Workflow: start two long-lived commands, then ask the server to shut down.
    let mut first_command = client(&workspace, &root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first SIGINT command");
    let mut second_command = client(&workspace, &root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second SIGINT command");
    wait_for_path(&root.join("first.started"), "input: first SIGINT started");
    wait_for_path(&root.join("second.started"), "input: second SIGINT started");
    let first_pid = read_pid_file(&root.join("first.pid"), "input: first SIGINT pid");
    let second_pid = read_pid_file(&root.join("second.pid"), "input: second SIGINT pid");
    let _first_guard = ProcessGuard::new(first_pid);
    let _second_guard = ProcessGuard::new(second_pid);

    signal_test_process(server.pid(), "INT");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(5),
        "input: SIGINT server shutdown",
    );
    let context = "input: SIGINT server shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let first_result = first.wait(Instant::now() + Duration::from_secs(5), context);
    let second_result = second.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(&first_result, &format!("{context}; first command client"));
    assert_success(&second_result, &format!("{context}; second command client"));
    assert_eq!(
        first_result.stdout, b"int-cleanup-first\n",
        "{context}; first command trap output must be drained before server exit; actual: {:?}",
        first_result.stdout
    );
    assert_eq!(
        second_result.stdout, b"int-cleanup-second\n",
        "{context}; second command trap output must be drained before server exit; actual: {:?}",
        second_result.stdout
    );
    assert_eq!(
        fs::read(root.join("first.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; first command must receive SIGINT; actual: {:?}",
        fs::read(root.join("first.received")).ok().as_deref()
    );
    assert_eq!(
        fs::read(root.join("second.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; second command must receive SIGINT; actual: {:?}",
        fs::read(root.join("second.received")).ok().as_deref()
    );
    assert_process_gone(first_pid, &format!("{context}; first command process"));
    assert_process_gone(second_pid, &format!("{context}; second command process"));
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let server_stderr = server.stderr_text();
    assert_contains(
        server_stderr.as_bytes(),
        "shutting down on signal 2",
        &format!("{context}; server must log shutdown signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 2",
        &format!("{context}; server must record shutdown termination in command outcomes"),
    );
    assert!(
        !server_stderr.contains("shutdown complete"),
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    let follow_up = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("/bin/true"),
        "follow-up client should run and fail to connect",
    );
    assert_exit_code(
        &follow_up,
        1,
        &format!("{context}; connection after server exit must not be served"),
    );
    assert_contains(
        &follow_up.stderr,
        "cannot connect to socket",
        &format!("{context}; connection after server exit must be refused"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies shutdown signal escalation, cleanup logs, and process reaping"
)]
fn server_shutdown_escalates_remaining_process_group_to_sigkill() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "shutdown-ignore-term",
        &host_shell(),
        r#"trap "" TERM
: > started
printf '%s\n' "$$" > command.pid
sh -c 'trap "" TERM; echo $$ > background.pid; while :; do sleep 1; done' >/dev/null 2>&1 &
while :; do sleep 1; done"#,
    );
    let mut server = Server::start(&workspace, &root);
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script);
    let running = RunningClient::spawn(command, "input: command ignoring SIGTERM");
    wait_for_path(
        &root.join("started"),
        "input: command ignoring SIGTERM started",
    );
    wait_for_path(
        &root.join("command.pid"),
        "input: command ignoring SIGTERM pid",
    );
    wait_for_path(
        &root.join("background.pid"),
        "input: command ignoring SIGTERM background pid",
    );
    let command_pid = read_pid_file(&root.join("command.pid"), "input: ignoring SIGTERM pid");
    let background_pid = read_pid_file(
        &root.join("background.pid"),
        "input: ignoring SIGTERM background pid",
    );
    let _command_guard = ProcessGuard::new(command_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    let started = Instant::now();
    signal_test_process(server.pid(), "TERM");
    signal_test_process(server.pid(), "INT");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(8),
        "input: SIGTERM escalation shutdown",
    );
    let elapsed = started.elapsed();
    let context = "input: SIGTERM escalation shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let server_stderr = server.stderr_text();
    assert_eq!(
        count_occurrences(server_stderr.as_bytes(), b"shutting down on signal 15"),
        1,
        "{context}; repeated signal must not trigger duplicate shutdown; actual stderr: {server_stderr:?}"
    );
    assert_eq!(
        count_occurrences(server_stderr.as_bytes(), b"shutdown complete"),
        0,
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    assert_not_contains(
        server_stderr.as_bytes(),
        b"shutting down on signal 2",
        &format!("{context}; later signal must not replace the first recorded signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "did not exit after SIGTERM; sent SIGKILL",
        &format!("{context}; expected SIGKILL escalation cleanup log"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 15",
        &format!("{context}; expected shutdown termination in command outcome"),
    );
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "{context}; expected shutdown cleanup to wait about 2s after SIGTERM before SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "{context}; expected shutdown cleanup to finish promptly after SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert_process_gone(
        command_pid,
        &format!("{context}; command process ignoring SIGTERM must be killed and reaped"),
    );
    assert_process_gone(
        background_pid,
        &format!("{context}; background group member ignoring SIGTERM must be killed and reaped"),
    );
    let _ = running.wait(Instant::now() + Duration::from_secs(5), context);
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {:?}; stderr: {:?}",
        server.pid(),
        zombie_children_of(server.pid()),
        server.stderr_text()
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
}

#[test]
fn server_shutdown_cleans_up_escaped_reparented_descendants() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "shutdown-escaped-daemon",
        &host_shell(),
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
printf 'parent-done\n'"#,
    );
    let mut server = Server::start(&workspace, &root);
    let context = "input: escaped setsid daemon during server shutdown";

    let output = run_command_with_timeout(
        client(&workspace, &root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"parent-done\n",
        "{context}; expected parent command output before shutdown; actual: {:?}",
        output.stdout
    );
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _guard = ProcessGuard::new(daemon_pid);
    let stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped daemon")
    });
    assert_eq!(
        stat.ppid,
        server.pid(),
        "{context}; expected escaped daemon to be reparented to server pid {}; actual ppid: {}",
        server.pid(),
        stat.ppid
    );

    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(8), context);

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    assert_process_gone(
        daemon_pid,
        &format!("{context}; escaped descendant must be cleaned up during server shutdown"),
    );
    assert!(
        zombie_children_of(server.pid()).is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {:?}; stderr: {:?}",
        server.pid(),
        zombie_children_of(server.pid()),
        server.stderr_text()
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let stderr = server.stderr_text();
    assert_contains(
        stderr.as_bytes(),
        "escaped descendant processes required server cleanup:",
        &format!("{context}; expected escaped-descendant cleanup intervention log"),
    );
    assert_log_lines_timestamp_order(&stderr);
}
