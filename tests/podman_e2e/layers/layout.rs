//! Host filesystem inspection and shared layout validation for clean base
//! layers and FUSE warming deltas.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::fixture::EvaluatedFixture;
use crate::harness::{LAYER_KEY_LABEL, VolumeInfo};

use super::validity_db::{
    VALIDITY_DB_CANONICAL_FILES, dump_validity_db_from_db_dir, parse_validity_db_dump_paths,
    validity_db_path,
};
use super::{
    BINARIES_LAYER_INDEX, DEPENDENCIES_LAYER_INDEX, LAYERS, LayerKind, missing_store_paths,
    required_layer_store_paths, store_path_basename,
};

pub(crate) const REQUIRED_EMPTY_NIX_STATE_DIRS: [&str; 3] = [
    "var/nix/profiles/per-user",
    "var/nix/gcroots/per-user",
    "var/nix/temproots",
];

const STORE_DIR: &str = "store";
const STORE_LINKS_ENTRY: &str = ".links";
const WHITEOUT_PREFIX: &str = ".wh.";
const CLEAN_LAYER_ROOT_ENTRIES: [&str; 2] = ["store", "var"];
const CLEAN_LAYER_VAR_ENTRIES: [&str; 1] = ["nix"];
const CLEAN_LAYER_NIX_STATE_ENTRIES: [&str; 4] = ["db", "gcroots", "profiles", "temproots"];
const CLEAN_LAYER_PROFILE_PARENT_ENTRIES: [&str; 1] = ["per-user"];

fn is_valid_store_entry_name(name: &str) -> bool {
    const NIX_BASE32: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    let Some((hash, entry_name)) = name.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash
            .bytes()
            .all(|byte| NIX_BASE32.contains(char::from(byte)))
        && !entry_name.is_empty()
}

pub(super) fn list_directory_names(
    directory: &Path,
    context: &str,
) -> Result<BTreeSet<String>, String> {
    let entries = fs::read_dir(directory).map_err(|error| {
        format!(
            "{context}; cannot read directory '{}': {error}",
            directory.display()
        )
    })?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "{context}; cannot read entry in directory '{}': {error}",
                directory.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|name| {
            format!(
                "{context}; directory '{}' contains non-UTF-8 entry name {name:?}",
                directory.display()
            )
        })?;
        names.insert(name);
    }
    Ok(names)
}

fn assert_directory_entries(
    directory: &Path,
    expected: &[&str],
    context: &str,
    description: &str,
) -> Result<(), String> {
    let expected: BTreeSet<String> = expected.iter().map(|name| (*name).to_owned()).collect();
    let actual = list_directory_names(directory, context)?;
    if actual != expected {
        return Err(format!(
            "{context}; {description} has unexpected entries under '{}'; expected {expected:?}; actual {actual:?}",
            directory.display()
        ));
    }
    Ok(())
}

fn list_xattr_names(path: &Path, context: &str) -> Result<Vec<String>, String> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        format!(
            "{context}; path '{}' contains an interior NUL byte",
            path.display()
        )
    })?;
    // SAFETY: `c_path` is a valid NUL-terminated path. A null buffer with size
    // 0 asks `llistxattr` only for the required attribute-name buffer size.
    let size = unsafe { libc::llistxattr(c_path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(Vec::new());
        }
        return Err(format!(
            "{context}; cannot list extended attributes of '{}': {error}",
            path.display()
        ));
    }
    let size = usize::try_from(size).map_err(|error| {
        format!(
            "{context}; extended attribute list size for '{}' is invalid: {error}",
            path.display()
        )
    })?;
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0_u8; size];
    // SAFETY: `buffer` is writable for `buffer.len()` bytes and `c_path` is a
    // valid NUL-terminated path.
    let read = unsafe {
        libc::llistxattr(
            c_path.as_ptr(),
            buffer.as_mut_ptr().cast::<libc::c_char>(),
            buffer.len(),
        )
    };
    if read < 0 {
        return Err(format!(
            "{context}; cannot list extended attributes of '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    let read = usize::try_from(read).map_err(|error| {
        format!(
            "{context}; extended attribute list length for '{}' is invalid: {error}",
            path.display()
        )
    })?;
    Ok(buffer[..read]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

fn validate_no_whiteouts_or_overlay_xattrs(
    root: &Path,
    role: &str,
    context: &str,
) -> Result<(), String> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            format!(
                "{context}; cannot inspect {role} directory '{}': {error}",
                directory.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "{context}; cannot inspect entry in {role} directory '{}': {error}",
                    directory.display()
                )
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(WHITEOUT_PREFIX) {
                return Err(format!(
                    "{context}; {role} at '{}' contains whiteout entry '{name}'",
                    root.display()
                ));
            }
            for xattr in list_xattr_names(&path, context)? {
                if xattr.contains("overlay") || xattr.contains("fuseoverlayfs") {
                    return Err(format!(
                        "{context}; {role} at '{}' contains overlay extended attribute '{xattr}' on '{}'",
                        root.display(),
                        path.display()
                    ));
                }
            }
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                format!(
                    "{context}; cannot inspect {role} entry '{}': {error}",
                    path.display()
                )
            })?;
            if metadata.file_type().is_char_device() {
                return Err(format!(
                    "{context}; {role} at '{}' contains whiteout device entry '{}'",
                    root.display(),
                    path.display()
                ));
            }
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

