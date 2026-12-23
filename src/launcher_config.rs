//! Shared strict JSON configuration for `moat-launcher`.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Environment variable carrying the moat launcher configuration.
pub const LAUNCHER_CONFIG_ENV: &str = "NIX_MOAT_LAUNCHER_CONFIG";

/// Validated launcher configuration shared by `moat-ctl` and `moat-launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherConfig {
    watch_files_fingerprint: String,
    watch_files: Vec<String>,
}

impl LauncherConfig {
    /// Creates a validated launcher configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the fingerprint is empty or contains a CR or LF,
    /// or when any watch-file entry is empty.
    pub fn new(watch_files_fingerprint: String, watch_files: Vec<String>) -> Result<Self, String> {
        if watch_files_fingerprint.is_empty() || watch_files_fingerprint.contains(['\r', '\n']) {
            return Err(
                "watchFilesFingerprint must be a non-empty single-line string without CR or LF"
                    .to_owned(),
            );
        }
        if watch_files.iter().any(String::is_empty) {
            return Err("watchFiles entries must be non-empty strings".to_owned());
        }
        Ok(Self {
            watch_files_fingerprint,
            watch_files,
        })
    }

    /// Returns the authoritative watch-files fingerprint.
    #[must_use]
    pub fn watch_files_fingerprint(&self) -> &str {
        &self.watch_files_fingerprint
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
    pub fn parse(value: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(value)
            .map_err(|_| format!("{LAUNCHER_CONFIG_ENV} must be valid UTF-8"))?;
        serde_json::from_str(text)
            .map_err(|error| format!("invalid {LAUNCHER_CONFIG_ENV}: {error}"))
    }

    /// Serializes this configuration to strict JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when JSON serialization fails.
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self)
            .map_err(|error| format!("failed to serialize {LAUNCHER_CONFIG_ENV}: {error}"))
    }
}

impl<'de> Deserialize<'de> for LauncherConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "camelCase")]
        enum Field {
            WatchFilesFingerprint,
            WatchFiles,
        }

        struct LauncherConfigVisitor;

        impl<'de> Visitor<'de> for LauncherConfigVisitor {
            type Value = LauncherConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .write_str("a JSON object with watchFilesFingerprint and watchFiles fields")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut watch_files_fingerprint: Option<String> = None;
                let mut watch_files: Option<Vec<String>> = None;
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::WatchFilesFingerprint => {
                            if watch_files_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("watchFilesFingerprint"));
                            }
                            let value = map.next_value::<String>().map_err(|error| {
                                de::Error::custom(format!(
                                    "watchFilesFingerprint must be a string: {error}"
                                ))
                            })?;
                            watch_files_fingerprint = Some(value);
                        }
                        Field::WatchFiles => {
                            if watch_files.is_some() {
                                return Err(de::Error::duplicate_field("watchFiles"));
                            }
                            let value = map.next_value::<Vec<String>>().map_err(|error| {
                                de::Error::custom(format!(
                                    "watchFiles must be an array of strings: {error}"
                                ))
                            })?;
                            watch_files = Some(value);
                        }
                    }
                }
                let watch_files_fingerprint = watch_files_fingerprint
                    .ok_or_else(|| de::Error::missing_field("watchFilesFingerprint"))?;
                let watch_files =
                    watch_files.ok_or_else(|| de::Error::missing_field("watchFiles"))?;
                LauncherConfig::new(watch_files_fingerprint, watch_files).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_map(LauncherConfigVisitor)
    }
}
