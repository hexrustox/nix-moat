//! Root-flake selector spellings accepted by `moatDevShellName`.

use super::*;
use crate::common::{
    ROOT_SELECTOR_CANONICALIZATION_CASES, assert_selector_error_describes_accepted_forms,
};

#[test]
fn root_selector_spellings_canonicalize_in_launcher_config() {
    for &(configured, canonical) in ROOT_SELECTOR_CANONICALIZATION_CASES {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
        let container_fingerprint = default_container_fingerprint();

        workspace.arm_ready_once(&project);
        let output = workspace
            .command_with_moat_devshell_name_and_watch_files(&project, configured, &["flake.lock"])
            .run("moat-ctl should run");

        assert_success_with_states(
            &output,
            &[
                &format!("creating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("root selector {configured:?} should be accepted"),
        );
        assert_eq!(
            workspace.container_label(&container),
            Some(container_fingerprint),
            "root selector {configured:?} must record the container fingerprint, not the watch-file fingerprint"
        );
        let expected_config =
            launcher_config_json_with_devshell_name(canonical, Some(&fingerprint), &["flake.lock"]);
        assert_eq!(
            Workspace::launcher_config(&project),
            Some(expected_config),
            "root selector {configured:?} must write canonical {canonical:?} to the launcher configuration file"
        );
        assert_eq!(
            workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
            None,
            "root selector {configured:?} must not pass launcher configuration in the container environment"
        );
    }
}

#[test]
fn equivalent_root_selector_spellings_and_changed_name_reuse_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "moat", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial bare-name container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint.clone()),
        "bare-name container must record the container fingerprint"
    );
    workspace.arm_server_current(&project);
    workspace.clear_logs();

    for configured in ["./#moat", "./", "./#default"] {
        let output = workspace
            .command_with_moat_devshell_name_and_watch_files(&project, configured, &["flake.lock"])
            .run("moat-ctl should run");
        assert_success_with_states(
            &output,
            &[],
            &format!(
                "root selector {configured:?} with unchanged watch files must reuse the running container"
            ),
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "root selector {configured:?} must not realize the image; actual: {:?}",
            workspace.nix_store_calls()
        );
        assert!(
            workspace
                .podman_lifecycle_calls()
                .iter()
                .all(|call| call.first().map(String::as_str) != Some("create")),
            "root selector {configured:?} must not recreate the container; actual: {:?}",
            workspace.podman_lifecycle_calls()
        );
        workspace.clear_logs();
    }
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint),
        "reused container must keep its container fingerprint label"
    );
}

#[test]
fn invalid_root_selectors_fail_with_accepted_forms_before_tooling() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./#", &["flake.lock"])
        .run("moat-ctl should run");

    assert_failure(&output, "empty root selector name must be rejected");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_selector_error_describes_accepted_forms(&stderr, "invalid selector error");
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid selector must fail before invoking podman or nix-store"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid selector must fail before creating .nix-moat"
    );
}
