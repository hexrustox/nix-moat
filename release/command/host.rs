//! Replaceable boundary for external release-host interaction.
//!
//! Beta creation never contacts the release host. Stable promotion and
//! publication in later operations use this boundary, which can be replaced in
//! tests through `NIX_MOAT_RELEASE_HOST`.

use std::env;
use std::ffi::{OsStr, OsString};

pub(crate) const RELEASE_HOST_ENV: &str = "NIX_MOAT_RELEASE_HOST";

/// Selected executable for external release-host operations.
#[derive(Debug, Clone)]
pub(crate) struct ReleaseHost {
    program: OsString,
}

impl ReleaseHost {
    /// Selects the configured host program, defaulting to `gh`.
    #[expect(
        dead_code,
        reason = "stable promotion and publication use the release host boundary in ticket #260"
    )]
    pub(crate) fn from_env() -> Self {
        let program = env::var_os(RELEASE_HOST_ENV).unwrap_or_else(|| OsString::from("gh"));
        Self { program }
    }

    /// Returns the selected host executable.
    #[expect(
        dead_code,
        reason = "stable promotion and publication use the release host boundary in ticket #260"
    )]
    pub(crate) fn program(&self) -> &OsStr {
        &self.program
    }
}
