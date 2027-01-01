//! Watch-file fingerprinting, launcher configuration handoff, and in-place server refresh.

use super::*;

#[test]
fn fresh_entry_writes_configured_watch_files_and_fingerprint_to_launcher_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    let expected_fingerprint = expected_moat_dev_shell_fingerprint(&[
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
        "fresh entry with watch files should create and start the container",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "container label must record the container fingerprint, not the watch-file fingerprint"
    );
    assert_eq!(
        workspace.container_label_for(&container, MOAT_DEV_SHELL_FINGERPRINT_LABEL),
        None,
        "fresh entry must not write the removed devshell fingerprint container label"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&expected_fingerprint),
            &["b.lock", "a.lock", "a.lock"]
        )),
        "launcher configuration must preserve configured watch-file order and the normalized devshell fingerprint"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains("__NIX_MOAT_LAUNCHER_CONFIG")),
        "create must not pass launcher configuration in the container environment; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "__NIX_MOAT_LAUNCHER_CONFIG"),
        None,
        "created container must not record launcher configuration in its environment"
    );
}

#[test]
fn watch_file_existence_content_and_symlinks_determine_the_devshell_fingerprint() {
    type WatchFileCase = (
        &'static str,
        Box<dyn Fn(&Path)>,
        Vec<(&'static str, Option<&'static str>)>,
    );
    let workspace = Workspace::new();
    let cases: Vec<WatchFileCase> = vec![
        (
            "missing watch file",
            Box::new(|_project| {}),
            vec![("flake.lock", None)],
        ),
        (
            "broken watch symlink",
            Box::new(|project| {
                std::os::unix::fs::symlink("missing-target", project.join("flake.lock"))
                    .expect("broken symlink should be creatable");
            }),
            vec![("flake.lock", None)],
        ),
        (
            "symlink to regular file",
            Box::new(|project| {
                fs::write(project.join("real.lock"), "lock-content")
                    .expect("watch target should be writable");
                std::os::unix::fs::symlink("real.lock", project.join("flake.lock"))
                    .expect("watch symlink should be creatable");
            }),
            vec![("flake.lock", Some("lock-content"))],
        ),
    ];

    for (index, (label, setup, entries)) in cases.into_iter().enumerate() {
        let project = workspace.create_project(&format!("project-{index}"));
        setup(&project);
        let container = expected_container_name(&format!("project-{index}"), &project);
        let expected = expected_moat_dev_shell_fingerprint(&entries);
        workspace.arm_ready_once(&project);
        let output = workspace
            .command_with_watch_files(&project, &["flake.lock"])
            .run(&format!("{label}: moat-ctl should run"));
        assert_success_with_states(
            &output,
            &[
                &format!("creating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("{label} must set up the container"),
        );
        assert_eq!(
            Workspace::launcher_config(&project),
            Some(launcher_config_json(Some(&expected), &["flake.lock"])),
            "{label} must write the expected devshell fingerprint to launcher configuration"
        );
    }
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
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&expected_fingerprint),
            &watch_files
        )),
        "launcher configuration must store the exact JSON with escaped special characters"
    );
}

#[test]
fn absolute_escaping_and_invalid_watch_paths_fail_before_invoking_tools() {
    let cases = [
        ("/etc/passwd", "must be relative to the project root"),
        ("..", "escapes the project root"),
        ("../outside", "escapes the project root"),
        ("nested/../../outside", "escapes the project root"),
    ];
    for (watch_file, expected_detail) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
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
            "watch path {watch_file:?} error must name the path and rejection reason"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "invalid watch path {watch_file:?} must fail before invoking tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "invalid watch path {watch_file:?} must fail before filesystem work"
        );
    }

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
        "directory watch path error must identify the path and rejection"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "directory watch path must fail before invoking tools"
    );

    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let secret = project.join("secret.lock");
    fs::write(&secret, "hidden").expect("unreadable watch file should be writable");
    fs::set_permissions(&secret, Permissions::from_mode(0o000))
        .expect("unreadable watch file should be chmod-able");
    if fs::read(&secret).is_ok() {
        return;
    }
    let output = workspace
        .command_with_watch_files(&project, &["secret.lock"])
        .run("moat-ctl should run");
    assert_failure(&output, "unreadable watch path must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot read watch file 'secret.lock': "),
        "unreadable watch path error should identify path and read failure; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unreadable watch path must fail before invoking tools"
    );
}

