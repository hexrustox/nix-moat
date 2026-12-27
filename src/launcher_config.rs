//! Shared strict JSON configuration for `moat-launcher`.

use serde::{Deserialize, Deserializer, Serialize};

use crate::config_json;
use crate::devshell_name::MoatDevShellSelector;
use crate::failure::{Detail, Failure, quote};
use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;

/// Environment variable carrying the moat launcher configuration.
pub const LAUNCHER_CONFIG_ENV: &str = "NIX_MOAT_LAUNCHER_CONFIG";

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

    /// Strictly parses launcher configuration JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns an error naming [`LAUNCHER_CONFIG_ENV`] when the input is not
    /// valid UTF-8, is malformed JSON, has unknown, missing, duplicate, or
    /// wrongly typed fields, has trailing data, or violates a string constraint.
    pub fn parse(value: &[u8]) -> Result<Self, Failure> {
        config_json::parse(LAUNCHER_CONFIG_ENV, value)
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

    use super::{LAUNCHER_CONFIG_ENV, LauncherConfig};
    use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;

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
            LauncherConfig::parse(json.as_bytes()).expect("serialized configuration should parse"),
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
            LauncherConfig::parse(json.as_bytes()).expect("serialized configuration should parse"),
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
            let error = LauncherConfig::parse(json.as_bytes())
                .expect_err("legacy fingerprint shapes must be rejected");
            assert!(
                error.to_string().starts_with(&format!(
                    "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
                )),
                "legacy shape must render one environment-variable summary; actual: {error}"
            );
        }
    }

    #[test]
    fn launcher_config_rejects_old_fingerprint_field_name() {
        let error = LauncherConfig::parse(
            br#"{"watchFilesFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#,
        )
        .expect_err("old fingerprint field name must be rejected");
        let message = error.to_string();

        assert!(
            message.starts_with(&format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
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
            let error = LauncherConfig::parse(value.as_bytes()).expect_err(label);
            let detail = format!("missing field '{field}'");

            assert_eq!(
                error.to_string(),
                format!("invalid environment variable {LAUNCHER_CONFIG_ENV}: {detail}"),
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
            let error = LauncherConfig::parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            let cause = error
                .source()
                .expect("parse failure must expose its cause")
                .to_string();

            assert!(
                message.starts_with(&format!(
                    "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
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
        let error = LauncherConfig::parse(
            br#"{"moatDevShellFingerprint":{"state":"empty"},"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
        )
        .expect_err("empty fingerprint with watch files must be rejected");

        assert_eq!(
            error.to_string(),
            format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: moatDevShellFingerprint must be active when watchFiles is non-empty"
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
            let error = LauncherConfig::parse(value.as_bytes()).expect_err(label);
            let summary =
                format!("invalid environment variable {LAUNCHER_CONFIG_ENV}: {expected_cause}");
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
            let error = LauncherConfig::parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            assert!(
                message.starts_with(&format!(
                    "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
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
            let config = LauncherConfig::parse(value.as_bytes())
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
        for (configured, canonical) in [
            ("./", "default"),
            ("./#default", "default"),
            ("./#moat", "moat"),
            ("./#my-moat", "my-moat"),
        ] {
            let value = format!(
                r#"{{"moatDevShellFingerprint":{{"state":"empty"}},"watchFiles":[],"moatDevShellName":"{configured}"}}"#
            );
            let config = LauncherConfig::parse(value.as_bytes()).unwrap_or_else(|error| {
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
        for (configured, canonical) in [
            ("./sub", "./sub"),
            ("./sub#default", "./sub"),
            ("./sub/", "./sub"),
            ("./sub/.", "./sub"),
            ("./a/../sub", "./sub"),
            ("./sub#moat", "./sub#moat"),
        ] {
            let value = format!(
                r#"{{"moatDevShellFingerprint":{{"state":"empty"}},"watchFiles":[],"moatDevShellName":"{configured}"}}"#
            );
            let config = LauncherConfig::parse(value.as_bytes()).unwrap_or_else(|error| {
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
}
