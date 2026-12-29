//! `moat-ctl stop` lifecycle behavior.

use super::*;

#[test]
fn stop_stops_running_container_announces_phase_and_preserves_container_and_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);
    let marker = workspace
        .state_dir
        .join(&container)
        .join("filesystem-marker");
    fs::write(&marker, "preserved").expect("container marker should be writable");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop of a running moat container should succeed with one state message",
    );
    assert_stdout_empty(&output, "stop must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop must inspect state and stop a running container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "stop must preserve the container while stopping it"
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("container marker should remain readable"),
        "preserved",
        "stop must preserve the container filesystem"
    );
    cache.assert_intact("stopping a running moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "stop must not create or touch the startup handshake socket"
    );
}

#[test]
fn stop_succeeds_silently_for_absent_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .run("moat-ctl should run");

    assert_success(
        &output,
        "stop of an absent moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "stop of an absent container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "stop of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop of an absent container must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "stop of an absent container must not create it"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "stop of an absent container must not create the runtime or cache directory"
    );
}

#[test]
fn stop_succeeds_silently_for_stopped_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, false);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .run("moat-ctl should run");

    assert_success(
        &output,
        "stop of an already stopped moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "stop of a stopped container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "stop of a stopped container must inspect state without invoking stop"
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "stop of a stopped container must leave it unchanged"
    );
    cache.assert_intact("stopping an already stopped moat container");
}

#[test]
fn stop_does_not_require_or_parse_ctl_config_and_hides_consumed_environment_from_children() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env(
            "__NIX_MOAT_CTL_CONFIG",
            "{not valid lifecycle configuration",
        )
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", &container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop must ignore malformed __NIX_MOAT_CTL_CONFIG and stop a running container",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop with configuration environment must target the container override"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("stop with environment variables");
}

#[test]
fn stop_prefers_container_override_over_project_root_derived_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_container_running(&derived_container, true);
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(workspace.root())
        .arg("stop")
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{override_container}'")],
        "__NIX_MOAT_CONTAINER override must take precedence over the project root name",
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
        ],
        "stop must target only the __NIX_MOAT_CONTAINER override"
    );
    assert!(
        !workspace.container_running(override_container),
        "__NIX_MOAT_CONTAINER override must be stopped"
    );
    assert!(
        workspace.container_running(&derived_container),
        "derived project container must remain running when __NIX_MOAT_CONTAINER is set"
    );
}

#[test]
fn stop_with_container_override_skips_project_root_discovery_outside_project() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(workspace.root())
        .arg("stop")
        .env("__NIX_MOAT_CONTAINER", override_container)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{override_container}'")],
        "stop with __NIX_MOAT_CONTAINER must skip project-root discovery",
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
        ],
        "stop must target the container override without needing a project root"
    );
    assert!(
        !workspace.container_running(override_container),
        "container override must be stopped"
    );
}

#[test]
fn stop_uses_canonicalized_nix_moat_project_root_environment_value() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root().join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    let canonical_container = expected_container_name("project", &project);
    let link_container = expected_container_name("project-link", &link);
    workspace.set_container_running(&canonical_container, true);
    workspace.set_container_running(&link_container, true);

    let output = workspace
        .base_command(&other_project)
        .arg("stop")
        .env("__NIX_MOAT_PROJECT_ROOT", &link)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{canonical_container}'")],
        "__NIX_MOAT_PROJECT_ROOT must be canonicalized before deriving the container name",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &canonical_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                &canonical_container,
            ]),
            string_args(&["stop", &canonical_container]),
        ],
        "stop must target the canonical project root's container instead of the working directory's"
    );
    assert!(
        !workspace.container_running(&canonical_container),
        "canonical project container must be stopped"
    );
    assert!(
        workspace.container_running(&link_container),
        "container derived from the non-canonical symlink path must remain running"
    );
}

#[test]
fn stop_discovers_project_root_from_current_directory_subdirectory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/working-directory");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&nested)
        .arg("stop")
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop must discover the project root from a nested current directory",
    );
    assert!(
        !workspace.container_running(&container),
        "discovered project's container must be stopped"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == &container)),
        "stop must inspect and stop only the discovered project's container"
    );
}

#[test]
fn stop_rejects_empty_container_override_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("__NIX_MOAT_CONTAINER", OsStr::new(""))
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "empty __NIX_MOAT_CONTAINER must fail as an invalid environment value",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid environment variable __NIX_MOAT_CONTAINER: value is empty\nmoat-ctl: hint: enter the host devshell\n",
        "empty __NIX_MOAT_CONTAINER must include the host devshell hint"
    );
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
fn stop_rejects_empty_project_root_when_container_override_is_absent() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("__NIX_MOAT_PROJECT_ROOT", OsStr::new(""))
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "empty __NIX_MOAT_PROJECT_ROOT must fail when project identity is needed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is empty\nmoat-ctl: hint: enter the host devshell\n",
        "empty __NIX_MOAT_PROJECT_ROOT must include the host devshell hint"
    );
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
fn stop_rejects_malformed_container_override_before_invoking_tools() {
    let cases: [(&str, OsString, &str); 3] = [
        (
            "leading dash",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "non-UTF-8",
            OsString::from_vec(vec![0xff]),
            "value is not valid UTF-8",
        ),
    ];

    for (case, value, detail) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .arg("stop")
            .env("__NIX_MOAT_CONTAINER", &value)
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} __NIX_MOAT_CONTAINER must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable __NIX_MOAT_CONTAINER: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} __NIX_MOAT_CONTAINER must report validation detail and host devshell hint"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case} invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{case} invalid identity must fail before any filesystem action"
        );
    }
}

#[test]
fn stop_rejects_invalid_project_root_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let missing = workspace.root().join("missing-project");
    let cases = [
        (
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
        (missing.into_os_string(), "value does not exist"),
    ];

    for (value, detail) in cases {
        let output = workspace
            .base_command(&project)
            .arg("stop")
            .env("__NIX_MOAT_PROJECT_ROOT", &value)
            .run("moat-ctl should run");

        assert_failure(
            &output,
            "invalid __NIX_MOAT_PROJECT_ROOT must fail as an invalid environment value",
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable __NIX_MOAT_PROJECT_ROOT: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "invalid __NIX_MOAT_PROJECT_ROOT {value:?} must report validation detail and host devshell hint"
        );
    }

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid project root must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid project root must fail before any filesystem action"
    );
}

#[test]
fn stop_reports_container_exists_failure_without_inspecting_or_stopping() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "stop must fail when container existence check fails",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "stop exists failure must name the check, container, and tool status"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "stop must not inspect or stop after an existence check failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn stop_reports_inspect_failure_without_stopping_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "stop must fail when container inspection fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "stop inspect failure must name the operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "stop must not stop the container after inspection failure"
    );
    assert!(
        workspace.container_running(&container),
        "container must remain running after inspection failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn stop_reports_stop_failure_after_stopping_state_message_and_leaves_container_running() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "stop must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop failure must not invoke remove or other podman commands"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after stop failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}
