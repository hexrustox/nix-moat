//! Moat devshell cache invalidation by watch files, moat devshell fingerprints, and moat devshell names.

use std::fs;

use crate::common::expected_moat_dev_shell_fingerprint;
use crate::harness::{MOAT_DEV_SHELL_FINGERPRINT, Workspace, assert_success};

#[test]
fn empty_watch_files_always_regenerates_cache_without_fingerprint_metadata() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let primed = fs::read_to_string(&metadata_path).expect("primed metadata should be readable");
    assert!(
        primed.contains(&format!(
            "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
        )),
        "primed cache should have a normal fingerprint before the empty-watchFiles run; actual: {primed:?}"
    );

    let first = workspace
        .launcher_with_optional_fingerprint_and_store_paths(
            None,
            &[],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &first,
        "empty watchFiles must regenerate instead of restoring the primed cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "empty watchFiles must skip cache lookup and evaluate the devshell; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    let first_metadata =
        fs::read_to_string(&metadata_path).expect("published metadata should be readable");
    assert!(
        first_metadata.contains("format-version=3")
            && first_metadata.contains(&format!("profile-target={}", profile_target.display()))
            && !first_metadata.contains("moat-devshell-fingerprint="),
        "empty watchFiles metadata must omit the moat devshell fingerprint line; actual: {first_metadata:?}"
    );

    workspace.clear_logs();
    let second = workspace
        .launcher_with_optional_fingerprint_and_store_paths(
            None,
            &[],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &second,
        "empty watchFiles must regenerate again even after publishing a cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "empty watchFiles must never restore the previously published cache; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    let second_metadata =
        fs::read_to_string(&metadata_path).expect("republished metadata should be readable");
    assert!(
        second_metadata.contains("format-version=3")
            && !second_metadata.contains("moat-devshell-fingerprint="),
        "republished empty-watchFiles metadata must still omit the fingerprint line; actual: {second_metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "each empty-watchFiles regeneration must still run devshell shellHook exactly once"
    );
}

#[test]
fn empty_watch_files_with_configured_name_always_regenerate_without_fingerprint() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    for attempt in ["first", "second"] {
        let output = workspace
            .launcher_with_optional_fingerprint_and_name_and_store_paths(
                "my-moat",
                None,
                &[],
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");
        assert_success(
            &output,
            &format!(
                "{attempt} empty-watchFiles start with a configured moat devshell name must regenerate"
            ),
        );
        let print_calls = workspace.print_dev_env_calls();
        assert_eq!(
            print_calls.len(),
            1,
            "{attempt} empty-watchFiles start must evaluate the selected devshell once; actual calls: {:?}",
            workspace.nix.calls()
        );
        let installable = print_calls[0]
            .get(3)
            .expect("print-dev-env must pass an installable");
        assert!(
            installable.ends_with("#my-moat"),
            "{attempt} empty-watchFiles start must evaluate #my-moat; actual: {installable:?}"
        );
        let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
            .expect("cache metadata should be readable");
        assert!(
            metadata.contains("format-version=3")
                && !metadata.contains("moat-devshell-fingerprint="),
            "{attempt} empty-watchFiles metadata must omit the fingerprint regardless of name; actual: {metadata:?}"
        );
        workspace.clear_logs();
    }
}

#[test]
fn changed_moat_dev_shell_fingerprint_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-1"))]);
    let first = workspace
        .launcher_with_watch_files_and_store_paths(
            &original_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("watch file should be writable");
    let changed_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    let second = workspace
        .launcher_with_watch_files_and_store_paths(
            &changed_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(&second, "changed fingerprint should regenerate the cache");
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "changed fingerprint must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={changed_fingerprint}"))
            && !metadata.contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "regenerated metadata must record the new moat devshell fingerprint; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "regenerated cache start must still run devshell shellHook exactly once"
    );
}

#[test]
fn changing_only_moat_devshell_name_misses_cache_and_regenerates_selected_output() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let renamed_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    assert_ne!(
        original_fingerprint, renamed_fingerprint,
        "changing only the moat devshell name must change the fingerprint"
    );

    let first = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "moat",
            &original_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &first,
        "first name-selected start should generate the cache",
    );
    let first_prints = workspace.print_dev_env_calls();
    assert_eq!(
        first_prints.len(),
        1,
        "first start must evaluate the selected moat devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let first_installable = first_prints[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        first_installable.ends_with("#moat"),
        "first start must evaluate the configured #moat output; actual: {first_installable:?}"
    );
    let first_metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        first_metadata.contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "first cache metadata must record the original-name fingerprint; actual: {first_metadata:?}"
    );
    workspace.clear_logs();

    let second = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &renamed_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &second,
        "changing only the moat devshell name should miss the cache and regenerate",
    );
    let second_prints = workspace.print_dev_env_calls();
    assert_eq!(
        second_prints.len(),
        1,
        "name-changed cache miss must evaluate the selected moat devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let second_installable = second_prints[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        second_installable.ends_with("#my-moat"),
        "regenerated cache must evaluate the newly selected #my-moat output; actual: {second_installable:?}"
    );
    let second_metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        second_metadata.contains(&format!("moat-devshell-fingerprint={renamed_fingerprint}"))
            && !second_metadata
                .contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "regenerated metadata must record only the renamed fingerprint; actual: {second_metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "regenerated named cache must start moat-server"
    );
}

#[test]
fn unchanged_moat_devshell_name_and_watch_files_reuse_cache_entry() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    let first = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &first,
        "first configured moat devshell name start should generate the cache",
    );
    workspace.clear_logs();

    let second = workspace
        .launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "keeping the name and watch files unchanged should reuse the valid cache entry",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "unchanged name and watch files must restore the cache without evaluating the devshell; nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "cache hit for the unchanged name must start moat-server"
    );
}
