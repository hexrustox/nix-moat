//! Nix validity-database dumping, parsing, normalization, and Nix store
//! initialization/loading helpers for base store layers.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::harness::{output_text, unique_name};

use super::VolumeInfo;

pub(super) const VALIDITY_DB_FILE: &str = "db.sqlite";
pub(super) const VALIDITY_DB_SCHEMA_FILE: &str = "schema";
pub(super) const VALIDITY_DB_CANONICAL_FILES: [&str; 2] =
    [VALIDITY_DB_FILE, VALIDITY_DB_SCHEMA_FILE];
pub(super) const VALIDITY_DB_SNAPSHOT_FILES: [&str; 4] = [
    VALIDITY_DB_FILE,
    VALIDITY_DB_SCHEMA_FILE,
    "db.sqlite-wal",
    "db.sqlite-shm",
];
pub(super) const VALIDITY_DB_VOLATILE_FILES: [&str; 4] =
    ["big-lock", "reserved", "db.sqlite-wal", "db.sqlite-shm"];

pub(super) fn validity_db_path(volume: &VolumeInfo) -> PathBuf {
    volume.mountpoint.join("var/nix/db/db.sqlite")
}

fn dump_validity_db_from_state_dir(state_dir: &Path, context: &str) -> Result<Vec<u8>, String> {
    let output = Command::new("nix-store")
        .arg("--dump-db")
        .env("NIX_STATE_DIR", state_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{context}; failed to run 'nix-store --dump-db': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --dump-db' failed; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

pub(super) fn dump_validity_db_from_db_dir(
    db_dir: &Path,
    context: &str,
) -> Result<Vec<u8>, String> {
    let db_path = db_dir.join(VALIDITY_DB_FILE);
    if !db_path.is_file() {
        return Err(format!(
            "{context}; Nix validity database '{}' does not exist",
            db_path.display()
        ));
    }
    let temp_root = std::env::temp_dir().join(unique_name("nix-moat-validity-db-dump"));
    let temp_state = temp_root.join("var/nix");
    let temp_db_dir = temp_state.join("db");
    let snapshot = (|| -> Result<Vec<u8>, String> {
        fs::create_dir_all(&temp_db_dir).map_err(|error| {
            format!(
                "{context}; cannot create temporary validity database directory '{}': {error}",
                temp_db_dir.display()
            )
        })?;
        for file in VALIDITY_DB_SNAPSHOT_FILES {
            let source = db_dir.join(file);
            if source.exists() {
                fs::copy(&source, temp_db_dir.join(file)).map_err(|error| {
                    format!(
                        "{context}; cannot copy validity database file '{}' for read-only dump: {error}",
                        source.display()
                    )
                })?;
            }
        }
        dump_validity_db_from_state_dir(&temp_state, context)
    })();
    let _ = fs::remove_dir_all(&temp_root);
    snapshot
}

pub(super) fn dump_validity_db(volume: &VolumeInfo) -> Vec<u8> {
    let db_path = validity_db_path(volume);
    assert!(
        db_path.is_file(),
        "Nix validity database '{}' should exist before inspecting mutation state",
        db_path.display()
    );
    dump_validity_db_from_db_dir(
        db_path.parent().unwrap_or_else(|| {
            panic!(
                "Nix validity database path '{}' should have a parent directory",
                db_path.display()
            )
        }),
        &format!(
            "failed to dump Nix validity database '{}'",
            db_path.display()
        ),
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

pub(super) fn parse_validity_db_dump_paths(bytes: &[u8]) -> Result<BTreeSet<String>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("Nix validity database dump is not valid UTF-8: {error}"))?;
    let mut lines = text.lines();
    let mut registered = BTreeSet::new();
    while let Some(path) = lines.next() {
        if path.is_empty() {
            continue;
        }
        if !path.starts_with("/nix/store/") {
            return Err(format!(
                "Nix validity database dump path record is not a Nix store path: {path:?}"
            ));
        }
        let hash = lines
            .next()
            .ok_or_else(|| format!("Nix validity database dump record for '{path}' lacks hash"))?;
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid hash {hash:?}"
            ));
        }
        let nar_size = lines.next().ok_or_else(|| {
            format!("Nix validity database dump record for '{path}' lacks nar size")
        })?;
        if nar_size.is_empty() || !nar_size.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid nar size {nar_size:?}"
            ));
        }
        let deriver = lines.next().ok_or_else(|| {
            format!("Nix validity database dump record for '{path}' lacks deriver")
        })?;
        if !deriver.is_empty() && !deriver.starts_with("/nix/store/") {
            return Err(format!(
                "Nix validity database dump record for '{path}' has invalid deriver {deriver:?}"
            ));
        }
        let reference_count = lines
            .next()
            .ok_or_else(|| {
                format!("Nix validity database dump record for '{path}' lacks reference count")
            })?
            .parse::<usize>()
            .map_err(|error| {
                format!(
                    "Nix validity database dump record for '{path}' has invalid reference count: {error}"
                )
            })?;
        for _ in 0..reference_count {
            let reference = lines.next().ok_or_else(|| {
                format!(
                    "Nix validity database dump record for '{path}' is missing a listed reference"
                )
            })?;
            if !reference.starts_with("/nix/store/") {
                return Err(format!(
                    "Nix validity database dump record for '{path}' has invalid reference {reference:?}"
                ));
            }
        }
        registered.insert(path.to_owned());
    }
    Ok(registered)
}