fn validate_layer_root_entries(root: &Path, role: &str, context: &str) -> Result<(), String> {
    let root_names = list_directory_names(root, context)?;
    let unexpected: Vec<&str> = root_names
        .iter()
        .map(String::as_str)
        .filter(|name| !CLEAN_LAYER_ROOT_ENTRIES.contains(name))
        .collect();
    if !unexpected.is_empty() {
        return Err(format!(
            "{context}; {role} at '{}' contains unexpected root entries {unexpected:?}; expected only 'store' and 'var'",
            root.display()
        ));
    }
    Ok(())
}

fn validate_layer_store_directory(
    root: &Path,
    role: &str,
    context: &str,
) -> Result<PathBuf, String> {
    let store = root.join(STORE_DIR);
    if !store.is_dir() {
        return Err(format!(
            "{context}; {role} is missing its store directory '{}'",
            store.display()
        ));
    }
    Ok(store)
}

fn validate_links_directory(
    store: &Path,
    role: &str,
    context: &str,
    require_empty: bool,
) -> Result<(), String> {
    let links = store.join(STORE_LINKS_ENTRY);
    if !links.is_dir() {
        return Err(format!(
            "{context}; {role} is missing its '.links' directory '{}'",
            links.display()
        ));
    }
    if require_empty {
        assert_directory_entries(
            &links,
            &[],
            context,
            &format!("{role} '.links' directory '{}'", links.display()),
        )?;
    }
    Ok(())
}

fn validate_not_whiteout_store_entry(
    name: &str,
    store_dir: &Path,
    role: &str,
    context: &str,
    refuse_to_publish: bool,
) -> Result<(), String> {
    if !name.starts_with(WHITEOUT_PREFIX) {
        return Ok(());
    }
    let ownership_suffix = if refuse_to_publish {
        "; refusing to publish layer"
    } else {
        ""
    };
    Err(format!(
        "{context}; {role} store at '{}' contains whiteout entry '{name}'{ownership_suffix}",
        store_dir.display()
    ))
}

fn validate_store_entry_name(
    name: &str,
    store_dir: &Path,
    role: &str,
    context: &str,
    refuse_to_publish: bool,
) -> Result<(), String> {
    validate_not_whiteout_store_entry(name, store_dir, role, context, refuse_to_publish)?;
    if !is_valid_store_entry_name(name) {
        let ownership_suffix = if refuse_to_publish {
            "; refusing to publish layer"
        } else {
            ""
        };
        return Err(format!(
            "{context}; {role} store at '{}' contains unrelated entry '{name}'{ownership_suffix}",
            store_dir.display()
        ));
    }
    Ok(())
}

fn reject_dependency_store_entry(
    name: &str,
    dependency_entries: &BTreeSet<String>,
    context: &str,
    refuse_to_publish: bool,
) -> Result<(), String> {
    if !dependency_entries.contains(name) {
        return Ok(());
    }
    if refuse_to_publish {
        Err(format!(
            "{context}; binaries warming delta unexpectedly copied up, duplicated, or modified existing dependency store entry '{name}'; refusing to publish layer"
        ))
    } else {
        Err(format!(
            "{context}; clean binaries volume store contains dependency store entry '{name}'; binaries layer must contain only its own delta"
        ))
    }
}

