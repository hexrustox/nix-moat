//! Nested-flake path selectors accepted by `moatDevShellName`.

use std::fs;
use std::path::Path;

use crate::common::expected_moat_dev_shell_fingerprint;
use crate::harness::{
    FLAKE_NIX_CONTENT, MOAT_DEV_SHELL_FINGERPRINT, WATCH_FILES, Workspace, assert_failure,
    assert_success,
};

fn create_nested_flake(project: &Path, relative_directory: &str) {
    let directory = project.join(relative_directory);
    fs::create_dir_all(&directory).unwrap_or_else(|error| {
        panic!("nested directory {relative_directory:?} should be creatable: {error}")
    });
    fs::write(directory.join("flake.nix"), "{}\n")
        .unwrap_or_else(|error| panic!("nested flake.nix should be writable: {error}"));
}

fn expected_installable(snapshot: &Path, canonical: &str) -> String {
    let relative = canonical
        .strip_prefix("./")
        .expect("nested canonical selector should begin with ./");
    let (path, name) = match relative.split_once('#') {
        Some((path, name)) => (path, Some(name)),
        None => (relative, None),
    };
    let mut installable = snapshot.join(path).display().to_string();
    if let Some(name) = name {
        installable.push('#');
        installable.push_str(name);
    }
    installable
}

#[test]
fn nested_selector_spellings_canonicalize_the_print_dev_env_installable() {
    for (configured, canonical) in [
        ("./sub", "./sub"),
        ("./sub#default", "./sub"),
        ("./sub/", "./sub"),
        ("./sub/.", "./sub"),
        ("./a/../sub", "./sub"),
        ("./sub#moat", "./sub#moat"),
        ("./a/../sub/#moat", "./sub#moat"),
        ("./spaced dir", "./spaced dir"),
        ("./spaced dir#moat", "./spaced dir#moat"),
    ] {
        let workspace = Workspace::new();
        let relative_directory = match canonical
            .strip_prefix("./")
            .expect("canonical nested selector starts with ./")
            .split_once('#')
        {
            Some((path, _)) => path,
            None => canonical
                .strip_prefix("./")
                .expect("nested selector starts with ./"),
        };
        create_nested_flake(&workspace.project, relative_directory);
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
            &format!("nested selector {configured:?} with canonical fingerprint must be accepted"),
        );
        let print_calls = workspace.print_dev_env_calls();
        assert_eq!(
            print_calls.len(),
            1,
            "nested selector {configured:?} must invoke nix print-dev-env exactly once; actual calls: {print_calls:?}"
        );
        let snapshot = workspace.snapshot_root.join("snapshot-1");
        let expected = expected_installable(&snapshot, canonical);
        assert_eq!(
            print_calls[0].get(3),
            Some(&expected),
            "nested selector {configured:?} must pass exactly {expected:?} to nix print-dev-env"
        );
        let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
            .expect("published metadata should be readable");
        assert!(
            metadata.contains("format-version=3")
                && metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}")),
            "nested selector {configured:?} must keep format version 3 and record canonical fingerprint; actual: {metadata:?}"
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "nested selector {configured:?} must start moat-server"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end cache workflow checks reuse, named target change, and path change"
)]
fn equivalent_nested_selector_spellings_reuse_cache_and_changed_target_regenerates() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    create_nested_flake(&workspace.project, "sub");
    create_nested_flake(&workspace.project, "other");
    let default_fingerprint =
        expected_moat_dev_shell_fingerprint("./sub", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    let named_fingerprint = expected_moat_dev_shell_fingerprint(
        "./sub#moat",
        &[("flake.nix", Some(FLAKE_NIX_CONTENT))],
    );
    let other_fingerprint =
        expected_moat_dev_shell_fingerprint("./other", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);

    let first = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./sub",
            Some(&default_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &first,
        "initial nested default start should generate the cache",
    );
    let first_print = workspace.print_dev_env_calls();
    assert_eq!(
        first_print.len(),
        1,
        "initial nested default start must evaluate once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        first_print[0].get(3),
        Some(&expected_installable(
            &workspace.snapshot_root.join("snapshot-1"),
            "./sub"
        )),
        "initial nested default start must evaluate the snapshot's ./sub default devshell"
    );
    workspace.clear_logs();

    for configured in ["./sub#default", "./sub/", "./sub/.", "./a/../sub"] {
        let output = workspace
            .launcher_with_optional_fingerprint_and_name_and_store_paths(
                configured,
                Some(&default_fingerprint),
                WATCH_FILES,
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");
        assert_success(
            &output,
            &format!("equivalent nested spelling {configured:?} must reuse the cache"),
        );
        assert!(
            workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
            "equivalent nested spelling {configured:?} must restore the cache without invoking nix or nix-store; actual nix: {:?}, nix-store: {:?}",
            workspace.nix.calls(),
            workspace.nix_store.calls()
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "equivalent nested spelling {configured:?} cache hit must start moat-server"
        );
        workspace.clear_logs();
    }

    let named = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./sub#moat",
            Some(&named_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &named,
        "changing the nested devshell name must miss the cache and regenerate",
    );
    let named_prints = workspace.print_dev_env_calls();
    assert_eq!(
        named_prints.len(),
        1,
        "changed nested name must evaluate the devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        named_prints[0].get(3),
        Some(&expected_installable(
            &workspace.snapshot_root.join("snapshot-2"),
            "./sub#moat"
        )),
        "changed nested name must evaluate <snapshot>/sub#moat"
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={named_fingerprint}"))
            && !metadata.contains(&format!("moat-devshell-fingerprint={default_fingerprint}")),
        "regenerated metadata must record the named selector fingerprint; actual: {metadata:?}"
    );
    assert_ne!(
        default_fingerprint, named_fingerprint,
        "changing the nested devshell name must change the fingerprint"
    );
    workspace.clear_logs();

    let other = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./other",
            Some(&other_fingerprint),
            WATCH_FILES,
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &other,
        "changing the nested path must miss the cache and regenerate",
    );
    let other_prints = workspace.print_dev_env_calls();
    assert_eq!(
        other_prints.len(),
        1,
        "changed nested path must evaluate the devshell once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        other_prints[0].get(3),
        Some(&expected_installable(
            &workspace.snapshot_root.join("snapshot-3"),
            "./other"
        )),
        "changed nested path must evaluate <snapshot>/other"
    );
    assert_ne!(
        named_fingerprint, other_fingerprint,
        "changing the nested path must change the fingerprint"
    );
}

