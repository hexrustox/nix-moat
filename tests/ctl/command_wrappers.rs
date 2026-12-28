//! Command wrapper generation, publication, and shell-hook export behavior.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use super::*;

fn wrapper_dir_from_stdout(stdout: &[u8], context: &str) -> PathBuf {
    let text = String::from_utf8(stdout.to_vec())
        .unwrap_or_else(|error| panic!("{context}: stdout should be UTF-8: {error}"));
    let prefix = format!("export {COMMAND_WRAPPER_DIR_ENV}=");
    let line = text
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| {
            panic!(
                "{context}: expected wrapper directory export with prefix {prefix:?}; actual stdout: {text:?}"
            )
        });
    let quoted = line
        .strip_prefix(&prefix)
        .expect("matched prefix should strip");
    let inner = quoted
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .unwrap_or_else(|| {
            panic!(
                "{context}: expected single-quoted wrapper directory path; actual line: {line:?}"
            )
        });
    PathBuf::from(inner.replace("'\\''", "'"))
}

fn spec_wrapper(name: &str, command: &[&str], options: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "kind": "spec",
        "name": name,
        "command": command,
        "options": options,
    })
}

fn package_wrapper(store_path: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "package",
        "storePath": store_path,
    })
}

const FIXTURE_PACKAGE_PATH: &str = "/nix/store/55555555555555555555555555555555-fixture-package";

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents)
        .unwrap_or_else(|error| panic!("executable {path:?} should be writable: {error}"));
    fs::set_permissions(path, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("executable {path:?} should be chmod-able: {error}"));
}

fn write_client_script(path: &Path) {
    let script = r#"#!/bin/sh
{ printf '%s\0' "$0" "$@"; } > "$FAKE_CLIENT_LOG"
exit "${FAKE_CLIENT_EXIT:-0}"
"#;
    fs::write(path, script)
        .unwrap_or_else(|error| panic!("fake client script {path:?} should be writable: {error}"));
    fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap_or_else(|error| {
        panic!("fake client script {path:?} should be executable: {error}")
    });
}

fn set_current_container_for_watch_file(
    workspace: &Workspace,
    project: &Path,
    container: &str,
    watch_file: &str,
) -> String {
    fs::write(project.join(watch_file), "locked").expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint("moat", &[(watch_file, Some("locked"))]);
    workspace.set_current_container(container, true, &fingerprint);
    fingerprint
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end wrapper contract workflow covers generation, export, script bytes, and execution"
)]
fn explicit_wrapper_is_generated_after_lifecycle_exported_and_executes_client_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let client_path = workspace.root().join("moat client's path");
    write_client_script(&client_path);
    let client_path_text = client_path
        .to_str()
        .expect("fake client path should be UTF-8")
        .to_owned();
    let wrappers = serde_json::json!([spec_wrapper(
        "say-hi",
        &["echo", "hello world", "it's $HOME; echo pwned"],
        &["--cwd", "/a b", "-e", "X=it's"],
    )]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_wrappers(&project, &client_path_text, &wrappers)
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "explicit command wrapper generation should succeed after lifecycle readiness",
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "explicit wrappers must not run extra podman container commands",
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "explicit wrapper generation must not inspect packages with podman exec; calls: {:?}",
        workspace.podman_calls()
    );

    let wrapper_dir = wrapper_dir_from_stdout(&output.stdout, "explicit wrapper export");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout_with_wrapper_dir(&project, &container, &wrapper_dir),
        "shell-hook must export project identity followed by the wrapper directory"
    );
    let command_wrappers_root = project.join(".nix-moat/command-wrappers");
    assert_eq!(
        wrapper_dir.parent().and_then(Path::parent),
        Some(command_wrappers_root.as_path()),
        "wrapper directory must be the bin directory under a content-addressed hash"
    );
    let hash_dir = wrapper_dir
        .parent()
        .expect("wrapper bin directory should have a hash parent");
    let hash = hash_dir
        .file_name()
        .and_then(|name| name.to_str())
        .expect("wrapper hash directory name should be UTF-8");
    assert_eq!(
        hash.len(),
        64,
        "wrapper hash directory name should be a SHA-256 digest; actual: {hash:?}"
    );
    assert!(
        hash.bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "wrapper hash directory name should be lowercase hexadecimal; actual: {hash:?}"
    );
    let gitignore = fs::read_to_string(project.join(".nix-moat/.gitignore"))
        .expect(".nix-moat/.gitignore should be written when publishing wrappers");
    assert!(
        gitignore.lines().any(|line| line == "*"),
        ".nix-moat/.gitignore must ignore wrapper artifacts; actual: {gitignore:?}"
    );

    let wrapper_path = wrapper_dir.join("say-hi");
    let metadata = fs::metadata(&wrapper_path)
        .unwrap_or_else(|error| panic!("wrapper {wrapper_path:?} should exist: {error}"));
    assert!(
        metadata.is_file(),
        "wrapper {wrapper_path:?} should be a regular executable file"
    );
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o755,
        "wrapper {wrapper_path:?} must be executable with mode 0755"
    );
    let script = fs::read_to_string(&wrapper_path)
        .unwrap_or_else(|error| panic!("wrapper {wrapper_path:?} should be readable: {error}"));
    let quoted_client = shell_quote(&client_path_text);
    let expected_script = format!(
        "#!/bin/sh\nexec {quoted_client} '--cwd' '/a b' '-e' 'X=it'\\''s' 'echo' 'hello world' 'it'\\''s $HOME; echo pwned' \"$@\"\n"
    );
    assert_eq!(
        script, expected_script,
        "wrapper script must exec the absolute client path with options, command tokens, and forwarded arguments"
    );

    let log_path = workspace.root().join("fake-client.log");
    let caller_args = ["arg one", "two'three", "$VAR", "; echo pwned", ""];
    let status = Command::new(&wrapper_path)
        .args(caller_args)
        .env("FAKE_CLIENT_LOG", &log_path)
        .env("FAKE_CLIENT_EXIT", "23")
        .status()
        .unwrap_or_else(|error| panic!("wrapper {wrapper_path:?} should execute: {error}"));
    assert_eq!(
        status.code(),
        Some(23),
        "wrapper must preserve the invoked client exit status"
    );
    let received = fs::read(&log_path).expect("fake client log should be written");
    let mut fields: Vec<&[u8]> = received.split(|byte| *byte == 0).collect();
    assert_eq!(
        fields.pop(),
        Some(b"".as_slice()),
        "fake client NUL-separated log should end with a trailing NUL sentinel"
    );
    let expected_fields: Vec<&[u8]> = std::iter::once(client_path_text.as_bytes())
        .chain([b"--cwd".as_slice(), b"/a b", b"-e", b"X=it's"])
        .chain([
            b"echo".as_slice(),
            b"hello world",
            b"it's $HOME; echo pwned",
        ])
        .chain(caller_args.iter().map(|argument| argument.as_bytes()))
        .collect();
    assert_eq!(
        fields, expected_fields,
        "wrapper must forward options, command tokens, and caller arguments verbatim in order"
    );
    assert!(
        !project.join("pwned").exists(),
        "wrapper must not evaluate shell metacharacters embedded in tokens or caller arguments"
    );
}

