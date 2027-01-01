//! Server-start handshake waiting, frame handling, and socket cleanup.

use super::*;

use crate::harness::assert_no_podman_wait_call;

fn spawn_ctl_waiting_for_startup_socket(
    command: &PreparedCommand<'_>,
    project: &Path,
    context: &str,
) -> RunningChild {
    let mut command = command.build();
    let child = RunningChild::spawn(&mut command, context);
    wait_for_startup_socket(project, context);
    child
}

fn create_stale_startup_socket(project: &Path, context: &str) {
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).unwrap_or_else(|error| {
        panic!("{context}: input: project {project:?}; expected: .nix-moat creation success; actual error: {error}")
    });
    let socket_path = project.join(STARTUP_SOCKET_PATH);
    let socket_path_c = CString::new(socket_path.as_os_str().as_bytes()).unwrap_or_else(|error| {
        panic!("{context}: input: socket path {socket_path:?}; expected: no interior NUL bytes; actual error: {error}")
    });
    // SAFETY: `socket_path_c` is a valid NUL-terminated path to an absent file
    // in the test's project directory. `S_IFSOCK` creates an unbound Unix
    // socket inode without opening a listening descriptor that a concurrently
    // spawned test child could inherit across fork; `mknod` ignores `dev` for
    // socket nodes.
    let created = unsafe { libc::mknod(socket_path_c.as_ptr(), libc::S_IFSOCK | 0o600, 0) };
    if created != 0 {
        let error = std::io::Error::last_os_error();
        panic!(
            "{context}: input: socket path {socket_path:?}; expected: stale socket creation success; actual error: {error}"
        );
    }
    let metadata = fs::symlink_metadata(&socket_path).unwrap_or_else(|error| {
        panic!("{context}: input: stale socket path {socket_path:?}; expected: metadata success; actual error: {error}")
    });
    assert!(
        metadata.file_type().is_socket(),
        "{context}: input: stale socket creation; expected: {socket_path:?} to be a socket; actual file type: {:?}",
        metadata.file_type()
    );
}

fn wait_for_file_ending_with(path: &Path, expected_suffix: &str, context: &str) {
    let wait_context = format!(
        "{context}: input: captured file {path:?}; expected: ends with {expected_suffix:?}"
    );
    wait_until_default(Duration::from_millis(5), &wait_context, || {
        let contents = fs::read_to_string(path).unwrap_or_else(|error| {
            panic!("{context}: input: captured file {path:?}; expected: readable; actual error: {error}")
        });
        if contents.ends_with(expected_suffix) {
            Ok(())
        } else {
            Err(format!("captured file contents: {contents:?}"))
        }
    });
}

#[test]
fn container_exit_before_readiness_fails_with_container_status_and_log_hint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: container exit status 17 before readiness; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: container exit status 17 before readiness; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    let calls = workspace.podman_calls();
    assert_eq!(
        calls.last().cloned(),
        Some(string_args(&["wait", &container])),
        "input: container exit status 17; expected last podman call: wait {container}; actual calls: {calls:?}"
    );
    assert_startup_socket_removed(&project, "early container exit cleanup");
}

#[test]
fn container_exit_during_recreation_fails_with_container_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_current_container(&container, true, &"0".repeat(64));

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "23")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: container exit status 23 during recreate; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: recreating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 23 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: container exit status 23 during recreate; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    let calls = workspace.podman_calls();
    assert_eq!(
        calls.last().cloned(),
        Some(string_args(&["wait", &container])),
        "input: container exit status 23 during recreate; expected last podman call: wait {container}; actual calls: {calls:?}"
    );
    assert_startup_socket_removed(&project, "recreate early exit cleanup");
}

#[test]
fn container_exit_during_labeled_stopped_start_fails_with_container_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "42")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: container exit status 42 during labeled stopped start; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: starting moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 42 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: container exit status 42 during labeled stopped start; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    let calls = workspace.podman_calls();
    assert_eq!(
        calls.last().cloned(),
        Some(string_args(&["wait", &container])),
        "input: container exit status 42 during labeled stopped start; expected last podman call: wait {container}; actual calls: {calls:?}"
    );
    assert_startup_socket_removed(&project, "labeled stopped start early exit cleanup");
}

