//! Host devshell `PATH` ordering and shell export rendering.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::command_wrappers::runtime_wrapper_dir;
use crate::failure::Detail;
use crate::shell_quote;

/// A validated host `bin` directory from control configuration.
///
/// Host `bin` directories are non-empty absolute paths without `:` so
/// each entry is one `PATH` component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBinPath(String);

impl HostBinPath {
    /// Validates a configured host `bin` directory.
    ///
    /// # Errors
    ///
    /// Returns a detail naming `hostBinPaths` when `value` is empty, is
    /// not an absolute path, or contains `:`.
    pub fn parse(value: String) -> Result<Self, Detail> {
        if value.is_empty() {
            return Err(Detail::new(
                "hostBinPaths entries must be non-empty strings",
            ));
        }
        if !value.starts_with('/') {
            return Err(Detail::new("hostBinPaths entries must be absolute paths"));
        }
        if value.contains(':') {
            return Err(Detail::new("hostBinPaths entries must not contain ':'"));
        }
        Ok(Self(value))
    }

    /// Returns the validated path as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Computes the host `PATH` value.
///
/// Deduplicates `host_bin_paths` in first-occurrence order, excluding the
/// fixed runtime command wrapper directory derived from `project_root`, then
/// prepends those directories followed by that runtime directory once. Entries
/// from `process_path` follow in their original order after removing every
/// exact match of a prepended directory. An unset or empty `process_path`
/// contributes no remaining entries; otherwise empty entries, including
/// leading, middle, and trailing ones, are preserved.
#[must_use]
pub fn compute_host_path(
    host_bin_paths: &[HostBinPath],
    project_root: &Path,
    process_path: Option<&OsStr>,
) -> Vec<u8> {
    let runtime_dir = runtime_wrapper_dir(project_root);
    let runtime_bytes = runtime_dir.as_os_str().as_bytes();

    let mut deduplicated: Vec<&[u8]> = Vec::with_capacity(host_bin_paths.len());
    for path in host_bin_paths {
        let bytes = path.0.as_bytes();
        if bytes != runtime_bytes && !deduplicated.contains(&bytes) {
            deduplicated.push(bytes);
        }
    }

    let mut entries: Vec<&[u8]> = deduplicated;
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

    use super::{HostBinPath, compute_host_path, render_path_export};

    fn bytes(value: &[u8]) -> String {
        String::from_utf8_lossy(value).into_owned()
    }

    fn parse_host_bin_paths(values: &[&str]) -> Vec<HostBinPath> {
        values
            .iter()
            .map(|value| {
                HostBinPath::parse((*value).to_owned()).expect("test host bin path should be valid")
            })
            .collect()
    }

    #[test]
    fn compute_host_path_deduplicates_host_bin_paths_then_prepends_runtime_dir() {
        let host_bin_paths = parse_host_bin_paths(&[
            "/nix/store/second/bin",
            "/nix/store/first/bin",
            "/nix/store/second/bin",
        ]);
        let path = compute_host_path(
            &host_bin_paths,
            Path::new("/work/project"),
            Some(OsStr::new("/base/bin:/nix/store/first/bin:/tail")),
        );
        assert_eq!(
            bytes(&path),
            "/nix/store/second/bin:/nix/store/first/bin:/work/project/.nix-moat/command-wrapper-binaries:/base/bin:/tail",
            "host bin directories must be deduplicated in first-occurrence order before the runtime directory"
        );
    }

    #[test]
    fn compute_host_path_includes_runtime_dir_once_after_deduplicated_host_bin_paths() {
        let host_bin_paths = parse_host_bin_paths(&[
            "/nix/store/second/bin",
            "/project/.nix-moat/command-wrapper-binaries",
            "/nix/store/first/bin",
            "/project/.nix-moat/command-wrapper-binaries",
        ]);
        let path = compute_host_path(&host_bin_paths, Path::new("/project"), None);
        assert_eq!(
            bytes(&path),
            "/nix/store/second/bin:/nix/store/first/bin:/project/.nix-moat/command-wrapper-binaries",
            "the runtime directory must appear exactly once after the other deduplicated host bin directories"
        );
    }

    #[test]
    fn compute_host_path_preserves_empty_entries_and_raw_non_utf8_bytes() {
        let host_bin_paths = parse_host_bin_paths(&["/host/bin"]);
        let path = compute_host_path(
            &host_bin_paths,
            Path::new("/project"),
            Some(OsStr::from_bytes(b":/one::\xff:/two:")),
        );
        assert_eq!(
            path,
            b"/host/bin:/project/.nix-moat/command-wrapper-binaries::/one::\xff:/two:".to_vec(),
            "leading, middle, and trailing empty entries and non-UTF-8 bytes must be preserved"
        );
    }

    #[test]
    fn compute_host_path_treats_unset_and_empty_process_path_as_no_entries() {
        let host_bin_paths = parse_host_bin_paths(&["/host/bin"]);
        for process_path in [None, Some(OsStr::new(""))] {
            let path = compute_host_path(&host_bin_paths, Path::new("/project"), process_path);
            assert_eq!(
                bytes(&path),
                "/host/bin:/project/.nix-moat/command-wrapper-binaries",
                "unset or empty PATH must yield only host bin and runtime directories"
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
