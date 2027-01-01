//! `moat-ctl status` reporting for container and devshell cache freshness and runtime state.

use super::*;

#[test]
fn status_reports_absent_container_without_container_freshness_or_cache_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("status", &project, &[])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status of an absent moat container must inspect successfully with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: absent\n",
            project.display()
        ),
        "status of an absent container without cache state must omit both freshness fields"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "status of an absent container must not create runtime or cache state"
    );
}

#[test]
fn status_reports_running_current_container_without_state_messages_or_server_access() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let cache = seed_devshell_cache(&project, &fingerprint);
    let startup_socket = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");
    let server_socket_path = project.join(".nix-moat/server.sock");
    let _server_socket = UnixListener::bind(&server_socket_path)
        .expect("fake moat server command socket should be bindable");

    let output = workspace
        .command_for("status", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status of a running current moat container must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: current\ndevshell-cache-freshness: current\n",
            project.display()
        ),
        "status of a running current container with a current cache must print all five ordered fields"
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
        "status must inspect state and the container fingerprint without mutating the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "status must leave the running container untouched"
    );
    cache.assert_intact("status of a running current moat container");
    let startup_metadata = fs::symlink_metadata(project.join(STARTUP_SOCKET_PATH))
        .expect("status must not remove the startup handshake socket");
    assert!(
        startup_metadata.file_type().is_socket(),
        "status must not touch the startup handshake socket"
    );
    let server_metadata = fs::symlink_metadata(&server_socket_path)
        .expect("status must not remove the moat server command socket");
    assert!(
        server_metadata.file_type().is_socket(),
        "status must not touch the moat server command socket"
    );
    drop(startup_socket);
}

#[test]
fn status_reports_stopped_current_container_from_container_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);

    let output = workspace
        .command_for("status", &project, &[])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status of a stopped current container must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: stopped\ncontainer-freshness: current\n",
            project.display()
        ),
        "container freshness must be reported from the container fingerprint label"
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
        "stopped container freshness must inspect the container fingerprint label without mutating it"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "status must leave the stopped container untouched"
    );
}

#[test]
fn status_reports_stale_when_container_fingerprint_label_is_mismatched_or_missing() {
    let wrong_fingerprint = "0".repeat(64);
    let cases = [
        (
            "mismatched container fingerprint",
            Some(wrong_fingerprint.as_str()),
        ),
        ("missing container fingerprint", None),
    ];
    for (case, label) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        workspace.set_container_running(&container, true);
        if let Some(label) = label {
            workspace.set_container_label(&container, label);
        }

        let output = workspace
            .command_for("status", &project, &["flake.lock"])
            .run("moat-ctl should run");

        assert_success(
            &output,
            &format!("{case} must inspect successfully with silent stderr"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: stale\n",
                project.display()
            ),
            "{case} must report container freshness stale"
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
            "{case} must inspect only the container fingerprint label without mutating the container"
        );
    }
}

#[test]
fn status_requires_control_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("status")
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&missing, "status without __NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "status must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("status")
        .env("__NIX_MOAT_CTL_CONFIG", "{")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(&invalid_config, "status with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("status")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "status with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "status must reject forbidden Podman creation options before identity or tools"
    );

    fs::create_dir(project.join("watched-dir")).expect("watched directory should be creatable");
    let invalid_watch_file = workspace
        .command_for("status", &project, &["watched-dir"])
        .run("moat-ctl should run");
    assert_failure(
        &invalid_watch_file,
        "status with an invalid watch file must fail before inspection",
    );
    assert_eq!(
        String::from_utf8_lossy(&invalid_watch_file.stderr),
        "moat-ctl: invalid watch file 'watched-dir': is a directory\n",
        "status must report invalid watch files before inspecting the container"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid status configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid status configuration must fail before any filesystem action"
    );
}

#[test]
fn status_honors_container_override_and_canonicalized_project_root() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root().join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    let override_container = "management-target";
    workspace.set_current_container(override_container, true, &container_fingerprint);

    let output = workspace
        .command_for("status", &other_project, &["flake.lock"])
        .env("__NIX_MOAT_PROJECT_ROOT", &link)
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status with identity overrides must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {override_container}\nstate: running\ncontainer-freshness: current\n",
            project.display()
        ),
        "status must print the canonical project root and container override"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == override_container)),
        "status must target only the __NIX_MOAT_CONTAINER override; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    workspace
        .assert_podman_did_not_inherit_consumed_environment("status with environment variables");
}