#[test]
fn wrapper_configuration_does_not_affect_container_labels_fingerprints_image_or_launcher_configuration()
 {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked")
        .expect("watch file should be writable for wrapper configuration test");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let wrappers = serde_json::json!([spec_wrapper(
        "tool",
        &["tool", "--flag"],
        &["--cwd", "/work"],
    )]);

    workspace.arm_ready_once(&project);
    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh wrapper configuration entry should emit only existing lifecycle State messages",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "wrapper configuration must not realize project packages or change the moat image realization"
    );
    assert_eq!(
        workspace.podman_lifecycle_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "wrapper configuration must not alter moat container creation arguments, labels, fingerprints, image, or launcher configuration"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint.clone()),
        "wrapper configuration must not alter the moat devshell fingerprint label"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "wrapper configuration must not alter the options fingerprint label"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "wrapper configuration must not alter launcher configuration"
    );
    let wrapper_dir =
        wrapper_dir_from_stdout(&output.stdout, "non-impact wrapper configuration export");
    assert!(
        wrapper_dir.join("tool").is_file(),
        "wrapper configuration should still generate command wrappers after container creation; wrapper directory: {wrapper_dir:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end package discovery workflow checks inspection, selection, scripts, and forwarding"
)]
fn package_wrappers_are_discovered_from_container_bin_and_forward_arguments() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let bin = workspace.create_fake_package_bin(FIXTURE_PACKAGE_PATH);
    write_executable(&bin.join("tool-one"), "#!/bin/sh\nexit 0\n");
    std::os::unix::fs::symlink("tool-one", bin.join("linked-tool"))
        .expect("executable symlink should be creatable in fake package bin");
    fs::write(bin.join("notes"), "not executable\n")
        .expect("non-executable file should be writable in fake package bin");
    fs::set_permissions(bin.join("notes"), Permissions::from_mode(0o644))
        .expect("non-executable file permissions should be settable");
    fs::create_dir(bin.join("subcommand"))
        .expect("directory entry should be creatable in fake package bin");
    std::os::unix::fs::symlink("missing-target", bin.join("broken-link"))
        .expect("broken symlink should be creatable in fake package bin");

    let client_path = workspace.root().join("moat-client");
    write_client_script(&client_path);
    let client_path_text = client_path
        .to_str()
        .expect("fake client path should be UTF-8")
        .to_owned();
    let wrappers = serde_json::json!([package_wrapper(FIXTURE_PACKAGE_PATH)]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            &client_path_text,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_success(
        &output,
        "package wrapper generation with a running current container should succeed silently",
    );
    let wrapper_dir = wrapper_dir_from_stdout(&output.stdout, "package wrapper export");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout_with_wrapper_dir(&project, &container, &wrapper_dir),
        "shell-hook must export project identity followed by the package wrapper directory"
    );
    let mut wrapper_names: Vec<String> = fs::read_dir(&wrapper_dir)
        .unwrap_or_else(|error| {
            panic!("wrapper directory {wrapper_dir:?} should be readable: {error}")
        })
        .map(|entry| {
            entry
                .expect("wrapper entry should be readable")
                .file_name()
                .into_string()
                .expect("wrapper name should be UTF-8")
        })
        .collect();
    wrapper_names.sort();
    assert_eq!(
        wrapper_names,
        vec!["linked-tool".to_owned(), "tool-one".to_owned()],
        "only direct executable regular files and executable symlinks should become package wrappers"
    );

    let exec_calls: Vec<Vec<String>> = workspace
        .podman_calls()
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some("exec"))
        .collect();
    assert_eq!(
        exec_calls.len(),
        1,
        "one package entry should inspect its bin directory with one podman exec; calls: {:?}",
        workspace.podman_calls()
    );
    let exec = &exec_calls[0];
    assert_eq!(
        exec.get(1).map(String::as_str),
        Some(container.as_str()),
        "podman exec must target the moat container; actual exec call: {exec:?}"
    );
    assert_eq!(
        (
            exec.get(2).map(String::as_str),
            exec.get(3).map(String::as_str),
            exec.get(5).map(String::as_str),
            exec.get(6).map(String::as_str),
        ),
        (
            Some("sh"),
            Some("-c"),
            Some("moat-inspect"),
            Some(FIXTURE_PACKAGE_PATH),
        ),
        "podman exec must run the shell inspection script against the package bin output path; actual exec call: {exec:?}"
    );

    let quoted_client = shell_quote(&client_path_text);
    for name in ["linked-tool", "tool-one"] {
        let wrapper_path = wrapper_dir.join(name);
        let metadata = fs::metadata(&wrapper_path)
            .unwrap_or_else(|error| panic!("wrapper {wrapper_path:?} should exist: {error}"));
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o755,
            "package wrapper {wrapper_path:?} must be executable with mode 0755"
        );
        let script = fs::read_to_string(&wrapper_path)
            .unwrap_or_else(|error| panic!("wrapper {wrapper_path:?} should be readable: {error}"));
        assert_eq!(
            script,
            format!("#!/bin/sh\nexec {quoted_client} '{name}' \"$@\"\n"),
            "package wrapper {name:?} must use the explicit wrapper script contract"
        );
    }

    let log_path = workspace.root().join("package-client.log");
    let caller_args = ["arg one", "two'three", "$VAR", "; echo pwned", ""];
    let status = Command::new(wrapper_dir.join("tool-one"))
        .args(caller_args)
        .env("FAKE_CLIENT_LOG", &log_path)
        .env("FAKE_CLIENT_EXIT", "19")
        .status()
        .unwrap_or_else(|error| panic!("package wrapper should execute: {error}"));
    assert_eq!(
        status.code(),
        Some(19),
        "package wrapper must preserve the invoked client exit status"
    );
    let received = fs::read(&log_path).expect("fake client log should be written");
    let mut fields: Vec<&[u8]> = received.split(|byte| *byte == 0).collect();
    assert_eq!(
        fields.pop(),
        Some(b"".as_slice()),
        "fake client NUL-separated log should end with a trailing NUL sentinel"
    );
    let expected_fields: Vec<&[u8]> = std::iter::once(client_path_text.as_bytes())
        .chain([b"tool-one".as_slice()])
        .chain(caller_args.iter().map(|argument| argument.as_bytes()))
        .collect();
    assert_eq!(
        fields, expected_fields,
        "package wrapper must invoke the moat client with the discovered command and forward caller arguments verbatim in order"
    );
}

