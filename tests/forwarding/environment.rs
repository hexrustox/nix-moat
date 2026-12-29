//! `environment` forwarding integration tests.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::Stdio;

use crate::harness::{
    Server, assert_contains, assert_empty_stdout, assert_exit_code, assert_not_contains,
    assert_success, client, collect_data, command_payload, frame, host_shell, raw_exit_code,
    raw_session,
};
use crate::support::process::run_command;
use crate::support::workspace::Workspace;
use crate::wire;

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[test]
fn server_applies_raw_env_overrides_for_one_command_without_logging_values() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "show-env", &host_shell(), "exec env");
    let server = Server::start_with(
        &workspace,
        &root,
        &[("MOAT_OVERRIDE", "server-value")],
        Stdio::null(),
    );
    let raw_key: Vec<u8> = vec![b'R', 0xff, b'_', b'K'];
    let raw_value: Vec<u8> = vec![b'v', 0xfe, b'!', b'='];
    let mut expected_pair = raw_key.clone();
    expected_pair.push(b'=');
    expected_pair.extend_from_slice(&raw_value);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            root.as_os_str().as_bytes(),
            &[(&raw_key, &raw_value), (b"MOAT_OVERRIDE", b"secret-value")],
        ),
    );

    let responses = raw_session(&root, &[command, frame(wire::KIND_STDIN_EOF, &[])]);

    assert_eq!(
        raw_exit_code(&responses),
        Some(0),
        "command with env overrides must exit 0; actual: {:?}",
        raw_exit_code(&responses)
    );
    let stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
    let position = find_subslice(&stdout, &expected_pair).unwrap_or_else(|| {
        panic!(
            "raw env key/value bytes must appear in child environment; expected bytes: {expected_pair:?}; actual stdout: {:?}",
            String::from_utf8_lossy(&stdout)
        )
    });
    assert!(
        position < stdout.len(),
        "input: raw env override pair; expected: found in child env output; actual position: {position}, stdout length: {}",
        stdout.len()
    );
    assert_contains(
        &stdout,
        "MOAT_OVERRIDE=secret-value",
        "explicit env override must replace server inherited value",
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"secret-value",
        "server logs must never include env override values",
    );
    assert_not_contains(
        &server_stderr,
        &raw_value,
        "server logs must never include raw env override values",
    );

    let next_script = workspace.install_script_in(
        &root,
        "check-env-isolation",
        &host_shell(),
        "printf '%s\\n' \"$MOAT_OVERRIDE\"",
    );
    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg(&next_script),
        "moat client should run",
    );
    assert_success(&output, "server must serve after env override command");
    assert_eq!(
        output.stdout, b"server-value\n",
        "env overrides must apply only to the overridden forwarded command; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_copies_set_host_env_and_leaves_unset_variables_untouched() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-copied-env",
        &host_shell(),
        concat!(
            "printf 'kept=%s\\n' \"${MOAT_109_KEEP-unset}\"\n",
            "printf 'copied=%s\\n' \"${MOAT_109_COPY-unset}\"\n",
            "if [ -n \"${MOAT_109_ABSENT+x}\" ]; then\n",
            "  printf 'absent=set:%s\\n' \"$MOAT_109_ABSENT\"\n",
            "else\n",
            "  printf 'absent=unset\\n'\n",
            "fi",
        ),
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[("MOAT_109_KEEP", "server-kept")],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env_remove("MOAT_109_KEEP")
            .env_remove("MOAT_109_ABSENT")
            .env("MOAT_109_COPY", "host-copied")
            .arg("--env")
            .arg("MOAT_109_KEEP")
            .arg("--env")
            .arg("MOAT_109_COPY")
            .arg("--env")
            .arg("MOAT_109_ABSENT")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: --env KEY for unset, server-inherited, and host-set keys";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"kept=server-kept\ncopied=host-copied\nabsent=unset\n",
        "{context}; expected unset host copy to add nothing while set host copy overrides server; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"host-copied",
        "{context}; forbidden value host-copied must not appear in server logs",
    );
    assert_not_contains(
        &server_stderr,
        b"server-kept",
        "{context}; forbidden inherited value server-kept must not appear in server logs",
    );
}

