//! Podman creation options validation, forwarding, and fingerprint refresh.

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
    let expected_fingerprint = expected_options_fingerprint(&options);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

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
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &options,
                &expected_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "consumer options must stay verbatim and ordered after base flags and before managed labels and image"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_fingerprint),
        "container must store the length-prefixed options fingerprint label"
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
    let expected_fingerprint = expected_options_fingerprint(&options);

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
    assert_eq!(
        create,
        &expected_create_call_with_watch_files(
            &project,
            &container,
            None,
            &options,
            &expected_fingerprint,
            &[],
        ),
        "{context}; relative option should be forwarded verbatim with verbatim options fingerprint"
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
fn reordering_podman_create_options_changes_fingerprint_and_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let first_options = ["--env", "A=1", "--env", "B=2"];
    let second_options = ["--env", "B=2", "--env", "A=1"];
    let first_fingerprint = expected_options_fingerprint(&first_options);
    let second_fingerprint = expected_options_fingerprint(&second_options);
    assert_ne!(
        first_fingerprint, second_fingerprint,
        "reordering options must change the expected fingerprint"
    );
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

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
        "reordered podman create options should recreate the container",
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
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &second_options,
                &second_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "reordered options must stop, remove, recreate in new order, and start the running container"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(second_fingerprint),
        "recreated container must carry the reordered options fingerprint"
    );
}

#[test]
fn existing_running_container_with_missing_options_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label(&container, &moat_dev_shell_fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "missing options-fingerprint label should trigger recreation",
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
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "missing options label must stop, remove, recreate with the label, and start the container"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "recreated container must carry the current options fingerprint"
    );
}

#[test]
fn existing_running_container_with_mismatching_options_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let options = ["--env", "MODE=selinux"];
    let expected_fingerprint = expected_options_fingerprint(&options);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_running_with_labels(
        &container,
        true,
        &moat_dev_shell_fingerprint,
        &"0".repeat(64),
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "mismatching options-fingerprint label should trigger recreation",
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
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &options,
                &expected_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "mismatching options label must recreate the running container with new options"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_fingerprint),
        "recreated container must carry the current options fingerprint"
    );
}

#[test]
fn changed_podman_create_options_recreate_container_without_discarding_cached_devshell() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);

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
        Some(combined_fingerprint.clone()),
        "initial container must carry the combined fingerprint keying the seeded cache"
    );
    cache.assert_intact("initial container creation");
    workspace.clear_logs();

    let options = ["--env", "MODE=changed"];
    let expected_options = expected_options_fingerprint(&options);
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
        "changing only Podman creation options should recreate the container",
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_options),
        "recreated container must carry the updated options fingerprint"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(combined_fingerprint),
        "options-only recreation must keep the combined moat devshell fingerprint unchanged"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must be running"
    );
    cache.assert_intact("options-triggered container recreation");
}
