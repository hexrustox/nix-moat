//! Container fingerprint freshness, legacy-label recreation, and host reconciliation behavior.

use super::*;

use crate::ctl_support::{ServerCommandStatus, ServerFailure};

#[test]
fn legacy_label_container_is_recreated_once_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let devshell_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &devshell_fingerprint);
    workspace.set_container_running(&container, true);
    workspace.set_container_label_for(
        &container,
        MOAT_DEV_SHELL_FINGERPRINT_LABEL,
        &devshell_fingerprint,
    );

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
        "a container carrying only the legacy label must be recreated once",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "legacy-label recreation must realize the pinned image once"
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
            ExpectedCreate::new(&project, &container).build(),
            string_args(&["start", &container]),
        ],
        "legacy-label recreation must stop, remove, recreate with the container fingerprint label, and start"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(default_container_fingerprint()),
        "recreated container must carry the container fingerprint label"
    );
    assert_eq!(
        workspace.container_label_for(&container, MOAT_DEV_SHELL_FINGERPRINT_LABEL),
        None,
        "recreated container must not carry the legacy devshell fingerprint label"
    );
    cache.assert_intact("legacy-label recreation");
    workspace.clear_logs();
    workspace.arm_server_current(&project);

    let second = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "the recreated container must be reused without a compatibility fallback",
    );
    assert!(
        !workspace
            .podman_lifecycle_calls()
            .iter()
            .any(|call| call.first().is_some_and(|arg| arg == "create")),
        "recreated container must not be recreated again"
    );
    cache.assert_intact("container reuse after legacy-label recreation");
}

#[test]
fn missing_container_fingerprint_label_recreates_container_once() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "a container without the container fingerprint label must be recreated once",
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("missing container fingerprint must recreate the container");
    assert!(
        create.iter().any(|arg| arg
            == &format!(
                "{CONTAINER_FINGERPRINT_LABEL}={}",
                default_container_fingerprint()
            )),
        "recreated container must be labelled with the current container fingerprint; actual create args: {create:?}"
    );
    assert!(
        !create
            .iter()
            .any(|arg| arg.contains(MOAT_DEV_SHELL_FINGERPRINT_LABEL)),
        "recreated container must not carry the legacy devshell fingerprint label; actual create args: {create:?}"
    );
}

#[test]
fn refresh_failure_reports_host_error_and_leaves_container_unchanged() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-content").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let launcher_stderr = b"  refusing cache preparation\n\xffraw\n".to_vec();
    workspace.arm_server_replies(
        &project,
        vec![ServerReply::Failed(ServerFailure::Command {
            program: "/bin/moat-launcher".to_owned(),
            status: ServerCommandStatus::Exited(1),
            stderr: launcher_stderr.clone(),
        })],
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "failed server refresh must fail the host entry without taking down the container",
    );
    let expected_stderr = [
        b"moat-ctl: cannot refresh moat devshell environment: '/bin/moat-launcher' exited with status 1\n".as_slice(),
        launcher_stderr.as_slice(),
    ]
    .concat();
    assert_eq!(
        output.stderr, expected_stderr,
        "cache-regeneration failure must report the command failure cause and preserve raw launcher stderr bytes verbatim"
    );
    let calls = workspace.podman_lifecycle_calls();
    assert_eq!(
        calls,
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
        "failed refresh must not stop, remove, or recreate the container; actual calls: {calls:?}"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "failed refresh must leave the old container running"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint),
        "failed refresh must leave the container fingerprint label unchanged"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "failed refresh must not realize the image"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(
            Some(&expected_moat_dev_shell_fingerprint(&[(
                "flake.lock",
                Some("new-content")
            )])),
            &["flake.lock"]
        )),
        "launcher configuration must be updated before requesting refresh"
    );
    assert_startup_socket_removed(&project, "failed refresh cleanup");
    let observations = workspace.server_observations();
    assert_eq!(
        observations.len(),
        1,
        "failed refresh must send one control request"
    );
    assert_eq!(
        observations[0].desired_fingerprint,
        Some(expected_moat_dev_shell_fingerprint(&[(
            "flake.lock",
            Some("new-content")
        )])),
        "failed refresh must request the current moat devshell fingerprint"
    );
}

