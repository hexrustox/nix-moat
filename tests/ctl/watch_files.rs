//! Watch-file fingerprinting and moat devshell name launcher configuration during container refresh.

use super::*;

#[test]
fn fresh_entry_passes_configured_moat_devshell_name_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_moat_devshell_name(&project, "my-moat")
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a custom moat devshell name should succeed",
    );
    let expected_config = launcher_config_json_with_devshell_name("my-moat", None, &[]);
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&format!("__NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured moat devshell name in launcher configuration; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "created container environment must record the configured moat devshell name"
    );
}

#[test]
fn fresh_entry_passes_watch_files_fingerprint_and_configured_name_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a custom moat devshell name and watch file should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint.clone()),
        "container label must record the fingerprint computed from the watch files only"
    );
    let expected_config = launcher_config_json_with_devshell_name(
        "my-moat",
        Some(&expected_fingerprint),
        &["flake.lock"],
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config.clone()),
        "created container environment must pass the configured name, watch-file fingerprint, and watch files"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&format!("__NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured name and watch-file fingerprint to the launcher; actual create args: {create:?}"
    );
}

#[test]
fn changing_only_moat_devshell_name_reuses_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);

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
        "initial watched container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint.clone()),
        "initial container must record the watch-file fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[],
        "changing only the moat devshell name should reuse the running container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "name-only change must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "changing only the moat devshell name must not stop, remove, or recreate the container"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint),
        "reused container must keep its watch-file fingerprint label"
    );
}

#[test]
fn unchanged_configured_moat_devshell_name_and_watch_files_reuse_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation with a configured moat devshell name should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "initial container must record the configured moat devshell name fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[],
        "keeping the moat devshell name and watch files unchanged should reuse the running container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "matching configured-name container reuse must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "unchanged name and watch files must leave the running container untouched"
    );
}

#[test]
fn empty_watch_files_with_configured_name_omit_fingerprint_and_always_recreate() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &[])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watch files with a configured moat devshell name must always recreate the container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "unconditional recreation with a configured moat devshell name must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_name_and_watch_files(
                "my-moat",
                &project,
                &container,
                None,
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &[],
            ),
            string_args(&["start", &container]),
        ],
        "empty watch files with a configured moat devshell name must stop, remove, recreate without a fingerprint label, and start"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "empty watch files must omit the fingerprint label regardless of the configured name"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json_with_devshell_name(
            "my-moat",
            None,
            &[]
        )),
        "empty watch files must pass an explicit empty fingerprint state and the configured name to the launcher"
    );
}

#[test]
fn fresh_entry_passes_all_configured_watch_files_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[
        ("a.lock", Some("alpha")),
        ("b.lock", Some("bravo")),
    ]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with multiple watch files should succeed",
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    let launcher_index = create
        .iter()
        .position(|arg| arg == "/bin/moat-launcher")
        .unwrap_or_else(|| panic!("create must select the launcher; actual args: {create:?}"));
    assert!(
        create[launcher_index + 1..].is_empty(),
        "launcher command must have no arguments; actual create args: {create:?}"
    );
    let expected_config = launcher_config_json(Some(&expected), &["b.lock", "a.lock", "a.lock"]);
    assert!(
        create.contains(&format!("__NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "launcher configuration must receive the authoritative fingerprint and every configured watch file in configured order; actual: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "container label must record the normalized fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "container environment must preserve configured watch-file order"
    );
}

#[test]
fn fresh_entry_serializes_json_special_characters_safely_in_launcher_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let watch_files = [
        "spaced name.lock",
        "quoted \"name\".lock",
        "back\\slash.lock",
        "naïve-日本語.lock",
    ];
    for (index, watch_file) in watch_files.iter().enumerate() {
        fs::write(project.join(watch_file), format!("content-{index}")).unwrap_or_else(|error| {
            panic!("watch file {watch_file:?} should be writable: {error}")
        });
    }
    let expected_fingerprint = expected_moat_dev_shell_fingerprint(&[
        ("back\\slash.lock", Some("content-2")),
        ("naïve-日本語.lock", Some("content-3")),
        ("quoted \"name\".lock", Some("content-1")),
        ("spaced name.lock", Some("content-0")),
    ]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &watch_files)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "JSON-special watch file paths should serialize safely into launcher configuration",
    );
    let expected_config = launcher_config_json(Some(&expected_fingerprint), &watch_files);
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .any(|call| call.contains(&format!("__NIX_MOAT_LAUNCHER_CONFIG={expected_config}"))),
        "create must pass a valid JSON environment value with escaped special characters"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "container environment must store the exact JSON launcher configuration"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint),
        "special-character watch files must fingerprint normally"
    );
}