#[test]
fn podman_wait_command_failure_reports_command_diagnostic_without_container_status() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let raw_stderr = "Error: wait failed\n";

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_WAIT", "1")
        .env("FAKE_PODMAN_FAIL_STATUS", "125")
        .env("FAKE_PODMAN_FAIL_STDERR", raw_stderr)
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: podman wait command failure status 125; expected: failure diagnostic",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: 'podman' exited with status 125\n{raw_stderr}"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: podman wait command failure status 125 with stderr {raw_stderr:?}; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    let calls = workspace.podman_calls();
    assert_eq!(
        calls.last().cloned(),
        Some(string_args(&["wait", &container])),
        "input: podman wait command failure; expected last podman call: wait {container}; actual calls: {calls:?}"
    );
    assert_startup_socket_removed(&project, "podman wait failure cleanup");
}

#[test]
fn podman_wait_spawn_failure_reports_wait_diagnostic_without_container_status() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .path_mode(PathMode::Isolated)
        .env("FAKE_PODMAN_REMOVE_AFTER_START", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "input: podman wait spawn missing after startup; expected: failure diagnostic",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: "
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "input: podman wait spawn failure; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("No such file or directory"),
        "input: podman wait spawn failure; expected stderr containing 'No such file or directory'; actual: {stderr:?}"
    );
    assert!(
        !stderr.contains("before the server-start handshake") && !stderr.contains("hint:"),
        "input: podman wait spawn failure; expected stderr without container exit status or logs hint; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "podman wait spawn failure cleanup");
}

#[test]
fn readiness_terminates_and_reaps_blocked_wait_process_and_completes_open_peer_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "readiness wait cleanup",
    );
    let wait_pid = workspace.wait_for_container_wait(&container, "readiness wait cleanup");
    let early_status = child.try_wait().unwrap_or_else(|error| {
        panic!("readiness wait cleanup: expected moat-ctl status readable; actual error: {error}")
    });
    assert!(
        early_status.is_none(),
        "input: running container and open peer before readiness; expected moat-ctl still blocked; actual status: {early_status:?}"
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(SERVER_READY_FRAME),
        "open-peer readiness frame",
    );
    let output = child.wait("readiness wait cleanup completion");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: ready frame with peer left open; expected success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container, &workspace.default_path());
    assert_eq!(
        stdout, expected_stdout_text,
        "input: open-peer readiness frame; expected stdout: {expected_stdout_text:?}; actual: {stdout:?}"
    );
    let calls = workspace.podman_calls();
    assert_eq!(
        calls.last().cloned(),
        Some(string_args(&["wait", &container])),
        "input: readiness after blocked wait; expected last podman call: wait {container}; actual calls: {calls:?}"
    );
    wait_for_process_exit(wait_pid, "readiness wait cleanup");
    assert_startup_socket_removed(&project, "readiness wait cleanup");
}

#[test]
fn running_container_without_readiness_is_not_timed_out() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "no readiness timeout",
    );
    let wait_pid = workspace.wait_for_container_wait(&container, "no readiness timeout");

    // One workflow: drive moat-ctl past its bounded handshake read timeout
    // with a silent probe, then observe that it still waits for readiness.
    let mut silent_probe = connect_startup_socket(&project).unwrap_or_else(|error| {
        panic!(
            "no readiness timeout: expected startup socket connect success; actual error: {error}"
        )
    });
    silent_probe
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap_or_else(|error| {
            panic!("no readiness timeout: expected probe read timeout configuration success; actual error: {error}")
        });
    let mut probe_byte = [0_u8; 1];
    let probe_read = silent_probe.read(&mut probe_byte).unwrap_or_else(|error| {
        panic!("no readiness timeout: expected silent probe EOF after read timeout; actual error: {error}")
    });
    assert_eq!(
        probe_read, 0,
        "input: silent startup probe; expected moat-ctl to close it after read timeout with 0 bytes; actual: read {probe_read} bytes"
    );
    let status_while_running = child.try_wait().unwrap_or_else(|error| {
        panic!("no readiness timeout: expected child status readable; actual error: {error}")
    });
    assert!(
        status_while_running.is_none(),
        "input: running container without readiness; expected moat-ctl still running with no status; actual status: {status_while_running:?}"
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::Ready,
        "delayed readiness frame",
    );
    let output = child.wait("delayed readiness completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: silent probe then delayed ready frame; expected: success states",
    );
    wait_for_process_exit(wait_pid, "delayed readiness wait cleanup");
    assert_startup_socket_removed(&project, "delayed readiness wait cleanup");
}

