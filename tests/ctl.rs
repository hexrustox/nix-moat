//! Black-box integration tests for the compiled `moat-ctl` lifecycle binary.
//!
//! Each test runs `moat-ctl` in a temporary project root with fake `podman` and
//! `nix-store` executables first on `PATH`, recording every invocation in logs.
//! Startup handshake responses are armed explicitly per test through the
//! scripted responder in `ctl_support`.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, Permissions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;
mod ctl_support;

use common::{
    LAUNCHER_STATE_KIND, MAX_HANDSHAKE_PAYLOAD, SERVER_READY_FRAME, SERVER_READY_KIND,
    STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, STARTUP_SOCKET_PATH,
    expected_moat_dev_shell_fingerprint, handshake_frame, launcher_config_json_with_devshell_name,
    launcher_state_frame,
};
use ctl_support::{
    CommandOutputTimeout, EMPTY_MOAT_DEV_SHELL_FINGERPRINT, EMPTY_OPTIONS_FINGERPRINT,
    FAKE_PODMAN_SCRIPT, HandshakeReaction, IMAGE_DRV, IMAGE_PATH, IMAGE_REF, MOAT_CTL_BIN,
    Workspace, assert_failure, assert_startup_socket_removed, assert_stdout_empty, assert_success,
    assert_success_with_states, connect_startup_socket, ctl_config_json, expected_container_name,
    expected_create_call, expected_create_call_with_name_and_watch_files,
    expected_create_call_with_watch_files, expected_options_fingerprint, expected_stdout,
    invalid_ctl_config_cases, launcher_config_json, project_id, seed_devshell_cache, shell_path,
    string_args, wait_for_child_output, wait_for_process_exit, wait_for_startup_socket,
    write_script,
};

fn spawn_ctl_waiting_for_startup_socket(
    mut command: Command,
    project: &Path,
    context: &str,
) -> Child {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{context}: moat-ctl should spawn: {error}"));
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
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let contents = fs::read_to_string(path).unwrap_or_else(|error| {
            panic!("{context}: input: captured file {path:?}; expected: readable; actual error: {error}")
        });
        if contents.ends_with(expected_suffix) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: input: captured file {path:?}; expected: ends with {expected_suffix:?}; actual: {contents:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_no_podman_wait_call(workspace: &Workspace, context: &str) {
    let calls = workspace.podman_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("wait")),
        "{context}: expected no podman wait call; actual calls: {calls:?}"
    );
}

#[test]
fn fresh_entry_realizes_loads_creates_and_starts_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let subdirectory = project.join("nested/deeper");
    fs::create_dir_all(&subdirectory).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&subdirectory)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh host entry should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "moat-ctl must print safely quoted export assignments for the project root and container"
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "fresh entry must realize the pinned image derivation exactly once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "fresh entry must check existence, load the image, create the container with managed flags and label, then start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh entry must leave the newly created container running"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "fresh entry with empty watchFiles must omit the moat devshell fingerprint label"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "fresh entry with empty podmanCreateOptions must store the deterministic empty options fingerprint"
    );
    assert_eq!(
        workspace.container_label_for(&container, STARTUP_HANDSHAKE_LABEL),
        Some(STARTUP_HANDSHAKE_VERSION.to_owned()),
        "fresh entry must label the container with the startup handshake version v2"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(None, &[])),
        "fresh entry with empty watchFiles must pass an explicit empty moat devshell fingerprint state"
    );
    assert_startup_socket_removed(&project, "fresh entry handshake");
}

#[test]
fn fresh_entry_selects_launcher_and_passes_current_moat_dev_shell_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a watch file should succeed",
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
    let config = launcher_config_json(Some(&fingerprint), &["flake.lock"]);
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={config}")),
        "create must pass the current computed moat devshell fingerprint and watch files in launcher configuration; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "created container label must match the fingerprint passed to the launcher"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(config),
        "created container environment must record the launcher configuration"
    );
    assert_startup_socket_removed(&project, "fresh entry with a watch file after handshake");
}

#[test]
fn fresh_entry_passes_configured_moat_devshell_name_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_moat_devshell_name(&project, "my-moat")
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured moat devshell name in launcher configuration; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "created container environment must record the configured moat devshell name"
    );
}

#[test]
fn fresh_entry_combines_moat_devshell_name_with_watch_files_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let default_name_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let expected_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    assert_ne!(
        default_name_fingerprint, expected_fingerprint,
        "different moat devshell names must produce different fingerprints"
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        "container label must record the fingerprint combined from the configured name and watch files"
    );
    let expected_config = launcher_config_json_with_devshell_name(
        "my-moat",
        Some(&expected_fingerprint),
        &["flake.lock"],
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config.clone()),
        "created container environment must pass the configured name, combined fingerprint, and watch files"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured name and combined fingerprint to the launcher; actual create args: {create:?}"
    );
}

#[test]
fn changing_only_moat_devshell_name_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let renamed_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        Some(original_fingerprint.clone()),
        "initial container must record the default-name combined fingerprint"
    );
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing only the moat devshell name should recreate the running container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "name-triggered recreation must realize the pinned image once"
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
            expected_create_call_with_name_and_watch_files(
                "my-moat",
                &project,
                &container,
                Some(&renamed_fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "changing only the moat devshell name must stop, remove, recreate with the renamed fingerprint, and start the container"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(renamed_fingerprint.clone()),
        "recreated container must carry the fingerprint combined with the configured name"
    );
    assert_ne!(
        original_fingerprint, renamed_fingerprint,
        "the default-name and renamed-name fingerprints must differ"
    );
}

#[test]
fn unchanged_configured_moat_devshell_name_and_watch_files_reuse_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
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
    let expected = expected_moat_dev_shell_fingerprint(
        "moat",
        &[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))],
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "launcher configuration must receive the authoritative fingerprint and every configured watch file in configured order; actual: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "container label must record the normalized fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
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
    let expected_fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[
            ("back\\slash.lock", Some("content-2")),
            ("naïve-日本語.lock", Some("content-3")),
            ("quoted \"name\".lock", Some("content-1")),
            ("spaced name.lock", Some("content-0")),
        ],
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &watch_files)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
            .any(|call| call.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}"))),
        "create must pass a valid JSON environment value with escaped special characters"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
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
            .output_with_timeout()
            .expect("moat-ctl should run");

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
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", None)]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("broken.lock", None)]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["broken.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let expected =
        expected_moat_dev_shell_fingerprint("moat", &[("link.lock", Some("lock-content"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["link.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let expected = expected_moat_dev_shell_fingerprint(
        "moat",
        &[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))],
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let plain_expected = expected_moat_dev_shell_fingerprint("moat", &[("a.lock", Some("same"))]);
    let dot_expected = expected_moat_dev_shell_fingerprint("moat", &[("./a.lock", Some("same"))]);

    workspace.arm_ready_once(&plain_project);
    let plain_output = workspace
        .command_with_watch_files(&plain_project, &["a.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");
    workspace.arm_ready_once(&dot_project);
    let dot_output = workspace
        .command_with_watch_files(&dot_project, &["./a.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
fn existing_running_container_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(&output, &[], "running container reuse should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "reuse must still print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reuse must not realize the image; actual nix-store calls: {:?}",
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
        "reuse must check existence, running state, and moat devshell fingerprint label, leaving the running container untouched"
    );
    assert!(
        workspace.container_running(&container),
        "reused running container must remain running"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "reuse must never touch .nix-moat"
    );
}

#[test]
fn existing_stopped_container_is_started_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "stopped container start should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "starting a stopped container must print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "starting a stopped container must not realize the image; actual: {:?}",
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "matching stopped container must be inspected and started without load or create"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
}

#[test]
fn container_exit_before_readiness_fails_with_container_status_and_log_hint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "23")
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "42")
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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

    let isolated_bin = workspace.isolated_tool_directory();
    let output = workspace
        .command(&project)
        .env("PATH", &isolated_bin)
        .env("FAKE_PODMAN_REMOVE_AFTER_START", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "readiness wait cleanup completion");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: ready frame with peer left open; expected success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container);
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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "delayed readiness completion");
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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: probe then ready frame; expected success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container);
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

    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "input: queued probe, silent hold, then ready reaction; expected: success states",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_stdout_text = expected_stdout(&project, &container);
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
        workspace.command(&project),
        &project,
        "open-peer handshake",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(SERVER_READY_FRAME),
        "open-peer readiness frame",
    );
    let output = wait_for_child_output(child, "open-peer handshake completion");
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
        workspace.command(&project),
        &project,
        "unknown handshake kind",
    );
    let wait_pid = workspace.wait_for_container_wait(&container, "unknown handshake kind");
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(vec![0x03]),
        "unknown frame kind",
    );
    let output = wait_for_child_output(child, "unknown handshake kind failure");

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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "silent timeout then handshake completion");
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
        workspace.command(&project),
        &project,
        "truncated handshake header",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(vec![SERVER_READY_KIND, 0x00, 0x00]),
        "truncated frame header",
    );
    let output = wait_for_child_output(child, "truncated header handshake failure");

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
        workspace.command(&project),
        &project,
        "partial timeout handshake",
    );
    // Keep the peer open so the read times out after handshake bytes have arrived.
    workspace.step_handshake(
        &project,
        HandshakeReaction::send_and_hold(vec![SERVER_READY_KIND]),
        "partial handshake held open",
    );
    let output = wait_for_child_output(child, "partial timeout handshake failure");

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
            spawn_ctl_waiting_for_startup_socket(workspace.command(&project), &project, &context);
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
        let output = wait_for_child_output(child, &format!("{context} failure"));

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
        workspace.command(&project),
        &project,
        "non-empty ready frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(SERVER_READY_KIND, b"ready")),
        "non-empty server ready frame",
    );
    let output = wait_for_child_output(child, "non-empty ready frame failure");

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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "truncated payload handshake failure");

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
        workspace.command(&project),
        &project,
        "empty launcher state frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, b"")),
        "empty launcher state payload",
    );
    let output = wait_for_child_output(child, "empty launcher state failure");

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
        workspace.command(&project),
        &project,
        "non-UTF-8 launcher state frame",
    );
    workspace.step_handshake(
        &project,
        HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, &[0xff])),
        "non-UTF-8 launcher state payload",
    );
    let output = wait_for_child_output(child, "non-UTF-8 launcher state failure");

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
            spawn_ctl_waiting_for_startup_socket(workspace.command(&project), &project, &context);
        workspace.step_handshake(
            &project,
            HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, payload)),
            &format!("{context} payload with control bytes"),
        );
        let output = wait_for_child_output(child, &format!("{context} failure"));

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
            spawn_ctl_waiting_for_startup_socket(workspace.command(&project), &project, &context);
        workspace.step_handshake(
            &project,
            HandshakeReaction::send(handshake_frame(LAUNCHER_STATE_KIND, payload)),
            &format!("{context} payload"),
        );
        let output = wait_for_child_output(child, &format!("{context} failure"));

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
        workspace.command(&project),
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
    let output = wait_for_child_output(child, "partial payload timeout handshake failure");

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
    let stdout_path = workspace.root.join("state-relay.stdout");
    let stderr_path = workspace.root.join("state-relay.stderr");
    let mut command = workspace.command(&project);
    command
        .stdout(Stdio::from(
            fs::File::create(&stdout_path).expect("stdout capture file should be creatable"),
        ))
        .stderr(Stdio::from(
            fs::File::create(&stderr_path).expect("stderr capture file should be creatable"),
        ));
    let mut child = command
        .spawn()
        .expect("moat-ctl should spawn for launcher state frame");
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
    let output = wait_for_child_output(child, "state then ready handshake");
    assert!(
        output.status.success(),
        "input: state frames then ready; expected: exit status 0; actual status: {:?}, captured stderr: {:?}",
        output.status,
        fs::read_to_string(&stderr_path).ok()
    );
    let stdout_after_ready = fs::read_to_string(&stdout_path).unwrap_or_else(|error| {
        panic!("state then ready: expected captured stdout readable; actual error: {error}")
    });
    let expected_stdout_text = expected_stdout(&project, &container);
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
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(&container, STARTUP_HANDSHAKE_LABEL, "v1");

    let child = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");
    let output = wait_for_child_output(child, "v1 stopped container start");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "input: stopped v1 container; expected: start succeeds without waiting",
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "input: stopped v1 container; expected: no .nix-moat startup socket directory; actual: path exists"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: stopped v1 container; expected: no podman wait",
    );
}