#[test]
fn status_requires_exported_identity_without_project_root_discovery() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");

    let output = workspace
        .base_command(&nested)
        .arg("status")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]),
        )
        .run("moat-ctl should run");

    let context = "input: status in a nested project directory without exported project identity";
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
fn status_rejects_empty_and_malformed_identity_overrides_before_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let missing = workspace.root().join("missing-project");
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
            missing.into_os_string(),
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
            .command_for("status", &project, &[])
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
            .command_for("status", &project, &[])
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
fn status_reports_container_exists_failure_without_inspecting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("status", &project, &[])
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "status must fail when container existence check fails",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "status exists failure must name the check, container, and tool status"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status must not inspect after an existence check failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn status_reports_inspect_failure_without_printing_fields() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command_for("status", &project, &[])
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "status must fail when container inspection fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "status inspect failure must name the operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "status must stop inspecting after the running-state inspection failure"
    );
    assert!(
        workspace.container_running(&container),
        "status inspection failure must leave the container untouched"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

fn cache_state_snapshot(project: &Path) -> Vec<(String, Vec<u8>)> {
    let moat_dir = project.join(".nix-moat");
    let mut entries = Vec::new();
    for entry in fs::read_dir(&moat_dir)
        .unwrap_or_else(|error| panic!("cache directory {moat_dir:?} should be readable: {error}"))
    {
        let entry = entry.unwrap_or_else(|error| panic!("cache entry should be readable: {error}"));
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).unwrap_or_else(|error| {
            panic!("cache entry {path:?} metadata should be readable: {error}")
        });
        let contents = if metadata.file_type().is_symlink() {
            fs::read_link(&path)
                .unwrap_or_else(|error| {
                    panic!("cache symlink {path:?} should be readable: {error}")
                })
                .as_os_str()
                .as_bytes()
                .to_vec()
        } else if metadata.is_file() {
            fs::read(&path)
                .unwrap_or_else(|error| panic!("cache file {path:?} should be readable: {error}"))
        } else {
            continue;
        };
        entries.push((name, contents));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

#[test]
fn status_reports_current_container_with_stale_cache_when_watch_file_changes() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "changed").expect("watch file should be writable");
    let cached_fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let cache = seed_devshell_cache(&project, &cached_fingerprint);

    let output = workspace
        .command_for("status", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status must succeed with silent stderr for a current container and stale cache",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: current\ndevshell-cache-freshness: stale\n",
            project.display()
        ),
        "container freshness must come from the container fingerprint label independently of watch files"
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
        "status must only inspect container state without mutating a current container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store for a stale cache; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("status of a current container with a stale cache");
}

#[test]
fn status_reports_current_container_with_stale_cache_for_empty_watch_files() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);

    let output = workspace
        .command_for("status", &project, &[])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status with empty watch files and cache state must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: current\ndevshell-cache-freshness: stale\n",
            project.display()
        ),
        "empty watch files must report devshell cache freshness stale whenever cache state exists"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status with empty watch files must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("status with empty watch files");
}

#[test]
fn status_reports_stale_corrupt_cache_without_mutating_cache_files() {
    let cases = [
        "tampered artifact",
        "malformed metadata",
        "missing artifact",
    ];
    for case in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
        let container_fingerprint = default_container_fingerprint();
        workspace.set_current_container(&container, true, &container_fingerprint);
        seed_devshell_cache(&project, &fingerprint);
        let moat_dir = project.join(".nix-moat");
        match case {
            "tampered artifact" => fs::write(moat_dir.join("env.sh"), "tampered\n")
                .expect("cache artifact should be writable"),
            "malformed metadata" => fs::write(moat_dir.join("metadata"), "not cache metadata\n")
                .expect("cache metadata should be writable"),
            "missing artifact" => fs::remove_file(moat_dir.join("env.sh"))
                .expect("cache artifact should be removable"),
            _ => unreachable!("unknown corrupt cache case {case}"),
        }
        let before = cache_state_snapshot(&project);

        let output = workspace
            .command_for("status", &project, &["flake.lock"])
            .run("moat-ctl should run");

        assert_success(
            &output,
            &format!("{case}: status must inspect corrupt cache successfully with silent stderr"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: current\ndevshell-cache-freshness: stale\n",
                project.display()
            ),
            "{case}: corrupt cache state must report devshell-cache-freshness stale"
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "{case}: status must not invoke nix-store; actual: {:?}",
            workspace.nix_store_calls()
        );
        let after = cache_state_snapshot(&project);
        assert_eq!(
            after, before,
            "{case}: status must not modify any cache state"
        );
    }
}

#[test]
fn status_reports_devshell_cache_freshness_after_manual_teardown() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let cache = seed_devshell_cache(&project, &fingerprint);

    let teardown = workspace
        .command_for("teardown", &project, &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &teardown,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("removing moat container '{container}'"),
        ],
        "manual teardown of a running container should stop and remove it",
    );
    assert!(
        !workspace.container_exists(&container),
        "manual teardown must remove the moat container before status runs"
    );
    workspace.clear_logs();

    let output = workspace
        .command_for("status", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status after manual teardown must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: absent\ndevshell-cache-freshness: current\n",
            project.display()
        ),
        "status after manual teardown must omit container freshness and report cache freshness"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status after manual teardown must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status after manual teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("status after manual teardown");
}

#[test]
fn status_reports_stale_cache_for_absent_container_without_mutating_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "changed").expect("watch file should be writable");
    let cached_fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &cached_fingerprint);
    let before = cache_state_snapshot(&project);

    let output = workspace
        .command_for("status", &project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status of an absent container with a stale cache must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: absent\ndevshell-cache-freshness: stale\n",
            project.display()
        ),
        "absent container must omit container freshness while reporting stale cache freshness"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status of an absent container with a stale cache must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status of an absent container with a stale cache must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        cache_state_snapshot(&project),
        before,
        "status of an absent container must not modify stale cache state"
    );
    cache.assert_intact("status of an absent container with a stale cache");
}

#[test]
fn status_ignores_configured_podman_create_options_and_legacy_options_label() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint =
        expected_container_fingerprint(IMAGE_DRV, IMAGE_PATH, &["--read-only"]);
    let options = ["--read-only"];
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(&container, "nix-moat.options-fingerprint", &"0".repeat(64));

    let output = workspace
        .base_command(&project)
        .arg("status")
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", &container)
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &["flake.lock"], &options),
        )
        .run("moat-ctl should run");

    assert_success(
        &output,
        "status with configured podman create options must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\ncontainer-freshness: current\n",
            project.display()
        ),
        "status container freshness must include configured Podman creation options"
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
        "status must not inspect any options fingerprint label"
    );
}
