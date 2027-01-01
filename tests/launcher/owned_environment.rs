//! Launcher owned-environment capture, branch isolation, and child removal.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use crate::harness::{LAUNCHER_BIN, Workspace, assert_failure, assert_mode, assert_success};
use crate::support::process::run_command;

const SERVER_PATH_ENV: &str = "__NIX_MOAT_SERVER_PATH";
const PACKAGES_ENV: &str = "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES";
const RUNTIME_DIR_NAME: &str = "command-wrapper-binaries";
const INTERNAL_PUBLISH_FD: RawFd = 9;
const INTERNAL_PUBLISH_TOKEN: &[u8] = b"nix-moat-internal-publish-runtime-wrappers\n";

fn create_package_with_tool(workspace: &Workspace, name: &str, tool: &str) -> PathBuf {
    let package = workspace.root().join("packages").join(name);
    let bin = package.join("bin");
    fs::create_dir_all(&bin).unwrap_or_else(|error| {
        panic!("package bin directory {bin:?} should be creatable: {error}")
    });
    let executable = bin.join(tool);
    fs::write(&executable, "#!/bin/sh\n")
        .unwrap_or_else(|error| panic!("executable {executable:?} should be writable: {error}"));
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("executable {executable:?} should be chmod-able: {error}"));
    package
}

fn packages_json(packages: &[&Path]) -> String {
    let paths: Vec<String> = packages
        .iter()
        .map(|package| {
            package
                .to_str()
                .expect("test package path should be UTF-8")
                .to_owned()
        })
        .collect();
    serde_json::to_string(&paths).expect("package paths should serialize as JSON")
}