#[test]
fn existing_running_v2_container_returns_immediately_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "input: running v2 container; expected: immediate success with no state messages",
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "input: running v2 container; expected: no .nix-moat startup socket directory; actual: path exists"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: running v2 container; expected: no podman wait",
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

    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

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

    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let mut child = spawn_ctl_waiting_for_startup_socket(
        workspace.command_with_watch_files(&project, &["flake.lock"]),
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
    let output = wait_for_child_output(child, "labeled stopped container start");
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
fn existing_stopped_legacy_container_starts_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let child = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");
    let output = wait_for_child_output(child, "legacy stopped container start");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "input: stopped legacy container; expected: start succeeds without waiting",
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "input: stopped legacy container; expected: no .nix-moat startup socket directory; actual: path exists"
    );
    assert_no_podman_wait_call(
        &workspace,
        "input: stopped legacy container; expected: no podman wait",
    );
}

#[test]
fn empty_watch_files_always_recreate_existing_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let second = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
fn existing_running_container_with_old_moat_dev_shell_fingerprint_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label_for(&container, "nix-moat.watch-files-fingerprint", &expected);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("new-lock"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");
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
    let expected =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    workspace.arm_ready_once(&project);
    let second_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        .output_with_timeout()
        .expect("moat-ctl should run");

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

#[test]
fn project_root_is_nearest_ancestor_flake_after_canonicalizing_symlinks() {
    let workspace = Workspace::new();
    let outer = workspace.create_project("outer");
    let inner = outer.join("inner");
    fs::create_dir(&inner).expect("inner project directory should be creatable");
    fs::write(inner.join("flake.nix"), "{}\n").expect("inner flake.nix should be writable");
    let deep = inner.join("one/two");
    fs::create_dir_all(&deep).expect("deep project directory should be creatable");

    let symlink = workspace.root.join("symlink-to-deep");
    std::os::unix::fs::symlink(&deep, &symlink).expect("symlink to deep directory should work");
    let canonical_inner = fs::canonicalize(&inner).expect("inner root should canonicalize");
    let container = expected_container_name("inner", &canonical_inner);

    workspace.arm_ready_once(&canonical_inner);
    let output = workspace
        .command(&symlink)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "symlinked subdirectory discovery should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&canonical_inner, &container),
        "project root must be the canonical nearest ancestor containing flake.nix"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh project must create a container");
    assert!(
        create.contains(&canonical_inner.to_string_lossy().into_owned()),
        "create must use the canonical nearest project root; actual create args: {create:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "container named from canonical nearest root should exist"
    );
}

#[test]
fn container_basename_is_sanitized_deterministically() {
    let workspace = Workspace::new();
    let cases = [
        ("my project", "my-project"),
        (".hidden", "hidden"),
        ("keep_a.b-c", "keep_a.b-c"),
        ("!!!", "project"),
    ];

    for (directory_name, expected_basename) in cases {
        let project = workspace.create_project(directory_name);
        let container = expected_container_name(expected_basename, &project);

        workspace.arm_ready_once(&project);
        let output = workspace
            .command(&project)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_success_with_states(
            &output,
            &[
                &format!("creating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("project directory name {directory_name:?} should be accepted"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected_stdout(&project, &container),
            "project directory name {directory_name:?} must produce sanitized container name"
        );
        assert!(
            workspace.container_exists(&container),
            "sanitized container {container:?} should be created for {directory_name:?}"
        );
    }
}

#[test]
fn missing_flake_nix_fails_clearly_without_invoking_tools() {
    let workspace = Workspace::new();
    let directory = workspace.root.join("no-flake");
    fs::create_dir(&directory).expect("directory without flake should be creatable");

    let output = workspace
        .command(&directory)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing flake.nix must fail setup");
    let canonical = fs::canonicalize(&directory).expect("directory should canonicalize");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot find 'flake.nix' in '{}' or any parent directory\n",
            canonical.display()
        ),
        "missing flake error must identify the searched directory in standard format"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty(),
        "missing flake must fail before invoking podman; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing flake must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn exported_assignments_remain_exported_and_safe_to_evaluate_for_hostile_paths() {
    let workspace = Workspace::new();
    let directory_name = "pro ject's \"$(touch pwned)\"; echo &";
    let project = workspace.create_project(directory_name);
    let expected_id = project_id(&project);
    let expected_suffix = format!("-{expected_id}");
    let container = expected_container_name("pro-ject-s----touch-pwned----echo--", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "hostile project path should still succeed",
    );

    let assignments_path = workspace.root.join("assignments.sh");
    fs::write(&assignments_path, &output.stdout).expect("assignments should be writable");
    let eval_script = r#"
set -eu
eval "$(cat "$1")"
printf '%s\0' "$NIX_MOAT_PROJECT_ROOT" "$NIX_MOAT_CONTAINER"
sh -c 'printf "%s\0" "$NIX_MOAT_PROJECT_ROOT" "$NIX_MOAT_CONTAINER"'
"#;
    let evaluated = Command::new(shell_path())
        .arg("-c")
        .arg(eval_script)
        .arg("sh")
        .arg(&assignments_path)
        .current_dir(&workspace.root)
        .output_with_timeout()
        .expect("shell should evaluate assignments");
    assert_success(
        &evaluated,
        "assignments must evaluate successfully in a shell",
    );

    let fields: Vec<&[u8]> = evaluated
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    assert_eq!(
        fields.len(),
        4,
        "expected evaluated root/container and exported child copies; actual fields: {fields:?}"
    );
    assert_eq!(
        fields[0],
        project.as_os_str().as_bytes(),
        "NIX_MOAT_PROJECT_ROOT must equal the canonical project root after shell evaluation"
    );
    assert_eq!(
        fields[2], fields[0],
        "NIX_MOAT_PROJECT_ROOT must be exported to child processes"
    );
    assert_eq!(
        fields[1], fields[3],
        "NIX_MOAT_CONTAINER must be exported to child processes"
    );
    let container = String::from_utf8_lossy(fields[1]);
    assert!(
        container.starts_with("nix-moat-") && container.ends_with(&expected_suffix),
        "container name must keep the expected prefix and project id; actual: {container:?}, expected suffix: {expected_suffix:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "evaluated container name must match the created container"
    );
    assert!(
        !workspace.root.join("pwned").exists(),
        "evaluating assignments must not execute shell metacharacters from the path"
    );
}

#[test]
fn missing_podman_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let empty_bin = workspace.root.join("empty-bin");
    fs::create_dir(&empty_bin).expect("empty bin directory should be creatable");

    let output = workspace
        .command(&project)
        .env("PATH", &empty_bin)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing podman must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot run 'podman': ")
            && stderr.contains("No such file or directory"),
        "missing podman error must report running podman with the operating-system cause; actual: {stderr:?}"
    );
    assert!(
        !workspace.container_exists(&expected_container_name("project", &project)),
        "missing podman must not create a container"
    );
}

#[test]
fn missing_nix_store_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let podman_only_bin = workspace.root.join("podman-only-bin");
    fs::create_dir(&podman_only_bin).expect("podman-only bin directory should be creatable");
    write_script(&podman_only_bin, "podman", FAKE_PODMAN_SCRIPT);

    let output = workspace
        .command(&project)
        .env("PATH", &podman_only_bin)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing nix-store must fail setup");
    let container = expected_container_name("project", &project);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot run 'nix-store': "
    );
    assert!(
        stderr.starts_with(&expected_prefix) && stderr.contains("No such file or directory"),
        "missing nix-store error must keep the creating state message and report running nix-store with the operating-system cause; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "missing nix-store must abort before loading or creating the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing nix-store executable cannot have recorded calls"
    );
}

