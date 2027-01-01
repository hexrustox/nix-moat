//! Failure diagnostics reported by the launcher.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

use crate::harness::{
    MOAT_DEV_SHELL_FINGERPRINT, PROFILE_TARGET, Workspace, assert_failure, assert_mode,
};

#[test]
fn failed_generation_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL", "1")
        .run("moat-launcher should run");

    assert_failure(&output, "failed nix flake archive must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
            "fake nix failure\n",
            "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
        ),
        "generation failure must render the operation summary, tool status, raw stderr, and hint"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed generation must not start moat-server; actual server log: {:?}",
        workspace.server_log()
    );
    assert!(
        workspace.hook_log().is_empty(),
        "failed generation must not run devshell shellHook"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        moat_dir.is_dir(),
        "launcher must create .nix-moat before generation"
    );
    assert_mode(&moat_dir, 0o700, ".nix-moat must remain private");
    assert!(
        !moat_dir.join("metadata").exists()
            && !moat_dir.join("env.sh").exists()
            && !moat_dir.join("closure-paths").exists()
            && !moat_dir.join("profile.export").exists(),
        "failed generation must leave no published cache files"
    );
    let mut entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![".gitignore".to_owned(), "launcher-config.json".to_owned()],
        "failed generation must clean up staging files while leaving the launcher configuration; actual entries: {entries:?}"
    );
}

#[test]
fn failed_print_dev_env_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let output = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_FAIL_PRINT_DEV_ENV", "1")
        .run("moat-launcher should run");

    assert_failure(&output, "failed nix print-dev-env must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n",
            "fake nix print-dev-env failure\n",
        ),
        "print-dev-env failure must render the operation summary, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "snapshot creation should succeed before print-dev-env fails; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed print-dev-env must be attempted exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "failed print-dev-env must not run devshell shellHook or start moat-server"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        !moat_dir.join("metadata").exists()
            && !moat_dir.join("env.sh").exists()
            && !moat_dir.join("closure-paths").exists()
            && !moat_dir.join("profile.export").exists(),
        "failed print-dev-env must leave no published cache files"
    );
    let mut entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![".gitignore".to_owned(), "launcher-config.json".to_owned()],
        "failed print-dev-env must discard staging files while leaving the launcher configuration; actual entries: {entries:?}"
    );
}

#[test]
fn failed_nix_store_export_leaves_no_usable_cache_or_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_STORE_FAIL_EXPORT", "1")
        .run("moat-launcher should run");

    assert_failure(&output, "failed profile export must fail startup");
    let expected = format!(
        "moat-launcher: cannot export moat devshell profile '{PROFILE_TARGET}': 'nix-store' exited with status 1\nfake nix-store export failure\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "profile export failure must identify the profile and tool status and preserve raw stderr"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed profile export must not start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "failed profile export must not publish cache metadata"
    );
}

#[test]
fn failed_gc_root_registration_leaves_no_usable_cache_or_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1")
        .run("moat-launcher should run");

    assert_failure(&output, "failed GC-root registration must fail startup");
    let profile_root = workspace.project.join(".nix-moat/profile");
    let expected = format!(
        "moat-launcher: cannot register moat devshell GC root '{}': 'nix-store' exited with status 1\nfake nix-store add-root failure\n",
        profile_root.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "GC-root failure must identify the GC root and tool status and preserve raw stderr"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed GC-root registration must not start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "failed GC-root registration must not publish cache metadata"
    );
}

#[test]
fn failed_publication_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let moat_dir = workspace.project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    fs::set_permissions(&moat_dir, Permissions::from_mode(0o700))
        .expect(".nix-moat should be private");
    fs::create_dir(moat_dir.join("closure-paths")).expect("blocking directory should be creatable");

    let output = workspace.launcher().run("moat-launcher should run");

    assert_failure(&output, "failed cache publication must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-launcher: cannot publish cache file 'closure-paths' to '{}': ",
        moat_dir.join("closure-paths").display()
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "publication failure must identify the failed cache artifact and path; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed publication must not start moat-server"
    );
    assert!(
        !moat_dir.join("metadata").exists(),
        "metadata must be published last, so failed publication leaves no valid cache metadata"
    );
    assert!(
        fs::symlink_metadata(moat_dir.join("profile")).is_err(),
        "GC-root registration must happen during publication, not before cache files are published"
    );
}

