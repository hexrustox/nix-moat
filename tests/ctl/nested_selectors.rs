//! Nested-flake path selectors accepted by `moatDevShellName`.

use super::*;
use crate::common::{
    NESTED_SELECTOR_CANONICALIZATION_CASES, assert_selector_error_describes_accepted_forms,
};

#[test]
fn nested_selector_spellings_canonicalize_in_launcher_config() {
    for &(configured, canonical) in NESTED_SELECTOR_CANONICALIZATION_CASES {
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
            &format!("nested selector {configured:?} should be accepted"),
        );
        assert_eq!(
            workspace.container_label(&container),
            Some(container_fingerprint),
            "nested selector {configured:?} must record the container fingerprint, not the watch-file fingerprint"
        );
        let expected_config =
            launcher_config_json_with_devshell_name(canonical, Some(&fingerprint), &["flake.lock"]);
        assert_eq!(
            Workspace::launcher_config(&project),
            Some(expected_config),
            "nested selector {configured:?} must write canonical {canonical:?} to the launcher configuration file"
        );
        assert_eq!(
            workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
            None,
            "nested selector {configured:?} must not pass launcher configuration in the container environment"
        );
    }
}

#[test]
fn equivalent_nested_selector_spellings_and_changed_selector_reuse_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./sub", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial nested default selector container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint.clone()),
        "nested default container must record the container fingerprint"
    );
    workspace.arm_server_current(&project);
    workspace.clear_logs();

    for configured in [
        "./sub#default",
        "./sub/",
        "./sub/.",
        "./a/../sub",
        "./sub#moat",
        "./other",
    ] {
        let output = workspace
            .command_with_moat_devshell_name_and_watch_files(&project, configured, &["flake.lock"])
            .run("moat-ctl should run");
        assert_success_with_states(
            &output,
            &[],
            &format!(
                "nested selector {configured:?} with unchanged watch files must reuse the running container"
            ),
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "nested selector {configured:?} must not realize the image; actual: {:?}",
            workspace.nix_store_calls()
        );
        assert!(
            workspace
                .podman_lifecycle_calls()
                .iter()
                .all(|call| call.first().map(String::as_str) != Some("create")),
            "nested selector {configured:?} must not recreate the container; actual: {:?}",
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
fn invalid_nested_selectors_fail_with_accepted_forms_before_tooling() {
    for invalid in [
        "/etc/flake",
        "../flake",
        "./../escape",
        "./sub/../../escape",
        "./sub#",
        "./sub#my.moat",
        "./sub#1moat",
        "./sub#moat#extra",
        ".",
    ] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        let output = workspace
            .command_with_moat_devshell_name_and_watch_files(&project, invalid, &["flake.lock"])
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("invalid nested selector {invalid:?} must be rejected"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_selector_error_describes_accepted_forms(
            &stderr,
            &format!("invalid selector {invalid:?} error"),
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "invalid selector {invalid:?} must fail before invoking podman or nix-store"
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "invalid selector {invalid:?} must fail before creating .nix-moat"
        );
        assert!(
            fs::read_dir(&workspace.state_dir)
                .expect("state directory should be readable")
                .next()
                .is_none(),
            "invalid selector {invalid:?} must fail before touching container state"
        );
    }
}
