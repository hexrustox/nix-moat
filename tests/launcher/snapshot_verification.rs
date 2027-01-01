//! Evaluation snapshot construction and moat devshell fingerprint verification behavior.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

use crate::common::expected_moat_dev_shell_fingerprint;
use crate::harness::{Workspace, assert_failure, assert_success};

#[test]
fn snapshot_fingerprint_mismatch_fails_closed_without_starting_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "live-lock")
        .expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("live-lock"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .env(
            "FAKE_NIX_SNAPSHOT_HOOK",
            "printf 'snapshot-lock' > flake.lock",
        )
        .run("moat-launcher should run");

    assert_failure(&output, "snapshot fingerprint mismatch must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the fingerprint mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "generation must create one evaluation snapshot before failing; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
    assert!(
        fs::read_to_string(workspace.project.join("flake.lock"))
            .ok()
            .as_deref()
            == Some("live-lock"),
        "launcher must leave the live project root unchanged on mismatch"
    );
    let moat_dir = workspace.project.join(".nix-moat");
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
        "mismatch must discard the unpublished cache candidate; actual entries: {entries:?}"
    );
}

#[test]
fn snapshot_fingerprint_mismatch_preserves_published_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let first_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-1"))]);
    let first = workspace
        .launcher_with_watch_files_and_store_paths(
            &first_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();
    let moat_dir = workspace.project.join(".nix-moat");
    let published_files = ["metadata", "env.sh", "closure-paths", "profile.export"];
    let before: Vec<Vec<u8>> = published_files
        .iter()
        .map(|file| fs::read(moat_dir.join(file)).expect("published cache file should be readable"))
        .collect();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("watch file should be writable");
    let second_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-2"))]);
    let second = workspace
        .launcher_with_watch_files_and_store_paths(
            &second_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "printf 'version-3' > flake.lock")
        .run("moat-launcher should run");

    assert_failure(
        &second,
        "mismatched snapshot must fail even when the live project root matches the authoritative fingerprint",
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the fingerprint mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
    for (file, expected) in published_files.iter().zip(&before) {
        let actual =
            fs::read(moat_dir.join(file)).expect("published cache file should be readable");
        assert_eq!(
            actual, *expected,
            "mismatch must preserve published cache file {file}; expected: {expected:?}, actual: {actual:?}"
        );
    }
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
        vec![
            ".gitignore".to_owned(),
            "closure-paths".to_owned(),
            "command-wrapper-binaries".to_owned(),
            "env.sh".to_owned(),
            "launcher-config.json".to_owned(),
            "metadata".to_owned(),
            "profile".to_owned(),
            "profile.export".to_owned(),
        ],
        "mismatch must discard only the unpublished candidate; actual entries: {entries:?}"
    );
}

#[test]
fn snapshot_fingerprint_verification_is_watch_file_only_and_name_changes_reuse_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let first_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-1"))]);
    let first = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "moat",
            &first_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "first watched start should publish the cache");
    workspace.clear_logs();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("updated watch file should be writable");
    let second_fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-2"))]);
    let second = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &second_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &second,
        "snapshot verification must accept a changed moat devshell name when watch files match",
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "changed watch file with a new name must evaluate the selected devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.ends_with("#my-moat"),
        "verified snapshot must evaluate the newly selected #my-moat output; actual: {installable:?}"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    let metadata = fs::read_to_string(moat_dir.join("metadata"))
        .expect("published metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={second_fingerprint}")),
        "published metadata must record the watch-file fingerprint; actual: {metadata:?}"
    );
    workspace.clear_logs();
    let published_files = ["metadata", "env.sh", "closure-paths", "profile.export"];
    let before: Vec<Vec<u8>> = published_files
        .iter()
        .map(|file| fs::read(moat_dir.join(file)).expect("published cache file should be readable"))
        .collect();

    let third = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "moat",
            &second_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &third,
        "changing only the moat devshell name back must reuse the valid cache",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "name-only change must restore the cache without invoking nix or nix-store; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    for (file, expected) in published_files.iter().zip(&before) {
        let actual =
            fs::read(moat_dir.join(file)).expect("published cache file should remain readable");
        assert_eq!(
            actual, *expected,
            "name-only change must preserve published cache file {file}"
        );
    }
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "name-only cache hit must start moat-server"
    );
}

