//! Replaceable boundary for external release-host interaction.
//!
//! Beta creation and release-tag validation never contact the release host.
//! Stable promotion and publication use this boundary, which can be replaced
//! in tests through `NIX_MOAT_RELEASE_HOST`. The selected executable replaces
//! `gh` and receives the same `release` subcommand arguments.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use nix_moat::{Detail, Failure, quote, spawn_failure};
use serde::Deserialize;

pub(crate) const RELEASE_HOST_ENV: &str = "NIX_MOAT_RELEASE_HOST";

/// Current GitHub release state observed by the release host boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseState {
    pub(crate) is_draft: bool,
    pub(crate) is_prerelease: bool,
    pub(crate) asset_names: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseView {
    is_draft: bool,
    is_prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
}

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

    fn program_name(&self) -> String {
        self.program.to_string_lossy().into_owned()
    }

    fn download_command(&self, tag: &str, asset_name: &str, directory: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg("release")
            .arg("download")
            .arg(tag)
            .arg("--pattern")
            .arg(asset_name)
            .arg("--dir")
            .arg(directory)
            .arg("--clobber")
            .stdin(Stdio::null());
        command
    }

    /// Reads the current release state for `tag`, returning `None` when absent.
    pub(crate) fn release_state(&self, tag: &str) -> Result<Option<ReleaseState>, Failure> {
        let program_name = self.program_name();
        let output = Command::new(&self.program)
            .args([
                "release",
                "view",
                tag,
                "--json",
                "isDraft,isPrerelease,assets",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            if is_release_not_found(&output) {
                return Ok(None);
            }
            return Err(
                Failure::cannot("inspect", format!("release {}", quote(tag)))
                    .command_failure(&program_name, &output),
            );
        }
        let view: ReleaseView = serde_json::from_slice(&output.stdout).map_err(|error| {
            Failure::invalid(format!("release {} response from release host", quote(tag)))
                .cause(Detail::new(format!("invalid JSON: {error}")))
        })?;
        Ok(Some(ReleaseState {
            is_draft: view.is_draft,
            is_prerelease: view.is_prerelease,
            asset_names: view.assets.into_iter().map(|asset| asset.name).collect(),
        }))
    }

    /// Creates an unpublished draft release for the existing tag `tag`.
    pub(crate) fn create_draft(&self, tag: &str, prerelease: bool) -> Result<(), Failure> {
        let program_name = self.program_name();
        let notes = format!("nix-moat release {tag}");
        let mut command = Command::new(&self.program);
        command
            .args([
                "release",
                "create",
                tag,
                "--draft",
                "--verify-tag",
                "--title",
                tag,
                "--notes",
                &notes,
            ])
            .stdin(Stdio::null());
        if prerelease {
            command.arg("--prerelease");
        }
        let output = command
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            return Err(
                Failure::cannot("create", format!("draft release {}", quote(tag)))
                    .command_failure(&program_name, &output),
            );
        }
        Ok(())
    }

    /// Uploads `asset_path` as release asset `asset_name` without overwriting.
    pub(crate) fn upload_asset(
        &self,
        tag: &str,
        asset_name: &str,
        asset_path: &Path,
    ) -> Result<(), Failure> {
        let program_name = self.program_name();
        let output = Command::new(&self.program)
            .arg("release")
            .arg("upload")
            .arg(tag)
            .arg(asset_path)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            return Err(Failure::cannot(
                "upload",
                format!("release asset {} for tag {}", quote(asset_name), quote(tag)),
            )
            .command_failure(&program_name, &output)
            .hint("retry publication to resume the draft release"));
        }
        Ok(())
    }

    /// Publishes the draft release for `tag` with the requested prerelease flag.
    pub(crate) fn publish_release(&self, tag: &str, prerelease: bool) -> Result<(), Failure> {
        let program_name = self.program_name();
        let prerelease_argument = format!("--prerelease={prerelease}");
        let output = Command::new(&self.program)
            .args([
                "release",
                "edit",
                tag,
                "--draft=false",
                &prerelease_argument,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            return Err(
                Failure::cannot("publish", format!("release {}", quote(tag)))
                    .command_failure(&program_name, &output)
                    .hint("retry publication to resume the draft release"),
            );
        }
        Ok(())
    }

    /// Downloads release asset `asset_name` for `tag` into `directory`.
    pub(crate) fn download_asset(
        &self,
        tag: &str,
        asset_name: &str,
        directory: &Path,
    ) -> Result<PathBuf, Failure> {
        let program_name = self.program_name();
        let output = self
            .download_command(tag, asset_name, directory)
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

    /// Downloads release asset `asset_name` for `tag` to verify publication.
    pub(crate) fn download_asset_for_verification(
        &self,
        tag: &str,
        asset_name: &str,
        directory: &Path,
    ) -> Result<PathBuf, Failure> {
        let program_name = self.program_name();
        let output = self
            .download_command(tag, asset_name, directory)
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            return Err(Failure::cannot(
                "download",
                format!("release asset {} for tag {}", quote(asset_name), quote(tag)),
            )
            .command_failure(&program_name, &output)
            .hint("retry publication to resume the draft release"));
        }
        Ok(directory.join(asset_name))
    }
}

fn is_release_not_found(output: &Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("release not found") || stderr.contains("http 404")
}
