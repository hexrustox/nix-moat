//! `client_cli` forwarding integration tests.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use crate::harness::{
    assert_contains, assert_empty_stdout, assert_exit_code, assert_not_contains, assert_success,
    client, host_shell,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;

#[test]
fn client_without_command_reports_clap_usage_error_and_exits_two() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(&mut client(&workspace, &root), "moat client should run");

    let context = "input: no command";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error:",
        &format!("{context}; expected: clap error prefix"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_contains(
        &output.stderr,
        "For more information, try '--help'.",
        &format!("{context}; expected: clap help hint"),
    );
    assert_not_contains(
        &output.stderr,
        b"moat: invalid invocation",
        &format!("{context}; expected: no structured invocation diagnostic"),
    );
}

#[test]
fn client_rejects_unknown_option_before_command_with_clap_usage_and_exits_two() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root).arg("--not-a-client-option"),
        "moat client should run",
    );

    let context = "input: unknown client option --not-a-client-option";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error: unexpected argument '--not-a-client-option' found",
        &format!("{context}; expected: clap unknown-argument error"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_not_contains(
        &output.stderr,
        b"moat: ",
        &format!("{context}; expected: no structured runtime diagnostic"),
    );
}

#[test]
fn client_help_describes_the_client_and_exits_zero() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .arg("--help"),
        "moat client should run",
    );

    let context = "input: --help before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &output.stdout,
        "Forward commands to the project's moat server",
        &format!("{context}; expected: client description"),
    );
    assert_contains(
        &output.stdout,
        "Usage: moat",
        &format!("{context}; expected: client usage line"),
    );
    assert_contains(
        &output.stdout,
        "--help",
        &format!("{context}; expected: client help option"),
    );
    assert_contains(
        &output.stdout,
        "--version",
        &format!("{context}; expected: client version option"),
    );
}

#[test]
fn client_version_reports_client_version_and_exits_zero() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .arg("--version"),
        "moat client should run",
    );

    let context = "input: --version before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8_lossy(&output.stdout);
    let expected = format!("moat {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        actual, expected,
        "{context}; expected: {expected:?}; actual: {actual:?}"
    );
}

#[test]
fn client_without_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: missing __NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not set\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_empty_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env("__NIX_MOAT_PROJECT_ROOT", "")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: empty __NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is empty\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_ignores_legacy_namespace_variables() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .env("NIX_MOAT_PROJECT_ROOT", &root)
            .env("NIX_MOAT_CLIENT_CONFIG", "{not-json")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: only legacy project root and malformed legacy client config";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not set\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected legacy names ignored and missing private project root reported; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_without_client_config_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_CLIENT_CONFIG")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: missing __NIX_MOAT_CLIENT_CONFIG";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_CLIENT_CONFIG: value is not set\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_nonexistent_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let missing_root = workspace.root().join("does-not-exist");

    let output = run_command(
        client(&workspace, &missing_root).arg("anything"),
        "moat client should run",
    );

    let context = format!("input: nonexistent project root {missing_root:?}");
    assert_exit_code(&output, 1, &context);
    assert_empty_stdout(&output, &context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value does not exist\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured validation diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_relative_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root)
            .env("__NIX_MOAT_PROJECT_ROOT", "relative-root")
            .arg("anything"),
        "moat client should run",
    );

    let context = "input: relative __NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not an absolute path\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured validation diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_non_directory_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let file_root = root.join("not-a-directory");
    fs::write(&file_root, b"file content").expect("non-directory project root should be creatable");

    let output = run_command(
        client(&workspace, &root)
            .env("__NIX_MOAT_PROJECT_ROOT", &file_root)
            .arg("anything"),
        "moat client should run",
    );

    let context = format!("input: non-directory project root {file_root:?}");
    assert_exit_code(&output, 1, &context);
    assert_empty_stdout(&output, &context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_PROJECT_ROOT: value is not a directory\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured validation diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_reports_empty_required_owned_values_before_parsing_json_or_path() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let cases = [
        (
            "malformed client config with empty project root",
            "{not-json",
            "",
            "__NIX_MOAT_PROJECT_ROOT",
        ),
        (
            "empty client config with relative project root",
            "",
            "relative-root",
            "__NIX_MOAT_CLIENT_CONFIG",
        ),
    ];

    for (label, config, root_value, expected_variable) in cases {
        let output = run_command(
            client(&workspace, &root)
                .env("__NIX_MOAT_CLIENT_CONFIG", config)
                .env("__NIX_MOAT_PROJECT_ROOT", root_value)
                .arg("anything"),
            "moat client should run",
        );

        let context = format!("input: {label}");
        assert_exit_code(&output, 1, &context);
        assert_empty_stdout(&output, &context);
        assert_eq!(
            output.stderr,
            format!(
                "moat: invalid environment variable {expected_variable}: value is empty\nmoat: hint: enter the host devshell\n"
            )
            .as_bytes(),
            "{context}; expected: empty-value cause for {expected_variable} before JSON or path parsing; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn client_without_server_reports_socket_failure_with_host_devshell_hint_and_exits_one() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let output = run_command(
        client(&workspace, &root).arg("anything"),
        "moat client should run",
    );

    let context = "input: no listening server";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: cannot connect to socket '.nix-moat/server.sock': No such file or directory (os error 2)\n",
            "moat: hint: start the host devshell to launch the moat server\n",
        )
        .as_bytes(),
        "{context}; expected: structured socket diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_rejects_command_frame_over_one_mebibyte_before_connecting() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let mut command = client(&workspace, &root);
    command.current_dir(&root).arg("oversized-command");
    for _ in 0..33 {
        command.arg(OsString::from("x".repeat(32 * 1024)));
    }
    let output = run_command(
        &mut command,
        "moat client should run and reject oversized command",
    );

    let context = "input: command arguments exceed 1 MiB command frame cap";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot encode command frame: oversized frame",
        &format!("{context}; expected structured command frame limit diagnostic"),
    );
}

