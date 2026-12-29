//! Launcher publication of runtime command wrappers.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use crate::harness::{
    MOAT_DEV_SHELL_FINGERPRINT, Workspace, assert_failure, assert_mode, assert_success,
};

const PACKAGES_ENV: &str = "__NIX_MOAT_COMMAND_WRAPPER_PACKAGES";
const RUNTIME_DIR_NAME: &str = "command-wrapper-binaries";

fn runtime_dir(workspace: &Workspace) -> PathBuf {
    workspace.project.join(".nix-moat").join(RUNTIME_DIR_NAME)
}

fn sorted_entry_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("directory {directory:?} should be readable: {error}"))
        .map(|entry| {
            entry
                .expect("directory entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn export_packages_env(packages: &[&Path]) -> String {
    let paths: Vec<String> = packages
        .iter()
        .map(|package| {
            package
                .to_str()
                .expect("test package path should be UTF-8")
                .to_owned()
        })
        .collect();
    let json = serde_json::to_string(&paths).expect("package paths should serialize as JSON");
    format!("export {PACKAGES_ENV}={}", shell_quote(&json))
}

fn create_package(workspace: &Workspace, name: &str) -> PathBuf {
    let package = workspace.root().join("packages").join(name);
    fs::create_dir_all(package.join("bin"))
        .unwrap_or_else(|error| panic!("package {name} should be creatable: {error}"));
    package
}

fn create_executable(path: &Path) {
    fs::write(path, "#!/bin/sh\n")
        .unwrap_or_else(|error| panic!("executable {path:?} should be writable: {error}"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("executable {path:?} should be chmod-able: {error}"));
}

fn expected_wrapper(name: &str) -> String {
    format!("#!/usr/bin/env bash\nexec moat {name} \"$@\"\n")
}

fn assert_runtime_wrappers(runtime: &Path, expected: &[&str], context: &str) {
    let actual = sorted_entry_names(runtime);
    let expected: Vec<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        actual, expected,
        "{context}; expected runtime wrappers {expected:?}; actual: {actual:?}"
    );
    for name in &expected {
        let path = runtime.join(name);
        assert_eq!(
            fs::read_to_string(&path).unwrap_or_else(|error| panic!(
                "{context}: wrapper {path:?} should be readable: {error}"
            )),
            expected_wrapper(name),
            "{context}; wrapper {name:?} must contain the expected launcher script"
        );
        assert_mode(&path, 0o755, &format!("{context}; wrapper {name:?}"));
    }
}

#[test]
fn unset_command_wrapper_packages_fails_before_touching_runtime_directory() {
    let workspace = Workspace::new();
    let dir = runtime_dir(&workspace);
    fs::create_dir_all(&dir).expect("stale runtime directory should be creatable");
    fs::write(dir.join("stale"), "old\n").expect("stale wrapper should be writable");

    let output = workspace
        .launcher()
        .env("FAKE_NIX_ENV_EXTRA", format!("unset {PACKAGES_ENV}"))
        .run("moat-launcher should reject an unset package list");

    assert_failure(
        &output,
        "unset package env must fail internal runtime wrapper publication",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("moat-launcher: invalid environment variable {PACKAGES_ENV}: value is not set\n"),
        "input: unset {PACKAGES_ENV}; expected: uniform not-set cause naming the variable"
    );
    assert_eq!(
        sorted_entry_names(&dir),
        vec!["stale".to_owned()],
        "input: unset {PACKAGES_ENV}; expected: stale runtime directory left untouched"
    );
    assert!(
        workspace.server_log().is_empty(),
        "input: unset {PACKAGES_ENV}; expected: moat-server not started; actual log: {:?}",
        workspace.server_log()
    );
}

#[test]
fn empty_command_wrapper_packages_fails_before_touching_runtime_directory() {
    let workspace = Workspace::new();
    let dir = runtime_dir(&workspace);
    fs::create_dir_all(&dir).expect("stale runtime directory should be creatable");
    fs::write(dir.join("stale"), "old\n").expect("stale wrapper should be writable");

    let output = workspace
        .launcher()
        .env("FAKE_NIX_ENV_EXTRA", format!("export {PACKAGES_ENV}=''"))
        .run("moat-launcher should reject an empty package list");

    assert_failure(
        &output,
        "empty package env must fail internal runtime wrapper publication",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("moat-launcher: invalid environment variable {PACKAGES_ENV}: value is empty\n"),
        "input: empty {PACKAGES_ENV}; expected: uniform empty cause naming the variable"
    );
    assert_eq!(
        sorted_entry_names(&dir),
        vec!["stale".to_owned()],
        "input: empty {PACKAGES_ENV}; expected: stale runtime directory left untouched"
    );
    assert!(
        workspace.server_log().is_empty(),
        "input: empty {PACKAGES_ENV}; expected: moat-server not started; actual log: {:?}",
        workspace.server_log()
    );
}

#[test]
fn empty_json_array_command_wrapper_packages_recreates_empty_runtime_directory() {
    let workspace = Workspace::new();
    let dir = runtime_dir(&workspace);
    fs::create_dir_all(dir.join("stale/nested"))
        .expect("stale runtime directory should be creatable");
    fs::write(dir.join("stale/nested/old"), "old\n").expect("stale wrapper should be writable");
    fs::write(dir.join("old-wrapper"), "old\n").expect("stale wrapper should be writable");

    let output = workspace
        .launcher()
        .env("FAKE_NIX_ENV_EXTRA", format!("export {PACKAGES_ENV}='[]'"))
        .run("moat-launcher should accept an empty package array");

    assert_success(
        &output,
        "empty JSON package array must still recreate runtime directory",
    );
    assert!(
        output.stderr.is_empty(),
        "empty JSON package array must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dir.is_dir(),
        "empty JSON package array must create the fixed runtime wrapper directory {dir:?}"
    );
    let entries = sorted_entry_names(&dir);
    assert_eq!(
        entries,
        Vec::<String>::new(),
        "empty JSON package array must remove stale runtime wrapper contents; actual entries: {entries:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "empty JSON package array must still start moat-server"
    );
    workspace.assert_children_did_not_inherit_launcher_environment(
        "empty JSON array package list injected into internal runtime wrapper publication",
    );
}

#[test]
fn package_binaries_publish_executable_runtime_wrappers_in_package_order() {
    let workspace = Workspace::new();
    let package_a = create_package(&workspace, "a");
    create_executable(&package_a.join("bin/alpha"));
    create_executable(&package_a.join("bin/zeta"));
    symlink("alpha", package_a.join("bin/alias")).expect("bin symlink should be creatable");
    let package_b = create_package(&workspace, "b");
    create_executable(&package_b.join("bin/alpha"));
    create_executable(&package_b.join("bin/beta"));

    let output = workspace
        .launcher()
        .env(
            "FAKE_NIX_ENV_EXTRA",
            export_packages_env(&[&package_a, &package_b]),
        )
        .run("moat-launcher should run");

    assert_success(&output, "package bin publications should succeed");
    assert!(
        output.stderr.is_empty(),
        "successful runtime wrapper publication must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let runtime = runtime_dir(&workspace);
    assert_mode(
        &runtime,
        0o755,
        "runtime command wrapper directory must be traversable and executable",
    );
    assert_runtime_wrappers(
        &runtime,
        &["alias", "alpha", "beta", "zeta"],
        "executable package binaries and valid symlinks should publish runtime wrappers",
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "runtime wrapper publication must happen before moat-server starts"
    );
    workspace.assert_children_did_not_inherit_launcher_environment(
        "package list injected into internal runtime wrapper publication",
    );
}

#[test]
fn unusable_package_entries_are_skipped() {
    let workspace = Workspace::new();
    let missing_package = workspace.root().join("missing-package");
    let no_bin_package = workspace.root().join("no-bin-package");
    fs::create_dir_all(&no_bin_package).expect("package without bin should be creatable");
    let empty_package = create_package(&workspace, "empty");
    assert!(
        sorted_entry_names(&empty_package.join("bin")).is_empty(),
        "empty test package should have an empty bin directory"
    );
    let package = create_package(&workspace, "mixed");
    let bin = package.join("bin");
    create_executable(&bin.join("good"));
    symlink("good", bin.join("linked")).expect("relative symlink should be creatable");
    let outside = workspace.root().join("outside-executable");
    create_executable(&outside);
    symlink(&outside, bin.join("outside-linked")).expect("absolute symlink should be creatable");
    fs::write(bin.join("noexec"), "#!/bin/sh\n").expect("non-executable should be writable");
    fs::set_permissions(bin.join("noexec"), fs::Permissions::from_mode(0o644))
        .expect("non-executable should be chmod-able");
    fs::create_dir(bin.join("directory")).expect("entry directory should be creatable");
    symlink("missing-target", bin.join("broken")).expect("broken symlink should be creatable");
    symlink("directory", bin.join("dir-link")).expect("directory symlink should be creatable");
    for invalid_name in ["-dash", ".hidden", "bad name", "naïve"] {
        create_executable(&bin.join(invalid_name));
    }
    create_executable(&bin.join(OsString::from_vec(b"bytes-\xff".to_vec())));

    let output = workspace
        .launcher()
        .env(
            "FAKE_NIX_ENV_EXTRA",
            export_packages_env(&[&missing_package, &no_bin_package, &empty_package, &package]),
        )
        .run("moat-launcher should run");

    assert_success(
        &output,
        "unusable package entries should be skipped without failing startup",
    );
    assert_runtime_wrappers(
        &runtime_dir(&workspace),
        &["good", "linked", "outside-linked"],
        "only direct executable files and symlinks to executable files with valid names become wrappers",
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "unusable package entries must not prevent moat-server from starting"
    );
}

#[test]
fn reserved_runtime_wrapper_names_are_never_written() {
    let workspace = Workspace::new();
    let package = create_package(&workspace, "reserved");
    for name in ["moat", "moat-ctl", "tool"] {
        create_executable(&package.join("bin").join(name));
    }

    let output = workspace
        .launcher()
        .env("FAKE_NIX_ENV_EXTRA", export_packages_env(&[&package]))
        .run("moat-launcher should run");

    assert_success(&output, "reserved runtime wrapper names should be skipped");
    assert_runtime_wrappers(
        &runtime_dir(&workspace),
        &["tool"],
        "moat and moat-ctl must never receive runtime wrappers",
    );
}

#[test]
fn cache_hit_replaces_runtime_wrappers_from_current_package_contents() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let package = create_package(&workspace, "changing");
    create_executable(&package.join("bin/alpha"));
    let env_extra = export_packages_env(&[&package]);

    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_ENV_EXTRA", &env_extra)
        .run("first moat-launcher run should succeed");
    assert_success(&first, "first launch should publish alpha runtime wrapper");
    assert_runtime_wrappers(
        &runtime_dir(&workspace),
        &["alpha"],
        "first launch should expose alpha",
    );

    fs::remove_file(package.join("bin/alpha")).expect("old package executable should be removable");
    create_executable(&package.join("bin/beta"));
    fs::write(runtime_dir(&workspace).join("stale"), "stale\n")
        .expect("stale runtime wrapper should be writable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_NIX_ENV_EXTRA", &env_extra)
        .run("cache-hit moat-launcher run should succeed");

    assert_success(&second, "cache-hit launch should replace runtime wrappers");
    assert!(
        workspace.nix.calls().is_empty(),
        "second launch should reuse the cache; actual nix calls: {:?}",
        workspace.nix.calls()
    );
    assert_runtime_wrappers(
        &runtime_dir(&workspace),
        &["beta"],
        "cache-hit launch must recreate runtime wrappers from current package contents",
    );
}

#[test]
fn malformed_command_wrapper_packages_env_fails_before_starting_server() {
    for (label, value, expected_detail) in [
        (
            "malformed JSON",
            "{",
            "value must be a JSON array of absolute package paths: ",
        ),
        (
            "non-array object",
            r#"{"packages":[]}"#,
            "value must be a JSON array of absolute package paths: invalid type: map",
        ),
        (
            "non-array string",
            r#""/abs/package""#,
            "value must be a JSON array of absolute package paths: invalid type: string",
        ),
        (
            "non-string entry",
            r#"["/abs/package", 1]"#,
            "value must be a JSON array of absolute package paths: invalid type: integer",
        ),
        (
            "null entry",
            r#"["/abs/package", null]"#,
            "value must be a JSON array of absolute package paths: invalid type: null",
        ),
        (
            "relative path",
            r#"["relative/package"]"#,
            "package path 'relative/package' is not absolute",
        ),
        ("empty path", r#"[""]"#, "package path '' is not absolute"),
    ] {
        let workspace = Workspace::new();
        let output = workspace
            .launcher()
            .env(
                "FAKE_NIX_ENV_EXTRA",
                format!("export {PACKAGES_ENV}={}", shell_quote(value)),
            )
            .run("moat-launcher should run");

        assert_failure(
            &output,
            &format!("{label}: invalid package env must fail launcher startup"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(&format!(
                "moat-launcher: invalid environment variable {PACKAGES_ENV}: "
            )),
            "{label}: failure must identify the invalid environment variable; actual: {stderr:?}"
        );
        assert!(
            stderr.contains(expected_detail),
            "{label}: failure must preserve the specific cause ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            workspace.server_log().is_empty(),
            "{label}: invalid package env must not start moat-server; actual log: {:?}",
            workspace.server_log()
        );
        assert!(
            !runtime_dir(&workspace).exists(),
            "{label}: invalid package env must not create the runtime wrapper directory"
        );
    }
}

#[test]
fn failure_removing_runtime_wrapper_directory_fails_before_starting_server() {
    let workspace = Workspace::new();
    let dir = runtime_dir(&workspace);
    let locked = dir.join("locked");
    fs::create_dir_all(&locked).expect("locked directory should be creatable");
    fs::write(locked.join("entry"), "entry\n").expect("locked entry should be writable");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))
        .expect("locked directory should become read-only");

    let output = workspace.launcher().run("moat-launcher should run");
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

    assert_failure(
        &output,
        "runtime wrapper removal failure must fail launcher startup",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "moat-launcher: cannot remove runtime command wrapper directory '{}': ",
            dir.display()
        )),
        "removal failure must name the runtime wrapper directory; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty(),
        "runtime wrapper removal failure must not start moat-server; actual log: {:?}",
        workspace.server_log()
    );
}

