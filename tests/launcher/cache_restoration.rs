//! Cache restoration, fallback regeneration, and cache deletion behavior.

use std::fs;

use crate::harness::{
    MOAT_DEV_SHELL_FINGERPRINT, POLL_INTERVAL, Workspace, assert_failure, assert_success,
    string_args,
};
use crate::support::polling::wait_until_default;
use crate::support::process::RunningChild;

#[test]
fn cache_hit_sources_cached_environment_without_evaluating_devshell() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(&second, "cache hit should still start moat-server");
    assert!(
        second.stderr.is_empty(),
        "cache hit must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix.calls().is_empty(),
        "cache hit must not invoke nix print-dev-env; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.nix_store.calls().is_empty(),
        "cache hit must not invoke nix-store; actual nix-store calls: {:?}",
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "cache hit must run devshell shellHook exactly once through the sourced environment"
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "cache hit must start moat-server with the cached devshell environment"
    );
}

#[test]
fn configuration_file_changes_with_matching_fingerprint_reuse_cache_and_leave_metadata_unchanged() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata_before =
        fs::read(&metadata_path).expect("primed cache metadata should be readable");
    let config_path = workspace.launcher_config_path();

    let rewritten_config = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "renamed-shell",
            Some(MOAT_DEV_SHELL_FINGERPRINT),
            &["flake.nix", "flake.nix", "flake.nix"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should reuse cache with rewritten configuration");

    assert_success(
        &rewritten_config,
        "input: configuration file with changed devshell name and duplicate watch files but matching fingerprint; expected: cache reuse succeeds",
    );
    let config_contents =
        fs::read(&config_path).expect("launcher configuration file should remain readable");
    assert!(
        String::from_utf8_lossy(&config_contents).contains(r#""moatDevShellName":"renamed-shell""#),
        "input: rewritten launcher configuration; expected: changed devshell name preserved; actual: {:?}",
        String::from_utf8_lossy(&config_contents)
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "input: matching fingerprint configuration file change; expected: no nix or nix-store calls; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        fs::read(&metadata_path).expect("cache metadata should remain readable"),
        metadata_before,
        "input: configuration file change with matching fingerprint; expected: cache metadata unchanged"
    );
    assert_eq!(
        workspace.archive_calls().len(),
        0,
        "input: matching fingerprint configuration file change; expected: no new evaluation snapshot; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "input: matching fingerprint configuration file change; expected: moat-server started from restored cache"
    );
}

#[test]
fn fresh_container_cache_hit_restores_store_objects_profile_and_gc_root_without_evaluating() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&profile_target).expect("profile target should be removable");
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");
    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");
    assert!(
        fs::symlink_metadata(&profile_root).is_ok(),
        "simulated fresh container should retain the project-mounted profile root symlink"
    );

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "fresh container cache hit should restore the cached environment",
    );
    assert!(
        second.stderr.is_empty(),
        "fresh container restoration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix.calls().is_empty(),
        "fresh container cache hit must not invoke nix print-dev-env; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.nix_store.calls(),
        vec![
            vec!["--realise".to_owned(), closure_path.display().to_string()],
            string_args(&["--import"]),
            vec![
                "--add-root".to_owned(),
                profile_root.display().to_string(),
                "--realise".to_owned(),
                profile_target.display().to_string(),
            ],
        ],
        "fresh container cache hit must realize missing closure paths, import the profile target, and re-register the GC root"
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "fresh container cache hit must start moat-server with the cached devshell environment"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "fresh container cache hit must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "fresh container cache hit must run devshell shellHook exactly once"
    );
    assert!(
        profile_target.is_dir() && closure_path.is_dir(),
        "restoration must recreate the profile target and closure store paths"
    );
    assert_eq!(
        fs::read_link(&profile_root).expect("profile GC root should remain a symlink"),
        profile_target,
        "restoration must register the profile GC root at the cached profile target"
    );
}

#[test]
fn compatible_cache_from_another_nix_moat_version_is_reused() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut reordered_metadata = String::new();
    for line in metadata.lines().rev() {
        reordered_metadata.push_str(line);
        reordered_metadata.push('\n');
    }
    fs::write(&metadata_path, reordered_metadata).expect("reordered metadata should be writable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "compatible cache metadata from another nix-moat version should be reused",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "compatible cache reuse must not invoke nix or nix-store; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "compatible cache reuse must still run devshell shellHook exactly once"
    );
}