#[test]
fn cache_hit_restores_without_snapshot_or_fingerprint_verification() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("version-1"))]);
    let first = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();
    fs::remove_dir_all(&workspace.snapshot_root).expect("snapshots should be removable");

    fs::write(workspace.project.join("flake.lock"), "changed-after-prime")
        .expect("watch file should be writable");
    let second = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "cache hit should restore without re-verifying changed watch files",
    );
    assert!(
        second.stderr.is_empty(),
        "cache hit must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix.calls().is_empty(),
        "cache hit must not create a snapshot or evaluate nix; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        !workspace.snapshot_root.exists(),
        "cache hit must not create an evaluation snapshot"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "cache hit must start moat-server"
    );
}

#[test]
fn snapshot_matching_watch_files_is_evaluated_and_published_with_verified_fingerprint() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", Some("locked"))]);
    let command = workspace.launcher_with_watch_files_and_store_paths(
        &fingerprint,
        &["flake.lock"],
        &profile_target,
        &closure_path,
    );

    let output = command.run("moat-launcher should run");

    assert_success(&output, "matching snapshot should generate the cache");
    assert!(
        output.stderr.is_empty(),
        "matching snapshot generation must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "generation must create one immutable evaluation snapshot; actual calls: {:?}",
        workspace.nix.calls()
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "matching snapshot must be evaluated once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let installable = print_calls[0].get(3).unwrap_or_else(|| {
        panic!(
            "print-dev-env must pass an installable after `--profile <path>`; actual: {:?}",
            print_calls[0]
        )
    });
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "matching snapshot must be evaluated through its immutable store path; actual: {installable:?}"
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}"))
            && metadata.contains("format-version=3"),
        "published cache must record the verified fingerprint and current format; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "matching snapshot must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "matching snapshot must run devshell shellHook exactly once"
    );
}

#[test]
fn missing_or_stale_lock_file_fails_closed_without_updating_snapshot_or_project_root() {
    for (label, initial_lock) in [("missing", None), ("stale", Some("stale-lock"))] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        if let Some(contents) = initial_lock {
            fs::write(workspace.project.join("flake.lock"), contents)
                .expect("stale lock file should be writable");
        }
        let fingerprint = expected_moat_dev_shell_fingerprint(&[("flake.lock", initial_lock)]);

        let output = workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["flake.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_LOCK_FAIL", "1")
            .run("moat-launcher should run");

        assert_failure(
            &output,
            &format!("{label} lock file must fail generation closed"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(
                "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n"
            ) && stderr.contains("lock file"),
            "{label} lock failure must report the create-snapshot summary, tool status, and lock problem; actual: {stderr:?}"
        );
        assert!(
            workspace.print_dev_env_calls().is_empty(),
            "{label} lock failure must not evaluate the dev environment; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert!(
            workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
            "{label} lock failure must not run devshell shellHook or start moat-server"
        );
        let live_lock = fs::read_to_string(workspace.project.join("flake.lock")).ok();
        assert_eq!(
            live_lock.as_deref(),
            initial_lock,
            "{label} lock failure must not create or update the live lock file; expected: {initial_lock:?}, actual: {live_lock:?}"
        );
        let snapshot_entries: Vec<_> = fs::read_dir(&workspace.snapshot_root)
            .expect("snapshot directory should be readable")
            .collect();
        assert!(
            snapshot_entries.is_empty(),
            "{label} lock failure must not create or update an immutable snapshot"
        );
        assert!(
            !workspace.project.join(".nix-moat/metadata").exists(),
            "{label} lock failure must not publish cache metadata"
        );
    }
}

#[test]
fn ignored_watch_file_omitted_from_flake_source_is_copied_into_snapshot() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join(".gitignore"), "ignored.lock\n")
        .expect(".gitignore should be writable");
    fs::write(workspace.project.join("ignored.lock"), "ignored-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("ignored.lock", Some("ignored-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["ignored.lock"],
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -f ignored.lock")
        .run("moat-launcher should run");

    assert_success(
        &output,
        "ignored watch file omitted from the flake source should be copied into the snapshot",
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("ignored-content".to_owned()),
        "evaluation snapshot must contain the live ignored watch file contents"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "matching snapshot must be evaluated exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "matching snapshot must start moat-server"
    );
}