#[test]
fn client_prefix_env_copies_only_matching_host_variables() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-prefix-env",
        &host_shell(),
        concat!(
            "printf '%s|%s|%s|%s\\n' ",
            "\"${MOAT_109_PREFIX_ONE-unset}\" ",
            "\"${MOAT_109_PREFIX_TWO-unset}\" ",
            "\"${MOAT_109_OUTSIDE-unset}\" ",
            "\"${MOAT_109_PREFIX_MISSING-unset}\"",
        ),
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[
            ("MOAT_109_OUTSIDE", "server-outside"),
            ("MOAT_109_PREFIX_MISSING", "server-missing"),
        ],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("MOAT_109_PREFIX_ONE", "host-one")
            .env("MOAT_109_PREFIX_TWO", "host-two")
            .env("MOAT_109_OUTSIDE", "host-outside")
            .arg("--env")
            .arg("MOAT_109_PREFIX_*")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: --env MOAT_109_PREFIX_* with matching and non-matching host vars";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"host-one|host-two|server-outside|server-missing\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"host-one|host-two|server-outside|server-missing\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_bare_star_env_copies_all_host_variables() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-all-env",
        &host_shell(),
        "printf '%s|%s\\n' \"${MOAT_109_BARE-unset}\" \"${MOAT_109_HOST_ONLY-unset}\"",
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("MOAT_109_BARE", "server-bare")],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("MOAT_109_BARE", "host-bare")
            .env("MOAT_109_HOST_ONLY", "host-only")
            .arg("--env")
            .arg("*")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: --env * with host variables";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"host-bare|host-only\n",
        "{context}; expected bare '*' to copy all host variables; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_applies_repeated_env_entries_in_command_line_order() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-env-order",
        &host_shell(),
        concat!(
            "printf '%s|%s|%s\\n' ",
            "\"${MOAT_109_REPEAT-unset}\" ",
            "\"${MOAT_109_ORDER_ONE-unset}\" ",
            "\"${MOAT_109_REVERSE-unset}\"",
        ),
    );
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("MOAT_109_ORDER_ONE", "host-order")
            .env("MOAT_109_REVERSE", "host-reverse")
            .arg("-e")
            .arg("MOAT_109_REPEAT=first")
            .arg("--env")
            .arg("MOAT_109_REPEAT=second")
            .arg("-e")
            .arg("MOAT_109_REPEAT=third")
            .arg("--env")
            .arg("MOAT_109_ORDER_ONE=literal-order")
            .arg("--env")
            .arg("MOAT_109_ORDER_*")
            .arg("-e")
            .arg("MOAT_109_REVERSE*")
            .arg("--env")
            .arg("MOAT_109_REVERSE=literal-reverse")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: repeated -e/--env with wildcard and literal overrides";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"third|host-order|literal-reverse\n",
        "{context}; expected later entries to override earlier entries in command-line order; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_preserves_raw_non_utf8_env_names_and_values() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(&root, "dump-raw-env", &host_shell(), "exec env");
    let server = Server::start(&workspace, &root);

    let literal_key = b"MOAT_109_RAW_LITERAL_\xff\xfe";
    let literal_value = b"literal-\xfd=tail";
    let mut literal_arg = literal_key.to_vec();
    literal_arg.push(b'=');
    literal_arg.extend_from_slice(literal_value);

    let copy_key = b"MOAT_109_RAW_COPY_\xfc";
    let copy_value = b"host-\xfb";

    let prefix_key = b"MOAT_109_RAW_PREFIX_\xfa";
    let prefix_value = b"prefix-\xf9";
    let prefix_arg = b"MOAT_109_RAW_PREFIX_\xfa*".to_vec();

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env(OsStr::from_bytes(copy_key), OsStr::from_bytes(copy_value))
            .env(
                OsStr::from_bytes(prefix_key),
                OsStr::from_bytes(prefix_value),
            )
            .arg("--env")
            .arg(OsString::from_vec(literal_arg))
            .arg("-e")
            .arg(OsStr::from_bytes(copy_key))
            .arg("--env")
            .arg(OsString::from_vec(prefix_arg))
            .arg(&script),
        "moat client should run",
    );

    let context = "input: non-UTF-8 env literal, copy, and prefix";
    assert_success(&output, context);
    for (label, key, value) in [
        ("literal", &literal_key[..], &literal_value[..]),
        ("copy", &copy_key[..], &copy_value[..]),
        ("prefix", &prefix_key[..], &prefix_value[..]),
    ] {
        let mut expected = key.to_vec();
        expected.push(b'=');
        expected.extend_from_slice(value);
        assert!(
            find_subslice(&output.stdout, &expected).is_some(),
            "{context}; expected raw {label} pair {expected:?} in child env; actual stdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_not_contains(
            &server.stderr_bytes(),
            value,
            &format!("{context}; server logs must not contain raw {label} env value"),
        );
    }
}

