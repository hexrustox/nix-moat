//! `moat-ctl` failure diagnostics and external command error handling.

use super::*;

#[test]
fn missing_podman_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    workspace.remove_tool("podman");

    let output = workspace
        .command(&project)
        .path_mode(PathMode::Isolated)
        .run("moat-ctl should run");

    assert_failure(&output, "missing podman must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot run 'podman': ")
            && stderr.contains("No such file or directory"),
        "missing podman error must report running podman with the operating-system cause; actual: {stderr:?}"
    );
    assert!(
        !workspace.container_exists(&expected_container_name("project", &project)),
        "missing podman must not create a container"
    );
}

#[test]
fn missing_nix_store_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    workspace.remove_tool("nix-store");

    let output = workspace
        .command(&project)
        .path_mode(PathMode::Isolated)
        .run("moat-ctl should run");

    assert_failure(&output, "missing nix-store must fail setup");
    let container = expected_container_name("project", &project);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot run 'nix-store': "
    );
    assert!(
        stderr.starts_with(&expected_prefix) && stderr.contains("No such file or directory"),
        "missing nix-store error must keep the creating state message and report running nix-store with the operating-system cause; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "missing nix-store must abort before loading or creating the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing nix-store executable cannot have recorded calls"
    );
}

#[test]
fn nix_store_realize_failure_reports_error_and_aborts_before_image_load() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_NIX_STORE_FAIL", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "image realization failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot realize pinned image '{IMAGE_REF}' from '{IMAGE_DRV}': 'nix-store' exited with status 1\nfake nix-store failure\n"
        ),
        "realization failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "realization failure must abort before loading or creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "realization failure must not create a container"
    );
}

#[test]
fn image_load_failure_reports_error_and_aborts_before_create() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_LOAD", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "image load failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot load pinned image '{IMAGE_REF}' into Podman: 'podman' exited with status 1\nfake podman load failure\n"
        ),
        "load failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
        ],
        "load failure must abort before creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "load failure must not create a container"
    );
}

#[test]
fn container_exists_failure_status_reports_error_without_other_tool_calls() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "unexpected container-exists status must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "exists failure must mention the check and Podman exit status and omit empty stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "exists failure must not continue lifecycle"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "exists failure must not realize the image"
    );
}

#[test]
fn external_command_failure_preserves_raw_stderr_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    let raw_stderr = "\n  indented line\n\tTabbed\n\n";

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STATUS", "23")
        .env("FAKE_PODMAN_FAIL_STDERR", raw_stderr)
        .run("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 23\n{raw_stderr}"
        ),
        "raw stderr must appear verbatim after the main diagnostic"
    );
}

#[test]
fn external_command_failure_without_hint_preserves_unterminated_stderr() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "unterminated")
        .run("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nunterminated"
        ),
        "unterminated raw stderr without a hint must be preserved without appending a newline"
    );
}

#[test]
fn external_command_failure_omits_empty_stderr_block() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "")
        .run("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\n"
        ),
        "empty captured stderr must not render a blank stderr block"
    );
}

#[test]
fn external_command_failure_preserves_non_utf8_stderr_bytes_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    let raw_stderr = [b'o', b'k', 0xff];

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env(
            "FAKE_PODMAN_FAIL_STDERR",
            OsString::from_vec(raw_stderr.to_vec()),
        )
        .run("moat-ctl should run");

    assert_failure(&output, "non-UTF-8 external command stderr must fail setup");
    let mut expected = format!(
        "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\n"
    )
    .into_bytes();
    expected.extend_from_slice(&raw_stderr);
    assert_eq!(
        output.stderr, expected,
        "input: FAKE_PODMAN_FAIL_STDERR={raw_stderr:?}; expected: {expected:?}; actual: {:?}",
        output.stderr
    );
}

#[test]
fn inspect_failure_reports_error_and_leaves_existing_container_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "inspection failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "inspection error must name the failed operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "inspection failure must not start, stop, or remove the container"
    );
    assert!(
        workspace.container_running(&container),
        "container must be left untouched after inspection failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "inspection failure must not realize the image"
    );
}

#[test]
fn create_failure_reports_error_and_does_not_start_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "container creation failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot create moat container '{container}' from image '{IMAGE_REF}': 'podman' exited with status 1\nfake podman create failure\n"
        ),
        "creation error must keep the creating state message and name the container, image, tool status, and raw stderr"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.first().is_some_and(|arg| arg != "start")),
        "creation failure must not attempt to start the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "failed create must not leave a container"
    );
    assert_startup_socket_removed(&project, "failed create cleanup");
}

#[test]
fn start_failure_for_new_container_reports_error() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_START", "1")
        .run("moat-ctl should run");

    assert_failure(&output, "starting a new container failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot start newly created moat container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "new-container start error must keep the creating state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.container_exists(&container),
        "container created before failed start should still exist"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must not be running"
    );
    assert_startup_socket_removed(&project, "failed new-container start cleanup");
}

#[test]
fn start_failure_for_existing_stopped_container_reports_error_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_START", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "starting an existing stopped container failure must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: starting moat container '{container}'\nmoat-ctl: cannot start existing moat container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "existing-container start error must keep the starting state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "existing container start failure must not realize the image"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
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
        "existing container start failure must not load or create the container"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must remain stopped"
    );
}
