//! Canonical watch-file list normalization and fingerprinting.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use digest_io::HashWriter;
use sha2::Sha256;

use crate::hex_encode;

type FingerprintWriter = HashWriter<Sha256, io::Sink>;

/// Validates and normalizes configured watch-file paths.
///
/// Paths must stay within the project root. The returned list keeps each
/// configured path's exact bytes (so different spellings remain distinct),
/// sorted by raw path bytes and deduplicated.
///
/// # Errors
///
/// Returns an error when a configured watch path is absolute or escapes the
/// project root.
pub fn normalize_watch_files(configured: &[OsString]) -> Result<Vec<&OsStr>, String> {
    for watch_file in configured {
        validate_watch_path(watch_file.as_os_str())?;
    }

    let mut watch_files: Vec<&OsStr> = configured
        .iter()
        .map(OsString::as_os_str)
        .collect::<Vec<_>>();
    watch_files.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    watch_files.dedup_by(|left, right| left.as_bytes() == right.as_bytes());
    Ok(watch_files)
}

/// Computes the watch-files fingerprint for the given project root.
///
/// The fingerprint covers each normalized watch file's configured path bytes
/// and either its content or a missing-file marker.
///
/// # Errors
///
/// Returns an error when a configured watch path is invalid, cannot be
/// inspected or read, is not a regular file, or changes while being read.
pub fn watch_files_fingerprint(root: &Path, configured: &[OsString]) -> Result<String, String> {
    let watch_files = normalize_watch_files(configured)?;

    let mut writer = FingerprintWriter::new(io::sink());
    for watch_file in watch_files {
        fingerprint_watch_file(root, watch_file, &mut writer)?;
    }

    Ok(fingerprint_hex(writer))
}

fn validate_watch_path(configured: &OsStr) -> Result<(), String> {
    let path = Path::new(configured);
    let mut depth = 0_usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    format!(
                        "watch file path '{}' escapes the project root",
                        configured.to_string_lossy()
                    )
                })?;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "watch file path '{}' must be relative to the project root",
                    configured.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
}

fn fingerprint_watch_file(
    root: &Path,
    configured: &OsStr,
    writer: &mut FingerprintWriter,
) -> Result<(), String> {
    let display = configured.to_string_lossy();
    let full_path = root.join(configured);
    let metadata = match fs::metadata(&full_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_missing_watch_file(writer, configured)?;
            return Ok(());
        }
        Err(error) => {
            return Err(format!("failed to inspect watch file '{display}': {error}"));
        }
    };
    if metadata.is_dir() {
        return Err(format!("watch file '{display}' is a directory"));
    }
    if !metadata.is_file() {
        return Err(format!("watch file '{display}' is not a regular file"));
    }
    let length =
        u32::try_from(metadata.len()).map_err(|_| "fingerprint entry is too large".to_owned())?;

    // Open before writing the entry header so a file that disappears between
    // metadata inspection and opening is still fingerprinted as missing.
    let file = match File::open(&full_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_missing_watch_file(writer, configured)?;
            return Ok(());
        }
        Err(error) => return Err(format!("failed to read watch file '{display}': {error}")),
    };

    write_length_prefixed(writer, configured.as_bytes())?;
    write_bytes(writer, &[1])?;
    write_bytes(writer, &length.to_le_bytes())?;
    let mut limited = file.take(u64::from(length) + 1);
    let copied = io::copy(&mut limited, writer)
        .map_err(|error| format!("failed to read watch file '{display}': {error}"))?;
    if copied != u64::from(length) {
        return Err(format!("watch file '{display}' changed while being read"));
    }
    Ok(())
}

fn write_missing_watch_file(
    writer: &mut FingerprintWriter,
    configured: &OsStr,
) -> Result<(), String> {
    write_length_prefixed(writer, configured.as_bytes())?;
    write_bytes(writer, &[0])
}

fn write_length_prefixed(writer: &mut FingerprintWriter, bytes: &[u8]) -> Result<(), String> {
    let length =
        u32::try_from(bytes.len()).map_err(|_| "fingerprint entry is too large".to_owned())?;
    write_bytes(writer, &length.to_le_bytes())?;
    write_bytes(writer, bytes)
}

fn write_bytes(writer: &mut FingerprintWriter, bytes: &[u8]) -> Result<(), String> {
    writer
        .write_all(bytes)
        .map_err(|error| format!("failed to update fingerprint: {error}"))
}

fn fingerprint_hex(writer: FingerprintWriter) -> String {
    hex_encode(&writer.finalize())
}