#[test]
fn ctl_waits_for_server_ready_frame_and_ignores_empty_probe_connections() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "waiting for handshake",
    );
    let early_status = child.try_wait().unwrap_or_else(|error| {
        panic!("waiting for handshake: expected moat-ctl status readable; actual error: {error}")
    });
    assert!(
        early_status.is_none(),
        "input: no probe or readiness yet; expected moat-ctl blocked with no status; actual status: {early_status:?}"
    );

    workspace.step_handshake(&project, HandshakeReaction::IgnoreProbe, "empty probe");
    let status_after_probe = child.try_wait().unwrap_or_else(|error| {
        panic!("waiting for handshake: expected moat-ctl status readable; actual error: {error}")
    });
    assert!(
        status_after_probe.is_none(),
        "input: empty probe connection; expected moat-ctl still blocked with no status; actual status: {status_after_probe:?}"
    );

    workspace.step_handshake(&project, HandshakeReaction::Ready, "server ready frame");
    let output = child.wait("handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: probe then ready frame; expected success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container, &workspace.default_path());
    assert_eq!(
        stdout, expected_stdout_text,
        "input: probe then ready frame; expected stdout: {expected_stdout_text:?}; actual: {stdout:?}"
    );
    assert_startup_socket_removed(&project, "completed handshake");
}

#[test]
fn ctl_processes_queued_probe_and_readiness_reactions_in_order() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.arm_reactions(
        &project,
        [
            HandshakeReaction::IgnoreProbe,
            HandshakeReaction::HoldSilent,
            HandshakeReaction::Ready,
        ],
    );

    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: queued probe, silent hold, then ready reaction; expected: success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container, &workspace.default_path());
    assert_eq!(
        stdout, expected_stdout_text,
        "input: probe, silent hold, then ready reaction; expected stdout: {expected_stdout_text:?}; actual: {stdout:?}"
    );
    assert_startup_socket_removed(&project, "queued handshake reactions");
}

#[test]
fn ctl_accepts_ready_frame_even_when_peer_stays_open() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "open-peer handshake",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(SERVER_READY_FRAME),
        "open-peer readiness frame",
    );
    let output = child.wait("open-peer handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: ready frame with peer left open; expected: success states without waiting for peer close",
    );
    assert_startup_socket_removed(&project, "open-peer handshake");
}

#[test]
fn ctl_rejects_unknown_startup_handshake_frame_kind() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "unknown handshake kind",
    );
    let wait_pid = workspace.wait_for_container_wait(&container, "unknown handshake kind");
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(vec![0x03]),
        "unknown frame kind",
    );
    let output = child.wait("unknown handshake kind failure");

    assert_failure(
        &output,
        "input: unknown handshake frame kind 0x03; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': unknown frame kind 0x03\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: unknown handshake frame kind 0x03; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    wait_for_process_exit(wait_pid, "failed handshake wait cleanup");
    assert_startup_socket_removed(&project, "failed handshake cleanup");
}

#[test]
fn ctl_ignores_startup_connection_that_times_out_before_bytes() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "silent connection timeout",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::HoldSilent,
        "silent open connection",
    );
    let early_status = child.try_wait().unwrap_or_else(|error| {
        panic!(
            "silent connection timeout: expected moat-ctl status readable; actual error: {error}"
        )
    });
    assert!(
        early_status.is_none(),
        "input: silent startup connection; expected moat-ctl still blocked with no status; actual status: {early_status:?}"
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::Ready,
        "ready frame after silent timeout",
    );
    let output = child.wait("silent timeout then handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: silent connection then ready frame; expected success states",
    );
    assert_startup_socket_removed(&project, "silent timeout handshake");
}

#[test]
fn ctl_rejects_truncated_startup_handshake_header() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "truncated handshake header",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(vec![SERVER_READY_KIND, 0x00, 0x00]),
        "truncated frame header",
    );
    let output = child.wait("truncated header handshake failure");

    assert_failure(
        &output,
        "input: truncated handshake header; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': truncated frame header\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: truncated handshake header; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "truncated handshake header cleanup");
}

