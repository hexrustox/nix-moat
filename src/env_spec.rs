//! Parsed `--env` environment override specifications.

/// One parsed `--env` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvSpec {
    /// A `KEY=VALUE` literal assignment.
    Assignment {
        /// Raw environment variable name bytes.
        key: Vec<u8>,
        /// Raw environment variable value bytes.
        value: Vec<u8>,
    },
    /// A `KEY` copy of the current host value when set.
    Copy {
        /// Raw environment variable name bytes.
        key: Vec<u8>,
    },
    /// A `PREFIX*` or bare `*` copy of matching host variables.
    Prefix {
        /// Raw prefix bytes before wildcard matching.
        prefix: Vec<u8>,
    },
}

impl EnvSpec {
    /// Parses raw `--env` specification bytes.
    ///
    /// # Errors
    ///
    /// Returns a reason when the specification has an empty key or contains a
    /// NUL byte.
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.is_empty() {
            return Err("environment key is empty");
        }
        if let Some(equal) = bytes.iter().position(|byte| *byte == b'=') {
            let key = &bytes[..equal];
            if key.is_empty() {
                return Err("environment key is empty");
            }
            let env_value = &bytes[equal + 1..];
            if key.contains(&0) || env_value.contains(&0) {
                return Err("environment entry contains NUL byte");
            }
            return Ok(Self::Assignment {
                key: key.to_vec(),
                value: env_value.to_vec(),
            });
        }
        if bytes.contains(&0) {
            return Err("environment entry contains NUL byte");
        }
        if bytes == b"*" {
            return Ok(Self::Prefix { prefix: Vec::new() });
        }
        if let Some(prefix) = bytes.strip_suffix(b"*") {
            return Ok(Self::Prefix {
                prefix: prefix.to_vec(),
            });
        }
        Ok(Self::Copy {
            key: bytes.to_vec(),
        })
    }
}
