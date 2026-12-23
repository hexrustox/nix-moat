//! Strict JSON lifecycle configuration consumed by `moat-ctl`.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer};

/// Environment variable carrying the host lifecycle-manager configuration.
pub const CTL_CONFIG_ENV: &str = "NIX_MOAT_CTL_CONFIG";

/// Validated lifecycle configuration exported by the host devshell.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl<'de> Deserialize<'de> for CtlConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "camelCase")]
        enum Field {
            ImageRef,
            ImagePath,
            ImageDrv,
            WatchFiles,
            PodmanCreateOptions,
        }

        struct CtlConfigVisitor;

        impl<'de> Visitor<'de> for CtlConfigVisitor {
            type Value = CtlConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a JSON object with imageRef, imagePath, imageDrv, watchFiles, and podmanCreateOptions fields",
                )
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut image_ref: Option<String> = None;
                let mut image_path: Option<String> = None;
                let mut image_drv: Option<String> = None;
                let mut watch_files: Option<Vec<String>> = None;
                let mut podman_create_options: Option<Vec<String>> = None;
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::ImageRef => {
                            if image_ref.is_some() {
                                return Err(de::Error::duplicate_field("imageRef"));
                            }
                            let value = map.next_value::<String>().map_err(|error| {
                                de::Error::custom(format!("imageRef must be a string: {error}"))
                            })?;
                            image_ref = Some(value);
                        }
                        Field::ImagePath => {
                            if image_path.is_some() {
                                return Err(de::Error::duplicate_field("imagePath"));
                            }
                            let value = map.next_value::<String>().map_err(|error| {
                                de::Error::custom(format!("imagePath must be a string: {error}"))
                            })?;
                            image_path = Some(value);
                        }
                        Field::ImageDrv => {
                            if image_drv.is_some() {
                                return Err(de::Error::duplicate_field("imageDrv"));
                            }
                            let value = map.next_value::<String>().map_err(|error| {
                                de::Error::custom(format!("imageDrv must be a string: {error}"))
                            })?;
                            image_drv = Some(value);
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
                        Field::PodmanCreateOptions => {
                            if podman_create_options.is_some() {
                                return Err(de::Error::duplicate_field("podmanCreateOptions"));
                            }
                            let value = map.next_value::<Vec<String>>().map_err(|error| {
                                de::Error::custom(format!(
                                    "podmanCreateOptions must be an array of strings: {error}"
                                ))
                            })?;
                            podman_create_options = Some(value);
                        }
                    }
                }
                let image_ref = image_ref.ok_or_else(|| de::Error::missing_field("imageRef"))?;
                let image_path = image_path.ok_or_else(|| de::Error::missing_field("imagePath"))?;
                let image_drv = image_drv.ok_or_else(|| de::Error::missing_field("imageDrv"))?;
                let watch_files =
                    watch_files.ok_or_else(|| de::Error::missing_field("watchFiles"))?;
                let podman_create_options = podman_create_options
                    .ok_or_else(|| de::Error::missing_field("podmanCreateOptions"))?;
                CtlConfig::new(
                    image_ref,
                    image_path,
                    image_drv,
                    watch_files,
                    podman_create_options,
                )
                .map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_map(CtlConfigVisitor)
    }
}
