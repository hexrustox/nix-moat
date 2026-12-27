//! `server_forwarding` forwarding integration tests.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStringExt;
use std::time::{Duration, Instant};

use crate::harness::{
    PanicRelease, RunningClient, Server, assert_contains, assert_log_line_format,
    assert_log_lines_timestamp_order, assert_not_contains, assert_success, client,
    connect_with_timeout, frame, host_shell, wait_for_path, wait_for_stderr_contains,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

#[test]
fn server_passes_arguments_directly_without_shell_and_preserves_non_utf8_bytes() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "dump-args",
        &host_shell(),
        "for arg do\n  printf '%s' \"$arg\"\n  printf '\\000'\n done",
    );
    let server = Server::start(&workspace, &root);

    let arguments = vec![
        OsString::from("two words"),
        OsString::from("$MOAT_TEST_ENV"),
        OsString::from("*.rs"),
        OsString::from("; echo injected"),
        OsString::new(),
        OsString::from_vec(vec![0xff, 0xfe, b'a']),
    ];
    let mut command_args = Vec::with_capacity(arguments.len() + 1);
    command_args.push(script.into_os_string());
    command_args.extend(arguments.iter().cloned());

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .args(&command_args),
        "moat client should run",
    );

    let context = "input: literal raw arguments including non-UTF-8";
    assert_success(&output, context);
    let mut expected = Vec::new();
    for argument in &arguments {
        expected.extend_from_slice(argument.as_encoded_bytes());
        expected.push(0);
    }
    assert_eq!(
        output.stdout, expected,
        "{context}; client stdout must preserve literal raw argument bytes; actual: {:?}",
        output.stdout
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "two words",
        &format!("{context}; server command log must include forwarded argument text"),
    );
    assert_contains(
        &server_stderr,
        "dump-args",
        &format!("{context}; server command log must include the command path"),
    );
}

#[test]
fn server_logs_untrusted_arguments_escaped_in_formatted_single_lines() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "log-escaped-args", &host_shell(), "exit 0");
    let server = Server::start(&workspace, &root);
    let arguments = [
        OsString::from("line\nwith\rcarriage"),
        OsString::from("quote'back\\slash"),
        OsString::from_vec(vec![0xff, 0xfe]),
    ];
    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg(&script).args(&arguments);
    let output = run_command(&mut command, "moat client should run");
    let context = "input: arguments with newline, control, quote, backslash, and non-UTF-8 bytes";
    assert_success(&output, context);

    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "{context}; expected readiness, acceptance, and outcome lines; actual stderr: {stderr:?}"
    );
    for line in &lines {
        assert_log_line_format(line);
    }
    assert_eq!(
        log_event(lines[0]),
        "listening on '.nix-moat/server.sock'",
        "{context}; expected readiness event; actual stderr: {stderr:?}"
    );
    let expected_acceptance = format!(
        "command 0: accepted '{}' 'line\\nwith\\rcarriage' \"quote'back\\\\slash\" '\\xff\\xfe' in '{}'",
        script.display(),
        root.display()
    );
    assert_eq!(
        log_event(lines[1]),
        expected_acceptance,
        "{context}; expected quoted and escaped acceptance event; actual stderr: {stderr:?}"
    );
    assert_eq!(
        log_event(lines[2]),
        "command 0: exited with status 0",
        "{context}; expected outcome event with command ID; actual stderr: {stderr:?}"
    );
}

