//! Strict JSON lifecycle configuration consumed by `moat-ctl`.

use std::path::Path;

use serde::{Deserialize, Deserializer};

use crate::command_wrappers::validate_wrapper_name;
use crate::config_json;
use crate::devshell_name::MoatDevShellSelector;
use crate::failure::{Detail, Failure, quote};

/// Environment variable carrying the host lifecycle-manager configuration.
pub const CTL_CONFIG_ENV: &str = "NIX_MOAT_CTL_CONFIG";

/// A validated command wrapper declaration in lifecycle configuration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandWrapper {
    /// A package entry whose `bin` output is inspected inside the moat container.
    Package {
        /// Store path of the package's `bin` output.
        store_path: String,
    },
    /// An explicit wrapper specification with a fixed name, command, and options.
    Spec {
        /// Generated executable wrapper name.
        name: String,
        /// Fixed command tokens placed after moat client options.
        command: Vec<String>,
        /// Fixed moat client options placed before command tokens.
        options: Vec<String>,
    },
}

/// Validated lifecycle configuration exported by the host devshell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawCtlConfig")]
pub struct CtlConfig {
    image_ref: String,
    image_path: String,
    image_drv: String,
    watch_files: Vec<String>,
    moat_dev_shell_name: MoatDevShellSelector,
    podman_create_options: Vec<String>,
    moat_client_path: String,
    command_wrappers: Vec<CommandWrapper>,
}

