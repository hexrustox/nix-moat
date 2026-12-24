//! Shared strict JSON configuration for `moat-launcher`.

use serde::{Deserialize, Serialize};

use crate::devshell_name::validate_devshell_name;
use crate::failure::{Detail, Failure};

/// Environment variable carrying the moat launcher configuration.
pub const LAUNCHER_CONFIG_ENV: &str = "NIX_MOAT_LAUNCHER_CONFIG";

/// Validated launcher configuration shared by `moat-ctl` and `moat-launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawLauncherConfig")]
pub struct LauncherConfig {
    moat_dev_shell_fingerprint: Option<String>,
    watch_files: Vec<String>,
    moat_dev_shell_name: String,
}

impl LauncherConfig {
    /// Creates a validated launcher configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when `moat_dev_shell_fingerprint` is `None` with non-empty
    /// watch files, when it is `Some` with empty watch files or is empty or
    /// contains a CR or LF, when any watch-file entry is empty, or when the
    /// moat devshell name is invalid.
    pub fn new(
        moat_dev_shell_name: String,
        moat_dev_shell_fingerprint: Option<String>,
        watch_files: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::from_fields(moat_dev_shell_name, moat_dev_shell_fingerprint, watch_files)
            .map_err(|detail| Failure::invalid("launcher configuration").cause(detail))
    }

    fn from_fields(
        moat_dev_shell_name: String,
        moat_dev_shell_fingerprint: Option<String>,
        watch_files: Vec<String>,
    ) -> Result<Self, Detail> {
        if watch_files.iter().any(String::is_empty) {
            return Err(Detail::new("watchFiles entries must be non-empty strings"));
        }
        match (&moat_dev_shell_fingerprint, watch_files.is_empty()) {
            (None, true) => {}
            (None, false) => {
                return Err(Detail::new(
                    "moatDevShellFingerprint must be null only when watchFiles is empty",
                ));
            }
            (Some(fingerprint), false) => {
                if fingerprint.is_empty() || fingerprint.contains(['\r', '\n']) {
                    return Err(Detail::new(
                        "moatDevShellFingerprint must be a non-empty single-line string without CR or LF",
                    ));
                }
            }
            (Some(_), true) => {
                return Err(Detail::new(
                    "moatDevShellFingerprint must be null when watchFiles is empty",
                ));
            }
        }
        validate_devshell_name(&moat_dev_shell_name)?;
        Ok(Self {
            moat_dev_shell_fingerprint,
            watch_files,
            moat_dev_shell_name,
        })
    }

    /// Returns the authoritative moat devshell fingerprint, or `None` when no
    /// watch files are configured.
    #[must_use]
    pub fn moat_dev_shell_fingerprint(&self) -> Option<&str> {
        self.moat_dev_shell_fingerprint.as_deref()
    }

    /// Returns the configured watch files in their original order.
    #[must_use]
    pub fn watch_files(&self) -> &[String] {
        &self.watch_files
    }

    /// Returns the configured moat devshell flake output name.
    #[must_use]
    pub fn moat_dev_shell_name(&self) -> &str {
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
        let text = std::str::from_utf8(value)
            .map_err(|_| invalid_environment_variable(Detail::new("value is not valid UTF-8")))?;
        serde_json::from_str(text)
            .map_err(|error| invalid_environment_variable(Detail::new(error.to_string())))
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

fn invalid_environment_variable(cause: Detail) -> Failure {
    Failure::invalid(format!("environment variable {LAUNCHER_CONFIG_ENV}")).cause(cause)
}

struct RawLauncherConfig {
    moat_dev_shell_fingerprint: Option<String>,
    watch_files: Vec<String>,
    moat_dev_shell_name: String,
}

impl<'de> Deserialize<'de> for RawLauncherConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use std::fmt::{self, Formatter};

        use serde::de::{self, MapAccess, Visitor};

        const FIELDS: &[&str] = &["moatDevShellFingerprint", "watchFiles", "moatDevShellName"];

        struct RawLauncherConfigVisitor;

        impl<'de> Visitor<'de> for RawLauncherConfigVisitor {
            type Value = RawLauncherConfig;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("launcher configuration JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut moat_dev_shell_fingerprint: Option<Option<String>> = None;
                let mut watch_files: Option<Vec<String>> = None;
                let mut moat_dev_shell_name: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "moatDevShellFingerprint" => {
                            if moat_dev_shell_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("moatDevShellFingerprint"));
                            }
                            moat_dev_shell_fingerprint = Some(map.next_value()?);
                        }
                        "watchFiles" => {
                            if watch_files.is_some() {
                                return Err(de::Error::duplicate_field("watchFiles"));
                            }
                            watch_files = Some(map.next_value()?);
                        }
                        "moatDevShellName" => {
                            if moat_dev_shell_name.is_some() {
                                return Err(de::Error::duplicate_field("moatDevShellName"));
                            }
                            moat_dev_shell_name = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, FIELDS)),
                    }
                }
                let moat_dev_shell_fingerprint = moat_dev_shell_fingerprint
                    .ok_or_else(|| de::Error::missing_field("moatDevShellFingerprint"))?;
                let watch_files =
                    watch_files.ok_or_else(|| de::Error::missing_field("watchFiles"))?;
                let moat_dev_shell_name = moat_dev_shell_name
                    .ok_or_else(|| de::Error::missing_field("moatDevShellName"))?;
                Ok(RawLauncherConfig {
                    moat_dev_shell_fingerprint,
                    watch_files,
                    moat_dev_shell_name,
                })
            }
        }

        deserializer.deserialize_map(RawLauncherConfigVisitor)
    }
}

