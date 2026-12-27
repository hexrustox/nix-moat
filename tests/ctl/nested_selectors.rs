//! Nested-flake path selectors accepted by `moatDevShellName`.

use super::*;

#[test]
fn nested_selector_spellings_canonicalize_in_fingerprint_and_launcher_config() {
    for (configured, canonical) in [
        ("./sub", "./sub"),
        ("./sub#default", "./sub"),
        ("./sub/", "./sub"),
        ("./sub/.", "./sub"),
        ("./a/../sub", "./sub"),
        ("./sub#moat", "./sub#moat"),
        ("./nested/sub#my-moat", "./nested/sub#my-moat"),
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
            &format!("nested selector {configured:?} should be accepted"),
        );
        assert_eq!(
            workspace.container_label(&container),
            Some(fingerprint.clone()),
            "nested selector {configured:?} must fingerprint as canonical {canonical:?}"
        );
        let expected_config =
            launcher_config_json_with_devshell_name(canonical, Some(&fingerprint), &["flake.lock"]);
        assert_eq!(
            workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
            Some(expected_config),
            "nested selector {configured:?} must pass canonical {canonical:?} to the launcher"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end container lifecycle checks reuse, named target change, and path change"
)]
fn equivalent_nested_selector_spellings_reuse_container_and_changed_target_recreates() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let default_fingerprint =
        expected_moat_dev_shell_fingerprint("./sub", &[("flake.lock", Some("locked"))]);
    let named_fingerprint =
        expected_moat_dev_shell_fingerprint("./sub#moat", &[("flake.lock", Some("locked"))]);
    let other_fingerprint =
        expected_moat_dev_shell_fingerprint("./other", &[("flake.lock", Some("locked"))]);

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
        Some(default_fingerprint.clone()),
        "nested default container must record the canonical path fingerprint"
    );
    workspace.clear_logs();

    for configured in ["./sub#default", "./sub/", "./sub/.", "./a/../sub"] {
        let output = workspace
            .command_with_moat_devshell_name_and_watch_files(&project, configured, &["flake.lock"])
            .run("moat-ctl should run");
        assert_success_with_states(
            &output,
            &[],
            &format!("equivalent nested spelling {configured:?} must reuse the running container"),
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "equivalent nested spelling {configured:?} must not realize the image; actual: {:?}",
            workspace.nix_store_calls()
        );
        assert!(
            workspace
                .podman_lifecycle_calls()
                .iter()
                .all(|call| call.first().map(String::as_str) != Some("create")),
            "equivalent nested spelling {configured:?} must not recreate the container; actual: {:?}",
            workspace.podman_lifecycle_calls()
        );
    }
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let named = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./sub#moat", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &named,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing the nested selector name must recreate the container",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(named_fingerprint.clone()),
        "nested named container must record the canonical named path fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json_with_devshell_name(
            "./sub#moat",
            Some(&named_fingerprint),
            &["flake.lock"],
        )),
        "recreated nested named container must pass canonical path selector to the launcher"
    );
    assert_ne!(
        default_fingerprint, named_fingerprint,
        "changing the nested devshell name must change the fingerprint"
    );
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let other = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "./other", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &other,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing the nested selector path must recreate the container",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(other_fingerprint.clone()),
        "changed nested path container must record the new canonical fingerprint"
    );
    assert_ne!(
        named_fingerprint, other_fingerprint,
        "changing the nested path must change the fingerprint"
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
        assert!(
            stderr.contains("moatDevShellName")
                && stderr.contains("project-root-relative selector")
                && stderr.contains("'./'")
                && stderr.contains("'#<name>'"),
            "invalid selector {invalid:?} error must name moatDevShellName and describe accepted selector forms; actual: {stderr:?}"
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
