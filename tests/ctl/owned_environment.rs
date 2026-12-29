//! Owned-environment capture, presence policies, and branch selection for `moat-ctl`.

use super::*;

#[test]
fn help_and_version_ignore_missing_empty_and_malformed_owned_values() {
    let cases: Vec<(&str, Vec<(&str, OsString)>)> = vec![
        ("missing", Vec::new()),
        (
            "empty",
            vec![
                ("__NIX_MOAT_CTL_CONFIG", OsString::from("")),
                ("__NIX_MOAT_PROJECT_ROOT", OsString::from("")),
                ("__NIX_MOAT_CONTAINER", OsString::from("")),
            ],
        ),
        (
            "malformed",
            vec![
                ("__NIX_MOAT_CTL_CONFIG", OsString::from("{not valid")),
                (
                    "__NIX_MOAT_PROJECT_ROOT",
                    OsString::from("relative-project-root"),
                ),
                ("__NIX_MOAT_CONTAINER", OsString::from("-invalid/container")),
            ],
        ),
    ];

    for flag in ["--help", "--version"] {
        for (case, envs) in &cases {
            let workspace = Workspace::new();
            let project = workspace.create_project("project");
            let mut command = workspace.base_command(&project).arg(flag);
            for &(name, ref value) in envs {
                command = command.env(name, value);
            }
            let output = command.run(&format!("{case} owned values: moat-ctl should run"));

            assert_eq!(
                output.status.code(),
                Some(0),
                "input: {case} owned environment values with {flag}; expected: exit 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.stderr.is_empty(),
                "input: {case} owned environment values with {flag}; expected: empty stderr; actual: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            if flag == "--help" {
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains("Usage: moat-ctl"),
                    "input: {case} owned environment values with {flag}; expected: clap usage on stdout; actual: {:?}",
                    String::from_utf8_lossy(&output.stdout)
                );
            } else {
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    format!("moat-ctl {}\n", env!("CARGO_PKG_VERSION")),
                    "input: {case} owned environment values with {flag}; expected: version line; actual: {:?}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
            assert!(
                workspace.podman_lifecycle_calls().is_empty()
                    && workspace.nix_store_calls().is_empty(),
                "input: {case} owned environment values with {flag}; expected: no tool calls; actual podman: {:?}, nix-store: {:?}",
                workspace.podman_lifecycle_calls(),
                workspace.nix_store_calls()
            );
        }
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
            "input: moat-ctl {command_name} with __NIX_MOAT_CONTAINER={container} and {root_case} __NIX_MOAT_PROJECT_ROOT"
        );
        let mut command = workspace
            .base_command(&project)
            .arg(command_name)
            .env(
                "__NIX_MOAT_CTL_CONFIG",
                "{not valid lifecycle configuration",
            )
            .env("__NIX_MOAT_CONTAINER", container)
            .env("FAKE_PODMAN_LOGS_STDOUT", "override logs\n");
        if let Some(root_value) = root_value {
            command = command.env("__NIX_MOAT_PROJECT_ROOT", root_value);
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
    let context = "input: shell-hook with malformed inherited __NIX_MOAT_PROJECT_ROOT and __NIX_MOAT_CONTAINER";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", "-invalid/container")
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
        expected_stdout(&project, &container, &workspace.default_path()),
        "{context}; expected identity derived from the current directory; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    workspace.assert_children_did_not_inherit_consumed_environment(context);
}

#[test]
fn shell_hook_ignores_legacy_namespace_configuration_and_identity() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .env("NIX_MOAT_CTL_CONFIG", "{not valid lifecycle configuration")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid/container")
        .run("moat-ctl should run");

    let context =
        "input: shell-hook with only legacy malformed configuration and identity overrides";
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
        expected_stdout(&project, &container, &workspace.default_path()),
        "{context}; expected legacy names ignored and identity derived from the current directory; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn missing_private_ctl_config_ignores_legacy_namespace_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let legacy_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]);

    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env("NIX_MOAT_CTL_CONFIG", legacy_config)
        .run("moat-ctl should run");

    let context = "input: missing __NIX_MOAT_CTL_CONFIG with valid legacy NIX_MOAT_CTL_CONFIG";
    assert_failure(&output, context);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "{context}; expected legacy configuration ignored and missing private configuration reported"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "{context}; expected failure before tool calls; actual podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn empty_ctl_config_fails_with_uniform_empty_cause_and_host_devshell_hint() {
    for command_name in ["shell-hook", "start", "restart", "status"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let context =
            format!("input: moat-ctl {command_name} with zero-byte __NIX_MOAT_CTL_CONFIG");

        let output = workspace
            .base_command(&project)
            .arg(command_name)
            .env("__NIX_MOAT_CTL_CONFIG", "")
            .run(&format!("{context}: moat-ctl should run"));

        assert_failure(&output, &context);
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            concat!(
                "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is empty\n",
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

#[test]
fn container_targeted_commands_require_container_identity_without_discovery() {
    for command_name in ["stop", "teardown", "log"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let context = format!(
            "input: moat-ctl {command_name} in a project directory without exported __NIX_MOAT_CONTAINER"
        );

        let output = workspace
            .base_command(&project)
            .arg(command_name)
            .run(&format!("{context}: moat-ctl should run"));

        assert_failure(&output, &context);
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            concat!(
                "moat-ctl: invalid environment variable __NIX_MOAT_CONTAINER: value is not set\n",
                "moat-ctl: hint: enter the host devshell\n",
            ),
            "{context}; expected missing container identity error with host devshell hint; actual stderr: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{context}; expected failure before tool calls without discovery fallback; actual podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn management_commands_require_project_root_and_container_identity_without_discovery() {
    for command_name in ["start", "status", "restart"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");

        let missing_root = workspace
            .base_command(&project)
            .arg(command_name)
            .env(
                "__NIX_MOAT_CTL_CONFIG",
                ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]),
            )
            .env("__NIX_MOAT_CONTAINER", "exported-container")
            .run("moat-ctl should run");
        let context =
            format!("input: moat-ctl {command_name} without exported __NIX_MOAT_PROJECT_ROOT");
        assert_failure(&missing_root, &context);
        assert_eq!(
            String::from_utf8_lossy(&missing_root.stderr),
            concat!(
                "moat-ctl: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not set\n",
                "moat-ctl: hint: enter the host devshell\n",
            ),
            "{context}; expected missing project root error with host devshell hint; actual stderr: {:?}",
            String::from_utf8_lossy(&missing_root.stderr)
        );

        let missing_container = workspace
            .base_command(&project)
            .arg(command_name)
            .env(
                "__NIX_MOAT_CTL_CONFIG",
                ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]),
            )
            .env("__NIX_MOAT_PROJECT_ROOT", &project)
            .run("moat-ctl should run");
        let context =
            format!("input: moat-ctl {command_name} without exported __NIX_MOAT_CONTAINER");
        assert_failure(&missing_container, &context);
        assert_eq!(
            String::from_utf8_lossy(&missing_container.stderr),
            concat!(
                "moat-ctl: invalid environment variable __NIX_MOAT_CONTAINER: value is not set\n",
                "moat-ctl: hint: enter the host devshell\n",
            ),
            "{context}; expected missing container identity error with host devshell hint; actual stderr: {:?}",
            String::from_utf8_lossy(&missing_container.stderr)
        );

        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{command_name} without exported identity must fail before tool calls without discovery fallback; actual podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{command_name} without exported identity must fail before filesystem work"
        );
    }
}
