//! Filesystem tree snapshots used to verify FUSE lowers stay immutable.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TreeEntry {
    Directory,
    File(Vec<u8>),
}

pub(super) fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, TreeEntry>, String> {
    let mut entries = BTreeMap::new();
    snapshot_tree_into(root, Path::new(""), &mut entries)?;
    Ok(entries)
}

fn snapshot_tree_into(
    root: &Path,
    relative: &Path,
    entries: &mut BTreeMap<PathBuf, TreeEntry>,
) -> Result<(), String> {
    let directory = root.join(relative);
    let children = fs::read_dir(&directory).map_err(|error| {
        format!(
            "cannot read FUSE prerequisite canary directory '{}': {error}",
            directory.display()
        )
    })?;
    for child in children {
        let child = child.map_err(|error| {
            format!(
                "cannot read entry in FUSE prerequisite canary directory '{}': {error}",
                directory.display()
            )
        })?;
        let child_relative = relative.join(child.file_name());
        let metadata = fs::symlink_metadata(child.path()).map_err(|error| {
            format!(
                "cannot inspect FUSE prerequisite canary entry '{}': {error}",
                child.path().display()
            )
        })?;
        if metadata.is_dir() {
            entries.insert(child_relative.clone(), TreeEntry::Directory);
            snapshot_tree_into(root, &child_relative, entries)?;
        } else if metadata.is_file() {
            let bytes = fs::read(child.path()).map_err(|error| {
                format!(
                    "cannot read FUSE prerequisite canary file '{}': {error}",
                    child.path().display()
                )
            })?;
            entries.insert(child_relative, TreeEntry::File(bytes));
        } else {
            return Err(format!(
                "unsupported entry type in FUSE prerequisite canary directory '{}'",
                child.path().display()
            ));
        }
    }
    Ok(())
}
