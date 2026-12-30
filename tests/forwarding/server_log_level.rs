//! `server_log_level` forwarding integration tests.

use std::fs;
use std::process::Stdio;
use std::time::Duration;

use crate::harness::{
    POLL_INTERVAL, Server, assert_exit_code, assert_log_line_format,
    assert_log_lines_timestamp_order, assert_success, client, client_hello_payload, frame,
    host_shell, raw_exchange, server_hello_payload, signal_test_process, wait_for_server_exit,
};
use crate::support::polling::wait_until;
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

fn foreign_hello_frame() -> Vec<u8> {
    frame(
        wire::KIND_CLIENT_HELLO,
        &client_hello_payload(wire::VERSION + 1),
    )
}

fn expected_server_hello_frame() -> Vec<u8> {
    frame(
        wire::KIND_SERVER_HELLO,
        &server_hello_payload(wire::VERSION),
    )
}

fn stop_with_socket_removal_failure(server: &mut Server, context: &str) -> String {
    fs::remove_file(&server.socket).unwrap_or_else(|error| {
        panic!(
            "{context}; expected command socket {:?} to be removable before shutdown; actual error: {error}",
            server.socket
        )
    });
    fs::create_dir(&server.socket).unwrap_or_else(|error| {
        panic!(
            "{context}; expected command socket path {:?} to be replaceable with a directory; actual error: {error}",
            server.socket
        )
    });
    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(server, Duration::from_secs(5), context);
    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server exit status 0; actual status {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    server.stderr_text()
}

#[test]
fn server_defaults_to_info_and_filters_log_levels_by_configured_threshold() {
    let cases: [(&str, Option<&str>, &[&str]); 4] = [
        ("absent", None, &["INFO", "WARNING", "ERROR"]),
        ("info", Some("info"), &["INFO", "WARNING", "ERROR"]),
        ("warning", Some("warning"), &["WARNING", "ERROR"]),
        ("error", Some("error"), &["ERROR"]),
    ];

    for (label, configured, expected_levels) in cases {
        let workspace = Workspace::new();
        let root = workspace.create_project("project");
        let script = workspace.install_script_in(
            &root,
            "log-level-command",
            &host_shell(),
            "printf 'ok\\n'",
        );
        let envs: Vec<(&str, &str)> = match configured {
            Some(value) => vec![("__NIX_MOAT_LOG_LEVEL", value)],
            None => Vec::new(),
        };
        let mut server = Server::start_with(&workspace, &root, &envs, Stdio::null());
        let context = format!("input: __NIX_MOAT_LOG_LEVEL={configured:?} ({label})");

        let output = run_command(
            client(&workspace, &root).current_dir(&root).arg(&script),
            &format!("{context}; moat client should run"),
        );
        assert_success(&output, &context);
        assert_eq!(
            output.stdout,
            b"ok\n",
            "{context}; expected forwarded command stdout {:?}; actual: {:?}",
            "ok\n",
            String::from_utf8_lossy(&output.stdout)
        );

        let response = raw_exchange(&root, &foreign_hello_frame());
        assert_eq!(
            response,
            expected_server_hello_frame(),
            "{context}; expected protocol response unchanged for a foreign client version"
        );

        let stderr = stop_with_socket_removal_failure(&mut server, &context);
        let lines: Vec<&str> = stderr.lines().collect();
        for line in &lines {
            assert_log_line_format(line);
        }
        assert_log_lines_timestamp_order(&stderr);
        assert!(
            !stderr.contains(" DEBUG "),
            "{context}; expected no DEBUG log level; actual stderr: {stderr:?}"
        );
        for level in ["INFO", "WARNING", "ERROR"] {
            let marker = format!(" {level} moat-server: ");
            let present = stderr.contains(&marker);
            let expected = expected_levels.contains(&level);
            assert_eq!(
                present, expected,
                "{context}; expected {level} lines present={expected}; actual stderr: {stderr:?}"
            );
        }
        let expected_fragments: &[&str] = match label {
            "absent" | "info" => &[
                "INFO moat-server: listening on '.nix-moat/server.sock'",
                "INFO moat-server: command 0: accepted",
                "INFO moat-server: command 0: exited with status 0",
                "WARNING moat-server: rejected connection: client protocol version",
                "INFO moat-server: shutting down on signal 15",
                "ERROR moat-server: failed to remove command socket",
            ],
            "warning" => &[
                "WARNING moat-server: rejected connection: client protocol version",
                "ERROR moat-server: failed to remove command socket",
            ],
            "error" => &["ERROR moat-server: failed to remove command socket"],
            other => panic!("unexpected threshold case {other:?}"),
        };
        for fragment in expected_fragments {
            assert!(
                stderr.contains(fragment),
                "{context}; expected stderr to contain {fragment:?}; actual stderr: {stderr:?}"
            );
        }
        assert_eq!(
            lines.len(),
            expected_fragments.len(),
            "{context}; expected only threshold-qualified lines (no blank or placeholder lines); actual stderr: {stderr:?}"
        );
    }
}

#[test]
fn server_rejects_empty_or_invalid_log_level_at_startup_without_echo_or_filesystem_work() {
    let cases: [(&str, &str, &str); 5] = [
        ("empty", "", "read log level configuration: value is empty"),
        (
            "unsupported",
            "debug",
            "read log level configuration: invalid log level: expected 'error', 'warning', or 'info'",
        ),
        (
            "uppercase",
            "INFO",
            "read log level configuration: invalid log level: expected 'error', 'warning', or 'info'",
        ),
        (
            "leading whitespace",
            " warning",
            "read log level configuration: invalid log level: expected 'error', 'warning', or 'info'",
        ),
        (
            "trailing whitespace",
            "warning ",
            "read log level configuration: invalid log level: expected 'error', 'warning', or 'info'",
        ),
    ];

    for (label, value, expected_cause) in cases {
        let workspace = Workspace::new();
        let root = workspace.create_project("project");
        let mut server = Server::spawn_with(
            &workspace,
            &root,
            &[("__NIX_MOAT_LOG_LEVEL", value)],
            Stdio::null(),
        );
        let context = format!("input: {label} __NIX_MOAT_LOG_LEVEL={value:?}");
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
            "{context}; expected nonzero exit status; actual {status:?}; stderr: {:?}",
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
                && lines[0].contains(expected_cause),
            "{context}; expected operational startup log containing {expected_cause:?}; actual stderr: {stderr:?}"
        );
        assert!(
            !stderr.contains("__NIX_MOAT_LOG_LEVEL"),
            "{context}; startup log must not include environment names; actual stderr: {stderr:?}"
        );
        if !value.is_empty() {
            assert!(
                !stderr.contains(value),
                "{context}; startup log must not echo the invalid value; actual stderr: {stderr:?}"
            );
        }
        assert!(
            !server.socket.exists() && !root.join(".nix-moat").exists(),
            "{context}; expected socket {:?} and .nix-moat absent after invalid log level; actual socket exists: {}, .nix-moat exists: {}",
            server.socket,
            server.socket.exists(),
            root.join(".nix-moat").exists()
        );
    }
}

