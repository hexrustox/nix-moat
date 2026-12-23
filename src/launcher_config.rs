//! Shared strict JSON configuration for `moat-launcher`.

use serde::{Deserialize, Serialize};

/// Environment variable carrying the moat launcher configuration.
pub const LAUNCHER_CONFIG_ENV: &str = "NIX_MOAT_LAUNCHER_CONFIG";

/// Validated launcher configuration shared by `moat-ctl` and `moat-launcher`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawLauncherConfig")]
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawLauncherConfig {
    watch_files_fingerprint: String,
    watch_files: Vec<String>,
}

impl TryFrom<RawLauncherConfig> for LauncherConfig {
    type Error = String;

    fn try_from(raw: RawLauncherConfig) -> Result<Self, Self::Error> {
        Self::new(raw.watch_files_fingerprint, raw.watch_files)
    }
}

#[cfg(test)]
mod tests {
    use super::LauncherConfig;

    #[test]
    fn launcher_config_round_trips_through_json() {
        let config = LauncherConfig::new("fingerprint".to_owned(), vec!["flake.lock".to_owned()])
            .expect("test configuration should be valid");

        let json = config
            .to_json()
            .expect("test configuration should serialize");

        assert_eq!(
            LauncherConfig::parse(json.as_bytes()).expect("serialized configuration should parse"),
            config
        );
    }
}
