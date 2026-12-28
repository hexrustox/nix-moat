//! Runtime generation and atomic publication of host command wrappers.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ctl_config::CommandWrapper;
use crate::failure::{Detail, Failure, quote};
use crate::fingerprint::Fingerprint;
use crate::podman;
use crate::{MOAT_DIR, ensure_gitignore, ensure_moat_dir, shell_quote};

/// Environment variable exporting the generated command wrapper `bin` directory.
pub const COMMAND_WRAPPER_DIR_ENV: &str = "NIX_MOAT_COMMAND_WRAPPER_DIR";

/// Pattern accepted for generated command wrapper names.
pub const WRAPPER_NAME_PATTERN: &str = "[A-Za-z0-9_][A-Za-z0-9._+-]*";

/// Returns whether `name` is a valid command wrapper file name.
#[must_use]
pub fn is_valid_wrapper_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    characters.all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '+' | '-')
    })
}

/// Validates a command wrapper name against the shell command name grammar.
///
/// # Errors
///
/// Returns a detail naming the invalid wrapper name and the required pattern.
pub fn validate_wrapper_name(name: &str) -> Result<(), Detail> {
    if is_valid_wrapper_name(name) {
        Ok(())
    } else {
        Err(Detail::new(format!(
            "name {} must match {}",
            quote(name),
            quote(WRAPPER_NAME_PATTERN)
        )))
    }
}

/// Generates and publishes command wrappers for a host devshell entry.
///
/// Returns `Ok(None)` without touching the filesystem or running `podman` when
/// `wrappers` is empty. Otherwise resolves package entries by inspecting their
/// `bin` output in `container`, resolves wrappers in declaration order, skips
/// duplicate names after the first occurrence, and publishes the scripts under
/// `<project root>/.nix-moat/command-wrappers/<hash>/bin`.
///
/// # Errors
///
/// Returns a structured failure when a package cannot be inspected, a
/// discovered name is invalid, or preparing, writing, or atomically publishing
/// the wrapper directory fails.
pub fn generate(
    project_root: &Path,
    container: &str,
    moat_client_path: &str,
    wrappers: &[CommandWrapper],
) -> Result<Option<PathBuf>, Failure> {
    if wrappers.is_empty() {
        return Ok(None);
    }

    let resolved = resolve_wrappers(container, wrappers)?;
    let hash = wrappers_fingerprint(moat_client_path, wrappers)?;

    let moat_dir = project_root.join(MOAT_DIR);
    ensure_moat_dir(&moat_dir)
        .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
    let gitignore = moat_dir.join(".gitignore");
    ensure_gitignore(&gitignore)
        .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;

    let wrappers_root = moat_dir.join("command-wrappers");
    ensure_private_directory(&wrappers_root, "command wrapper directory")?;
    let target = wrappers_root.join(hash);
    let target_bin = target.join("bin");
    if target_bin.is_dir() {
        return Ok(Some(target_bin));
    }
    if target.exists() {
        return Err(Failure::cannot(
            "reuse",
            format!("command wrapper directory {}", quote(target.display())),
        )
        .cause(Detail::new(
            "existing path is not a completed wrapper directory",
        )));
    }

    let mut staging = create_staging_directory(&wrappers_root)?;
    let staging_bin = staging.path().join("bin");
    ensure_private_directory(&staging_bin, "staged command wrapper directory")?;
    fs::set_permissions(&staging_bin, Permissions::from_mode(0o755)).map_err(|error| {
        Failure::cannot(
            "prepare",
            format!(
                "staged command wrapper directory {}",
                quote(staging_bin.display())
            ),
        )
        .cause(error)
    })?;

    for wrapper in &resolved {
        let script = render_script(moat_client_path, wrapper);
        let path = staging_bin.join(&wrapper.name);
        write_executable(&path, &script)?;
    }

    match fs::rename(staging.path(), &target) {
        Ok(()) => {
            staging.disarm();
            Ok(Some(target_bin))
        }
        Err(_error) if target_bin.is_dir() => {
            // Another invocation published the same completed hash directory
            // concurrently. Reuse it and let the staging guard clean up.
            Ok(Some(target_bin))
        }
        Err(error) => Err(Failure::cannot(
            "publish",
            format!("command wrapper directory {}", quote(target.display())),
        )
        .cause(error)),
    }
}

/// Renders the shell export assignment for a published wrapper `bin` directory.
#[must_use]
pub fn render_shell_export(bin_dir: &Path) -> Vec<u8> {
    let mut output = Vec::new();
    output.extend_from_slice(b"export ");
    output.extend_from_slice(COMMAND_WRAPPER_DIR_ENV.as_bytes());
    output.push(b'=');
    output.extend_from_slice(&shell_quote(bin_dir.as_os_str().as_bytes()));
    output.push(b'\n');
    output
}

struct ResolvedWrapper {
    name: String,
    options: Vec<String>,
    command: Vec<String>,
}