#[test]
fn server_truncates_oversized_log_line_keeping_prefix_and_command_id() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "log-truncated-arg", &host_shell(), "exit 0");
    let server = Server::start(&workspace, &root);
    let large_argument = "y".repeat(5_000);
    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg(&script)
            .arg(&large_argument),
        "moat client should run",
    );
    let context = "input: forwarded argument producing oversized log line";
    assert_success(&output, context);

    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "{context}; expected readiness, acceptance, and outcome lines; actual stderr: {stderr:?}"
    );
    for line in &lines {
        assert_log_line_format(line);
    }
    let acceptance = lines[1];
    assert!(
        acceptance.len() < 4096,
        "{context}; expected finished log line at most 4096 bytes including newline; actual acceptance length: {}",
        acceptance.len() + 1
    );
    assert!(
        acceptance.contains(" INFO moat-server: command 0: accepted '"),
        "{context}; expected fixed prefix and command ID intact; actual acceptance: {acceptance:?}"
    );
    assert!(
        acceptance.ends_with(" ... [truncated]"),
        "{context}; expected truncation marker; actual acceptance tail: {:?}",
        &acceptance[acceptance.len().saturating_sub(60)..]
    );
    assert_eq!(
        log_event(lines[2]),
        "command 0: exited with status 0",
        "{context}; expected outcome event with command ID; actual stderr: {stderr:?}"
    );
}

fn log_event(line: &str) -> &str {
    let Some((_, event)) = line.split_once(" moat-server: ") else {
        panic!("log line must contain fixed moat-server prefix; actual: {line:?}");
    };
    event
}

