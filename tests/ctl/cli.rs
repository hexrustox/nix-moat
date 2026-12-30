//! `moat-ctl` command-line parsing, help, version, and usage errors.

use super::*;

#[test]
fn bare_invocation_requires_a_subcommand_and_exits_2_with_clap_usage() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace.base_command(&project).run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "bare moat-ctl must exit 2; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(&output, "bare moat-ctl must not write to stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Usage: moat-ctl <COMMAND>")
            && stderr.contains("Commands:")
            && stderr.contains("shell-hook")
            && !stderr.starts_with("moat-ctl: "),
        "bare moat-ctl must print standard clap usage output to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "bare moat-ctl must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "bare moat-ctl must fail before any filesystem or cache action"
    );
}

#[test]
fn help_prints_shell_hook_subcommand_to_stdout_and_exits_0() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("--help")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "--help must exit 0; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "--help must keep stderr empty; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Usage: moat-ctl")
            && stdout.contains("Commands:")
            && stdout.contains("shell-hook")
            && stdout.contains("direnv-watch-files")
            && stdout.contains("start")
            && stdout.contains("stop")
            && stdout.contains("restart")
            && stdout.contains("teardown"),
        "--help must list the shell-hook, direnv-watch-files, start, stop, restart, and teardown subcommands; actual: {stdout:?}"
    );
    assert!(
        stdout.contains("direnv-watch-files")
            && stdout.contains("direnv watch commands")
            && stdout.contains("configured watch files"),
        "--help must describe direnv-watch-files printing direnv watch commands for the configured watch files; actual: {stdout:?}"
    );
    assert!(
        stdout.contains("shell-hook")
            && stdout.contains("assignments")
            && stdout.contains("project root")
            && stdout.contains("PATH"),
        "--help must describe shell-hook printing host devshell assignments for the project root, container, and PATH; actual: {stdout:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--help must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn version_prints_to_stdout_and_exits_0() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("--version")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "--version must exit 0; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "--version must keep stderr empty; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("moat-ctl {}\n", env!("CARGO_PKG_VERSION")),
        "--version must print the binary name and version to stdout"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--version must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn unknown_subcommand_prints_clap_usage_error_and_exits_2() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("unknown-command")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown subcommand must exit 2; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(&output, "unknown subcommand must not write to stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error: ")
            && stderr.contains("unrecognized subcommand")
            && stderr.contains("Usage: moat-ctl"),
        "unknown subcommand must print standard clap usage error to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unknown subcommand must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn shell_hook_rejects_unknown_options_with_clap_usage_error_before_config_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .args(["shell-hook", "--image-ref", "ignored-image"])
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown shell-hook option must exit 2 before configuration validation; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(
        &output,
        "unknown shell-hook option must not write to stdout",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error: ")
            && stderr.contains("unexpected argument")
            && stderr.contains("Usage: moat-ctl shell-hook"),
        "unknown shell-hook option must print standard clap usage error to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unknown shell-hook option must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "unknown shell-hook option must fail before any filesystem or cache action"
    );
}