#[test]
fn failed_environment_sourcing_reports_error_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL_ENV", "1")
        .run("moat-launcher should run");

    assert_failure(&output, "failed environment sourcing must fail startup");
    let env_script = workspace.project.join(".nix-moat/env.sh");
    let expected = format!(
        "moat-launcher: cannot source moat devshell environment '{}': exited with status 1\n",
        env_script.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "sourcing failure must name the sourced path and status in the standard format"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "sourcing failure must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn failed_environment_sourcing_propagates_status_and_quotes_path_with_single_quote() {
    let workspace = Workspace::with_project_name("project's");
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL_ENV", "1")
        .env("FAKE_NIX_FAIL_ENV_STATUS", "7")
        .run("moat-launcher should run");

    assert_eq!(
        output.status.code(),
        Some(7),
        "sourcing failure must propagate the sourced script's exit status; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let env_script = workspace.project.join(".nix-moat/env.sh");
    let expected = format!(
        "moat-launcher: cannot source moat devshell environment \"{}\": exited with status 7\n",
        env_script.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "sourcing failure must double-quote a path containing a single quote and report its status"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "sourcing failure must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn missing_configured_server_fails_after_sourcing_without_cache_regeneration_hint() {
    let workspace = Workspace::new();
    let missing_server = workspace.root().join("missing-server");
    let output = workspace
        .launcher()
        .env("__NIX_MOAT_SERVER_PATH", &missing_server)
        .run("moat-launcher should run");

    assert_eq!(
        output.status.code(),
        Some(127),
        "an exec failure for the configured server must exit with status 127; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("delete '.nix-moat'"),
        "a missing image server must not suggest regenerating the moat devshell cache; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.server_log().is_empty(),
        "a missing configured server must not start another moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "the configured server is executed only after sourcing runs the devshell shellHook exactly once"
    );
}

#[test]
fn external_command_failure_preserves_raw_stderr_between_diagnostic_and_hint() {
    let workspace = Workspace::new();
    let raw_stderr = "\n  indented line\n\tTabbed\n\n";
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL", "1")
        .env("FAKE_NIX_FAIL_STATUS", "23")
        .env("FAKE_NIX_FAIL_STDERR", raw_stderr)
        .run("moat-launcher should run");

    assert_failure(
        &output,
        "external command failure must still exit with the launcher runtime status",
    );
    let expected = format!(
        "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 23\n{raw_stderr}moat-launcher: hint: ensure 'flake.lock' is present and up to date\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "raw stderr must appear verbatim after the main diagnostic and before the hint"
    );
}

#[test]
fn external_command_failure_without_hint_preserves_unterminated_stderr() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL_PRINT_DEV_ENV", "1")
        .env("FAKE_NIX_PRINT_DEV_ENV_STDERR", "unterminated")
        .run("moat-launcher should run");

    assert_failure(&output, "failed nix print-dev-env must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n",
            "unterminated",
        ),
        "unterminated raw stderr without a hint must be preserved without appending a newline"
    );
}

#[test]
fn external_command_failure_omits_empty_stderr_block() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL", "1")
        .env("FAKE_NIX_FAIL_STDERR", "")
        .run("moat-launcher should run");

    assert_failure(&output, "failed nix flake archive must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
            "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
        ),
        "empty captured stderr must not render a blank stderr block"
    );
}

#[test]
fn missing_external_tool_reports_run_failure_with_os_cause() {
    let workspace = Workspace::new();
    let empty_bin = workspace.root().join("empty-bin");
    fs::create_dir(&empty_bin).expect("empty PATH directory should be creatable");
    let output = workspace
        .launcher()
        .env("PATH", &empty_bin)
        .run("moat-launcher should run");

    assert_failure(&output, "missing nix tool must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-launcher: cannot run 'nix': ")
            && stderr.contains("No such file or directory"),
        "missing tool must report a run failure with the operating-system cause; actual: {stderr:?}"
    );
}
