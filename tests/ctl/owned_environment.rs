//! Owned-environment capture, presence policies, and branch selection for `moat-ctl`.

use super::*;

#[test]
fn help_ignores_missing_empty_and_malformed_owned_values() {
    let cases: Vec<(&str, Vec<(&str, OsString)>)> = vec![
        ("missing", Vec::new()),
        (
            "empty",
            vec![
                ("NIX_MOAT_CTL_CONFIG", OsString::from("")),
                ("NIX_MOAT_PROJECT_ROOT", OsString::from("")),
                ("NIX_MOAT_CONTAINER", OsString::from("")),
            ],
        ),
        (
            "malformed",
            vec![
                ("NIX_MOAT_CTL_CONFIG", OsString::from("{not valid")),
                (
                    "NIX_MOAT_PROJECT_ROOT",
                    OsString::from("relative-project-root"),
                ),
                ("NIX_MOAT_CONTAINER", OsString::from("-invalid/container")),
            ],
        ),
    ];

    for (case, envs) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let mut command = workspace.base_command(&project).arg("--help");
        for (name, value) in envs {
            command = command.env(name, value);
        }
        let output = command.run(&format!("{case} owned values: moat-ctl should run"));

        assert_eq!(
            output.status.code(),
            Some(0),
            "input: {case} owned environment values with --help; expected: exit 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "input: {case} owned environment values with --help; expected: empty stderr; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("Usage: moat-ctl"),
            "input: {case} owned environment values with --help; expected: clap usage on stdout; actual: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "input: {case} owned environment values with --help; expected: no tool calls; actual podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn version_ignores_missing_empty_and_malformed_owned_values() {
    let cases: Vec<(&str, Vec<(&str, OsString)>)> = vec![
        ("missing", Vec::new()),
        (
            "empty",
            vec![
                ("NIX_MOAT_CTL_CONFIG", OsString::from("")),
                ("NIX_MOAT_PROJECT_ROOT", OsString::from("")),
                ("NIX_MOAT_CONTAINER", OsString::from("")),
            ],
        ),
        (
            "malformed",
            vec![
                ("NIX_MOAT_CTL_CONFIG", OsString::from("{not valid")),
                (
                    "NIX_MOAT_PROJECT_ROOT",
                    OsString::from("relative-project-root"),
                ),
                ("NIX_MOAT_CONTAINER", OsString::from("-invalid/container")),
            ],
        ),
    ];

    for (case, envs) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let mut command = workspace.base_command(&project).arg("--version");
        for (name, value) in envs {
            command = command.env(name, value);
        }
        let output = command.run(&format!("{case} owned values: moat-ctl should run"));

        assert_eq!(
            output.status.code(),
            Some(0),
            "input: {case} owned environment values with --version; expected: exit 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "input: {case} owned environment values with --version; expected: empty stderr; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("moat-ctl {}\n", env!("CARGO_PKG_VERSION")),
            "input: {case} owned environment values with --version; expected: version line; actual: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "input: {case} owned environment values with --version; expected: no tool calls; actual podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn container_targeted_commands_accept_missing_empty_relative_and_non_utf8_project_root() {
    let root_cases: [(&str, Option<OsString>); 4] = [
        ("missing", None),
        ("empty", Some(OsString::from(""))),
        ("relative", Some(OsString::from("relative-project-root"))),
        (
            "non-UTF-8",
            Some(OsString::from_vec(vec![b'/', 0xff, b'p'])),
        ),
    ];

    for (command_name, root_case, root_value) in root_cases.iter().flat_map(|(case, value)| {
        ["stop", "teardown", "log"]
            .into_iter()
            .map(move |command_name| (command_name, *case, value))
    }) {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = "container-override";
        workspace.set_container_running(container, true);
        let context = format!(
            "input: moat-ctl {command_name} with NIX_MOAT_CONTAINER={container} and {root_case} NIX_MOAT_PROJECT_ROOT"
        );
        let mut command = workspace
            .base_command(&project)
            .arg(command_name)
            .env("NIX_MOAT_CTL_CONFIG", "{not valid lifecycle configuration")
            .env("NIX_MOAT_CONTAINER", container)
            .env("FAKE_PODMAN_LOGS_STDOUT", "override logs\n");
        if let Some(root_value) = root_value {
            command = command.env("NIX_MOAT_PROJECT_ROOT", root_value);
        }
        let output = command.run(&format!("{context}: moat-ctl should run"));

        match command_name {
            "log" => {
                assert_success(&output, &context);
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    "override logs\n",
                    "{context}; expected podman log output; actual stdout: {:?}, stderr: {:?}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    workspace.podman_lifecycle_calls(),
                    vec![string_args(&["logs", container])],
                    "{context}; expected log to target the container override"
                );
            }
            "stop" => {
                assert_success_with_states(
                    &output,
                    &[&format!("stopping moat container '{container}'")],
                    &context,
                );
                assert_eq!(
                    workspace.podman_lifecycle_calls(),
                    vec![
                        string_args(&["container", "exists", container]),
                        string_args(&["inspect", "--format", "{{.State.Running}}", container]),
                        string_args(&["stop", container]),
                    ],
                    "{context}; expected stop to target the container override"
                );
                assert!(
                    !workspace.container_running(container),
                    "{context}; expected container override stopped"
                );
            }
            "teardown" => {
                assert_success_with_states(
                    &output,
                    &[
                        &format!("stopping moat container '{container}'"),
                        &format!("removing moat container '{container}'"),
                    ],
                    &context,
                );
                assert_eq!(
                    workspace.podman_lifecycle_calls(),
                    vec![
                        string_args(&["container", "exists", container]),
                        string_args(&["inspect", "--format", "{{.State.Running}}", container]),
                        string_args(&["stop", container]),
                        string_args(&["rm", container]),
                    ],
                    "{context}; expected teardown to target the container override"
                );
                assert!(
                    !workspace.container_exists(container),
                    "{context}; expected container override removed"
                );
            }
            other => panic!("unexpected test command {other:?}"),
        }
        workspace.assert_podman_did_not_inherit_consumed_environment(&context);
    }
}

#[test]
fn shell_hook_derives_identity_and_removes_malformed_inherited_identity_from_children() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let context =
        "input: shell-hook with malformed inherited NIX_MOAT_PROJECT_ROOT and NIX_MOAT_CONTAINER";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid/container")
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "{context}; expected identity derived from the current directory; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    workspace.assert_children_did_not_inherit_consumed_environment(context);
}

#[test]
fn empty_ctl_config_fails_with_uniform_empty_cause_and_host_devshell_hint() {
    for command_name in ["shell-hook", "start", "restart", "status"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let context = format!("input: moat-ctl {command_name} with zero-byte NIX_MOAT_CTL_CONFIG");

        let output = workspace
            .base_command(&project)
            .arg(command_name)
            .env("NIX_MOAT_CTL_CONFIG", "")
            .run(&format!("{context}: moat-ctl should run"));

        assert_failure(&output, &context);
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            concat!(
                "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is empty\n",
                "moat-ctl: hint: enter the host devshell\n",
            ),
            "{context}; expected uniform empty-value cause and host devshell hint; actual stderr: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{context}; expected failure before tool calls; actual podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{context}; expected failure before filesystem work"
        );
    }
}
