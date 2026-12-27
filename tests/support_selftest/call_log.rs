//! Self-tests for shared call-log parsing and logged fake tools.

use std::fs;
use std::path::PathBuf;

use super::catch_panic_message;
use crate::support::call_log::parse_calls;
use crate::support::logged_tool::LoggedTool;
use crate::support::workspace::{Workspace, find_program_on_path};

fn sh_interpreter() -> PathBuf {
    find_program_on_path("sh")
        .unwrap_or_else(|| panic!("input: host PATH; expected: sh executable; actual: missing"))
}

#[test]
fn logged_tool_records_calls_and_arguments_in_order_through_prepared_commands() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let tool = LoggedTool::install(&workspace, "recorder", &sh, r#"printf 'called:%s' "$*""#);

    let first = workspace
        .prepare_command("recorder", &project)
        .args(["alpha", "two words"])
        .run("logged tool first call");
    assert!(
        first.status.success(),
        "input: logged recorder first invocation; expected: success; actual status: {:?}; stderr: {:?}",
        first.status,
        String::from_utf8_lossy(&first.stderr)
    );
    let second = workspace
        .prepare_command("recorder", &project)
        .arg("gamma")
        .run("logged tool second call");
    assert!(
        second.status.success(),
        "input: logged recorder second invocation; expected: success; actual status: {:?}; stderr: {:?}",
        second.status,
        String::from_utf8_lossy(&second.stderr)
    );

    let calls = tool.calls();
    let expected = vec![
        vec!["alpha".to_owned(), "two words".to_owned()],
        vec!["gamma".to_owned()],
    ];
    assert_eq!(
        calls, expected,
        "input: two prepared invocations of logged recorder; expected ordered calls {expected:?}; actual: {calls:?}"
    );
    assert_eq!(
        tool.script_path().parent(),
        Some(workspace.bin_dir()),
        "input: installed logged tool script {:?}; expected: inside workspace bin directory {:?}; actual parent: {:?}",
        tool.script_path(),
        workspace.bin_dir(),
        tool.script_path().parent()
    );
    assert!(
        tool.log_path().is_file(),
        "input: logged tool call log {:?}; expected: file owned by handle; actual: missing",
        tool.log_path()
    );
}

#[test]
fn prepared_commands_inject_logged_tool_log_path_environment_variable() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let tool = LoggedTool::install(
        &workspace,
        "probe-tool",
        &sh,
        r#"printf 'env=%s' "${FAKE_PROBE_TOOL_LOG-<unset>}""#,
    );
    assert_eq!(
        tool.env_var(),
        "FAKE_PROBE_TOOL_LOG",
        "input: logged tool name \"probe-tool\"; expected derived env var {:?}; actual: {:?}",
        "FAKE_PROBE_TOOL_LOG",
        tool.env_var()
    );

    let output = workspace
        .prepare_command("probe-tool", &project)
        .arg("payload")
        .run("logged tool log path injection");
    assert!(
        output.status.success(),
        "input: prepared invocation of logged probe-tool; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let actual = String::from_utf8_lossy(&output.stdout).into_owned();
    let expected = format!("env={}", tool.log_path().display());
    assert_eq!(
        actual, expected,
        "input: prepared invocation of logged probe-tool; expected injected log path {expected:?}; actual stdout: {actual:?}"
    );
    assert_eq!(
        tool.calls(),
        vec![vec!["payload".to_owned()]],
        "input: prepared probe-tool invocation with argument \"payload\"; expected recorded call; actual: {:?}",
        tool.calls()
    );
}

#[test]
fn clearing_logged_tool_removes_recorded_calls_and_allows_fresh_recording() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let tool = LoggedTool::install(&workspace, "clear-tool", &sh, "printf 'ran'");
    let empty: Vec<Vec<String>> = Vec::new();
    assert_eq!(
        tool.calls(),
        empty,
        "input: newly installed logged clear-tool; expected no recorded calls; actual: {:?}",
        tool.calls()
    );

    let output = workspace
        .prepare_command("clear-tool", &project)
        .arg("before")
        .run("logged tool call before clear");
    assert!(
        output.status.success(),
        "input: logged clear-tool invocation before clear; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        tool.calls(),
        vec![vec!["before".to_owned()]],
        "input: logged clear-tool invocation before clear; expected recorded call [\"before\"]; actual: {:?}",
        tool.calls()
    );

    tool.clear();
    assert_eq!(
        tool.calls(),
        empty,
        "input: logged clear-tool after clear; expected no recorded calls; actual: {:?}",
        tool.calls()
    );

    let output = workspace
        .prepare_command("clear-tool", &project)
        .arg("after")
        .run("logged tool call after clear");
    assert!(
        output.status.success(),
        "input: logged clear-tool invocation after clear; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        tool.calls(),
        vec![vec!["after".to_owned()]],
        "input: logged clear-tool invocation after clear; expected only fresh call [\"after\"]; actual: {:?}",
        tool.calls()
    );
}