pub(super) fn validate_clean_binaries_layout(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Result<(), String> {
    let root = &volume.mountpoint;
    let role = format!("clean binaries volume '{}'", volume.name);
    validate_layer_root_entries(root, &role, context)?;
    let store = validate_layer_store_directory(root, &role, context)?;
    let store_names = list_directory_names(&store, context)?;
    validate_links_directory(&store, &role, context, true)?;
    let dependency_required: BTreeSet<String> =
        required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX)
            .into_iter()
            .map(|path| store_path_basename(path).to_owned())
            .collect();
    for name in &store_names {
        if name == STORE_LINKS_ENTRY {
            continue;
        }
        validate_store_entry_name(name, &store, &role, context, false)?;
        reject_dependency_store_entry(name, &dependency_required, context, false)?;
    }

    let var = root.join("var");
    if !var.is_dir() {
        return Err(format!(
            "{context}; {role} is missing its state directory '{}'",
            var.display()
        ));
    }
    assert_directory_entries(
        &var,
        &CLEAN_LAYER_VAR_ENTRIES,
        context,
        &format!("{role} state directory '{}'", var.display()),
    )?;
    let nix = var.join("nix");
    assert_directory_entries(
        &nix,
        &CLEAN_LAYER_NIX_STATE_ENTRIES,
        context,
        &format!("{role} Nix state directory '{}'", nix.display()),
    )?;
    let db = nix.join("db");
    assert_directory_entries(
        &db,
        &VALIDITY_DB_CANONICAL_FILES,
        context,
        &format!(
            "{role} validity database directory '{}' (locks, SQLite sidecars, and unrelated files must be excluded)",
            db.display()
        ),
    )?;
    for file in VALIDITY_DB_CANONICAL_FILES {
        let path = db.join(file);
        if !path.is_file() {
            return Err(format!(
                "{context}; {role} is missing validity database file '{}'",
                path.display()
            ));
        }
    }
    for parent in ["profiles", "gcroots"] {
        let parent_path = nix.join(parent);
        assert_directory_entries(
            &parent_path,
            &CLEAN_LAYER_PROFILE_PARENT_ENTRIES,
            context,
            &format!("{role} Nix state directory '{}'", parent_path.display()),
        )?;
    }
    for relative in REQUIRED_EMPTY_NIX_STATE_DIRS {
        let path = root.join(relative);
        if !path.is_dir() {
            return Err(format!(
                "{context}; {role} should contain an empty directory '{}'",
                path.display()
            ));
        }
        assert_directory_entries(
            &path,
            &[],
            context,
            &format!(
                "{role} required empty Nix state directory '{}'",
                path.display()
            ),
        )?;
    }
    validate_no_whiteouts_or_overlay_xattrs(root, "clean binaries volume", context)?;
    Ok(())
}

pub(super) fn validate_binaries_validity_db(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) -> Result<(), String> {
    let db_path = validity_db_path(volume);
    if !db_path.is_file() {
        return Err(format!(
            "{context}; binaries volume '{}' is missing its Nix validity database at '{}'",
            volume.name,
            db_path.display()
        ));
    }
    let dump = dump_validity_db_from_db_dir(
        &volume.mountpoint.join("var/nix/db"),
        &format!(
            "{context}; binaries volume '{}' validity database dump failed",
            volume.name
        ),
    )?;
    let registered = parse_validity_db_dump_paths(&dump)
        .map_err(|error| format!("{context}; binaries volume '{}': {error}", volume.name))?;
    let mut missing = Vec::new();
    for path in required_layer_store_paths(fixture, DEPENDENCIES_LAYER_INDEX) {
        if !registered.contains(path) {
            missing.push(format!("dependency path '{path}'"));
        }
    }
    for path in required_layer_store_paths(fixture, BINARIES_LAYER_INDEX) {
        if !registered.contains(path) {
            missing.push(format!("binaries path '{path}'"));
        }
    }
    let store = volume.mountpoint.join(STORE_DIR);
    let store_names = list_directory_names(&store, context)?;
    for name in &store_names {
        if name == STORE_LINKS_ENTRY {
            continue;
        }
        let store_path = format!("/nix/store/{name}");
        if !registered.contains(&store_path) {
            missing.push(format!("physical delta entry '{store_path}'"));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "{context}; binaries volume '{}' validity database is missing required registrations; missing: {missing:?}",
            volume.name
        ));
    }
    Ok(())
}

pub(crate) fn assert_clean_binaries_delta_layer(
    binaries: &VolumeInfo,
    dependency: &VolumeInfo,
    fixture: &EvaluatedFixture,
    context: &str,
) {
    validate_layer_volume_structure(binaries, fixture, BINARIES_LAYER_INDEX, context, "layer")
        .unwrap_or_else(|reason| panic!("{reason}"));
    let own_binaries: BTreeSet<&str> = required_layer_store_paths(fixture, BINARIES_LAYER_INDEX)
        .into_iter()
        .map(store_path_basename)
        .collect();
    let dependency_store = dependency.mountpoint.join(STORE_DIR);
    let binaries_store = binaries.mountpoint.join(STORE_DIR);
    let dependency_names = list_directory_names(&dependency_store, context)
        .unwrap_or_else(|reason| panic!("{reason}"));
    let binaries_names =
        list_directory_names(&binaries_store, context).unwrap_or_else(|reason| panic!("{reason}"));
    let overlap: Vec<&String> = dependency_names
        .iter()
        .filter(|name| *name != STORE_LINKS_ENTRY && binaries_names.contains(*name))
        .filter(|name| !own_binaries.contains(name.as_str()))
        .collect();
    assert!(
        overlap.is_empty(),
        "{context}; binaries volume '{}' must contain only its owned delta store entries and no dependency-layer entries; unexpected overlap with dependency volume '{}': {overlap:?}",
        binaries.name,
        dependency.name
    );
}

