//! `moat-ctl restart` lifecycle behavior.

use super::*;

use crate::harness::assert_no_podman_wait_call;

#[test]
fn restart_creates_absent_container_waits_for_handshake_and_prints_nothing_to_stdout() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &[])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of an absent container should create, start, and wait for readiness",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of an absent container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "restart of an absent container must reconcile like start without a stop call"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restart must leave the newly created container running"
    );
    assert_startup_socket_removed(&project, "restart creation handshake");
}

#[test]
fn restart_stops_running_current_container_then_starts_it_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let cache = seed_devshell_cache(&project, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a running current container must stop, then start and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart of a running current container must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["start", &container]),
        ],
        "restart must stop a running current container exactly once and start it without recreating"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restarted current container must be running"
    );
    cache.assert_intact("restart of a running current container");
    assert_startup_socket_removed(&project, "restart of a running current container");
}

#[test]
fn restart_stops_running_current_container_without_handshake_then_starts_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);

    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("starting moat container '{container}'"),
        ],
        "restart of a running current legacy container must stop then start without waiting",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_no_podman_wait_call(&workspace, "restart of a running current legacy container");
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "restart without a handshake must still write the launcher configuration file before starting"
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "restart without a handshake must not create the startup handshake socket"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restarted legacy container must be running"
    );
}

#[test]
fn restart_updates_launcher_config_for_changed_watch_files_without_live_refresh() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "version-2").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-2"))]);
    let cache = seed_devshell_cache(&project, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a running current container must stop and start without live refresh",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "restart must hand the current watch-file configuration to the launcher before starting"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("create")),
        "restart of a current container must not recreate it"
    );
    cache.assert_intact("restart with changed watch file configuration");
}

#[test]
fn restart_stops_running_stale_container_then_recreates_once_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, true, &"0".repeat(64));
    let cache = seed_devshell_cache(&project, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a running stale container must stop, then recreate and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of a stale container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "restart must stop a stale running container once, remove it, and recreate it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must be running"
    );
    cache.assert_intact("restart of a running stale container");
    assert_startup_socket_removed(&project, "restart stale running handshake");
}

#[test]
fn restart_starts_stopped_current_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let cache = seed_devshell_cache(&project, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a stopped current container must start and wait without stopping",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart of a stopped current container must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "restart of a stopped current container must start it without a stop call"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "started container must be running"
    );
    cache.assert_intact("restart of a stopped current container");
    assert_startup_socket_removed(&project, "restart stopped current handshake");
}

#[test]
fn restart_recreates_stale_stopped_container_without_stop_and_waits() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a stale stopped container must recreate and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    let lifecycle = workspace.podman_lifecycle_calls();
    assert!(
        !lifecycle
            .iter()
            .any(|call| call.first().is_some_and(|arg| arg == "stop")),
        "restart of a stale stopped container must not stop it; actual: {lifecycle:?}"
    );
    assert!(
        lifecycle
            .iter()
            .any(|call| call == &string_args(&["rm", &container])),
        "restart of a stale stopped container must remove it; actual: {lifecycle:?}"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "restart stale stopped handshake");
}

#[test]
fn restart_requires_control_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("restart")
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&missing, "restart without __NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "restart must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("restart")
        .env("__NIX_MOAT_CTL_CONFIG", "{")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&invalid_config, "restart with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("restart")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "restart with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "restart must reject forbidden Podman creation options before identity or tools"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid restart configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid restart configuration must fail before any filesystem action"
    );
}

#[test]
fn restart_honors_container_override_and_canonicalized_project_root() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root().join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_current_container(&derived_container, true, &container_fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &other_project, &["flake.lock"])
        .env("__NIX_MOAT_PROJECT_ROOT", &link)
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{override_container}'"),
            "waiting for moat server",
        ],
        "restart of an absent override container must create it",
    );
    assert_stdout_empty(&output, "restart must not print exports");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of an absent override container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, override_container)
                .container_fingerprint(&container_fingerprint)
                .build(),
            string_args(&["start", override_container]),
        ],
        "restart must target only the override container and use the canonical project root"
    );
    assert!(
        workspace.container_exists(override_container)
            && workspace.container_running(override_container),
        "override container must be created and running"
    );
    assert!(
        workspace.container_exists(&derived_container)
            && workspace.container_running(&derived_container),
        "restart must not touch the derived container when overridden"
    );
}

