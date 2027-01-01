//! First-start generation, environment publication, and process behavior.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common::expected_moat_dev_shell_fingerprint;
use crate::harness::{
    CLOSURE_PATH, MOAT_DEV_SHELL_FINGERPRINT, PROFILE_TARGET, Workspace, assert_failure,
    assert_mode, assert_success, string_args,
};

#[test]
fn first_start_sources_devshell_environment_and_starts_moat_server() {
    let workspace = Workspace::new();
    let output = workspace.launcher().run("moat-launcher should run");

    assert_success(&output, "first start with no cache should succeed");
    assert_eq!(
        output.status.code(),
        Some(0),
        "successful launcher run must exit with status 0"
    );
    assert!(
        output.stderr.is_empty(),
        "first start must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "moat-server must inherit exported and plain devshell variables, exported functions, and one hook run"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "moat-server must be executed as the foreground server process"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "devshell shellHook must run exactly once before moat-server starts"
    );
}

#[test]
fn first_start_generates_devshell_cache_with_nix_and_nix_store() {
    let workspace = Workspace::new();
    let output = workspace.launcher().run("moat-launcher should run");
    assert_success(&output, "first start with no cache should succeed");

    let moat_dir = workspace.project.join(".nix-moat");
    assert!(moat_dir.is_dir(), "launcher must create .nix-moat");
    assert_mode(&moat_dir, 0o700, ".nix-moat must be private");
    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect(".nix-moat/.gitignore should be readable");
    assert!(
        gitignore.lines().any(|line| line == "*"),
        ".nix-moat/.gitignore must ignore everything; actual: {gitignore:?}"
    );

    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "snapshot creation and nix print-dev-env must run from the project root"
    );
    let archive_calls = workspace.archive_calls();
    assert_eq!(
        archive_calls,
        vec![string_args(&[
            "flake",
            "archive",
            "--json",
            "--no-update-lock-file",
            "."
        ])],
        "first start must create an immutable evaluation snapshot without updating flake.lock"
    );
    let print_dev_env_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_dev_env_calls.len(),
        1,
        "first start must invoke nix print-dev-env exactly once; actual calls: {print_dev_env_calls:?}"
    );
    let nix_call = &print_dev_env_calls[0];
    assert_eq!(
        (
            nix_call.first().map(String::as_str),
            nix_call.get(1).map(String::as_str)
        ),
        (Some("print-dev-env"), Some("--profile")),
        "launcher must run nix print-dev-env with a profile for the moat devshell; actual: {nix_call:?}"
    );
    let staging_profile = Path::new(&nix_call[2]);
    assert!(
        staging_profile.starts_with(&moat_dir)
            && staging_profile
                .file_name()
                .is_some_and(|name| name == "profile"),
        "nix print-dev-env profile must be staged under .nix-moat; actual: {staging_profile:?}"
    );
    let installable = nix_call
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "nix print-dev-env must evaluate the immutable snapshot through its store path; actual: {installable:?}"
    );

    let expected_nix_store_calls = vec![
        string_args(&["--query", "--requisites", PROFILE_TARGET]),
        string_args(&["--export", PROFILE_TARGET]),
        vec![
            "--add-root".to_owned(),
            moat_dir.join("profile").display().to_string(),
            "--realise".to_owned(),
            PROFILE_TARGET.to_owned(),
        ],
    ];
    assert_eq!(
        workspace.nix_store.calls(),
        expected_nix_store_calls,
        "launcher must record the closure, export the profile target, and register the final profile GC root"
    );
}

#[test]
fn custom_moat_devshell_name_selects_that_flake_output() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher_with_moat_devshell_name("my-moat")
        .run("moat-launcher should run");

    assert_success(
        &output,
        "first start with a custom moat devshell name should succeed",
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "custom moat devshell name must invoke nix print-dev-env exactly once; actual calls: {print_calls:?}"
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#my-moat"),
        "nix print-dev-env must evaluate the configured moat devshell output #my-moat; actual: {installable:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "custom moat devshell output must start moat-server"
    );
}

#[test]
fn missing_moat_devshell_output_fails_without_starting_moat_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher_with_moat_devshell_name("missing-shell")
        .env("FAKE_NIX_AVAILABLE_OUTPUT", "moat")
        .run("moat-launcher should run");

    assert_failure(
        &output,
        "missing moat devshell output must fail through the nix command-failure path",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n"
        ) && stderr.contains("does not provide attribute 'missing-shell'"),
        "missing output error must report the existing command failure and raw nix stderr; actual: {stderr:?}"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "missing moat devshell output must attempt nix print-dev-env once; actual calls: {print_calls:?}"
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.ends_with("#missing-shell"),
        "missing output failure must evaluate the configured moat devshell output; actual: {installable:?}"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "missing moat devshell output must not run devshell shellHook or start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "missing moat devshell output must not publish cache metadata"
    );
}