#[test]
fn nix_store_realize_failure_reports_error_and_aborts_before_image_load() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_NIX_STORE_FAIL", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "image realization failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot realize pinned image '{IMAGE_REF}' from '{IMAGE_DRV}': 'nix-store' exited with status 1\nfake nix-store failure\n"
        ),
        "realization failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "realization failure must abort before loading or creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "realization failure must not create a container"
    );
}

#[test]
fn image_load_failure_reports_error_and_aborts_before_create() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_LOAD", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "image load failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot load pinned image '{IMAGE_REF}' into Podman: 'podman' exited with status 1\nfake podman load failure\n"
        ),
        "load failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
        ],
        "load failure must abort before creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "load failure must not create a container"
    );
}

#[test]
fn container_exists_failure_status_reports_error_without_other_tool_calls() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "unexpected container-exists status must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "exists failure must mention the check and Podman exit status and omit empty stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "exists failure must not continue lifecycle"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "exists failure must not realize the image"
    );
}

#[test]
fn external_command_failure_preserves_raw_stderr_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    let raw_stderr = "\n  indented line\n\tTabbed\n\n";

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STATUS", "23")
        .env("FAKE_PODMAN_FAIL_STDERR", raw_stderr)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 23\n{raw_stderr}"
        ),
        "raw stderr must appear verbatim after the main diagnostic"
    );
}

#[test]
fn external_command_failure_without_hint_preserves_unterminated_stderr() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "unterminated")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nunterminated"
        ),
        "unterminated raw stderr without a hint must be preserved without appending a newline"
    );
}

#[test]
fn external_command_failure_omits_empty_stderr_block() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\n"
        ),
        "empty captured stderr must not render a blank stderr block"
    );
}

#[test]
fn external_command_failure_preserves_non_utf8_stderr_bytes_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    let raw_stderr = [b'o', b'k', 0xff];

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env(
            "FAKE_PODMAN_FAIL_STDERR",
            OsString::from_vec(raw_stderr.to_vec()),
        )
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "non-UTF-8 external command stderr must fail setup");
    let mut expected = format!(
        "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\n"
    )
    .into_bytes();
    expected.extend_from_slice(&raw_stderr);
    assert_eq!(
        output.stderr, expected,
        "input: FAKE_PODMAN_FAIL_STDERR={raw_stderr:?}; expected: {expected:?}; actual: {:?}",
        output.stderr
    );
}

#[test]
fn inspect_failure_reports_error_and_leaves_existing_container_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "inspection failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "inspection error must name the failed operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "inspection failure must not start, stop, or remove the container"
    );
    assert!(
        workspace.container_running(&container),
        "container must be left untouched after inspection failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "inspection failure must not realize the image"
    );
}

#[test]
fn create_failure_reports_error_and_does_not_start_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "container creation failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot create moat container '{container}' from image '{IMAGE_REF}': 'podman' exited with status 1\nfake podman create failure\n"
        ),
        "creation error must keep the creating state message and name the container, image, tool status, and raw stderr"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.first().is_some_and(|arg| arg != "start")),
        "creation failure must not attempt to start the container; actual: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "failed create must not leave a container"
    );
    assert_startup_socket_removed(&project, "failed create cleanup");
}

#[test]
fn start_failure_for_new_container_reports_error() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_START", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "starting a new container failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot start newly created moat container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "new-container start error must keep the creating state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.container_exists(&container),
        "container created before failed start should still exist"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must not be running"
    );
    assert_startup_socket_removed(&project, "failed new-container start cleanup");
}

#[test]
fn start_failure_for_existing_stopped_container_reports_error_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_START", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "starting an existing stopped container failure must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: starting moat container '{container}'\nmoat-ctl: cannot start existing moat container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "existing-container start error must keep the starting state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "existing container start failure must not realize the image"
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "existing container start failure must not load or create the container"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must remain stopped"
    );
}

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
            .output_with_timeout()
            .expect("moat-ctl should run");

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
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    workspace.arm_ready_once(&project);
    let first_output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &first_options)
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label(&container, &moat_dev_shell_fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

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
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_running_with_labels(
        &container,
        true,
        &moat_dev_shell_fingerprint,
        &"0".repeat(64),
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .output_with_timeout()
        .expect("moat-ctl should run");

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
fn old_style_container_name_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let old_container = format!("nix-moat-{}", project_id(&project));
    workspace.set_container_running(&old_container, true);
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "creating the readable container name should succeed",
    );
    assert!(
        workspace.container_exists(&old_container) && workspace.container_running(&old_container),
        "old-name container must be left untouched"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| !call.iter().any(|argument| argument == &old_container)),
        "moat-ctl must never inspect, stop, remove, or otherwise touch old-name containers; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "new readable-name container should be created and started"
    );
}

#[test]
fn changed_podman_create_options_recreate_container_without_discarding_cached_devshell() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");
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
        .output_with_timeout()
        .expect("moat-ctl should run");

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

#[test]
fn manual_teardown_preserves_cached_devshell_and_next_entry_recreates_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);

    workspace.arm_ready_once(&project);
    let first = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation should succeed",
    );
    let container_state = workspace.state_dir.join(&container);
    fs::remove_dir_all(&container_state)
        .expect("manual teardown should remove the container state");
    cache.assert_intact("manual teardown");
    workspace.clear_logs();

    workspace.arm_ready_once(&project);
    let second = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "entry after manual teardown should create a fresh container",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "manual teardown must create and start a fresh container without stop or remove calls"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh container after manual teardown must be running"
    );
    cache.assert_intact("fresh container creation after manual teardown");
}

#[test]
fn changed_moat_image_arguments_leave_matching_container_and_cache_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    workspace.arm_ready_once(&project);
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");
    let creating = format!("creating moat container '{container}'");
    assert_success_with_states(
        &first,
        &[&creating, "waiting for moat server"],
        "initial container creation should succeed",
    );
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);
    workspace.clear_logs();
    let changed_ref = "nix-moat:changed-image";
    let changed_path = "/nix/store/cccccccccccccccccccccccccccccccc-nix-moat-image";
    let changed_drv = "/nix/store/dddddddddddddddddddddddddddddddd-nix-moat-image.drv";

    let second = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "changed image arguments should leave a matching container untouched",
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
        "changing only the image must not stop, remove, or recreate a matching container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "changed image must not be realized when the matching container is reused; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("changed image with reused container");
    fs::remove_dir_all(workspace.state_dir.join(&container))
        .expect("simulated manual teardown should remove the container");
    workspace.clear_logs();
    workspace.arm_ready_once(&project);
    let third = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &third,
        &[&creating, "waiting for moat server"],
        "fresh container after manual teardown should use the changed image",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", changed_drv])],
        "fresh container must realize the changed image derivation"
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|argument| argument == "create"))
        .expect("fresh container creation must be recorded");
    assert!(
        create.contains(&changed_ref.to_owned()),
        "fresh container must use the changed image reference; actual create args: {create:?}"
    );
    cache.assert_intact("fresh container with changed image after manual teardown");
}

#[test]
fn missing_ctl_config_fails_for_shell_hook_without_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "missing NIX_MOAT_CTL_CONFIG must fail for shell-hook",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "missing configuration error must name the environment variable and include the host-devshell hint"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "missing configuration must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "missing configuration must fail before any filesystem or cache action"
    );
}

#[test]
fn invalid_ctl_config_fails_before_tool_cache_or_container_actions() {
    for (label, value, expected_detail) in invalid_ctl_config_cases() {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .arg("shell-hook")
            .env("NIX_MOAT_CTL_CONFIG", &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(&output, &format!("{label} must fail startup"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
                && stderr.contains(expected_detail),
            "{label} error must start with the parsed configuration diagnostic and include the violated contract ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-ctl: hint: enter the host devshell"),
            "{label} error must include the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{label} must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{label} must fail before creating or modifying .nix-moat"
        );
        assert!(
            fs::read_dir(&workspace.state_dir)
                .expect("state directory should be readable")
                .next()
                .is_none(),
            "{label} must fail before touching container state"
        );
    }
}

#[test]
fn invalid_ctl_config_preserves_existing_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env("NIX_MOAT_CTL_CONFIG", "{")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "malformed configuration must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must start with the parsed configuration diagnostic and include the host-devshell hint; actual: {stderr:?}"
    );
    cache.assert_intact("malformed configuration failure");
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "malformed configuration must not invoke podman or nix-store"
    );
}

#[test]
fn bare_invocation_requires_a_subcommand_and_exits_2_with_clap_usage() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "bare moat-ctl must exit 2; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(&output, "bare moat-ctl must not write to stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Usage: moat-ctl <COMMAND>")
            && stderr.contains("Commands:")
            && stderr.contains("shell-hook")
            && !stderr.starts_with("moat-ctl: "),
        "bare moat-ctl must print standard clap usage output to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "bare moat-ctl must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "bare moat-ctl must fail before any filesystem or cache action"
    );
}

#[test]
fn help_prints_shell_hook_subcommand_to_stdout_and_exits_0() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("--help")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "--help must exit 0; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "--help must keep stderr empty; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Usage: moat-ctl")
            && stdout.contains("Commands:")
            && stdout.contains("shell-hook")
            && stdout.contains("start")
            && stdout.contains("stop")
            && stdout.contains("restart")
            && stdout.contains("teardown"),
        "--help must list the shell-hook, start, stop, restart, and teardown subcommands; actual: {stdout:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--help must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn version_prints_to_stdout_and_exits_0() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("--version")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "--version must exit 0; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "--version must keep stderr empty; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("moat-ctl {}\n", env!("CARGO_PKG_VERSION")),
        "--version must print the binary name and version to stdout"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--version must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn unknown_subcommand_prints_clap_usage_error_and_exits_2() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("unknown-command")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown subcommand must exit 2; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(&output, "unknown subcommand must not write to stdout");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error: ")
            && stderr.contains("unrecognized subcommand")
            && stderr.contains("Usage: moat-ctl"),
        "unknown subcommand must print standard clap usage error to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unknown subcommand must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn shell_hook_rejects_unknown_options_with_clap_usage_error_before_config_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .args(["shell-hook", "--image-ref", "ignored-image"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown shell-hook option must exit 2 before configuration validation; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(
        &output,
        "unknown shell-hook option must not write to stdout",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error: ")
            && stderr.contains("unexpected argument")
            && stderr.contains("Usage: moat-ctl shell-hook"),
        "unknown shell-hook option must print standard clap usage error to stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unknown shell-hook option must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "unknown shell-hook option must fail before any filesystem or cache action"
    );
}

