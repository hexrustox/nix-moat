//! Strict JSON control configuration consumed by `moat-ctl`.

use serde::Deserialize;

use crate::config_json;
use crate::devshell_name::MoatDevShellSelector;
use crate::failure::{Detail, Failure};
use crate::host_path::HostBinPath;
use crate::owned_environment::CTL_CONFIG_ENV;

/// Validated control configuration exported by the host devshell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawCtlConfig")]
pub struct CtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    moat_dev_shell_name: MoatDevShellSelector,
    log_level: String,
    host_bin_paths: Vec<HostBinPath>,
    podman_create_options: Vec<String>,
}

impl CtlConfig {
    /// Creates a validated control configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when any required string field or list entry is empty,
    /// when a host `bin` path is not an absolute path or contains `:`,
    /// when the moat devshell selector is invalid, or when the log level is
    /// unsupported.
    #[expect(
        clippy::too_many_arguments,
        reason = "control configuration validation accepts one positional value per required JSON field"
    )]
    pub fn new(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        log_level: String,
        host_bin_paths: Vec<String>,
        podman_create_options: Vec<String>,
    ) -> Result<Self, Failure> {
        Self::try_from(RawCtlConfig {
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            log_level,
            host_bin_paths,
            podman_create_options,
        })
        .map_err(|detail| Failure::invalid("control configuration").cause(detail))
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

    /// Returns the configured canonical log level.
    #[must_use]
    pub fn log_level(&self) -> &str {
        &self.log_level
    }

    /// Returns the configured host `bin` paths in their original order.
    #[must_use]
    pub fn host_bin_paths(&self) -> &[HostBinPath] {
        &self.host_bin_paths
    }

    /// Returns the configured Podman creation options in their original order.
    #[must_use]
    pub fn podman_create_options(&self) -> &[String] {
        &self.podman_create_options
    }

    /// Strictly parses control configuration JSON bytes.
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

fn ensure_log_level(value: String) -> Result<String, Detail> {
    if matches!(value.as_str(), "error" | "warning" | "info") {
        Ok(value)
    } else {
        Err(Detail::new(
            "logLevel must be one of 'error', 'warning', or 'info'",
        ))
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
    log_level: String,
    host_bin_paths: Vec<String>,
    podman_create_options: Vec<String>,
}

impl TryFrom<RawCtlConfig> for CtlConfig {
    type Error = Detail;

    fn try_from(raw: RawCtlConfig) -> Result<Self, Self::Error> {
        ensure_non_empty("imageRef", &raw.image_ref)?;
        ensure_non_empty("imagePath", &raw.image_path)?;
        ensure_non_empty("imageDrv", &raw.image_drv)?;
        ensure_non_empty_entries("watchFiles", &raw.watch_files)?;
        let moat_dev_shell_name = MoatDevShellSelector::parse(raw.moat_dev_shell_name)?;
        let log_level = ensure_log_level(raw.log_level)?;
        let host_bin_paths = raw
            .host_bin_paths
            .into_iter()
            .map(HostBinPath::parse)
            .collect::<Result<Vec<_>, _>>()?;
        ensure_non_empty_entries("podmanCreateOptions", &raw.podman_create_options)?;
        Ok(Self {
            image_ref: raw.image_ref,
            image_path: raw.image_path,
            image_drv: raw.image_drv,
            watch_files: raw.watch_files,
            moat_dev_shell_name,
            log_level,
            host_bin_paths,
            podman_create_options: raw.podman_create_options,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::CtlConfig;
    use crate::host_path::HostBinPath;
    use crate::test_support::{
        NESTED_SELECTOR_CANONICALIZATION_CASES, ROOT_SELECTOR_CANONICALIZATION_CASES,
    };

    const VALID_CONFIG_JSON: &str = r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#;

    #[test]
    fn parse_reports_one_environment_summary_and_validation_cause() {
        let error = CtlConfig::parse(
            br#"{"imageRef":"","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#,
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
    fn parse_accepts_empty_and_preserves_duplicate_host_bin_paths_in_order() {
        let empty = CtlConfig::parse(VALID_CONFIG_JSON.as_bytes())
            .expect("empty hostBinPaths must be accepted");
        assert!(
            empty.host_bin_paths().is_empty(),
            "input: hostBinPaths []; expected: no host bin paths; actual: {:?}",
            empty.host_bin_paths()
        );

        let duplicated = VALID_CONFIG_JSON.replace(
            r#""hostBinPaths":[]"#,
            r#""hostBinPaths":["/nix/store/second/bin","/nix/store/first/bin","/nix/store/second/bin"]"#,
        );
        let config = CtlConfig::parse(duplicated.as_bytes())
            .expect("duplicate hostBinPaths entries must be accepted");
        let paths: Vec<&str> = config
            .host_bin_paths()
            .iter()
            .map(HostBinPath::as_str)
            .collect();
        assert_eq!(
            paths,
            [
                "/nix/store/second/bin",
                "/nix/store/first/bin",
                "/nix/store/second/bin"
            ],
            "input: duplicate hostBinPaths entries; expected: original declaration order preserved; actual: {:?}",
            config.host_bin_paths()
        );
    }

    #[test]
    fn parse_rejects_missing_or_invalid_host_bin_paths() {
        let missing = VALID_CONFIG_JSON.replace(r#""hostBinPaths":[],"#, "");
        let missing_error =
            CtlConfig::parse(missing.as_bytes()).expect_err("missing hostBinPaths must fail");
        assert!(
            missing_error
                .to_string()
                .starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && missing_error
                    .to_string()
                    .contains("missing field `hostBinPaths`"),
            "input: missing hostBinPaths; expected: structured configuration failure naming the field; actual: {missing_error:?}"
        );

        for (label, replacement, expected_detail) in [
            ("empty entry", r#""hostBinPaths":[""]"#, "hostBinPaths"),
            (
                "relative entry",
                r#""hostBinPaths":["relative/bin"]"#,
                "hostBinPaths",
            ),
            (
                "colon entry",
                r#""hostBinPaths":["/nix/store/a:b"]"#,
                "hostBinPaths",
            ),
            (
                "non-string entry",
                r#""hostBinPaths":[1]"#,
                "expected a string",
            ),
            (
                "non-array value",
                r#""hostBinPaths":"/nix/store/a/bin""#,
                "expected a sequence",
            ),
        ] {
            let invalid = VALID_CONFIG_JSON.replace(r#""hostBinPaths":[]"#, replacement);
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
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my.moat","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my moat","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat#shell","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\"shell","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\nshell","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"1moat","logLevel":"info","hostBinPaths":[],"podmanCreateOptions":[]}"#.to_owned(),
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
    fn parse_preserves_supported_log_levels() {
        for log_level in ["error", "warning", "info"] {
            let value = VALID_CONFIG_JSON.replace(
                r#""logLevel":"info""#,
                &format!(r#""logLevel":"{log_level}""#),
            );
            let config = CtlConfig::parse(value.as_bytes()).unwrap_or_else(|error| {
                panic!("input: logLevel {log_level:?}; expected: accepted; actual: {error}")
            });
            assert_eq!(
                config.log_level(),
                log_level,
                "input: logLevel {log_level:?}; expected: canonical value preserved; actual: {:?}",
                config.log_level()
            );
        }
    }

    #[test]
    fn parse_rejects_missing_duplicate_and_wrongly_typed_log_level() {
        let missing = VALID_CONFIG_JSON.replace(r#""logLevel":"info","#, "");
        let missing_error =
            CtlConfig::parse(missing.as_bytes()).expect_err("missing logLevel must be rejected");
        assert!(
            missing_error
                .to_string()
                .starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && missing_error
                    .to_string()
                    .contains("missing field `logLevel`"),
            "input: missing logLevel; expected: structured failure naming missing field; actual: {missing_error:?}"
        );

        let duplicate = VALID_CONFIG_JSON.replace(
            r#""logLevel":"info""#,
            r#""logLevel":"info","logLevel":"warning""#,
        );
        let duplicate_error = CtlConfig::parse(duplicate.as_bytes())
            .expect_err("duplicate logLevel must be rejected");
        assert!(
            duplicate_error
                .to_string()
                .starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: ")
                && duplicate_error
                    .to_string()
                    .contains("duplicate field `logLevel`"),
            "input: duplicate logLevel; expected: structured failure naming duplicate field; actual: {duplicate_error:?}"
        );

        for (label, value, expected_detail) in [
            ("integer", "1", "expected a string"),
            ("null", "null", "expected a string"),
            ("boolean", "true", "expected a string"),
            ("array", r#"["info"]"#, "expected a string"),
        ] {
            let invalid = VALID_CONFIG_JSON
                .replace(r#""logLevel":"info""#, &format!(r#""logLevel":{value}"#));
            let error = CtlConfig::parse(invalid.as_bytes())
                .expect_err(&format!("input: {label} logLevel; expected: rejection"));
            let message = error.to_string();
            assert!(
                message.starts_with("invalid environment variable __NIX_MOAT_CTL_CONFIG: "),
                "input: {label} logLevel; expected: structured environment-variable failure; actual: {message:?}"
            );
            assert!(
                message.contains(expected_detail),
                "input: {label} logLevel; expected: cause containing {expected_detail:?}; actual: {message:?}"
            );
        }
    }

    #[test]
    fn parse_rejects_unsupported_log_level_values_without_echoing_them() {
        for log_level in [
            "",
            "INFO",
            "Warning",
            "debug",
            " info",
            "info ",
            "warning\n",
        ] {
            let value = VALID_CONFIG_JSON.replace(
                r#""logLevel":"info""#,
                &format!(
                    r#""logLevel":{}"#,
                    serde_json::to_string(log_level).expect("logLevel should serialize")
                ),
            );
            let error = CtlConfig::parse(value.as_bytes()).expect_err(&format!(
                "input: logLevel {log_level:?}; expected: rejection"
            ));
            let message = error.to_string();
            assert_eq!(
                message,
                "invalid environment variable __NIX_MOAT_CTL_CONFIG: logLevel must be one of 'error', 'warning', or 'info'",
                "input: logLevel {log_level:?}; expected: canonical structured validation cause naming logLevel and accepted values"
            );
            assert_eq!(
                error
                    .source()
                    .expect("logLevel validation failure must expose its cause")
                    .to_string(),
                "logLevel must be one of 'error', 'warning', or 'info'",
                "input: logLevel {log_level:?}; expected: validation cause exposed as failure source"
            );
            if !log_level.is_empty() {
                assert!(
                    !message.contains(log_level),
                    "input: logLevel {log_level:?}; expected: invalid value not echoed; actual: {message:?}"
                );
            }
        }
    }

    #[test]
    fn parse_rejects_removed_wrapper_config_fields() {
        for (field, value) in [
            ("moatClientPath", r#""/nix/store/moat/bin/moat""#),
            ("commandWrappers", "[]"),
        ] {
            let mut config: serde_json::Value =
                serde_json::from_str(VALID_CONFIG_JSON).expect("valid config should parse");
            config[field] = serde_json::from_str(value).expect("field value should parse");
            let error = CtlConfig::parse(config.to_string().as_bytes())
                .expect_err("removed wrapper config fields must be rejected");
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
            "info".to_owned(),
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
            "info".to_owned(),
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

    #[test]
    fn new_validates_log_level() {
        let error = CtlConfig::new(
            "image".to_owned(),
            "/nix/store/image".to_owned(),
            "/nix/store/image.drv".to_owned(),
            Vec::new(),
            "moat".to_owned(),
            "debug".to_owned(),
            Vec::new(),
            Vec::new(),
        )
        .expect_err("unsupported log level must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid control configuration: logLevel must be one of 'error', 'warning', or 'info'",
            "direct validation must render a structured configuration failure without echoing the invalid value"
        );
    }
}