#[test]
fn ambient_internal_publish_marker_does_not_hijack_normal_startup() {
    let workspace = Workspace::new();
    let package = create_package(&workspace, "ambient");
    create_executable(&package.join("bin/ambient-tool"));

    let output = workspace
        .launcher()
        .env("__NIX_MOAT_INTERNAL_PUBLISH_RUNTIME_WRAPPERS", "1")
        .env("FAKE_NIX_ENV_EXTRA", export_packages_env(&[&package]))
        .run("moat-launcher should run");

    assert_success(
        &output,
        "ambient internal publish marker must not hijack normal launcher startup",
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "ambient internal publish marker must not prevent moat-server from starting"
    );
    assert_runtime_wrappers(
        &runtime_dir(&workspace),
        &["ambient-tool"],
        "normal startup must still publish runtime wrappers after sourcing the environment",
    );
}

#[test]
fn failure_writing_runtime_wrapper_fails_before_starting_server() {
    let workspace = Workspace::new();
    let package = create_package(&workspace, "unwritable");
    create_executable(&package.join("bin/blocked"));
    let env_extra = format!(
        "{}\ntrap '' XFSZ\nulimit -f 0",
        export_packages_env(&[&package])
    );

    let output = workspace
        .launcher()
        .env("FAKE_NIX_ENV_EXTRA", env_extra)
        .run("moat-launcher should run");

    assert_failure(
        &output,
        "runtime wrapper write failure must fail launcher startup",
    );
    let wrapper = runtime_dir(&workspace).join("blocked");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "moat-launcher: cannot write runtime command wrapper '{}': ",
            wrapper.display()
        )),
        "write failure must name the runtime command wrapper path; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty(),
        "runtime wrapper write failure must not start moat-server; actual log: {:?}",
        workspace.server_log()
    );
}