#[test]
fn client_rejects_malformed_env_entries_with_clap_usage_error_before_running_command() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("malformed-env-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "must-not-run-malformed-env",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let cases: [(&str, &[&str]); 4] = [
        ("empty --env value", &["--env", ""]),
        ("empty --env key", &["--env", "=value"]),
        ("empty -e value", &["-e", ""]),
        ("empty -e key", &["-e", "=value"]),
    ];

    for (label, args) in cases {
        let output = run_command(
            client(&workspace, &root)
                .current_dir(&root)
                .args(args)
                .arg(&script),
            "moat client should run",
        );
        let context = format!("input: {label} before command");
        assert_exit_code(&output, 2, &context);
        assert_empty_stdout(&output, &context);
        assert_contains(
            &output.stderr,
            "error: invalid value",
            &format!("{context}; expected clap invalid-value prefix"),
        );
        assert_contains(
            &output.stderr,
            "for '--env <ENV>': environment key is empty",
            &format!("{context}; expected clap value validation for --env"),
        );
        assert_contains(
            &output.stderr,
            "Usage: moat",
            &format!("{context}; expected clap usage line"),
        );
        assert_contains(
            &output.stderr,
            "For more information, try '--help'.",
            &format!("{context}; expected clap help hint"),
        );
        assert_not_contains(
            &output.stderr,
            b"moat: ",
            &format!("{context}; expected no structured runtime diagnostic"),
        );
        let marker_exists = marker.exists();
        assert!(
            !marker_exists,
            "{context}; expected marker {marker:?} absent before running command; actual marker_exists: {marker_exists}"
        );
    }

    let quoted_output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--env")
            .arg("='quoted")
            .arg(&script),
        "moat client should run",
    );
    let quoted_context = "input: malformed --env value containing a single quote";
    assert_exit_code(&quoted_output, 2, quoted_context);
    assert_empty_stdout(&quoted_output, quoted_context);
    assert_contains(
        &quoted_output.stderr,
        "error: invalid value \"='quoted\" for '--env <ENV>': environment key is empty",
        &format!("{quoted_context}; expected double-quoted invalid value with clap usage error"),
    );
    assert!(
        !marker.exists(),
        "{quoted_context}; expected marker {marker:?} absent before running command; actual marker exists: {}",
        marker.exists()
    );
}