#[test]
fn reordered_and_duplicate_watch_files_reuse_container_and_reconcile_current_server() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[
        ("a.lock", Some("alpha")),
        ("b.lock", Some("bravo")),
    ]);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["a.lock", "b.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();
    workspace.arm_server_current(&project);

    let second = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[],
        "reordered and duplicated watch files must reconcile silently without recreating",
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
        "reordered or duplicated watch files must not stop, remove, or recreate the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reordered watch files must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&fingerprint),
            &["b.lock", "a.lock", "a.lock"]
        )),
        "launcher configuration must update to the configured order while preserving the devshell fingerprint"
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "reordered watch files must reconcile the running server once"
    );
    assert_eq!(
        observations[0].desired_fingerprint,
        Some(fingerprint),
        "reordered watch files with identical content must request the same devshell fingerprint"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "reused container must keep its container fingerprint label"
    );
}

#[test]
fn changed_watch_file_content_refreshes_running_server_without_recreating_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "version-1").expect("flake.lock should be writable");
    let old_fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-1"))]);
    let cache = seed_devshell_cache(&project, &old_fingerprint);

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
    let marker = workspace
        .state_dir
        .join(&container)
        .join("filesystem-marker");
    fs::write(&marker, "preserved").expect("container marker should be writable");
    workspace.clear_logs();

    fs::write(project.join("flake.lock"), "version-2").expect("flake.lock should be writable");
    let new_fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-2"))]);
    workspace.arm_server_replies(&project, vec![ServerReply::RefreshAccepted]);
    let second = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &second,
        &["waiting for moat server"],
        "changed watch file content must refresh the running server in place",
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
        "changed watch files must not stop, remove, load, or recreate the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "changed watch files must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "changed watch files must reconcile the running server once"
    );
    assert_eq!(
        observations[0].desired_fingerprint,
        Some(new_fingerprint.clone()),
        "host must request the refreshed devshell fingerprint"
    );
    assert_eq!(
        observations[0].client_version, 3,
        "host control exchange must use forwarding protocol version 3"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&new_fingerprint),
            &["flake.lock"]
        )),
        "launcher configuration must hold the refreshed fingerprint before refresh"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "container fingerprint label must remain unchanged across watch-file refresh"
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("container marker should remain readable"),
        "preserved",
        "watch-file refresh must preserve container filesystem state"
    );
    cache.assert_intact("watch-file refresh");
    assert_startup_socket_removed(&project, "watch-file refresh");
}

#[test]
fn refresh_accepted_after_ready_observed_does_not_print_waiting_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-content").expect("flake.lock should be writable");
    workspace.set_current_container(&container, true, &default_container_fingerprint());
    workspace.arm_server_replies(
        &project,
        vec![ServerReply::RefreshAcceptedWithReadyBeforeResponse],
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "",
        "readiness already observed before the refresh response must not announce a wait that will not happen",
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "refresh reconciliation must send one control request"
    );
    assert_eq!(
        observations[0].desired_fingerprint,
        Some(expected_moat_dev_shell_fingerprint(&[(
            "flake.lock",
            Some("new-content")
        )])),
        "refresh reconciliation must request the current moat devshell fingerprint"
    );
}

#[test]
fn cache_miss_refresh_relays_launcher_state_before_waiting_for_server() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-content").expect("flake.lock should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_replies(
        &project,
        vec![ServerReply::RefreshAcceptedWithLauncherState(
            "generating moat devshell cache".to_owned(),
        )],
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &output,
        "moat-launcher: generating moat devshell cache\nmoat-ctl: waiting for moat server\n",
        "cache-miss refresh must relay launcher state before printing waiting after confirmation",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "host-driven refresh must not realize the image"
    );
}