fn run_internal_publication(workspace: &Workspace, environment: &[(&str, &str)]) -> Output {
    let mut command = workspace
        .shared
        .prepare_command(LAUNCHER_BIN, &workspace.project)
        .arg(&workspace.project);
    for &(name, value) in environment {
        command = command.env(name, value);
    }
    let mut command = command.build();

    let mut descriptors = [0; 2];
    // SAFETY: descriptors points to two valid integer slots and pipe2
    // initializes both open descriptors on success.
    let pipe_result = unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(
        pipe_result,
        0,
        "input: internal publication test pipe; expected: pipe2 success; actual: {pipe_result}, error: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: pipe2 succeeded and descriptors[0] is a fresh open read descriptor.
    let reader = unsafe { fs::File::from_raw_fd(descriptors[0]) };
    // SAFETY: pipe2 succeeded and descriptors[1] is a fresh open write descriptor.
    let mut writer = unsafe { fs::File::from_raw_fd(descriptors[1]) };
    writer
        .write_all(INTERNAL_PUBLISH_TOKEN)
        .expect("internal publication token should be writable to the pipe");
    drop(writer);

    let reader_fd = reader.as_raw_fd();
    let setup = move || {
        // SAFETY: reader_fd is an open pipe read descriptor and dup2 only
        // duplicates it onto the fixed internal publication descriptor.
        let duplicated = unsafe { libc::dup2(reader_fd, INTERNAL_PUBLISH_FD) };
        if duplicated < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fcntl reads the descriptor flags of the newly duplicated fd.
        let flags = unsafe { libc::fcntl(INTERNAL_PUBLISH_FD, libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fcntl clears FD_CLOEXEC on the duplicated descriptor so the
        // exec'd launcher inherits the handoff pipe on the fixed descriptor.
        let cleared = unsafe {
            libc::fcntl(
                INTERNAL_PUBLISH_FD,
                libc::F_SETFD,
                flags & !libc::FD_CLOEXEC,
            )
        };
        if cleared < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the closure runs in the child before exec and only invokes
    // async-signal-safe descriptor operations on descriptors created before fork.
    unsafe {
        command.pre_exec(setup);
    }
    let output = run_command(&mut command, "internal runtime wrapper publication");
    drop(reader);
    output
}

#[test]
fn launcher_ignores_legacy_namespace_and_environment_configuration() {
    let workspace = Workspace::new();
    let legacy_config = r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat"}"#;
    let expected_path = workspace.launcher_config_path();
    let output = workspace
        .launcher_without_config()
        .env("NIX_MOAT_LAUNCHER_CONFIG", legacy_config)
        .env("__NIX_MOAT_LAUNCHER_CONFIG", legacy_config)
        .env("NIX_MOAT_SERVER_PATH", "/legacy/moat-server")
        .env("NIX_MOAT_COMMAND_WRAPPER_PACKAGES", "[]")
        .run("moat-launcher should ignore legacy and environment launcher configuration");

    let context = "input: missing launcher configuration file with valid legacy and environment launcher configuration";
    assert_failure(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-launcher: cannot read launcher configuration file '{}': ",
        expected_path.display()
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "{context}; expected file-oriented read failure; expected prefix {expected_prefix:?}; actual: {stderr:?}"
    );
    assert!(
        stderr.ends_with("moat-launcher: hint: enter the host devshell\n"),
        "{context}; expected host-devshell hint; actual: {stderr:?}"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "{context}; expected no tools invoked or server started"
    );
}

#[test]
fn launcher_reads_project_configuration_file_instead_of_environment() {
    let workspace = Workspace::new();
    let config = r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat"}"#;
    workspace.write_launcher_config(config.as_bytes());
    let output = workspace
        .base_command()
        .env("__NIX_MOAT_LAUNCHER_CONFIG", "{not valid")
        .run("moat-launcher should ignore the environment value and use the file");

    assert_success(
        &output,
        "input: valid launcher configuration file with invalid __NIX_MOAT_LAUNCHER_CONFIG; expected: startup succeeds from the file",
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "input: valid launcher configuration file; expected: moat-server started; actual log: {:?}",
        workspace.server_log()
    );
}

#[test]
fn normal_startup_ignores_and_removes_ambient_package_list() {
    for (label, value) in [("malformed", "{"), ("empty", "")] {
        let workspace = Workspace::new();
        let output = workspace
            .launcher()
            .env(PACKAGES_ENV, value)
            .run("moat-launcher should ignore ambient package list");

        assert_success(
            &output,
            &format!(
                "input: ambient {label} __NIX_MOAT_COMMAND_WRAPPER_PACKAGES; expected: normal startup succeeds"
            ),
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "input: ambient {label} package list; expected: moat-server started; actual log: {:?}",
            workspace.server_log()
        );
        workspace.assert_children_did_not_inherit_launcher_environment(&format!(
            "input: normal startup with ambient {label} package list"
        ));
    }
}

#[test]
fn unset_server_path_defaults_to_bin_moat_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env_remove(SERVER_PATH_ENV)
        .run("moat-launcher should default an unset server path");

    let context = "input: unset __NIX_MOAT_SERVER_PATH; expected: attempt to execute default /bin/moat-server";
    assert_eq!(
        output.status.code(),
        Some(127),
        "{context}; expected: exec failure status 127; actual status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("/bin/moat-server"),
        "{context}; expected: stderr names the default server path; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log() == "hook\n",
        "{context}; expected: devshell hook ran and configured fake server did not start; actual server log: {:?}, hook log: {:?}",
        workspace.server_log(),
        workspace.hook_log()
    );
}

#[test]
fn empty_launcher_config_file_fails_with_file_oriented_error_and_host_devshell_hint() {
    let workspace = Workspace::new();
    let expected_path = workspace.launcher_config_path();
    let output = workspace
        .launcher_with_raw_config(b"")
        .run("moat-launcher should reject empty launcher configuration file");

    assert_failure(
        &output,
        "input: zero-byte launcher configuration file; expected: startup failure",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-launcher: invalid launcher configuration file '{}': ",
        expected_path.display()
    );
    assert!(
        stderr.starts_with(&expected_prefix)
            && stderr.contains("moat-launcher: hint: enter the host devshell"),
        "input: zero-byte launcher configuration file; expected file-oriented validation failure and host-devshell hint; expected prefix {expected_prefix:?}; actual: {stderr:?}"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "input: zero-byte launcher configuration file; expected: no tools invoked or server started"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        !moat_dir.join("metadata").exists() && !moat_dir.join("env.sh").exists(),
        "input: zero-byte launcher configuration file; expected: no cache artifacts created"
    );
}

#[test]
fn empty_server_path_fails_with_uniform_empty_cause_before_invoking_tools() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env(SERVER_PATH_ENV, "")
        .run("moat-launcher should reject an empty server path");

    assert_failure(
        &output,
        "input: zero-byte __NIX_MOAT_SERVER_PATH; expected: startup failure",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-launcher: invalid environment variable __NIX_MOAT_SERVER_PATH: value is empty\n",
        "input: zero-byte __NIX_MOAT_SERVER_PATH; expected: uniform empty cause naming the variable"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "input: zero-byte __NIX_MOAT_SERVER_PATH; expected: no tools invoked or server started"
    );
    assert!(
        !workspace
            .project
            .join(".nix-moat")
            .join("metadata")
            .exists(),
        "input: zero-byte __NIX_MOAT_SERVER_PATH; expected: no cache artifacts created"
    );
}

#[test]
fn internal_publication_ignores_launcher_configuration_file_and_empty_server_path() {
    let valid_config = r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat"}"#;
    let cases: [(&str, Option<&[u8]>, &str); 3] = [
        (
            "malformed launcher configuration file with configured server path",
            Some(b"{"),
            "/unused/moat-server",
        ),
        (
            "missing launcher configuration file with configured server path",
            None,
            "/unused/moat-server",
        ),
        (
            "empty __NIX_MOAT_SERVER_PATH with valid launcher configuration file",
            Some(valid_config.as_bytes()),
            "",
        ),
    ];

    for (label, launcher_config, server_path) in cases {
        let workspace = Workspace::new();
        fs::create_dir_all(workspace.project.join(".nix-moat"))
            .expect("project moat directory should be creatable");
        if let Some(contents) = launcher_config {
            workspace.write_launcher_config(contents);
        }
        let package = create_package_with_tool(&workspace, "internal", "internal-tool");
        let packages = packages_json(&[package.as_path()]);
        let output = run_internal_publication(
            &workspace,
            &[(SERVER_PATH_ENV, server_path), (PACKAGES_ENV, &packages)],
        );

        assert_success(
            &output,
            &format!("{label}; expected: internal publication succeeds"),
        );
        assert!(
            output.stderr.is_empty(),
            "{label}; expected: internal publication stderr remains empty; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        let wrapper = workspace
            .project
            .join(".nix-moat")
            .join(RUNTIME_DIR_NAME)
            .join("internal-tool");
        assert_eq!(
            fs::read_to_string(&wrapper).unwrap_or_else(|error| panic!(
                "{label}; expected wrapper {wrapper:?} readable; actual error: {error}"
            )),
            "#!/usr/bin/env bash\nexec moat internal-tool \"$@\"\n",
            "{label}; expected published runtime wrapper content"
        );
        assert_mode(
            &wrapper,
            0o755,
            &format!("{label}; published runtime wrapper mode"),
        );
    }
}

#[test]
fn internal_publication_ignores_unset_launcher_config_and_server_path() {
    let workspace = Workspace::new();
    fs::create_dir_all(workspace.project.join(".nix-moat"))
        .expect("project moat directory should be creatable");
    let package = create_package_with_tool(&workspace, "unset-branch", "unset-branch-tool");
    let packages = packages_json(&[package.as_path()]);
    let output = run_internal_publication(&workspace, &[(PACKAGES_ENV, &packages)]);

    assert_success(
        &output,
        "input: internal publication with unset launcher config and server path; expected: success",
    );
    assert!(
        output.stderr.is_empty(),
        "input: internal publication with unset launcher config and server path; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let wrapper = workspace
        .project
        .join(".nix-moat")
        .join(RUNTIME_DIR_NAME)
        .join("unset-branch-tool");
    assert!(
        wrapper.is_file(),
        "input: internal publication with unset launcher config and server path; expected published wrapper {wrapper:?}"
    );
}

#[test]
fn internal_publication_rejects_unset_or_empty_package_list() {
    let cases = [
        ("unset", vec![(SERVER_PATH_ENV, "")], "value is not set"),
        (
            "empty",
            vec![(SERVER_PATH_ENV, ""), (PACKAGES_ENV, "")],
            "value is empty",
        ),
    ];

    for (label, environment, expected_cause) in cases {
        let workspace = Workspace::new();
        let output = run_internal_publication(&workspace, &environment);

        assert_failure(
            &output,
            &format!(
                "input: {label} __NIX_MOAT_COMMAND_WRAPPER_PACKAGES; expected: validation failure"
            ),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-launcher: invalid environment variable {PACKAGES_ENV}: {expected_cause}\n"
            ),
            "input: {label} {PACKAGES_ENV}; expected: uniform {expected_cause} cause for packages only"
        );
        let runtime_dir = workspace.project.join(".nix-moat").join(RUNTIME_DIR_NAME);
        assert!(
            !runtime_dir.exists(),
            "input: {label} {PACKAGES_ENV}; expected: runtime wrapper directory {runtime_dir:?} not created"
        );
    }
}

#[test]
fn internal_publication_accepts_empty_package_array_and_ignores_other_branch_values() {
    let workspace = Workspace::new();
    fs::create_dir_all(workspace.project.join(".nix-moat"))
        .expect("project moat directory should be creatable");
    workspace.write_launcher_config(b"{");
    let output =
        run_internal_publication(&workspace, &[(SERVER_PATH_ENV, ""), (PACKAGES_ENV, "[]")]);

    assert_success(
        &output,
        "input: internal publication with [] package list and invalid launcher configuration file/server path; expected: success",
    );
    assert!(
        output.stderr.is_empty(),
        "input: internal publication with [] package list; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let runtime_dir = workspace.project.join(".nix-moat").join(RUNTIME_DIR_NAME);
    assert!(
        runtime_dir.is_dir(),
        "input: [] package list; expected: runtime wrapper directory {runtime_dir:?} created"
    );
    let entries: Vec<_> = fs::read_dir(&runtime_dir)
        .expect("runtime wrapper directory should be readable")
        .collect();
    assert!(
        entries.is_empty(),
        "input: [] package list; expected: empty runtime wrapper directory; actual entries: {}",
        entries.len()
    );
}
