//! Host devshell entry lifecycle, container reuse, and project identity handling.

use super::*;

fn assert_host_devshell_entry_ignores_inherited_identity(
    workspace: &Workspace,
    project: &Path,
    overrides: &[(&str, &OsStr)],
    context: &str,
) {
    let container = expected_container_name("project", project);

    workspace.arm_ready_once(project);
    let mut command = workspace.command(project);
    for (name, value) in overrides {
        command = command.env(name, value);
    }
    let output = command.run(&format!("{context}: moat-ctl should run"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        &format!("{context} should ignore inherited project identity overrides"),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(project, &container, &workspace.default_path()),
        "{context} must export identity derived from the current directory, not inherited overrides"
    );
    assert!(
        workspace.container_exists(&container),
        "{context} must create the current project's moat container '{container}'; actual containers: {:?}",
        fs::read_dir(&workspace.state_dir)
            .expect("state directory should be readable")
            .map(|entry| entry.expect("state entry should be readable").file_name())
            .collect::<Vec<_>>()
    );
    workspace.assert_children_did_not_inherit_consumed_environment(context);
}

#[test]
fn fresh_entry_realizes_loads_creates_and_starts_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let subdirectory = project.join("nested/deeper");
    fs::create_dir_all(&subdirectory).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&subdirectory).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh host entry should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "moat-ctl must print safely quoted export assignments for the project root and container"
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "fresh entry must realize the pinned image derivation exactly once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "fresh entry must check existence, load the image, create the container with managed flags and label, then start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh entry must leave the newly created container running"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "fresh entry with empty watchFiles must omit the moat devshell fingerprint label"
    );
    assert_eq!(
        workspace.container_label_for(&container, "nix-moat.options-fingerprint"),
        None,
        "fresh entry must omit the removed options fingerprint label"
    );
    assert_eq!(
        workspace.container_label_for(&container, STARTUP_HANDSHAKE_LABEL),
        Some(STARTUP_HANDSHAKE_VERSION.to_owned()),
        "fresh entry must label the container with the startup handshake version v2"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(None, &[])),
        "fresh entry with empty watchFiles must write the launcher configuration file with an explicit empty moat devshell fingerprint state"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "fresh entry must not pass launcher configuration in the container creation environment"
    );
    assert_startup_socket_removed(&project, "fresh entry handshake");
}

#[test]
fn fresh_entry_selects_launcher_and_passes_current_moat_dev_shell_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a watch file should succeed",
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    let launcher_index = create
        .iter()
        .position(|arg| arg == "/bin/moat-launcher")
        .unwrap_or_else(|| panic!("create must select the launcher; actual args: {create:?}"));
    assert!(
        create[launcher_index + 1..].is_empty(),
        "launcher command must have no arguments; actual create args: {create:?}"
    );
    let config = launcher_config_json(Some(&fingerprint), &["flake.lock"]);
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains("__NIX_MOAT_LAUNCHER_CONFIG")),
        "create must not pass launcher configuration in the container creation environment; actual create args: {create:?}"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(config),
        "fresh entry must write the current computed moat devshell fingerprint and watch files in the launcher configuration file"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "created container label must match the fingerprint passed to the launcher"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "created container environment must not record the launcher configuration"
    );
    assert_startup_socket_removed(&project, "fresh entry with a watch file after handshake");
}

#[test]
fn existing_running_container_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(&output, &[], "running container reuse should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "reuse must still print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reuse must not realize the image; actual nix-store calls: {:?}",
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
                "{{index .Config.Labels \"nix-moat.devshell-fingerprint\"}}",
                &container,
            ]),
        ],
        "reuse must check existence, running state, and moat devshell fingerprint label, leaving the running container untouched"
    );
    assert!(
        workspace.container_running(&container),
        "reused running container must remain running"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "reuse must never touch .nix-moat"
    );
}

#[test]
fn existing_stopped_container_is_started_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "stopped container start should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "starting a stopped container must print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "starting a stopped container must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.devshell-fingerprint\"}}",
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
        "matching stopped container must be inspected and started without load or create"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
}

#[test]
fn manual_teardown_preserves_cached_devshell_and_next_entry_recreates_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let first = workspace.command(&project).run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation should succeed",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(None, &[])),
        "initial creation must write the launcher configuration file alongside the cached devshell"
    );
    let container_state = workspace.state_dir.join(&container);
    fs::remove_dir_all(&container_state)
        .expect("manual teardown should remove the container state");
    cache.assert_intact("manual teardown");
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let second = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "entry after manual teardown should create a fresh container",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "manual teardown must create and start a fresh container without stop or remove calls"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh container after manual teardown must be running"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(None, &[])),
        "fresh container creation must rewrite the launcher configuration file without altering the cached devshell"
    );
    cache.assert_intact("fresh container creation after manual teardown");
}