#[test]
fn empty_watch_files_create_current_container_and_refresh_server_without_recreating() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_for("shell-hook", &project, &[])
        .run("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with no watch files must create a container with the container fingerprint",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "no watch files must still record the container fingerprint label"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(None, &[])),
        "no watch files must write an explicit empty devshell fingerprint state"
    );
    workspace.clear_logs();

    workspace.arm_server_replies(
        &project,
        vec![ServerReply::RefreshAcceptedWithLauncherState(
            "generating moat devshell cache".to_owned(),
        )],
    );
    let second = workspace
        .command_for("shell-hook", &project, &[])
        .run("moat-ctl should run");

    assert_success_with_stderr(
        &second,
        "moat-launcher: generating moat devshell cache\nmoat-ctl: waiting for moat server\n",
        "no watch files must regenerate the cache and refresh the running server without recreating",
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
        "no watch files must not recreate the current container"
    );
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "no watch files must reconcile the server"
    );
    assert_eq!(
        observations[0].desired_fingerprint, None,
        "no watch files must request the Empty devshell fingerprint state"
    );
}

#[test]
fn launcher_config_is_written_atomically_before_creating_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let expected_config = launcher_config_json(Some(&fingerprint), &["flake.lock"]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: container creation failure after launcher configuration write; expected: create failure",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(expected_config),
        "launcher configuration must be written before create fails"
    );
    assert_no_launcher_config_staging_files(&project);
    assert!(!workspace.container_exists(&container));
}

#[test]
fn launcher_config_is_written_atomically_before_starting_existing_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    let expected_config = launcher_config_json(Some(&fingerprint), &["flake.lock"]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_START", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: container start failure after launcher configuration write; expected: start failure",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(expected_config),
        "launcher configuration must be written before start fails"
    );
    assert_no_launcher_config_staging_files(&project);
    assert!(workspace.container_exists(&container) && !workspace.container_running(&container));
}

#[test]
fn launcher_config_is_replaced_atomically_before_recreating_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("flake.lock should be writable");
    workspace.set_current_container(&container, true, &"0".repeat(64));
    fs::create_dir_all(project.join(".nix-moat")).expect("moat directory should be creatable");
    fs::write(
        Workspace::launcher_config_path(&project),
        "stale launcher configuration content that must be replaced",
    )
    .expect("stale launcher configuration should be writable");
    let expected = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("new-lock"))]);
    let expected_config = launcher_config_json(Some(&expected), &["flake.lock"]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: outdated container stop failure after launcher configuration write; expected: stop failure",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(expected_config),
        "launcher configuration must be replaced before recreating a stale container"
    );
    assert_no_launcher_config_staging_files(&project);
    assert!(workspace.container_exists(&container) && workspace.container_running(&container));
}

#[test]
fn launcher_config_write_failure_aborts_before_container_creation_and_cleans_staging_files() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let config_path = Workspace::launcher_config_path(&project);
    fs::create_dir_all(&config_path)
        .expect("directory blocking launcher configuration publish should be creatable");
    fs::write(config_path.join("occupied"), "occupied")
        .expect("blocking directory entry should be writable");

    let output = workspace.command(&project).run("moat-ctl should run");

    assert_failure(
        &output,
        "input: launcher configuration publish failure; expected: moat-ctl failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-ctl: cannot publish launcher configuration file '{}': ",
        config_path.display()
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "input: launcher configuration publish failure; expected prefix {expected_prefix:?}; actual stderr: {stderr:?}"
    );
    assert_no_launcher_config_staging_files(&project);
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "launcher configuration publish failure must occur before container mutation"
    );
    assert_eq!(workspace.nix_store_calls(), Vec::<Vec<String>>::new());
    assert!(!workspace.container_exists(&container));
    assert_startup_socket_removed(&project, "launcher configuration publish failure cleanup");
}

fn assert_no_launcher_config_staging_files(project: &Path) {
    let moat_dir = project.join(".nix-moat");
    let staging: Vec<String> = fs::read_dir(&moat_dir)
        .unwrap_or_else(|error| panic!("moat directory {moat_dir:?} should be readable: {error}"))
        .filter_map(|entry| {
            let name = entry
                .expect("moat directory entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned();
            name.contains(".staging-").then_some(name)
        })
        .collect();
    assert!(
        staging.is_empty(),
        "input: project {}; expected no launcher configuration staging files; actual: {staging:?}",
        project.display()
    );
}
