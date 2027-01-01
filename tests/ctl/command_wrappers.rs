//! Fixed runtime command wrapper directory inclusion for `moat-ctl shell-hook`.

use super::*;

#[test]
fn shell_hook_includes_fixed_runtime_wrapper_directory_on_fresh_entry() {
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
        "fresh shell-hook entry should succeed with the fixed runtime wrapper directory on PATH",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "shell-hook must export project identity and PATH including the fixed runtime wrapper directory"
    );
    let wrapper_dir = expected_command_wrapper_dir(&project);
    assert!(
        !wrapper_dir.exists(),
        "moat-ctl shell-hook must not publish runtime wrappers itself; unexpected path: {wrapper_dir:?}"
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "moat-ctl shell-hook must not create the old content-addressed wrapper directory tree"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "shell-hook must not inspect package bin directories with podman exec; calls: {:?}",
        workspace.podman_calls()
    );
}

#[test]
fn shell_hook_ignores_inherited_wrapper_directory_and_leaves_it_unowned() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let wrapper_dir_log = workspace.root().join("wrapper-dir.log");
    fs::write(&wrapper_dir_log, "").expect("wrapper dir log should be writable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env(REMOVED_WRAPPER_DIR_ENV, "/stale/wrapper/dir")
        .env("FAKE_PODMAN_WRAPPER_DIR_LOG", &wrapper_dir_log)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "reconciling a running current container with a current server should succeed silently",
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "shell-hook must reconcile the running server once; actual observations: {observations:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container, &workspace.default_path()),
        "shell-hook must ignore any inherited wrapper directory and compute PATH from the project root"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(REMOVED_WRAPPER_DIR_ENV),
        "shell-hook must not emit __NIX_MOAT_COMMAND_WRAPPER_DIR; actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let logged = fs::read_to_string(&wrapper_dir_log)
        .expect("wrapper dir log should be readable after podman calls");
    assert!(
        !logged.is_empty() && logged.lines().all(|line| line == "/stale/wrapper/dir"),
        "inherited __NIX_MOAT_COMMAND_WRAPPER_DIR must remain unowned and untouched for child processes; actual log: {logged:?}"
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "shell-hook must not create the old content-addressed wrapper directory tree"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "shell-hook must not inspect package bin directories with podman exec; calls: {:?}",
        workspace.podman_calls()
    );
}

#[test]
fn shell_hook_omits_assignments_and_wrapper_work_when_lifecycle_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "container creation failure must fail shell-hook without exporting assignments",
    );
    assert_stdout_empty(
        &output,
        "failed shell-hook must not emit project identity or PATH exports",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat-ctl: cannot create moat container "),
        "lifecycle failure should keep the structured create failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains(REMOVED_WRAPPER_DIR_ENV),
        "lifecycle failure must not mention a wrapper directory export; actual stderr: {stderr:?}"
    );
    assert!(
        !expected_command_wrapper_dir(&project).exists(),
        "failed shell-hook must not publish runtime wrappers"
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "failed shell-hook must not create the old content-addressed wrapper directory tree"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "failed shell-hook must not inspect package bin directories with podman exec; calls: {:?}",
        workspace.podman_calls()
    );
}
