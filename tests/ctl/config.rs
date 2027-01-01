//! `moat-ctl` configuration loading, validation, and child-environment isolation.

use super::*;

#[test]
fn missing_ctl_config_fails_for_shell_hook_without_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "missing __NIX_MOAT_CTL_CONFIG must fail for shell-hook",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "missing configuration error must name the environment variable and include the host-devshell hint"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "missing configuration must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "missing configuration must fail before any filesystem or cache action"
    );
}

#[test]
fn invalid_ctl_config_fails_before_tool_cache_or_container_actions() {
    for (label, value, expected_detail) in invalid_ctl_config_cases() {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .arg("shell-hook")
            .env("__NIX_MOAT_CTL_CONFIG", &value)
            .run("moat-ctl should run");

        assert_failure(&output, &format!("{label} must fail startup"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && stderr.contains(expected_detail),
            "{label} error must start with the parsed configuration diagnostic and include the violated contract ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-ctl: hint: enter the host devshell"),
            "{label} error must include the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{label} must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{label} must fail before creating or modifying .nix-moat"
        );
        assert!(
            fs::read_dir(&workspace.state_dir)
                .expect("state directory should be readable")
                .next()
                .is_none(),
            "{label} must fail before touching container state"
        );
    }
}

#[test]
fn malformed_host_bin_paths_fails_config_consuming_commands_before_work() {
    for command_name in ["shell-hook", "start", "status", "restart"] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let mut config = base_ctl_config_value();
        config["hostBinPaths"] = serde_json::json!(["relative/bin"]);
        let context = format!("input: moat-ctl {command_name} with malformed hostBinPaths");

        let output = workspace
            .base_command(&project)
            .arg(command_name)
            .env("__NIX_MOAT_CTL_CONFIG", config.to_string())
            .env(REMOVED_WRAPPER_DIR_ENV, "/stale/wrapper/dir")
            .run(&format!("{context}: moat-ctl should run"));

        assert_failure(&output, &format!("{context}: expected startup failure"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && stderr.contains("hostBinPaths")
                && stderr.contains("moat-ctl: hint: enter the host devshell"),
            "{context}; expected structured configuration failure naming hostBinPaths and the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            !stderr.contains(REMOVED_WRAPPER_DIR_ENV),
            "{context}; inherited removed wrapper-directory variable must not affect failure output; actual: {stderr:?}"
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
fn invalid_ctl_config_preserves_existing_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env("__NIX_MOAT_CTL_CONFIG", "{")
        .run("moat-ctl should run");

    assert_failure(&output, "malformed configuration must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must start with the parsed configuration diagnostic and include the host-devshell hint; actual: {stderr:?}"
    );
    cache.assert_intact("malformed configuration failure");
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "malformed configuration must not invoke podman or nix-store"
    );
}

#[test]
fn child_processes_never_inherit_ctl_config() {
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
        "fresh entry with environment configuration should succeed",
    );
    workspace.assert_children_did_not_inherit_consumed_environment("fresh entry");
}

#[test]
fn ctl_config_serializes_special_characters_safely() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let image_ref = "nix-moat:test \"quoted\" back\\slash naïve";
    let image_path = "/nix/store/1111 path with spaces \"quotes\" and 'single' naïve/image";
    let image_drv = "/nix/store/2222-drv \"quoted\" back\\slash naïve/image.drv";
    let watch_files = [
        "spaced name.lock",
        "quoted \"name\".lock",
        "back\\slash.lock",
        "naïve-日本語.lock",
    ];
    for (index, watch_file) in watch_files.iter().enumerate() {
        fs::write(project.join(watch_file), format!("content-{index}")).unwrap_or_else(|error| {
            panic!("watch file {watch_file:?} should be writable: {error}")
        });
    }
    let options = [
        "--env",
        "MESSAGE=quoted \"value\" back\\slash naïve",
        "--add-host",
        "example.test:127.0.0.1",
    ];
    let expected_moat_dev_shell_fingerprint = expected_moat_dev_shell_fingerprint(&[
        ("back\\slash.lock", Some("content-2")),
        ("naïve-日本語.lock", Some("content-3")),
        ("quoted \"name\".lock", Some("content-1")),
        ("spaced name.lock", Some("content-0")),
    ]);
    let expected_container_label = expected_container_fingerprint(image_drv, image_path, &options);
    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_config(
            &project,
            image_ref,
            image_path,
            image_drv,
            &watch_files,
            &options,
        )
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "JSON-special values in __NIX_MOAT_CTL_CONFIG should be accepted safely",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", image_drv])],
        "image derivation with JSON-special characters must be passed verbatim to nix-store"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .any(|call| call == &string_args(&["load", "-i", image_path])),
        "image path with JSON-special characters must be passed verbatim to podman load; calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(create.contains(&image_ref.to_owned()));
    for option in options {
        assert!(
            create.contains(&option.to_owned()),
            "create must forward option {option:?} verbatim; actual: {create:?}"
        );
    }
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_container_label),
        "special-character image and Podman option values must fingerprint into the container label"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&expected_moat_dev_shell_fingerprint),
            &watch_files
        )),
        "launcher configuration file must preserve the special-character watch files in order"
    );
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains("__NIX_MOAT_LAUNCHER_CONFIG")),
        "create must not pass launcher configuration in the container environment; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "created container must not record launcher configuration in its environment"
    );
}
