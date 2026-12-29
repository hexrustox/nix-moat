//! Runtime command wrapper publication for the moat container.

use std::env;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix_moat::{Detail, Failure, MOAT_DIR, quote};

const COMMAND_WRAPPER_PACKAGES_ENV: &str = "NIX_MOAT_COMMAND_WRAPPER_PACKAGES";
const RUNTIME_WRAPPER_DIR_NAME: &str = "command-wrapper-binaries";
const RESERVED_WRAPPER_NAMES: &[&str] = &["moat", "moat-ctl"];

/// Publishes runtime command wrappers under `<project root>/.nix-moat/`.
pub(super) fn publish(project_root: &Path) -> Result<(), Failure> {
    let packages = command_wrapper_packages()?;
    let runtime_dir = project_root.join(MOAT_DIR).join(RUNTIME_WRAPPER_DIR_NAME);
    reset_runtime_dir(&runtime_dir)?;
    for package in &packages {
        publish_package_binaries(package, &runtime_dir)?;
    }
    Ok(())
}

fn publish_package_binaries(package: &Path, runtime_dir: &Path) -> Result<(), Failure> {
    let bin_dir = package.join("bin");
    let entries = match fs::read_dir(&bin_dir) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(Failure::cannot(
                "read",
                format!("package bin directory {}", quote(bin_dir.display())),
            )
            .cause(error));
        }
    };

    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            Failure::cannot(
                "read",
                format!("package bin directory {}", quote(bin_dir.display())),
            )
            .cause(error)
        })?;
        names.push(entry.file_name());
    }
    names.sort_by(|left, right| {
        left.as_os_str()
            .as_bytes()
            .cmp(right.as_os_str().as_bytes())
    });

    for name_os in names {
        let source = bin_dir.join(&name_os);
        let Ok(metadata) = fs::metadata(&source) else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !is_valid_wrapper_name(name) || RESERVED_WRAPPER_NAMES.contains(&name) {
            continue;
        }
        let target = runtime_dir.join(name);
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        write_wrapper(&target, name)?;
    }
    Ok(())
}

fn is_valid_wrapper_name(name: &str) -> bool {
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

fn write_wrapper(path: &Path, name: &str) -> Result<(), Failure> {
    let contents = format!("#!/usr/bin/env bash\nexec moat {name} \"$@\"\n");
    let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => {
            return Err(Failure::cannot(
                "write",
                format!("runtime command wrapper {}", quote(path.display())),
            )
            .cause(error));
        }
    };
    file.write_all(contents.as_bytes()).map_err(|error| {
        Failure::cannot(
            "write",
            format!("runtime command wrapper {}", quote(path.display())),
        )
        .cause(error)
    })?;
    fs::set_permissions(path, Permissions::from_mode(0o755)).map_err(|error| {
        Failure::cannot(
            "prepare",
            format!("runtime command wrapper {}", quote(path.display())),
        )
        .cause(error)
    })
}

fn command_wrapper_packages() -> Result<Vec<PathBuf>, Failure> {
    let Some(value) = env::var_os(COMMAND_WRAPPER_PACKAGES_ENV) else {
        return Ok(Vec::new());
    };
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let entries: Vec<String> = serde_json::from_slice(value.as_bytes()).map_err(|error| {
        invalid_packages_env(format!(
            "value must be a JSON array of absolute package paths: {error}"
        ))
    })?;
    let mut packages = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = PathBuf::from(&entry);
        if !path.is_absolute() {
            return Err(invalid_packages_env(format!(
                "package path {} is not absolute",
                quote(entry)
            )));
        }
        packages.push(path);
    }
    Ok(packages)
}

fn invalid_packages_env(cause: String) -> Failure {
    Failure::invalid(format!(
        "environment variable {COMMAND_WRAPPER_PACKAGES_ENV}"
    ))
    .cause(Detail::new(cause))
}

fn reset_runtime_dir(runtime_dir: &Path) -> Result<(), Failure> {
    match fs::symlink_metadata(runtime_dir) {
        Ok(metadata) => {
            let result = if metadata.is_dir() {
                fs::remove_dir_all(runtime_dir)
            } else {
                fs::remove_file(runtime_dir)
            };
            result.map_err(|error| {
                Failure::cannot(
                    "remove",
                    format!(
                        "runtime command wrapper directory {}",
                        quote(runtime_dir.display())
                    ),
                )
                .cause(error)
            })?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Failure::cannot(
                "remove",
                format!(
                    "runtime command wrapper directory {}",
                    quote(runtime_dir.display())
                ),
            )
            .cause(error));
        }
    }
    DirBuilder::new()
        .mode(0o755)
        .create(runtime_dir)
        .map_err(|error| {
            Failure::cannot(
                "create",
                format!(
                    "runtime command wrapper directory {}",
                    quote(runtime_dir.display())
                ),
            )
            .cause(error)
        })?;
    fs::set_permissions(runtime_dir, Permissions::from_mode(0o755)).map_err(|error| {
        Failure::cannot(
            "prepare",
            format!(
                "runtime command wrapper directory {}",
                quote(runtime_dir.display())
            ),
        )
        .cause(error)
    })
}
