//! Release tag convention shared by release creation and validation.
//!
//! Stable release tags are `v<version>`. Beta release tags are
//! `v<version>-beta.1`, where `<version>` is the Cargo package version.
//! Each version has at most one immutable beta tag; a replacement beta uses a
//! new package version rather than a new beta suffix.

const BETA_SUFFIX: &str = "-beta.1";

/// A parsed release tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseTag {
    /// A beta release tag such as `v0.1.0-beta.1`.
    Beta {
        /// Cargo package version carried by the tag.
        version: String,
    },
    /// A stable release tag such as `v0.1.0`.
    Stable {
        /// Cargo package version carried by the tag.
        version: String,
    },
}

impl ReleaseTag {
    /// Returns the Cargo package version carried by the tag.
    pub(crate) fn version(&self) -> &str {
        match self {
            Self::Beta { version } | Self::Stable { version } => version,
        }
    }

    /// Returns the release channel name carried by the tag.
    pub(crate) fn channel(&self) -> &'static str {
        match self {
            Self::Beta { .. } => "beta",
            Self::Stable { .. } => "stable",
        }
    }

    /// Parses a release tag using the documented tag convention.
    pub(crate) fn parse(tag: &str) -> Result<Self, String> {
        let expected = format!("expected 'v<version>{BETA_SUFFIX}' or 'v<version>'");
        let Some(rest) = tag.strip_prefix('v') else {
            return Err(expected);
        };
        if let Some(version) = rest.strip_suffix(BETA_SUFFIX) {
            if is_release_version(version) {
                return Ok(Self::Beta {
                    version: version.to_owned(),
                });
            }
        } else if !rest.contains('-') && is_release_version(rest) {
            return Ok(Self::Stable {
                version: rest.to_owned(),
            });
        }
        Err(expected)
    }
}

fn is_release_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.chars().all(|character| character.is_ascii_digit())
                && (*part == "0" || !part.starts_with('0'))
        })
}