#[test]
fn client_help_and_version_ignore_missing_empty_malformed_and_non_utf8_owned_values() {
    type EnvChanges<'a> = Vec<(&'a str, Option<OsString>)>;

    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let raw_root = OsString::from_vec(b"/tmp/\xffroot".to_vec());
    let raw_config = OsString::from_vec(vec![b'{', 0xff, b'}']);
    let cases: Vec<(&str, EnvChanges<'_>)> = vec![
        (
            "missing",
            vec![
                ("__NIX_MOAT_PROJECT_ROOT", None),
                ("__NIX_MOAT_CLIENT_CONFIG", None),
            ],
        ),
        (
            "empty",
            vec![
                ("__NIX_MOAT_PROJECT_ROOT", Some(OsString::new())),
                ("__NIX_MOAT_CLIENT_CONFIG", Some(OsString::new())),
            ],
        ),
        (
            "malformed",
            vec![
                (
                    "__NIX_MOAT_PROJECT_ROOT",
                    Some(OsString::from("relative-root")),
                ),
                (
                    "__NIX_MOAT_CLIENT_CONFIG",
                    Some(OsString::from("{not-json")),
                ),
            ],
        ),
        (
            "non-UTF-8",
            vec![
                ("__NIX_MOAT_PROJECT_ROOT", Some(raw_root)),
                ("__NIX_MOAT_CLIENT_CONFIG", Some(raw_config)),
            ],
        ),
    ];

    for (label, changes) in cases {
        for flag in ["--help", "--version"] {
            let mut command = client(&workspace, &root);
            command.arg(flag);
            for (key, value) in &changes {
                match value {
                    Some(value) => {
                        command.env(key, value);
                    }
                    None => {
                        command.env_remove(key);
                    }
                }
            }
            let context = format!("input: {flag} with {label} owned values");
            let output = run_command(&mut command, &context);
            assert_success(&output, &context);
            assert!(
                output.stderr.is_empty(),
                "{context}; expected empty stderr; actual: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected_fragment = if flag == "--help" {
                "Usage: moat".to_owned()
            } else {
                format!("moat {}", env!("CARGO_PKG_VERSION"))
            };
            assert_contains(
                &output.stdout,
                &expected_fragment,
                &format!("{context}; expected {expected_fragment:?} on stdout"),
            );
        }
    }
}

