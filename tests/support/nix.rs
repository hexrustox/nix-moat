//! Shared black-box Nix evaluation helpers.
//!
//! These helpers run the real `nix eval` command against the repository and
//! assert only rendered evaluation output and exit behavior. They do not import
//! production code.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use super::process::run_command;

/// Environment variable set by the ordinary-branch pre-push path to skip
/// release-archive-building tests while retaining the rest of `task check`.
pub(crate) const SKIP_RELEASE_ARCHIVE_TESTS_ENV: &str = "NIX_MOAT_SKIP_RELEASE_ARCHIVE_TESTS";

/// Shared Nix expression bindings for consumer `pkgs` evaluation.
pub(crate) const PKGS_BINDING: &str = r#"
  dev = builtins.getFlake (toString ./dev);
  pkgs = import dev.inputs.nixpkgs { system = "x86_64-linux"; };
"#;

/// Returns whether release-archive-building tests should skip themselves.
pub(crate) fn release_archive_builds_skipped() -> bool {
    std::env::var_os(SKIP_RELEASE_ARCHIVE_TESTS_ENV)
        .is_some_and(|value| value == std::ffi::OsStr::new("1"))
}

/// Returns the repository root containing the integration-test manifest.
pub(crate) fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// Runs `nix eval --impure` with the given expression in the repository root.
pub(crate) fn run_nix_eval(expression: &str, json_output: bool) -> Output {
    let mut command = Command::new("nix");
    command
        .current_dir(repository_root())
        .args(["eval", "--impure"]);
    command.arg(if json_output { "--json" } else { "--raw" });
    command.args(["--expr", expression]);
    run_command(&mut command, "evaluate nix expression")
}

/// Asserts that an external command succeeded with diagnostic output.
pub(crate) fn assert_command_succeeded(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected successful status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Evaluates a Nix expression and returns trimmed raw stdout.
pub(crate) fn evaluate_raw(expression: &str, context: &str) -> String {
    let output = run_nix_eval(expression, false);
    assert_command_succeeded(&output, context);
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Evaluates a Nix expression and parses its JSON output.
pub(crate) fn evaluate_json(expression: &str, context: &str) -> Value {
    let output = run_nix_eval(expression, true);
    assert_command_succeeded(&output, context);
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!("{context}; expected valid JSON; actual stdout: {text:?}; error: {error}")
    })
}

/// Evaluates a Nix expression expected to succeed and returns trimmed stdout.
pub(crate) fn assert_eval_succeeds(expression: &str, json: bool, context: &str) -> String {
    let output = run_nix_eval(expression, json);
    assert_command_succeeded(&output, context);
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Evaluates a Nix expression expected to fail and checks its rendered message.
pub(crate) fn assert_eval_fails(
    expression: &str,
    expected: &[&str],
    forbidden: &[&str],
    context: &str,
) {
    let output = run_nix_eval(expression, false);
    assert!(
        !output.status.success(),
        "{context}; expected failing status; actual status: {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for fragment in expected {
        assert!(
            stderr.contains(fragment),
            "{context}; expected stderr containing {fragment:?}; actual stderr: {stderr:?}"
        );
    }
    for fragment in forbidden {
        assert!(
            !stderr.contains(fragment),
            "{context}; expected stderr not containing {fragment:?}; actual stderr: {stderr:?}"
        );
    }
    for line in stderr.lines() {
        let trimmed = line.trim_end();
        if let Some(start) = trimmed.find("nix-moat:") {
            assert!(
                !trimmed[start..].ends_with('.'),
                "{context}; expected nix-moat message without a trailing period; actual line: {trimmed:?}"
            );
        }
    }
}