#[test]
fn child_processes_never_inherit_ctl_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command(&project)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with environment configuration should succeed",
    );
    workspace.assert_children_did_not_inherit_consumed_environment("fresh entry");
}

fn assert_host_devshell_entry_ignores_inherited_identity(
    workspace: &Workspace,
    project: &Path,
    overrides: &[(&str, &OsStr)],
    context: &str,
) {
    let container = expected_container_name("project", project);

    workspace.arm_ready_once(project);
    let mut command = workspace.command(project);
    for (name, value) in overrides {
        command.env(name, value);
    }
    let output = command
        .output_with_timeout()
        .unwrap_or_else(|error| panic!("{context}: moat-ctl should run: {error}"));

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        &format!("{context} should ignore inherited project identity overrides"),
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(project, &container),
        "{context} must export identity derived from the current directory, not inherited overrides"
    );
    assert!(
        workspace.container_exists(&container),
        "{context} must create the current project's moat container '{container}'; actual containers: {:?}",
        fs::read_dir(&workspace.state_dir)
            .expect("state directory should be readable")
            .map(|entry| entry.expect("state entry should be readable").file_name())
            .collect::<Vec<_>>()
    );
    workspace.assert_children_did_not_inherit_consumed_environment(context);
}

#[test]
fn nested_host_devshell_entry_ignores_inherited_project_identity_overrides() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let context = "nested host devshell entry";

    assert_host_devshell_entry_ignores_inherited_identity(
        &workspace,
        &project,
        &[
            ("NIX_MOAT_PROJECT_ROOT", other_project.as_os_str()),
            ("NIX_MOAT_CONTAINER", OsStr::new("inherited-container")),
        ],
        context,
    );
    assert!(
        !workspace.container_exists("inherited-container"),
        "{context} must not create the inherited NIX_MOAT_CONTAINER override"
    );
}

#[test]
fn host_devshell_entry_ignores_empty_inherited_project_identity_overrides() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    assert_host_devshell_entry_ignores_inherited_identity(
        &workspace,
        &project,
        &[
            ("NIX_MOAT_PROJECT_ROOT", OsStr::new("")),
            ("NIX_MOAT_CONTAINER", OsStr::new("")),
        ],
        "host devshell entry with empty inherited identity",
    );
}

#[test]
fn configuration_error_takes_precedence_over_inherited_project_identity() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "missing configuration must fail before identity resolution",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "missing NIX_MOAT_CTL_CONFIG must keep its error wording when invalid identity overrides are inherited"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "missing configuration must fail before invoking tools even with invalid identity overrides; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn manual_invocations_reuse_exported_config_and_refresh_on_reentry() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let first_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]);
    let second_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &["flake.lock"], &[]);
    let script = r#"
set -eu
moat_ctl=$1
first=$2
second=$3
export NIX_MOAT_CTL_CONFIG="$first"
"$moat_ctl" shell-hook >/dev/null
if [ "$NIX_MOAT_CTL_CONFIG" != "$first" ]; then
  printf 'parent config changed after first invocation\n' >&2
  exit 1
fi
export NIX_MOAT_CTL_CONFIG="$second"
"$moat_ctl" shell-hook >/dev/null
if [ "$NIX_MOAT_CTL_CONFIG" != "$second" ]; then
  printf 'parent config changed after second invocation\n' >&2
  exit 1
fi
"#;
    workspace.arm_reactions(
        &project,
        [HandshakeReaction::Ready, HandshakeReaction::Ready],
    );
    let output = workspace
        .base_command_with_program(&shell_path(), &project)
        .args([
            "-c",
            script,
            "sh",
            MOAT_CTL_BIN,
            &first_config,
            &second_config,
        ])
        .output_with_timeout()
        .expect("shell script should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "exported NIX_MOAT_CTL_CONFIG must survive moat-ctl invocations and be refreshed by re-exporting",
    );
    let create_count = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .filter(|call| call.first().is_some_and(|arg| arg == "create"))
        .count();
    assert_eq!(
        create_count,
        2,
        "re-exporting refreshed configuration with a new watch file must recreate the container; calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint.clone()),
        "second manual invocation must use the refreshed watch-files configuration"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "second manual invocation must create the container with the refreshed launcher configuration"
    );
    workspace.assert_children_did_not_inherit_consumed_environment("manual invocations");
}

#[test]
fn ctl_config_serializes_special_characters_safely() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let image_ref = "nix-moat:test \"quoted\" back\\slash naïve";
    let image_path = "/nix/store/1111 path with spaces \"quotes\" and 'single' naïve/image";
    let image_drv = "/nix/store/2222-drv \"quoted\" back\\slash naïve/image.drv";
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
    let options = [
        "--env",
        "MESSAGE=quoted \"value\" back\\slash naïve",
        "--add-host",
        "example.test:127.0.0.1",
    ];
    let expected_moat_dev_shell_fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[
            ("back\\slash.lock", Some("content-2")),
            ("naïve-日本語.lock", Some("content-3")),
            ("quoted \"name\".lock", Some("content-1")),
            ("spaced name.lock", Some("content-0")),
        ],
    );
    let expected_options_fingerprint = expected_options_fingerprint(&options);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_config(
            &project,
            image_ref,
            image_path,
            image_drv,
            &watch_files,
            &options,
        )
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "JSON-special values in NIX_MOAT_CTL_CONFIG should be accepted safely",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", image_drv])],
        "image derivation with JSON-special characters must be passed verbatim to nix-store"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .any(|call| call == &string_args(&["load", "-i", image_path])),
        "image path with JSON-special characters must be passed verbatim to podman load; calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    let create = workspace
        .podman_lifecycle_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(create.contains(&image_ref.to_owned()));
    for option in options {
        assert!(
            create.contains(&option.to_owned()),
            "create must forward option {option:?} verbatim; actual: {create:?}"
        );
    }
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_moat_dev_shell_fingerprint.clone()),
        "special-character watch files must fingerprint normally"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_options_fingerprint),
        "special-character options must fingerprint normally"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(
            Some(&expected_moat_dev_shell_fingerprint),
            &watch_files
        )),
        "container environment must preserve the special-character watch files in order"
    );
}

#[test]
fn stop_stops_running_container_announces_phase_and_preserves_container_and_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);
    let marker = workspace
        .state_dir
        .join(&container)
        .join("filesystem-marker");
    fs::write(&marker, "preserved").expect("container marker should be writable");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop of a running moat container should succeed with one state message",
    );
    assert_stdout_empty(&output, "stop must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop must inspect state and stop a running container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "stop must preserve the container while stopping it"
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("container marker should remain readable"),
        "preserved",
        "stop must preserve the container filesystem"
    );
    cache.assert_intact("stopping a running moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "stop must not create or touch the startup handshake socket"
    );
}

#[test]
fn stop_succeeds_silently_for_absent_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "stop of an absent moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "stop of an absent container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "stop of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop of an absent container must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "stop of an absent container must not create it"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "stop of an absent container must not create the runtime or cache directory"
    );
}

#[test]
fn stop_succeeds_silently_for_stopped_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, false);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "stop of an already stopped moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "stop of a stopped container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "stop of a stopped container must inspect state without invoking stop"
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "stop of a stopped container must leave it unchanged"
    );
    cache.assert_intact("stopping an already stopped moat container");
}

#[test]
fn stop_does_not_require_or_parse_ctl_config_and_hides_consumed_environment_from_children() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("NIX_MOAT_CTL_CONFIG", "{not valid lifecycle configuration")
        .env("NIX_MOAT_PROJECT_ROOT", &project)
        .env("NIX_MOAT_CONTAINER", &container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop must ignore malformed NIX_MOAT_CTL_CONFIG and stop a running container",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop with configuration environment must target the container override"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("stop with environment variables");
}

#[test]
fn stop_prefers_container_override_over_project_root_derived_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_container_running(&derived_container, true);
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(&workspace.root)
        .arg("stop")
        .env("NIX_MOAT_PROJECT_ROOT", &project)
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{override_container}'")],
        "NIX_MOAT_CONTAINER override must take precedence over the project root name",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
        ],
        "stop must target only the NIX_MOAT_CONTAINER override"
    );
    assert!(
        !workspace.container_running(override_container),
        "NIX_MOAT_CONTAINER override must be stopped"
    );
    assert!(
        workspace.container_running(&derived_container),
        "derived project container must remain running when NIX_MOAT_CONTAINER is set"
    );
}

#[test]
fn stop_with_container_override_skips_project_root_discovery_outside_project() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(&workspace.root)
        .arg("stop")
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{override_container}'")],
        "stop with NIX_MOAT_CONTAINER must skip project-root discovery",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
        ],
        "stop must target the container override without needing a project root"
    );
    assert!(
        !workspace.container_running(override_container),
        "container override must be stopped"
    );
}

#[test]
fn stop_uses_canonicalized_nix_moat_project_root_environment_value() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root.join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    let canonical_container = expected_container_name("project", &project);
    let link_container = expected_container_name("project-link", &link);
    workspace.set_container_running(&canonical_container, true);
    workspace.set_container_running(&link_container, true);

    let output = workspace
        .base_command(&other_project)
        .arg("stop")
        .env("NIX_MOAT_PROJECT_ROOT", &link)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{canonical_container}'")],
        "NIX_MOAT_PROJECT_ROOT must be canonicalized before deriving the container name",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &canonical_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                &canonical_container,
            ]),
            string_args(&["stop", &canonical_container]),
        ],
        "stop must target the canonical project root's container instead of the working directory's"
    );
    assert!(
        !workspace.container_running(&canonical_container),
        "canonical project container must be stopped"
    );
    assert!(
        workspace.container_running(&link_container),
        "container derived from the non-canonical symlink path must remain running"
    );
}

