//! Root-flake selector spellings accepted by `moat-launcher`.

use std::fs;

use crate::common::expected_moat_dev_shell_fingerprint;
use crate::harness::{FLAKE_NIX_CONTENT, WATCH_FILES, Workspace, assert_failure, assert_success};

#[test]
fn root_selector_spellings_canonicalize_the_print_dev_env_installable() {
    for (configured, canonical) in [
        ("./", "default"),
        ("./#default", "default"),
        ("./#moat", "moat"),
        ("./#my-moat", "my-moat"),
    ] {
        let workspace = Workspace::new();
        let fingerprint = expected_moat_dev_shell_fingerprint(
            canonical,
            &[("flake.nix", Some(FLAKE_NIX_CONTENT))],
        );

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
fn equivalent_root_selector_spellings_reuse_cache_and_changed_target_regenerates() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let moat_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    let first = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(&moat_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(&first, "initial bare-name start should generate the cache");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./#moat",
            Some(&moat_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &second,
        "equivalent root selector spelling with canonical fingerprint must reuse the cache",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "equivalent root selector spelling must restore the cache without invoking nix or nix-store; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "equivalent root selector cache hit must start moat-server"
    );
    workspace.clear_logs();

    let default_fingerprint =
        expected_moat_dev_shell_fingerprint("default", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    let third = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./",
            Some(&default_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &third,
        "changing the root selector target must miss the cache and regenerate",
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "changed root selector target must evaluate the devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    let expected_installable = format!(
        "{}#default",
        workspace.snapshot_root.join("snapshot-2").display()
    );
    assert_eq!(
        print_calls[0].get(3),
        Some(&expected_installable),
        "regenerated cache must evaluate the canonical default selector installable"
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={default_fingerprint}"))
            && !metadata.contains(&format!("moat-devshell-fingerprint={moat_fingerprint}")),
        "regenerated metadata must record the default-selector fingerprint; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "regenerated default-selector cache must start moat-server"
    );
}

#[test]
fn invalid_root_selector_fails_before_tooling_or_cache_actions() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher_without_config()
        .env(
            "NIX_MOAT_LAUNCHER_CONFIG",
            r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"./#"}"#,
        )
        .run("moat-launcher should run");

    assert_failure(&output, "empty root selector name must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NIX_MOAT_LAUNCHER_CONFIG")
            && stderr.contains("moatDevShellName")
            && stderr.contains("project-root-relative selector")
            && stderr.contains("'./'")
            && stderr.contains("'#<name>'"),
        "invalid selector error must name the environment variable, moatDevShellName, and accepted selector forms; actual: {stderr:?}"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "invalid selector must fail before invoking tools or starting moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat").exists(),
        "invalid selector must fail before touching the moat devshell cache"
    );
}