#[test]
fn ctl_rejects_startup_handshake_that_times_out_after_bytes() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "partial timeout handshake",
    );
    // Keep the peer open so the read times out after handshake bytes have arrived.
    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(vec![SERVER_READY_KIND]),
        "partial handshake held open",
    );
    let output = child.wait("partial timeout handshake failure");

    assert_failure(
        &output,
        "input: timeout after handshake bytes; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': timed out reading handshake frame\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: timeout after handshake bytes; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "partial timeout handshake cleanup");
}

#[test]
fn ctl_rejects_oversized_startup_handshake_frames() {
    for (label, kind) in [
        ("server ready", SERVER_READY_KIND),
        ("launcher state", LAUNCHER_STATE_KIND),
    ] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let context = format!("oversized {label} frame");
        let child =
            spawn_ctl_waiting_for_startup_socket(&workspace.command(&project), &project, &context);
        let mut header = vec![kind];
        header.extend_from_slice(
            &u32::try_from(MAX_HANDSHAKE_PAYLOAD + 1)
                .expect("oversized test length should fit in u32")
                .to_le_bytes(),
        );
        workspace.step_handshake(
            &project,
            HandshakeReaction::send(header),
            &format!("{context} header"),
        );
        let output = child.wait(&format!("{context} failure"));

        assert_failure(&output, &format!("input: {context}; expected: failure"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_stderr = format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': frame payload length 4097 exceeds maximum 4096\n"
        );
        assert_eq!(
            stderr, expected_stderr,
            "input: {label} frame kind 0x{kind:02x} with payload length 4097; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
        );
        assert_startup_socket_removed(&project, &format!("{context} cleanup"));
    }
}

#[test]
fn ctl_rejects_non_empty_server_ready_frame() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "non-empty ready frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(SERVER_READY_KIND, b"ready")),
        "non-empty server ready frame",
    );
    let output = child.wait("non-empty ready frame failure");

    assert_failure(
        &output,
        "input: non-empty server ready payload; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': server ready frame has non-empty payload\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: non-empty server ready payload; expected stderr without payload bytes: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "non-empty ready frame cleanup");
}

#[test]
fn ctl_rejects_truncated_startup_handshake_payload() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "truncated handshake payload",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(vec![
            LAUNCHER_STATE_KIND,
            0x05,
            0x00,
            0x00,
            0x00,
            b'a',
            b'b',
        ]),
        "truncated launcher state payload",
    );
    let output = child.wait("truncated payload handshake failure");

    assert_failure(
        &output,
        "input: truncated launcher state payload; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': truncated frame payload\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: truncated launcher state payload; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "truncated handshake payload cleanup");
}

#[test]
fn ctl_rejects_empty_launcher_state_frame() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "empty launcher state frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, b"")),
        "empty launcher state payload",
    );
    let output = child.wait("empty launcher state failure");

    assert_failure(
        &output,
        "input: empty launcher state payload; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': launcher state frame payload is empty\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: empty launcher state payload; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "empty launcher state cleanup");
}

#[test]
fn ctl_rejects_non_utf8_launcher_state_frame() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "non-UTF-8 launcher state frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, &[0xff])),
        "non-UTF-8 launcher state payload",
    );
    let output = child.wait("non-UTF-8 launcher state failure");

    assert_failure(
        &output,
        "input: non-UTF-8 launcher state payload; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': launcher state frame payload is not valid UTF-8\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: non-UTF-8 launcher state payload byte 0xff; expected stderr without payload bytes: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "non-UTF-8 launcher state cleanup");
}

#[test]
fn ctl_rejects_multiline_launcher_state_frames_without_echoing_bytes() {
    for (label, payload) in [
        ("line feed", b"bad\x1b\nnext".as_slice()),
        ("carriage return", b"bad\x1b\rnext".as_slice()),
    ] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let context = format!("multiline launcher state frame with {label}");
        let child =
            spawn_ctl_waiting_for_startup_socket(&workspace.command(&project), &project, &context);
        workspace.step_handshake(
            &project,
            HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, payload)),
            &format!("{context} payload with control bytes"),
        );
        let output = child.wait(&format!("{context} failure"));

        assert_failure(&output, &format!("input: {context}; expected: failure"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_stderr = format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': launcher state frame payload contains a line break\n"
        );
        assert_eq!(
            stderr, expected_stderr,
            "input: {context} payload {payload:?}; expected stderr without echoed bytes: {expected_stderr:?}; actual: {stderr:?}"
        );
        assert!(
            !output.stderr.contains(&0x1b),
            "input: {context} payload containing ESC; expected stderr bytes without 0x1b; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_startup_socket_removed(&project, &format!("{context} cleanup"));
    }
}

