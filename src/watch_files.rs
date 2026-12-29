//! Canonical watch-file validation, normalization, and fingerprinting.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::failure::{Detail, Failure, quote};
use crate::fingerprint::Fingerprint;
use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;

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
    /// Returns [`MoatDevShellFingerprint::Empty`] when the normalized
    /// watch-file list is empty, which signals that freshness cannot be
    /// determined and callers must treat state as stale. Otherwise the
    /// fingerprint is [`MoatDevShellFingerprint::Active`], encoding each
    /// normalized watch file's length-prefixed configured path bytes and
    /// either its content or a missing-file marker.
    ///
    /// # Errors
    ///
    /// Returns an error when a watch file cannot be inspected or read, is not
    /// a regular file, or changes while being read.
    pub fn fingerprint(&self, root: &Path) -> Result<MoatDevShellFingerprint, Failure> {
        if self.paths.is_empty() {
            return Ok(MoatDevShellFingerprint::Empty);
        }

        let mut fingerprint = Fingerprint::new();
        for watch_file in &self.paths {
            fingerprint_watch_file(root, watch_file.as_os_str(), &mut fingerprint)?;
        }

        MoatDevShellFingerprint::active(fingerprint.finish())
    }

    /// Copies the normalized watch files from `root` into an evaluation
    /// snapshot at `snapshot`.
    ///
    /// A watch file missing from `root` is removed from the snapshot so stale
    /// snapshot content cannot survive as a fingerprinted file. An existing
    /// snapshot copy is left untouched so the snapshot's own bytes remain the
    /// fingerprint input. Missing parent directories are created for nested
    /// watch files.
    ///
    /// # Errors
    ///
    /// Returns an error when a watch file cannot be inspected or copied, is
    /// not a regular file, or a stale snapshot copy cannot be removed.
    pub fn materialize_into(&self, root: &Path, snapshot: &Path) -> Result<(), Failure> {
        for watch_file in &self.paths {
            materialize_watch_file(root, snapshot, watch_file.as_os_str())?;
        }
        Ok(())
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

enum WatchFileInspection {
    Missing,
    Regular(RegularWatchFile),
}

struct RegularWatchFile {
    path: PathBuf,
    metadata: Metadata,
}

impl RegularWatchFile {
    fn open_if_present(&self) -> io::Result<Option<File>> {
        match File::open(&self.path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn inspect_watch_file(root: &Path, configured: &OsStr) -> Result<WatchFileInspection, Failure> {
    let display = configured.to_string_lossy();
    let path = root.join(configured);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(WatchFileInspection::Missing);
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
    Ok(WatchFileInspection::Regular(RegularWatchFile {
        path,
        metadata,
    }))
}

fn fingerprint_watch_file(
    root: &Path,
    configured: &OsStr,
    fingerprint: &mut Fingerprint,
) -> Result<(), Failure> {
    let display = configured.to_string_lossy();
    let regular = match inspect_watch_file(root, configured)? {
        WatchFileInspection::Missing => {
            write_missing_watch_file(fingerprint, configured)?;
            return Ok(());
        }
        WatchFileInspection::Regular(regular) => regular,
    };
    let length = u32::try_from(regular.metadata.len()).map_err(|_| {
        Failure::cannot("fingerprint watch file", quote(&display)).cause(Detail::new(format!(
            "length {} exceeds the 32-bit length prefix",
            regular.metadata.len()
        )))
    })?;

    // Open before writing the entry header so a file that disappears between
    // metadata inspection and opening is still fingerprinted as missing.
    let Some(file) = regular
        .open_if_present()
        .map_err(|error| Failure::cannot("read watch file", quote(&display)).cause(error))?
    else {
        write_missing_watch_file(fingerprint, configured)?;
        return Ok(());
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

fn materialize_watch_file(root: &Path, snapshot: &Path, watch_file: &OsStr) -> Result<(), Failure> {
    let display = watch_file.to_string_lossy();
    let destination = snapshot.join(watch_file);
    let regular = match inspect_watch_file(root, watch_file)? {
        WatchFileInspection::Missing => {
            // A watch file missing from the project root must also be absent
            // from the snapshot so it fingerprints with the missing-file
            // encoding.
            return remove_snapshot_watch_file(&destination, watch_file);
        }
        WatchFileInspection::Regular(regular) => regular,
    };

    match fs::symlink_metadata(&destination) {
        // Keep the snapshot's existing copy rather than overwriting it from the
        // project root: the snapshot's own bytes are the fingerprint input.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(
                Failure::cannot("inspect evaluation snapshot watch file", quote(&display))
                    .cause(error),
            );
        }
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            Failure::cannot(
                "create directory for evaluation snapshot watch file",
                quote(&display),
            )
            .cause(error)
        })?;
    }

    let Some(mut source) = regular
        .open_if_present()
        .map_err(|error| copy_watch_file_failure(&display, snapshot, error))?
    else {
        return remove_snapshot_watch_file(&destination, watch_file);
    };
    let mut snapshot_file = match File::create(&destination) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return remove_snapshot_watch_file(&destination, watch_file);
        }
        Err(error) => return Err(copy_watch_file_failure(&display, snapshot, error)),
    };
    io::copy(&mut source, &mut snapshot_file)
        .map_err(|error| copy_watch_file_failure(&display, snapshot, error))?;
    snapshot_file
        .set_permissions(regular.metadata.permissions())
        .map_err(|error| copy_watch_file_failure(&display, snapshot, error))?;
    Ok(())
}