#[test]
fn package_wrappers_are_inspected_only_after_container_and_server_ready() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let bin = workspace.create_fake_package_bin(FIXTURE_PACKAGE_PATH);
    write_executable(&bin.join("tool-one"), "#!/bin/sh\nexit 0\n");
    let client_path = workspace.root().join("moat-client");
    write_client_script(&client_path);
    let client_path_text = client_path
        .to_str()
        .expect("fake client path should be UTF-8")
        .to_owned();
    let wrappers = serde_json::json!([package_wrapper(FIXTURE_PACKAGE_PATH)]);

    let mut command = workspace
        .command_with_wrappers(&project, &client_path_text, &wrappers)
        .build();
    let child = RunningChild::spawn(&mut command, "package wrapper fresh entry");
    wait_for_startup_socket(&project, "package wrapper fresh entry");
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "package bin inspection must wait until the moat server is ready; calls before readiness: {:?}",
        workspace.podman_calls()
    );

    workspace.step_handshake(
        &project,
        HandshakeReaction::Ready,
        "package wrapper fresh entry readiness",
    );
    let output = child.wait("package wrapper fresh entry completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "package wrapper generation should succeed after lifecycle readiness",
    );
    let lifecycle_calls = workspace.podman_lifecycle_calls();
    let start_index = lifecycle_calls
        .iter()
        .position(|call| call.first().map(String::as_str) == Some("start"))
        .unwrap_or_else(|| {
            panic!(
                "fresh package wrapper entry should start the container; actual podman calls: {lifecycle_calls:?}"
            )
        });
    let exec_index = lifecycle_calls
        .iter()
        .position(|call| call.first().map(String::as_str) == Some("exec"))
        .unwrap_or_else(|| {
            panic!(
                "fresh package wrapper entry should inspect its package with podman exec; actual podman calls: {lifecycle_calls:?}"
            )
        });
    assert!(
        exec_index > start_index,
        "package bin inspection must run after the moat container starts; actual podman calls: {lifecycle_calls:?}"
    );
    let wrapper_dir = wrapper_dir_from_stdout(&output.stdout, "fresh package wrapper export");
    assert!(
        wrapper_dir.join("tool-one").is_file(),
        "fresh package wrapper entry should publish discovered wrappers; wrapper directory: {wrapper_dir:?}"
    );
}

