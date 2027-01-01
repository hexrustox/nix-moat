//! Shared strict JSON configuration for `moat-launcher`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::config_json;
use crate::devshell_name::MoatDevShellSelector;
use crate::failure::{Detail, Failure, quote};
use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
use crate::{MOAT_DIR, ensure_gitignore, ensure_moat_dir};

/// File name of the project-local launcher configuration under `.nix-moat/`.
pub const LAUNCHER_CONFIG_FILE: &str = "launcher-config.json";

/// Returns the project-local launcher configuration path under `.nix-moat/`.
#[must_use]
pub fn launcher_config_path(project_root: &Path) -> PathBuf {
    project_root.join(MOAT_DIR).join(LAUNCHER_CONFIG_FILE)
}

/// Validated launcher configuration shared by `moat-ctl` and `moat-launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawLauncherConfig")]
pub struct LauncherConfig {
    moat_dev_shell_fingerprint: MoatDevShellFingerprint,
    watch_files: Vec<String>,
    moat_dev_shell_name: MoatDevShellSelector,
}

impl LauncherConfig {
    /// Creates a validated launcher configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when `moat_dev_shell_fingerprint` is `Empty` with
    /// non-empty watch files, when it is `Active` with empty watch files or
    /// holds an empty or multiline value, when any watch-file entry is empty,
    /// or when the moat devshell selector is invalid.
    pub fn new(
        moat_dev_shell_name: String,
        moat_dev_shell_fingerprint: MoatDevShellFingerprint,
        watch_files: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::from_fields(moat_dev_shell_name, moat_dev_shell_fingerprint, watch_files)
            .map_err(|detail| Failure::invalid("launcher configuration").cause(detail))
    }

    fn from_fields(
        moat_dev_shell_name: String,
        moat_dev_shell_fingerprint: MoatDevShellFingerprint,
        watch_files: Vec<String>,
    ) -> Result<Self, Detail> {
        if watch_files.iter().any(String::is_empty) {
            return Err(Detail::new("watchFiles entries must be non-empty strings"));
        }
        match (&moat_dev_shell_fingerprint, watch_files.is_empty()) {
            (MoatDevShellFingerprint::Empty, true) => {}
            (MoatDevShellFingerprint::Empty, false) => {
                return Err(Detail::new(
                    "moatDevShellFingerprint must be active when watchFiles is non-empty",
                ));
            }
            (MoatDevShellFingerprint::Active(_), false) => {
                moat_dev_shell_fingerprint
                    .validate()
                    .map_err(|detail| Detail::new(format!("moat devshell fingerprint {detail}")))?;
            }
            (MoatDevShellFingerprint::Active(_), true) => {
                return Err(Detail::new(
                    "moatDevShellFingerprint must be empty when watchFiles is empty",
                ));
            }
        }
        let moat_dev_shell_name = MoatDevShellSelector::parse(moat_dev_shell_name)?;
        Ok(Self {
            moat_dev_shell_fingerprint,
            watch_files,
            moat_dev_shell_name,
        })
    }

    /// Returns the authoritative moat devshell fingerprint state.
    #[must_use]
    pub fn moat_dev_shell_fingerprint(&self) -> &MoatDevShellFingerprint {
        &self.moat_dev_shell_fingerprint
    }

    /// Returns the configured watch files in their original order.
    #[must_use]
    pub fn watch_files(&self) -> &[String] {
        &self.watch_files
    }

    /// Returns the canonical configured moat devshell selector.
    #[must_use]
    pub fn moat_dev_shell_name(&self) -> &str {
        self.moat_dev_shell_name.as_str()
    }

    /// Returns the validated moat devshell selector.
    #[must_use]
    pub fn moat_dev_shell_selector(&self) -> &MoatDevShellSelector {
        &self.moat_dev_shell_name
    }

    /// Strictly parses launcher configuration JSON bytes read from `path`.
    ///
    /// # Errors
    ///
    /// Returns a file-oriented error naming `path` when the input is not valid
    /// UTF-8, is malformed JSON, has unknown, missing, duplicate, or wrongly
    /// typed fields, has trailing data, or violates a string constraint.
    pub fn parse_file(path: &Path, value: &[u8]) -> Result<Self, Failure> {
        config_json::parse_with(value, |detail| {
            Failure::invalid(format!(
                "launcher configuration file {}",
                quote(path.display())
            ))
            .cause(detail)
        })
    }

