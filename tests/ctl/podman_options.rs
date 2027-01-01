//! Podman creation options validation, forwarding, and freshness independence.

use super::*;

#[test]
fn forbidden_podman_create_options_fail_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let forbidden = [
        "--name",
        "--name=other-container",
        "--rm",
        "--rm=true",
        "--replace",
        "--replace=true",
    ];

    for option in forbidden {
        let output = workspace
            .command_with_podman_create_options(&project, &[option])
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("forbidden podman create option {option:?} should be rejected"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid podman create option '{option}': is not allowed because nix-moat manages moat container identity and persistence\n"
            ),
            "forbidden option error must name the rejected token in standard format"
        );
    }

    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "forbidden podman create options must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "forbidden podman create options must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn podman_create_options_are_forwarded_verbatim_in_order_between_managed_flags_and_labels() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let options = [
        "--env",
        "MESSAGE=hello world",
        "--device=/dev/null",
        "--add-host",
        "example.test:127.0.0.1",
    ];
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "allowed podman create options should be forwarded",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container)
                .options(&options)
                .build(),
            string_args(&["start", &container]),
        ],
        "consumer options must stay verbatim and ordered after base flags and before managed labels and image"
    );
    assert_eq!(
        workspace.container_label_for(&container, "nix-moat.options-fingerprint"),
        None,
        "container must not store an options fingerprint label"
    );
}

#[test]
fn podman_create_uses_project_root_as_working_directory_for_relative_option_paths() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/working-directory");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    let options = ["--env-file", "./.env"];

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_options(&nested, &[], &options)
        .run("moat-ctl should run");

    let context = "input: moat-ctl from nested directory with relative podman option path";
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        context,
    );
    let calls = workspace.podman_lifecycle_calls();
    let create = calls
        .iter()
        .find(|call| call.first().map(String::as_str) == Some("create"))
        .unwrap_or_else(|| panic!("{context}; expected podman create call; actual: {calls:?}"));
    let expected_create = ExpectedCreate::new(&project, &container)
        .options(&options)
        .build();
    assert_eq!(
        create, &expected_create,
        "{context}; expected podman create call {expected_create:?}; actual: {create:?}"
    );
    let create_cwd = workspace
        .podman_subcommand_cwd("create")
        .unwrap_or_else(|| panic!("{context}; expected fake podman to record create cwd"));
    assert_eq!(
        create_cwd,
        project.to_str().expect("project root should be UTF-8"),
        "{context}; expected podman create working directory {}; actual: {create_cwd:?}",
        project.display()
    );
}

#[test]
fn reordering_podman_create_options_recreates_container_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let first_options = ["--env", "A=1", "--env", "B=2"];
    let second_options = ["--env", "B=2", "--env", "A=1"];
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &moat_dev_shell_fingerprint);

    workspace.arm_ready_once(&project);
    let first_output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &first_options)
        .run("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial options creation should succeed",
    );
    let first_container_fingerprint = container_fingerprint_for_options(&first_options);
    assert_eq!(
        workspace.container_label(&container),
        Some(first_container_fingerprint),
        "initial container must carry the fingerprint of the configured option order"
    );
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let second_output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &second_options)
        .run("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "reordered podman create options must recreate the running container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreating for reordered options must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            ExpectedCreate::new(&project, &container)
                .options(&second_options)
                .build(),
            string_args(&["start", &container]),
        ],
        "reordered options must stop, remove, recreate with the new container fingerprint, and start"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint_for_options(&second_options)),
        "recreated container must carry the reordered-options container fingerprint"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must remain running"
    );
    cache.assert_intact("reordered options recreated container");
}

#[test]
fn existing_running_container_with_missing_legacy_options_label_is_reconciled() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "missing legacy options-fingerprint label must not trigger recreation",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reusing a container without a legacy options label must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
        ],
        "missing legacy options label must not alter the lifecycle decision"
    );
    assert!(
        workspace.container_running(&container),
        "reused container must remain running"
    );
}

#[test]
fn existing_running_container_with_mismatching_legacy_options_label_is_reconciled() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let options = ["--env", "MODE=selinux"];
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = container_fingerprint_for_options(&options);
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(&container, "nix-moat.options-fingerprint", &"0".repeat(64));
    workspace.arm_server_current(&project);

    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "mismatching legacy options-fingerprint label must not trigger recreation",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reusing a container with a mismatching legacy options label must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.container-fingerprint\"}}",
                &container,
            ]),
        ],
        "mismatching legacy options label must not alter the lifecycle decision"
    );
    assert!(
        workspace.container_running(&container),
        "reused container must remain running"
    );
}

#[test]
fn duplicated_or_respelled_podman_create_options_recreate_container() {
    let variants: [(&str, &[&str]); 2] = [
        ("duplicate option", &["--env", "--env", "A=1"]),
        ("respelled option", &["--env=A=1"]),
    ];
    let initial_options = ["--env", "A=1"];
    for (label, variant_options) in variants {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let container_fingerprint = container_fingerprint_for_options(&initial_options);
        workspace.set_current_container(&container, true, &container_fingerprint);
        let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);

        workspace.arm_ready_once(&project);
        let output = workspace
            .command_with_podman_create_options(&project, variant_options)
            .run("moat-ctl should run");

        assert_success_with_states(
            &output,
            &[
                &format!("recreating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("{label} must recreate the running container"),
        );
        assert_eq!(
            workspace.nix_store_calls(),
            vec![string_args(&["--realise", IMAGE_DRV])],
            "{label} must realize the pinned image once"
        );
        assert_eq!(
            workspace.container_label(&container),
            Some(container_fingerprint_for_options(variant_options)),
            "{label} must create a container with the new exact-options fingerprint"
        );
        cache.assert_intact(label);
    }
}

#[test]
fn changed_podman_create_options_recreate_container_and_preserve_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &moat_dev_shell_fingerprint);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "initial container must carry the container fingerprint"
    );
    cache.assert_intact("initial container creation");
    workspace.clear_logs();

    let options = ["--env", "MODE=changed"];
    workspace.arm_ready_once(&project);
    let second = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing Podman creation options must recreate the running container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreating for changed options must realize the pinned image once"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("changed options must recreate the container");
    assert!(
        create.contains(&"--env=MODE=changed".to_owned())
            || (create.contains(&"--env".to_owned())
                && create.contains(&"MODE=changed".to_owned())),
        "recreated container must pass the changed options; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_label_for(&container, "nix-moat.options-fingerprint"),
        None,
        "recreated container must not gain an options fingerprint label"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint_for_options(&options)),
        "recreated container must carry the changed-options container fingerprint"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must remain running"
    );
    cache.assert_intact("changed options recreation");
}
