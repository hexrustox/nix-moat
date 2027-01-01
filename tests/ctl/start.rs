//! `moat-ctl start` lifecycle behavior.

use super::*;

use crate::harness::assert_no_podman_wait_call;

#[test]
fn start_creates_absent_container_waits_for_handshake_and_prints_nothing_to_stdout() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &[])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of an absent container should create, start, and wait for readiness",
    );
    assert_stdout_empty(&output, "start must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "start of an absent container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "start must check existence, load the image, create the managed container, and start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "start must leave the newly created container running"
    );
    assert_startup_socket_removed(&project, "start creation handshake");
}

#[test]
fn start_reuses_running_current_container_and_reconciles_server_without_exporting_identity() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);
    let cache = seed_devshell_cache(&project, &fingerprint);

    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "start of a running current container with a current server must succeed without state messages",
    );
    assert_stdout_empty(
        &output,
        "start of a running current container must not print exports",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "start of a running current container must not realize the image; actual: {:?}",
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
        ],
        "start must leave a running current container untouched"
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "start must reconcile the running server once; actual observations: {observations:?}"
    );
    assert_eq!(
        observations[0].desired_fingerprint,
        Some(fingerprint),
        "start must request reconciliation with the current moat devshell fingerprint"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&expected_moat_dev_shell_fingerprint(&[(
                "flake.lock",
                Some("locked")
            )])),
            &["flake.lock"]
        )),
        "start must write the current launcher configuration before reconciliation"
    );
    assert!(
        !project.join(".nix-moat").join("startup.sock").exists(),
        "current-server reconciliation must remove the startup handshake socket"
    );
    cache.assert_intact("start no-op on a running current container");
}

#[test]
fn start_recreates_stale_running_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, true, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stale running container must recreate and wait",
    );
    assert_stdout_empty(&output, "start recreation must not print exports");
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
        "start must stop, remove, recreate, and start a stale running container"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "start recreation handshake");
}

#[test]
fn start_recreates_stale_stopped_container_without_stop_and_waits() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stale stopped container must recreate and wait",
    );
    assert_stdout_empty(&output, "start recreation must not print exports");
    let lifecycle = workspace.podman_lifecycle_calls();
    assert!(
        !lifecycle
            .iter()
            .any(|call| call.first().is_some_and(|arg| arg == "stop")),
        "start of a stale stopped container must not stop it; actual: {lifecycle:?}"
    );
    assert!(
        lifecycle
            .iter()
            .any(|call| call == &string_args(&["rm", &container])),
        "start of a stale stopped container must remove it; actual: {lifecycle:?}"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "start stale stopped recreation handshake");
}

#[test]
fn start_starts_stopped_current_v2_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stopped current v2 container must start and wait",
    );
    assert_stdout_empty(
        &output,
        "start of a stopped container must not print exports",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "start of a stopped current container must not realize the image; actual: {:?}",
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
        "start must start a stopped current container without recreating it"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
    assert_startup_socket_removed(&project, "start stopped v2 handshake");
}

#[test]
fn start_starts_stopped_current_legacy_container_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);

    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "start of a stopped current container without a handshake label must start without waiting",
    );
    assert_stdout_empty(&output, "start must not print exports");
    assert_no_podman_wait_call(&workspace, "start of a stopped container without handshake");
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "start without a handshake must still write the launcher configuration file before starting"
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "start without a handshake must not leave the startup handshake socket"
    );
    assert!(
        workspace.container_running(&container),
        "started legacy container must be running"
    );
}

#[test]
fn start_requires_control_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("start")
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&missing, "start without __NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "start must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("start")
        .env("__NIX_MOAT_CTL_CONFIG", "{")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&invalid_config, "start with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("start")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "start with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "start must reject forbidden Podman creation options before identity or tools"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid start configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid start configuration must fail before any filesystem action"
    );
}

#[test]
fn start_honors_container_override_and_canonicalized_project_root() {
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
    workspace.set_current_container(override_container, true, &container_fingerprint);
    workspace.arm_server_current(&project);

    let output = workspace
        .command_for("start", &other_project, &["flake.lock"])
        .env("__NIX_MOAT_PROJECT_ROOT", &link)
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "start of a running current override container must succeed silently",
    );
    assert_stdout_empty(&output, "start must not print exports");
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == override_container)),
        "start must target only the __NIX_MOAT_CONTAINER override; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| !call.iter().any(|arg| arg == &derived_container)),
        "start must not target the derived container when overridden; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
}

#[test]
fn start_requires_exported_identity_without_project_root_discovery() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");

    let output = workspace
        .base_command(&nested)
        .arg("start")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]),
        )
        .run("moat-ctl should run");

    let context = "input: start in a nested project directory without exported project identity";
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
fn start_rejects_empty_and_malformed_identity_overrides_before_tools() {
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
            .command_for("start", &project, &[])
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
            .command_for("start", &project, &[])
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
fn start_hides_consumed_environment_from_child_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = "start-env-hygiene";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &[])
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start with identity overrides should succeed",
    );
    assert_stdout_empty(&output, "start must not print exports");
    workspace
        .assert_children_did_not_inherit_consumed_environment("start with environment variables");
}

#[test]
fn start_early_container_exit_fails_with_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("start", &project, &[])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "start must fail when the container exits before readiness",
    );
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "start early exit must use the existing wait failure diagnostic"
    );
    assert_stdout_empty(&output, "start early exit must not write to stdout");
    assert_startup_socket_removed(&project, "start early exit cleanup");
}

#[test]
fn start_active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("start", &project, &[])
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl start",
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
        "start must not remove another process's active startup socket"
    );
    drop(listener);
}
