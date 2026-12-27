//! Shared project identity resolution for host-side invocations.
//!
//! Project identity pairs a canonical **project root** with a validated **moat
//! container** name. Resolution is pure over explicit inputs: raw environment
//! values and a lazy current-directory source, with no ambient process
//! environment access.

use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::failure::{Detail, Failure, quote};
use crate::hex_encode;

/// Environment variable carrying the project root exported by the host devshell.
pub const PROJECT_ROOT_ENV: &str = "NIX_MOAT_PROJECT_ROOT";

/// Environment variable carrying the moat container name exported by the host devshell.
pub const CONTAINER_ENV: &str = "NIX_MOAT_CONTAINER";

const HOST_DEVSHELL_HINT: &str = "enter the host devshell";

/// A validated moat container name.
///
/// Container names are non-empty, do not start with `-`, and contain only
/// ASCII letters, digits, `_`, `.`, and `-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerName(String);

impl ContainerName {
    /// Validates `value` as a moat container name.
    ///
    /// # Errors
    ///
    /// Returns a [`Detail`] when `value` is empty, starts with `-`, or contains
    /// characters outside ASCII letters, digits, `_`, `.`, and `-`.
    pub fn parse(value: &str) -> Result<Self, Detail> {
        if value.is_empty() {
            return Err(Detail::new("value is empty"));
        }
        if value.starts_with('-') {
            return Err(Detail::new(format!(
                "value must not start with {}",
                quote("-")
            )));
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return Err(Detail::new(format!(
                "value must contain only ASCII letters, digits, {}, {}, and {}",
                quote("_"),
                quote("."),
                quote("-")
            )));
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the validated name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ContainerName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Resolved project identity pairing a canonical project root and moat container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    project_root: PathBuf,
    container: ContainerName,
}

impl ProjectIdentity {
    /// Returns the canonical project root.
    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Returns the validated moat container name.
    #[must_use]
    pub fn container(&self) -> &ContainerName {
        &self.container
    }

    /// Renders shell-quoted `export` assignments for this identity.
    #[must_use]
    pub fn render_shell_exports(&self) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(b"export ");
        output.extend_from_slice(PROJECT_ROOT_ENV.as_bytes());
        output.push(b'=');
        output.extend_from_slice(&shell_quote(self.project_root.as_os_str().as_bytes()));
        output.push(b'\n');
        output.extend_from_slice(b"export ");
        output.extend_from_slice(CONTAINER_ENV.as_bytes());
        output.push(b'=');
        output.extend_from_slice(&shell_quote(self.container.as_str().as_bytes()));
        output.push(b'\n');
        output
    }
}

/// Whether a management command requires the project root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootRequirement {
    /// The command needs the project root and always resolves it.
    Required,
    /// The command may target the moat container without a project root.
    NotRequired,
}

/// Resolved project identity for a management command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementTarget {
    /// Both the project root and moat container were resolved.
    Project(ProjectIdentity),
    /// Only the moat container was resolved from its override.
    ContainerOnly(ContainerName),
}

impl ManagementTarget {
    /// Returns the resolved moat container name.
    #[must_use]
    pub fn container(&self) -> &ContainerName {
        match self {
            Self::Project(identity) => identity.container(),
            Self::ContainerOnly(container) => container,
        }
    }

    /// Consumes the target and returns the resolved moat container name.
    #[must_use]
    pub fn into_container(self) -> ContainerName {
        match self {
            Self::Project(identity) => identity.container,
            Self::ContainerOnly(container) => container,
        }
    }

    /// Returns the resolved project identity when a project root was resolved.
    #[must_use]
    pub fn project(&self) -> Option<&ProjectIdentity> {
        match self {
            Self::Project(identity) => Some(identity),
            Self::ContainerOnly(_) => None,
        }
    }
}