#[test]
fn client_rejects_env_overrides_over_command_frame_limit_before_connecting() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let mut command = client(&workspace, &root);
    command.current_dir(&root);
    for index in 0..11 {
        command
            .arg("--env")
            .arg(format!("MOAT_109_BIG_{index}={}", "x".repeat(100_000)));
    }
    let output = run_command(
        command.arg("must-not-run-oversized-env"),
        "moat client should run and reject oversized env",
    );

    let context = "input: env overrides exceed 1 MiB command frame cap";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot encode command frame: oversized frame",
        &format!("{context}; expected structured command frame limit diagnostic"),
    );
}

#[test]
fn client_forwards_literal_env_override_and_short_alias() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-literal-env",
        &host_shell(),
        "printf '%s|%s\\n' \"$MOAT_LITERAL\" \"$MOAT_PAIR\"",
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[
            ("MOAT_LITERAL", "server-literal"),
            ("MOAT_PAIR", "server-pair"),
        ],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .arg("--env")
            .arg("MOAT_LITERAL=client-literal")
            .arg("-e")
            .arg("MOAT_PAIR=a=b=c")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: --env literal and -e value containing '='";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"client-literal|a=b=c\n",
        "{context}; expected later --env and -e overrides applied and split only at first '='; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"client-literal",
        "{context}; server logs must never contain env override values",
    );
    assert_not_contains(
        &server_stderr,
        b"a=b=c",
        "{context}; server logs must never contain env override values with '='",
    );

    let follow_up = workspace.install_script_in(
        &root,
        "show-server-env-after-override",
        &host_shell(),
        "printf '%s|%s\\n' \"$MOAT_LITERAL\" \"$MOAT_PAIR\"",
    );
    let after = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &after,
        "follow-up command without env overrides should succeed",
    );
    assert_eq!(
        after.stdout, b"server-literal|server-pair\n",
        "env overrides must apply only to the forwarded command they were passed to; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_applies_configured_forward_env_assignment() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-env",
        &host_shell(),
        concat!(
            "printf 'configured=%s\\n' \"${MOAT_180_CONFIGURED-unset}\"\n",
            "printf 'server=%s\\n' \"$MOAT_180_SERVER\"\n",
        ),
    );
    let server = Server::start_with(
        &workspace,
        &root,
        &[
            ("MOAT_180_SERVER", "server-only"),
            ("MOAT_180_CONFIGURED", "server-configured"),
        ],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["MOAT_180_CONFIGURED=from-config"]}"#,
            )
            .arg(&script),
        "moat client should run",
    );

    let context = "input: configured forwardEnv assignment";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"configured=from-config\nserver=server-only\n",
        "{context}; expected configured environment assignment in child environment; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty client stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_not_contains(
        &server.stderr_bytes(),
        b"from-config",
        "{context}; server logs must not contain configured environment values",
    );

    let follow_up = workspace.install_script_in(
        &root,
        "show-configured-env-isolation",
        &host_shell(),
        "printf 'configured=%s\\n' \"${MOAT_180_CONFIGURED-unset}\"",
    );
    let after = run_command(
        client(&workspace, &root).current_dir(&root).arg(&follow_up),
        "moat client should run",
    );
    assert_success(
        &after,
        "follow-up command without configured environment should succeed",
    );
    assert_eq!(
        after.stdout, b"configured=server-configured\n",
        "configured environment must apply only to the forwarded command it was configured for; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_applies_configured_copy_and_prefix_forward_env() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-copy-prefix",
        &host_shell(),
        concat!(
            "printf '%s|%s|%s|%s|%s|%s\\n' ",
            "\"${MOAT_180_COPY_SET-unset}\" ",
            "\"${MOAT_180_COPY_UNSET-unset}\" ",
            "\"${MOAT_180_PREFIX_ONE-unset}\" ",
            "\"${MOAT_180_PREFIX_TWO-unset}\" ",
            "\"${MOAT_180_PREFIX_MISSING-unset}\" ",
            "\"${MOAT_180_OUTSIDE-unset}\"",
        ),
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[
            ("MOAT_180_COPY_UNSET", "server-copy-unset"),
            ("MOAT_180_PREFIX_MISSING", "server-prefix-missing"),
            ("MOAT_180_OUTSIDE", "server-outside"),
        ],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["MOAT_180_COPY_SET","MOAT_180_COPY_UNSET","MOAT_180_PREFIX_*"]}"#,
            )
            .env("MOAT_180_COPY_SET", "host-copy-set")
            .env_remove("MOAT_180_COPY_UNSET")
            .env("MOAT_180_PREFIX_ONE", "host-one")
            .env("MOAT_180_PREFIX_TWO", "host-two")
            .env("MOAT_180_OUTSIDE", "host-outside")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: configured copy set/unset and prefix wildcard";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"host-copy-set|server-copy-unset|host-one|host-two|server-prefix-missing|server-outside\n",
        "{context}; expected configured copies and prefix matches, with unset copies adding nothing; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_applies_configured_bare_star_forward_env() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-star",
        &host_shell(),
        "printf '%s\\n' \"${MOAT_180_STAR-unset}\"",
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("MOAT_180_STAR", "server-star")],
        Stdio::null(),
    );

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("__NIX_MOAT_CLIENT_CONFIG", r#"{"forwardEnv":["*"]}"#)
            .env("MOAT_180_STAR", "host-star")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: configured bare '*' forwardEnv";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"host-star\n",
        "{context}; expected configured '*' to copy all host variables; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_preserves_configured_ordering_and_later_duplicate_keys() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-order",
        &host_shell(),
        concat!(
            "printf '%s|%s|%s\\n' ",
            "\"${MOAT_180_REPEAT-unset}\" ",
            "\"${MOAT_180_PAIR-unset}\" ",
            "\"${MOAT_180_PAIR_ONE-unset}\"",
        ),
    );
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["MOAT_180_REPEAT=first","MOAT_180_REPEAT=second","MOAT_180_PAIR*","MOAT_180_PAIR=last"]}"#,
            )
            .env("MOAT_180_PAIR_ONE", "host-pair-one")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: configured duplicate keys around a prefix wildcard";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"second|last|host-pair-one\n",
        "{context}; expected configured ordering preserved with later duplicate keys winning; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_prepends_configured_env_before_command_line_overrides() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-precedence",
        &host_shell(),
        "printf '%s|%s|%s\\n' \"${MOAT_180_KEY-unset}\" \"${MOAT_180_CONFLICT-unset}\" \"${MOAT_180_COPY-unset}\"",
    );
    let _server = Server::start(&workspace, &root);

    let output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["MOAT_180_KEY=configured","MOAT_180_CONFLICT=configured","MOAT_180_COPY=configured-copy"]}"#,
            )
            .env("MOAT_180_COPY", "host-copy")
            .arg("--env")
            .arg("MOAT_180_KEY=command-line")
            .arg("-e")
            .arg("MOAT_180_COPY")
            .arg(&script),
        "moat client should run",
    );

    let context = "input: configured entries followed by command-line overrides";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"command-line|configured|host-copy\n",
        "{context}; expected command-line entries to override configured entries for the same key; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_treats_unset_and_empty_forward_env_configuration_as_empty() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-default-forward-env",
        &host_shell(),
        "printf '%s\\n' \"${MOAT_180_HOST_ONLY-unset}\"",
    );
    let _server = Server::start(&workspace, &root);

    let unset_output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("MOAT_180_HOST_ONLY", "host-not-forwarded")
            .arg(&script),
        "moat client should run",
    );
    let unset_context = "input: unset __NIX_MOAT_CLIENT_CONFIG";
    assert_success(&unset_output, unset_context);
    assert_eq!(
        unset_output.stdout,
        b"unset\n",
        "{unset_context}; expected unset configuration to forward no environment variables; actual: {:?}",
        String::from_utf8_lossy(&unset_output.stdout)
    );

    let empty_output = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("__NIX_MOAT_CLIENT_CONFIG", r#"{"forwardEnv":[]}"#)
            .env("MOAT_180_HOST_ONLY", "host-not-forwarded")
            .arg(&script),
        "moat client should run",
    );
    let empty_context = "input: configured empty forwardEnv list";
    assert_success(&empty_output, empty_context);
    assert_eq!(
        empty_output.stdout,
        b"unset\n",
        "{empty_context}; expected empty forwardEnv list to forward no environment variables; actual: {:?}",
        String::from_utf8_lossy(&empty_output.stdout)
    );
}

