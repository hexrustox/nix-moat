//! `client_forwarding` forwarding integration tests.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

use crate::harness::{
    Server, assert_contains, assert_empty_stdout, assert_exit_code, assert_not_contains,
    assert_success, client, host_shell,
};
use crate::support::process::{StdinInput, run_command, run_command_with_stdin};
use crate::support::workspace::Workspace;

#[test]
fn client_forwards_stdout_stderr_and_exit_status_without_mirroring_to_server_logs() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "fail-command",
        &host_shell(),
        "printf 'child-out\\n'\nprintf 'child-err\\n' >&2\nexit 7",
    );
    let server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    let context = "input: child prints stdout and stderr then exits 7";
    assert_exit_code(&output, 7, context);
    assert_eq!(
        output.stdout,
        b"child-out\n",
        "{context}; expected stdout: {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"child-out\n"),
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.stderr,
        b"child-err\n",
        "{context}; expected stderr: {:?}; actual stderr: {:?}",
        String::from_utf8_lossy(b"child-err\n"),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; child stdout must not reach server stdout; actual: {:?}",
        server.stdout_bytes()
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "accepted '",
        &format!("{context}; server must log accepted commands"),
    );
    assert_contains(
        &server_stderr,
        "exited with status 7",
        &format!("{context}; server must log the exit status"),
    );
    assert_not_contains(
        &server_stderr,
        b"child-out",
        &format!("{context}; child stdout must not be mirrored into server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"child-err",
        &format!("{context}; child stderr must not be mirrored into server logs"),
    );
}

#[test]
fn client_forwards_option_like_arguments_from_command_onward_verbatim() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "dump-args",
        &host_shell(),
        "for arg do\n  printf '%s\\n' \"$arg\"\n done",
    );
    let server = Server::start(&workspace, &root);

    let forwarded = [
        "--env",
        "MOAT_TEST_VALUE=child",
        "--cwd",
        "/tmp",
        "--help",
        "--version",
        "--",
        "-x",
    ];
    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg(&script)
            .args(forwarded),
        "moat client should run",
    );

    let context = "input: option-like arguments after command";
    assert_success(&output, context);
    let expected = format!("{}\n", forwarded.join("\n"));
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected forwarded args on client stdout: {expected:?}; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "accepted '",
        &format!("{context}; server must log accepted commands"),
    );
}

#[test]
fn client_accepts_double_dash_before_command_starting_with_hyphen() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    workspace.install_tool("-dash-command", &host_shell(), "printf 'dash-ran\\n'");
    let server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--")
            .arg("-dash-command")
            .arg("--help"),
        "moat client should run",
    );

    let context = "input: -- -dash-command --help";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"dash-ran\n",
        "{context}; expected stdout: {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"dash-ran\n"),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "accepted '-dash-command' '--help' in",
        &format!("{context}; expected server to receive command and trailing option verbatim"),
    );
}

#[test]
fn client_forwards_stdin_raw_bytes_until_eof_and_closes_child_stdin() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "echo-stdin", &host_shell(), "exec cat");
    let server = Server::start(&workspace, &root);
    let payload = vec![0_u8, 1, 2, b'\n', 0xff, b'a', b'-', 0xfe];
    let context = "input: raw stdin payload including NUL and non-UTF-8 bytes";

    let output = run_command_with_stdin(
        client(&workspace, &root).current_dir(&root).arg(&script),
        StdinInput::Bytes(payload.clone()),
        context,
    );

    assert_success(&output, context);
    assert_eq!(
        output.stdout, payload,
        "{context}; child stdin must receive raw bytes and forward cat output back; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn client_preserves_per_stream_byte_order_and_drains_output_before_exit() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "ordered-output", &host_shell(), "i=0\nwhile [ \"$i\" -lt 50 ]; do\n  printf 'out-%03d\\n' \"$i\"\n  printf 'err-%03d\\n' \"$i\" >&2\n  i=$((i+1))\ndone\nprintf '\\377out-tail\\n'\nprintf '\\376err-tail\\n' >&2");
    let server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    let context = "input: 50 numbered lines on each stream plus raw tails";
    assert_success(&output, context);
    let mut expected_stdout = Vec::new();
    let mut expected_stderr = Vec::new();
    for index in 0..50 {
        expected_stdout.extend_from_slice(format!("out-{index:03}\n").as_bytes());
        expected_stderr.extend_from_slice(format!("err-{index:03}\n").as_bytes());
    }
    expected_stdout.extend_from_slice(b"\xffout-tail\n");
    expected_stderr.extend_from_slice(b"\xfeerr-tail\n");
    assert_eq!(
        output.stdout, expected_stdout,
        "{context}; stdout bytes must preserve per-stream order and raw bytes; actual: {:?}",
        output.stdout
    );
    assert_eq!(
        output.stderr, expected_stderr,
        "{context}; stderr bytes must preserve per-stream order and raw bytes; actual: {:?}",
        output.stderr
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"out-000",
        &format!("{context}; child stdout must not be mirrored to server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"err-000",
        &format!("{context}; child stderr must not be mirrored to server logs"),
    );
}

#[test]
fn client_reports_spawn_enoent_as_127_and_server_keeps_serving() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let missing = workspace.root().join("missing-command");
    let script = workspace.install_script_in(
        &root,
        "after-spawn-failure",
        &host_shell(),
        "printf 'after\\n'",
    );
    let server = Server::start(&workspace, &root);

    let missing_output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&missing),
        "moat client should run",
    );

    let context = format!("input: missing executable {missing:?}");
    assert_exit_code(&missing_output, 127, &context);
    assert_empty_stdout(&missing_output, &context);
    let stderr = String::from_utf8_lossy(&missing_output.stderr);
    assert!(
        stderr.starts_with(&format!("moat: cannot run '{}': ", missing.display())),
        "{context}; expected structured spawn diagnostic; actual: {stderr:?}"
    );
    assert_contains(
        &missing_output.stderr,
        "No such file or directory",
        &format!("{context}; expected OS error cause"),
    );

    let after_output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );
    assert_success(
        &after_output,
        "server must keep serving after spawn failure",
    );
    assert_eq!(
        after_output.stdout, b"after\n",
        "later command must run after spawn failure; actual: {:?}",
        after_output.stdout
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "failed to start: cannot run",
        "server must log spawn failures",
    );
}

#[test]
fn client_reports_other_spawn_failure_as_126() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script =
        workspace.install_script_in(&root, "not-executable", &host_shell(), "printf 'never\\n'");
    fs::set_permissions(&script, Permissions::from_mode(0o644))
        .expect("non-executable test script should be chmod-able");
    let server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root).current_dir(&root).arg(&script),
        "moat client should run",
    );

    let context = format!("input: non-executable script {script:?}");
    assert_exit_code(&output, 126, &context);
    assert_empty_stdout(&output, &context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!("moat: cannot run '{}': ", script.display())),
        "{context}; expected structured spawn diagnostic; actual: {stderr:?}"
    );
    assert_contains(
        &output.stderr,
        "Permission denied",
        &format!("{context}; expected permission cause"),
    );
    assert_contains(
        &server.stderr_bytes(),
        "failed to start: cannot run",
        "server must log other spawn failures",
    );
}