#[test]
fn server_emits_probe_timeout_startup_error_under_every_valid_log_level() {
    let probe_cases = [
        (
            "abc",
            "read probe timeout configuration: invalid probe timeout: expected a non-negative integer number of seconds",
        ),
        ("", "read probe timeout configuration: value is empty"),
    ];
    for level in ["info", "warning", "error"] {
        for (probe_value, expected_cause) in probe_cases {
            let workspace = Workspace::new();
            let root = workspace.create_project("project");
            let mut server = Server::spawn_with(
                &workspace,
                &root,
                &[
                    ("__NIX_MOAT_LOG_LEVEL", level),
                    ("__NIX_MOAT_PROBE_TIMEOUT", probe_value),
                ],
                Stdio::null(),
            );
            let context = format!(
                "input: __NIX_MOAT_LOG_LEVEL={level:?} with __NIX_MOAT_PROBE_TIMEOUT={probe_value:?}"
            );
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
                "{context}; expected nonzero exit status; actual {status:?}; stderr: {:?}",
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
                    && lines[0].contains(expected_cause),
                "{context}; expected probe timeout startup failure containing {expected_cause:?}; actual stderr: {stderr:?}"
            );
            assert!(
                !stderr.contains("__NIX_MOAT_PROBE_TIMEOUT")
                    && !stderr.contains("__NIX_MOAT_LOG_LEVEL"),
                "{context}; startup log must not include environment names; actual stderr: {stderr:?}"
            );
            if !probe_value.is_empty() {
                assert!(
                    !stderr.contains(probe_value),
                    "{context}; startup log must not echo the invalid probe timeout; actual stderr: {stderr:?}"
                );
            }
            assert!(
                !server.socket.exists() && !root.join(".nix-moat").exists(),
                "{context}; expected socket {:?} and .nix-moat absent after invalid probe timeout; actual socket exists: {}, .nix-moat exists: {}",
                server.socket,
                server.socket.exists(),
                root.join(".nix-moat").exists()
            );
        }
    }
}

#[test]
fn server_captures_and_removes_owned_log_level_before_forwarding_commands() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-log-level",
        &host_shell(),
        concat!(
            "printf 'level=%s\\n' \"${__NIX_MOAT_LOG_LEVEL-unset}\"\n",
            "printf 'unowned=%s\\n' \"${MOAT_UNOWNED-unset}\"\n",
        ),
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[
            ("__NIX_MOAT_LOG_LEVEL", "warning"),
            ("MOAT_UNOWNED", "kept"),
        ],
        Stdio::null(),
    );
    let context =
        "input: server started with __NIX_MOAT_LOG_LEVEL=warning and unowned MOAT_UNOWNED";

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        &format!("{context}; moat client should run"),
    );

    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"level=unset\nunowned=kept\n",
        "{context}; expected server-owned log level removed and unowned variable kept; actual stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn server_error_threshold_preserves_command_streams_exit_status_and_protocol() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "filtered-fail-command",
        &host_shell(),
        "printf 'child-out\\n'\nprintf 'child-err\\n' >&2\nexit 7",
    );
    let mut server = Server::start_with(
        &workspace,
        &root,
        &[("__NIX_MOAT_LOG_LEVEL", "error")],
        Stdio::null(),
    );
    let context = "input: __NIX_MOAT_LOG_LEVEL=error with failing forwarded command";

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        &format!("{context}; moat client should run"),
    );

    assert_exit_code(&output, 7, context);
    assert_eq!(
        output.stdout,
        b"child-out\n",
        "{context}; expected forwarded stdout unchanged; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.stderr,
        b"child-err\n",
        "{context}; expected forwarded stderr unchanged; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = raw_exchange(&root, &foreign_hello_frame());
    assert_eq!(
        response,
        expected_server_hello_frame(),
        "{context}; expected protocol response unchanged under filtering"
    );
    signal_test_process(server.pid(), "TERM");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(5), context);
    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server exit status 0; actual status {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let stderr = server.stderr_text();
    assert!(
        stderr.is_empty(),
        "{context}; expected no server log lines below ERROR threshold; actual stderr: {stderr:?}"
    );
}