#[test]
fn absolute_and_escaping_watch_paths_fail_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let cases = [
        ("/etc/passwd", "must be relative to the project root"),
        ("..", "escapes the project root"),
        ("../outside", "escapes the project root"),
        ("nested/../../outside", "escapes the project root"),
    ];

    for (watch_file, expected_detail) in cases {
        let output = workspace
            .command_with_watch_files(&project, &[watch_file])
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("watch path {watch_file:?} should be rejected"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("moat-ctl: invalid watch file path '{watch_file}': {expected_detail}\n"),
            "watch path {watch_file:?} error must name the path and rejection reason in standard format"
        );
    }

    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "invalid watch paths must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "invalid watch paths must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn missing_watch_file_fingerprints_with_existence_zero() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", None)]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "missing watch file should still be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "missing watch file must contribute path bytes and existence byte 0"
    );
}

#[test]
fn broken_watch_symlink_fingerprints_with_existence_zero() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    std::os::unix::fs::symlink("missing-target", project.join("broken.lock"))
        .expect("broken symlink should be creatable");
    let expected = expected_moat_dev_shell_fingerprint(&[("broken.lock", None)]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["broken.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "broken watch symlink should still be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "broken watch symlink must be fingerprinted as missing with existence byte 0"
    );
}

#[test]
fn symlink_to_watch_file_is_read_through() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("real.lock"), "lock-content").expect("watch target should be writable");
    std::os::unix::fs::symlink("real.lock", project.join("link.lock"))
        .expect("watch symlink should be creatable");
    let expected = expected_moat_dev_shell_fingerprint(&[("link.lock", Some("lock-content"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["link.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "symlinked watch file should fingerprint target content",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "watch symlink must fingerprint its configured path with the target file's content"
    );
}

#[test]
fn reordered_and_duplicate_watch_files_fingerprint_identically() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[
        ("a.lock", Some("alpha")),
        ("b.lock", Some("bravo")),
    ]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "reordered and duplicate watch files should be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "watch files must be deduplicated and sorted by raw path bytes before fingerprinting"
    );
}

#[test]
fn dot_prefixed_and_plain_watch_paths_remain_distinct() {
    let workspace = Workspace::new();
    let plain_project = workspace.create_project("plain");
    let dot_project = workspace.create_project("dot");
    fs::write(plain_project.join("a.lock"), "same").expect("plain watch file should be writable");
    fs::write(dot_project.join("a.lock"), "same").expect("dot watch file should be writable");
    let plain_container = expected_container_name("plain", &plain_project);
    let dot_container = expected_container_name("dot", &dot_project);
    let plain_expected = expected_moat_dev_shell_fingerprint(&[("a.lock", Some("same"))]);
    let dot_expected = expected_moat_dev_shell_fingerprint(&[("./a.lock", Some("same"))]);

    workspace.arm_ready_once(&plain_project);
    let plain_output = workspace
        .command_with_watch_files(&plain_project, &["a.lock"])
        .run("moat-ctl should run");
    workspace.arm_ready_once(&dot_project);
    let dot_output = workspace
        .command_with_watch_files(&dot_project, &["./a.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &plain_output,
        &[
            &format!("creating moat container '{plain_container}'"),
            "waiting for moat server",
        ],
        "plain watch path should be fingerprinted",
    );
    assert_success_with_states(
        &dot_output,
        &[
            &format!("creating moat container '{dot_container}'"),
            "waiting for moat server",
        ],
        "dot-prefixed watch path should be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&plain_container),
        Some(plain_expected),
        "plain watch path must fingerprint its configured bytes"
    );
    assert_eq!(
        workspace.container_label(&dot_container),
        Some(dot_expected),
        "dot-prefixed watch path must fingerprint its configured bytes"
    );
    assert_ne!(
        workspace.container_label(&plain_container),
        workspace.container_label(&dot_container),
        "a.lock and ./a.lock must remain distinct watch path strings"
    );
}

#[test]
fn directory_watch_path_fails_clearly_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    fs::create_dir(project.join("watched-dir")).expect("watched directory should be creatable");

    let output = workspace
        .command_with_watch_files(&project, &["watched-dir"])
        .run("moat-ctl should run");

    assert_failure(&output, "directory watch path must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid watch file 'watched-dir': is a directory\n",
        "directory watch path error must identify the path and directory rejection in standard format"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "directory watch path must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "directory watch path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn unreadable_watch_path_fails_clearly_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let secret = project.join("secret.lock");
    fs::write(&secret, "hidden").expect("unreadable watch file should be writable");
    fs::set_permissions(&secret, Permissions::from_mode(0o000))
        .expect("unreadable watch file should be chmod-able");
    if fs::read(&secret).is_ok() {
        // Privileged test runners can read mode-000 files, so permission denial
        // cannot be exercised in this environment.
        return;
    }

    let output = workspace
        .command_with_watch_files(&project, &["secret.lock"])
        .run("moat-ctl should run");

    assert_failure(&output, "unreadable watch path must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot read watch file 'secret.lock': "),
        "unreadable watch path error should identify the path and read failure; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "unreadable watch path must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "unreadable watch path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn empty_watch_files_always_recreate_existing_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watchFiles must always recreate an existing container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "unconditional recreation must realize the pinned image once"
    );
    let expected_podman_calls = vec![
        string_args(&["container", "exists", &container]),
        string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        string_args(&["stop", &container]),
        string_args(&["rm", &container]),
        string_args(&["load", "-i", IMAGE_PATH]),
        expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
        string_args(&["start", &container]),
    ];
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        expected_podman_calls,
        "empty watchFiles must stop, remove, recreate, and start without comparing labels"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "unconditionally recreated container must not carry a moat devshell fingerprint label"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "unconditionally recreated container must exist and be running"
    );

    workspace.clear_logs();
    workspace.arm_ready_once(&project);
    let second = workspace.command(&project).run("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watchFiles must recreate again even when the existing container has no fingerprint label",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "second unconditional recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        expected_podman_calls,
        "empty watchFiles must keep recreating label-less containers without inspecting labels"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "repeatedly recreated container must still omit the moat devshell fingerprint label"
    );
}