pub(crate) fn validity_db_registered_paths(volume: &VolumeInfo) -> BTreeSet<String> {
    let dump = dump_validity_db(volume);
    parse_validity_db_dump_paths(&dump).unwrap_or_else(|error| {
        panic!(
            "failed to parse Nix validity database dump for volume '{}': {error}",
            volume.name
        )
    })
}

pub(crate) fn validity_db_registered_paths_at_mount(
    mountpoint: &Path,
    context: &str,
) -> BTreeSet<String> {
    let dump = dump_validity_db_from_db_dir(&mountpoint.join("var/nix/db"), context)
        .unwrap_or_else(|reason| panic!("{reason}"));
    parse_validity_db_dump_paths(&dump)
        .unwrap_or_else(|error| panic!("{context}; cannot parse validity database dump: {error}"))
}

pub(crate) fn validity_db_registered_paths_from_dump(
    dump: &[u8],
    context: &str,
) -> BTreeSet<String> {
    parse_validity_db_dump_paths(dump)
        .unwrap_or_else(|error| panic!("{context}; cannot parse validity database dump: {error}"))
}

pub(super) fn run_nix_store_init(
    root: &Path,
    description: &str,
    context: &str,
) -> Result<(), String> {
    let state_dir = root.join("var/nix");
    let store_dir = root.join("store");
    let output = Command::new("nix-store")
        .arg("--init")
        .env("NIX_STATE_DIR", &state_dir)
        .env("NIX_STORE_DIR", &store_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!("{context}; failed to initialize Nix store layout in {description}: {error}")
        })?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --init' failed in {description}; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(())
}

pub(super) fn run_nix_store_load_db(
    root: &Path,
    db_dump: &[u8],
    description: &str,
    context: &str,
) -> Result<(), String> {
    let state_dir = root.join("var/nix");
    let mut child = Command::new("nix-store")
        .arg("--load-db")
        .env("NIX_STATE_DIR", &state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            format!("{context}; failed to start 'nix-store --load-db' for {description}: {error}")
        })?;
    let mut stdin = child.stdin.take().ok_or_else(|| {
        format!("{context}; 'nix-store --load-db' stdin is unavailable for {description}")
    })?;
    stdin.write_all(db_dump).map_err(|error| {
        format!(
            "{context}; cannot write validity database dump to 'nix-store --load-db' for {description}: {error}"
        )
    })?;
    drop(stdin);
    let output = child.wait_with_output().map_err(|error| {
        format!("{context}; failed waiting for 'nix-store --load-db' for {description}: {error}")
    })?;
    if !output.status.success() {
        return Err(format!(
            "{context}; 'nix-store --load-db' failed for {description}; status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        ));
    }
    Ok(())
}

pub(super) fn remove_volatile_validity_db_files(root: &Path, context: &str) -> Result<(), String> {
    for file in VALIDITY_DB_VOLATILE_FILES {
        let path = root.join("var/nix/db").join(file);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "{context}; cannot remove volatile Nix state file '{}': {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Rewrites a dependency volume's validity database through Nix's own
/// dump/init/load path so the base lower holds a canonical database plus
/// schema with no SQLite sidecars, locks, or reserved files. Composing the
/// binaries database over this lower must not merge stale dependency WAL/SHM
/// sidecars or lock state into the visible database.
pub(super) fn normalize_volume_validity_db(
    volume: &VolumeInfo,
    context: &str,
) -> Result<(), String> {
    let db_dump = dump_validity_db_from_db_dir(&volume.mountpoint.join("var/nix/db"), context)?;
    let temp_root = std::env::temp_dir().join(unique_name("nix-moat-normalize-db"));
    let result = (|| -> Result<(), String> {
        fs::create_dir_all(temp_root.join("store"))
            .and_then(|()| fs::create_dir_all(temp_root.join("var/nix")))
            .map_err(|error| {
                format!(
                    "{context}; cannot create temporary validity database root '{}': {error}",
                    temp_root.display()
                )
            })?;
        run_nix_store_init(&temp_root, "temporary validity database", context)?;
        run_nix_store_load_db(&temp_root, &db_dump, "temporary validity database", context)?;
        remove_volatile_validity_db_files(&temp_root, context)?;
        let volume_db_dir = volume.mountpoint.join("var/nix/db");
        for file in VALIDITY_DB_CANONICAL_FILES {
            let source = temp_root.join("var/nix/db").join(file);
            let destination = volume_db_dir.join(file);
            let temp_destination =
                volume_db_dir.join(format!(".{file}.nix-moat-normalize-{}", unique_name("tmp")));
            fs::copy(&source, &temp_destination).map_err(|error| {
                format!(
                    "{context}; cannot stage normalized validity database file '{}': {error}",
                    destination.display()
                )
            })?;
            fs::rename(&temp_destination, &destination).map_err(|error| {
                format!(
                    "{context}; cannot replace validity database file '{}' with normalized copy: {error}",
                    destination.display()
                )
            })?;
        }
        for file in VALIDITY_DB_VOLATILE_FILES {
            let path = volume_db_dir.join(file);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "{context}; cannot remove volatile dependency validity database file '{}': {error}",
                        path.display()
                    ));
                }
            }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&temp_root);
    result
}
