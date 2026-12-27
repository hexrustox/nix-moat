//! Cache metadata compatibility and corruption regeneration behavior.

use std::fs;

use crate::harness::{MOAT_DEV_SHELL_FINGERPRINT, Workspace, assert_mode, assert_success};

#[test]
fn metadata_truncated_at_line_boundary_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut truncated_metadata = String::new();
    for line in metadata.lines().take(3) {
        truncated_metadata.push_str(line);
        truncated_metadata.push('\n');
    }
    fs::write(&metadata_path, truncated_metadata).expect("truncated metadata should be writable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "metadata truncated at a line boundary should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "truncated metadata must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let restored = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    assert!(
        restored.contains("env-script-sha256=")
            && restored.contains("closure-paths-sha256=")
            && restored.contains("profile-export-sha256="),
        "regeneration must restore all cache integrity fields; actual: {restored:?}"
    );
}

#[test]
fn incompatible_cache_format_version_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("format-version=3", "format-version=999"),
    )
    .expect("metadata should be writable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "incompatible cache format version should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "incompatible format version must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains("format-version=3") && !regenerated.contains("format-version=999"),
        "regenerated metadata must record the current format version; actual: {regenerated:?}"
    );
}

#[test]
fn previous_cache_format_version_two_is_treated_as_incompatible_and_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("format-version=3", "format-version=2"),
    )
    .expect("metadata should be writable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "previous cache format version two should be regenerated",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "previous format version must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains("format-version=3") && !regenerated.contains("format-version=2"),
        "regenerated metadata must record the current format version; actual: {regenerated:?}"
    );
}

#[test]
fn old_fingerprint_metadata_key_is_treated_as_incompatible_and_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("moat-devshell-fingerprint=", "watch-files-fingerprint="),
    )
    .expect("metadata should be writable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "old fingerprint metadata key should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "old fingerprint metadata key must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains(&format!(
            "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
        )) && !regenerated.contains("watch-files-fingerprint="),
        "regenerated metadata must use the renamed fingerprint key; actual: {regenerated:?}"
    );
}

#[test]
fn missing_cache_files_regenerate_cache() {
    for entry in ["env.sh", "closure-paths", "profile.export", "metadata"] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let entry_path = workspace.project.join(".nix-moat").join(entry);
        assert!(
            fs::symlink_metadata(&entry_path).is_ok(),
            "generated cache should contain {entry}"
        );
        fs::remove_file(&entry_path)
            .unwrap_or_else(|error| panic!("cache entry {entry} should be removable: {error}"));

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");

        assert_success(
            &second,
            &format!("missing {entry} should regenerate the cache"),
        );
        assert_eq!(
            workspace.print_dev_env_calls().len(),
            1,
            "missing {entry} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert!(
            fs::symlink_metadata(&entry_path).is_ok(),
            "regeneration must restore missing cache entry {entry}"
        );
    }
}

#[test]
fn manually_deleted_cache_directory_is_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("cache directory should be removable");

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");

    assert_success(
        &second,
        "deleted cache directory should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "deleted cache directory must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert!(
        moat_dir.join("metadata").is_file() && moat_dir.join("env.sh").is_file(),
        "regeneration after deleting .nix-moat must publish a complete cache"
    );
    assert_mode(&moat_dir, 0o700, "regenerated .nix-moat must be private");
}

#[test]
fn truncated_or_corrupt_cache_files_regenerate_cache() {
    let mutations: [(&str, &str, &[u8]); 5] = [
        ("truncated env.sh", "env.sh", b"unset shellHook\n"),
        (
            "corrupt closure paths",
            "closure-paths",
            b"not-a-store-path\n",
        ),
        ("truncated profile export", "profile.export", b"FAKE"),
        ("corrupt metadata", "metadata", b"garbage\n"),
        ("empty metadata", "metadata", b""),
    ];

    for (label, entry, contents) in mutations {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        fs::write(workspace.project.join(".nix-moat").join(entry), contents)
            .unwrap_or_else(|error| panic!("{label}: cache entry should be writable: {error}"));

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");

        assert_success(&second, &format!("{label} should regenerate the cache"));
        assert_eq!(
            workspace.print_dev_env_calls().len(),
            1,
            "{label} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "{label}: regenerated cache must run devshell shellHook exactly once"
        );
    }
}