#[test]
fn package_inspection_failures_fail_without_publishing_or_exporting() {
    enum Setup {
        MissingStorePath,
        MissingBinDirectory,
        EmptyBin,
        InvalidName,
    }

    let cases = [
        (
            "missing store path",
            Setup::MissingStorePath,
            "store path does not exist in the moat container",
        ),
        (
            "missing bin directory",
            Setup::MissingBinDirectory,
            "bin directory is missing from the package output",
        ),
        (
            "empty bin directory",
            Setup::EmptyBin,
            "bin directory contains no usable executables",
        ),
        (
            "invalid discovered name",
            Setup::InvalidName,
            "invalid command wrapper name 'bad name' for package",
        ),
    ];

    for (label, setup, expected_detail) in cases {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let container = expected_container_name("project", &project);
        let fingerprint =
            set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
        let cache = seed_devshell_cache(&project, &fingerprint);
        match setup {
            Setup::MissingStorePath => {}
            Setup::MissingBinDirectory => {
                workspace.create_fake_package_store(FIXTURE_PACKAGE_PATH);
            }
            Setup::EmptyBin => {
                let bin = workspace.create_fake_package_bin(FIXTURE_PACKAGE_PATH);
                fs::write(bin.join("notes"), "not executable\n")
                    .expect("non-executable file should be writable");
                fs::set_permissions(bin.join("notes"), Permissions::from_mode(0o644))
                    .expect("non-executable permissions should be settable");
                fs::create_dir(bin.join("subcommand"))
                    .expect("directory entry should be creatable");
                std::os::unix::fs::symlink("missing-target", bin.join("broken-link"))
                    .expect("broken symlink should be creatable");
            }
            Setup::InvalidName => {
                let bin = workspace.create_fake_package_bin(FIXTURE_PACKAGE_PATH);
                write_executable(&bin.join("good-tool"), "#!/bin/sh\nexit 0\n");
                write_executable(&bin.join("bad name"), "#!/bin/sh\nexit 0\n");
            }
        }
        let wrappers = serde_json::json!([package_wrapper(FIXTURE_PACKAGE_PATH)]);

        let output = workspace
            .command_with_watch_files_and_wrappers(
                &project,
                &["flake.lock"],
                MOAT_CLIENT_PATH,
                &wrappers,
            )
            .run("moat-ctl should run");

        assert_failure(
            &output,
            &format!("{label} package inspection failure must fail shell-hook"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: ") && stderr.contains(expected_detail),
            "{label} error must include {expected_detail:?}; actual: {stderr:?}"
        );
        assert!(
            stderr.contains(FIXTURE_PACKAGE_PATH),
            "{label} error must identify the package path {FIXTURE_PACKAGE_PATH:?}; actual: {stderr:?}"
        );
        assert!(
            !stderr.contains(COMMAND_WRAPPER_DIR_ENV),
            "{label} failure must not export or mention a wrapper directory path; actual: {stderr:?}"
        );
        assert!(
            !project.join(".nix-moat/command-wrappers").exists(),
            "{label} failure must not publish or stage partial wrapper directories"
        );
        cache.assert_intact(&format!("{label} package inspection failure"));
    }
}

#[test]
fn podman_exec_failure_reports_structured_error_without_publishing() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let fingerprint =
        set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let cache = seed_devshell_cache(&project, &fingerprint);
    let wrappers = serde_json::json!([package_wrapper(FIXTURE_PACKAGE_PATH)]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .env("FAKE_PODMAN_FAIL_EXEC", "1")
        .env("FAKE_PODMAN_FAIL_STATUS", "42")
        .env("FAKE_PODMAN_FAIL_STDERR", "container exec failed\n")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "podman exec failure must fail shell-hook with empty stdout",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect package '{FIXTURE_PACKAGE_PATH}' in moat container '{container}': 'podman' exited with status 42\ncontainer exec failed\n"
        ),
        "podman exec failure must name the package and container, preserve Podman status and raw stderr"
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "podman exec failure must not publish or stage wrapper directories"
    );
    cache.assert_intact("podman exec failure");
}

#[test]
fn lifecycle_failure_prevents_package_inspection_and_publication() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let bin = workspace.create_fake_package_bin(FIXTURE_PACKAGE_PATH);
    write_executable(&bin.join("tool-one"), "#!/bin/sh\nexit 0\n");
    let wrappers = serde_json::json!([package_wrapper(FIXTURE_PACKAGE_PATH)]);

    let output = workspace
        .command_with_wrappers(&project, MOAT_CLIENT_PATH, &wrappers)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "container creation failure must fail shell-hook before inspecting package bins",
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "lifecycle failure must not inspect package bins with podman exec; calls: {:?}",
        workspace.podman_calls()
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "lifecycle failure must not publish or stage command wrappers"
    );
}