#[test]
fn changed_moat_image_arguments_leave_matching_container_and_cache_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");
    let creating = format!("creating moat container '{container}'");
    assert_success_with_states(
        &first,
        &[&creating, "waiting for moat server"],
        "initial container creation should succeed",
    );
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);
    workspace.clear_logs();
    let changed_ref = "nix-moat:changed-image";
    let changed_path = "/nix/store/cccccccccccccccccccccccccccccccc-nix-moat-image";
    let changed_drv = "/nix/store/dddddddddddddddddddddddddddddddd-nix-moat-image.drv";

    let second = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .run("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "changed image arguments should leave a matching container untouched",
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
        "changing only the image must not stop, remove, or recreate a matching container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "changed image must not be realized when the matching container is reused; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("changed image with reused container");
    fs::remove_dir_all(workspace.state_dir.join(&container))
        .expect("simulated manual teardown should remove the container");
    workspace.clear_logs();
    workspace.arm_ready_once(&project);
    let third = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .run("moat-ctl should run");

    assert_success_with_states(
        &third,
        &[&creating, "waiting for moat server"],
        "fresh container after manual teardown should use the changed image",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", changed_drv])],
        "fresh container must realize the changed image derivation"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|argument| argument == "create"))
        .expect("fresh container creation must be recorded");
    assert!(
        create.contains(&changed_ref.to_owned()),
        "fresh container must use the changed image reference; actual create args: {create:?}"
    );
    cache.assert_intact("fresh container with changed image after manual teardown");
}

#[test]
fn nested_host_devshell_entry_ignores_inherited_project_identity_overrides() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let context = "nested host devshell entry";

    assert_host_devshell_entry_ignores_inherited_identity(
        &workspace,
        &project,
        &[
            ("__NIX_MOAT_PROJECT_ROOT", other_project.as_os_str()),
            ("__NIX_MOAT_CONTAINER", OsStr::new("inherited-container")),
        ],
        context,
    );
    assert!(
        !workspace.container_exists("inherited-container"),
        "{context} must not create the inherited __NIX_MOAT_CONTAINER override"
    );
}

#[test]
fn host_devshell_entry_ignores_empty_inherited_project_identity_overrides() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    assert_host_devshell_entry_ignores_inherited_identity(
        &workspace,
        &project,
        &[
            ("__NIX_MOAT_PROJECT_ROOT", OsStr::new("")),
            ("__NIX_MOAT_CONTAINER", OsStr::new("")),
        ],
        "host devshell entry with empty inherited identity",
    );
}

#[test]
fn configuration_error_takes_precedence_over_inherited_project_identity() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env("__NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("__NIX_MOAT_CONTAINER", "-invalid-container")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "missing configuration must fail before identity resolution",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable __NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "missing __NIX_MOAT_CTL_CONFIG must keep its error wording when invalid identity overrides are inherited"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "missing configuration must fail before invoking tools even with invalid identity overrides; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn manual_invocations_reuse_exported_config_and_refresh_on_reentry() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let first_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]);
    let second_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &["flake.lock"], &[]);
    let script = r#"
set -eu
moat_ctl=$1
first=$2
second=$3
export __NIX_MOAT_CTL_CONFIG="$first"
"$moat_ctl" shell-hook >/dev/null
if [ "$__NIX_MOAT_CTL_CONFIG" != "$first" ]; then
  printf 'parent config changed after first invocation\n' >&2
  exit 1
fi
export __NIX_MOAT_CTL_CONFIG="$second"
"$moat_ctl" shell-hook >/dev/null
if [ "$__NIX_MOAT_CTL_CONFIG" != "$second" ]; then
  printf 'parent config changed after second invocation\n' >&2
  exit 1
fi
"#;
    workspace.arm_reactions(
        &project,
        [HandshakeReaction::Ready, HandshakeReaction::Ready],
    );
    let shell = find_program_on_path("sh").expect("test environment should provide sh");
    let output = workspace
        .base_command_with_program(&shell, &project)
        .args([
            "-c",
            script,
            "sh",
            MOAT_CTL_BIN,
            &first_config,
            &second_config,
        ])
        .run("shell script should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "exported __NIX_MOAT_CTL_CONFIG must survive moat-ctl invocations and be refreshed by re-exporting",
    );
    let create_count = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .filter(|call| call.first().is_some_and(|arg| arg == "create"))
        .count();
    assert_eq!(
        create_count,
        2,
        "re-exporting refreshed configuration with a new watch file must recreate the container; calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint.clone()),
        "second manual invocation must use the refreshed watch-files configuration"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "second manual invocation must write the refreshed launcher configuration file"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "second manual invocation must not pass launcher configuration in the container environment"
    );
    workspace.assert_children_did_not_inherit_consumed_environment("manual invocations");
}