    /// Reads and strictly parses the launcher configuration file at `path`.
    ///
    /// # Errors
    ///
    /// Returns a file-oriented error when the file cannot be read or its
    /// contents fail validation.
    pub fn read_file(path: &Path) -> Result<Self, Failure> {
        let value = fs::read(path).map_err(|error| {
            Failure::cannot(
                "read",
                format!("launcher configuration file {}", quote(path.display())),
            )
            .cause(error)
        })?;
        Self::parse_file(path, &value)
    }

    /// Reads and validates the project-local launcher configuration.
    ///
    /// # Errors
    ///
    /// Returns a file-oriented error when the project-local file is missing,
    /// unreadable, or invalid.
    pub fn load(project_root: &Path) -> Result<Self, Failure> {
        Self::read_file(&launcher_config_path(project_root))
    }

    /// Atomically writes this configuration to the project-local file.
    ///
    /// Prepares `.nix-moat/`, stages the JSON in a private sibling file, and
    /// renames it over the destination.
    ///
    /// # Errors
    ///
    /// Returns an error when `.nix-moat/` cannot be prepared, the JSON cannot
    /// be serialized, the staging file cannot be created or written, or the
    /// staged file cannot be renamed over the destination.
    pub fn write_to_project_root(&self, project_root: &Path) -> Result<(), Failure> {
        let moat_dir = project_root.join(MOAT_DIR);
        ensure_moat_dir(&moat_dir)
            .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
        let gitignore = moat_dir.join(".gitignore");
        ensure_gitignore(&gitignore)
            .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;
        let contents = self.to_json()?;
        write_atomic(&launcher_config_path(project_root), contents.as_bytes())
    }

    /// Serializes this configuration to strict JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when JSON serialization fails.
    pub fn to_json(&self) -> Result<String, Failure> {
        serde_json::to_string(self)
            .map_err(|error| Failure::cannot("serialize", "launcher configuration").cause(error))
    }
}