#[test]
fn client_rejects_malformed_client_config_before_connecting_or_running_command() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let marker = root.join("malformed-config-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "must-not-run-malformed-config",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let cases: [(&str, &str, &str); 9] = [
        ("invalid JSON", "{", "EOF while parsing"),
        (
            "non-object array configuration",
            "[]",
            "invalid type: sequence",
        ),
        (
            "non-object null configuration",
            "null",
            "invalid type: null",
        ),
        (
            "non-object string configuration",
            r#""moat""#,
            "invalid type: string",
        ),
        (
            "unknown field",
            r#"{"forwardEnv":[],"extra":true}"#,
            "unknown field `extra`",
        ),
        ("missing field", "{}", "missing field `forwardEnv`"),
        (
            "duplicate field",
            r#"{"forwardEnv":[],"forwardEnv":[]}"#,
            "duplicate field `forwardEnv`",
        ),
        (
            "wrongly typed field",
            r#"{"forwardEnv":"KEY"}"#,
            "invalid type: string",
        ),
        (
            "non-string list entry",
            r#"{"forwardEnv":["KEY",1]}"#,
            "invalid type: integer",
        ),
    ];

    for (label, config, expected_cause_fragment) in cases {
        let output = run_command(
            client(&workspace, &root)
                .current_dir(&root)
                .env("__NIX_MOAT_CLIENT_CONFIG", config)
                .arg(&script),
            "moat client should run",
        );
        let context = format!("input: {label} with configuration {config:?}");
        assert_exit_code(&output, 1, &context);
        assert_empty_stdout(&output, &context);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_prefix = "moat: invalid environment variable __NIX_MOAT_CLIENT_CONFIG: ";
        assert!(
            stderr.starts_with(expected_prefix),
            "{context}; expected structured failure naming __NIX_MOAT_CLIENT_CONFIG; expected prefix: {expected_prefix:?}; actual stderr: {stderr:?}"
        );
        assert!(
            stderr.contains(expected_cause_fragment),
            "{context}; expected cause containing {expected_cause_fragment:?}; actual stderr: {stderr:?}"
        );
        assert_not_contains(
            &output.stderr,
            b"cannot connect to socket",
            &format!(
                "{context}; expected configuration validation before connecting to the moat server"
            ),
        );
        let marker_exists = marker.exists();
        assert!(
            !marker_exists,
            "{context}; expected marker {marker:?} absent before running command; actual marker_exists: {marker_exists}"
        );
    }
}