fn copy_watch_file_failure(display: &str, snapshot: &Path, error: io::Error) -> Failure {
    Failure::cannot(
        "copy watch file",
        format!(
            "{} into evaluation snapshot {}",
            quote(display),
            quote(snapshot.display())
        ),
    )
    .cause(error)
}

fn remove_snapshot_watch_file(destination: &Path, watch_file: &OsStr) -> Result<(), Failure> {
    let result = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir(destination),
        Ok(_) => fs::remove_file(destination),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    result.map_err(|error| {
        Failure::cannot(
            "remove stale snapshot watch file",
            quote(watch_file.to_string_lossy()),
        )
        .cause(error)
    })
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

    use super::WatchFiles;
    use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
    use crate::test_support::{TempDir, watch_files};

    fn watch_path(path: &str) -> OsString {
        OsString::from(path)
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
    fn fingerprint_encodes_sorted_watch_file_entries_with_content_and_missing_markers() {
        let temp = TempDir::new();
        fs::write(temp.path.join("a.lock"), "alpha").expect("a.lock should be writable");

        let fingerprint = watch_files(&["b.lock", "a.lock"])
            .fingerprint(&temp.path)
            .expect("valid watch files should fingerprint");

        assert_eq!(
            fingerprint,
            MoatDevShellFingerprint::Active(
                "5cc9d77e9a2d3d78701578c9d153e99e0619e3015f146e8b7e83fbd0641b0ac9".to_owned()
            ),
            "fingerprint must encode only sorted watch-file entries with content and missing markers unchanged"
        );
    }

    #[test]
    fn empty_watch_files_yield_empty_fingerprint() {
        let temp = TempDir::new();
        let fingerprint = watch_files(&[])
            .fingerprint(&temp.path)
            .expect("empty watch files must not fail");

        assert_eq!(
            fingerprint,
            MoatDevShellFingerprint::Empty,
            "empty normalized watch files must yield an empty fingerprint"
        );
    }

    #[test]
    fn watch_file_content_and_existence_determine_the_fingerprint() {
        let temp = TempDir::new();
        fs::write(temp.path.join("flake.lock"), "locked").expect("flake.lock should be writable");
        let watch_files = watch_files(&["flake.lock"]);

        let first = watch_files
            .fingerprint(&temp.path)
            .expect("fingerprint should succeed");
        assert_eq!(
            first,
            MoatDevShellFingerprint::Active(
                "7c5a6a99ab2ae221834e4acc3b189657dc6de783251a3b893f14cac66f1b6810".to_owned()
            ),
            "known watch-file input must match the documented length-prefixed encoding"
        );

        fs::write(temp.path.join("flake.lock"), "changed").expect("flake.lock should be writable");
        let changed = watch_files
            .fingerprint(&temp.path)
            .expect("changed watch file should fingerprint");
        assert_ne!(
            first, changed,
            "changing watch-file content must change the fingerprint"
        );

        fs::remove_file(temp.path.join("flake.lock")).expect("flake.lock should be removable");
        let missing = watch_files
            .fingerprint(&temp.path)
            .expect("missing watch file should fingerprint");
        assert_ne!(
            first, missing,
            "removing a watch file must change the fingerprint"
        );
        assert_ne!(
            changed, missing,
            "missing watch file must differ from present watch file content"
        );
    }

    #[test]
    fn directory_watch_path_returns_structured_failure() {
        let temp = TempDir::new();
        fs::create_dir(temp.path.join("watched-dir"))
            .expect("test watch directory should be creatable");

        let error = watch_files(&["watched-dir"])
            .fingerprint(&temp.path)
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
            .fingerprint(&temp.path)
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
            .fingerprint(&temp.path)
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
            .fingerprint(&temp.path)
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

    #[test]
    fn materialize_copies_present_watch_file_into_snapshot() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");

        watch_files(&["flake.lock"])
            .materialize_into(&project.path, &snapshot.path)
            .unwrap_or_else(|error| panic!("present watch file should materialize: {error}"));

        assert_eq!(
            fs::read_to_string(snapshot.path.join("flake.lock")).ok(),
            Some("locked".to_owned()),
            "materialization must copy the live watch file contents into the snapshot"
        );
    }

    #[test]
    fn materialize_keeps_existing_snapshot_copy_untouched() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::write(project.path.join("flake.lock"), "live-content")
            .expect("project watch file should be writable");
        fs::write(snapshot.path.join("flake.lock"), "snapshot-content")
            .expect("snapshot watch file should be writable");

        watch_files(&["flake.lock"])
            .materialize_into(&project.path, &snapshot.path)
            .unwrap_or_else(|error| panic!("existing snapshot copy should be preserved: {error}"));

        assert_eq!(
            fs::read_to_string(snapshot.path.join("flake.lock")).ok(),
            Some("snapshot-content".to_owned()),
            "materialization must leave an existing snapshot copy untouched"
        );
    }

    #[test]
    fn materialize_removes_missing_watch_file_from_snapshot() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::write(snapshot.path.join("missing.lock"), "stale-content")
            .expect("stale snapshot watch file should be writable");

        watch_files(&["missing.lock"])
            .materialize_into(&project.path, &snapshot.path)
            .unwrap_or_else(|error| panic!("missing watch file should be removed: {error}"));

        assert!(
            fs::symlink_metadata(snapshot.path.join("missing.lock")).is_err(),
            "materialization must remove a missing watch file's stale snapshot copy"
        );
    }

    #[test]
    fn materialize_creates_parent_directories_for_nested_ignored_watch_files() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::write(project.path.join(".gitignore"), "nested/ignored.lock\n")
            .expect(".gitignore should be writable");
        fs::create_dir(project.path.join("nested"))
            .expect("nested project directory should be creatable");
        fs::write(project.path.join("nested/ignored.lock"), "nested-content")
            .expect("nested ignored watch file should be writable");

        watch_files(&["nested/ignored.lock"])
            .materialize_into(&project.path, &snapshot.path)
            .unwrap_or_else(|error| {
                panic!("nested ignored watch file should materialize: {error}")
            });

        assert_eq!(
            fs::read_to_string(snapshot.path.join("nested/ignored.lock")).ok(),
            Some("nested-content".to_owned()),
            "materialization must create missing parent directories and include ignored watch files"
        );
    }

    #[test]
    fn live_and_materialized_snapshot_fingerprints_agree() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::write(
            project.path.join(".gitignore"),
            "ignored.lock\nnested/ignored.lock\n",
        )
        .expect(".gitignore should be writable");
        fs::write(project.path.join("present.lock"), "present-content")
            .expect("present watch file should be writable");
        fs::write(project.path.join("ignored.lock"), "ignored-content")
            .expect("ignored watch file should be writable");
        fs::create_dir(project.path.join("nested"))
            .expect("nested project directory should be creatable");
        fs::write(project.path.join("nested/ignored.lock"), "nested-content")
            .expect("nested ignored watch file should be writable");
        let watch_files = watch_files(&[
            "present.lock",
            "missing.lock",
            "ignored.lock",
            "nested/ignored.lock",
        ]);

        watch_files
            .materialize_into(&project.path, &snapshot.path)
            .unwrap_or_else(|error| panic!("watch files should materialize: {error}"));
        let live = watch_files
            .fingerprint(&project.path)
            .expect("live project watch files should fingerprint");
        let materialized = watch_files
            .fingerprint(&snapshot.path)
            .expect("materialized snapshot watch files should fingerprint");

        assert!(
            matches!(live, MoatDevShellFingerprint::Active(_)),
            "non-empty watch files must produce an active fingerprint"
        );
        assert_eq!(
            live, materialized,
            "live project and materialized snapshot fingerprints must agree for present, missing, nested, and ignored watch files"
        );
        assert!(
            fs::symlink_metadata(snapshot.path.join("missing.lock")).is_err(),
            "materialization must keep a missing watch file absent from the snapshot"
        );
    }

    #[test]
    fn materialize_directory_watch_path_returns_structured_failure() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        fs::create_dir(project.path.join("watched-dir"))
            .expect("test watch directory should be creatable");

        let error = watch_files(&["watched-dir"])
            .materialize_into(&project.path, &snapshot.path)
            .expect_err("directory watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file 'watched-dir': is a directory",
            "directory watch path must keep its path and reason in standard format"
        );
        assert!(
            fs::symlink_metadata(snapshot.path.join("watched-dir")).is_err(),
            "rejected directory watch path must not be materialized"
        );
    }

    #[test]
    fn materialize_non_regular_watch_path_returns_structured_failure() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        let socket_path = project.path.join("watched-socket");
        let _listener =
            UnixListener::bind(&socket_path).expect("test watch socket should be bindable");

        let error = watch_files(&["watched-socket"])
            .materialize_into(&project.path, &snapshot.path)
            .expect_err("non-regular watch path must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid watch file 'watched-socket': is not a regular file",
            "non-regular watch path must keep its path and reason in standard format"
        );
    }

    #[test]
    fn materialize_uninspectable_watch_file_returns_structured_failure() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        std::os::unix::fs::symlink("loop.lock", project.path.join("loop.lock"))
            .expect("test watch symlink loop should be creatable");

        let error = watch_files(&["loop.lock"])
            .materialize_into(&project.path, &snapshot.path)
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
    fn materialize_unreadable_watch_file_returns_structured_copy_failure() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        let watch_file = project.path.join("secret.lock");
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
            .materialize_into(&project.path, &snapshot.path)
            .expect_err("unreadable watch file must be rejected");
        fs::set_permissions(&watch_file, fs::Permissions::from_mode(0o600))
            .expect("test watch file permissions should be restorable");

        let expected_prefix = format!(
            "cannot copy watch file 'secret.lock' into evaluation snapshot '{}': ",
            snapshot.path.display()
        );
        let message = error.to_string();
        assert!(
            message.starts_with(&expected_prefix),
            "unreadable watch file must render the copy summary with its path and snapshot; actual: {message:?}"
        );
        assert!(
            error.source().is_some(),
            "unreadable watch file must expose the copy error as its source"
        );
        assert!(
            fs::symlink_metadata(snapshot.path.join("secret.lock")).is_err(),
            "failed watch file copy must not leave a snapshot copy"
        );
    }

    #[test]
    fn materialize_unremovable_stale_snapshot_copy_returns_structured_failure() {
        let project = TempDir::new();
        let snapshot = TempDir::new();
        let stale = snapshot.path.join("stale.lock");
        fs::create_dir(&stale).expect("stale snapshot directory should be creatable");
        fs::write(stale.join("child"), "occupied")
            .expect("stale snapshot directory child should be writable");

        let error = watch_files(&["stale.lock"])
            .materialize_into(&project.path, &snapshot.path)
            .expect_err("non-empty stale snapshot directory must fail removal");

        let message = error.to_string();
        assert!(
            message.starts_with("cannot remove stale snapshot watch file 'stale.lock': "),
            "unremovable stale snapshot copy must render a standard removal summary; actual: {message:?}"
        );
        assert!(
            error.source().is_some(),
            "unremovable stale snapshot copy must expose the removal error as its source"
        );
    }
}