#[test]
fn restart_requires_exported_identity_without_project_root_discovery() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");

    let output = workspace
        .base_command(&nested)
        .arg("restart")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]),
        )
        .run("moat-ctl should run");

    let context = "input: restart in a nested project directory without exported project identity";
    assert_failure(&output, context);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "{context}; expected missing exported project root error without discovery fallback"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "{context}; expected failure before invoking tools; actual podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "{context}; expected failure before filesystem work"
    );
}

#[test]
fn restart_rejects_empty_and_malformed_identity_overrides_before_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing_project = workspace.root().join("missing-project");
    let project_file = workspace.root().join("project-file");
    fs::write(&project_file, "not a directory").expect("project file should be writable");
    let cases: [(&str, &str, OsString, &str); 7] = [
        (
            "empty container",
            "__NIX_MOAT_CONTAINER",
            OsString::from(""),
            "value is empty",
        ),
        (
            "leading dash container",
            "__NIX_MOAT_CONTAINER",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character container",
            "__NIX_MOAT_CONTAINER",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "empty project root",
            "__NIX_MOAT_PROJECT_ROOT",
            OsString::from(""),
            "value is empty",
        ),
        (
            "relative project root",
            "__NIX_MOAT_PROJECT_ROOT",
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
        (
            "missing project root",
            "__NIX_MOAT_PROJECT_ROOT",
            missing_project.into_os_string(),
            "value does not exist",
        ),
        (
            "non-directory project root",
            "__NIX_MOAT_PROJECT_ROOT",
            project_file.into_os_string(),
            "value is not a directory",
        ),
    ];

    for (case, variable, value, detail) in cases {
        let output = workspace
            .command_for("restart", &project, &[])
            .env(variable, &value)
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable {variable}: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} must report validation detail and host devshell hint"
        );
    }

    for (case, variable) in [
        ("missing project root", "__NIX_MOAT_PROJECT_ROOT"),
        ("missing container", "__NIX_MOAT_CONTAINER"),
    ] {
        let output = workspace
            .command_for("restart", &project, &[])
            .env_remove(variable)
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} must fail as a missing required environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable {variable}: value is not set\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} must report the uniform missing-value cause and host devshell hint"
        );
    }
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn restart_hides_consumed_environment_from_child_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = "restart-env-hygiene";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &[])
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart with identity overrides should succeed",
    );
    assert_stdout_empty(&output, "restart must not print exports");
    workspace
        .assert_children_did_not_inherit_consumed_environment("restart with environment variables");
}

#[test]
fn restart_reports_stop_failure_after_stopping_state_message_and_leaves_container_running() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command_for("restart", &project, &[])
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "restart must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "restart stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
        ],
        "restart stop failure must not run reconciliation or invoke other podman commands"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after restart stop failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart must not invoke nix-store when stop fails; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn restart_early_container_exit_fails_with_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("restart", &project, &[])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "restart must fail when the container exits before readiness",
    );
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "restart early exit must use the existing wait failure diagnostic"
    );
    assert_stdout_empty(&output, "restart early exit must not write to stdout");
    assert_startup_socket_removed(&project, "restart early exit cleanup");
}

#[test]
fn restart_running_container_with_active_startup_listener_fails_before_stopping() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl restart before stopping a running container",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
        ],
        "active startup listener must fail before stopping or otherwise mutating the container; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after active startup listener failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "active startup listener must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "restart must not remove another process's active startup socket"
    );
    drop(listener);
}

#[test]
fn restart_active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("restart", &project, &[])
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl restart",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "active startup listener must fail before mutating the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "active startup listener must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "restart must not remove another process's active startup socket"
    );
    drop(listener);
}