#[test]
fn server_runs_forwarded_commands_concurrently() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let first_script = workspace.install_script_in(&root, "first-concurrent", &host_shell(), ": > first.started\nwhile [ ! -e second.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\nprintf 'first-end\\n'");
    let second_script = workspace.install_script_in(&root, "second-concurrent", &host_shell(), ": > second.started\nwhile [ ! -e first.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\nprintf 'second-end\\n'");
    let server = Server::start(&workspace, &root);

    // Workflow: start both clients before either can leave its barrier.
    let mut first_command = client(&workspace, &root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first concurrent client");
    let mut second_command = client(&workspace, &root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second concurrent client");
    let deadline = Instant::now() + Duration::from_secs(10);

    let first_output = first.wait(deadline, "input: first concurrent client");
    let second_output = second.wait(deadline, "input: second concurrent client");

    let context = "input: two clients waiting on each other's started marker";
    assert_success(&first_output, &format!("{context}; first client"));
    assert_success(&second_output, &format!("{context}; second client"));
    assert_eq!(
        first_output.stdout, b"first-end\n",
        "{context}; first client expected its own output; actual: {:?}",
        first_output.stdout
    );
    assert_eq!(
        second_output.stdout, b"second-end\n",
        "{context}; second client expected its own output; actual: {:?}",
        second_output.stdout
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn server_isolates_stdout_and_stderr_across_concurrent_connections() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script_body = |name: &str, peer: &str| {
        format!(
            ": > {name}.started\nwhile [ ! -e {peer}.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\ni=0\nwhile [ \"$i\" -lt 50 ]; do\n  printf '{name}-out-%03d\\n' \"$i\"\n  printf '{name}-err-%03d\\n' \"$i\" >&2\n  i=$((i+1))\ndone\nprintf '{name}-tail-out\\n'\nprintf '{name}-tail-err\\n' >&2"
        )
    };
    let first_script = workspace.install_script_in(
        &root,
        "first-isolated",
        &host_shell(),
        &script_body("first", "second"),
    );
    let second_script = workspace.install_script_in(
        &root,
        "second-isolated",
        &host_shell(),
        &script_body("second", "first"),
    );
    let server = Server::start(&workspace, &root);

    // Workflow: run two clients whose output overlaps after a shared barrier.
    let mut first_command = client(&workspace, &root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first isolated client");
    let mut second_command = client(&workspace, &root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second isolated client");
    let deadline = Instant::now() + Duration::from_secs(10);
    let first_output = first.wait(deadline, "input: first isolated client");
    let second_output = second.wait(deadline, "input: second isolated client");

    let expected = |name: &str| {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for index in 0..50 {
            stdout.extend_from_slice(format!("{name}-out-{index:03}\n").as_bytes());
            stderr.extend_from_slice(format!("{name}-err-{index:03}\n").as_bytes());
        }
        stdout.extend_from_slice(format!("{name}-tail-out\n").as_bytes());
        stderr.extend_from_slice(format!("{name}-tail-err\n").as_bytes());
        (stdout, stderr)
    };
    let (expected_first_stdout, expected_first_stderr) = expected("first");
    let (expected_second_stdout, expected_second_stderr) = expected("second");
    let context = "input: two concurrent clients emitting numbered stdout and stderr";
    assert_success(&first_output, &format!("{context}; first client"));
    assert_success(&second_output, &format!("{context}; second client"));
    assert_eq!(
        first_output.stdout, expected_first_stdout,
        "{context}; first client stdout must contain only first command output; actual: {:?}",
        first_output.stdout
    );
    assert_eq!(
        first_output.stderr, expected_first_stderr,
        "{context}; first client stderr must contain only first command stderr; actual: {:?}",
        first_output.stderr
    );
    assert_eq!(
        second_output.stdout, expected_second_stdout,
        "{context}; second client stdout must contain only second command output; actual: {:?}",
        second_output.stdout
    );
    assert_eq!(
        second_output.stderr, expected_second_stderr,
        "{context}; second client stderr must contain only second command stderr; actual: {:?}",
        second_output.stderr
    );
    let server_stderr = server.stderr_bytes();
    for forbidden in [
        "first-out-000",
        "first-err-000",
        "second-out-000",
        "second-err-000",
    ] {
        assert_not_contains(
            &server_stderr,
            forbidden.as_bytes(),
            &format!("{context}; child output must not reach server logs"),
        );
    }
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies write-time ordering and timestamp agreement for interleaved command logs"
)]
fn server_logs_concurrent_commands_in_write_order_not_connection_arrival_order() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release-first");
    let _release_guard = PanicRelease::new(release.clone());
    let first_script = workspace.install_script_in(
        &root,
        "first-logged",
        &host_shell(),
        ": > first.started\nwhile [ ! -e release-first ]; do :; done\nprintf 'first-done\\n'",
    );
    let second_script = workspace.install_script_in(
        &root,
        "second-logged",
        &host_shell(),
        "printf 'second-done\\n'",
    );
    let server = Server::start(&workspace, &root);

    let mut first_command = client(&workspace, &root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: gated first logged client");
    wait_for_path(
        &root.join("first.started"),
        "input: first logged command start",
    );
    let first_command_line = format!(
        "command 0: accepted '{}' in '{}'",
        first_script.display(),
        root.display()
    );
    wait_for_stderr_contains(
        &server,
        &first_command_line,
        "server must log the first command while it runs",
    );

    let mut second_command = client(&workspace, &root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second logged client");
    let deadline = Instant::now() + Duration::from_secs(10);
    let second_output = second.wait(deadline, "input: second logged client");
    assert_success(
        &second_output,
        "second logged client must finish while first is gated",
    );
    assert_eq!(
        second_output.stdout, b"second-done\n",
        "second logged client must receive its own output before first is released; actual: {:?}",
        second_output.stdout
    );

    let second_command_line = format!(
        "command 1: accepted '{}' in '{}'",
        second_script.display(),
        root.display()
    );
    wait_for_stderr_contains(
        &server,
        &second_command_line,
        "server must log the second command while first is gated",
    );
    wait_for_stderr_contains(
        &server,
        "command 1: exited with status 0",
        "server must log the second exit while first is gated",
    );
    let stderr_before_release = server.stderr_text();
    assert_log_lines_timestamp_order(&stderr_before_release);
    let events_before_release: Vec<String> = stderr_before_release
        .lines()
        .map(|line| log_event(line).to_owned())
        .collect();
    assert_eq!(
        events_before_release,
        vec![
            "listening on '.nix-moat/server.sock'".to_owned(),
            first_command_line.clone(),
            second_command_line.clone(),
            "command 1: exited with status 0".to_owned(),
        ],
        "log lines before releasing first must follow write time, not group by connection; actual: {events_before_release:?}"
    );

    fs::write(&release, b"release\n").expect("test should release the first command gate");
    let first_output = first.wait(deadline, "input: gated first logged client");
    assert_success(
        &first_output,
        "first logged client must finish after gate release",
    );
    assert_eq!(
        first_output.stdout, b"first-done\n",
        "first logged client must receive its own output; actual: {:?}",
        first_output.stdout
    );

    let final_stderr = server.stderr_text();
    assert_log_lines_timestamp_order(&final_stderr);
    let final_events: Vec<String> = final_stderr
        .lines()
        .map(|line| log_event(line).to_owned())
        .collect();
    assert_eq!(
        final_events,
        vec![
            "listening on '.nix-moat/server.sock'".to_owned(),
            first_command_line,
            second_command_line,
            "command 1: exited with status 0".to_owned(),
            "command 0: exited with status 0".to_owned(),
        ],
        "final log must preserve write-time order with complete serialized lines; actual: {final_events:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts concurrent commands and verifies every serialized log event"
)]
fn server_serializes_log_lines_from_concurrent_commands() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release.clone());
    let client_count = 4_usize;
    let server = Server::start(&workspace, &root);
    let mut clients = Vec::new();
    let mut forwarded_commands = Vec::new();
    for index in 0..client_count {
        let script = workspace.install_script_in(&root, &format!("serialized-{index}"), &host_shell(), &format!(
                ": > started-{index}\nwhile [ ! -e release ]; do\n  sleep 0.01\ndone\nprintf 'client-{index}-done\\n'"
            ));
        let token = format!("{index:02}-{}", "x".repeat(1024));
        forwarded_commands.push((script.clone(), token.clone()));
        let mut command = client(&workspace, &root);
        command.current_dir(&root).arg(&script).arg(&token);
        clients.push(RunningClient::spawn(
            command,
            &format!("input: serialized log client {index}"),
        ));
    }
    for index in 0..client_count {
        wait_for_path(
            &root.join(format!("started-{index}")),
            &format!("input: serialized log client {index} started marker"),
        );
    }
    fs::write(&release, b"release\n").expect("test should release all serialized log clients");
    for (index, client_run) in clients.into_iter().enumerate() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let output = client_run.wait(deadline, &format!("input: serialized log client {index}"));
        assert_success(&output, &format!("input: serialized log client {index}"));
        let expected_stdout = format!("client-{index}-done\n");
        assert_eq!(
            output.stdout,
            expected_stdout.as_bytes(),
            "input: serialized log client {index}; expected stdout {expected_stdout:?}; actual stdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    let stderr = server.stderr_bytes();
    assert!(
        stderr.ends_with(b"\n"),
        "input: concurrent log lines; expected trailing newline; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    let stderr_text = std::str::from_utf8(&stderr).expect("server log output must be UTF-8");
    assert_log_lines_timestamp_order(stderr_text);
    let lines: Vec<&str> = stderr_text.lines().collect();
    assert_eq!(
        lines.len(),
        1 + client_count * 2,
        "input: {client_count} concurrent long commands; expected readiness, acceptance, and outcome line per command; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        log_event(lines[0]),
        "listening on '.nix-moat/server.sock'",
        "expected readiness event first; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    let mut events_by_command_id: HashMap<String, Vec<String>> = HashMap::new();
    for line in &lines[1..] {
        let event = log_event(line);
        let (command_field, event_body) = event
            .strip_prefix("command ")
            .and_then(|rest| rest.split_once(": "))
            .unwrap_or_else(|| panic!("expected command-scoped event; actual line: {line:?}"));
        events_by_command_id
            .entry(command_field.to_owned())
            .or_default()
            .push(event_body.to_owned());
    }
    assert_eq!(
        events_by_command_id.len(),
        client_count,
        "input: {client_count} concurrent commands; expected unique command IDs; actual keys: {:?}; stderr: {:?}",
        events_by_command_id.keys().collect::<Vec<_>>(),
        String::from_utf8_lossy(&stderr)
    );
    let mut assigned_ids = HashSet::new();
    for (script, token) in &forwarded_commands {
        let expected_prefix = format!("accepted '{}'", script.display());
        let matching: Vec<&String> = events_by_command_id
            .iter()
            .filter(|(_, events)| {
                events
                    .iter()
                    .any(|event| event.starts_with(&expected_prefix))
            })
            .map(|(command_id, _)| command_id)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "expected one accepted event per forwarded script {}; actual: {:?}; stderr: {:?}",
            script.display(),
            events_by_command_id,
            String::from_utf8_lossy(&stderr)
        );
        let command_id = matching[0].clone();
        assert!(
            assigned_ids.insert(command_id.clone()),
            "each command ID must map to one script; duplicate assignment: {command_id}; stderr: {:?}",
            String::from_utf8_lossy(&stderr)
        );
        let expected_accepted = format!(
            "command {command_id}: accepted '{}' '{token}' in '{}'",
            script.display(),
            root.display()
        );
        let events = &events_by_command_id[&command_id];
        assert_eq!(
            events.len(),
            2,
            "each command must log acceptance and outcome; actual events for command {command_id}: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| { format!("command {command_id}: {event}") == expected_accepted }),
            "expected complete accepted event {expected_accepted:?}; actual events: {events:?}"
        );
        assert!(
            events.iter().any(|event| event == "exited with status 0"),
            "expected complete exited event for command {command_id}; actual events: {events:?}"
        );
    }
}

#[test]
fn server_serves_other_connections_when_malformed_connection_is_rejected() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release.clone());
    let active_script = workspace.install_script_in(
        &root,
        "active-during-rejection",
        &host_shell(),
        ": > active.started\nwhile [ ! -e release ]; do :; done\nprintf 'active-done\\n'",
    );
    let follow_up_script = workspace.install_script_in(
        &root,
        "follow-up-during-rejection",
        &host_shell(),
        "printf 'follow-up\\n'",
    );
    let server = Server::start(&workspace, &root);

    let mut active_command = client(&workspace, &root);
    active_command.current_dir(&root).arg(&active_script);
    let active = RunningClient::spawn(active_command, "input: active command during rejection");
    wait_for_path(
        &root.join("active.started"),
        "input: active command before malformed connection",
    );

    let mut malformed = connect_with_timeout(&root);
    malformed
        .write_all(&frame(wire::KIND_COMMAND, b"not a handshake"))
        .expect("malformed handshake should be writable");
    malformed
        .shutdown(Shutdown::Write)
        .expect("malformed handshake should half-close");
    wait_for_stderr_contains(
        &server,
        "expected client magic/version frame",
        "server must reject malformed connection while active command runs",
    );
    let mut malformed_response = Vec::new();
    match malformed.read_to_end(&mut malformed_response) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("malformed connection response should be readable: {error}"),
    }
    assert!(
        malformed_response.is_empty(),
        "malformed connection must be closed without response; actual: {malformed_response:?}"
    );

    let mut follow_up_command = client(&workspace, &root);
    follow_up_command.current_dir(&root).arg(&follow_up_script);
    let follow_up = RunningClient::spawn(
        follow_up_command,
        "input: follow-up command after rejection",
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let follow_up_output = follow_up.wait(deadline, "input: follow-up command after rejection");
    assert_success(
        &follow_up_output,
        "input: follow-up command while malformed connection is rejected",
    );
    assert_eq!(
        follow_up_output.stdout, b"follow-up\n",
        "valid connection must run while another command is active and malformed connection rejected; actual: {:?}",
        follow_up_output.stdout
    );

    fs::write(&release, b"release\n").expect("test should release the active command");
    let active_output = active.wait(deadline, "input: active command during rejection");
    assert_success(
        &active_output,
        "active command must survive malformed connection",
    );
    assert_eq!(
        active_output.stdout, b"active-done\n",
        "active command output must be delivered after malformed connection rejection; actual: {:?}",
        active_output.stdout
    );
}
