//! Shared strict JSON configuration for `moat-launcher`.

use serde::{Deserialize, Serialize};

use crate::failure::{Detail, Failure, quote};

/// Environment variable carrying the moat launcher configuration.
pub const LAUNCHER_CONFIG_ENV: &str = "NIX_MOAT_LAUNCHER_CONFIG";

/// Validated launcher configuration shared by `moat-ctl` and `moat-launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawLauncherConfig")]
pub struct LauncherConfig {
    watch_files_fingerprint: Option<String>,
    watch_files: Vec<String>,
}

impl LauncherConfig {
    /// Creates a validated launcher configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when `watch_files_fingerprint` is `None` with non-empty
    /// watch files, when it is `Some` with empty watch files or is empty or
    /// contains a CR or LF, or when any watch-file entry is empty.
    pub fn new(
        watch_files_fingerprint: Option<String>,
        watch_files: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::from_fields(watch_files_fingerprint, watch_files)
            .map_err(|detail| Failure::invalid("launcher configuration").cause(detail))
    }

    fn from_fields(
        watch_files_fingerprint: Option<String>,
        watch_files: Vec<String>,
    ) -> Result<Self, Detail> {
        if watch_files.iter().any(String::is_empty) {
            return Err(Detail::new("watchFiles entries must be non-empty strings"));
        }
        match (&watch_files_fingerprint, watch_files.is_empty()) {
            (None, true) => {}
            (None, false) => {
                return Err(Detail::new(
                    "watchFilesFingerprint must be null only when watchFiles is empty",
                ));
            }
            (Some(fingerprint), false) => {
                if fingerprint.is_empty() || fingerprint.contains(['\r', '\n']) {
                    return Err(Detail::new(
                        "watchFilesFingerprint must be a non-empty single-line string without CR or LF",
                    ));
                }
            }
            (Some(_), true) => {
                return Err(Detail::new(
                    "watchFilesFingerprint must be null when watchFiles is empty",
                ));
            }
        }
        Ok(Self {
            watch_files_fingerprint,
            watch_files,
        })
    }

    /// Returns the authoritative watch-files fingerprint, or `None` when no
    /// watch files are configured.
    #[must_use]
    pub fn watch_files_fingerprint(&self) -> Option<&str> {
        self.watch_files_fingerprint.as_deref()
    }

    /// Returns the configured watch files in their original order.
    #[must_use]
    pub fn watch_files(&self) -> &[String] {
        &self.watch_files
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
        serde_json::to_string(self).map_err(|error| {
            Failure::cannot(
                "serialize",
                format!("{} configuration", quote(LAUNCHER_CONFIG_ENV)),
            )
            .cause(error)
        })
    }
}

fn invalid_environment_variable(cause: Detail) -> Failure {
    Failure::invalid(format!("environment variable {LAUNCHER_CONFIG_ENV}")).cause(cause)
}

struct RawLauncherConfig {
    watch_files_fingerprint: Option<String>,
    watch_files: Vec<String>,
}

impl<'de> Deserialize<'de> for RawLauncherConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use std::fmt::{self, Formatter};

        use serde::de::{self, MapAccess, Visitor};

        const FIELDS: &[&str] = &["watchFilesFingerprint", "watchFiles"];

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
                let mut watch_files_fingerprint: Option<Option<String>> = None;
                let mut watch_files: Option<Vec<String>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "watchFilesFingerprint" => {
                            if watch_files_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("watchFilesFingerprint"));
                            }
                            watch_files_fingerprint = Some(map.next_value()?);
                        }
                        "watchFiles" => {
                            if watch_files.is_some() {
                                return Err(de::Error::duplicate_field("watchFiles"));
                            }
                            watch_files = Some(map.next_value()?);
                        }
                        _ => return Err(de::Error::unknown_field(&key, FIELDS)),
                    }
                }
                let watch_files_fingerprint = watch_files_fingerprint
                    .ok_or_else(|| de::Error::missing_field("watchFilesFingerprint"))?;
                let watch_files =
                    watch_files.ok_or_else(|| de::Error::missing_field("watchFiles"))?;
                Ok(RawLauncherConfig {
                    watch_files_fingerprint,
                    watch_files,
                })
            }
        }

        deserializer.deserialize_map(RawLauncherConfigVisitor)
    }
}