#[test]
fn empty_wrappers_skip_generation_and_do_not_export_or_touch_path_state() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let wrappers = serde_json::json!([]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .env(COMMAND_WRAPPER_DIR_ENV, "/stale/wrapper/dir")
        .run("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[],
        "empty commandWrappers should reuse the current running container silently",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "empty commandWrappers must export only project identity and no wrapper directory"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "empty commandWrappers must not create .nix-moat or wrapper directories"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "empty commandWrappers must not invoke podman exec; calls: {:?}",
        workspace.podman_calls()
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "hash stability, reuse, invalidation, and unrelated configuration checks share one workflow"
)]
fn wrapper_hash_is_stable_changes_with_relevant_config_and_reuses_completed_directory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let wrappers = serde_json::json!([spec_wrapper("tool", &["tool"], &[])]);
    let command = workspace.command_with_watch_files_and_wrappers(
        &project,
        &["flake.lock"],
        MOAT_CLIENT_PATH,
        &wrappers,
    );
    let first = command.run("moat-ctl should run");
    assert_success(
        &first,
        "initial wrapper publication with a running current container should succeed silently",
    );
    let first_dir = wrapper_dir_from_stdout(&first.stdout, "first wrapper export");
    let first_hash_dir = first_dir
        .parent()
        .expect("wrapper bin directory should have a hash parent")
        .to_path_buf();
    let marker = first_hash_dir.join("reuse-marker");
    fs::write(&marker, "preserved\n").expect("marker in wrapper hash directory should be writable");
    let original_script =
        fs::read(first_dir.join("tool")).expect("wrapper script should be readable");
    workspace.clear_logs();

    let second = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .run("moat-ctl should run");
    assert_success(
        &second,
        "repeating the same wrapper configuration should succeed silently",
    );
    assert_eq!(
        wrapper_dir_from_stdout(&second.stdout, "second wrapper export"),
        first_dir,
        "wrapper directory path must be stable for identical configuration"
    );
    assert_eq!(
        fs::read(&marker).expect("reuse marker should remain readable"),
        b"preserved\n",
        "an existing completed wrapper directory must be reused without rewriting or cleaning it"
    );
    assert_eq!(
        fs::read(first_dir.join("tool")).expect("wrapper script should remain readable"),
        original_script,
        "reusing a completed wrapper directory must leave its scripts unchanged"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "explicit wrapper reuse must not inspect packages with podman exec; calls: {:?}",
        workspace.podman_calls()
    );

    let changed_wrappers = serde_json::json!([spec_wrapper("tool", &["other"], &[])]);
    let changed = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &changed_wrappers,
        )
        .run("moat-ctl should run");
    assert_success(
        &changed,
        "changing wrapper configuration with a running current container should succeed silently",
    );
    let changed_dir = wrapper_dir_from_stdout(&changed.stdout, "changed wrapper export");
    assert_ne!(
        changed_dir, first_dir,
        "changing wrapper-relevant configuration must publish into a different content-addressed directory"
    );
    assert!(
        first_hash_dir.is_dir() && marker.is_file(),
        "publishing a new wrapper configuration must leave old wrapper directories untouched"
    );

    let changed_client = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            "/nix/store/44444444444444444444444444444444-nix-moat/bin/moat",
            &wrappers,
        )
        .run("moat-ctl should run");
    assert_success(
        &changed_client,
        "changing the moat client path with a running current container should succeed silently",
    );
    let changed_client_dir =
        wrapper_dir_from_stdout(&changed_client.stdout, "changed client wrapper export");
    assert_ne!(
        changed_client_dir, first_dir,
        "changing moatClientPath must change the wrapper directory hash"
    );
    assert_ne!(
        changed_client_dir, changed_dir,
        "changing moatClientPath must not reuse a directory for different wrapper configuration"
    );

    let unrelated_change = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json_with_wrappers(
                "moat",
                "nix-moat:unrelated-image",
                IMAGE_PATH,
                IMAGE_DRV,
                &["flake.lock"],
                &[],
                MOAT_CLIENT_PATH,
                &wrappers,
            ),
        )
        .run("moat-ctl should run");
    assert_success(
        &unrelated_change,
        "changing unrelated lifecycle configuration with a running current container should succeed silently",
    );
    assert_eq!(
        wrapper_dir_from_stdout(&unrelated_change.stdout, "unrelated change wrapper export"),
        first_dir,
        "unrelated lifecycle fields must not change the wrapper directory hash"
    );

    fs::write(project.join("other.lock"), "locked")
        .expect("additional watch file should be writable");
    let watch_fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[
            ("flake.lock", Some("locked")),
            ("other.lock", Some("locked")),
        ],
    );
    workspace.set_running_with_labels(
        &container,
        true,
        &watch_fingerprint,
        EMPTY_OPTIONS_FINGERPRINT,
    );
    let changed_watch_files = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json_with_wrappers(
                "moat",
                IMAGE_REF,
                IMAGE_PATH,
                IMAGE_DRV,
                &["flake.lock", "other.lock"],
                &[],
                MOAT_CLIENT_PATH,
                &wrappers,
            ),
        )
        .run("moat-ctl should run");
    assert_success(
        &changed_watch_files,
        "changing watch files with a current container should succeed silently",
    );
    assert_eq!(
        wrapper_dir_from_stdout(
            &changed_watch_files.stdout,
            "changed watch files wrapper export"
        ),
        first_dir,
        "changing watchFiles must not change the wrapper directory hash"
    );

    let options = ["--network=host"];
    let options_fingerprint = expected_options_fingerprint(&options);
    workspace.set_running_with_labels(&container, true, &watch_fingerprint, &options_fingerprint);
    let changed_options = workspace
        .base_command(&project)
        .arg("shell-hook")
        .env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json_with_wrappers(
                "moat",
                IMAGE_REF,
                IMAGE_PATH,
                IMAGE_DRV,
                &["flake.lock", "other.lock"],
                &options,
                MOAT_CLIENT_PATH,
                &wrappers,
            ),
        )
        .run("moat-ctl should run");
    assert_success(
        &changed_options,
        "changing Podman creation options with a current container should succeed silently",
    );
    assert_eq!(
        wrapper_dir_from_stdout(&changed_options.stdout, "changed options wrapper export"),
        first_dir,
        "changing podmanCreateOptions must not change the wrapper directory hash"
    );
}

