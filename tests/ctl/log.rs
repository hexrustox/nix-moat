//! Container log streaming through `moat-ctl log`.

use super::*;

#[test]
fn log_streams_podman_logs_to_inherited_streams_without_config_or_state_messages() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_LOGS_STDOUT", "server ready\nlog line\n")
        .env("FAKE_PODMAN_LOGS_STDERR", "podman warning\n")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log of a moat container should exit with Podman's status; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "server ready\nlog line\n",
        "log must pass Podman stdout through unchanged"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "podman warning\n",
        "log must pass Podman stderr through unchanged without State messages"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must stream the container logs directly without a container pre-check"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "log must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "log must not create the runtime or cache directory"
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("log without configuration");
}

#[test]
fn log_forwards_follow_and_tail_options_and_accepts_hidden_logs_alias() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let cases: [(&str, &[&str], &[&str]); 3] = [
        (
            "short follow with tail",
            &["-f", "--tail", "25"],
            &["logs", "--follow", "--tail", "25", &container],
        ),
        (
            "long follow with zero tail",
            &["--follow", "--tail", "0"],
            &["logs", "--follow", "--tail", "0", &container],
        ),
        (
            "hidden logs alias with tail",
            &["--tail", "7"],
            &["logs", "--tail", "7", &container],
        ),
    ];

    for (index, (case, options, expected_args)) in cases.iter().enumerate() {
        workspace.clear_logs();
        let subcommand = if index == 2 { "logs" } else { "log" };
        let output = workspace
            .base_command(&project)
            .arg(subcommand)
            .args(*options)
            .env("__NIX_MOAT_CONTAINER", &container)
            .env("FAKE_PODMAN_LOGS_STDOUT", format!("{case}\n"))
            .run(&format!("{case}: moat-ctl should run"));

        assert_eq!(
            output.status.code(),
            Some(0),
            "{case}: log options should succeed; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{case}\n"),
            "{case}: log output must pass through unchanged"
        );
        assert!(
            output.stderr.is_empty(),
            "{case}: log must not emit State messages; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            workspace.podman_lifecycle_calls(),
            vec![string_args(expected_args)],
            "{case}: log must forward follow and tail options to podman logs"
        );
    }
}

#[test]
fn help_lists_log_subcommand_without_hidden_logs_alias() {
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
        stdout.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "log" || trimmed.starts_with("log ")
        }),
        "--help must list the log subcommand; actual: {stdout:?}"
    );
    assert!(
        !stdout.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "logs" || trimmed.starts_with("logs ")
        }),
        "--help must not list the hidden logs alias as a subcommand; actual: {stdout:?}"
    );
    assert!(
        !stdout.contains("[aliases"),
        "--help must not show the hidden logs alias; actual: {stdout:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--help must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn log_rejects_invalid_or_missing_tail_with_clap_usage_error() {
    let cases: [(&str, &[&str]); 2] = [
        ("non-numeric tail", &["log", "--tail", "nope"]),
        ("missing tail value", &["log", "--tail"]),
    ];

    for (case, args) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .args(args)
            .run(&format!("{case}: moat-ctl should run"));

        assert_eq!(
            output.status.code(),
            Some(2),
            "{case}: invalid log usage must exit 2; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_stdout_empty(
            &output,
            "{case}: invalid log usage must not write to stdout",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("error: ")
                && stderr.contains("--tail")
                && stderr.contains("For more information, try '--help'."),
            "{case}: invalid log usage must print standard clap usage error to stderr; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case}: invalid log usage must not invoke tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_returns_podman_nonzero_exit_status_unchanged_without_error_format() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    for status in [1, 7, 42, 125] {
        workspace.clear_logs();
        let output = workspace
            .base_command(&project)
            .arg("log")
            .env("__NIX_MOAT_CONTAINER", &container)
            .env("FAKE_PODMAN_LOGS_STDOUT", format!("stdout for {status}\n"))
            .env("FAKE_PODMAN_LOGS_STDERR", format!("stderr for {status}\n"))
            .env("FAKE_PODMAN_LOGS_STATUS", status.to_string())
            .run(&format!("status {status}: moat-ctl should run"));

        assert_eq!(
            output.status.code(),
            Some(status),
            "status {status}: log must return Podman's exit status unchanged; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("stdout for {status}\n"),
            "status {status}: log must preserve Podman stdout verbatim"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("stderr for {status}\n"),
            "status {status}: log must preserve Podman stderr verbatim without structured error or State message output"
        );
        assert_eq!(
            workspace.podman_lifecycle_calls(),
            vec![string_args(&["logs", &container])],
            "status {status}: nonzero log status must not trigger retries or extra Podman calls"
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "status {status}: log must not invoke nix-store; actual: {:?}",
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_spawn_failure_reports_structured_error_and_exits_1() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    workspace.remove_tool("podman");

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("__NIX_MOAT_CONTAINER", "log-spawn-failure-container")
        .path_mode(PathMode::Isolated)
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "log must report a structured failure when podman cannot spawn",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot run 'podman': "),
        "log spawn failure must use the structured moat-ctl error format; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("No such file or directory"),
        "log spawn failure must include the operating-system cause; actual: {stderr:?}"
    );
    assert!(
        !stderr.contains("hint:"),
        "log spawn failure must not add an unrelated hint; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "log spawn failure must not record tool calls; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "log spawn failure must not create the runtime or cache directory"
    );
}

#[test]
fn log_prefers_container_override_and_skips_config_and_project_root_resolution() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";

    let output = workspace
        .base_command(workspace.root())
        .arg("log")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            "{not valid lifecycle configuration",
        )
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", override_container)
        .env("FAKE_PODMAN_LOGS_STDOUT", "override logs\n")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log with __NIX_MOAT_CONTAINER must succeed outside any project without lifecycle configuration; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "override logs\n",
        "log must pass Podman stdout through unchanged when targeting the container override"
    );
    assert!(
        output.stderr.is_empty(),
        "log must not emit State messages or parse configuration; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", override_container])],
        "log must target only the __NIX_MOAT_CONTAINER override without checking container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "log must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("log with container override");
}

