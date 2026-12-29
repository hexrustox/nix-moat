//! Managed host devshell `PATH` ordering and shell export rendering.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::command_wrappers::runtime_wrapper_dir;
use crate::failure::Detail;
use crate::shell_quote;

/// A validated managed host `bin` directory from control configuration.
///
/// Managed host `bin` directories are non-empty absolute paths without `:` so
/// each entry is one `PATH` component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedHostBinPath(String);

impl ManagedHostBinPath {
    /// Validates a configured managed host `bin` directory.
    ///
    /// # Errors
    ///
    /// Returns a detail naming `managedHostBinPaths` when `value` is empty, is
    /// not an absolute path, or contains `:`.
    pub fn parse(value: String) -> Result<Self, Detail> {
        if value.is_empty() {
            return Err(Detail::new(
                "managedHostBinPaths entries must be non-empty strings",
            ));
        }
        if !value.starts_with('/') {
            return Err(Detail::new(
                "managedHostBinPaths entries must be absolute paths",
            ));
        }
        if value.contains(':') {
            return Err(Detail::new(
                "managedHostBinPaths entries must not contain ':'",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the validated path as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Computes the managed host `PATH` value.
///
/// Deduplicates `managed_bin_paths` in first-occurrence order, excluding the
/// fixed runtime command wrapper directory derived from `project_root`, then
/// prepends those directories followed by that runtime directory once. Entries
/// from `process_path` follow in their original order after removing every
/// exact match of a prepended directory. An unset or empty `process_path`
/// contributes no remaining entries; otherwise empty entries, including
/// leading, middle, and trailing ones, are preserved.
#[must_use]
pub fn compute_host_path(
    managed_bin_paths: &[ManagedHostBinPath],
    project_root: &Path,
    process_path: Option<&OsStr>,
) -> Vec<u8> {
    let runtime_dir = runtime_wrapper_dir(project_root);
    let runtime_bytes = runtime_dir.as_os_str().as_bytes();

    let mut managed: Vec<&[u8]> = Vec::with_capacity(managed_bin_paths.len());
    for path in managed_bin_paths {
        let bytes = path.0.as_bytes();
        if bytes != runtime_bytes && !managed.contains(&bytes) {
            managed.push(bytes);
        }
    }

    let mut entries: Vec<&[u8]> = managed;
    entries.push(runtime_bytes);
    let prepended_len = entries.len();

    if let Some(process_path) = process_path {
        let path_bytes = process_path.as_bytes();
        if !path_bytes.is_empty() {
            for entry in path_bytes.split(|byte| *byte == b':') {
                if !entries[..prepended_len].contains(&entry) {
                    entries.push(entry);
                }
            }
        }
    }

    let mut joined = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            joined.push(b':');
        }
        joined.extend_from_slice(entry);
    }
    joined
}

/// Renders the POSIX shell export assignment for a computed `PATH` value.
#[must_use]
pub fn render_path_export(path: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(path.len() + 16);
    output.extend_from_slice(b"export PATH=");
    output.extend_from_slice(&shell_quote(path));
    output.push(b'\n');
    output
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{ManagedHostBinPath, compute_host_path, render_path_export};

    fn bytes(value: &[u8]) -> String {
        String::from_utf8_lossy(value).into_owned()
    }

    fn managed(values: &[&str]) -> Vec<ManagedHostBinPath> {
        values
            .iter()
            .map(|value| {
                ManagedHostBinPath::parse((*value).to_owned())
                    .expect("test managed host bin path should be valid")
            })
            .collect()
    }

    #[test]
    fn compute_host_path_deduplicates_managed_entries_then_prepends_runtime_dir() {
        let managed = managed(&[
            "/nix/store/second/bin",
            "/nix/store/first/bin",
            "/nix/store/second/bin",
        ]);
        let path = compute_host_path(
            &managed,
            Path::new("/work/project"),
            Some(OsStr::new("/base/bin:/nix/store/first/bin:/tail")),
        );
        assert_eq!(
            bytes(&path),
            "/nix/store/second/bin:/nix/store/first/bin:/work/project/.nix-moat/command-wrapper-binaries:/base/bin:/tail",
            "managed directories must be deduplicated in first-occurrence order before the runtime directory"
        );
    }

    #[test]
    fn compute_host_path_includes_runtime_dir_once_after_deduplicated_managed_entries() {
        let managed = managed(&[
            "/nix/store/second/bin",
            "/project/.nix-moat/command-wrapper-binaries",
            "/nix/store/first/bin",
            "/project/.nix-moat/command-wrapper-binaries",
        ]);
        let path = compute_host_path(&managed, Path::new("/project"), None);
        assert_eq!(
            bytes(&path),
            "/nix/store/second/bin:/nix/store/first/bin:/project/.nix-moat/command-wrapper-binaries",
            "the runtime directory must appear exactly once after the other deduplicated managed directories"
        );
    }

    #[test]
    fn compute_host_path_preserves_empty_entries_and_raw_non_utf8_bytes() {
        let managed = managed(&["/managed/bin"]);
        let path = compute_host_path(
            &managed,
            Path::new("/project"),
            Some(OsStr::from_bytes(b":/one::\xff:/two:")),
        );
        assert_eq!(
            path,
            b"/managed/bin:/project/.nix-moat/command-wrapper-binaries::/one::\xff:/two:".to_vec(),
            "leading, middle, and trailing empty entries and non-UTF-8 bytes must be preserved"
        );
    }

    #[test]
    fn compute_host_path_treats_unset_and_empty_process_path_as_no_entries() {
        let managed = managed(&["/managed/bin"]);
        for process_path in [None, Some(OsStr::new(""))] {
            let path = compute_host_path(&managed, Path::new("/project"), process_path);
            assert_eq!(
                bytes(&path),
                "/managed/bin:/project/.nix-moat/command-wrapper-binaries",
                "unset or empty PATH must yield only managed and runtime directories"
            );
        }
    }

    #[test]
    fn render_path_export_quotes_shell_sensitive_bytes() {
        let path = b"/work/it's\n\"dir\":/next";
        assert_eq!(
            render_path_export(path),
            b"export PATH='/work/it'\\''s\n\"dir\":/next'\n".to_vec(),
            "PATH assignment must use POSIX single-quote escaping"
        );
    }
}