impl TryFrom<RawLauncherConfig> for LauncherConfig {
    type Error = Detail;

    fn try_from(raw: RawLauncherConfig) -> Result<Self, Self::Error> {
        Self::from_fields(raw.watch_files_fingerprint, raw.watch_files)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{LAUNCHER_CONFIG_ENV, LauncherConfig};

    #[test]
    fn launcher_config_round_trips_through_json() {
        let config = LauncherConfig::new(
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
    }

    #[test]
    fn launcher_config_round_trips_null_fingerprint_without_watch_files() {
        let config = LauncherConfig::new(None, Vec::new())
            .expect("configuration without watch files should be valid");

        let json = config
            .to_json()
            .expect("configuration should serialize with a null fingerprint");

        assert_eq!(
            json, r#"{"watchFilesFingerprint":null,"watchFiles":[]}"#,
            "None must serialize as an explicit null fingerprint"
        );
        assert_eq!(
            LauncherConfig::parse(json.as_bytes()).expect("serialized configuration should parse"),
            config
        );
    }

    #[test]
    fn launcher_config_rejects_missing_fingerprint_field() {
        let error = LauncherConfig::parse(br#"{"watchFiles":[]}"#)
            .expect_err("missing fingerprint field must be rejected");
        let message = error.to_string();

        assert!(
            message.starts_with(&format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: "
            )),
            "parse failure must render one environment-variable summary; actual: {message:?}"
        );
        assert!(
            message.contains("watchFilesFingerprint"),
            "parse cause should name the missing field; actual: {message:?}"
        );
        assert!(
            error
                .source()
                .expect("parse failure must expose its cause")
                .to_string()
                .contains("watchFilesFingerprint"),
            "parse cause must be exposed as the failure source"
        );
    }

    #[test]
    fn launcher_config_parse_reports_validation_as_single_cause() {
        let error =
            LauncherConfig::parse(br#"{"watchFilesFingerprint":null,"watchFiles":["flake.lock"]}"#)
                .expect_err("null fingerprint with watch files must be rejected");

        assert_eq!(
            error.to_string(),
            format!(
                "invalid environment variable {LAUNCHER_CONFIG_ENV}: watchFilesFingerprint must be null only when watchFiles is empty"
            ),
            "validation error must render one environment summary and one validation cause"
        );
        assert_eq!(
            error
                .source()
                .expect("validation failure must expose its cause")
                .to_string(),
            "watchFilesFingerprint must be null only when watchFiles is empty",
            "validation cause must be exposed as the failure source"
        );
    }

    #[test]
    fn launcher_config_rejects_mismatched_fingerprint_and_watch_files() {
        let error = LauncherConfig::new(None, vec!["flake.lock".to_owned()])
            .expect_err("None must be rejected when watch files are configured");
        assert_eq!(
            error.to_string(),
            "invalid launcher configuration: watchFilesFingerprint must be null only when watchFiles is empty",
            "direct validation must render a structured launcher configuration failure"
        );
        assert!(
            LauncherConfig::new(Some("fingerprint".to_owned()), Vec::new()).is_err(),
            "a digest must be rejected when no watch files are configured"
        );
    }

    #[test]
    fn launcher_config_parse_reports_non_utf8_value_as_environment_variable_cause() {
        let error = LauncherConfig::parse(b"{\"watchFilesFingerprint\":\"\xff\"}")
            .expect_err("non-UTF-8 configuration must be rejected");

        assert_eq!(
            error.to_string(),
            format!("invalid environment variable {LAUNCHER_CONFIG_ENV}: value is not valid UTF-8"),
            "non-UTF-8 value must render one environment summary and one parse cause"
        );
    }
}