#[test]
fn ctl_rejects_launcher_state_control_characters_without_echoing_bytes() {
    for (label, payload) in [
        ("escape", b"bad\x1b[31mred".as_slice()),
        ("tab", b"bad\tphrase".as_slice()),
        ("nul", b"bad\0phrase".as_slice()),
    ] {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let context = format!("launcher state frame with {label} control character");
        let child =
            spawn_ctl_waiting_for_startup_socket(&workspace.command(&project), &project, &context);
        workspace.step_handshake(
            &project,
            HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, payload)),
            &format!("{context} payload"),
        );
        let output = child.wait(&format!("{context} failure"));

        assert_failure(&output, &format!("input: {context}; expected: failure"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_stderr = format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': launcher state frame payload contains control characters\n"
        );
        assert_eq!(
            stderr, expected_stderr,
            "input: payload {payload:?} labeled {label}; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
        );
        assert_startup_socket_removed(&project, &format!("{context} cleanup"));
    }
}

#[test]
fn ctl_rejects_startup_handshake_that_times_out_during_payload() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command(&project),
        &project,
        "partial payload timeout handshake",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(vec![
            LAUNCHER_STATE_KIND,
            0x05,
            0x00,
            0x00,
            0x00,
            b'a',
            b'b',
        ]),
        "partial launcher state payload held open",
    );
    let output = child.wait("partial payload timeout handshake failure");

    assert_failure(
        &output,
        "input: timeout during handshake payload; expected: failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': timed out reading handshake frame\n"
    );
    assert_eq!(
        stderr, expected_stderr,
        "input: timeout during handshake payload; expected stderr: {expected_stderr:?}; actual: {stderr:?}"
    );
    assert_startup_socket_removed(&project, "partial payload timeout handshake cleanup");
}

#[test]
fn ctl_accepts_valid_launcher_state_frame_and_keeps_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let stdout_path = workspace.root().join("state-relay.stdout");
    let stderr_path = workspace.root().join("state-relay.stderr");
    let stdout_file = File::create(&stdout_path).expect("state relay stdout should be creatable");
    let stderr_file = File::create(&stderr_path).expect("state relay stderr should be creatable");
    let mut command = workspace.command(&project).build();
    let mut child = RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Null,
            stdout: OutputTarget::Stdio(Stdio::from(stdout_file)),
            stderr: OutputTarget::Stdio(Stdio::from(stderr_file)),
        },
        "moat-ctl should spawn for launcher state frame",
    );
    wait_for_startup_socket(&project, "valid launcher state frame");

    workspace.step_handshake(
        &project,
        HandshakeReaction::send(launcher_state_frame("generating moat devshell cache")),
        "valid launcher state frame",
    );
    wait_for_file_ending_with(
        &stderr_path,
        "moat-launcher: generating moat devshell cache\n",
        "first launcher state relay",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(launcher_state_frame("publishing moat devshell cache")),
        "second launcher state frame",
    );
    wait_for_file_ending_with(
        &stderr_path,
        "moat-launcher: publishing moat devshell cache\n",
        "second launcher state relay",
    );
    let early_status = child.try_wait().unwrap_or_else(|error| {
        panic!("state then ready: expected moat-ctl status readable; actual error: {error}")
    });
    assert!(
        early_status.is_none(),
        "input: two launcher state frames without readiness; expected: moat-ctl still waiting with no status; actual status: {early_status:?}"
    );
    let stdout_before_ready = fs::read(&stdout_path).unwrap_or_else(|error| {
        panic!("state then ready: expected captured stdout readable; actual error: {error}")
    });
    assert!(
        stdout_before_ready.is_empty(),
        "input: two launcher state frames without readiness; expected: empty stdout; actual: {:?}",
        String::from_utf8_lossy(&stdout_before_ready)
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::Ready,
        "ready frame after launcher state",
    );
    let output = child.wait("state then ready handshake");
    assert!(
        output.status.success(),
        "input: state frames then ready; expected: exit status 0; actual status: {:?}, captured stderr: {:?}",
        output.status,
        fs::read_to_string(&stderr_path).ok()
    );
    let stdout_after_ready = fs::read_to_string(&stdout_path).unwrap_or_else(|error| {
        panic!("state then ready: expected captured stdout readable; actual error: {error}")
    });
    let expected_stdout_text = expected_stdout(&project, &container, &workspace.default_path());
    assert_eq!(
        stdout_after_ready, expected_stdout_text,
        "input: ready frame after launcher states; expected stdout: {expected_stdout_text:?}; actual: {stdout_after_ready:?}"
    );
    let stderr_after_ready = fs::read_to_string(&stderr_path).unwrap_or_else(|error| {
        panic!("state then ready: expected captured stderr readable; actual error: {error}")
    });
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-launcher: generating moat devshell cache\nmoat-launcher: publishing moat devshell cache\n"
    );
    assert_eq!(
        stderr_after_ready, expected_stderr,
        "input: two relayed launcher states then ready; expected stderr: {expected_stderr:?}; actual: {stderr_after_ready:?}"
    );
    assert_startup_socket_removed(&project, "state then ready handshake");
}

