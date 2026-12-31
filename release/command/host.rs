//! Replaceable boundary for external release-host interaction.
//!
//! Beta creation never contacts the release host. Stable promotion and
//! publication use this boundary, which can be replaced in tests through
//! `NIX_MOAT_RELEASE_HOST`. The selected executable replaces `gh` and receives
//! the same `release download` arguments.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nix_moat::{Failure, quote, spawn_failure};

pub(crate) const RELEASE_HOST_ENV: &str = "NIX_MOAT_RELEASE_HOST";

/// Selected executable for external release-host operations.
#[derive(Debug, Clone)]
pub(crate) struct ReleaseHost {
    program: OsString,
}

impl ReleaseHost {
    /// Selects the configured host program, defaulting to `gh`.
    pub(crate) fn from_env() -> Self {
        let program = env::var_os(RELEASE_HOST_ENV).unwrap_or_else(|| OsString::from("gh"));
        Self { program }
    }

    /// Downloads release asset `asset_name` for `tag` into `directory`.
    pub(crate) fn download_asset(
        &self,
        tag: &str,
        asset_name: &str,
        directory: &Path,
    ) -> Result<PathBuf, Failure> {
        let program_name = self.program.to_string_lossy().into_owned();
        let output = Command::new(&self.program)
            .arg("release")
            .arg("download")
            .arg(tag)
            .arg("--pattern")
            .arg(asset_name)
            .arg("--dir")
            .arg(directory)
            .arg("--clobber")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            return Err(Failure::cannot(
                "download",
                format!(
                    "beta release asset {} for tag {}",
                    quote(asset_name),
                    quote(tag)
                ),
            )
            .command_failure(&program_name, &output)
            .hint("publish the beta release asset before promoting the stable release"));
        }
        Ok(directory.join(asset_name))
    }
}