#[test]
fn stop_discovers_project_root_from_current_directory_subdirectory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/working-directory");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&nested)
        .arg("stop")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("stopping moat container '{container}'")],
        "stop must discover the project root from a nested current directory",
    );
    assert!(
        !workspace.container_running(&container),
        "discovered project's container must be stopped"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == &container)),
        "stop must inspect and stop only the discovered project's container"
    );
}

#[test]
fn stop_rejects_empty_container_override_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("NIX_MOAT_CONTAINER", OsStr::new(""))
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "empty NIX_MOAT_CONTAINER must fail as an invalid environment value",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid environment variable NIX_MOAT_CONTAINER: value is empty\nmoat-ctl: hint: enter the host devshell\n",
        "empty NIX_MOAT_CONTAINER must include the host devshell hint"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn stop_rejects_empty_project_root_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("NIX_MOAT_CONTAINER", "valid-container")
        .env("NIX_MOAT_PROJECT_ROOT", OsStr::new(""))
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "empty NIX_MOAT_PROJECT_ROOT must fail even with NIX_MOAT_CONTAINER set",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid environment variable NIX_MOAT_PROJECT_ROOT: value is empty\nmoat-ctl: hint: enter the host devshell\n",
        "empty NIX_MOAT_PROJECT_ROOT must include the host devshell hint"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn stop_rejects_malformed_container_override_before_invoking_tools() {
    let cases: [(&str, OsString, &str); 3] = [
        (
            "leading dash",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "non-UTF-8",
            OsString::from_vec(vec![0xff]),
            "value is not valid UTF-8",
        ),
    ];

    for (case, value, detail) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .arg("stop")
            .env("NIX_MOAT_CONTAINER", &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} NIX_MOAT_CONTAINER must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable NIX_MOAT_CONTAINER: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} NIX_MOAT_CONTAINER must report validation detail and host devshell hint"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case} invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{case} invalid identity must fail before any filesystem action"
        );
    }
}

#[test]
fn stop_rejects_invalid_project_root_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let missing = workspace.root.join("missing-project");
    let cases = [
        (
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
        (missing.into_os_string(), "value does not exist"),
    ];

    for (value, detail) in cases {
        let output = workspace
            .base_command(&project)
            .arg("stop")
            .env("NIX_MOAT_PROJECT_ROOT", &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            "invalid NIX_MOAT_PROJECT_ROOT must fail as an invalid environment value",
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable NIX_MOAT_PROJECT_ROOT: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "invalid NIX_MOAT_PROJECT_ROOT {value:?} must report validation detail and host devshell hint"
        );
    }

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid project root must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid project root must fail before any filesystem action"
    );
}

#[test]
fn stop_reports_container_exists_failure_without_inspecting_or_stopping() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "stop must fail when container existence check fails",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "stop exists failure must name the check, container, and tool status"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "stop must not inspect or stop after an existence check failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn stop_reports_inspect_failure_without_stopping_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "stop must fail when container inspection fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "stop inspect failure must name the operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "stop must not stop the container after inspection failure"
    );
    assert!(
        workspace.container_running(&container),
        "container must remain running after inspection failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn stop_reports_stop_failure_after_stopping_state_message_and_leaves_container_running() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("stop")
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "stop must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop failure must not invoke remove or other podman commands"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after stop failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn teardown_stops_then_removes_running_container_announces_phases_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    let server_socket_path = project.join(".nix-moat/server.sock");
    let _server_socket = UnixListener::bind(&server_socket_path)
        .expect("fake moat server command socket should be bindable");
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("removing moat container '{container}'"),
        ],
        "teardown of a running moat container should announce stopping then removing",
    );
    assert_stdout_empty(&output, "teardown must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown must stop a running container before removing it"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown must remove the moat container"
    );
    cache.assert_intact("teardown of a running moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "teardown must not create or touch the startup handshake socket"
    );
    let metadata = fs::symlink_metadata(&server_socket_path)
        .expect("moat server command socket must be preserved");
    assert!(
        metadata.file_type().is_socket(),
        "teardown must not modify the moat server command socket"
    );
}

#[test]
fn teardown_removes_stopped_container_with_only_removing_state_message() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, false);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("removing moat container '{container}'")],
        "teardown of a stopped moat container should announce only removing",
    );
    assert_stdout_empty(&output, "teardown must not write to stdout");
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown of a stopped container must remove it without stopping it"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown must remove the stopped moat container"
    );
    cache.assert_intact("teardown of a stopped moat container");
    assert!(
        !project.join(".nix-moat/startup.sock").exists(),
        "teardown must not create or touch the startup handshake socket"
    );
}

#[test]
fn teardown_succeeds_silently_for_absent_container_without_creating_runtime_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "teardown of an absent moat container must succeed silently",
    );
    assert_stdout_empty(
        &output,
        "teardown of an absent container must not write to stdout",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "teardown of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown of an absent container must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "teardown of an absent container must not create it"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "teardown of an absent container must not create the runtime or cache directory"
    );
}

#[test]
fn teardown_does_not_require_or_parse_ctl_config_and_prefers_container_override() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_container_running(&derived_container, true);
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(&workspace.root)
        .arg("teardown")
        .env("NIX_MOAT_CTL_CONFIG", "{not valid lifecycle configuration")
        .env("NIX_MOAT_PROJECT_ROOT", &project)
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{override_container}'"),
            &format!("removing moat container '{override_container}'"),
        ],
        "teardown must ignore malformed NIX_MOAT_CTL_CONFIG and use the container override",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
            string_args(&["rm", override_container]),
        ],
        "teardown must target only the NIX_MOAT_CONTAINER override"
    );
    assert!(
        !workspace.container_exists(override_container),
        "NIX_MOAT_CONTAINER override must be removed"
    );
    assert!(
        workspace.container_exists(&derived_container)
            && workspace.container_running(&derived_container),
        "derived project container must remain when NIX_MOAT_CONTAINER is set"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace
        .assert_podman_did_not_inherit_consumed_environment("teardown with environment variables");
}

#[test]
fn teardown_with_container_override_skips_project_root_discovery_outside_project() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";
    workspace.set_container_running(override_container, true);

    let output = workspace
        .base_command(&workspace.root)
        .arg("teardown")
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{override_container}'"),
            &format!("removing moat container '{override_container}'"),
        ],
        "teardown with NIX_MOAT_CONTAINER must skip project-root discovery",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&[
                "inspect",
                "--format",
                "{{.State.Running}}",
                override_container
            ]),
            string_args(&["stop", override_container]),
            string_args(&["rm", override_container]),
        ],
        "teardown must target the container override without needing a project root"
    );
    assert!(
        !workspace.container_exists(override_container),
        "container override must be removed"
    );
}

#[test]
fn teardown_reports_stop_failure_and_leaves_container_running_without_removing() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "teardown must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "teardown stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "teardown must not remove the container after a stop failure"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after teardown stop failure"
    );
    cache.assert_intact("teardown stop failure");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn teardown_reports_remove_failure_after_removing_state_message_and_leaves_stopped_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    workspace.set_container_running(&container, true);

    let output = workspace
        .base_command(&project)
        .arg("teardown")
        .env("FAKE_PODMAN_FAIL_RM", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "teardown must fail when podman rm fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: removing moat container '{container}'\nmoat-ctl: cannot remove moat container '{container}': 'podman' exited with status 1\nfake podman rm failure\n"
        ),
        "teardown remove failure must keep the stopping and removing state messages and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "teardown must stop the running container before attempting removal"
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "container must remain stopped and present after teardown remove failure"
    );
    cache.assert_intact("teardown remove failure");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "teardown must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn start_creates_absent_container_waits_for_handshake_and_prints_nothing_to_stdout() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of an absent container should create, start, and wait for readiness",
    );
    assert_stdout_empty(&output, "start must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "start of an absent container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "start must check existence, load the image, create the managed container, and start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "start must leave the newly created container running"
    );
    assert_startup_socket_removed(&project, "start creation handshake");
}

#[test]
fn start_reuses_running_current_container_silently_without_exporting_identity() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    let cache = seed_devshell_cache(&project, &fingerprint);

    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "start of a running current container must succeed without state messages",
    );
    assert_stdout_empty(
        &output,
        "start of a running current container must not print exports",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "start of a running current container must not realize the image; actual: {:?}",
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
        "start must leave a running current container untouched"
    );
    assert!(
        !project.join(".nix-moat").join("startup.sock").exists(),
        "start no-op must not create the startup handshake socket"
    );
    cache.assert_intact("start no-op on a running current container");
}

#[test]
fn start_recreates_stale_running_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("new-lock"))]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stale running container must recreate and wait",
    );
    assert_stdout_empty(&output, "start recreation must not print exports");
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
        "start must stop, remove, recreate, and start a stale running container"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "start recreation handshake");
}

#[test]
fn start_recreates_stale_stopped_container_without_stop_and_waits() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stale stopped container must recreate and wait",
    );
    assert_stdout_empty(&output, "start recreation must not print exports");
    let lifecycle = workspace.podman_lifecycle_calls();
    assert!(
        !lifecycle
            .iter()
            .any(|call| call.first().is_some_and(|arg| arg == "stop")),
        "start of a stale stopped container must not stop it; actual: {lifecycle:?}"
    );
    assert!(
        lifecycle
            .iter()
            .any(|call| call == &string_args(&["rm", &container])),
        "start of a stale stopped container must remove it; actual: {lifecycle:?}"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "start stale stopped recreation handshake");
}