impl CtlConfig {
    /// Creates a validated lifecycle configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when any required string field or list entry is empty,
    /// when `moat_client_path` or package store paths are not absolute, when
    /// the moat devshell selector is invalid, or when a wrapper declaration is
    /// invalid.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructor mirrors the flat strict lifecycle configuration fields"
    )]
    pub fn new(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        podman_create_options: Vec<String>,
        moat_client_path: String,
        command_wrappers: Vec<CommandWrapper>,
    ) -> Result<Self, Failure> {
        Self::from_fields(
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            podman_create_options,
            moat_client_path,
            command_wrappers,
        )
        .map_err(|detail| Failure::invalid("control configuration").cause(detail))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared validation path mirrors the flat strict lifecycle configuration fields"
    )]
    fn from_fields(
        image_ref: String,
        image_path: String,
        image_drv: String,
        watch_files: Vec<String>,
        moat_dev_shell_name: String,
        podman_create_options: Vec<String>,
        moat_client_path: String,
        command_wrappers: Vec<CommandWrapper>,
    ) -> Result<Self, Detail> {
        ensure_non_empty("imageRef", &image_ref)?;
        ensure_non_empty("imagePath", &image_path)?;
        ensure_non_empty("imageDrv", &image_drv)?;
        ensure_non_empty_entries("watchFiles", &watch_files)?;
        let moat_dev_shell_name = MoatDevShellSelector::parse(moat_dev_shell_name)?;
        ensure_non_empty_entries("podmanCreateOptions", &podman_create_options)?;
        ensure_non_empty("moatClientPath", &moat_client_path)?;
        ensure_absolute("moatClientPath", &moat_client_path)?;
        validate_command_wrappers(&command_wrappers)?;
        Ok(Self {
            image_ref,
            image_path,
            image_drv,
            watch_files,
            moat_dev_shell_name,
            podman_create_options,
            moat_client_path,
            command_wrappers,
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

    /// Returns the configured Podman creation options in their original order.
    #[must_use]
    pub fn podman_create_options(&self) -> &[String] {
        &self.podman_create_options
    }

    /// Returns the absolute path to the built moat client binary.
    #[must_use]
    pub fn moat_client_path(&self) -> &str {
        &self.moat_client_path
    }

    /// Returns the configured command wrapper declarations in their original order.
    #[must_use]
    pub fn command_wrappers(&self) -> &[CommandWrapper] {
        &self.command_wrappers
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

fn ensure_absolute(field: &str, value: &str) -> Result<(), Detail> {
    if Path::new(value).is_absolute() {
        Ok(())
    } else {
        Err(Detail::new(format!("{field} must be an absolute path")))
    }
}

fn validate_command_wrappers(wrappers: &[CommandWrapper]) -> Result<(), Detail> {
    for wrapper in wrappers {
        match wrapper {
            CommandWrapper::Package { store_path } => {
                ensure_non_empty("commandWrappers package storePath", store_path)?;
                ensure_absolute("commandWrappers package storePath", store_path)?;
            }
            CommandWrapper::Spec {
                name,
                command,
                options,
            } => {
                validate_wrapper_name(name)
                    .map_err(|detail| Detail::new(format!("commandWrappers {detail}")))?;
                if command.is_empty() || command.iter().any(String::is_empty) {
                    return Err(Detail::new(
                        "commandWrappers command must be a non-empty list of non-empty strings",
                    ));
                }
                if options.iter().any(String::is_empty) {
                    return Err(Detail::new(
                        "commandWrappers options entries must be non-empty strings",
                    ));
                }
            }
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
    podman_create_options: Vec<String>,
    moat_client_path: String,
    command_wrappers: Vec<RawCommandWrapper>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawCommandWrapper {
    kind: String,
    #[serde(default, deserialize_with = "deserialize_present")]
    store_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present")]
    command: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_present")]
    options: Option<Vec<String>>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<RawCommandWrapper> for CommandWrapper {
    type Error = Detail;

    fn try_from(raw: RawCommandWrapper) -> Result<Self, Self::Error> {
        match raw.kind.as_str() {
            "package" => {
                if raw.name.is_some() || raw.command.is_some() || raw.options.is_some() {
                    return Err(Detail::new(
                        "commandWrappers package entry must contain only kind and storePath",
                    ));
                }
                let store_path = raw.store_path.ok_or_else(|| {
                    Detail::new("commandWrappers package entry requires storePath")
                })?;
                Ok(Self::Package { store_path })
            }
            "spec" => {
                if raw.store_path.is_some() {
                    return Err(Detail::new(
                        "commandWrappers spec entry must not contain storePath",
                    ));
                }
                let name = raw
                    .name
                    .ok_or_else(|| Detail::new("commandWrappers spec entry requires name"))?;
                let command = raw
                    .command
                    .ok_or_else(|| Detail::new("commandWrappers spec entry requires command"))?;
                let options = raw
                    .options
                    .ok_or_else(|| Detail::new("commandWrappers spec entry requires options"))?;
                Ok(Self::Spec {
                    name,
                    command,
                    options,
                })
            }
            other => Err(Detail::new(format!(
                "commandWrappers kind must be {} or {}, got {}",
                quote("package"),
                quote("spec"),
                quote(other)
            ))),
        }
    }
}

impl TryFrom<RawCtlConfig> for CtlConfig {
    type Error = Detail;

    fn try_from(raw: RawCtlConfig) -> Result<Self, Self::Error> {
        let command_wrappers = raw
            .command_wrappers
            .into_iter()
            .map(CommandWrapper::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_fields(
            raw.image_ref,
            raw.image_path,
            raw.image_drv,
            raw.watch_files,
            raw.moat_dev_shell_name,
            raw.podman_create_options,
            raw.moat_client_path,
            command_wrappers,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{CommandWrapper, CtlConfig};
    use crate::test_support::{
        NESTED_SELECTOR_CANONICALIZATION_CASES, ROOT_SELECTOR_CANONICALIZATION_CASES,
    };

    const VALID_CONFIG_JSON: &str = r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#;

    #[test]
    fn parse_reports_one_environment_summary_and_validation_cause() {
        let error = CtlConfig::parse(
            br#"{"imageRef":"","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#,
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
    fn parse_rejects_invalid_moat_devshell_name_values() {
        let invalid_cases = [
            (
                "empty name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "dotted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my.moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "whitespace name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"my moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "hash name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat#shell","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "quoted name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\"shell","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "control-character name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat\nshell","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
                "moatDevShellName",
            ),
            (
                "leading digit name",
                r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"1moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[]}"#.to_owned(),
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
    fn parse_preserves_valid_command_wrappers_in_order() {
        let value = r#"{"imageRef":"image","imagePath":"/nix/store/image","imageDrv":"/nix/store/image.drv","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"moatClientPath":"/nix/store/moat/bin/moat","commandWrappers":[{"kind":"spec","name":"pytest","command":["python","-m","pytest"],"options":["--cwd","/work dir"]},{"kind":"package","storePath":"/nix/store/package"}]}"#;
        let config = CtlConfig::parse(value.as_bytes())
            .expect("valid extended lifecycle configuration with command wrappers must parse");

        assert_eq!(
            config.command_wrappers(),
            &[
                CommandWrapper::Spec {
                    name: "pytest".to_owned(),
                    command: vec!["python".to_owned(), "-m".to_owned(), "pytest".to_owned()],
                    options: vec!["--cwd".to_owned(), "/work dir".to_owned()],
                },
                CommandWrapper::Package {
                    store_path: "/nix/store/package".to_owned(),
                },
            ],
            "parsed configuration must preserve command wrapper tags, tokens, options, and declaration order"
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
            "/nix/store/moat/bin/moat".to_owned(),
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
            "/nix/store/moat/bin/moat".to_owned(),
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
