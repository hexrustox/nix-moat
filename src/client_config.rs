//! Strict JSON client configuration consumed by the **moat client**.

use serde::Deserialize;

use crate::config_json;
use crate::failure::Failure;

/// Environment variable carrying the host client configuration.
pub const CLIENT_CONFIG_ENV: &str = "NIX_MOAT_CLIENT_CONFIG";

/// Validated client configuration exported by the **host devshell**.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ClientConfig {
    forward_env: Vec<String>,
}

impl ClientConfig {
    /// Creates a client configuration with the given ordered forward
    /// environment specifications.
    #[must_use]
    pub fn new(forward_env: Vec<String>) -> Self {
        Self { forward_env }
    }

    /// Returns the configured forwarded environment specifications in order.
    #[must_use]
    pub fn forward_env(&self) -> &[String] {
        &self.forward_env
    }

    /// Strictly parses client configuration JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns an error naming [`CLIENT_CONFIG_ENV`] when the input is not
    /// valid UTF-8, is malformed JSON, has unknown, missing, duplicate, or
    /// wrongly typed fields, or has trailing data.
    pub fn parse(value: &[u8]) -> Result<Self, Failure> {
        config_json::parse(CLIENT_CONFIG_ENV, value)
    }
}

#[cfg(test)]
mod tests {
    use super::ClientConfig;

    #[test]
    fn parse_accepts_configured_forward_env_list() {
        let config = ClientConfig::parse(br#"{"forwardEnv":["KEY","OTHER=value"]}"#)
            .expect("valid client configuration must parse");

        assert_eq!(
            config.forward_env(),
            ["KEY", "OTHER=value"],
            "parsed configuration must preserve the forwardEnv list in order"
        );
    }

    #[test]
    fn default_has_empty_forward_env() {
        let config = ClientConfig::default();

        assert!(
            config.forward_env().is_empty(),
            "default client configuration must have an empty forwardEnv list; actual: {:?}",
            config.forward_env()
        );
    }
}
