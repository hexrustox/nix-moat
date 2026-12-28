//! Adapter for one-shot `podman` invocations.
//!
//! The adapter owns `podman` argv construction, inspect templates, exit status
//! conventions, and captured versus streaming I/O. Callers convert captured
//! adapter errors with their own action and object wording through
//! [`Error::into_failure`]. Streaming [`logs`] converts only spawn failures to
//! the structured failure and returns Podman's exit status otherwise.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};

use crate::failure::{Failure, spawn_failure};

/// Failure from a `podman` invocation expected to succeed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Spawning `podman` or capturing its output failed.
    #[error("could not run 'podman'")]
    Spawn(#[source] io::Error),
    /// `podman` exited unsuccessfully and its captured output is retained.
    #[error("'podman' exited unsuccessfully")]
    Exit(Output),
}

impl Error {
    /// Converts this adapter error into a structured [`Failure`].
    ///
    /// Spawn failures become `cannot run 'podman'` failures. Unsuccessful exits
    /// use the caller-provided `action` and `object` and retain Podman's exit
    /// status and captured stderr.
    #[must_use]
    pub fn into_failure(self, action: impl Into<String>, object: impl Into<String>) -> Failure {
        match self {
            Self::Spawn(error) => spawn_failure("podman", error),
            Self::Exit(output) => {
                Failure::cannot(action, object).command_failure("podman", &output)
            }
        }
    }
}

/// Options controlling streamed container log output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogsOptions {
    /// Whether to follow log output as new lines are produced.
    pub follow: bool,
    /// Maximum number of trailing lines to show, or all lines when `None`.
    pub tail: Option<u32>,
}

/// Streams a container's logs to inherited stdout and stderr.
///
/// Uses null stdin and performs no container existence pre-check. Podman's exit
/// status is returned unchanged, including nonzero statuses.
///
/// # Errors
///
/// Returns a structured `cannot run 'podman'` failure when `podman` cannot be
/// spawned. Nonzero Podman exit statuses are returned unchanged.
pub fn logs(container: &str, options: &LogsOptions) -> Result<ExitStatus, Failure> {
    let mut arguments = vec![OsString::from("logs")];
    if options.follow {
        arguments.push(OsString::from("--follow"));
    }
    if let Some(tail) = options.tail {
        arguments.push(OsString::from("--tail"));
        arguments.push(OsString::from(tail.to_string()));
    }
    arguments.push(OsString::from(container));
    Command::new("podman")
        .args(&arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| spawn_failure("podman", error))
}

/// Request to create a managed moat container.
#[derive(Debug)]
pub struct CreateRequest<'a> {
    /// Container name passed to `--name`.
    pub container: &'a str,
    /// Canonical project root mounted into the container and used as its workdir.
    pub project_root: &'a Path,
    /// Extra Podman creation options in configured order.
    pub extra_options: &'a [OsString],
    /// Container labels in creation order.
    pub labels: &'a [(String, String)],
    /// Container environment entries in creation order.
    pub environment: &'a [(String, String)],
    /// Image reference used to create the container.
    pub image: &'a OsStr,
    /// Launcher path executed as the container command.
    pub launcher: &'a OsStr,
}

/// Reports whether a container exists.
///
/// Podman's exit status 1 means the container is absent.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits with a status
/// other than 0 or 1.
pub fn container_exists(container: &str) -> Result<bool, Error> {
    let output = run(&[
        OsString::from("container"),
        OsString::from("exists"),
        OsString::from(container),
    ])?;
    if output.status.success() {
        return Ok(true);
    }
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    Err(Error::Exit(output))
}

/// Reports whether a container is running.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or `podman inspect`
/// exits unsuccessfully.
pub fn container_running(container: &str) -> Result<bool, Error> {
    let inspect = inspect(container, "{{.State.Running}}")?;
    Ok(String::from_utf8_lossy(&inspect.stdout).trim() == "true")
}

