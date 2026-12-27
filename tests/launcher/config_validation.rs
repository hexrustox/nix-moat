//! Launcher configuration validation and invalid-config case builders.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use crate::harness::{MOAT_DEV_SHELL_FINGERPRINT, Workspace, assert_failure};

type InvalidLauncherConfigCase = (&'static str, OsString, &'static str);

fn active_fingerprint_json(fingerprint: &str) -> String {
    format!(r#"{{"state":"active","fingerprint":"{fingerprint}"}}"#)
}

fn empty_fingerprint_json() -> &'static str {
    r#"{"state":"empty"}"#
}

fn invalid_launcher_config_syntax_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    vec![
        (
            "malformed JSON",
            OsString::from("{"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "non-JSON",
            OsString::from("not json"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "non-object JSON",
            OsString::from("[]"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "duplicate fingerprint field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
        (
            "duplicate watch files field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
        (
            "duplicate moatDevShellName field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat","moatDevShellName":"moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "unknown field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat","extra":true}}"#
            )),
            "extra",
        ),
        (
            "old fingerprint field name",
            OsString::from(format!(
                r#"{{"watchFilesFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "watchFilesFingerprint",
        ),
        (
            "trailing data",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}} {{}}"#
            )),
            "trailing",
        ),
        (
            "malformed UTF-8",
            OsString::from_vec(
                b"{\"moatDevShellFingerprint\":{\"state\":\"active\",\"fingerprint\":\"\xff\"},\"watchFiles\":[\"flake.nix\"],\"moatDevShellName\":\"moat\"}".to_vec(),
            ),
            "UTF-8",
        ),
        (
            "malformed UTF-8 moatDevShellName",
            OsString::from_vec(
                format!(
                    r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":""#
                )
                .into_bytes()
                .into_iter()
                .chain([0xff])
                .chain("}".bytes())
                .collect(),
            ),
            "UTF-8",
        ),
    ]
}

fn invalid_launcher_config_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_watch_schema_cases();
    cases.extend(invalid_launcher_moat_devshell_name_schema_cases());
    cases
}

fn invalid_launcher_watch_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_fingerprint_schema_cases();
    cases.extend(invalid_launcher_watch_files_schema_cases());
    cases
}

fn invalid_launcher_fingerprint_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    let empty = empty_fingerprint_json();
    vec![
        (
            "missing fingerprint field",
            OsString::from(r#"{"watchFiles":[],"moatDevShellName":"moat"}"#),
            "moatDevShellFingerprint",
        ),
        (
            "legacy string fingerprint",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":"{fp}","watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moat devshell fingerprint",
        ),
        (
            "legacy null fingerprint",
            OsString::from(
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "wrong fingerprint type",
            OsString::from(
                r#"{"moatDevShellFingerprint":1,"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint missing state",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{{"fingerprint":"{fp}"}},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "state",
        ),
        (
            "active fingerprint missing value",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "fingerprint",
        ),
        (
            "empty fingerprint with content",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"empty","fingerprint":"unexpected"},"watchFiles":[],"moatDevShellName":"moat"}"#,
            ),
            "fingerprint",
        ),
        (
            "empty fingerprint",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":""},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint containing CR",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\rbreak"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint containing LF",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\nbreak"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "empty fingerprint with non-empty watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
        (
            "digest fingerprint with empty watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
    ]
}

fn invalid_launcher_watch_files_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    vec![
        (
            "missing watch files field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
        (
            "non-array watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":"a.lock","moatDevShellName":"moat"}}"#
            )),
            "expected a sequence",
        ),
        (
            "wrong watch file entry type",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[1],"moatDevShellName":"moat"}}"#
            )),
            "expected a string",
        ),
        (
            "empty watch file entry",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[""],"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
    ]
}

fn invalid_launcher_moat_devshell_name_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let empty = empty_fingerprint_json();
    vec![
        (
            "missing moatDevShellName field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[]}}"#
            )),
            "moatDevShellName",
        ),
        (
            "wrong moatDevShellName type",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":1}}"#
            )),
            "expected a string",
        ),
        (
            "empty moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":""}}"#
            )),
            "moatDevShellName",
        ),
        (
            "dotted moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"my.moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "whitespace moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"my moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "hash moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat#shell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "quoted moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat\"shell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "control-character moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat\nshell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "leading-digit moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"1moat"}}"#
            )),
            "moatDevShellName",
        ),
    ]
}

fn invalid_launcher_config_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_config_syntax_cases();
    cases.extend(invalid_launcher_config_schema_cases());
    cases
}

#[test]
fn missing_launcher_config_fails_without_running_tools() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher_without_config()
        .args([
            "--moat-devshell-fingerprint",
            MOAT_DEV_SHELL_FINGERPRINT,
            "--watch-file",
            "flake.lock",
        ])
        .run("moat-launcher should run");

    assert_failure(&output, "missing launcher configuration must fail");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: invalid environment variable NIX_MOAT_LAUNCHER_CONFIG: value is not set\n",
            "moat-launcher: hint: enter the host devshell\n",
        ),
        "missing configuration error must name the environment variable and include the host-devshell hint"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "missing configuration must fail before invoking tools or starting moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat").exists(),
        "missing configuration must fail before creating .nix-moat"
    );
}

#[test]
fn invalid_launcher_config_fails_without_touching_cache_or_running_tools() {
    for (label, value, expected_detail) in invalid_launcher_config_cases() {
        let workspace = Workspace::new();
        let output = workspace
            .launcher_without_config()
            .env("NIX_MOAT_LAUNCHER_CONFIG", &value)
            .run("moat-launcher should run");

        assert_failure(&output, &format!("{label} must fail startup"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("NIX_MOAT_LAUNCHER_CONFIG") && stderr.contains(expected_detail),
            "{label} error must name NIX_MOAT_LAUNCHER_CONFIG and the violated contract ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-launcher: hint: enter the host devshell"),
            "{label} error must include the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.nix.calls().is_empty()
                && workspace.nix_store.calls().is_empty()
                && workspace.server_log().is_empty()
                && workspace.hook_log().is_empty(),
            "{label} must fail before invoking tools or starting moat-server"
        );
        assert!(
            !workspace.project.join(".nix-moat").exists(),
            "{label} must fail before touching the moat devshell cache"
        );
    }
}

#[test]
fn invalid_launcher_config_leaves_existing_cache_untouched() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let before: Vec<(PathBuf, Vec<u8>)> = ["metadata", "env.sh", "closure-paths", "profile.export"]
        .iter()
        .map(|file| {
            let path = moat_dir.join(file);
            let contents = fs::read(&path)
                .unwrap_or_else(|error| panic!("cache file {file} should be readable: {error}"));
            (path, contents)
        })
        .collect();

    let output = workspace
        .launcher_without_config()
        .env("NIX_MOAT_LAUNCHER_CONFIG", "{")
        .run("moat-launcher should run");

    assert_failure(&output, "invalid launcher configuration must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NIX_MOAT_LAUNCHER_CONFIG")
            && stderr.contains("moat-launcher: hint: enter the host devshell"),
        "invalid configuration error must name the environment variable and include the host-devshell hint; actual: {stderr:?}"
    );
    assert!(
        workspace.nix.calls().is_empty()
            && workspace.nix_store.calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "invalid configuration must fail before invoking tools or starting moat-server"
    );
    for (path, expected) in before {
        assert_eq!(
            fs::read(&path).expect("cache file should remain readable"),
            expected,
            "invalid configuration must not modify cached file {}",
            path.display()
        );
    }
}