#[test]
fn refresh_failure_reports_plain_detail_and_signal_causes() {
    let cases = [
        (
            "plain detail",
            ServerFailure::Detail(
                "cannot run '/bin/moat-launcher': No such file or directory".to_owned(),
            ),
            "moat-ctl: cannot refresh moat devshell environment: cannot run '/bin/moat-launcher': No such file or directory\n",
        ),
        (
            "signal termination",
            ServerFailure::Command {
                program: "/bin/moat-launcher".to_owned(),
                status: ServerCommandStatus::Signaled(9),
                stderr: Vec::new(),
            },
            "moat-ctl: cannot refresh moat devshell environment: '/bin/moat-launcher' terminated by signal 9\n",
        ),
    ];
    for (label, failure, expected) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "new-content")
            .expect("watch file should be writable");
        workspace.set_current_container(&container, true, &default_container_fingerprint());
        workspace.arm_server_replies(&project, vec![ServerReply::Failed(failure)]);

        let output = workspace
            .command_with_watch_files(&project, &["flake.lock"])
            .run(&format!("{label}: moat-ctl should run"));

        assert_failure(
            &output,
            &format!("{label}: refresh failure must fail host entry"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            expected,
            "{label}: refresh failure must render the structured cause"
        );
    }
}

#[test]
fn active_startup_listener_rejects_concurrent_reconciliation_before_writes_or_refresh() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let config_path = Workspace::launcher_config_path(&project);
    fs::write(&config_path, "existing launcher configuration")
        .expect("existing launcher configuration should be writable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject concurrent running server reconciliation",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "concurrent reconciliation must report the lock failure"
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
        "concurrent reconciliation must fail before mutating the container"
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("launcher config should remain readable"),
        "existing launcher configuration",
        "concurrent reconciliation must not write launcher configuration before acquiring the lock"
    );
    assert!(
        workspace.server_observations().is_empty(),
        "concurrent reconciliation must not send a control request"
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "failed reconciliation must not remove another process's active startup socket"
    );
    drop(listener);
}

#[test]
fn image_reference_spelling_does_not_recreate_current_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_server_current(&project);

    let output = workspace
        .command_with_config(
            &project,
            "registry.example.invalid/renamed-tag:other-spelling",
            IMAGE_PATH,
            IMAGE_DRV,
            &[],
            &[],
        )
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "image reference spelling must not make a current container stale",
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
        "image reference spelling must not trigger stop, remove, or recreate"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "image reference spelling must not realize the image"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(container_fingerprint),
        "container fingerprint must remain unchanged across image reference spelling"
    );
}

#[test]
fn incompatible_server_protocol_fails_with_manual_teardown_hint_before_control_request() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.arm_incompatible_server(&project, 2);

    let output = workspace.command(&project).run("moat-ctl should run");

    assert_failure(
        &output,
        "incompatible moat server must fail reconciliation without mutating container",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: cannot reconcile moat server '.nix-moat/server.sock': ",
            "moat server protocol version 2 does not match moat-ctl version 3\n",
            "moat-ctl: hint: perform manual teardown to update the moat server\n",
        ),
        "incompatible server must keep the existing manual-teardown hint"
    );
    assert!(
        workspace.server_observations().is_empty(),
        "host must not send unsupported control frames to an incompatible server"
    );
    assert!(
        !workspace
            .podman_lifecycle_calls()
            .iter()
            .any(|call| matches!(
                call.first().map(String::as_str),
                Some("stop" | "rm" | "create")
            )),
        "incompatible server reconciliation must not mutate the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "incompatible server reconciliation must not realize the image"
    );
}

#[test]
fn forwarded_moat_invocation_performs_no_freshness_checks_or_refresh() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_current_container(&container, false, &"0".repeat(64));
    let moat_bin = env!("CARGO_BIN_EXE_moat");

    let output = workspace
        .base_command_with_program(Path::new(moat_bin), &project)
        .args(["true"])
        .env("__NIX_MOAT_CLIENT_CONFIG", r#"{"forwardEnv":[]}"#)
        .env("__NIX_MOAT_PROJECT_ROOT", &project)
        .run("moat should fail to connect to absent server");

    assert_eq!(
        output.status.code(),
        Some(1),
        "moat forwarding with absent server must exit 1; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "moat forwarding failure must not write to stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat: cannot connect to socket '.nix-moat/server.sock': ")
            && stderr.contains("No such file or directory")
            && stderr.ends_with("moat: hint: start the host devshell to launch the moat server\n"),
        "moat must connect directly to the command socket without reading launcher configuration; actual stderr: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "forwarded moat invocation must not run freshness checks or image evaluation; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        None,
        "forwarded moat invocation must not write launcher configuration"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "forwarded moat invocation must not create runtime state"
    );
}
