//! Shared protocol, runtime constants, and runtime helpers for nix-moat.
//!
//! The binaries communicate with framed argv over a project-local Unix domain socket.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::Output;

use sha2::{Digest, Sha256};

/// Project-local runtime directory shared by the launcher and `moat-server`.
pub const MOAT_DIR: &str = ".nix-moat";

/// Path to the Unix domain socket, relative to the project root.
pub const SOCKET_PATH: &str = ".nix-moat/server.sock";

/// Creates the private `.nix-moat` runtime directory or tightens an existing one.
///
/// # Errors
///
/// Returns an error when the path exists but is not a directory, or when creating,
/// inspecting, or changing permissions on the directory fails.
pub fn ensure_moat_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::metadata(path)?.is_dir() {
                fs::set_permissions(path, Permissions::from_mode(0o700))?;
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("'{}' exists but is not a directory", path.display()),
                ))
            }
        }
        Err(error) => Err(error),
    }
}

/// Ensures the runtime directory's `.gitignore` ignores all of its contents.
///
/// # Errors
///
/// Returns an error when reading or appending to the `.gitignore` file fails.
pub fn ensure_gitignore(path: &Path) -> io::Result<()> {
    let existing = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };

    if existing
        .split(|byte| *byte == b'\n')
        .any(|line| line == b"*" || line == b"*\r")
    {
        return Ok(());
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        file.write_all(b"\n")?;
    }
    file.write_all(b"*\n")?;
    Ok(())
}

/// Formats bytes as lowercase hexadecimal.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

/// Computes the lowercase hexadecimal SHA-256 digest of bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

/// Formats a failed external command, including trimmed stderr detail when present.
pub fn command_failure(context: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("{context} ({})", output.status)
    } else {
        format!("{context}: {detail}")
    }
}

pub mod ctl_config;
pub mod devshell_cache;
pub mod failure;
pub mod fingerprint;
pub mod launcher_config;
pub mod protocol;
pub mod watch_files;

pub use failure::{CommandFailure, Detail, ExitKind, Failure, Hint, Summary, quote};