#[test]
fn snapshot_watch_file_contents_are_fingerprinted_instead_of_project_root_contents() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "live-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("ignored.lock", Some("live-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["ignored.lock"],
            &profile_target,
            &closure_path,
        )
        .env(
            "FAKE_NIX_SNAPSHOT_HOOK",
            "printf 'snapshot-content' > ignored.lock",
        )
        .run("moat-launcher should run");

    assert_failure(
        &output,
        "snapshot watch file contents differing from the live worktree must be rejected",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the snapshot fingerprint mismatch; actual: {stderr:?}"
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("snapshot-content".to_owned()),
        "snapshot fingerprinting must use the snapshot's copy without overwriting it from the project root"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn changed_ignored_watch_file_is_rejected_after_copying_into_snapshot() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "changed-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("ignored.lock", Some("original-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["ignored.lock"],
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -f ignored.lock")
        .run("moat-launcher should run");

    assert_failure(
        &output,
        "copied ignored watch file differing from the authoritative fingerprint must be rejected",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the snapshot fingerprint mismatch; actual: {stderr:?}"
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("changed-content".to_owned()),
        "copying an omitted watch file must place the live contents in the snapshot"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn missing_watch_file_remains_absent_in_snapshot_and_fingerprints_as_missing() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let fingerprint = expected_moat_dev_shell_fingerprint(&[("missing.lock", None)]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["missing.lock"],
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "printf 'stale' > missing.lock")
        .run("moat-launcher should run");

    assert_success(
        &output,
        "missing watch file must fingerprint as missing even when the flake source contains a stale copy",
    );
    assert!(
        fs::symlink_metadata(workspace.snapshot_root.join("snapshot-1/missing.lock")).is_err(),
        "missing watch file must remain absent in the evaluation snapshot"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "missing watch file matching the authoritative fingerprint must be evaluated once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "missing watch file matching the authoritative fingerprint must start moat-server"
    );
}

#[test]
fn nested_ignored_watch_file_is_copied_with_missing_parent_directories() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::create_dir_all(workspace.project.join("nested"))
        .expect("nested directory should be creatable");
    fs::write(
        workspace.project.join("nested/ignored.lock"),
        "nested-content",
    )
    .expect("nested ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("nested/ignored.lock", Some("nested-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["nested/ignored.lock"],
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -rf nested")
        .run("moat-launcher should run");

    assert_success(
        &output,
        "nested ignored watch file omitted with its parent directory should be copied into the snapshot",
    );
    assert_eq!(
        fs::read_to_string(
            workspace
                .snapshot_root
                .join("snapshot-1/nested/ignored.lock")
        )
        .ok(),
        Some("nested-content".to_owned()),
        "copying an omitted nested watch file must create missing parent directories in the snapshot"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "nested watch file matching the authoritative fingerprint must be evaluated once; actual calls: {:?}",
        workspace.nix.calls()
    );
}

#[test]
fn read_only_flake_source_is_copied_and_reimported_with_ignored_watch_file() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "ignored-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("ignored.lock", Some("ignored-content"))]);

    let output = workspace
        .launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["ignored.lock"],
            &profile_target,
            &closure_path,
        )
        .env(
            "FAKE_NIX_SNAPSHOT_HOOK",
            "rm -f ignored.lock && chmod 555 .",
        )
        .run("moat-launcher should run");

    let snapshot = workspace.snapshot_root.join("snapshot-1");
    let _ = fs::set_permissions(&snapshot, Permissions::from_mode(0o755));
    assert_success(
        &output,
        "read-only flake source should be copied and reimported with omitted watch files",
    );
    let imported = workspace.snapshot_root.join("store-1");
    assert_eq!(
        fs::read_to_string(imported.join("ignored.lock")).ok(),
        Some("ignored-content".to_owned()),
        "reimported evaluation snapshot must contain the ignored watch file contents"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "reimported evaluation snapshot must be evaluated exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "reimported snapshot must be evaluated through its immutable store path; actual: {installable:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "reimported evaluation snapshot must start moat-server"
    );
}