/// Reads a container label, returning `None` when the label is absent.
///
/// The returned value is trimmed of surrounding whitespace and treats Podman's
/// missing-label output as absence.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or `podman inspect`
/// exits unsuccessfully.
pub fn container_label(container: &str, label: &str) -> Result<Option<String>, Error> {
    let format = format!("{{{{index .Config.Labels \"{label}\"}}}}");
    let inspect = inspect(container, &format)?;
    let output = String::from_utf8_lossy(&inspect.stdout);
    let value = output.trim();
    if value.is_empty() || value == "<no value>" {
        Ok(None)
    } else {
        Ok(Some(value.to_owned()))
    }
}

const PACKAGE_BIN_INSPECTION_SCRIPT: &str = r#"store_path=$1; bin_path=$store_path/bin; if [ ! -e "$store_path" ]; then printf 'missing-store\000'; exit 0; fi; if [ ! -d "$bin_path" ]; then printf 'missing-bin\000'; exit 0; fi; set --; for entry in "$bin_path"/*; do if [ -f "$entry" ] && [ -x "$entry" ]; then set -- "$@" "${entry##*/}"; fi; done; if [ "$#" -eq 0 ]; then printf 'empty\000'; else printf 'ok\000'; for name in "$@"; do printf '%s\000' "$name"; done; fi"#;

/// Inspects a package output's `bin` directory inside a running container.
///
/// Runs the container image's shell with a small inspection script that emits
/// NUL-delimited records for [`crate::command_wrappers`]. The direct entries
/// reported are executable regular files and symlinks resolving to executable
/// regular files; directories and non-executable files are skipped.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn inspect_package_bin(container: &str, store_path: &str) -> Result<Output, Error> {
    let output = run(&[
        OsString::from("exec"),
        OsString::from(container),
        OsString::from("sh"),
        OsString::from("-c"),
        OsString::from(PACKAGE_BIN_INSPECTION_SCRIPT),
        OsString::from("moat-inspect"),
        OsString::from(store_path),
    ])?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::Exit(output))
    }
}

fn inspect(container: &str, format: &str) -> Result<Output, Error> {
    let output = run(&[
        OsString::from("inspect"),
        OsString::from("--format"),
        OsString::from(format),
        OsString::from(container),
    ])?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::Exit(output))
    }
}

/// Creates a managed moat container from a typed request.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn create(request: &CreateRequest<'_>) -> Result<(), Error> {
    let root = request.project_root.display();
    let volume = format!("{root}:{root}:rw");
    let mut arguments = vec![
        OsString::from("create"),
        OsString::from("--name"),
        OsString::from(request.container),
        OsString::from("--init"),
        OsString::from("--workdir"),
        request.project_root.as_os_str().to_os_string(),
        OsString::from("--volume"),
        OsString::from(volume),
    ];
    arguments.extend(request.extra_options.iter().cloned());
    push_key_value_arguments(&mut arguments, "--label", request.labels);
    push_key_value_arguments(&mut arguments, "--env", request.environment);
    arguments.push(request.image.to_os_string());
    arguments.push(request.launcher.to_os_string());
    run_checked(&arguments)
}

fn push_key_value_arguments(
    arguments: &mut Vec<OsString>,
    flag: &str,
    entries: &[(String, String)],
) {
    for (key, value) in entries {
        arguments.push(OsString::from(flag));
        arguments.push(OsString::from(format!("{key}={value}")));
    }
}

/// Starts a container.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn start(container: &str) -> Result<(), Error> {
    run_container_command("start", container)
}

/// Stops a container.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn stop(container: &str) -> Result<(), Error> {
    run_container_command("stop", container)
}

/// Removes a container.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn remove(container: &str) -> Result<(), Error> {
    run_container_command("rm", container)
}

/// Loads an image archive into Podman.
///
/// # Errors
///
/// Returns an [`Error`] when `podman` cannot be spawned or exits unsuccessfully.
pub fn load_image(image_path: &Path) -> Result<(), Error> {
    run_checked(&[
        OsString::from("load"),
        OsString::from("-i"),
        image_path.as_os_str().to_os_string(),
    ])
}

fn run_container_command(subcommand: &str, container: &str) -> Result<(), Error> {
    run_checked(&[OsString::from(subcommand), OsString::from(container)])
}

fn run_checked(arguments: &[OsString]) -> Result<(), Error> {
    let output = run(arguments)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Exit(output))
    }
}

fn run(arguments: &[OsString]) -> Result<Output, Error> {
    Command::new("podman")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(Error::Spawn)
}