#[test]
fn existing_stopped_v1_container_starts_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    workspace.set_container_label_for(&container, STARTUP_HANDSHAKE_LABEL, "v1");

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("v1 stopped container start");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "input: stopped v1 container; expected: start succeeds without waiting",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "input: stopped v1 container; expected launcher configuration file written before start"
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "input: stopped v1 container; expected no .nix-moat startup socket; actual: path exists"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: stopped v1 container; expected: no podman wait",
    );
}

#[test]
fn existing_running_v2_container_reconciles_current_server_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, true, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    workspace.arm_server_current(&project);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "input: running v2 container with current server; expected: immediate success with no state messages",
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "input: running v2 container; expected: startup handshake socket removed after reconciliation"
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "input: running v2 container; expected: launcher configuration written before reconciliation"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: running v2 container with current server; expected: no podman wait",
    );
}

#[test]
fn active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace.command(&project).run("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
    let container = expected_container_name("project", &project);
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "active startup listener must fail before mutating the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "active startup listener must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "moat-ctl must not remove another process's active startup socket"
    );
    drop(listener);
}

#[test]
fn stale_startup_socket_is_replaced_before_container_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    create_stale_startup_socket(&project, "stale socket replacement");

    workspace.arm_ready_once(&project);
    let output = workspace.command(&project).run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "stale startup socket should be replaced",
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container should be created and started after replacing stale startup socket"
    );
    assert_startup_socket_removed(&project, "stale socket replacement");
}

#[test]
fn non_socket_startup_path_fails_without_removing_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let startup_path = project.join(STARTUP_SOCKET_PATH);
    fs::write(&startup_path, "keep-me").expect("non-socket startup path should be writable");

    let output = workspace.command(&project).run("moat-ctl should run");

    assert_failure(&output, "non-socket startup path must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': path exists but is not a Unix socket\n",
        "non-socket startup path must report the invalid path"
    );
    assert_eq!(
        fs::read_to_string(&startup_path).expect("non-socket startup path should remain readable"),
        "keep-me",
        "moat-ctl must not delete a non-socket startup path"
    );
    let container = expected_container_name("project", &project);
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "non-socket startup path must fail before mutating the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "non-socket startup path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn existing_stopped_labeled_container_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let mut child = spawn_ctl_waiting_for_startup_socket(
        &workspace.command_with_watch_files(&project, &["flake.lock"]),
        &project,
        "labeled stopped container start",
    );
    let early_status = child
        .try_wait()
        .expect("moat-ctl status should be readable");
    assert!(
        early_status.is_none(),
        "labeled stopped container start must wait for the handshake; actual status: {early_status:?}"
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::Ready,
        "labeled stopped start ready frame",
    );
    let output = child.wait("labeled stopped container start");
    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "labeled stopped container start should succeed",
    );
    assert_startup_socket_removed(&project, "labeled stopped container start");
}

#[test]
fn existing_stopped_container_without_handshake_starts_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let container_fingerprint = default_container_fingerprint();
    workspace.set_current_container(&container, false, &container_fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .run("legacy stopped container start");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "input: stopped legacy container; expected: start succeeds without waiting",
    );
    assert_eq!(
        Workspace::launcher_config(&project),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "input: stopped legacy container; expected launcher configuration file written before start"
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "input: stopped legacy container; expected no .nix-moat startup socket; actual: path exists"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: stopped legacy container; expected: no podman wait",
    );
}