#[test]
fn multiple_logged_tools_keep_independent_ordered_call_logs() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let alpha = LoggedTool::install(&workspace, "alpha", &sh, "printf 'alpha'");
    let beta = LoggedTool::install(&workspace, "nix-store", &sh, "printf 'beta'");
    assert_eq!(
        alpha.env_var(),
        "FAKE_ALPHA_LOG",
        "input: logged tool name \"alpha\"; expected env var {:?}; actual: {:?}",
        "FAKE_ALPHA_LOG",
        alpha.env_var()
    );
    assert_eq!(
        beta.env_var(),
        "FAKE_NIX_STORE_LOG",
        "input: logged tool name \"nix-store\"; expected env var {:?}; actual: {:?}",
        "FAKE_NIX_STORE_LOG",
        beta.env_var()
    );
    assert_ne!(
        alpha.log_path(),
        beta.log_path(),
        "input: two logged tools alpha and nix-store; expected distinct call-log files; actual both {:?}",
        alpha.log_path()
    );

    for (program, argument) in [
        ("alpha", "a1"),
        ("nix-store", "b1"),
        ("alpha", "a2"),
        ("nix-store", "b2"),
    ] {
        let output = workspace
            .prepare_command(program, &project)
            .arg(argument)
            .run("interleaved logged tool invocation");
        assert!(
            output.status.success(),
            "input: interleaved invocation of {program} with {argument}; expected: success; actual status: {:?}; stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_eq!(
        alpha.calls(),
        vec![vec!["a1".to_owned()], vec!["a2".to_owned()]],
        "input: interleaved alpha invocations; expected its own ordered calls; actual: {:?}",
        alpha.calls()
    );
    assert_eq!(
        beta.calls(),
        vec![vec!["b1".to_owned()], vec!["b2".to_owned()]],
        "input: interleaved nix-store invocations; expected its own ordered calls; actual: {:?}",
        beta.calls()
    );

    alpha.clear();
    let empty: Vec<Vec<String>> = Vec::new();
    assert_eq!(
        alpha.calls(),
        empty,
        "input: alpha after clearing its log; expected no recorded calls; actual: {:?}",
        alpha.calls()
    );
    assert_eq!(
        beta.calls(),
        vec![vec!["b1".to_owned()], vec!["b2".to_owned()]],
        "input: nix-store after clearing alpha's log; expected nix-store calls untouched; actual: {:?}",
        beta.calls()
    );
}

#[test]
fn malformed_logged_tool_log_line_reports_path_line_and_offending_content() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let tool = LoggedTool::install(&workspace, "broken-tool", &sh, "printf 'unused'");
    let log_path = tool.log_path().to_path_buf();
    fs::write(&log_path, "stray-argument\nCALL\nvalid\n").unwrap_or_else(|error| {
        panic!(
            "input: malformed call log fixture {log_path:?}; expected: writable; actual error: {error}"
        )
    });

    let message = catch_panic_message(|| {
        let _ = tool.calls();
    });

    let log_path_text = log_path.display().to_string();
    assert!(
        message.contains(&log_path_text),
        "input: malformed call log panic message; expected: log path {log_path_text:?}; actual: {message:?}"
    );
    assert!(
        message.contains("broken-tool"),
        "input: malformed call log panic message; expected: logged tool name \"broken-tool\"; actual: {message:?}"
    );
    assert!(
        message.contains("line 1"),
        "input: malformed call log panic message; expected: line number 1; actual: {message:?}"
    );
    assert!(
        message.contains("stray-argument"),
        "input: malformed call log panic message; expected: offending content \"stray-argument\"; actual: {message:?}"
    );
}

#[test]
fn call_log_parser_reports_malformed_line_context_content_and_lossy_arguments() {
    let context = "call log parser malformed self-test";
    let message = catch_panic_message(|| {
        let _ = parse_calls(b"orphan-line 42\nCALL\nvalid\n", context);
    });
    assert!(
        message.contains(context),
        "input: malformed parser panic message; expected: context {context:?}; actual: {message:?}"
    );
    assert!(
        message.contains("line 1"),
        "input: malformed parser panic message; expected: line number 1; actual: {message:?}"
    );
    assert!(
        message.contains("orphan-line 42"),
        "input: malformed parser panic message; expected: offending content \"orphan-line 42\"; actual: {message:?}"
    );

    let calls = parse_calls(b"CALL\nfirst\n\xff\nCALL\nsecond\n", context);
    let expected = vec![
        vec!["first".to_owned(), "\u{fffd}".to_owned()],
        vec!["second".to_owned()],
    ];
    assert_eq!(
        calls, expected,
        "input: call log bytes with non-UTF-8 argument; expected lossy UTF-8 calls {expected:?}; actual: {calls:?}"
    );
}

#[test]
fn plain_workspace_scripts_and_tools_remain_unlogged_by_default() {
    let sh = sh_interpreter();
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let plain_script = workspace.install_script(
        "plain-script",
        &sh,
        r#"printf 'script:%s:%s' "$1" "${FAKE_PLAIN_SCRIPT_LOG-<unset>}""#,
    );
    let output = workspace
        .prepare_command(plain_script.as_os_str(), &project)
        .arg("value")
        .run("plain project script remains unlogged");
    assert!(
        output.status.success(),
        "input: prepared plain project script; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"script:value:<unset>",
        "input: prepared plain project script; expected stdout {:?}; actual: {:?}",
        b"script:value:<unset>", output.stdout
    );

    let plain_tool = workspace.install_tool(
        "plain-tool",
        &sh,
        r#"printf 'tool:%s:%s' "$1" "${FAKE_PLAIN_TOOL_LOG-<unset>}""#,
    );
    assert_eq!(
        plain_tool.parent(),
        Some(workspace.bin_dir()),
        "input: plain installed tool {plain_tool:?}; expected: inside workspace bin directory {:?}; actual parent: {:?}",
        workspace.bin_dir(),
        plain_tool.parent()
    );
    let output = workspace
        .prepare_command("plain-tool", &project)
        .arg("value")
        .run("plain installed tool remains unlogged");
    assert!(
        output.status.success(),
        "input: prepared plain installed tool; expected: success; actual status: {:?}; stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout, b"tool:value:<unset>",
        "input: prepared plain installed tool; expected stdout {:?}; actual: {:?}",
        b"tool:value:<unset>", output.stdout
    );
    assert!(
        !workspace.root().join("logs").exists(),
        "input: workspace after installing and running plain scripts; expected: no call-log directory created; actual: {:?} exists",
        workspace.root().join("logs")
    );
}