#[test]
fn package_wrapper_hash_changes_with_package_store_path_and_reuses_completed_directory() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let package_a = "/nix/store/55555555555555555555555555555555-fixture-package-a";
    let package_b = "/nix/store/66666666666666666666666666666666-fixture-package-b";
    for package in [package_a, package_b] {
        let bin = workspace.create_fake_package_bin(package);
        write_executable(&bin.join("tool"), "#!/bin/sh\nexit 0\n");
    }
    let wrappers_a = serde_json::json!([package_wrapper(package_a)]);
    let first = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers_a,
        )
        .run("moat-ctl should run");
    assert_success(
        &first,
        "initial package wrapper publication with a running current container should succeed silently",
    );
    let first_dir = wrapper_dir_from_stdout(&first.stdout, "first package wrapper export");
    let first_hash_dir = first_dir
        .parent()
        .expect("wrapper bin directory should have a hash parent")
        .to_path_buf();
    let marker = first_hash_dir.join("reuse-marker");
    fs::write(&marker, "preserved\n")
        .expect("marker in package wrapper hash directory should be writable");

    let repeated = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers_a,
        )
        .run("moat-ctl should run");
    assert_success(
        &repeated,
        "repeating the same package wrapper configuration should succeed silently",
    );
    assert_eq!(
        wrapper_dir_from_stdout(&repeated.stdout, "repeated package wrapper export"),
        first_dir,
        "identical package wrapper configuration must reuse the same content-addressed directory"
    );
    assert_eq!(
        fs::read(&marker).expect("reuse marker should remain readable"),
        b"preserved\n",
        "reusing a completed package wrapper directory must leave it untouched"
    );

    let wrappers_b = serde_json::json!([package_wrapper(package_b)]);
    let changed = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers_b,
        )
        .run("moat-ctl should run");
    assert_success(
        &changed,
        "changing package wrapper store path should succeed silently",
    );
    let changed_dir = wrapper_dir_from_stdout(&changed.stdout, "changed package wrapper export");
    assert_ne!(
        changed_dir, first_dir,
        "changing the package store path in commandWrappers must change the content-addressed directory hash"
    );
    assert!(
        first_hash_dir.is_dir() && marker.is_file(),
        "publishing a changed package wrapper configuration must leave old wrapper directories untouched"
    );
}

#[test]
fn wrapper_publication_failure_fails_without_export_publishing_partial_output_or_touching_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let fingerprint =
        set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let cache = seed_devshell_cache(&project, &fingerprint);
    fs::write(project.join(".nix-moat/command-wrappers"), "blocked\n")
        .expect("blocking command-wrappers path should be writable");
    let wrappers = serde_json::json!([spec_wrapper("tool", &["tool"], &[])]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "wrapper publication failure must fail shell-hook with empty stdout and structured stderr",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot ") && stderr.contains("command-wrappers"),
        "publication failure must name the wrapper directory operation and path; actual: {stderr:?}"
    );
    assert!(
        !stderr.contains(COMMAND_WRAPPER_DIR_ENV),
        "publication failure must not export or mention a wrapper directory path; actual: {stderr:?}"
    );
    assert_eq!(
        fs::read_to_string(project.join(".nix-moat/command-wrappers"))
            .expect("blocking path should remain readable"),
        "blocked\n",
        "failed publication must not replace or partially publish over the blocking path"
    );
    cache.assert_intact("failed wrapper publication");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "wrapper publication failure on a running current container must not realize the image"
    );
}