impl TryFrom<RawLauncherConfig> for LauncherConfig {
    type Error = Detail;

    fn try_from(raw: RawLauncherConfig) -> Result<Self, Self::Error> {
        Self::from_fields(
            raw.moat_dev_shell_name,
            raw.moat_dev_shell_fingerprint,
            raw.watch_files,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{LAUNCHER_CONFIG_ENV, LauncherConfig};

    #[test]
    fn launcher_config_round_trips_through_json() {
        let config = LauncherConfig::new(
            "my-moat".to_owned(),
            Some("fingerprint".to_owned()),
            vec!["flake.lock".to_owned()],
        )
        .expect("test configuration should be valid");

        let json = config
            .to_json()
            .expect("test configuration should serialize");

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
    fn launcher_config_round_trips_null_fingerprint_without_watch_files() {
        let config = LauncherConfig::new("moat".to_owned(), None, Vec::new())
            .expect("configuration without watch files should be valid");

        let json = config
            .to_json()
            .expect("configuration should serialize with a null fingerprint");

        assert_eq!(
            json, r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#,
            "None must serialize as an explicit null fingerprint with the moat devshell name"
        );
        assert_eq!(
            LauncherConfig::parse(json.as_bytes()).expect("serialized configuration should parse"),
            config
        );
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
    fn launcher_config_rejects_missing_fingerprint_field() {
        let error = LauncherConfig::parse(br#"{"watchFiles":[],"moatDevShellName":"moat"}"#)
            .expect_err("missing fingerprint field must be rejected");
        let message = error.to_string();

        assert!(
            message.starts_with(&format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
            )),
            "parse failure must render one environment-variable summary; actual: {message:?}"
        );
        assert!(
            message.contains("moatDevShellFingerprint"),
            "parse cause should name the missing field; actual: {message:?}"
        );
        assert!(
            error
                .source()
                .expect("parse failure must expose its cause")
                .to_string()
                .contains("moatDevShellFingerprint"),
            "parse cause must be exposed as the failure source"
        );
    }

    #[test]
    fn launcher_config_parse_reports_validation_as_single_cause() {
        let error = LauncherConfig::parse(
            br#"{"moatDevShellFingerprint":null,"watchFiles":["flake.lock"],"moatDevShellName":"moat"}"#,
        )
        .expect_err("null fingerprint with watch files must be rejected");

        assert_eq!(
            error.to_string(),
            format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: moatDevShellFingerprint must be null only when watchFiles is empty"
            ),
            "validation error must render one environment summary and one validation cause"
        );
        assert_eq!(
            error
                .source()
                .expect("validation failure must expose its cause")
                .to_string(),
            "moatDevShellFingerprint must be null only when watchFiles is empty",
            "validation cause must be exposed as the failure source"
        );
    }

    #[test]
    fn launcher_config_rejects_mismatched_fingerprint_and_watch_files() {
        let error = LauncherConfig::new("moat".to_owned(), None, vec!["flake.lock".to_owned()])
            .expect_err("None must be rejected when watch files are configured");
        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: moatDevShellFingerprint must be null only when watchFiles is empty",
            "direct validation must render a structured launcher configuration failure"
        );
        assert!(
            LauncherConfig::new(
                "moat".to_owned(),
                Some("fingerprint".to_owned()),
                Vec::new()
            )
            .is_err(),
            "a digest must be rejected when no watch files are configured"
        );
    }

    #[test]
    fn launcher_config_parse_reports_non_utf8_value_as_environment_variable_cause() {
        let error = LauncherConfig::parse(b"{\"moatDevShellFingerprint\":\"\xff\"}")
            .expect_err("non-UTF-8 configuration must be rejected");

        assert_eq!(
            error.to_string(),
            format!("invalid environment variable {LAUNCHER_CONFIG_ENV}: value is not valid UTF-8"),
            "non-UTF-8 value must render one environment summary and one parse cause"
        );
    }

    #[test]
    fn launcher_config_rejects_strict_moat_devshell_name_field_contracts() {
        let invalid_cases = [
            (
                "missing field",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "duplicate field",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat","moatDevShellName":"moat"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "unknown field",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat","extra":true}"#.to_owned(),
                "extra",
            ),
            (
                "wrong type",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":1}"#.to_owned(),
                "expected a string",
            ),
            (
                "empty name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":""}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"my.moat"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"my moat"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat#shell"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat\"shell"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat\nshell"}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"1moat"}"#.to_owned(),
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
                r#"{{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"{name}"}}"#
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
    fn launcher_config_parse_rejects_non_utf8_moat_devshell_name_value() {
        let error = LauncherConfig::parse(
            b"{\"moatDevShellFingerprint\":null,\"watchFiles\":[],\"moatDevShellName\":\"\xff\"}",
        )
        .expect_err("non-UTF-8 moatDevShellName must be rejected");

        assert_eq!(
            error.to_string(),
            format!("invalid environment variable {LAUNCHER_CONFIG_ENV}: value is not valid UTF-8"),
            "non-UTF-8 value must render one environment summary and one parse cause"
        );
    }

    #[test]
    fn launcher_config_new_validates_moat_devshell_name() {
        let error = LauncherConfig::new("my.moat".to_owned(), None, Vec::new())
            .expect_err("invalid moat devshell name must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: moatDevShellName must match [A-Za-z_][A-Za-z0-9_'-]*",
            "direct validation must render a structured launcher configuration failure"
        );
    }
}