#[test]
fn client_rejects_invalid_configured_env_entry_before_connecting_or_running_command() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let server = Server::start(&workspace, &root);
    let marker = root.join("invalid-configured-env-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = workspace.install_script_in(
        &root,
        "must-not-run-invalid-configured-env",
        &host_shell(),
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let cases: [(&str, &str, &str, &str); 2] = [
        (
            "empty configured entry",
            r#"{"forwardEnv":[""]}"#,
            "''",
            "environment key is empty",
        ),
        (
            "empty configured key",
            r#"{"forwardEnv":["=secret-config-value"]}"#,
            "'=secret-config-value'",
            "environment key is empty",
        ),
    ];

    for (label, config, expected_quoted_value, expected_cause_fragment) in cases {
        let output = run_command(
            client(&workspace, &root)
                .current_dir(&root)
                .env("__NIX_MOAT_CLIENT_CONFIG", config)
                .arg(&script),
            "moat client should run",
        );
        let context = format!("input: {label} with configuration {config:?}");
        assert_exit_code(&output, 1, &context);
        assert_empty_stdout(&output, &context);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected_prefix = concat!(
            "moat: invalid environment variable __NIX_MOAT_CLIENT_CONFIG: ",
            "invalid forwardEnv entry ",
        );
        assert!(
            stderr.starts_with(expected_prefix),
            "{context}; expected structured failure naming __NIX_MOAT_CLIENT_CONFIG; expected prefix: {expected_prefix:?}; actual stderr: {stderr:?}"
        );
        assert_contains(
            &output.stderr,
            &format!("{expected_quoted_value}: {expected_cause_fragment}"),
            &format!("{context}; expected quoted invalid entry and cause"),
        );
        let marker_exists = marker.exists();
        assert!(
            !marker_exists,
            "{context}; expected marker {marker:?} absent before running command; actual marker_exists: {marker_exists}"
        );
    }

    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"secret-config-value",
        "invalid configured environment values must not appear in server logs",
    );
    assert_not_contains(
        &server_stderr,
        b"accepted",
        "invalid configured environment must fail before any command is accepted by the server",
    );
}

