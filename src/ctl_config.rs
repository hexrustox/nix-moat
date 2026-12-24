//! Strict JSON lifecycle configuration consumed by `moat-ctl`.

use serde::Deserialize;

use crate::devshell_name::{MOAT_DEVSHELL_NAME_FIELD, validate_devshell_name};
use crate::failure::{Detail, Failure};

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
    moat_dev_shell_name: String,
    podman_create_options: Vec<String>,
}

impl CtlConfig {
    /// Creates a validated lifecycle configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when any required string field or list entry is empty
    /// or when the moat devshell name is invalid.
    pub fn new(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        podman_create_options: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::from_fields(
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            podman_create_options,
        )
        .map_err(|detail| Failure::invalid("control configuration").cause(detail))
    }

    fn from_fields(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        podman_create_options: Vec<String>,
    ) -> Result<Self, Detail> {
        ensure_non_empty("imageRef", &image_ref)?;
        ensure_non_empty("imagePath", &image_path)?;
        ensure_non_empty("imageDrv", &image_drv)?;
        ensure_non_empty_entries("watchFiles", &watch_files)?;
        validate_devshell_name(MOAT_DEVSHELL_NAME_FIELD, &moat_dev_shell_name)?;
        ensure_non_empty_entries("podmanCreateOptions", &podman_create_options)?;
        Ok(Self {
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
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

    /// Returns the configured moat devshell flake output name.
    #[must_use]
    pub fn moat_dev_shell_name(&self) -> &str {
        &self.moat_dev_shell_name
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
    pub fn parse(value: &[u8]) -> Result<Self, Failure> {
        let text = std::str::from_utf8(value)
            .map_err(|_| invalid_environment_variable(Detail::new("value is not valid UTF-8")))?;
        serde_json::from_str(text)
            .map_err(|error| invalid_environment_variable(Detail::new(error.to_string())))
    }
}

fn invalid_environment_variable(cause: Detail) -> Failure {
    Failure::invalid(format!("environment variable {CTL_CONFIG_ENV}")).cause(cause)
}

fn ensure_non_empty(field: &str, value: &str) -> Result<(), Detail> {
    if value.is_empty() {
        Err(Detail::new(format!("{field} must be a non-empty string")))
    } else {
        Ok(())
    }
}

fn ensure_non_empty_entries(field: &str, values: &[String]) -> Result<(), Detail> {
    if values.iter().any(String::is_empty) {
        Err(Detail::new(format!(
            "{field} entries must be non-empty strings"
        )))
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
    moat_dev_shell_name: String,
    podman_create_options: Vec<String>,
}

impl TryFrom<RawCtlConfig> for CtlConfig {
    type Error = Detail;

    fn try_from(raw: RawCtlConfig) -> Result<Self, Self::Error> {
        Self::from_fields(
            raw.image_ref,
            raw.image_path,
            raw.image_drv,
            raw.watch_files,
            raw.moat_dev_shell_name,
            raw.podman_create_options,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{CTL_CONFIG_ENV, CtlConfig};

    const VALID_CONFIG_JSON: &str = r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[]}"#;

    #[test]
    fn parse_reports_one_environment_summary_and_validation_cause() {
        let error = CtlConfig::parse(
            br#"{"imageRef":"","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[]}"#,
        )
        .expect_err("empty imageRef must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid environment variable NIX_MOAT_CTL_CONFIG: imageRef must be a non-empty string",
            "invalid control configuration must render one environment summary and one validation cause"
        );
        assert_eq!(
            error
                .source()
                .expect("validation failure must expose its cause")
                .to_string(),
            "imageRef must be a non-empty string",
            "validation cause must be exposed as the failure source"
        );
    }

    #[test]
    fn parse_reports_non_utf8_value_as_environment_variable_cause() {
        let error = CtlConfig::parse(b"{\"imageRef\":\"\xff\"}")
            .expect_err("non-UTF-8 configuration must be rejected");

        assert_eq!(
            error.to_string(),
            format!("invalid environment variable {CTL_CONFIG_ENV}: value is not valid UTF-8"),
            "non-UTF-8 value must render one environment summary and one parse cause"
        );
    }

    #[test]
    fn parse_rejects_strict_moat_devshell_name_field_contracts() {
        let invalid_cases = [
            (
                "missing field",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "duplicate field",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","moatDevShellName":"moat","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "unknown field",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"extra":true}"#.to_owned(),
                "extra",
            ),
            (
                "wrong type",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":1,"podmanCreateOptions":[]}"#.to_owned(),
                "expected a string",
            ),
            (
                "empty name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my.moat","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my moat","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat#shell","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\"shell","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\nshell","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"1moat","podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
        ];

        for (label, value, expected_detail) in invalid_cases {
            let error = CtlConfig::parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            assert!(
                message.starts_with("invalid environment variable NIX_MOAT_CTL_CONFIG: "),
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
    fn parse_accepts_valid_moat_devshell_name_variants() {
        for name in ["moat", "my-moat", "dev_shell", "moat's"] {
            let value = VALID_CONFIG_JSON.replace("\"moat\"", &format!("\"{name}\""));
            let config = CtlConfig::parse(value.as_bytes())
                .unwrap_or_else(|error| panic!("name {name:?} must be accepted: {error}"));
            assert_eq!(
                config.moat_dev_shell_name(),
                name,
                "parsed configuration must preserve the moat devshell name {name:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_non_utf8_moat_devshell_name_value() {
        let error = CtlConfig::parse(
            b"{\"imageRef\":\"image\",\"imagePath\":\"/nix/store/image\",\"imageDrv\":\"/nix/store/image.drv\",\"watchFiles\":[],\"moatDevShellName\":\"\xff\",\"podmanCreateOptions\":[]}",
        )
        .expect_err("non-UTF-8 moatDevShellName must be rejected");

        assert_eq!(
            error.to_string(),
            format!("invalid environment variable {CTL_CONFIG_ENV}: value is not valid UTF-8"),
            "non-UTF-8 value must render one environment summary and one parse cause"
        );
    }

    #[test]
    fn new_returns_structured_validation_failure() {
        let error = CtlConfig::new(
            "image".to_owned(),
            "/nix/store/image".to_owned(),
            "/nix/store/image.drv".to_owned(),
            vec![String::new()],
            "moat".to_owned(),
            Vec::new(),
        )
        .expect_err("empty watch file entry must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid control configuration: watchFiles entries must be non-empty strings",
            "direct validation must render a structured configuration failure"
        );
    }

    #[test]
    fn new_validates_moat_devshell_name() {
        let error = CtlConfig::new(
            "image".to_owned(),
            "/nix/store/image".to_owned(),
            "/nix/store/image.drv".to_owned(),
            Vec::new(),
            "my.moat".to_owned(),
            Vec::new(),
        )
        .expect_err("invalid moat devshell name must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid control configuration: moatDevShellName must match [A-Za-z_][A-Za-z0-9_'-]*",
            "direct validation must render a structured configuration failure"
        );
    }
}
