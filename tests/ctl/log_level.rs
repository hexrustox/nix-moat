//! `logLevel` control configuration and container creation environment.

use super::*;

fn config_with_log_level_value(log_level: serde_json::Value) -> String {
    let mut config = base_ctl_config_value();
    config["logLevel"] = log_level;
    config.to_string()
}

fn config_with_log_level(log_level: &str) -> String {
    config_with_log_level_and_watch_files(log_level, &[])
}

fn config_with_log_level_and_watch_files(log_level: &str, watch_files: &[&str]) -> String {
    let mut config = base_ctl_config_value();
    config["logLevel"] = serde_json::json!(log_level);
    config["watchFiles"] = serde_json::json!(watch_files);
    config.to_string()
}

fn assert_invalid_log_level_failure(
    workspace: &Workspace,
    project: &Path,
    output: &std::process::Output,
    forbidden_echo: Option<&str>,
    context: &str,
) {
    assert_failure(output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: logLevel must be one of 'error', 'warning', or 'info'\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "{context}: expected structured configuration failure naming logLevel and accepted values with the host-devshell hint"
    );
    if let Some(value) = forbidden_echo {
        assert!(
            !stderr.contains(value),
            "{context}: error must not echo the invalid logLevel value; actual stderr: {stderr:?}"
        );
    }
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "{context}: invalid logLevel must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "{context}: invalid logLevel must fail before filesystem work"
    );
    assert!(
        fs::read_dir(&workspace.state_dir)
            .expect("state directory should be readable")
            .next()
            .is_none(),
        "{context}: invalid logLevel must fail before touching container state"
    );
}

#[test]
fn fresh_entry_records_configured_log_level_in_container_environment() {
    for log_level in ["error", "warning", "info"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let context = format!("input: logLevel {log_level:?}");

        workspace.arm_ready_once(&project);
        let output = workspace
            .command_with_config_json("shell-hook", &project, config_with_log_level(log_level))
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
        let expected = ExpectedCreate::new(&project, &container)
            .log_level(log_level)
            .build();
        assert_eq!(
            create, expected,
            "{context}: create must pass __NIX_MOAT_LOG_LEVEL as a separate environment entry; actual create args: {create:?}"
        );
        assert_eq!(
            workspace.container_env(&container, "__NIX_MOAT_LOG_LEVEL"),
            Some(log_level.to_owned()),
            "{context}: created container must record the configured level"
        );
        assert_eq!(
            workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
            None,
            "{context}: created container must not record launcher configuration in its environment"
        );
        let launcher_config = Workspace::launcher_config(&project).unwrap_or_else(|| {
            panic!("{context}: fresh entry must write launcher configuration file")
        });
        assert_eq!(
            launcher_config,
            launcher_config_json(None, &[]),
            "{context}: launcher configuration must remain unchanged"
        );
        assert!(
            !launcher_config.contains("logLevel")
                && !launcher_config.contains("__NIX_MOAT_LOG_LEVEL"),
            "{context}: logLevel must not enter launcher configuration; actual: {launcher_config:?}"
        );
    }
}

#[test]
fn default_control_config_records_info_log_level_in_container_environment() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "default control configuration should create the container",
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LOG_LEVEL"),
        Some("info".to_owned()),
        "default control configuration must record the info log level in the container environment"
    );
}

#[test]
fn invalid_log_level_fails_before_work_without_echoing_values() {
    let cases = [
        ("empty", ""),
        ("unsupported", "debug"),
        ("uppercase", "INFO"),
        ("mixed case", "Warning"),
        ("leading whitespace", " info"),
        ("trailing whitespace", "info "),
        ("padded whitespace", " warning "),
    ];

    for command_name in ["shell-hook", "start", "status", "restart"] {
        for (label, log_level) in cases {
            let workspace = Workspace::new();
            let project = workspace.create_project("project");
            let context =
                format!("input: moat-ctl {command_name} with logLevel {log_level:?} ({label})");

            let output = workspace
                .base_command(&project)
                .arg(command_name)
                .env("__NIX_MOAT_CTL_CONFIG", config_with_log_level(log_level))
                .run(&format!("{context}: moat-ctl should run"));

            assert_invalid_log_level_failure(
                &workspace,
                &project,
                &output,
                (!log_level.is_empty()).then_some(log_level),
                &context,
            );
        }
    }
}

#[test]
fn wrongly_typed_log_level_fails_before_work_without_echoing_values() {
    let cases = [
        ("integer", serde_json::json!(1), "1"),
        ("null", serde_json::json!(null), "null"),
        ("boolean", serde_json::json!(true), "true"),
        ("array", serde_json::json!(["debug"]), "debug"),
        ("object", serde_json::json!({"level": "debug"}), "debug"),
    ];

    for command_name in ["shell-hook", "start", "status", "restart"] {
        for (label, value, forbidden_echo) in &cases {
            let workspace = Workspace::new();
            let project = workspace.create_project("project");
            let context = format!("input: moat-ctl {command_name} with {label} logLevel {value}");

            let output = workspace
                .base_command(&project)
                .arg(command_name)
                .env(
                    "__NIX_MOAT_CTL_CONFIG",
                    config_with_log_level_value(value.clone()),
                )
                .run(&format!("{context}: moat-ctl should run"));

            assert_invalid_log_level_failure(
                &workspace,
                &project,
                &output,
                Some(*forbidden_echo),
                &context,
            );
        }
    }
}

#[test]
fn changing_log_level_reuses_existing_container_without_changing_freshness() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_config_json(
            "shell-hook",
            &project,
            config_with_log_level_and_watch_files("info", &["flake.lock"]),
        )
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation with info log level should succeed",
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("initial creation must record a create call");
    assert_eq!(
        create,
        ExpectedCreate::new(&project, &container)
            .fingerprint(Some(&fingerprint))
            .log_level("info")
            .build(),
        "initial create must use the watch-file fingerprint and separate info log level environment entry"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint.clone()),
        "container label must record the watch-file fingerprint only"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LOG_LEVEL"),
        Some("info".to_owned()),
        "initial container must record the info level"
    );

    workspace.clear_logs();
    let second = workspace
        .command_with_config_json(
            "shell-hook",
            &project,
            config_with_log_level_and_watch_files("error", &["flake.lock"]),
        )
        .run("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "changing only logLevel must silently reuse the running current container",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.devshell-fingerprint\"}}",
                &container,
            ]),
        ],
        "changing logLevel must not stop, remove, recreate, or update the existing container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "changing logLevel must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LOG_LEVEL"),
        Some("info".to_owned()),
        "reused container must retain its recorded log level"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "reused container must retain the same watch-file fingerprint"
    );
}

#[test]
fn status_reports_current_after_log_level_change() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    let canonical_root = fs::canonicalize(&project).expect("project root should canonicalize");

    let status = workspace
        .command_with_config_json(
            "status",
            &project,
            config_with_log_level_and_watch_files("warning", &["flake.lock"]),
        )
        .env("__NIX_MOAT_PROJECT_ROOT", canonical_root)
        .env("__NIX_MOAT_CONTAINER", &container)
        .run("moat-ctl should run");

    assert_success(
        &status,
        "status with a different configured logLevel must succeed silently",
    );
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("freshness: current\n"),
        "changing logLevel must not change freshness; actual status stdout: {:?}",
        String::from_utf8_lossy(&status.stdout)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.devshell-fingerprint\"}}",
                &container,
            ]),
        ],
        "status after a logLevel change must only inspect identity, state, and fingerprint"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status after changing logLevel must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
}
