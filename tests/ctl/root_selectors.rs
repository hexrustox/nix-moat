//! Root-flake selector spellings accepted by `moatDevShellName`.

use super::*;

#[test]
fn root_selector_spellings_canonicalize_in_fingerprint_and_launcher_config() {
    for (configured, canonical) in [
        ("./#moat", "moat"),
        ("./#default", "default"),
        ("./", "default"),
        ("./#my-moat", "my-moat"),
    ] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        let fingerprint =
            expected_moat_dev_shell_fingerprint(canonical, &[("flake.lock", Some("locked"))]);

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
            Some(fingerprint.clone()),
            "root selector {configured:?} must fingerprint as canonical {canonical:?}"
        );
        let expected_config =
            launcher_config_json_with_devshell_name(canonical, Some(&fingerprint), &["flake.lock"]);
        assert_eq!(
            workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
            Some(expected_config),
            "root selector {configured:?} must pass canonical {canonical:?} to the launcher"
        );
    }
}

#[test]
fn equivalent_root_selector_spellings_reuse_container_and_changed_target_recreates() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let default_fingerprint =
        expected_moat_dev_shell_fingerprint("default", &[("flake.lock", Some("locked"))]);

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
        Some(moat_fingerprint.clone()),
        "bare-name container must record the canonical moat fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./#moat", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "equivalent root selector spelling must reuse the running container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "equivalent root selector spelling must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("create")),
        "equivalent root selector spelling must not recreate the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let third = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &third,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing the selector target from #moat to default must recreate the container",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_fingerprint.clone()),
        "default root selector must record the canonical default fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json_with_devshell_name(
            "default",
            Some(&default_fingerprint),
            &["flake.lock"],
        )),
        "recreated default-selector container must pass canonical default to the launcher"
    );
    assert_ne!(
        moat_fingerprint, default_fingerprint,
        "changing the selected devshell target must change the fingerprint"
    );
    workspace.clear_logs();

    let fourth = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./#default", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &fourth,
        &[],
        "explicit default root selector must reuse a default-selector container",
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("create")),
        "equivalent default selector spellings must not recreate the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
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
    assert!(
        stderr.contains("moatDevShellName")
            && stderr.contains("project-root-relative selector")
            && stderr.contains("'./'")
            && stderr.contains("'#<name>'"),
        "invalid selector error must name moatDevShellName and describe accepted selector forms; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid selector must fail before invoking podman or nix-store"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid selector must fail before creating .nix-moat"
    );
}