#[test]
fn missing_or_corrupted_profile_gc_root_is_restored_without_evaluating_devshell() {
    for corrupt in [false, true] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let profile_root = workspace.project.join(".nix-moat/profile");
        fs::remove_file(&profile_root).expect("profile GC root should be removable");
        if corrupt {
            std::os::unix::fs::symlink(workspace.root().join("wrong-target"), &profile_root)
                .expect("corrupt profile GC root should be creatable");
        }

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");

        assert_success(
            &second,
            &format!("profile GC root restoration (corrupt={corrupt}) should succeed"),
        );
        assert!(
            second.stderr.is_empty(),
            "profile GC root restoration (corrupt={corrupt}) must not log errors; actual: {:?}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            workspace.nix.calls().is_empty(),
            "profile GC root restoration (corrupt={corrupt}) must not invoke nix print-dev-env; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert_eq!(
            workspace.nix_store.calls(),
            vec![vec![
                "--add-root".to_owned(),
                profile_root.display().to_string(),
                "--realise".to_owned(),
                profile_target.display().to_string(),
            ]],
            "profile GC root restoration (corrupt={corrupt}) must only register the GC root"
        );
        assert_eq!(
            fs::read_link(&profile_root).expect("profile GC root should remain a symlink"),
            profile_target,
            "restoration must point the profile GC root at the profile target"
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "profile GC root restoration (corrupt={corrupt}) must run devshell shellHook exactly once"
        );
    }
}

#[test]
fn unavailable_store_paths_are_restored_from_cache_on_cache_hit() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");

    for (missing, removed, expected_store_calls) in [
        (
            "profile target",
            &profile_target,
            vec![
                string_args(&["--import"]),
                vec![
                    "--add-root".to_owned(),
                    profile_root.display().to_string(),
                    "--realise".to_owned(),
                    profile_target.display().to_string(),
                ],
            ],
        ),
        (
            "closure path",
            &closure_path,
            vec![
                vec!["--realise".to_owned(), closure_path.display().to_string()],
                vec![
                    "--add-root".to_owned(),
                    profile_root.display().to_string(),
                    "--realise".to_owned(),
                    profile_target.display().to_string(),
                ],
            ],
        ),
    ] {
        fs::remove_dir_all(removed)
            .unwrap_or_else(|error| panic!("{missing} should be removable: {error}"));

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");

        assert_success(
            &second,
            &format!("unavailable {missing} should be restored from the cache"),
        );
        assert!(
            second.stderr.is_empty(),
            "unavailable {missing} restoration must not log errors; actual: {:?}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            workspace.nix.calls().is_empty(),
            "unavailable {missing} must not invoke nix print-dev-env; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert_eq!(
            workspace.nix_store.calls(),
            expected_store_calls,
            "unavailable {missing} must restore only the missing cache objects"
        );
        assert!(
            removed.is_dir(),
            "unavailable {missing} must be restored in the container store"
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "unavailable {missing}: restored cache must start moat-server"
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "unavailable {missing}: restored cache must run devshell shellHook exactly once"
        );
        workspace.clear_logs();
    }
}

#[test]
fn failed_realization_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_STORE_FAIL_REALISE", "1")
        .run("moat-launcher should run");

    assert_success(
        &second,
        "failed realization should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed realization must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
}

#[test]
fn failed_profile_import_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&profile_target).expect("profile target should be removable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_STORE_FAIL_IMPORT", "1")
        .run("moat-launcher should run");

    assert_success(
        &second,
        "failed profile import should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed profile import must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
}

#[test]
fn failed_gc_root_restoration_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");
    let moat_dir = workspace.project.join(".nix-moat");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_STORE_FAIL_ADD_ROOT_ONCE", "1")
        .run("moat-launcher should run");

    assert_success(
        &second,
        "failed GC-root restoration should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed GC-root restoration must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
    assert_eq!(
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should be a symlink"),
        profile_target,
        "fallback regeneration must register the profile GC root"
    );
}