#[test]
fn nested_selector_fingerprint_verification_uses_the_canonical_selector() {
    let positive = Workspace::new();
    create_nested_flake(&positive.project, "sub");
    let canonical_fingerprint =
        expected_moat_dev_shell_fingerprint("./sub", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    let output = positive
        .launcher_with_optional_fingerprint_and_name(
            "./sub/",
            Some(&canonical_fingerprint),
            WATCH_FILES,
        )
        .run("moat-launcher should run");
    assert_success(
        &output,
        "fingerprint verification must accept the canonical selector for an equivalent spelling",
    );
    let metadata = fs::read_to_string(positive.project.join(".nix-moat/metadata"))
        .expect("published metadata should be readable");
    assert!(
        metadata.contains(&format!(
            "moat-devshell-fingerprint={canonical_fingerprint}"
        )),
        "metadata must record the canonical selector fingerprint; actual: {metadata:?}"
    );

    let negative = Workspace::new();
    create_nested_flake(&negative.project, "sub");
    let raw_spelling_fingerprint =
        expected_moat_dev_shell_fingerprint("./sub/", &[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
    assert_ne!(
        canonical_fingerprint, raw_spelling_fingerprint,
        "raw and canonical selector spellings must produce different fingerprints"
    );
    let output = negative
        .launcher_with_optional_fingerprint_and_name(
            "./sub/",
            Some(&raw_spelling_fingerprint),
            WATCH_FILES,
        )
        .run("moat-launcher should run");
    assert_failure(
        &output,
        "verification must reject a fingerprint computed from the non-canonical spelling",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "canonical mismatch diagnostic must identify the mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert_eq!(
        negative.archive_calls().len(),
        1,
        "mismatch must still create one evaluation snapshot before verification"
    );
    assert!(
        negative.print_dev_env_calls().is_empty(),
        "mismatch must not evaluate the devshell; actual calls: {:?}",
        negative.nix.calls()
    );
    assert!(
        negative.server_log().is_empty() && negative.hook_log().is_empty(),
        "mismatch must not run shellHook or start moat-server"
    );
}

#[test]
fn tracked_nested_flake_is_evaluated_from_the_existing_snapshot_without_implicit_watching() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    create_nested_flake(&workspace.project, "sub");
    fs::write(workspace.project.join("sub/flake.nix"), "{} # sqrt\n")
        .expect("nested flake.nix should be writable");
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("./sub", &[("flake.lock", Some("locked"))]);

    let first = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./sub",
            Some(&fingerprint),
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &first,
        "tracked nested flake should evaluate from the existing evaluation snapshot",
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "nested flake selection must create only the existing root evaluation snapshot; actual calls: {:?}",
        workspace.nix.calls()
    );
    let snapshot = workspace.snapshot_root.join("snapshot-1");
    assert_eq!(
        fs::read_to_string(snapshot.join("sub/flake.nix"))
            .ok()
            .as_deref(),
        Some("{} # sqrt\n"),
        "evaluation snapshot must contain the tracked nested flake under the root archive"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "tracked nested flake must be evaluated once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        print_calls[0].get(3),
        Some(&expected_installable(&snapshot, "./sub")),
        "nested default evaluation must pass <snapshot>/sub with no fragment"
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("published metadata should be readable");
    assert!(
        metadata.contains("format-version=3")
            && metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}")),
        "nested snapshot cache must keep format version 3 and the canonical path fingerprint; actual: {metadata:?}"
    );
    workspace.clear_logs();

    fs::write(workspace.project.join("sub/flake.nix"), "{} # changed\n")
        .expect("nested flake.nix should be writable");
    let second = workspace
        .launcher_with_optional_fingerprint_and_name_and_store_paths(
            "./sub",
            Some(&fingerprint),
            &["flake.lock"],
            &profile_target,
            &closure_path,
        )
        .run("moat-launcher should run");
    assert_success(
        &second,
        "changing a nested flake file not listed in watchFiles must keep the cache valid",
    );
    assert!(
        workspace.nix.calls().is_empty() && workspace.nix_store.calls().is_empty(),
        "nested flake changes must not be watched implicitly; actual nix: {:?}, nix-store: {:?}",
        workspace.nix.calls(),
        workspace.nix_store.calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "cache hit after nested flake change must start moat-server"
    );
}

#[test]
fn excluded_nested_flake_file_is_supplied_through_explicit_watch_files() {
    let workspace = Workspace::new();
    create_nested_flake(&workspace.project, "sub");
    fs::write(workspace.project.join("sub/flake.nix"), "{} # watched\n")
        .expect("nested flake.nix should be writable");
    fs::write(workspace.project.join("sub/extra.nix"), "{} # unwatched\n")
        .expect("nested extra file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("./sub", &[("sub/flake.nix", Some("{} # watched\n"))]);

    let output = workspace
        .launcher_with_optional_fingerprint_and_name(
            "./sub",
            Some(&fingerprint),
            &["sub/flake.nix"],
        )
        .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -rf sub")
        .run("moat-launcher should run");
    assert_success(
        &output,
        "excluded nested flake file supplied through explicit watch files should evaluate",
    );
    let snapshot = workspace.snapshot_root.join("snapshot-1");
    assert_eq!(
        fs::read_to_string(snapshot.join("sub/flake.nix"))
            .ok()
            .as_deref(),
        Some("{} # watched\n"),
        "explicit watch file must overlay the nested flake into the evaluation snapshot"
    );
    assert!(
        !snapshot.join("sub/extra.nix").exists(),
        "selecting a nested flake must not add implicit watch files beyond the explicit list"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "overlaid nested flake must be evaluated once; actual calls: {:?}",
        workspace.nix.calls()
    );
    assert_eq!(
        print_calls[0].get(3),
        Some(&expected_installable(&snapshot, "./sub")),
        "explicitly watched nested flake must be evaluated as <snapshot>/sub"
    );
}

#[test]
fn nested_selector_with_empty_watch_files_remains_always_stale() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    create_nested_flake(&workspace.project, "sub");

    for (attempt, snapshot_name) in [("first", "snapshot-1"), ("second", "snapshot-2")] {
        let output = workspace
            .launcher_with_optional_fingerprint_and_name_and_store_paths(
                "./sub",
                None,
                &[],
                &profile_target,
                &closure_path,
            )
            .run("moat-launcher should run");
        assert_success(
            &output,
            &format!("{attempt} empty-watchFiles nested start must regenerate"),
        );
        let print_calls = workspace.print_dev_env_calls();
        assert_eq!(
            print_calls.len(),
            1,
            "{attempt} empty-watchFiles nested start must evaluate the devshell once; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert_eq!(
            print_calls[0].get(3),
            Some(&expected_installable(
                &workspace.snapshot_root.join(snapshot_name),
                "./sub"
            )),
            "{attempt} empty-watchFiles nested start must evaluate a fresh snapshot installable"
        );
        let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
            .expect("published metadata should be readable");
        assert!(
            metadata.contains("format-version=3")
                && !metadata.contains("moat-devshell-fingerprint="),
            "{attempt} empty-watchFiles nested metadata must keep format version 3 and omit the fingerprint; actual: {metadata:?}"
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "{attempt} empty-watchFiles nested start must start moat-server"
        );
        workspace.clear_logs();
    }
}

#[test]
fn missing_nested_directory_flake_and_unknown_name_fail_through_print_dev_env() {
    for (label, selector, nested_flake, available_output, expected_fragment) in [
        (
            "missing nested directory",
            "./missing",
            None,
            None,
            "does not exist",
        ),
        (
            "nested directory without flake.nix",
            "./sub",
            Some(false),
            None,
            "flake.nix",
        ),
        (
            "unknown nested devshell name",
            "./sub#unknown",
            Some(true),
            Some("moat"),
            "does not provide attribute 'unknown'",
        ),
    ] {
        let workspace = Workspace::new();
        if let Some(write_flake) = nested_flake {
            let directory = workspace.project.join("sub");
            fs::create_dir_all(&directory).expect("nested directory should be creatable");
            if write_flake {
                fs::write(directory.join("flake.nix"), "{}\n")
                    .expect("nested flake.nix should be writable");
            }
        }
        let mut command =
            workspace.launcher_with_optional_fingerprint_and_name(selector, None, &[]);
        if let Some(available_output) = available_output {
            command = command.env("FAKE_NIX_AVAILABLE_OUTPUT", available_output);
        }
        let output = command.run("moat-launcher should run");

        assert_failure(
            &output,
            &format!("{label} must fail through the existing nix print-dev-env failure path"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(
                "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n"
            ) && stderr.contains(expected_fragment),
            "{label} must render the existing command failure and raw nix stderr; actual: {stderr:?}"
        );
        assert_eq!(
            workspace.archive_calls().len(),
            1,
            "{label} must create the evaluation snapshot without a preflight filesystem check"
        );
        assert_eq!(
            workspace.print_dev_env_calls().len(),
            1,
            "{label} must attempt nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix.calls()
        );
        assert!(
            workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
            "{label} must not run shellHook or start moat-server"
        );
        assert!(
            !workspace.project.join(".nix-moat/metadata").exists(),
            "{label} must not publish cache metadata"
        );
    }
}

#[test]
fn nested_selectors_keep_bare_name_fingerprints_unchanged() {
    let workspace = Workspace::new();
    let output = workspace.launcher().run("moat-launcher should run");
    assert_success(&output, "bare-name start should still generate the cache");
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("published metadata should be readable");
    assert!(
        metadata.contains("format-version=3")
            && metadata.contains(&format!(
                "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
            )),
        "bare-name fingerprint and cache format version must remain unchanged; actual: {metadata:?}"
    );
}
