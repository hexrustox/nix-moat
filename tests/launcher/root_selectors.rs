//! Root-flake selector spellings accepted by `moat-launcher`.

use std::fs;

use crate::common::{
    ROOT_SELECTOR_CANONICALIZATION_CASES, assert_selector_error_describes_accepted_forms,
    expected_moat_dev_shell_fingerprint,
};
use crate::harness::{FLAKE_NIX_CONTENT, WATCH_FILES, Workspace, assert_failure, assert_success};

#[test]
fn root_selector_spellings_canonicalize_the_print_dev_env_installable() {
    for &(configured, canonical) in ROOT_SELECTOR_CANONICALIZATION_CASES {
        let workspace = Workspace::new();
        let fingerprint =
            expected_moat_dev_shell_fingerprint(&[("flake.nix", Some(FLAKE_NIX_CONTENT))]);

        let output = workspace
            .launcher_with_optional_fingerprint_and_name(
                configured,
                Some(&fingerprint),
                WATCH_FILES,
            )
            .run("moat-launcher should run");

        assert_success(
            &output,
            &format!("root selector {configured:?} with canonical fingerprint must be accepted"),
        );
        let print_calls = workspace.print_dev_env_calls();
        assert_eq!(
            print_calls.len(),
            1,
            "root selector {configured:?} must invoke nix print-dev-env exactly once; actual calls: {print_calls:?}"
        );
        let snapshot = workspace.snapshot_root.join("snapshot-1");
        let expected_installable = format!("{}#{canonical}", snapshot.display());
        assert_eq!(
            print_calls[0].get(3),
            Some(&expected_installable),
            "root selector {configured:?} must pass exactly <snapshot>#<canonical> to nix print-dev-env"
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "root selector {configured:?} must start moat-server"
        );
    }
}

#[test]
fn equivalent_root_selector_spellings_and_changed_name_reuse_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let fingerprint =
        expected_moat_dev_shell_fingerprint(&[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    let first = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(&fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "initial bare-name start should generate the cache");
    workspace.clear_logs();

    for configured in ["./#moat", "./", "./#default"] {
        let output = workspace
            .launcher_with_optional_fingerprint_and_name_and_store_paths(
                configured,
                Some(&fingerprint),
                WATCH_FILES,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");
        assert_success(
            &output,
            &format!(
                "root selector {configured:?} with unchanged watch files must reuse the cache"
            ),
        );
        assert!(
            workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
            "root selector {configured:?} must restore the cache without invoking nix or nix-store; actual nix: {:?}, nix-store: {:?}",
            workspace.nix.calls(),
            workspace.nix_store.calls()
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "root selector {configured:?} cache hit must start moat-server"
        );
        workspace.clear_logs();
    }
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("published metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}")),
        "reused metadata must keep the watch-file fingerprint; actual: {metadata:?}"
    );
}

#[test]
fn invalid_root_selector_fails_before_tooling_or_cache_actions() {
    let workspace = Workspace::new();
    let expected_path = workspace.launcher_config_path();
    let output = workspace
        .launcher_with_raw_config(
            br#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"./#"}"#,
        )
        .run("moat-launcher should run");

    assert_failure(&output, "empty root selector name must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-launcher: invalid launcher configuration file '{}': ",
        expected_path.display()
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "invalid selector error must name the launcher configuration file; expected prefix {expected_prefix:?}; actual: {stderr:?}"
    );
    assert_selector_error_describes_accepted_forms(&stderr, "invalid selector error");
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "invalid selector must fail before invoking tools or starting moat-server"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        !moat_dir.join("metadata").exists() && !moat_dir.join("env.sh").exists(),
        "invalid selector must fail before touching the moat devshell cache"
    );
}