/// Resolves project identity for a host-devshell shell hook.
///
/// Ignores inherited identity environment values and always derives both the
/// project root and moat container name from the supplied current-directory
/// source.
///
/// # Errors
///
/// Returns a structured failure when the current directory cannot be read,
/// canonicalized, or searched for `flake.nix`.
pub fn resolve_shell_hook(
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<ProjectIdentity, Failure> {
    resolve_identity(None, None, current_dir)
}

/// Resolves project identity for a management command.
///
/// `project_root` and `container` are the raw identity environment values
/// captured before resolution. Present-but-empty values are rejected even when
/// resolution would not otherwise consult them. When `root_requirement` is
/// [`RootRequirement::NotRequired`] and `container` is set, project-root
/// resolution and `current_dir` are skipped entirely.
///
/// # Errors
///
/// Returns a structured failure when a present identity value is empty or
/// malformed, when a provided project root is relative, missing, or not a
/// directory, when the project root cannot be resolved, or when the current
/// directory cannot be read, canonicalized, or searched for `flake.nix`.
pub fn resolve_management(
    project_root: Option<&OsStr>,
    container: Option<&OsStr>,
    root_requirement: RootRequirement,
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<ManagementTarget, Failure> {
    let container_override = parse_management_inputs(project_root, container)?;
    if root_requirement == RootRequirement::NotRequired
        && let Some(container) = container_override
    {
        return Ok(ManagementTarget::ContainerOnly(container));
    }

    resolve_identity(project_root, container_override, current_dir).map(ManagementTarget::Project)
}

/// Resolves the full project identity for a management command that requires a
/// project root.
///
/// Behaves like [`resolve_management`] with [`RootRequirement::Required`] but
/// returns the resolved project identity directly.
///
/// # Errors
///
/// Returns a structured failure under the same conditions as
/// [`resolve_management`] when a project root is required.
pub fn resolve_management_identity(
    project_root: Option<&OsStr>,
    container: Option<&OsStr>,
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<ProjectIdentity, Failure> {
    let container_override = parse_management_inputs(project_root, container)?;
    resolve_identity(project_root, container_override, current_dir)
}

fn parse_management_inputs(
    project_root: Option<&OsStr>,
    container: Option<&OsStr>,
) -> Result<Option<ContainerName>, Failure> {
    reject_empty(PROJECT_ROOT_ENV, project_root)?;
    reject_empty(CONTAINER_ENV, container)?;
    container.map(parse_container_env).transpose()
}

fn resolve_identity(
    project_root: Option<&OsStr>,
    container_override: Option<ContainerName>,
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<ProjectIdentity, Failure> {
    let project_root = match project_root {
        Some(raw_root) => resolve_provided_root(raw_root)?,
        None => discover_project_root(current_dir)?,
    };
    let container = match container_override {
        Some(container) => container,
        None => container_name(&project_root)?,
    };
    Ok(ProjectIdentity {
        project_root,
        container,
    })
}

fn reject_empty(name: &str, value: Option<&OsStr>) -> Result<(), Failure> {
    if value.is_some_and(|value| value.as_bytes().is_empty()) {
        Err(invalid_environment_variable(
            name,
            Detail::new("value is empty"),
        ))
    } else {
        Ok(())
    }
}

fn parse_container_env(raw: &OsStr) -> Result<ContainerName, Failure> {
    let value = raw.to_str().ok_or_else(|| {
        invalid_environment_variable(CONTAINER_ENV, Detail::new("value is not valid UTF-8"))
    })?;
    ContainerName::parse(value)
        .map_err(|detail| invalid_environment_variable(CONTAINER_ENV, detail))
}

fn resolve_provided_root(raw: &OsStr) -> Result<PathBuf, Failure> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(invalid_environment_variable(
            PROJECT_ROOT_ENV,
            Detail::new("value is not an absolute path"),
        ));
    }

    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(invalid_environment_variable(
                PROJECT_ROOT_ENV,
                Detail::new("value does not exist"),
            ));
        }
        Err(error) => return Err(cannot_resolve_environment_variable(PROJECT_ROOT_ENV, error)),
    };
    if !metadata.is_dir() {
        return Err(invalid_environment_variable(
            PROJECT_ROOT_ENV,
            Detail::new("value is not a directory"),
        ));
    }

    fs::canonicalize(path)
        .map_err(|error| cannot_resolve_environment_variable(PROJECT_ROOT_ENV, error))
}

fn discover_project_root(
    current_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<PathBuf, Failure> {
    let current =
        current_dir().map_err(|error| Failure::cannot("read", "current directory").cause(error))?;
    let canonical = fs::canonicalize(&current).map_err(|error| {
        Failure::cannot(
            "resolve",
            format!("current directory {}", quote(current.display())),
        )
        .cause(error)
    })?;

    for ancestor in canonical.ancestors() {
        if ancestor.join("flake.nix").is_file() {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(Failure::cannot(
        "find",
        format!(
            "{} in {} or any parent directory",
            quote("flake.nix"),
            quote(canonical.display())
        ),
    ))
}

fn container_name(root: &Path) -> Result<ContainerName, Failure> {
    let name = format!("nix-moat-{}-{}", sanitized_basename(root), project_id(root));
    ContainerName::parse(&name)
        .map_err(|detail| Failure::invalid("moat container name").cause(detail))
}

fn project_id(root: &Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    id
}

fn sanitized_basename(root: &Path) -> String {
    let name = root
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn invalid_environment_variable(name: &str, cause: impl std::error::Error + 'static) -> Failure {
    Failure::invalid(format!("environment variable {name}"))
        .cause(cause)
        .hint(HOST_DEVSHELL_HINT)
}

fn cannot_resolve_environment_variable(name: &str, error: io::Error) -> Failure {
    Failure::cannot("resolve", format!("environment variable {name}"))
        .cause(error)
        .hint(HOST_DEVSHELL_HINT)
}

fn shell_quote(bytes: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len() + 2);
    quoted.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            quoted.extend_from_slice(b"'\\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}