#[test]
fn start_starts_stopped_current_v2_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "start of a stopped current v2 container must start and wait",
    );
    assert_stdout_empty(
        &output,
        "start of a stopped container must not print exports",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "start of a stopped current container must not realize the image; actual: {:?}",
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "start must start a stopped current container without recreating it"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
    assert_startup_socket_removed(&project, "start stopped v2 handshake");
}

#[test]
fn start_starts_stopped_current_legacy_container_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_for("start", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "start of a stopped legacy container must start without waiting",
    );
    assert_stdout_empty(&output, "start must not print exports");
    assert_no_podman_wait_call(&workspace, "start of a stopped legacy container");
    assert!(
        !project.join(".nix-moat").exists(),
        "start without a handshake must not create .nix-moat"
    );
    assert!(
        workspace.container_running(&container),
        "started legacy container must be running"
    );
}

#[test]
fn start_requires_lifecycle_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("start")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&missing, "start without NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "start must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("start")
        .env("NIX_MOAT_CTL_CONFIG", "{")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&invalid_config, "start with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("start")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "start with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "start must reject forbidden Podman creation options before identity or tools"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid start configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid start configuration must fail before any filesystem action"
    );
}

#[test]
fn start_honors_container_override_and_canonicalized_project_root() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root.join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_current_container(&derived_container, true, &fingerprint);
    workspace.set_current_container(override_container, true, &fingerprint);

    let output = workspace
        .command_for("start", &other_project, &["flake.lock"])
        .env("NIX_MOAT_PROJECT_ROOT", &link)
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "start of a running current override container must succeed silently",
    );
    assert_stdout_empty(&output, "start must not print exports");
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == override_container)),
        "start must target only the NIX_MOAT_CONTAINER override; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| !call.iter().any(|arg| arg == &derived_container)),
        "start must not target the derived container when overridden; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
}

#[test]
fn start_discovers_project_root_from_nested_current_directory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_for("start", &nested, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "start must discover the project root from a nested current directory",
    );
    assert_stdout_empty(&output, "start must not print exports");
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == &container)),
        "start must target the discovered project's container; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
}

#[test]
fn start_rejects_empty_and_malformed_identity_overrides_before_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let cases: [(&str, &str, OsString, &str); 5] = [
        (
            "empty container",
            "NIX_MOAT_CONTAINER",
            OsString::from(""),
            "value is empty",
        ),
        (
            "leading dash container",
            "NIX_MOAT_CONTAINER",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character container",
            "NIX_MOAT_CONTAINER",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "empty project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from(""),
            "value is empty",
        ),
        (
            "relative project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
    ];

    for (case, variable, value, detail) in cases {
        let output = workspace
            .command_for("start", &project, &[])
            .env(variable, &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable {variable}: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} must report validation detail and host devshell hint"
        );
    }
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn start_hides_consumed_environment_from_child_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = "start-env-hygiene";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("start", &project, &[])
        .env("NIX_MOAT_PROJECT_ROOT", &project)
        .env("NIX_MOAT_CONTAINER", container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "start with identity overrides should succeed",
    );
    assert_stdout_empty(&output, "start must not print exports");
    workspace
        .assert_children_did_not_inherit_consumed_environment("start with environment variables");
}

#[test]
fn start_early_container_exit_fails_with_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("start", &project, &[])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "start must fail when the container exits before readiness",
    );
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "start early exit must use the existing wait failure diagnostic"
    );
    assert_stdout_empty(&output, "start early exit must not write to stdout");
    assert_startup_socket_removed(&project, "start early exit cleanup");
}

#[test]
fn start_active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("start", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl start",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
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
        "start must not remove another process's active startup socket"
    );
    drop(listener);
}
#[test]
fn log_streams_podman_logs_to_inherited_streams_without_config_or_state_messages() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("FAKE_PODMAN_LOGS_STDOUT", "server ready\nlog line\n")
        .env("FAKE_PODMAN_LOGS_STDERR", "podman warning\n")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log of a moat container should exit with Podman's status; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "server ready\nlog line\n",
        "log must pass Podman stdout through unchanged"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "podman warning\n",
        "log must pass Podman stderr through unchanged without State messages"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must stream the container logs directly without a container pre-check"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "log must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "log must not create the runtime or cache directory"
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("log without configuration");
}

#[test]
fn log_forwards_follow_and_tail_options_and_accepts_hidden_logs_alias() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let cases: [(&str, &[&str], &[&str]); 3] = [
        (
            "short follow with tail",
            &["-f", "--tail", "25"],
            &["logs", "--follow", "--tail", "25", &container],
        ),
        (
            "long follow with zero tail",
            &["--follow", "--tail", "0"],
            &["logs", "--follow", "--tail", "0", &container],
        ),
        (
            "hidden logs alias with tail",
            &["--tail", "7"],
            &["logs", "--tail", "7", &container],
        ),
    ];

    for (index, (case, options, expected_args)) in cases.iter().enumerate() {
        workspace.clear_logs();
        let subcommand = if index == 2 { "logs" } else { "log" };
        let output = workspace
            .base_command(&project)
            .arg(subcommand)
            .args(*options)
            .env("FAKE_PODMAN_LOGS_STDOUT", format!("{case}\n"))
            .output_with_timeout()
            .unwrap_or_else(|error| panic!("{case}: moat-ctl should run: {error}"));

        assert_eq!(
            output.status.code(),
            Some(0),
            "{case}: log options should succeed; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{case}\n"),
            "{case}: log output must pass through unchanged"
        );
        assert!(
            output.stderr.is_empty(),
            "{case}: log must not emit State messages; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            workspace.podman_lifecycle_calls(),
            vec![string_args(expected_args)],
            "{case}: log must forward follow and tail options to podman logs"
        );
    }
}

#[test]
fn help_lists_log_subcommand_without_hidden_logs_alias() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .arg("--help")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "--help must exit 0; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "--help must keep stderr empty; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "log" || trimmed.starts_with("log ")
        }),
        "--help must list the log subcommand; actual: {stdout:?}"
    );
    assert!(
        !stdout.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed == "logs" || trimmed.starts_with("logs ")
        }),
        "--help must not list the hidden logs alias as a subcommand; actual: {stdout:?}"
    );
    assert!(
        !stdout.contains("[aliases"),
        "--help must not show the hidden logs alias; actual: {stdout:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "--help must not invoke tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
}

#[test]
fn log_rejects_invalid_or_missing_tail_with_clap_usage_error() {
    let cases: [(&str, &[&str]); 2] = [
        ("non-numeric tail", &["log", "--tail", "nope"]),
        ("missing tail value", &["log", "--tail"]),
    ];

    for (case, args) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .args(args)
            .output_with_timeout()
            .unwrap_or_else(|error| panic!("{case}: moat-ctl should run: {error}"));

        assert_eq!(
            output.status.code(),
            Some(2),
            "{case}: invalid log usage must exit 2; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_stdout_empty(
            &output,
            "{case}: invalid log usage must not write to stdout",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("error: ")
                && stderr.contains("--tail")
                && stderr.contains("For more information, try '--help'."),
            "{case}: invalid log usage must print standard clap usage error to stderr; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case}: invalid log usage must not invoke tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_returns_podman_nonzero_exit_status_unchanged_without_error_format() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    for status in [1, 7, 42, 125] {
        workspace.clear_logs();
        let output = workspace
            .base_command(&project)
            .arg("log")
            .env("FAKE_PODMAN_LOGS_STDOUT", format!("stdout for {status}\n"))
            .env("FAKE_PODMAN_LOGS_STDERR", format!("stderr for {status}\n"))
            .env("FAKE_PODMAN_LOGS_STATUS", status.to_string())
            .output_with_timeout()
            .unwrap_or_else(|error| panic!("status {status}: moat-ctl should run: {error}"));

        assert_eq!(
            output.status.code(),
            Some(status),
            "status {status}: log must return Podman's exit status unchanged; stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("stdout for {status}\n"),
            "status {status}: log must preserve Podman stdout verbatim"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("stderr for {status}\n"),
            "status {status}: log must preserve Podman stderr verbatim without structured error or State message output"
        );
        assert_eq!(
            workspace.podman_lifecycle_calls(),
            vec![string_args(&["logs", &container])],
            "status {status}: nonzero log status must not trigger retries or extra Podman calls"
        );
        assert!(
            workspace.nix_store_calls().is_empty(),
            "status {status}: log must not invoke nix-store; actual: {:?}",
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_spawn_failure_reports_structured_error_and_exits_1() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let empty_bin = workspace.root.join("empty-bin");
    fs::create_dir(&empty_bin).expect("empty bin directory should be creatable");

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("PATH", &empty_bin)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "log must report a structured failure when podman cannot spawn",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot run 'podman': "),
        "log spawn failure must use the structured moat-ctl error format; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("No such file or directory"),
        "log spawn failure must include the operating-system cause; actual: {stderr:?}"
    );
    assert!(
        !stderr.contains("hint:"),
        "log spawn failure must not add an unrelated hint; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "log spawn failure must not record tool calls; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "log spawn failure must not create the runtime or cache directory"
    );
}

#[test]
fn log_prefers_container_override_and_skips_config_and_project_root_resolution() {
    let workspace = Workspace::new();
    let override_container = "external-management-target";

    let output = workspace
        .base_command(&workspace.root)
        .arg("log")
        .env("NIX_MOAT_CTL_CONFIG", "{not valid lifecycle configuration")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", override_container)
        .env("FAKE_PODMAN_LOGS_STDOUT", "override logs\n")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log with NIX_MOAT_CONTAINER must succeed outside any project without lifecycle configuration; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "override logs\n",
        "log must pass Podman stdout through unchanged when targeting the container override"
    );
    assert!(
        output.stderr.is_empty(),
        "log must not emit State messages or parse configuration; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", override_container])],
        "log must target only the NIX_MOAT_CONTAINER override without checking container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "log must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    workspace.assert_podman_did_not_inherit_consumed_environment("log with container override");
}

