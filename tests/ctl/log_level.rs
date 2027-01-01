//! Removed `logLevel` control configuration field and container environment entry.

use super::*;

fn config_without_log_level() -> serde_json::Value {
    let mut config = base_ctl_config_value();
    config
        .as_object_mut()
        .expect("base control configuration should be an object")
        .remove("logLevel");
    config
}

#[test]
fn container_creation_passes_no_log_level_or_launcher_config_environment_entry() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let context = "input: control configuration without logLevel";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_config_json(
            "shell-hook",
            &project,
            config_without_log_level().to_string(),
        )
        .run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        &format!("{context}: fresh entry should create and start the container"),
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .unwrap_or_else(|| panic!("{context}: fresh entry must create a container"));
    assert_eq!(
        create,
        ExpectedCreate::new(&project, &container).build(),
        "{context}: create must pass no launcher configuration or log-level environment entry"
    );
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains("__NIX_MOAT_LOG_LEVEL")),
        "{context}: create must not pass a log-level environment entry; actual create args: {create:?}"
    );
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains("__NIX_MOAT_LAUNCHER_CONFIG")),
        "{context}: create must not pass a launcher configuration environment entry; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LOG_LEVEL"),
        None,
        "{context}: created container must not record a log-level environment entry"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "{context}: created container must not record a launcher configuration environment entry"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(None, &[])),
        "{context}: fresh entry must write the launcher configuration file"
    );
}

#[test]
fn control_config_with_log_level_field_fails_before_work() {
    for command_name in ["shell-hook", "start", "status", "restart"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let mut config = config_without_log_level();
        config["logLevel"] = serde_json::json!("info");
        let context =
            format!("input: moat-ctl {command_name} with removed logLevel control configuration");

        let output = workspace
            .base_command(&project)
            .arg(command_name)
            .env("__NIX_MOAT_CTL_CONFIG", config.to_string())
            .run(&format!("{context}: moat-ctl should run"));

        assert_failure(&output, &context);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && stderr.contains("unknown field `logLevel`"),
            "{context}: expected a structured configuration failure naming the removed logLevel field; actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-ctl: hint: enter the host devshell"),
            "{context}: expected the host devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{context}: removed logLevel must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{context}: removed logLevel must fail before filesystem work"
        );
        assert!(
            fs::read_dir(&workspace.state_dir)
                .expect("state directory should be readable")
                .next()
                .is_none(),
            "{context}: removed logLevel must fail before touching container state"
        );
    }
}
