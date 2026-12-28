//! Strict JSON client configuration consumed by the **moat client**.

use serde::{Deserialize, Deserializer};

use crate::config_json;
use crate::env_spec::EnvSpec;
use crate::failure::{Failure, quote};

/// Environment variable carrying the host client configuration.
pub const CLIENT_CONFIG_ENV: &str = "NIX_MOAT_CLIENT_CONFIG";

/// Validated client configuration exported by the **host devshell**.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ClientConfig {
    forward_env: Vec<ConfiguredEnvSpec>,
}

impl ClientConfig {
    /// Consumes the configuration and returns its validated forwarded
    /// environment specifications in order.
    #[must_use]
    pub fn into_forward_env_specs(self) -> Vec<EnvSpec> {
        self.forward_env
            .into_iter()
            .map(ConfiguredEnvSpec::into_inner)
            .collect()
    }

    /// Strictly parses client configuration JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns an error naming [`CLIENT_CONFIG_ENV`] when the input is not
    /// valid UTF-8, is malformed JSON, has unknown, missing, duplicate, or
    /// wrongly typed fields, has trailing data, or contains an invalid
    /// `forwardEnv` entry.
    pub fn parse(value: &[u8]) -> Result<Self, Failure> {
        config_json::parse(CLIENT_CONFIG_ENV, value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfiguredEnvSpec(EnvSpec);

impl ConfiguredEnvSpec {
    fn into_inner(self) -> EnvSpec {
        self.0
    }
}

impl<'de> Deserialize<'de> for ConfiguredEnvSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        EnvSpec::parse(value.as_bytes())
            .map(Self)
            .map_err(|reason| {
                <D::Error as serde::de::Error>::custom(format!(
                    "invalid forwardEnv entry {}: {reason}",
                    quote(&value)
                ))
            })
    }
}