#[test]
fn log_discovers_project_root_from_nested_directory_and_respects_identity_validation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/working-directory");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&nested)
        .arg("log")
        .env("FAKE_PODMAN_LOGS_STDOUT", "nested logs\n")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log must discover the project root from a nested current directory; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "nested logs\n",
        "log must pass Podman stdout through unchanged"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must derive the container name from the discovered project root"
    );

    let invalid_cases: [(&str, &str, OsString, &str); 3] = [
        (
            "empty container override",
            "NIX_MOAT_CONTAINER",
            OsString::from(""),
            "invalid environment variable NIX_MOAT_CONTAINER: value is empty",
        ),
        (
            "leading dash container override",
            "NIX_MOAT_CONTAINER",
            OsString::from("-leading-dash"),
            "invalid environment variable NIX_MOAT_CONTAINER: value must not start with '-'",
        ),
        (
            "empty project root override",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from(""),
            "invalid environment variable NIX_MOAT_PROJECT_ROOT: value is empty",
        ),
    ];
    for (case, name, value, expected) in invalid_cases {
        workspace.clear_logs();
        let output = workspace
            .base_command(&project)
            .arg("log")
            .env(name, &value)
            .output_with_timeout()
            .unwrap_or_else(|error| panic!("{case}: moat-ctl should run: {error}"));

        assert_failure(
            &output,
            &format!("{case}: log must reject invalid identity"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("moat-ctl: {expected}\nmoat-ctl: hint: enter the host devshell\n"),
            "{case}: log must report the shared identity error and host devshell hint"
        );
        assert!(
            workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{case}: invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
            workspace.podman_lifecycle_calls(),
            workspace.nix_store_calls()
        );
    }
}

#[test]
fn log_gives_podman_null_stdin_and_inherits_stdout_and_stderr() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let mut child = workspace
        .base_command(&project)
        .arg("log")
        .env("FAKE_PODMAN_LOGS_READ_STDIN", "1")
        .env("FAKE_PODMAN_LOGS_STDOUT", "streamed stdout\n")
        .env("FAKE_PODMAN_LOGS_STDERR", "streamed stderr\n")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("log invocation should spawn");
    child
        .stdin
        .take()
        .expect("log stdin should be piped")
        .write_all(b"input that must not reach podman\n")
        .expect("test input should be writable");
    let output = wait_for_child_output(child, "log null stdin and inherited streams");

    assert_eq!(
        output.status.code(),
        Some(0),
        "log with piped caller stdin should still succeed; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "streamed stdout\n",
        "log must pass Podman stdout through"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "streamed stderr\nstdin=EOF\n",
        "log must give Podman null stdin while inheriting stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must invoke podman logs once without a container pre-check"
    );
}

#[test]
fn log_mirrors_podman_termination_signal() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .base_command(&project)
        .arg("log")
        .env("FAKE_PODMAN_LOGS_SIGNAL", "TERM")
        .env("FAKE_PODMAN_LOGS_STDERR", "terminated\n")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_eq!(
        output.status.signal(),
        Some(libc::SIGTERM),
        "log must terminate with the same signal as Podman; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_stdout_empty(
        &output,
        "log must not add stdout when mirroring Podman termination",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "terminated\n",
        "log must preserve inherited stderr while mirroring Podman termination"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["logs", &container])],
        "log must invoke podman logs once before mirroring termination"
    );
}

#[test]
fn status_reports_absent_container_without_freshness_or_runtime_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("status", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status of an absent moat container must inspect successfully with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: absent\n",
            project.display()
        ),
        "status of an absent container must print ordered fields without freshness"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status of an absent container must only check container existence"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "status of an absent container must not create runtime or cache state"
    );
}

#[test]
fn status_reports_running_current_container_without_state_messages_or_server_access() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    let cache = seed_devshell_cache(&project, &fingerprint);
    let startup_socket = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");
    let server_socket_path = project.join(".nix-moat/server.sock");
    let _server_socket = UnixListener::bind(&server_socket_path)
        .expect("fake moat server command socket should be bindable");

    let output = workspace
        .command_for("status", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status of a running current moat container must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\nfreshness: current\n",
            project.display()
        ),
        "status of a running current container must print all four ordered fields"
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
        "status must inspect state and both fingerprints without mutating the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "status must leave the running container untouched"
    );
    cache.assert_intact("status of a running current moat container");
    let startup_metadata = fs::symlink_metadata(project.join(STARTUP_SOCKET_PATH))
        .expect("status must not remove the startup handshake socket");
    assert!(
        startup_metadata.file_type().is_socket(),
        "status must not touch the startup handshake socket"
    );
    let server_metadata = fs::symlink_metadata(&server_socket_path)
        .expect("status must not remove the moat server command socket");
    assert!(
        server_metadata.file_type().is_socket(),
        "status must not touch the moat server command socket"
    );
    drop(startup_socket);
}

#[test]
fn status_reports_stopped_stale_container_for_empty_watch_files() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(
        &container,
        false,
        EMPTY_MOAT_DEV_SHELL_FINGERPRINT,
        EMPTY_OPTIONS_FINGERPRINT,
    );

    let output = workspace
        .command_for("status", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status of a stopped container with empty watch files must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: stopped\nfreshness: stale\n",
            project.display()
        ),
        "empty watch files must report stale even when labels match empty fingerprints"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "empty watch files must be stale without inspecting fingerprint labels"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "status must leave the stopped container untouched"
    );
}

#[test]
fn status_reports_stale_when_either_fingerprint_label_is_mismatched_or_missing() {
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let wrong_moat = "0".repeat(64);
    let wrong_options = "1".repeat(64);
    let cases: [(&str, Option<&str>, Option<&str>); 4] = [
        (
            "mismatched moat devshell fingerprint",
            Some(&wrong_moat),
            Some(EMPTY_OPTIONS_FINGERPRINT),
        ),
        (
            "mismatched options fingerprint",
            Some(&fingerprint),
            Some(&wrong_options),
        ),
        (
            "missing moat devshell fingerprint",
            None,
            Some(EMPTY_OPTIONS_FINGERPRINT),
        ),
        ("missing options fingerprint", Some(&fingerprint), None),
    ];
    for (case, moat_label, options_label) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
        workspace.set_container_running(&container, true);
        if let Some(moat_label) = moat_label {
            workspace.set_container_label(&container, moat_label);
        }
        if let Some(options_label) = options_label {
            workspace.set_options_fingerprint(&container, options_label);
        }

        let output = workspace
            .command_for("status", &project, &["flake.lock"])
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_success(
            &output,
            &format!("{case} must inspect successfully with silent stderr"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "project_root: {}\ncontainer: {container}\nstate: running\nfreshness: stale\n",
                project.display()
            ),
            "{case} must report freshness stale"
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
            "{case} must inspect both fingerprint labels without mutating the container"
        );
    }
}

#[test]
fn status_requires_lifecycle_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("status")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&missing, "status without NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "status must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("status")
        .env("NIX_MOAT_CTL_CONFIG", "{")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&invalid_config, "status with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("status")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "status with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "status must reject forbidden Podman creation options before identity or tools"
    );

    fs::create_dir(project.join("watched-dir")).expect("watched directory should be creatable");
    let invalid_watch_file = workspace
        .command_for("status", &project, &["watched-dir"])
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(
        &invalid_watch_file,
        "status with an invalid watch file must fail before inspection",
    );
    assert_eq!(
        String::from_utf8_lossy(&invalid_watch_file.stderr),
        "moat-ctl: invalid watch file 'watched-dir': is a directory\n",
        "status must report invalid watch files before inspecting the container"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid status configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid status configuration must fail before any filesystem action"
    );
}

#[test]
fn status_honors_container_override_and_canonicalized_project_root() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root.join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let override_container = "management-target";
    workspace.set_current_container(override_container, true, &fingerprint);

    let output = workspace
        .command_for("status", &other_project, &["flake.lock"])
        .env("NIX_MOAT_PROJECT_ROOT", &link)
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status with identity overrides must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {override_container}\nstate: running\nfreshness: current\n",
            project.display()
        ),
        "status must print the canonical project root and container override"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == override_container)),
        "status must target only the NIX_MOAT_CONTAINER override; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    workspace
        .assert_podman_did_not_inherit_consumed_environment("status with environment variables");
}

#[test]
fn status_discovers_project_root_from_nested_current_directory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_for("status", &nested, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status must discover the project root from a nested current directory",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\nfreshness: current\n",
            project.display()
        ),
        "status must report the discovered project root and derived container"
    );
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == &container)),
        "status must target only the discovered project's container; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
}

#[test]
fn status_rejects_empty_and_malformed_identity_overrides_before_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let missing = workspace.root.join("missing-project");

    let cases: [(&str, &str, OsString, &str); 6] = [
        (
            "empty container",
            "NIX_MOAT_CONTAINER",
            OsString::from(""),
            "value is empty",
        ),
        (
            "leading dash container",
            "NIX_MOAT_CONTAINER",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character container",
            "NIX_MOAT_CONTAINER",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "empty project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from(""),
            "value is empty",
        ),
        (
            "relative project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
        (
            "missing project root",
            "NIX_MOAT_PROJECT_ROOT",
            missing.into_os_string(),
            "value does not exist",
        ),
    ];

    for (case, variable, value, detail) in cases {
        let output = workspace
            .command_for("status", &project, &[])
            .env(variable, &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable {variable}: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} must report validation detail and host devshell hint"
        );
    }
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn status_reports_container_exists_failure_without_inspecting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("status", &project, &[])
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "status must fail when container existence check fails",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether moat container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "status exists failure must name the check, container, and tool status"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![string_args(&["container", "exists", &container])],
        "status must not inspect after an existence check failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn status_reports_inspect_failure_without_printing_fields() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command_for("status", &project, &[])
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "status must fail when container inspection fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect moat container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "status inspect failure must name the operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "status must stop inspecting after the running-state inspection failure"
    );
    assert!(
        workspace.container_running(&container),
        "status inspection failure must leave the container untouched"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "status must not invoke nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn status_compares_configured_podman_create_options_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let options = ["--read-only"];
    workspace.set_running_with_labels(
        &container,
        true,
        &fingerprint,
        &expected_options_fingerprint(&options),
    );

    let output = workspace
        .base_command(&project)
        .arg("status")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &["flake.lock"], &options),
        )
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "status matching configured podman create options must succeed with silent stderr",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "project_root: {}\ncontainer: {container}\nstate: running\nfreshness: current\n",
            project.display()
        ),
        "status must compare the configured podman create options fingerprint"
    );
}
#[test]
fn restart_creates_absent_container_waits_for_handshake_and_prints_nothing_to_stdout() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of an absent container should create, start, and wait for readiness",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of an absent container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "restart of an absent container must reconcile like start without a stop call"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restart must leave the newly created container running"
    );
    assert_startup_socket_removed(&project, "restart creation handshake");
}

