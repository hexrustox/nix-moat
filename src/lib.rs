//! Shared protocol, runtime constants, and runtime helpers for nix-moat.
//!
//! The binaries communicate with a versioned, bidirectional framed protocol over
//! a project-local Unix domain socket.

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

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

/// Quotes arbitrary bytes as one POSIX shell word.
///
/// Single quotes wrap the value and embedded single quotes are escaped as
/// `'\''`, so the result is safe to place in generated shell scripts and
/// `export` assignments without further escaping.
#[must_use]
pub fn shell_quote(bytes: &[u8]) -> Vec<u8> {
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

/// Reads and removes an environment variable from the process environment.
///
/// Call this during single-threaded startup before spawning any child process.
#[must_use]
pub fn take_env_var(name: &str) -> Option<OsString> {
    let value = env::var_os(name);
    // SAFETY: Binaries call this during single-threaded startup before spawning
    // any child process, so no other thread accesses the process environment.
    unsafe {
        env::remove_var(name);
    }
    value
}

mod config_json;

pub mod client_config;
pub mod command_wrappers;
pub mod ctl_config;
pub mod devshell_cache;
pub mod devshell_name;
pub mod env_spec;
pub mod evaluation_snapshot;
pub mod exit;
pub mod failure;
pub mod fingerprint;
pub mod forwarding;
pub mod launcher_config;
pub mod moat_dev_shell_fingerprint;
pub mod owned_environment;
pub mod podman;
pub mod project_identity;
pub mod protocol;
pub mod server_start_wait;
pub mod startup_handshake;
pub mod watch_files;

#[cfg(test)]
mod test_support;

pub use failure::{CommandFailure, Detail, ExitKind, Failure, Hint, Summary, quote, spawn_failure};