#[test]
fn reordered_or_duplicated_watch_files_reuse_matching_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");

    workspace.arm_ready_once(&project);
    let first_output = workspace
        .command_with_watch_files(&project, &["a.lock", "b.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    let second_output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[],
        "reordered and duplicated watch files should reuse the container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "matching container reuse must not realize the image; actual: {:?}",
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
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "reordered or duplicated watch files must not stop, remove, or recreate the matching container"
    );
}

#[test]
fn existing_running_container_with_missing_moat_dev_shell_fingerprint_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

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
        "missing moat devshell fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation must realize the pinned image once"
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
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "missing label must stop the running container, remove it, recreate it with the label, and start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must exist and be running"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the current moat devshell fingerprint"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "recreated container must carry the current options fingerprint"
    );
    assert_startup_socket_removed(&project, "recreation with missing label");
}

#[test]
fn existing_container_with_name_inclusive_fingerprint_is_recreated_once_and_refreshed() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let old_name_inclusive_fingerprint =
        "e172c48e72df5e0c6a63eda971d50450d0300200b06add1972b16aa0fcac8af1";
    let expected_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    assert_ne!(
        old_name_inclusive_fingerprint, expected_fingerprint,
        "the watch-file fingerprint must differ from the old name-inclusive fingerprint"
    );
    workspace.set_current_container(&container, true, old_name_inclusive_fingerprint);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "moat", &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &first,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "a container with a name-inclusive fingerprint must be recreated once",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint.clone()),
        "recreated container must record the watch-file fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "moat", &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[],
        "the refreshed container must be reused without further recreation",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reusing the refreshed container must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint),
        "refreshed container must keep the watch-file fingerprint label"
    );
}

#[test]
fn existing_running_container_with_old_moat_dev_shell_fingerprint_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label_for(&container, "nix-moat.watch-files-fingerprint", &expected);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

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
        "old fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the renamed fingerprint label"
    );
    assert_eq!(
        workspace.container_label_for(&container, "nix-moat.watch-files-fingerprint"),
        None,
        "recreated container must not carry the old fingerprint label"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must exist and be running"
    );
}

#[test]
fn existing_stopped_container_with_mismatching_moat_dev_shell_fingerprint_label_is_recreated_without_stop()
 {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("flake.lock should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("new-lock"))]);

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
        "mismatching moat devshell fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation of a stale stopped container must realize the image once"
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
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "stale stopped container must be removed without stop, then recreated and started"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the new moat devshell fingerprint"
    );
}

#[test]
fn changed_watch_file_content_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "version-1").expect("flake.lock should be writable");

    workspace.arm_ready_once(&project);
    let first_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    fs::write(project.join("flake.lock"), "version-2").expect("flake.lock should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-2"))]);
    workspace.arm_ready_once(&project);
    let second_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changed watch file content should trigger recreation",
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
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "changed watch file content must stop, remove, recreate, and start the running container"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the updated moat devshell fingerprint"
    );
}

#[test]
fn stop_failure_for_outdated_container_aborts_before_removal_or_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "stop failure for outdated container must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: recreating moat container '{container}'\nmoat-ctl: cannot stop outdated moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "stop failure must keep the recreating state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop failure must abort before removal, image work, or creation"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop failure must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain untouched after stop failure"
    );
    assert_startup_socket_removed(&project, "stop failure cleanup");
}

#[test]
fn remove_failure_for_outdated_container_aborts_before_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_RM", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "removal failure for outdated container must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: recreating moat container '{container}'\nmoat-ctl: cannot remove outdated moat container '{container}': 'podman' exited with status 1\nfake podman rm failure\n"
        ),
        "removal failure must keep the recreating state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "removal failure must abort before image work or creation"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "removal failure must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "container must remain stopped and unremoved after removal failure"
    );
    assert_startup_socket_removed(&project, "removal failure cleanup");
}