#[test]
fn restart_stops_running_current_container_then_starts_it_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let cache = seed_devshell_cache(&project, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a running current container must stop, then start and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart of a running current container must not realize the image; actual: {:?}",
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["start", &container]),
        ],
        "restart must stop a running current container exactly once and start it without recreating"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restarted current container must be running"
    );
    cache.assert_intact("restart of a running current container");
    assert_startup_socket_removed(&project, "restart of a running current container");
}

#[test]
fn restart_stops_running_current_legacy_container_then_starts_without_waiting() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("starting moat container '{container}'"),
        ],
        "restart of a running current legacy container must stop then start without waiting",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_no_podman_wait_call(&workspace, "restart of a running current legacy container");
    assert!(
        !project.join(".nix-moat").exists(),
        "restart without a handshake must not create .nix-moat"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "restarted legacy container must be running"
    );
}

#[test]
fn restart_stops_running_stale_container_then_recreates_once_and_preserves_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("new-lock"))]);
    let cache = seed_devshell_cache(&project, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("stopping moat container '{container}'"),
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a running stale container must stop, then recreate and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of a stale container must realize the pinned image derivation once"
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
        "restart must stop a stale running container once, remove it, and recreate it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must be running"
    );
    cache.assert_intact("restart of a running stale container");
    assert_startup_socket_removed(&project, "restart stale running handshake");
}

#[test]
fn restart_starts_stopped_current_container_without_stopping_it() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let cache = seed_devshell_cache(&project, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a stopped current container must start and wait without stopping",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart of a stopped current container must not realize the image; actual: {:?}",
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "restart of a stopped current container must start it without a stop call"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "started container must be running"
    );
    cache.assert_intact("restart of a stopped current container");
    assert_startup_socket_removed(&project, "restart stopped current handshake");
}

#[test]
fn restart_recreates_stale_stopped_container_without_stop_and_waits() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("watch file should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart of a stale stopped container must recreate and wait",
    );
    assert_stdout_empty(&output, "restart must not print export assignments");
    let lifecycle = workspace.podman_lifecycle_calls();
    assert!(
        !lifecycle
            .iter()
            .any(|call| call.first().is_some_and(|arg| arg == "stop")),
        "restart of a stale stopped container must not stop it; actual: {lifecycle:?}"
    );
    assert!(
        lifecycle
            .iter()
            .any(|call| call == &string_args(&["rm", &container])),
        "restart of a stale stopped container must remove it; actual: {lifecycle:?}"
    );
    assert!(
        workspace.container_running(&container),
        "recreated container must be running"
    );
    assert_startup_socket_removed(&project, "restart stale stopped handshake");
}

#[test]
fn restart_requires_lifecycle_config_and_validates_before_identity_or_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let missing = workspace
        .base_command(&project)
        .arg("restart")
        .env("NIX_MOAT_PROJECT_ROOT", "relative-project-root")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&missing, "restart without NIX_MOAT_CTL_CONFIG must fail");
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "restart must give host-devshell guidance when configuration is missing"
    );

    let invalid_config = workspace
        .base_command(&project)
        .arg("restart")
        .env("NIX_MOAT_CTL_CONFIG", "{")
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(&invalid_config, "restart with malformed config must fail");
    let stderr = String::from_utf8_lossy(&invalid_config.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must include the host-devshell hint; actual: {stderr:?}"
    );

    let forbidden_option = workspace
        .base_command(&project)
        .arg("restart")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &["--rm"]),
        )
        .env("NIX_MOAT_CONTAINER", "-invalid-container")
        .output_with_timeout()
        .expect("moat-ctl should run");
    assert_failure(
        &forbidden_option,
        "restart with forbidden podman create options must fail",
    );
    assert_eq!(
        String::from_utf8_lossy(&forbidden_option.stderr),
        "moat-ctl: invalid podman create option '--rm': is not allowed because nix-moat manages moat container identity and persistence\n",
        "restart must reject forbidden Podman creation options before identity or tools"
    );

    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid restart configuration must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid restart configuration must fail before any filesystem action"
    );
}

#[test]
fn restart_honors_container_override_and_canonicalized_project_root() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let other_project = workspace.create_project("other-project");
    let link = workspace.root.join("project-link");
    std::os::unix::fs::symlink(&project, &link).expect("project symlink should be creatable");
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let derived_container = expected_container_name("project", &project);
    let override_container = "management-target";
    workspace.set_current_container(&derived_container, true, &fingerprint);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &other_project, &["flake.lock"])
        .env("NIX_MOAT_PROJECT_ROOT", &link)
        .env("NIX_MOAT_CONTAINER", override_container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{override_container}'"),
            "waiting for moat server",
        ],
        "restart of an absent override container must create it",
    );
    assert_stdout_empty(&output, "restart must not print exports");
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "restart of an absent override container must realize the pinned image derivation once"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", override_container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                override_container,
                Some(&fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", override_container]),
        ],
        "restart must target only the override container and use the canonical project root"
    );
    assert!(
        workspace.container_exists(override_container)
            && workspace.container_running(override_container),
        "override container must be created and running"
    );
    assert!(
        workspace.container_exists(&derived_container)
            && workspace.container_running(&derived_container),
        "restart must not touch the derived container when overridden"
    );
}

#[test]
fn restart_discovers_project_root_from_nested_current_directory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let nested = project.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &nested, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart must discover the project root from a nested current directory",
    );
    assert_stdout_empty(&output, "restart must not print exports");
    assert!(
        workspace
            .podman_lifecycle_calls()
            .iter()
            .all(|call| call.iter().any(|arg| arg == &container)),
        "restart must target the discovered project's container; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
}

#[test]
fn restart_rejects_empty_and_malformed_identity_overrides_before_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let cases: [(&str, &str, OsString, &str); 5] = [
        (
            "empty container",
            "NIX_MOAT_CONTAINER",
            OsString::from(""),
            "value is empty",
        ),
        (
            "leading dash container",
            "NIX_MOAT_CONTAINER",
            OsString::from("-leading-dash"),
            "value must not start with '-'",
        ),
        (
            "invalid character container",
            "NIX_MOAT_CONTAINER",
            OsString::from("bad/name"),
            "value must contain only ASCII letters, digits, '_', '.', and '-'",
        ),
        (
            "empty project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from(""),
            "value is empty",
        ),
        (
            "relative project root",
            "NIX_MOAT_PROJECT_ROOT",
            OsString::from("relative-project-root"),
            "value is not an absolute path",
        ),
    ];

    for (case, variable, value, detail) in cases {
        let output = workspace
            .command_for("restart", &project, &[])
            .env(variable, &value)
            .output_with_timeout()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{case} must fail as an invalid environment value"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid environment variable {variable}: {detail}\nmoat-ctl: hint: enter the host devshell\n"
            ),
            "{case} must report validation detail and host devshell hint"
        );
    }
    assert!(
        workspace.podman_lifecycle_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "invalid identity must fail before invoking tools; podman: {:?}, nix-store: {:?}",
        workspace.podman_lifecycle_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "invalid identity must fail before any filesystem action"
    );
}

#[test]
fn restart_hides_consumed_environment_from_child_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = "restart-env-hygiene";

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_for("restart", &project, &[])
        .env("NIX_MOAT_PROJECT_ROOT", &project)
        .env("NIX_MOAT_CONTAINER", container)
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "restart with identity overrides should succeed",
    );
    assert_stdout_empty(&output, "restart must not print exports");
    workspace
        .assert_children_did_not_inherit_consumed_environment("restart with environment variables");
}

#[test]
fn restart_reports_stop_failure_after_stopping_state_message_and_leaves_container_running() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command_for("restart", &project, &[])
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(&output, "restart must fail when podman stop fails");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: stopping moat container '{container}'\nmoat-ctl: cannot stop moat container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "restart stop failure must keep the stopping state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "restart stop failure must not run reconciliation or invoke other podman commands"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after restart stop failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "restart must not invoke nix-store when stop fails; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn restart_early_container_exit_fails_with_status_and_cleans_socket() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_for("restart", &project, &[])
        .env("FAKE_PODMAN_WAIT_CONTAINER_STATUS", "17")
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "restart must fail when the container exits before readiness",
    );
    let expected_stderr = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot wait for moat server: moat container '{container}' exited with status 17 before the server-start handshake\nmoat-ctl: hint: inspect moat container logs with 'podman logs {container}'\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "restart early exit must use the existing wait failure diagnostic"
    );
    assert_stdout_empty(&output, "restart early exit must not write to stdout");
    assert_startup_socket_removed(&project, "restart early exit cleanup");
}

#[test]
fn restart_running_container_with_active_startup_listener_fails_before_stopping() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("restart", &project, &["flake.lock"])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl restart before stopping a running container",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
        ],
        "active startup listener must fail before stopping or otherwise mutating the container; actual calls: {:?}",
        workspace.podman_lifecycle_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain running after active startup listener failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "active startup listener must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "restart must not remove another process's active startup socket"
    );
    drop(listener);
}

#[test]
fn restart_active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command_for("restart", &project, &[])
        .output_with_timeout()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl restart",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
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
        "restart must not remove another process's active startup socket"
    );
    drop(listener);
}
