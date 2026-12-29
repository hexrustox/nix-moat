//! Fixed runtime command wrapper directory exports for `moat-ctl shell-hook`.

use super::*;

#[test]
fn shell_hook_always_exports_fixed_runtime_wrapper_directory_on_fresh_entry() {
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
        "fresh shell-hook entry should succeed with the fixed runtime wrapper export",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "shell-hook must always export project identity and the fixed runtime wrapper directory"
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
fn shell_hook_exports_fixed_runtime_wrapper_directory_when_reusing_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env(COMMAND_WRAPPER_DIR_ENV, "/stale/wrapper/dir")
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "reusing a running current container should succeed silently",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "shell-hook must ignore any inherited wrapper directory and export the fixed project-local directory"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "reusing a running container must not create .nix-moat or publish runtime wrappers"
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
        "failed shell-hook must not emit project identity or wrapper directory exports",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat-ctl: cannot create moat container "),
        "lifecycle failure should keep the structured create failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains(COMMAND_WRAPPER_DIR_ENV),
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
