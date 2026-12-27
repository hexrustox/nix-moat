//! `client_cli` forwarding integration tests.

use std::ffi::OsString;

use crate::harness::{
    assert_contains, assert_empty_stdout, assert_exit_code, assert_not_contains, assert_success,
    client,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;

#[test]
fn client_without_command_reports_clap_usage_error_and_exits_two() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(&mut client(&workspace, &root), "moat client should run");

    let context = "input: no command";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error:",
        &format!("{context}; expected: clap error prefix"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_contains(
        &output.stderr,
        "For more information, try '--help'.",
        &format!("{context}; expected: clap help hint"),
    );
    assert_not_contains(
        &output.stderr,
        b"moat: invalid invocation",
        &format!("{context}; expected: no structured invocation diagnostic"),
    );
}

#[test]
fn client_rejects_unknown_option_before_command_with_clap_usage_and_exits_two() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root).arg("--not-a-client-option"),
        "moat client should run",
    );

    let context = "input: unknown client option --not-a-client-option";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error: unexpected argument '--not-a-client-option' found",
        &format!("{context}; expected: clap unknown-argument error"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_not_contains(
        &output.stderr,
        b"moat: ",
        &format!("{context}; expected: no structured runtime diagnostic"),
    );
}

#[test]
fn client_help_describes_the_client_and_exits_zero() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("NIX_MOAT_PROJECT_ROOT")
            .arg("--help"),
        "moat client should run",
    );

    let context = "input: --help before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &output.stdout,
        "Forward commands to the project's moat server",
        &format!("{context}; expected: client description"),
    );
    assert_contains(
        &output.stdout,
        "Usage: moat",
        &format!("{context}; expected: client usage line"),
    );
    assert_contains(
        &output.stdout,
        "--help",
        &format!("{context}; expected: client help option"),
    );
    assert_contains(
        &output.stdout,
        "--version",
        &format!("{context}; expected: client version option"),
    );
}

#[test]
fn client_version_reports_client_version_and_exits_zero() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("NIX_MOAT_PROJECT_ROOT")
            .arg("--version"),
        "moat client should run",
    );

    let context = "input: --version before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8_lossy(&output.stdout);
    let expected = format!("moat {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        actual, expected,
        "{context}; expected: {expected:?}; actual: {actual:?}"
    );
}

#[test]
fn client_without_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("NIX_MOAT_PROJECT_ROOT")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: missing NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable NIX_MOAT_PROJECT_ROOT: value is not set\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_empty_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env("NIX_MOAT_PROJECT_ROOT", "")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: empty NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable NIX_MOAT_PROJECT_ROOT: value is empty\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_nonexistent_project_root_reports_chdir_failure_and_exits_one() {
    let workspace = Workspace::new();
    let missing_root = workspace.root().join("does-not-exist");

    let output = run_command(
        client(&workspace, &missing_root).arg("anything"),
        "moat client should run",
    );

    let context = format!("input: nonexistent project root {missing_root:?}");
    assert_exit_code(&output, 1, &context);
    assert_empty_stdout(&output, &context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        missing_root.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected: {expected:?}; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_without_server_reports_socket_failure_with_host_devshell_hint_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root).arg("anything"),
        "moat client should run",
    );

    let context = "input: no listening server";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: cannot connect to socket '.nix-moat/server.sock': No such file or directory (os error 2)\n",
            "moat: hint: start the host devshell to launch the moat server\n",
        )
        .as_bytes(),
        "{context}; expected: structured socket diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_rejects_command_frame_over_one_mebibyte_before_connecting() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("oversized-command");
    for _ in 0..33 {
        command.arg(OsString::from("x".repeat(32 * 1024)));
    }
    let output = run_command(
        &mut command,
        "moat client should run and reject oversized command",
    );

    let context = "input: command arguments exceed 1 MiB command frame cap";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot encode command frame: oversized frame",
        &format!("{context}; expected structured command frame limit diagnostic"),
    );
}