fn resolve_wrappers(
    container: &str,
    wrappers: &[CommandWrapper],
) -> Result<Vec<ResolvedWrapper>, Failure> {
    let mut resolved = Vec::new();
    let mut names = HashSet::new();
    for wrapper in wrappers {
        match wrapper {
            CommandWrapper::Spec {
                name,
                command,
                options,
            } => {
                if names.insert(name.clone()) {
                    resolved.push(ResolvedWrapper {
                        name: name.clone(),
                        options: options.clone(),
                        command: command.clone(),
                    });
                }
            }
            CommandWrapper::Package { store_path } => {
                for name in inspect_package_bin(container, store_path)? {
                    if names.insert(name.clone()) {
                        resolved.push(ResolvedWrapper {
                            command: vec![name.clone()],
                            name,
                            options: Vec::new(),
                        });
                    }
                }
            }
        }
    }
    Ok(resolved)
}

enum PackageBinInspection {
    MissingStorePath,
    MissingBinDirectory,
    Empty,
    Entries(Vec<Vec<u8>>),
}

fn inspect_package_bin(container: &str, store_path: &str) -> Result<Vec<String>, Failure> {
    let output = podman::inspect_package_bin(container, store_path).map_err(|error| {
        error.into_failure(
            "inspect",
            format!(
                "package {} in moat container {}",
                quote(store_path),
                quote(container)
            ),
        )
    })?;
    let inspection = parse_package_bin_inspection(&output.stdout).map_err(|detail| {
        Failure::cannot("inspect", format!("package {}", quote(store_path))).cause(detail)
    })?;
    match inspection {
        PackageBinInspection::MissingStorePath => {
            Err(
                Failure::cannot("inspect", format!("package {}", quote(store_path))).cause(
                    Detail::new("store path does not exist in the moat container"),
                ),
            )
        }
        PackageBinInspection::MissingBinDirectory => {
            Err(
                Failure::cannot("inspect", format!("package {}", quote(store_path))).cause(
                    Detail::new("bin directory is missing from the package output"),
                ),
            )
        }
        PackageBinInspection::Empty => Err(Failure::cannot(
            "inspect",
            format!("package {}", quote(store_path)),
        )
        .cause(Detail::new("bin directory contains no usable executables"))),
        PackageBinInspection::Entries(entries) => {
            let mut names = Vec::with_capacity(entries.len());
            for entry in entries {
                let name = String::from_utf8_lossy(&entry).into_owned();
                validate_wrapper_name(&name).map_err(|detail| {
                    Failure::invalid(format!(
                        "command wrapper name {} for package {}",
                        quote(&name),
                        quote(store_path)
                    ))
                    .cause(detail)
                })?;
                names.push(name);
            }
            names.sort();
            Ok(names)
        }
    }
}

fn parse_package_bin_inspection(stdout: &[u8]) -> Result<PackageBinInspection, Detail> {
    let body = stdout
        .strip_suffix(&[0])
        .ok_or_else(|| Detail::new("package bin inspection output is not NUL-terminated"))?;
    let mut fields = body.split(|byte| *byte == 0);
    let status = fields
        .next()
        .ok_or_else(|| Detail::new("package bin inspection output is empty"))?;
    match status {
        b"missing-store" => {
            ensure_no_more_fields(fields)?;
            Ok(PackageBinInspection::MissingStorePath)
        }
        b"missing-bin" => {
            ensure_no_more_fields(fields)?;
            Ok(PackageBinInspection::MissingBinDirectory)
        }
        b"empty" => {
            ensure_no_more_fields(fields)?;
            Ok(PackageBinInspection::Empty)
        }
        b"ok" => {
            let entries: Vec<Vec<u8>> = fields.map(<[u8]>::to_vec).collect();
            if entries.is_empty() || entries.iter().any(Vec::is_empty) {
                return Err(Detail::new(
                    "package bin inspection output listed no valid entries",
                ));
            }
            Ok(PackageBinInspection::Entries(entries))
        }
        _ => Err(Detail::new("unexpected package bin inspection output")),
    }
}

fn ensure_no_more_fields<'a>(mut fields: impl Iterator<Item = &'a [u8]>) -> Result<(), Detail> {
    if fields.next().is_some() {
        Err(Detail::new("unexpected package bin inspection output"))
    } else {
        Ok(())
    }
}

fn render_script(moat_client_path: &str, wrapper: &ResolvedWrapper) -> Vec<u8> {
    let mut script = Vec::from(&b"#!/bin/sh\nexec "[..]);
    let mut first = true;
    for token in std::iter::once(moat_client_path)
        .chain(wrapper.options.iter().map(String::as_str))
        .chain(wrapper.command.iter().map(String::as_str))
    {
        if !first {
            script.push(b' ');
        }
        first = false;
        script.extend_from_slice(&shell_quote(token.as_bytes()));
    }
    script.extend_from_slice(b" \"$@\"\n");
    script
}

