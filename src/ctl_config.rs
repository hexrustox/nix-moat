//! Strict JSON lifecycle configuration consumed by `moat-ctl`.

use serde::Deserialize;

/// Environment variable carrying the host lifecycle-manager configuration.
pub const CTL_CONFIG_ENV: &str = "NIX_MOAT_CTL_CONFIG";

/// Validated lifecycle configuration exported by the host devshell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawCtlConfig")]
pub struct CtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    podman_create_options: Vec<String>,
}

impl CtlConfig {
    /// Creates a validated lifecycle configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when any required string field or list entry is empty.
    pub fn new(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        podman_create_options: Vec<String>,
    ) -> Result<Self, String> {
        ensure_non_empty("imageRef", &image_ref)?;
        ensure_non_empty("imagePath", &image_path)?;
        ensure_non_empty("imageDrv", &image_drv)?;
        ensure_non_empty_entries("watchFiles", &watch_files)?;
        ensure_non_empty_entries("podmanCreateOptions", &podman_create_options)?;
        Ok(Self {
            image_ref,
            image_path,
            image_drv,
            watch_files,
            podman_create_options,
        })
    }

    /// Returns the configured image reference.
    #[must_use]
    pub fn image_ref(&self) -> &str {
        &self.image_ref
    }

    /// Returns the configured image store path.
    #[must_use]
    pub fn image_path(&self) -> &str {
        &self.image_path
    }

    /// Returns the configured image derivation path.
    #[must_use]
    pub fn image_drv(&self) -> &str {
        &self.image_drv
    }

    /// Returns the configured watch files in their original order.
    #[must_use]
    pub fn watch_files(&self) -> &[String] {
        &self.watch_files
    }

    /// Returns the configured Podman creation options in their original order.
    #[must_use]
    pub fn podman_create_options(&self) -> &[String] {
        &self.podman_create_options
    }

    /// Strictly parses lifecycle configuration JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns an error naming [`CTL_CONFIG_ENV`] when the input is not valid
    /// UTF-8, is malformed JSON, has unknown, missing, duplicate, or wrongly
    /// typed fields, has trailing data, or violates a string constraint.
    pub fn parse(value: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(value)
            .map_err(|_| format!("{CTL_CONFIG_ENV} must be valid UTF-8"))?;
        serde_json::from_str(text).map_err(|error| format!("invalid {CTL_CONFIG_ENV}: {error}"))
    }
}

fn ensure_non_empty(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        Err(format!("{field} must be a non-empty string"))
    } else {
        Ok(())
    }
}

fn ensure_non_empty_entries(field: &str, values: &[String]) -> Result<(), String> {
    if values.iter().any(String::is_empty) {
        Err(format!("{field} entries must be non-empty strings"))
    } else {
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawCtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    podman_create_options: Vec<String>,
}

impl TryFrom<RawCtlConfig> for CtlConfig {
    type Error = String;

    fn try_from(raw: RawCtlConfig) -> Result<Self, Self::Error> {
        Self::new(
            raw.image_ref,
            raw.image_path,
            raw.image_drv,
            raw.watch_files,
            raw.podman_create_options,
        )
    }
}