#[test]
fn log_requires_container_identity_without_project_root_discovery() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/working-directory");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    let missing = workspace
        .base_command(&nested)
        .arg("log")
        .env("FAKE_PODMAN_LOGS_STDOUT", "nested logs\n")
        .run("moat-ctl should run");
    let context = "input: log from a nested project directory without exported container identity";
    assert_failure(&missing, context);
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CONTAINER: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "{context}; expected missing container identity error without discovery fallback"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "{context}; expected failure before invoking tools; actual podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("__NIX_MOAT_PROJECT_ROOT", OsStr::new(""))
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_LOGS_STDOUT", "exported logs\n")
        .run("moat-ctl should run");
    assert_eq!(
        output.status.code(),
        Some(0),
        "log with exported container and empty project root must succeed; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "exported logs\n",
        "log must pass Podman stdout through unchanged"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must target the exported container identity without project root resolution"
    );

    let invalid_cases: [(&str, OsString, &str); 2] = [
        (
            "empty container identity",
            OsString::from(""),
            "invalid environment variable __NIX_MOAT_CONTAINER: value is empty",
        ),
        (
            "leading dash container identity",
            OsString::from("-leading-dash"),
            "invalid environment variable __NIX_MOAT_CONTAINER: value must not start with '-'",
        ),
    ];
    for (case, value, expected) in invalid_cases {
        workspace.clear_logs();
        let output = workspace
            .base_command(&project)
            .arg("log")
            .env("__NIX_MOAT_CONTAINER", &value)
            .run(&format!("{case}: moat-ctl should run"));

        assert_failure(
            &output,
            &format!("{case}: log must reject invalid identity"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("moat-ctl: {expected}\nmoat-ctl: hint: enter the host devshell\n"),
            "{case}: log must report the shared identity error and host devshell hint"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case}: invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_gives_podman_null_stdin_and_inherits_stdout_and_stderr() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_LOGS_READ_STDIN", "1")
        .env("FAKE_PODMAN_LOGS_STDOUT", "streamed stdout\n")
        .env("FAKE_PODMAN_LOGS_STDERR", "streamed stderr\n")
        .run_with_stdin(
            StdinInput::Bytes(b"input that must not reach podman\n".to_vec()),
            "log null stdin and inherited streams",
        );

    assert_eq!(
        output.status.code(),
        Some(0),
        "log with piped caller stdin should still succeed; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "streamed stdout\n",
        "log must pass Podman stdout through"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "streamed stderr\nstdin=EOF\n",
        "log must give Podman null stdin while inheriting stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must invoke podman logs once without a container pre-check"
    );
}

#[test]
fn log_mirrors_podman_termination_signal() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_LOGS_SIGNAL", "TERM")
        .env("FAKE_PODMAN_LOGS_STDERR", "terminated\n")
        .run("moat-ctl should run");

    assert_eq!(
        output.status.signal(),
        Some(libc::SIGTERM),
        "log must terminate with the same signal as Podman; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(
        &output,
        "log must not add stdout when mirroring Podman termination",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "terminated\n",
        "log must preserve inherited stderr while mirroring Podman termination"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must invoke podman logs once before mirroring termination"
    );
}
