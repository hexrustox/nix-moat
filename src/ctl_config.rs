//! Strict JSON lifecycle configuration consumed by `moat-ctl`.

use serde::Deserialize;

use crate::config_json;
use crate::devshell_name::MoatDevShellSelector;
use crate::failure::{Detail, Failure};
use crate::owned_environment::CTL_CONFIG_ENV;

/// Validated lifecycle configuration exported by the host devshell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawCtlConfig")]
pub struct CtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    moat_dev_shell_name: MoatDevShellSelector,
    managed_host_bin_paths: Vec<String>,
    podman_create_options: Vec<String>,
}

impl CtlConfig {
    /// Creates a validated lifecycle configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when any required string field or list entry is empty,
    /// when a managed host `bin` path is not an absolute path or contains `:`,
    /// or when the moat devshell selector is invalid.
    pub fn new(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        managed_host_bin_paths: Vec<String>,
        podman_create_options: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::from_fields(
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            managed_host_bin_paths,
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
        managed_host_bin_paths: Vec<String>,
        podman_create_options: Vec<String>,
    ) -> Result<Self, Detail> {
        ensure_non_empty("imageRef", &image_ref)?;
        ensure_non_empty("imagePath", &image_path)?;
        ensure_non_empty("imageDrv", &image_drv)?;
        ensure_non_empty_entries("watchFiles", &watch_files)?;
        let moat_dev_shell_name = MoatDevShellSelector::parse(moat_dev_shell_name)?;
        ensure_managed_host_bin_paths(&managed_host_bin_paths)?;
        ensure_non_empty_entries("podmanCreateOptions", &podman_create_options)?;
        Ok(Self {
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            managed_host_bin_paths,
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

    /// Returns the canonical configured moat devshell selector.
    #[must_use]
    pub fn moat_dev_shell_name(&self) -> &str {
        self.moat_dev_shell_name.as_str()
    }

    /// Returns the configured managed host `bin` paths in their original order.
    #[must_use]
    pub fn managed_host_bin_paths(&self) -> &[String] {
        &self.managed_host_bin_paths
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
        config_json::parse(CTL_CONFIG_ENV, value)
    }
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

fn ensure_managed_host_bin_paths(values: &[String]) -> Result<(), Detail> {
    for value in values {
        if value.is_empty() {
            return Err(Detail::new(
                "managedHostBinPaths entries must be non-empty strings",
            ));
        }
        if !value.starts_with('/') {
            return Err(Detail::new(
                "managedHostBinPaths entries must be absolute paths",
            ));
        }
        if value.contains(':') {
            return Err(Detail::new(
                "managedHostBinPaths entries must not contain ':'",
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawCtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    moat_dev_shell_name: String,
    managed_host_bin_paths: Vec<String>,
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
            raw.managed_host_bin_paths,
            raw.podman_create_options,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::CtlConfig;
    use crate::test_support::{
        NESTED_SELECTOR_CANONICALIZATION_CASES, ROOT_SELECTOR_CANONICALIZATION_CASES,
    };

    const VALID_CONFIG_JSON: &str = r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","managedHostBinPaths":[],"podmanCreateOptions":[]}"#;

    #[test]
    fn parse_reports_one_environment_summary_and_validation_cause() {
        let error = CtlConfig::parse(
            br#"{"imageRef":"","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","managedHostBinPaths":[],"podmanCreateOptions":[]}"#,
        )
        .expect_err("empty imageRef must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid environment variable __NIX_MOAT_CTL_CONFIG: imageRef must be a non-empty string",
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
    fn parse_accepts_empty_and_preserves_duplicate_managed_host_bin_paths_in_order() {
        let empty = CtlConfig::parse(VALID_CONFIG_JSON.as_bytes())
            .expect("empty managedHostBinPaths must be accepted");
        assert!(
            empty.managed_host_bin_paths().is_empty(),
            "input: managedHostBinPaths []; expected: no managed host bin paths; actual: {:?}",
            empty.managed_host_bin_paths()
        );

        let duplicated = VALID_CONFIG_JSON.replace(
            r#""managedHostBinPaths":[]"#,
            r#""managedHostBinPaths":["/nix/store/second/bin","/nix/store/first/bin","/nix/store/second/bin"]"#,
        );
        let config = CtlConfig::parse(duplicated.as_bytes())
            .expect("duplicate managedHostBinPaths entries must be accepted");
        assert_eq!(
            config.managed_host_bin_paths(),
            [
                "/nix/store/second/bin",
                "/nix/store/first/bin",
                "/nix/store/second/bin"
            ],
            "input: duplicate managedHostBinPaths entries; expected: original declaration order preserved; actual: {:?}",
            config.managed_host_bin_paths()
        );
    }

    #[test]
    fn parse_rejects_missing_or_invalid_managed_host_bin_paths() {
        let missing = VALID_CONFIG_JSON.replace(r#""managedHostBinPaths":[],"#, "");
        let missing_error = CtlConfig::parse(missing.as_bytes())
            .expect_err("missing managedHostBinPaths must fail");
        assert!(
            missing_error
                .to_string()
                .starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && missing_error
                    .to_string()
                    .contains("missing field `managedHostBinPaths`"),
            "input: missing managedHostBinPaths; expected: structured configuration failure naming the field; actual: {missing_error:?}"
        );

        for (label, replacement, expected_detail) in [
            (
                "empty entry",
                r#""managedHostBinPaths":[""]"#,
                "managedHostBinPaths",
            ),
            (
                "relative entry",
                r#""managedHostBinPaths":["relative/bin"]"#,
                "managedHostBinPaths",
            ),
            (
                "colon entry",
                r#""managedHostBinPaths":["/nix/store/a:b"]"#,
                "managedHostBinPaths",
            ),
            (
                "non-string entry",
                r#""managedHostBinPaths":[1]"#,
                "expected a string",
            ),
            (
                "non-array value",
                r#""managedHostBinPaths":"/nix/store/a/bin""#,
                "expected a sequence",
            ),
        ] {
            let invalid = VALID_CONFIG_JSON.replace(r#""managedHostBinPaths":[]"#, replacement);
            let error = CtlConfig::parse(invalid.as_bytes())
                .expect_err(&format!("input: {label}; expected: rejection"));
            let message = error.to_string();
            assert!(
                message.starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: "),
                "input: {label}; expected: structured failure naming __NIX_MOAT_CTL_CONFIG; actual: {message:?}"
            );
            assert!(
                message.contains(expected_detail),
                "input: {label}; expected: cause containing {expected_detail:?}; actual: {message:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_invalid_moat_devshell_name_values() {
        let invalid_cases = [
            (
                "empty name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my.moat","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my moat","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat#shell","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\"shell","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\nshell","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"1moat","managedHostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
        ];

        for (label, value, expected_detail) in invalid_cases {
            let error = CtlConfig::parse(value.as_bytes()).expect_err(label);
            let message = error.to_string();
            assert!(
                message.starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: "),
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
    fn parse_canonicalizes_root_selector_spellings() {
        for &(configured, canonical) in ROOT_SELECTOR_CANONICALIZATION_CASES {
            let value = VALID_CONFIG_JSON.replace("\"moat\"", &format!("\"{configured}\""));
            let config = CtlConfig::parse(value.as_bytes()).unwrap_or_else(|error| {
                panic!("selector {configured:?} must be accepted: {error}")
            });
            assert_eq!(
                config.moat_dev_shell_name(),
                canonical,
                "parsed configuration must retain canonical selector {canonical:?}"
            );
        }
    }

    #[test]
    fn parse_canonicalizes_nested_selector_spellings() {
        for &(configured, canonical) in NESTED_SELECTOR_CANONICALIZATION_CASES {
            let value = VALID_CONFIG_JSON.replace("\"moat\"", &format!("\"{configured}\""));
            let config = CtlConfig::parse(value.as_bytes()).unwrap_or_else(|error| {
                panic!("selector {configured:?} must be accepted: {error}")
            });
            assert_eq!(
                config.moat_dev_shell_name(),
                canonical,
                "parsed configuration must retain canonical selector {canonical:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_removed_wrapper_lifecycle_fields() {
        for (field, value) in [
            ("moatClientPath", r#""/nix/store/moat/bin/moat""#),
            ("commandWrappers", "[]"),
        ] {
            let mut config: serde_json::Value =
                serde_json::from_str(VALID_CONFIG_JSON).expect("valid config should parse");
            config[field] = serde_json::from_str(value).expect("field value should parse");
            let error = CtlConfig::parse(config.to_string().as_bytes())
                .expect_err("removed wrapper lifecycle fields must be rejected");
            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown field `{field}`")),
                "removed field {field:?} must be reported as an unknown field; actual: {error}"
            );
        }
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
            Vec::new(),
        )
        .expect_err("invalid moat devshell name must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid control configuration: moatDevShellName must be a devshell name matching \"[A-Za-z_][A-Za-z0-9_'-]*\" or a project-root-relative selector starting with './' and optionally ending with '#<name>', where <name> matches the same pattern",
            "direct validation must render a structured configuration failure"
        );
    }
}