#[test]
fn wrapper_write_failure_removes_staging_and_publishes_no_partial_wrappers() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let fingerprint =
        set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let cache = seed_devshell_cache(&project, &fingerprint);
    let overlong_name = "a".repeat(300);
    let wrappers = serde_json::json!([
        spec_wrapper("good", &["good"], &[]),
        spec_wrapper(&overlong_name, &["overlong"], &[]),
    ]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "staged wrapper write failure must fail shell-hook without exporting assignments",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot write command wrapper "),
        "staged wrapper write failure must name the wrapper write operation and path; actual: {stderr:?}"
    );
    assert!(
        !stderr.contains(COMMAND_WRAPPER_DIR_ENV),
        "staged wrapper write failure must not export or mention a wrapper directory path; actual: {stderr:?}"
    );
    let wrappers_root = project.join(".nix-moat/command-wrappers");
    assert!(
        wrappers_root.is_dir(),
        "staged wrapper write failure should leave the wrapper root directory after cleanup; actual root: {wrappers_root:?}"
    );
    let mut entries: Vec<String> = fs::read_dir(&wrappers_root)
        .unwrap_or_else(|error| {
            panic!(
                "wrapper root {wrappers_root:?} should be readable after staged write failure: {error}"
            )
        })
        .map(|entry| {
            entry
                .expect("wrapper root entry should be readable")
                .file_name()
                .into_string()
                .expect("wrapper root entry name should be UTF-8")
        })
        .collect();
    entries.sort();
    assert!(
        entries.is_empty(),
        "staged wrapper write failure must remove staging and leave no partial wrapper directories; actual entries: {entries:?}"
    );
    cache.assert_intact("staged wrapper write failure");
    assert!(
        workspace.nix_store_calls().is_empty(),
        "staged wrapper write failure on a running current container must not realize the image"
    );
}

#[test]
fn concurrent_wrapper_publications_publish_one_completed_directory_and_clean_staging() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let wrappers = serde_json::Value::Array(
        (0..256)
            .map(|index| {
                let name = format!("tool-{index}");
                spec_wrapper(&name, &[name.as_str()], &[])
            })
            .collect(),
    );

    let mut first_command = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .build();
    let mut second_command = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            MOAT_CLIENT_PATH,
            &wrappers,
        )
        .build();
    let first_child = first_command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("first concurrent moat-ctl shell-hook should spawn");
    let second_child = second_command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("second concurrent moat-ctl shell-hook should spawn");
    let first_output = first_child
        .wait_with_output()
        .expect("first concurrent moat-ctl shell-hook should be waitable");
    let second_output = second_child
        .wait_with_output()
        .expect("second concurrent moat-ctl shell-hook should be waitable");

    assert_success(
        &first_output,
        "first concurrent wrapper publication should succeed silently",
    );
    assert_success(
        &second_output,
        "second concurrent wrapper publication should succeed silently",
    );
    let first_dir =
        wrapper_dir_from_stdout(&first_output.stdout, "first concurrent wrapper export");
    let second_dir =
        wrapper_dir_from_stdout(&second_output.stdout, "second concurrent wrapper export");
    assert_eq!(
        first_dir, second_dir,
        "concurrent publications of the same wrapper configuration must agree on one content-addressed directory"
    );
    let wrappers_root = project.join(".nix-moat/command-wrappers");
    let mut root_entries: Vec<String> = fs::read_dir(&wrappers_root)
        .unwrap_or_else(|error| {
            panic!("wrapper root {wrappers_root:?} should be readable after concurrent publication: {error}")
        })
        .map(|entry| {
            entry
                .expect("wrapper root entry should be readable")
                .file_name()
                .into_string()
                .expect("wrapper root entry name should be UTF-8")
        })
        .collect();
    root_entries.sort();
    assert_eq!(
        root_entries,
        vec![
            first_dir
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .expect("published wrapper bin directory should have a UTF-8 hash parent")
                .to_owned()
        ],
        "concurrent wrapper publication must leave only the completed hash directory and remove all staging directories"
    );
    assert!(
        first_dir.join("tool-255").is_file(),
        "concurrent wrapper publication should expose every configured wrapper after completion; missing wrapper directory: {first_dir:?}"
    );
}

#[test]
fn lifecycle_failure_prevents_wrapper_generation_and_publication() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let wrappers = serde_json::json!([spec_wrapper("tool", &["tool"], &[])]);

    let output = workspace
        .command_with_wrappers(&project, MOAT_CLIENT_PATH, &wrappers)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .run("moat-ctl should run");

    assert_failure(
        &output,
        "container creation failure must fail shell-hook before generating wrappers",
    );
    assert!(
        !project.join(".nix-moat/command-wrappers").exists(),
        "lifecycle failure must not publish or stage command wrappers"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("exec")),
        "lifecycle failure must not attempt wrapper package inspection; calls: {:?}",
        workspace.podman_calls()
    );
}