#[test]
fn failed_restoration_and_regeneration_reports_error_and_does_not_start_server() {
    enum Failure {
        Realization,
        Import,
        GcRoot,
    }

    for (label, failure) in [
        ("realization", Failure::Realization),
        ("import", Failure::Import),
        ("GC root", Failure::GcRoot),
    ] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let command = workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        );
        let command = match failure {
            Failure::Realization => {
                fs::remove_dir_all(&closure_path).expect("closure path should be removable");
                command
                    .env("FAKE_NIX_STORE_FAIL_REALISE", "1")
                    .env("FAKE_NIX_FAIL", "1")
            }
            Failure::Import => {
                fs::remove_dir_all(&profile_target).expect("profile target should be removable");
                command
                    .env("FAKE_NIX_STORE_FAIL_IMPORT", "1")
                    .env("FAKE_NIX_FAIL", "1")
            }
            Failure::GcRoot => {
                fs::remove_dir_all(&closure_path).expect("closure path should be removable");
                command.env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1")
            }
        };

        let second = command.run("moat-launcher should run");
        assert_failure(
            &second,
            &format!("failed {label} restoration and regeneration must fail startup"),
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        match failure {
            Failure::Realization | Failure::Import => {
                assert_eq!(
                    stderr,
                    concat!(
                        "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
                        "fake nix failure\n",
                        "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
                    ),
                    "failed {label} restoration and regeneration must report the failed regeneration, tool status, raw stderr, and hint"
                );
            }
            Failure::GcRoot => {
                let profile_root = workspace.project.join(".nix-moat/profile");
                let expected = format!(
                    "moat-launcher: cannot register moat devshell GC root '{}': 'nix-store' exited with status 1\nfake nix-store add-root failure\n",
                    profile_root.display()
                );
                assert_eq!(
                    stderr, expected,
                    "failed {label} restoration and regeneration must report the failed GC-root registration, tool status, and raw stderr"
                );
            }
        }
        assert!(
            workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
            "failed {label} restoration and regeneration must not run devshell shellHook or start moat-server"
        );
    }
}

#[test]
fn deleting_cache_while_server_runs_does_not_disturb_it_and_next_start_regenerates() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let ready_file = workspace.root().join("server-ready");
    let release_file = workspace.root().join("server-release");
    let mut command = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_SERVER_WAIT_FOR_RELEASE", "1")
        .env("FAKE_SERVER_READY_FILE", &ready_file)
        .env("FAKE_SERVER_RELEASE_FILE", &release_file)
        .build();
    let mut child = RunningChild::spawn(&mut command, "moat-launcher should spawn");
    let ready = wait_until_default(
        POLL_INTERVAL,
        &format!(
            "input: fake moat-server readiness; expected: {ready_file:?} to contain \"server-ready\\n\" within 30s"
        ),
        || {
            if let Ok(contents) = fs::read_to_string(&ready_file)
                && contents == "server-ready\n"
            {
                return Ok(Some(contents));
            }
            match child.try_wait() {
                Ok(Some(_)) => Ok(None),
                Ok(None) => Err(format!(
                    "ready file {ready_file:?} contains {:?}",
                    fs::read_to_string(&ready_file).ok()
                )),
                Err(error) => panic!(
                    "input: fake moat-server readiness wait; expected readable process status; actual error: {error}"
                ),
            }
        },
    );
    let Some(ready) = ready else {
        let output = child.wait("fake moat-server should signal readiness before exiting");
        panic!(
            "fake moat-server exited before signaling readiness; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    assert_eq!(
        ready, "server-ready\n",
        "fake moat-server should signal readiness before the cache is deleted"
    );

    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("running server cache should be removable");
    fs::write(&release_file, "release\n").expect("running server should be releasable");
    let output = child.wait("launcher should finish");
    assert!(
        output.status.success(),
        "deleting cache while moat-server runs must not disturb it; status: {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout,
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "running moat-server must still complete with its cached devshell environment"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "running server start must still have run devshell shellHook exactly once"
    );

    workspace.clear_logs();
    let next = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &next,
        "next start after cache deletion should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "next start after deleting the cache must invoke nix print-dev-env once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        moat_dir.join("metadata").is_file() && moat_dir.join("env.sh").is_file(),
        "next start must publish a complete cache after deletion"
    );
}