pub(super) fn validate_layer_volume_structure(
    volume: &VolumeInfo,
    fixture: &EvaluatedFixture,
    layer_index: usize,
    context: &str,
    role: &str,
) -> Result<(), String> {
    let spec = &LAYERS[layer_index];
    if spec.kind == LayerKind::Binaries {
        let expected_key = fixture.required_layer_key(layer_index);
        if volume.label.as_deref() != Some(expected_key) {
            return Err(format!(
                "{context}; {} {role} volume '{}' does not carry the expected layer key label '{LAYER_KEY_LABEL}'; expected label: {expected_key:?}; actual label: {:?}",
                spec.name, spec.volume, volume.label
            ));
        }
    }
    let required = required_layer_store_paths(fixture, layer_index);
    let missing = missing_store_paths(volume, &required);
    if !missing.is_empty() {
        return Err(format!(
            "{context}; {} {role} volume '{}' is missing required own-layer store paths; expected all required paths present; actual missing paths: {missing:?}",
            spec.name, spec.volume
        ));
    }
    let validity_db = validity_db_path(volume);
    if !validity_db.is_file() {
        return Err(format!(
            "{context}; {} {role} volume '{}' is missing its Nix validity database at '{}'",
            spec.name,
            spec.volume,
            validity_db.display()
        ));
    }
    if spec.kind == LayerKind::Binaries {
        validate_clean_binaries_layout(volume, fixture, context)?;
        validate_binaries_validity_db(volume, fixture, context)?;
    }
    Ok(())
}

pub(super) fn inspect_binaries_warm_delta(
    upper_root: &Path,
    dependency_root: &Path,
    own_paths: &[&str],
    context: &str,
) -> Result<BTreeSet<String>, String> {
    let role = "binaries warming upper volume";
    validate_layer_root_entries(upper_root, role, context)?;
    let upper_store = validate_layer_store_directory(upper_root, role, context)?;
    let dependency_store = dependency_root.join(STORE_DIR);
    let dependency_entries: BTreeSet<String> = list_directory_names(&dependency_store, context)?
        .into_iter()
        .filter(|name| name != STORE_LINKS_ENTRY)
        .collect();
    let store_names = list_directory_names(&upper_store, context)?;
    let mut accepted = BTreeSet::new();
    for name in &store_names {
        if name == STORE_LINKS_ENTRY {
            validate_links_directory(&upper_store, "binaries warming delta", context, false)?;
            continue;
        }
        validate_not_whiteout_store_entry(
            name,
            &upper_store,
            "binaries warming delta",
            context,
            true,
        )?;
        let entry_path = upper_store.join(name);
        let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
            format!(
                "{context}; cannot inspect binaries warming delta store entry '{}': {error}",
                entry_path.display()
            )
        })?;
        let file_type = metadata.file_type();
        if file_type.is_char_device() && metadata.rdev() == 0 {
            if dependency_entries.contains(name) {
                reject_dependency_store_entry(name, &dependency_entries, context, true)?;
            }
            continue;
        }
        validate_store_entry_name(name, &upper_store, "binaries warming delta", context, true)?;
        reject_dependency_store_entry(name, &dependency_entries, context, true)?;
        if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
            return Err(format!(
                "{context}; binaries warming delta store entry '{}' has unsupported file type; refusing to publish layer",
                entry_path.display()
            ));
        }
        accepted.insert(name.clone());
    }
    let missing_own: Vec<&str> = own_paths
        .iter()
        .copied()
        .filter(|path| !accepted.contains(store_path_basename(path)))
        .collect();
    let mut unavailable_own = Vec::new();
    for path in missing_own {
        let basename = store_path_basename(path);
        if dependency_entries.contains(basename) {
            let dependency_entry = dependency_store.join(basename);
            let metadata = fs::symlink_metadata(&dependency_entry).map_err(|error| {
                format!(
                    "{context}; cannot inspect owned binaries-layer path '{path}' already present in the dependency lower at '{}': {error}",
                    dependency_entry.display()
                )
            })?;
            let file_type = metadata.file_type();
            if !file_type.is_dir() && !file_type.is_file() && !file_type.is_symlink() {
                return Err(format!(
                    "{context}; owned binaries-layer path '{path}' in the dependency lower at '{}' has unsupported file type",
                    dependency_entry.display()
                ));
            }
            accepted.insert(basename.to_owned());
        } else {
            unavailable_own.push(path);
        }
    }
    if !unavailable_own.is_empty() {
        return Err(format!(
            "{context}; binaries warming delta is missing required owned-layer store paths {unavailable_own:?}; accepted delta entries: {accepted:?}"
        ));
    }
    Ok(accepted)
}
