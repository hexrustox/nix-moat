//! Canonical watch-file validation, normalization, and fingerprinting.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use crate::failure::{Detail, Failure, quote};
use crate::fingerprint::Fingerprint;

/// Validated and normalized configured watch-file paths.
///
/// Construction validates every configured path against the project-root rules
/// and stores each path's exact bytes, sorted by raw path bytes with exact
/// duplicates removed. Distinct spellings such as `./a` and `a` remain distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFiles {
    paths: Vec<OsString>,
}

impl WatchFiles {
    /// Validates and normalizes configured watch-file paths.
    ///
    /// # Errors
    ///
    /// Returns an error when a configured watch path is absolute or escapes the
    /// project root.
    pub fn new(configured: &[OsString]) -> Result<Self, Failure> {
        for watch_file in configured {
            validate_watch_path(watch_file.as_os_str())?;
        }

        let mut paths = configured.to_vec();
        paths.sort_unstable_by(|left, right| {
            left.as_os_str()
                .as_bytes()
                .cmp(right.as_os_str().as_bytes())
        });
        paths.dedup_by(|left, right| left.as_os_str().as_bytes() == right.as_os_str().as_bytes());
        Ok(Self { paths })
    }

    /// Returns the normalized watch-file paths in raw-byte order.
    #[must_use]
    pub fn paths(&self) -> &[OsString] {
        &self.paths
    }

    /// Computes the moat devshell fingerprint for the given project root.
    ///
    /// Returns `None` when the normalized watch-file list is empty, which
    /// signals that freshness cannot be determined and callers must treat
    /// state as stale. Otherwise the fingerprint begins with the
    /// length-prefixed UTF-8 bytes of `moat_dev_shell_name` and continues with
    /// each normalized watch file's configured path bytes and either its
    /// content or a missing-file marker.
    ///
    /// # Errors
    ///
    /// Returns an error when a watch file cannot be inspected or read, is not
    /// a regular file, or changes while being read.
    pub fn fingerprint(
        &self,
        root: &Path,
        moat_dev_shell_name: &str,
    ) -> Result<Option<String>, Failure> {
        if self.paths.is_empty() {
            return Ok(None);
        }

        let mut fingerprint = Fingerprint::new();
        fingerprint.write_length_prefixed(moat_dev_shell_name.as_bytes())?;
        for watch_file in &self.paths {
            fingerprint_watch_file(root, watch_file.as_os_str(), &mut fingerprint)?;
        }

        Ok(Some(fingerprint.finish()))
    }
}

fn validate_watch_path(configured: &OsStr) -> Result<(), Failure> {
    let path = Path::new(configured);
    let mut depth = 0_usize;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                if depth == 0 {
                    return Err(invalid_watch_path(configured, "escapes the project root"));
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid_watch_path(
                    configured,
                    "must be relative to the project root",
                ));
            }
        }
    }
    Ok(())
}

fn invalid_watch_path(configured: &OsStr, reason: &str) -> Failure {
    Failure::invalid(format!(
        "watch file path {}",
        quote(configured.to_string_lossy())
    ))
    .cause(Detail::new(reason))
}

fn invalid_watch_file(configured: &OsStr, reason: &str) -> Failure {
    Failure::invalid(format!(
        "watch file {}",
        quote(configured.to_string_lossy())
    ))
    .cause(Detail::new(reason))
}

fn fingerprint_watch_file(
    root: &Path,
    configured: &OsStr,
    fingerprint: &mut Fingerprint,
) -> Result<(), Failure> {
    let display = configured.to_string_lossy();
    let full_path = root.join(configured);
    let metadata = match fs::metadata(&full_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_missing_watch_file(fingerprint, configured)?;
            return Ok(());
        }
        Err(error) => {
            return Err(Failure::cannot("inspect watch file", quote(&display)).cause(error));
        }
    };
    if metadata.is_dir() {
        return Err(invalid_watch_file(configured, "is a directory"));
    }
    if !metadata.is_file() {
        return Err(invalid_watch_file(configured, "is not a regular file"));
    }
    let length = u32::try_from(metadata.len()).map_err(|_| {
        Failure::cannot("fingerprint watch file", quote(&display)).cause(Detail::new(format!(
            "length {} exceeds the 32-bit length prefix",
            metadata.len()
        )))
    })?;

    // Open before writing the entry header so a file that disappears between
    // metadata inspection and opening is still fingerprinted as missing.
    let file = match File::open(&full_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_missing_watch_file(fingerprint, configured)?;
            return Ok(());
        }
        Err(error) => {
            return Err(Failure::cannot("read watch file", quote(&display)).cause(error));
        }
    };

    fingerprint.write_length_prefixed(configured.as_bytes())?;
    fingerprint.write_bytes(&[1])?;
    fingerprint.write_bytes(&length.to_le_bytes())?;
    let mut limited = file.take(u64::from(length) + 1);
    let copied = io::copy(&mut limited, fingerprint)
        .map_err(|error| Failure::cannot("read watch file", quote(&display)).cause(error))?;
    if copied != u64::from(length) {
        return Err(Failure::cannot("read watch file", quote(&display))
            .cause(Detail::new("changed while being read")));
    }
    Ok(())
}