fn write_atomic(destination: &Path, contents: &[u8]) -> Result<(), Failure> {
    let parent = destination.parent().ok_or_else(|| {
        Failure::cannot(
            "write",
            format!(
                "launcher configuration file {}",
                quote(destination.display())
            ),
        )
        .cause(Detail::new("path has no parent directory"))
    })?;
    let file_name = destination.file_name().map_or_else(
        || "launcher-config".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let process_id = std::process::id();
    for attempt in 0..1_000 {
        let staging = parent.join(format!(".{file_name}.staging-{process_id}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)
        {
            Ok(mut file) => {
                let write_result = file.write_all(contents);
                drop(file);
                if let Err(error) = write_result {
                    let _ = fs::remove_file(&staging);
                    return Err(Failure::cannot(
                        "write",
                        format!(
                            "launcher configuration staging file {}",
                            quote(staging.display())
                        ),
                    )
                    .cause(error));
                }
                if let Err(error) = fs::rename(&staging, destination) {
                    let _ = fs::remove_file(&staging);
                    return Err(Failure::cannot(
                        "publish",
                        format!(
                            "launcher configuration file {}",
                            quote(destination.display())
                        ),
                    )
                    .cause(error));
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(Failure::cannot(
                    "create",
                    format!(
                        "launcher configuration staging file {}",
                        quote(staging.display())
                    ),
                )
                .cause(error));
            }
        }
    }
    Err(Failure::cannot(
        "write",
        format!(
            "launcher configuration file {}",
            quote(destination.display())
        ),
    )
    .cause(Detail::new("could not create a unique staging file")))
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    rename_all = "camelCase",
    expecting = "launcher configuration JSON object"
)]
struct RawLauncherConfig {
    #[serde(default)]
    moat_dev_shell_fingerprint: RequiredValue<MoatDevShellFingerprint>,
    #[serde(default)]
    watch_files: RequiredValue<Vec<String>>,
    #[serde(default)]
    moat_dev_shell_name: RequiredValue<String>,
}

impl TryFrom<RawLauncherConfig> for LauncherConfig {
    type Error = Detail;

    fn try_from(raw: RawLauncherConfig) -> Result<Self, Self::Error> {
        let moat_dev_shell_fingerprint = raw
            .moat_dev_shell_fingerprint
            .require("moatDevShellFingerprint")?;
        let watch_files = raw.watch_files.require("watchFiles")?;
        let moat_dev_shell_name = raw.moat_dev_shell_name.require("moatDevShellName")?;
        Self::from_fields(moat_dev_shell_name, moat_dev_shell_fingerprint, watch_files)
    }
}

struct RequiredValue<T>(Option<T>);

impl<T> Default for RequiredValue<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T> Deserialize<'de> for RequiredValue<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

impl<T> RequiredValue<T> {
    fn require(self, field: &str) -> Result<T, Detail> {
        self.0
            .ok_or_else(|| Detail::new(format!("missing field {}", quote(field))))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    use super::{LauncherConfig, launcher_config_path};
    use crate::failure::quote;
    use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
    use crate::test_support::{
        NESTED_SELECTOR_CANONICALIZATION_CASES, ROOT_SELECTOR_CANONICALIZATION_CASES,
    };

    const TEST_PATH: &str = "/project/.nix-moat/launcher-config.json";

    fn parse(value: &[u8]) -> Result<LauncherConfig, crate::Failure> {
        LauncherConfig::parse_file(Path::new(TEST_PATH), value)
    }

    fn active(value: &str) -> MoatDevShellFingerprint {
        MoatDevShellFingerprint::Active(value.to_owned())
    }

    #[test]
    fn launcher_config_round_trips_active_fingerprint_through_json() {
        let config = LauncherConfig::new(
            "my-moat".to_owned(),
            active("fingerprint"),
            vec!["flake.lock".to_owned()],
        )
        .expect("test configuration should be valid");

        let json = config
            .to_json()
            .expect("test configuration should serialize");

        assert_eq!(
            json,
            r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"fingerprint"},"watchFiles":["flake.lock"],"moatDevShellName":"my-moat"}"#,
            "active fingerprint must serialize as an explicit tagged object"
        );
        assert_eq!(
            parse(json.as_bytes()).expect("serialized configuration should parse"),
            config
        );
        assert_eq!(
            config.moat_dev_shell_name(),
            "my-moat",
            "parsed configuration must preserve the configured moat devshell name"
        );
    }

    #[test]
    fn launcher_config_round_trips_empty_fingerprint_without_watch_files() {
        let config = LauncherConfig::new(
            "moat".to_owned(),
            MoatDevShellFingerprint::Empty,
            Vec::new(),
        )
        .expect("configuration without watch files should be valid");

        let json = config
            .to_json()
            .expect("configuration should serialize with an empty tagged fingerprint");

        assert_eq!(
            json,
            r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat"}"#,
            "Empty must serialize as an explicit tagged state without null or fingerprint content"
        );
        assert_eq!(
            parse(json.as_bytes()).expect("serialized configuration should parse"),
            config
        );
    }

    #[test]
    fn launcher_config_rejects_legacy_null_and_string_fingerprints() {
        let legacy = [
            r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#,
            r#"{"moatDevShellFingerprint":"fingerprint","watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
        ];

        for json in legacy {
            let error =
                parse(json.as_bytes()).expect_err("legacy fingerprint shapes must be rejected");
            assert!(
                error.to_string().starts_with(&format!(
                    "invalid launcher configuration file '{TEST_PATH}': "
                )),
                "legacy shape must render one environment-variable summary; actual: {error}"
            );
        }
    }

    #[test]
    fn launcher_config_rejects_old_fingerprint_field_name() {
        let error =
            parse(br#"{"watchFilesFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#)
                .expect_err("old fingerprint field name must be rejected");
        let message = error.to_string();

        assert!(
            message.starts_with(&format!(
                "invalid launcher configuration file '{TEST_PATH}': "
            )),
            "parse failure must render one environment-variable summary; actual: {message:?}"
        );
        assert!(
            message.contains("watchFilesFingerprint")
                && message.contains("moatDevShellFingerprint"),
            "parse cause should name the rejected old field and expected new field; actual: {message:?}"
        );
    }

    #[test]
    fn launcher_config_rejects_missing_required_fields_in_schema_order() {
        let cases = [
            ("all fields missing", "{}", "moatDevShellFingerprint"),
            (
                "name present",
                r#"{"moatDevShellName":"moat"}"#,
                "moatDevShellFingerprint",
            ),
            (
                "watch files and name present",
                r#"{"watchFiles":[],"moatDevShellName":"moat"}"#,
                "moatDevShellFingerprint",
            ),
            (
                "fingerprint present as empty and name present",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"moatDevShellName":"moat"}"#,
                "watchFiles",
            ),
            (
                "fingerprint present as empty and watch files present",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[]}"#,
                "moatDevShellName",
            ),
        ];

        for (label, value, field) in cases {
            let error = parse(value.as_bytes()).expect_err(label);
            let detail = format!("missing field '{field}'");

            assert_eq!(
                error.to_string(),
                format!("invalid launcher configuration file '{TEST_PATH}': {detail}"),
                "{label} must report the first absent field in schema order"
            );
            assert_eq!(
                error
                    .source()
                    .expect("parse failure must expose its cause")
                    .to_string(),
                detail,
                "{label} must expose the missing-field cause"
            );
        }
    }

    #[test]
    fn launcher_config_rejects_non_object_json_with_launcher_wording() {
        let cases = [
            (
                "null",
                "null",
                "invalid type: null, expected launcher configuration JSON object",
            ),
            (
                "array",
                "[]",
                "invalid type: sequence, expected launcher configuration JSON object",
            ),
            (
                "string",
                r#""moat""#,
                r#"invalid type: string "moat", expected launcher configuration JSON object"#,
            ),
        ];

        for (label, value, expected_detail) in cases {
            let error = parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            let cause = error
                .source()
                .expect("parse failure must expose its cause")
                .to_string();

            assert!(
                message.starts_with(&format!(
                    "invalid launcher configuration file '{TEST_PATH}': "
                )),
                "{label} must render one environment-variable summary; actual: {message:?}"
            );
            assert!(
                cause.contains(expected_detail),
                "{label} must preserve the launcher-object expectation {expected_detail:?}; actual cause: {cause:?}"
            );
        }
    }

    #[test]
    fn launcher_config_parse_reports_validation_as_single_cause() {
        let error = parse(
            br#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
        )
        .expect_err("empty fingerprint with watch files must be rejected");

        assert_eq!(
            error.to_string(),
            format!(
                "invalid launcher configuration file '{TEST_PATH}': moatDevShellFingerprint must be active when watchFiles is non-empty"
            ),
            "validation error must render one environment summary and one validation cause"
        );
        assert_eq!(
            error
                .source()
                .expect("validation failure must expose its cause")
                .to_string(),
            "moatDevShellFingerprint must be active when watchFiles is non-empty",
            "validation cause must be exposed as the failure source"
        );
    }

    #[test]
    fn launcher_config_parse_rejects_invalid_fingerprint_and_watch_files() {
        let invalid_cases = [
            (
                "active fingerprint with empty watch files",
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"fingerprint"},"watchFiles":[],"moatDevShellName":"moat"}"#,
                "moatDevShellFingerprint must be empty when watchFiles is empty",
            ),
            (
                "empty fingerprint value",
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":""},"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
                "moat devshell fingerprint must be a non-empty single-line string without CR or LF",
            ),
            (
                "fingerprint with CR",
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\rbreak"},"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
                "moat devshell fingerprint must be a non-empty single-line string without CR or LF",
            ),
            (
                "fingerprint with LF",
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\nbreak"},"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
                "moat devshell fingerprint must be a non-empty single-line string without CR or LF",
            ),
            (
                "empty watch file entry",
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"fingerprint"},"watchFiles":[""],"moatDevShellName":"moat"}"#,
                "watchFiles entries must be non-empty strings",
            ),
        ];

        for (label, value, expected_cause) in invalid_cases {
            let error = parse(value.as_bytes()).expect_err(label);
            let summary =
                format!("invalid launcher configuration file '{TEST_PATH}': {expected_cause}");
            let message = error.to_string();

            assert!(
                message.starts_with(&summary),
                "{label} must render one environment summary and one validation cause; actual: {message:?}"
            );
            assert!(
                error
                    .source()
                    .expect("parse failure must expose its cause")
                    .to_string()
                    .starts_with(expected_cause),
                "{label} must expose the validation cause as the failure source"
            );
        }
    }

    #[test]
    fn launcher_config_rejects_mismatched_fingerprint_and_watch_files() {
        let error = LauncherConfig::new(
            "moat".to_owned(),
            MoatDevShellFingerprint::Empty,
            vec!["flake.lock".to_owned()],
        )
        .expect_err("Empty must be rejected when watch files are configured");
        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: moatDevShellFingerprint must be active when watchFiles is non-empty",
            "direct validation must render a structured launcher configuration failure"
        );
        assert!(
            LauncherConfig::new("moat".to_owned(), active("fingerprint"), Vec::new()).is_err(),
            "an active fingerprint must be rejected when no watch files are configured"
        );
    }

    #[test]
    fn launcher_config_new_validates_directly_constructed_active_fingerprint() {
        let error = LauncherConfig::new(
            "moat".to_owned(),
            active("line\nbreak"),
            vec!["flake.lock".to_owned()],
        )
        .expect_err("invalid directly constructed active fingerprint must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: moat devshell fingerprint must be a non-empty single-line string without CR or LF",
            "direct validation must enforce the active fingerprint rule even through public enum construction"
        );
    }

    #[test]
    fn launcher_config_parse_rejects_invalid_moat_devshell_name_values() {
        let invalid_cases = [
            (
                "empty name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":""}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"my.moat"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"my moat"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat#shell"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat\"shell"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"moat\nshell"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":[],"moatDevShellName":"1moat"}"#
                    .to_owned(),
                "moatDevShellName",
            ),
        ];

        for (label, value, expected_detail) in invalid_cases {
            let error = parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            assert!(
                message.starts_with(&format!(
                    "invalid launcher configuration file '{TEST_PATH}': "
                )),
                "{label} must render one environment-variable summary; actual: {message:?}"
            );
            assert!(
                message.contains(expected_detail),
                "{label} must name {expected_detail:?}; actual: {message:?}"
            );
            assert!(
                error
                    .source()
                    .is_some_and(|source| source.to_string().contains(expected_detail)),
                "{label} must expose {expected_detail:?} as the failure source"
            );
        }
    }

    #[test]
    fn launcher_config_accepts_valid_moat_devshell_name_variants() {
        for name in ["moat", "my-moat", "dev_shell", "moat's"] {
            let value = format!(
                r#"{{"moatDevShellFingerprint":{{"state":"empty"}},"watchFiles":[],"moatDevShellName":"{name}"}}"#
            );
            let config = parse(value.as_bytes())
                .unwrap_or_else(|error| panic!("name {name:?} must be accepted: {error}"));
            assert_eq!(
                config.moat_dev_shell_name(),
                name,
                "parsed configuration must preserve the moat devshell name {name:?}"
            );
        }
    }

    #[test]
    fn launcher_config_canonicalizes_and_serializes_root_selector_spellings() {
        for &(configured, canonical) in ROOT_SELECTOR_CANONICALIZATION_CASES {
            let value = format!(
                r#"{{"moatDevShellFingerprint":{{"state":"empty"}},"watchFiles":[],"moatDevShellName":"{configured}"}}"#
            );
            let config = parse(value.as_bytes()).unwrap_or_else(|error| {
                panic!("selector {configured:?} must be accepted: {error}")
            });
            assert_eq!(
                config.moat_dev_shell_name(),
                canonical,
                "parsed configuration must retain canonical selector {canonical:?}"
            );
            let json = config
                .to_json()
                .expect("canonicalized configuration should serialize");
            assert!(
                json.contains(&format!("\"moatDevShellName\":\"{canonical}\"")),
                "serialized configuration must record canonical selector {canonical:?}; actual: {json}"
            );
        }
    }

    #[test]
    fn launcher_config_canonicalizes_and_serializes_nested_selector_spellings() {
        for &(configured, canonical) in NESTED_SELECTOR_CANONICALIZATION_CASES {
            let value = format!(
                r#"{{"moatDevShellFingerprint":{{"state":"empty"}},"watchFiles":[],"moatDevShellName":"{configured}"}}"#
            );
            let config = parse(value.as_bytes()).unwrap_or_else(|error| {
                panic!("selector {configured:?} must be accepted: {error}")
            });
            assert_eq!(
                config.moat_dev_shell_name(),
                canonical,
                "parsed configuration must retain canonical selector {canonical:?}"
            );
            let json = config
                .to_json()
                .expect("canonicalized configuration should serialize");
            assert!(
                json.contains(&format!("\"moatDevShellName\":\"{canonical}\"")),
                "serialized configuration must record canonical selector {canonical:?}; actual: {json}"
            );
        }
    }

    #[test]
    fn launcher_config_new_validates_moat_devshell_name() {
        let error = LauncherConfig::new(
            "my.moat".to_owned(),
            MoatDevShellFingerprint::Empty,
            Vec::new(),
        )
        .expect_err("invalid moat devshell name must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: moatDevShellName must be a devshell name matching \"[A-Za-z_][A-Za-z0-9_'-]*\" or a project-root-relative selector starting with './' and optionally ending with '#<name>', where <name> matches the same pattern",
            "direct validation must render a structured launcher configuration failure"
        );
    }

    #[test]
    fn launcher_config_round_trips_through_project_local_file() {
        let temp = TempProject::new("round-trip");
        let config = LauncherConfig::new(
            "my-moat".to_owned(),
            active("fingerprint"),
            vec!["b.lock".to_owned(), "a.lock".to_owned()],
        )
        .expect("test configuration should be valid");
        let expected_json = config.to_json().expect("configuration should serialize");

        config
            .write_to_project_root(&temp.path)
            .expect("launcher configuration should be written");

        let path = launcher_config_path(&temp.path);
        assert_eq!(
            fs::read_to_string(&path).expect("launcher configuration file should be readable"),
            expected_json,
            "input: {config:?}; expected: written JSON at {}; actual differs",
            path.display()
        );
        assert_eq!(
            LauncherConfig::load(&temp.path)
                .expect("written launcher configuration should load")
                .to_json()
                .expect("loaded configuration should serialize"),
            expected_json,
            "input: {config:?}; expected: loaded configuration to round-trip through {}",
            path.display()
        );
        let mut entries: Vec<String> = fs::read_dir(temp.path.join(crate::MOAT_DIR))
            .expect("moat directory should be readable")
            .map(|entry| {
                entry
                    .expect("moat directory entry should be readable")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![".gitignore".to_owned(), "launcher-config.json".to_owned()],
            "input: project root {}; expected: only gitignore and launcher configuration after atomic publish; actual entries: {entries:?}",
            temp.path.display()
        );
    }

    #[test]
    fn launcher_config_reports_file_oriented_read_and_validation_errors() {
        let temp = TempProject::new("errors");
        let path = launcher_config_path(&temp.path);

        let missing = LauncherConfig::load(&temp.path).expect_err("missing file must fail");
        assert!(
            missing.to_string().starts_with(&format!(
                "cannot read launcher configuration file {}: ",
                quote(path.display())
            )),
            "input: missing {}; expected: file-oriented read failure; actual: {missing}",
            path.display()
        );

        fs::create_dir_all(temp.path.join(crate::MOAT_DIR))
            .expect("moat directory should be creatable");
        fs::write(&path, b"{").expect("malformed launcher configuration should be writable");
        let malformed = LauncherConfig::load(&temp.path).expect_err("malformed file must fail");
        assert!(
            malformed.to_string().starts_with(&format!(
                "invalid launcher configuration file {}: ",
                quote(path.display())
            )),
            "input: malformed {}; expected: file-oriented validation failure; actual: {malformed}",
            path.display()
        );
        assert!(
            !malformed.to_string().contains("environment variable"),
            "input: malformed {}; expected: file-oriented failure without environment wording; actual: {malformed}",
            path.display()
        );
    }

    struct TempProject {
        path: std::path::PathBuf,
    }

    impl TempProject {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let base = std::env::temp_dir();
            for _ in 0..1_000 {
                let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = base.join(format!(
                    "nix-moat-launcher-config-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("failed to create temp project root: {error}"),
                }
            }
            panic!("failed to create unique temp project root");
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