#[test]
fn client_does_not_forward_owned_values_through_copy_prefix_or_wildcard_specs() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-owned-env",
        &host_shell(),
        concat!(
            "printf 'config=%s\\n' \"${__NIX_MOAT_CLIENT_CONFIG-unset}\"\n",
            "printf 'root=%s\\n' \"${__NIX_MOAT_PROJECT_ROOT-unset}\"\n",
            "printf 'unowned=%s\\n' \"${__NIX_MOAT_UNOWNED-unset}\"\n",
        ),
    );
    let _server = Server::start(&workspace, &root);

    let cases: [(&str, Option<&str>, &[&str], &str); 6] = [
        (
            "configured copy of owned names",
            Some(r#"{"forwardEnv":["__NIX_MOAT_CLIENT_CONFIG","__NIX_MOAT_PROJECT_ROOT"]}"#),
            &[],
            "config=unset\nroot=unset\nunowned=unset\n",
        ),
        (
            "configured prefix __NIX_MOAT_*",
            Some(r#"{"forwardEnv":["__NIX_MOAT_*"]}"#),
            &[],
            "config=unset\nroot=unset\nunowned=host-unowned\n",
        ),
        (
            "configured wildcard *",
            Some(r#"{"forwardEnv":["*"]}"#),
            &[],
            "config=unset\nroot=unset\nunowned=host-unowned\n",
        ),
        (
            "command-line copy of owned names",
            None,
            &[
                "--env",
                "__NIX_MOAT_CLIENT_CONFIG",
                "--env",
                "__NIX_MOAT_PROJECT_ROOT",
            ],
            "config=unset\nroot=unset\nunowned=unset\n",
        ),
        (
            "command-line prefix __NIX_MOAT_*",
            None,
            &["--env", "__NIX_MOAT_*"],
            "config=unset\nroot=unset\nunowned=host-unowned\n",
        ),
        (
            "command-line wildcard *",
            None,
            &["--env", "*"],
            "config=unset\nroot=unset\nunowned=host-unowned\n",
        ),
    ];

    for (label, config, args, expected) in cases {
        let mut command = client(&workspace, &root);
        command
            .current_dir(&root)
            .env("__NIX_MOAT_UNOWNED", "host-unowned")
            .args(args)
            .arg(&script);
        if let Some(config) = config {
            command.env("__NIX_MOAT_CLIENT_CONFIG", config);
        }
        let output = run_command(&mut command, "moat client should run");
        let context = format!("input: {label}");
        assert_success(&output, &context);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{context}; expected owned values removed before forwarding resolution and unowned values handled normally; actual stdout: {:?}, stderr: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{context}; expected empty stderr; actual: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn client_help_and_version_succeed_with_malformed_client_config() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");

    let help = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .env("__NIX_MOAT_CLIENT_CONFIG", "{not-json")
            .arg("--help"),
        "moat client should run",
    );
    let help_context = "input: --help with malformed __NIX_MOAT_CLIENT_CONFIG";
    assert_success(&help, help_context);
    assert!(
        help.stderr.is_empty(),
        "{help_context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&help.stderr)
    );
    assert_contains(
        &help.stdout,
        "Usage: moat",
        &format!("{help_context}; expected client usage output on stdout"),
    );

    let version = run_command(
        client(&workspace, &root)
            .env_remove("__NIX_MOAT_PROJECT_ROOT")
            .env("__NIX_MOAT_CLIENT_CONFIG", "{not-json")
            .arg("--version"),
        "moat client should run",
    );
    let version_context = "input: --version with malformed __NIX_MOAT_CLIENT_CONFIG";
    assert_success(&version, version_context);
    assert!(
        version.stderr.is_empty(),
        "{version_context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&version.stderr)
    );
    let expected_version = format!("moat {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        expected_version,
        "{version_context}; expected version output on stdout; expected: {expected_version:?}; actual: {:?}",
        String::from_utf8_lossy(&version.stdout)
    );
}

#[test]
fn client_tty_term_rule_accounts_for_configured_and_command_line_entries() {
    let workspace = Workspace::new();
    let root = workspace.create_project("project");
    let script = workspace.install_script_in(
        &root,
        "show-configured-term",
        &host_shell(),
        "printf '%s' \"$TERM\"",
    );
    let _server = Server::start_with(
        &workspace,
        &root,
        &[("TERM", "MOAT-180-SERVER-TERM")],
        Stdio::null(),
    );

    let implicit = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-180-HOST-TERM")
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["MOAT_180_OTHER=configured"]}"#,
            )
            .arg("-t")
            .arg(&script),
        "moat client should run",
    );
    let implicit_context = "input: forced TTY with configured non-TERM entry";
    assert_success(&implicit, implicit_context);
    assert_eq!(
        implicit.stdout,
        b"MOAT-180-HOST-TERM",
        "{implicit_context}; expected implicit host TERM when neither source sets TERM; actual: {:?}",
        String::from_utf8_lossy(&implicit.stdout)
    );

    let configured = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-180-HOST-TERM")
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["TERM=MOAT-180-CONFIGURED-TERM"]}"#,
            )
            .arg("-t")
            .arg(&script),
        "moat client should run",
    );
    let configured_context = "input: forced TTY with configured TERM";
    assert_success(&configured, configured_context);
    assert_eq!(
        configured.stdout,
        b"MOAT-180-CONFIGURED-TERM",
        "{configured_context}; expected configured TERM to prevent implicit host TERM override; actual: {:?}",
        String::from_utf8_lossy(&configured.stdout)
    );

    let command_line = run_command(
        client(&workspace, &root)
            .current_dir(&root)
            .env("TERM", "MOAT-180-HOST-TERM")
            .env(
                "__NIX_MOAT_CLIENT_CONFIG",
                r#"{"forwardEnv":["TERM=MOAT-180-CONFIGURED-TERM"]}"#,
            )
            .arg("-t")
            .arg("-e")
            .arg("TERM=MOAT-180-CLI-TERM")
            .arg(&script),
        "moat client should run",
    );
    let command_line_context = "input: forced TTY with configured and command-line TERM";
    assert_success(&command_line, command_line_context);
    assert_eq!(
        command_line.stdout,
        b"MOAT-180-CLI-TERM",
        "{command_line_context}; expected command-line TERM to override configured TERM; actual: {:?}",
        String::from_utf8_lossy(&command_line.stdout)
    );
}