#[test]
fn client_usage_errors_ignore_missing_empty_and_malformed_owned_values() {
    type EnvChanges<'a> = Vec<(&'a str, Option<OsString>)>;

    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let env_cases: Vec<(&str, EnvChanges<'_>)> = vec![
        (
            "missing",
            vec![
                ("__NIX_MOAT_PROJECT_ROOT", None),
                ("__NIX_MOAT_CLIENT_CONFIG", None),
            ],
        ),
        (
            "empty",
            vec![
                ("__NIX_MOAT_PROJECT_ROOT", Some(OsString::new())),
                ("__NIX_MOAT_CLIENT_CONFIG", Some(OsString::new())),
            ],
        ),
        (
            "malformed",
            vec![
                (
                    "__NIX_MOAT_PROJECT_ROOT",
                    Some(OsString::from("relative-root")),
                ),
                (
                    "__NIX_MOAT_CLIENT_CONFIG",
                    Some(OsString::from("{not-json")),
                ),
            ],
        ),
    ];
    let usage_cases: [(&str, &[&str], &str); 3] = [
        ("missing command", &[], "Usage: moat"),
        (
            "unknown option",
            &["--not-a-client-option"],
            "unexpected argument '--not-a-client-option' found",
        ),
        (
            "malformed --env value",
            &["--env", "=value", "anything"],
            "environment key is empty",
        ),
    ];

    for (env_label, changes) in env_cases {
        for (usage_label, args, expected_fragment) in usage_cases {
            let mut command = client(&workspace, &root);
            command.args(args);
            for (key, value) in &changes {
                match value {
                    Some(value) => {
                        command.env(key, value);
                    }
                    None => {
                        command.env_remove(key);
                    }
                }
            }
            let context = format!("input: {usage_label} with {env_label} owned values");
            let output = run_command(&mut command, &context);
            assert_exit_code(&output, 2, &context);
            assert_empty_stdout(&output, &context);
            assert_contains(
                &output.stderr,
                expected_fragment,
                &format!("{context}; expected clap error fragment {expected_fragment:?}"),
            );
            assert_not_contains(
                &output.stderr,
                b"moat: ",
                &format!("{context}; expected no structured runtime diagnostic"),
            );
        }
    }
}

#[test]
fn client_rejects_zero_byte_client_config_with_empty_value_cause_before_running_command() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("empty-config-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "must-not-run-empty-config",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("__NIX_MOAT_CLIENT_CONFIG", "")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: zero-byte __NIX_MOAT_CLIENT_CONFIG";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_CLIENT_CONFIG: value is empty\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected uniform empty-value cause naming the shared variable with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let marker_exists = marker.exists();
    assert!(
        !marker_exists,
        "{context}; expected marker {marker:?} absent before running command; actual marker_exists: {marker_exists}"
    );
}

#[test]
fn client_reports_non_utf8_config_with_schema_cause_not_presence_failure() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let raw_config = OsString::from_vec(vec![b'{', 0xff, b'}']);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("__NIX_MOAT_CLIENT_CONFIG", &raw_config)
            .arg("/bin/true"),
        "moat client should run",
    );

    let context = "input: non-UTF-8 __NIX_MOAT_CLIENT_CONFIG";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable __NIX_MOAT_CLIENT_CONFIG: value is not valid UTF-8\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected schema cause for raw non-UTF-8 configuration with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_accepts_non_utf8_project_root_as_path_and_attempts_to_connect() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let raw_root = OsString::from_vec(b"raw-\xff-project".to_vec());
    let raw_root_path = workspace.root().join(&raw_root);
    fs::create_dir(&raw_root_path).expect("raw non-UTF-8 project directory should be creatable");

    let output = run_command(
        client(&workspace, &root)
            .env("__NIX_MOAT_PROJECT_ROOT", raw_root_path.as_os_str())
            .arg("/bin/true"),
        "moat client should run",
    );

    let context = format!(
        "input: non-UTF-8 project root {:?}",
        raw_root_path.as_os_str().as_bytes()
    );
    assert_exit_code(&output, 1, &context);
    assert_empty_stdout(&output, &context);
    assert_not_contains(
        &output.stderr,
        b"invalid environment variable",
        &format!("{context}; expected raw path to pass presence and path validation"),
    );
    assert_not_contains(
        &output.stderr,
        b"value is not set",
        &format!("{context}; expected non-UTF-8 path not reported as missing"),
    );
    assert_contains(
        &output.stderr,
        "moat: cannot connect to socket '.nix-moat/server.sock'",
        &format!("{context}; expected path accepted and socket connection attempted"),
    );
}
