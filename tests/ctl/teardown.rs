//! `moat-ctl teardown` lifecycle behavior and moat devshell cache preservation.

use super::*;

#[test]
fn teardown_stops_then_removes_running_container_announces_phases_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    let server_socket_path = project.join(".nix-moat/server.sock");
    let _server_socket = UnixListener::bind(&server_socket_path)
        .expect("fake moat server command socket should be bindable");
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", &container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("removing moat container '{container}'"),
        ],
        "teardown of a running moat container should announce stopping then removing",
    );
    assert_stdout_empty(&output, "teardown must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown must stop a running container before removing it"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown must remove the moat container"
    );
    cache.assert_intact("teardown of a running moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "teardown must not create or touch the startup handshake socket"
    );
    let metadata = fs::symlink_metadata(&server_socket_path)
        .expect("moat server command socket must be preserved");
    assert!(
        metadata.file_type().is_socket(),
        "teardown must not modify the moat server command socket"
    );
}

#[test]
fn teardown_removes_stopped_container_with_only_removing_state_message() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, false);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", &container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("removing moat container '{container}'")],
        "teardown of a stopped moat container should announce only removing",
    );
    assert_stdout_empty(&output, "teardown must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown of a stopped container must remove it without stopping it"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown must remove the stopped moat container"
    );
    cache.assert_intact("teardown of a stopped moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "teardown must not create or touch the startup handshake socket"
    );
}

#[test]
fn teardown_succeeds_silently_for_absent_container_without_creating_runtime_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", &container)
        .run("moat-ctl should run");

    assert_success(
        &output,
        "teardown of an absent moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "teardown of an absent container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "teardown of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown of an absent container must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown of an absent container must not create it"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "teardown of an absent container must not create the runtime or cache directory"
    );
}

#[test]
fn teardown_does_not_require_or_parse_ctl_config_and_prefers_container_override() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_container_running(&derived_container, true);
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(workspace.root())
        .arg("teardown")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            "{not valid lifecycle configuration",
        )
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{override_container}'"),
            &format!("removing moat container '{override_container}'"),
        ],
        "teardown must ignore malformed __NIX_MOAT_CTL_CONFIG and use the container override",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
            string_args(&["rm", override_container]),
        ],
        "teardown must target only the __NIX_MOAT_CONTAINER override"
    );
    assert!(
        !workspace.container_exists(override_container),
        "__NIX_MOAT_CONTAINER override must be removed"
    );
    assert!(
        workspace.container_exists(&derived_container)
            && workspace.container_running(&derived_container),
        "derived project container must remain when __NIX_MOAT_CONTAINER is set"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace
        .assert_podman_did_not_inherit_consumed_environment("teardown with environment variables");
}

#[test]
fn teardown_with_container_override_skips_project_root_discovery_outside_project() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(workspace.root())
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{override_container}'"),
            &format!("removing moat container '{override_container}'"),
        ],
        "teardown with __NIX_MOAT_CONTAINER must skip project-root discovery",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
            string_args(&["rm", override_container]),
        ],
        "teardown must target the container override without needing a project root"
    );
    assert!(
        !workspace.container_exists(override_container),
        "container override must be removed"
    );
}

#[test]
fn teardown_reports_stop_failure_and_leaves_container_running_without_removing() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "teardown must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "teardown stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "teardown must not remove the container after a stop failure"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after teardown stop failure"
    );
    cache.assert_intact("teardown stop failure");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn teardown_reports_remove_failure_after_removing_state_message_and_leaves_stopped_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("__NIX_MOAT_CONTAINER", &container)
        .env("FAKE_PODMAN_FAIL_RM", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "teardown must fail when podman rm fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: removing moat container '{container}'\nmoat-ctl: cannot remove moat container '{container}': 'podman' exited with status 1\nfake podman rm failure\n"
        ),
        "teardown remove failure must keep the stopping and removing state messages and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown must stop the running container before attempting removal"
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "container must remain stopped and present after teardown remove failure"
    );
    cache.assert_intact("teardown remove failure");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}
