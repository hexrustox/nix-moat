//! Replaceable archive builder and release-environment boundary.
//!
//! By default the command builds through `release/flake.nix`, reads the pinned
//! release baseline from that flake, and computes the source fingerprint with
//! `lib/source-fingerprint.nix` (the same implementation used by evaluation).
//! Tests can set `NIX_MOAT_RELEASE_ENVIRONMENT` to an executable implementing
//! the subcommands `build-archive <repo> <version> <target>`, `baseline <repo>`,
//! and `source-fingerprint <repo>`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nix_moat::{Detail, Failure, quote, spawn_failure};
use serde::Deserialize;

use crate::manifest;

pub(crate) const ENVIRONMENT_ENV: &str = "NIX_MOAT_RELEASE_ENVIRONMENT";

const FINGERPRINT_EXPRESSION: &str = r#"
let
  root = builtins.getEnv "NIX_MOAT_RELEASE_SOURCE_ROOT";
  src = /. + root;
  fingerprint = import (src + "/lib/source-fingerprint.nix") { inherit src; };
in fingerprint.value
"#;

/// Release environment selected for this invocation.
#[derive(Debug)]
pub(crate) enum ReleaseEnvironment {
    /// The repository's pinned Nix release environment.
    Nix,
    /// A test-provided executable implementing the environment seam.
    Process { program: PathBuf },
}

/// Runtime baseline reported by the pinned release environment.
#[derive(Debug, Deserialize)]
struct ReleaseBaseline {
    target: String,
    #[serde(rename = "glibcVersion")]
    glibc_version: String,
    #[serde(rename = "libgccVersion")]
    libgcc_version: String,
    #[serde(rename = "runtimeSonames")]
    runtime_sonames: Vec<String>,
}

impl ReleaseEnvironment {
    /// Selects the process override when configured, otherwise the Nix path.
    pub(crate) fn from_env() -> Self {
        match env::var_os(ENVIRONMENT_ENV) {
            Some(program) if !program.is_empty() => Self::Process {
                program: PathBuf::from(program),
            },
            _ => Self::Nix,
        }
    }

    /// Builds the deterministic release archive and returns its path.
    pub(crate) fn build_archive(
        &self,
        repo_root: &Path,
        version: &str,
        target: &str,
    ) -> Result<PathBuf, Failure> {
        let stdout = match self {
            Self::Nix => {
                let output = Command::new("nix")
                    .current_dir(repo_root)
                    .args([
                        "build",
                        "--no-link",
                        "--no-write-lock-file",
                        "--print-out-paths",
                        "./release#archive",
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure("nix", error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("build", "release archive")
                        .command_failure("nix", &output)
                        .hint(
                            "run 'nix build ./release#archive' to inspect the release environment",
                        ));
                }
                parse_utf8_output(&output.stdout, "release archive path")?
            }
            Self::Process { program } => {
                let program_name = program.to_string_lossy().into_owned();
                let output = Command::new(program)
                    .current_dir(repo_root)
                    .args([
                        "build-archive",
                        &repo_root.to_string_lossy(),
                        version,
                        target,
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure(&program_name, error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("build", "release archive")
                        .command_failure(&program_name, &output));
                }
                parse_utf8_output(&output.stdout, "release archive path")?
            }
        };
        let lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
        if lines.len() != 1 {
            return Err(
                Failure::invalid("release archive path").cause(Detail::new(format!(
                    "expected one output path, got {}",
                    lines.len()
                ))),
            );
        }
        let path = PathBuf::from(lines[0]);
        let path = if path.is_absolute() {
            path
        } else {
            repo_root.join(path)
        };
        let metadata = fs::metadata(&path).map_err(|error| {
            Failure::cannot(
                "inspect",
                format!("release archive {}", quote(path.display())),
            )
            .cause(error)
        })?;
        if !metadata.is_file() {
            return Err(
                Failure::invalid(format!("release archive {}", quote(path.display())))
                    .cause(Detail::new("is not a file")),
            );
        }
        Ok(path)
    }

    /// Computes the shared source fingerprint for the checkout.
    pub(crate) fn source_fingerprint(&self, repo_root: &Path) -> Result<String, Failure> {
        let stdout = match self {
            Self::Nix => {
                let output = Command::new("nix")
                    .current_dir(repo_root)
                    .args([
                        "eval",
                        "--impure",
                        "--raw",
                        "--expr",
                        FINGERPRINT_EXPRESSION,
                    ])
                    .env("NIX_MOAT_RELEASE_SOURCE_ROOT", repo_root)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure("nix", error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("compute", "source fingerprint")
                        .command_failure("nix", &output));
                }
                parse_utf8_output(&output.stdout, "source fingerprint")?
            }
            Self::Process { program } => {
                let program_name = program.to_string_lossy().into_owned();
                let output = Command::new(program)
                    .current_dir(repo_root)
                    .args(["source-fingerprint", &repo_root.to_string_lossy()])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure(&program_name, error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("compute", "source fingerprint")
                        .command_failure(&program_name, &output));
                }
                parse_utf8_output(&output.stdout, "source fingerprint")?
            }
        };
        let fingerprint = stdout.trim();
        if fingerprint.len() != 64
            || !fingerprint
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            return Err(
                Failure::invalid("source fingerprint").cause(Detail::new(format!(
                    "expected a 64-character SHA-256 hex digest, got {}",
                    quote(fingerprint)
                ))),
            );
        }
        Ok(fingerprint.to_owned())
    }

    /// Reads runtime requirements from the pinned release baseline.
    pub(crate) fn runtime_requirements(
        &self,
        repo_root: &Path,
        target: &str,
    ) -> Result<manifest::RuntimeRequirements, Failure> {
        let stdout = match self {
            Self::Nix => {
                let output = Command::new("nix")
                    .current_dir(repo_root)
                    .args([
                        "eval",
                        "--impure",
                        "--json",
                        "./release#lib.releaseBaseline",
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure("nix", error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("evaluate", "release baseline")
                        .command_failure("nix", &output));
                }
                parse_utf8_output(&output.stdout, "release baseline")?
            }
            Self::Process { program } => {
                let program_name = program.to_string_lossy().into_owned();
                let output = Command::new(program)
                    .current_dir(repo_root)
                    .args(["baseline", &repo_root.to_string_lossy()])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| spawn_failure(&program_name, error))?;
                if !output.status.success() {
                    return Err(Failure::cannot("evaluate", "release baseline")
                        .command_failure(&program_name, &output));
                }
                parse_utf8_output(&output.stdout, "release baseline")?
            }
        };
        let baseline: ReleaseBaseline = serde_json::from_str(&stdout).map_err(|error| {
            Failure::invalid("release baseline")
                .cause(Detail::new(format!("returned invalid JSON: {error}")))
        })?;
        if baseline.target != target {
            return Err(
                Failure::invalid("release baseline").cause(Detail::new(format!(
                    "target {} does not match supported target {}",
                    quote(&baseline.target),
                    quote(target)
                ))),
            );
        }
        manifest::runtime_requirements(
            baseline.glibc_version,
            baseline.libgcc_version,
            baseline.runtime_sonames,
        )
    }
}

fn parse_utf8_output(bytes: &[u8], object: &str) -> Result<String, Failure> {
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        Failure::invalid(object).cause(Detail::new("command returned non-UTF-8 output"))
    })
}