#[test]
fn first_start_publishes_env_closure_profile_and_metadata() {
    let workspace = Workspace::new();
    let output = workspace.launcher().run("moat-launcher should run");
    assert_success(&output, "first start with no cache should succeed");

    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");
    assert_eq!(
        fs::read_to_string(moat_dir.join("closure-paths"))
            .expect("closure path list should be readable"),
        format!("{CLOSURE_PATH}\n"),
        "closure path list must contain the profile dependencies without the separately exported profile target"
    );
    assert!(
        moat_dir.join("env.sh").is_file(),
        "published cache must include the generated environment script"
    );
    assert_eq!(
        fs::read(moat_dir.join("profile.export")).expect("profile export should be readable"),
        b"FAKE_EXPORT\n",
        "profile target export must be published"
    );
    let metadata =
        fs::read_to_string(moat_dir.join("metadata")).expect("cache metadata should be readable");
    assert!(
        metadata.contains("format-version=3")
            && metadata.contains(&format!(
                "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
            ))
            && metadata.contains(&format!("profile-target={PROFILE_TARGET}")),
        "cache metadata must record format version, moat devshell fingerprint, and profile target; actual: {metadata:?}"
    );
    assert_eq!(
        fs::read_link(&profile_root).expect("profile GC root symlink should exist"),
        PathBuf::from(PROFILE_TARGET),
        "profile GC root must point at the generated profile target"
    );

    let mut entries: Vec<String> = fs::read_dir(&moat_dir)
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
        vec![
            ".gitignore",
            "closure-paths",
            "command-wrapper-binaries",
            "env.sh",
            "launcher-config.json",
            "metadata",
            "profile",
            "profile.export",
        ],
        "published cache, launcher configuration, and runtime wrappers must contain only the expected files and leave no staging directory behind"
    );
}

#[test]
fn launcher_ignores_command_line_arguments() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let command = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .args([
            "--moat-devshell-fingerprint",
            "wrong-fingerprint",
            "--watch-file",
            "missing.lock",
            "positional",
        ]);

    let output = command.run("moat-launcher should run");

    assert_success(
        &output,
        "launcher must ignore command-line arguments and use environment configuration",
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}")),
        "environment-configured fingerprint must be used instead of command-line arguments; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "launcher with ignored arguments must still start moat-server"
    );
}

#[test]
fn child_processes_never_inherit_launcher_environment() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "first start should succeed");
    workspace.assert_children_did_not_inherit_launcher_environment("first start");
    assert!(
        !fs::read_to_string(&workspace.nix_env_log)
            .expect("nix env log should be readable")
            .is_empty()
            && !fs::read_to_string(&workspace.nix_store_env_log)
                .expect("nix-store env log should be readable")
                .is_empty()
            && !fs::read_to_string(&workspace.bash_env_log)
                .expect("bash env log should be readable")
                .is_empty()
            && !fs::read_to_string(&workspace.server_env_log)
                .expect("server env log should be readable")
                .is_empty(),
        "first start should exercise nix, nix-store, bash, and moat-server"
    );

    workspace.clear_logs();
    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&second, "cache-hit start should succeed");
    workspace.assert_children_did_not_inherit_launcher_environment("cache-hit start");
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "cache hit should not invoke nix or nix-store"
    );
    assert!(
        !fs::read_to_string(&workspace.bash_env_log)
            .expect("bash env log should be readable")
            .is_empty()
            && !fs::read_to_string(&workspace.server_env_log)
                .expect("server env log should be readable")
                .is_empty(),
        "cache-hit start should still exercise bash and moat-server"
    );
}

#[test]
fn launcher_config_watch_files_support_json_special_characters() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let watch_file = "weird \"quote\" \\ slash/naïve 日本語.lock";
    let watch_path = workspace.project.join(watch_file);
    fs::create_dir_all(
        watch_path
            .parent()
            .expect("nested watch file should have a parent"),
    )
    .expect("nested watch file directory should be creatable");
    fs::write(&watch_path, "special-content").expect("special watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[(watch_file, Some("special-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &[watch_file],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &output,
        "JSON-special watch file paths should round-trip through launcher configuration",
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1").join(watch_file)).ok(),
        Some("special-content".to_owned()),
        "special-character watch file must be copied into the evaluation snapshot"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "special-character watch file configuration must start moat-server"
    );
}

#[test]
fn devshell_shell_hook_runs_exactly_once_on_every_start() {
    let workspace = Workspace::new();
    let first = workspace.launcher().run("moat-launcher should run");
    assert_success(&first, "first start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "first start must run devshell shellHook exactly once"
    );

    fs::write(&workspace.server_log, "").expect("server log should be truncatable");
    fs::write(&workspace.hook_log, "").expect("hook log should be truncatable");
    let second = workspace.launcher().run("moat-launcher should run");
    assert_success(&second, "second start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "each start must run devshell shellHook exactly once, not skip or duplicate it"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "second start must start moat-server exactly once"
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("hook-count=1\n"),
        "moat-server must observe one hook run on each start; actual stdout: {:?}",
        String::from_utf8_lossy(&second.stdout)
    );
}