fn wrappers_fingerprint(
    moat_client_path: &str,
    wrappers: &[CommandWrapper],
) -> Result<String, Failure> {
    let mut fingerprint = Fingerprint::new();
    fingerprint.write_length_prefixed(moat_client_path.as_bytes())?;
    let count = u32::try_from(wrappers.len()).map_err(|_| {
        Failure::cannot("fingerprint", "command wrappers").cause(Detail::new(
            "too many wrappers for the 32-bit length prefix",
        ))
    })?;
    fingerprint.write_bytes(&count.to_le_bytes())?;
    for wrapper in wrappers {
        match wrapper {
            CommandWrapper::Package { store_path } => {
                fingerprint.write_length_prefixed(b"package")?;
                fingerprint.write_length_prefixed(store_path.as_bytes())?;
            }
            CommandWrapper::Spec {
                name,
                command,
                options,
            } => {
                fingerprint.write_length_prefixed(b"spec")?;
                fingerprint.write_length_prefixed(name.as_bytes())?;
                write_tokens(&mut fingerprint, command)?;
                write_tokens(&mut fingerprint, options)?;
            }
        }
    }
    Ok(fingerprint.finish())
}

fn write_tokens(fingerprint: &mut Fingerprint, tokens: &[String]) -> Result<(), Failure> {
    let count = u32::try_from(tokens.len()).map_err(|_| {
        Failure::cannot("fingerprint", "command wrapper tokens")
            .cause(Detail::new("too many tokens for the 32-bit length prefix"))
    })?;
    fingerprint.write_bytes(&count.to_le_bytes())?;
    for token in tokens {
        fingerprint.write_length_prefixed(token.as_bytes())?;
    }
    Ok(())
}

fn ensure_private_directory(path: &Path, description: &str) -> Result<(), Failure> {
    match DirBuilder::new().mode(0o700).recursive(true).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => {
            return Err(Failure::cannot(
                "create",
                format!("{description} {}", quote(path.display())),
            )
            .cause(error));
        }
    }
    fs::set_permissions(path, Permissions::from_mode(0o700)).map_err(|error| {
        Failure::cannot(
            "prepare",
            format!("{description} {}", quote(path.display())),
        )
        .cause(error)
    })
}

struct StagingDirectory {
    path: PathBuf,
    armed: bool,
}

impl StagingDirectory {
    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn create_staging_directory(parent: &Path) -> Result<StagingDirectory, Failure> {
    for attempt in 0..100_u32 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = parent.join(format!(".staging-{}-{nanos}-{attempt}", std::process::id()));
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                return Ok(StagingDirectory { path, armed: true });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(Failure::cannot(
                    "create",
                    format!(
                        "staging command wrapper directory {}",
                        quote(path.display())
                    ),
                )
                .cause(error));
            }
        }
    }
    Err(
        Failure::cannot("create", "staging command wrapper directory").cause(Detail::new(
            "could not allocate a unique temporary directory",
        )),
    )
}

fn write_executable(path: &Path, contents: &[u8]) -> Result<(), Failure> {
    let mut file = fs::File::create(path).map_err(|error| {
        Failure::cannot(
            "write",
            format!("command wrapper {}", quote(path.display())),
        )
        .cause(error)
    })?;
    file.write_all(contents).map_err(|error| {
        Failure::cannot(
            "write",
            format!("command wrapper {}", quote(path.display())),
        )
        .cause(error)
    })?;
    fs::set_permissions(path, Permissions::from_mode(0o755)).map_err(|error| {
        Failure::cannot(
            "prepare",
            format!("command wrapper {}", quote(path.display())),
        )
        .cause(error)
    })
}

#[cfg(test)]
mod tests {
    use super::{is_valid_wrapper_name, validate_wrapper_name};

    #[test]
    fn wrapper_name_grammar_accepts_common_command_names() {
        for name in [
            "cargo", "python3", "foo.bar", "foo+bar", "foo-bar", "_tool", "A1",
        ] {
            assert!(
                is_valid_wrapper_name(name),
                "wrapper name {name:?} should be accepted"
            );
        }
    }

    #[test]
    fn wrapper_name_grammar_rejects_symbols_spaces_and_empty_names() {
        for name in ["", "-tool", ".tool", "+tool", "a/b", "a b", "a\tb", "naïve"] {
            assert!(
                !is_valid_wrapper_name(name),
                "wrapper name {name:?} should be rejected"
            );
        }
    }

    #[test]
    fn invalid_wrapper_name_detail_names_value_and_pattern() {
        let detail = validate_wrapper_name("bad/name").expect_err("slash name must be rejected");
        assert_eq!(
            detail.to_string(),
            "name 'bad/name' must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
            "validation detail must name the invalid wrapper name and grammar"
        );
        let quoted = validate_wrapper_name("bad'name")
            .expect_err("name with a single quote must be rejected");
        assert_eq!(
            quoted.to_string(),
            "name \"bad'name\" must match '[A-Za-z0-9_][A-Za-z0-9._+-]*'",
            "validation detail must use double quotes when the invalid name contains a single quote"
        );
    }
}