#[test]
fn mixed_package_and_spec_wrappers_expand_in_declared_order_with_first_wins_duplicates() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let package_a = "/nix/store/55555555555555555555555555555555-fixture-package-a";
    let package_b = "/nix/store/66666666666666666666666666666666-fixture-package-b";
    for (package, names) in [
        (package_a, ["alpha", "shared"]),
        (package_b, ["beta", "gamma"]),
    ] {
        let bin = workspace.create_fake_package_bin(package);
        for name in names {
            write_executable(&bin.join(name), "#!/bin/sh\nexit 0\n");
        }
    }
    let client_path = workspace.root().join("moat-client");
    write_client_script(&client_path);
    let client_path_text = client_path
        .to_str()
        .expect("fake client path should be UTF-8")
        .to_owned();
    let wrappers = serde_json::json!([
        spec_wrapper("shared", &["explicit-first"], &[]),
        package_wrapper(package_a),
        spec_wrapper("alpha", &["explicit-after-package"], &[]),
        spec_wrapper("custom", &["custom-command", "--flag"], &["--cwd", "/work"],),
        package_wrapper(package_b),
        spec_wrapper("beta", &["later-duplicate"], &[]),
    ]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            &client_path_text,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_success(
        &output,
        "mixed package and explicit command wrappers should generate successfully",
    );
    let wrapper_dir = wrapper_dir_from_stdout(&output.stdout, "mixed wrapper export");
    let mut names: Vec<String> = fs::read_dir(&wrapper_dir)
        .unwrap_or_else(|error| {
            panic!("wrapper directory {wrapper_dir:?} should be readable: {error}")
        })
        .map(|entry| {
            entry
                .expect("wrapper entry should be readable")
                .file_name()
                .into_string()
                .expect("wrapper name should be UTF-8")
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "alpha".to_owned(),
            "beta".to_owned(),
            "custom".to_owned(),
            "gamma".to_owned(),
            "shared".to_owned(),
        ],
        "mixed wrappers should include each first-occurring explicit and package-discovered name once"
    );
    let quoted_client = shell_quote(&client_path_text);
    let script = |name: &str| {
        fs::read_to_string(wrapper_dir.join(name)).unwrap_or_else(|error| {
            panic!("wrapper {name:?} should be readable in {wrapper_dir:?}: {error}")
        })
    };
    assert_eq!(
        script("shared"),
        format!("#!/bin/sh\nexec {quoted_client} 'explicit-first' \"$@\"\n"),
        "an explicit wrapper before a package entry must win a duplicate package-discovered name"
    );
    assert_eq!(
        script("alpha"),
        format!("#!/bin/sh\nexec {quoted_client} 'alpha' \"$@\"\n"),
        "a package-discovered wrapper before an explicit entry must win the duplicate name"
    );
    assert_eq!(
        script("beta"),
        format!("#!/bin/sh\nexec {quoted_client} 'beta' \"$@\"\n"),
        "a package-discovered wrapper must win over a later duplicate explicit wrapper"
    );
    assert_eq!(
        script("gamma"),
        format!("#!/bin/sh\nexec {quoted_client} 'gamma' \"$@\"\n"),
        "non-colliding package-discovered names must still be generated"
    );
    assert_eq!(
        script("custom"),
        format!(
            "#!/bin/sh\nexec {quoted_client} '--cwd' '/work' 'custom-command' '--flag' \"$@\"\n"
        ),
        "explicit wrappers between packages must retain their options and command tokens"
    );
}

#[test]
fn reserved_wrapper_names_are_generated_from_explicit_specs_and_package_entries() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    set_current_container_for_watch_file(&workspace, &project, &container, "flake.lock");
    let package = "/nix/store/77777777777777777777777777777777-fixture-reserved-package";
    let bin = workspace.create_fake_package_bin(package);
    for name in ["moat", "moat-ctl", "package-tool"] {
        write_executable(&bin.join(name), "#!/bin/sh\nexit 0\n");
    }
    let client_path = workspace.root().join("moat-client");
    write_client_script(&client_path);
    let client_path_text = client_path
        .to_str()
        .expect("fake client path should be UTF-8")
        .to_owned();
    let wrappers = serde_json::json!([
        spec_wrapper("moat", &["explicit-moat"], &[]),
        spec_wrapper("moat-ctl", &["explicit-moat-ctl"], &[]),
        package_wrapper(package),
    ]);

    let output = workspace
        .command_with_watch_files_and_wrappers(
            &project,
            &["flake.lock"],
            &client_path_text,
            &wrappers,
        )
        .run("moat-ctl should run");

    assert_success(
        &output,
        "reserved wrapper names should be accepted and generated without error",
    );
    let wrapper_dir = wrapper_dir_from_stdout(&output.stdout, "reserved wrapper export");
    let quoted_client = shell_quote(&client_path_text);
    for (name, command) in [
        ("moat", "explicit-moat"),
        ("moat-ctl", "explicit-moat-ctl"),
        ("package-tool", "package-tool"),
    ] {
        let path = wrapper_dir.join(name);
        let script = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("reserved or package wrapper {path:?} should be readable: {error}")
        });
        assert_eq!(
            script,
            format!("#!/bin/sh\nexec {quoted_client} '{command}' \"$@\"\n"),
            "reserved wrapper {name:?} should be generated with the first declared command"
        );
    }
    assert!(
        !wrapper_dir.join("moat-ctl").is_dir(),
        "reserved names must be regular wrapper scripts"
    );
}