fn write_missing_watch_file(
    fingerprint: &mut Fingerprint,
    configured: &OsStr,
) -> Result<(), Failure> {
    fingerprint.write_length_prefixed(configured.as_bytes())?;
    fingerprint.write_bytes(&[0])
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::WatchFiles;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let base = std::env::temp_dir();
            for _ in 0..1_000 {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!(
                    "nix-moat-watch-files-test-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!(
                            "failed to create temp watch-files directory under {base:?}: {error}"
                        );
                    }
                }
            }
            panic!("failed to create unique temp watch-files directory under {base:?}");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn watch_path(path: &str) -> OsString {
        OsString::from(path)
    }

    fn watch_files(paths: &[&str]) -> WatchFiles {
        let configured: Vec<OsString> = paths.iter().map(OsString::from).collect();
        WatchFiles::new(&configured).expect("test watch paths should validate")
    }

    #[test]
    fn absolute_watch_path_returns_structured_path_failure() {
        let temp = TempDir::new();
        let error = WatchFiles::new(&[watch_path("/etc/passwd")])
            .expect_err("absolute watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file path '/etc/passwd': must be relative to the project root",
            "absolute watch path must render a standard summary with its path and reason"
        );
        assert_eq!(
            error
                .source()
                .expect("invalid watch path must expose its reason as source")
                .to_string(),
            "must be relative to the project root",
            "watch path reason must be exposed as the failure source"
        );
        assert!(
            fs::read_dir(&temp.path)
                .expect("test project directory should be readable")
                .next()
                .is_none(),
            "rejecting an absolute watch path must not modify the project directory"
        );
    }

    #[test]
    fn escaping_watch_path_returns_structured_path_failure() {
        let temp = TempDir::new();
        let error = WatchFiles::new(&[watch_path("../outside")])
            .expect_err("escaping watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file path '../outside': escapes the project root",
            "escaping watch path must preserve its path and reason in standard format"
        );
        assert!(
            fs::read_dir(&temp.path)
                .expect("test project directory should be readable")
                .next()
                .is_none(),
            "rejecting an escaping watch path must not modify the project directory"
        );
    }

    #[test]
    fn normalization_sorts_by_raw_bytes_deduplicates_and_preserves_exact_paths() {
        let configured = [
            watch_path("b.lock"),
            watch_path("./a.lock"),
            watch_path("a.lock"),
            watch_path("a.lock"),
            OsString::from_vec(b"a\xff.lock".to_vec()),
        ];

        let watch_files = WatchFiles::new(&configured)
            .unwrap_or_else(|error| panic!("configured watch paths should validate: {error}"));

        assert_eq!(
            watch_files.paths(),
            &[
                watch_path("./a.lock"),
                watch_path("a.lock"),
                OsString::from_vec(b"a\xff.lock".to_vec()),
                watch_path("b.lock"),
            ],
            "paths must be sorted by raw bytes with exact duplicates removed and distinct spellings preserved"
        );
        assert_eq!(
            watch_files.paths()[0].as_os_str().as_bytes(),
            b"./a.lock",
            "normalization must preserve the configured path bytes exactly"
        );
    }

    #[test]
    fn fingerprint_encodes_length_prefixed_name_before_sorted_watch_file_entries() {
        let temp = TempDir::new();
        fs::write(temp.path.join("a.lock"), "alpha").expect("a.lock should be writable");

        let fingerprint = watch_files(&["b.lock", "a.lock"])
            .fingerprint(&temp.path, "moat")
            .expect("valid watch files should fingerprint")
            .expect("non-empty watch files must produce a fingerprint");

        assert_eq!(
            fingerprint, "41511934b4ba87982a41609dee6a461c9b55ba2f8ebefaf0d7bc17230634fbdc",
            "fingerprint must encode the length-prefixed name first, then sorted watch-file entries with content and missing markers unchanged"
        );
    }

    #[test]
    fn empty_watch_files_yield_no_fingerprint_regardless_of_moat_devshell_name() {
        let temp = TempDir::new();
        let watch_files = watch_files(&[]);

        for name in ["moat", "my-moat"] {
            let fingerprint = watch_files
                .fingerprint(&temp.path, name)
                .unwrap_or_else(|error| panic!("name {name:?} must not fail: {error}"));

            assert_eq!(
                fingerprint, None,
                "empty normalized watch files must yield no fingerprint for name {name:?}"
            );
        }
    }

    #[test]
    fn changing_only_moat_devshell_name_changes_fingerprint() {
        let temp = TempDir::new();
        fs::write(temp.path.join("flake.lock"), "locked").expect("flake.lock should be writable");
        let watch_files = watch_files(&["flake.lock"]);

        let first = watch_files
            .fingerprint(&temp.path, "moat")
            .expect("fingerprint should succeed")
            .expect("watch file should produce a fingerprint");
        let second = watch_files
            .fingerprint(&temp.path, "my-moat")
            .expect("fingerprint should succeed")
            .expect("watch file should produce a fingerprint");

        assert_eq!(
            first, "e172c48e72df5e0c6a63eda971d50450d0300200b06add1972b16aa0fcac8af1",
            "known name and watch-file input must match the documented length-prefixed encoding"
        );
        assert_ne!(
            first, second,
            "changing only the moat devshell name must change the fingerprint"
        );
    }

    #[test]
    fn directory_watch_path_returns_structured_failure() {
        let temp = TempDir::new();
        fs::create_dir(temp.path.join("watched-dir"))
            .expect("test watch directory should be creatable");

        let error = watch_files(&["watched-dir"])
            .fingerprint(&temp.path, "moat")
            .expect_err("directory watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file 'watched-dir': is a directory",
            "directory watch path must keep its path and reason in standard format"
        );
    }

    #[test]
    fn non_regular_watch_path_returns_structured_failure() {
        let temp = TempDir::new();
        let socket_path = temp.path.join("watched-socket");
        let _listener =
            UnixListener::bind(&socket_path).expect("test watch socket should be bindable");

        let error = watch_files(&["watched-socket"])
            .fingerprint(&temp.path, "moat")
            .expect_err("non-regular watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file 'watched-socket': is not a regular file",
            "non-regular watch path must keep its path and reason in standard format"
        );
    }

    #[test]
    fn uninspectable_watch_file_returns_structured_failure() {
        let temp = TempDir::new();
        std::os::unix::fs::symlink("loop.lock", temp.path.join("loop.lock"))
            .expect("test watch symlink loop should be creatable");

        let error = watch_files(&["loop.lock"])
            .fingerprint(&temp.path, "moat")
            .expect_err("uninspectable watch file must be rejected");

        let message = error.to_string();
        assert!(
            message.starts_with("cannot inspect watch file 'loop.lock': "),
            "uninspectable watch file must render a standard summary with its path; actual: {message:?}"
        );
        assert!(
            error.source().is_some(),
            "uninspectable watch file must expose the inspect error as its source"
        );
    }

    #[test]
    fn unreadable_watch_file_returns_structured_read_failure() {
        let temp = TempDir::new();
        let watch_file = temp.path.join("secret.lock");
        fs::write(&watch_file, "hidden").expect("test watch file should be writable");
        fs::set_permissions(&watch_file, fs::Permissions::from_mode(0o000))
            .expect("test watch file permissions should be changeable");
        let readable = fs::File::open(&watch_file).is_ok();
        if readable {
            fs::set_permissions(&watch_file, fs::Permissions::from_mode(0o600))
                .expect("test watch file permissions should be restorable");
            return;
        }

        let error = watch_files(&["secret.lock"])
            .fingerprint(&temp.path, "moat")
            .expect_err("unreadable watch file must be rejected");
        fs::set_permissions(&watch_file, fs::Permissions::from_mode(0o600))
            .expect("test watch file permissions should be restorable");

        let message = error.to_string();
        assert!(
            message.starts_with("cannot read watch file 'secret.lock': "),
            "unreadable watch file must render a standard read summary with its path; actual: {message:?}"
        );
        assert!(
            error.source().is_some(),
            "unreadable watch file must expose the read error as its source"
        );
    }
}
