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

struct EnvironmentCommand<'a> {
    nix_args: &'a [&'a str],
    nix_env: Option<(&'a str, &'a Path)>,
    process_args: Vec<String>,
    operation: &'a str,
    failure_object: &'a str,
    output_context: &'a str,
    hint: Option<&'a str>,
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
        let stdout = self.run(
            repo_root,
            &EnvironmentCommand {
                nix_args: &[
                    "build",
                    "--no-link",
                    "--no-write-lock-file",
                    "--print-out-paths",
                    "./release#archive",
                ],
                nix_env: None,
                process_args: vec![
                    "build-archive".to_owned(),
                    repo_root.to_string_lossy().into_owned(),
                    version.to_owned(),
                    target.to_owned(),
                ],
                operation: "build",
                failure_object: "release archive",
                output_context: "release archive path",
                hint: Some("run 'nix build ./release#archive' to inspect the release environment"),
            },
        )?;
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
        let stdout = self.run(
            repo_root,
            &EnvironmentCommand {
                nix_args: &[
                    "eval",
                    "--impure",
                    "--raw",
                    "--expr",
                    FINGERPRINT_EXPRESSION,
                ],
                nix_env: Some(("NIX_MOAT_RELEASE_SOURCE_ROOT", repo_root)),
                process_args: vec![
                    "source-fingerprint".to_owned(),
                    repo_root.to_string_lossy().into_owned(),
                ],
                operation: "compute",
                failure_object: "source fingerprint",
                output_context: "source fingerprint",
                hint: None,
            },
        )?;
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
        let stdout = self.run(
            repo_root,
            &EnvironmentCommand {
                nix_args: &[
                    "eval",
                    "--impure",
                    "--json",
                    "./release#lib.releaseBaseline",
                ],
                nix_env: None,
                process_args: vec![
                    "baseline".to_owned(),
                    repo_root.to_string_lossy().into_owned(),
                ],
                operation: "evaluate",
                failure_object: "release baseline",
                output_context: "release baseline",
                hint: None,
            },
        )?;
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

    fn run(&self, repo_root: &Path, command: &EnvironmentCommand<'_>) -> Result<String, Failure> {
        let (program_name, mut process) = match self {
            Self::Nix => {
                let mut process = Command::new("nix");
                process.args(command.nix_args);
                if let Some((key, value)) = command.nix_env {
                    process.env(key, value);
                }
                ("nix".to_owned(), process)
            }
            Self::Process { program } => {
                let program_name = program.to_string_lossy().into_owned();
                let mut process = Command::new(program);
                process.args(&command.process_args);
                (program_name, process)
            }
        };
        process.current_dir(repo_root).stdin(Stdio::null());
        let output = process
            .output()
            .map_err(|error| spawn_failure(&program_name, error))?;
        if !output.status.success() {
            let mut failure = Failure::cannot(command.operation, command.failure_object)
                .command_failure(&program_name, &output);
            if matches!(self, Self::Nix)
                && let Some(hint) = command.hint
            {
                failure = failure.hint(hint);
            }
            return Err(failure);
        }
        parse_utf8_output(&output.stdout, command.output_context)
    }
}

fn parse_utf8_output(bytes: &[u8], object: &str) -> Result<String, Failure> {
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        Failure::invalid(object).cause(Detail::new("command returned non-UTF-8 output"))
    })
}
