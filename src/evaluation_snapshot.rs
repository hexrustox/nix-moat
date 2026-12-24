//! Immutable evaluation snapshots with watch-file overlay and fingerprint verification.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::failure::{Detail, Failure, quote};
use crate::watch_files::WatchFiles;

/// Verified immutable evaluation snapshot in the Nix store.
///
/// Callers can observe only the snapshot's Nix store path, never unverified or
/// intermediate state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluationSnapshot {
    store_path: PathBuf,
}

impl EvaluationSnapshot {
    /// Returns the snapshot's Nix store path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.store_path
    }
}

/// External Nix store operations needed to create an evaluation snapshot.
pub trait SnapshotStore {
    /// Archives the flake source at `project_root` and returns its directory.
    ///
    /// # Errors
    ///
    /// Returns an error when archiving fails or the archived path is invalid.
    fn archive_flake_source(&self, project_root: &Path) -> Result<PathBuf, Failure>;

    /// Imports the staged snapshot tree at `staged_snapshot` into the Nix
    /// store and returns the imported directory.
    ///
    /// # Errors
    ///
    /// Returns an error when importing fails or the imported path is invalid.
    fn import_snapshot(
        &self,
        project_root: &Path,
        staged_snapshot: &Path,
    ) -> Result<PathBuf, Failure>;
}

/// Production [`SnapshotStore`] backed by `nix flake archive` and `nix-store --add`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NixSnapshotStore;

impl SnapshotStore for NixSnapshotStore {
    fn archive_flake_source(&self, project_root: &Path) -> Result<PathBuf, Failure> {
        let output = Command::new("nix")
            .arg("flake")
            .arg("archive")
            .arg("--json")
            .arg("--no-update-lock-file")
            .arg(".")
            .current_dir(project_root)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure("nix", error))?;
        if !output.status.success() {
            return Err(Failure::cannot("create", "evaluation snapshot")
                .command_failure("nix", &output)
                .hint("ensure flake.lock is present and up to date"));
        }
        let stdout = std::str::from_utf8(&output.stdout).map_err(|_| {
            Failure::invalid("evaluation snapshot path")
                .cause(Detail::new("nix flake archive returned non-UTF-8 output"))
        })?;
        let snapshot = parse_flake_archive_path(stdout)?;
        validate_snapshot_directory(&snapshot)?;
        Ok(snapshot)
    }

    fn import_snapshot(
        &self,
        project_root: &Path,
        staged_snapshot: &Path,
    ) -> Result<PathBuf, Failure> {
        let output = Command::new("nix-store")
            .arg("--add")
            .arg(staged_snapshot)
            .current_dir(project_root)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure("nix-store", error))?;
        if !output.status.success() {
            return Err(Failure::cannot("import", "evaluation snapshot")
                .command_failure("nix-store", &output));
        }
        let stdout = std::str::from_utf8(&output.stdout).map_err(|_| {
            Failure::invalid("evaluation snapshot path")
                .cause(Detail::new("nix-store --add returned non-UTF-8 output"))
        })?;
        let path = stdout.trim();
        if path.is_empty() || path.contains(['\n', '\r']) {
            return Err(
                Failure::invalid("evaluation snapshot path").cause(Detail::new(
                    "nix-store --add returned an empty or multiline path",
                )),
            );
        }
        let snapshot = PathBuf::from(path);
        validate_snapshot_directory(&snapshot)?;
        Ok(snapshot)
    }
}

#[derive(Deserialize)]
struct FlakeArchive {
    path: String,
}

fn parse_flake_archive_path(json: &str) -> Result<PathBuf, Failure> {
    let archive: FlakeArchive = serde_json::from_str(json).map_err(|_| {
        Failure::invalid("evaluation snapshot path")
            .cause(Detail::new("nix flake archive returned malformed JSON"))
    })?;
    if archive.path.is_empty() {
        return Err(Failure::invalid("evaluation snapshot path")
            .cause(Detail::new("nix flake archive returned an empty path")));
    }
    Ok(PathBuf::from(archive.path))
}

fn validate_snapshot_directory(snapshot: &Path) -> Result<(), Failure> {
    let metadata = fs::metadata(snapshot).map_err(|error| {
        Failure::cannot("inspect evaluation snapshot", quote(snapshot.display())).cause(error)
    })?;
    if !metadata.is_dir() {
        return Err(
            Failure::invalid(format!("evaluation snapshot {}", quote(snapshot.display())))
                .cause(Detail::new("is not a directory")),
        );
    }
    Ok(())
}

fn spawn_failure(program: &str, error: io::Error) -> Failure {
    Failure::cannot("run", quote(program)).cause(error)
}

impl EvaluationSnapshot {
    /// Creates a verified evaluation snapshot from the project's flake source
    /// and watch files.
    ///
    /// # Errors
    ///
    /// Returns an error when archiving, snapshot materialization, staging,
    /// importing, or fingerprint verification fails.
    pub fn create(
        project_root: &Path,
        watch_files: &WatchFiles,
        moat_dev_shell_name: &str,
        expected_fingerprint: Option<&str>,
        scratch_dir: &Path,
        store: &dyn SnapshotStore,
    ) -> Result<Self, Failure> {
        let archived = store.archive_flake_source(project_root)?;
        let archived_metadata = fs::metadata(&archived).map_err(|error| {
            Failure::cannot("inspect evaluation snapshot", quote(archived.display())).cause(error)
        })?;
        let snapshot_path = if archived_metadata.permissions().readonly() {
            let staged = scratch_dir.join("snapshot");
            copy_snapshot_tree(&archived, &staged)?;
            watch_files.materialize_into(project_root, &staged)?;
            store.import_snapshot(project_root, &staged)?
        } else {
            watch_files.materialize_into(project_root, &archived)?;
            archived
        };
        if let Some(expected_fingerprint) = expected_fingerprint {
            verify_snapshot_fingerprint(
                &snapshot_path,
                moat_dev_shell_name,
                expected_fingerprint,
                watch_files,
            )?;
        }
        Ok(Self {
            store_path: snapshot_path,
        })
    }
}

fn verify_snapshot_fingerprint(
    snapshot: &Path,
    moat_dev_shell_name: &str,
    expected_fingerprint: &str,
    watch_files: &WatchFiles,
) -> Result<(), Failure> {
    let fingerprint = watch_files
        .fingerprint(snapshot, moat_dev_shell_name)
        .map_err(|failure| {
            Failure::cannot("fingerprint evaluation snapshot", quote(snapshot.display()))
                .cause(failure)
        })?
        .ok_or_else(|| {
            Failure::invalid(format!("evaluation snapshot {}", quote(snapshot.display()))).cause(
                Detail::new(format!(
                    "moat devshell fingerprint mismatch: expected {}, found none; 'moat-server' was not started",
                    quote(expected_fingerprint)
                )),
            )
        })?;
    if fingerprint != expected_fingerprint {
        return Err(
            Failure::invalid(format!("evaluation snapshot {}", quote(snapshot.display()))).cause(
                Detail::new(format!(
                    "moat devshell fingerprint mismatch: expected {}, found {}; 'moat-server' was not started",
                    quote(expected_fingerprint),
                    quote(&fingerprint)
                )),
            ),
        );
    }
    Ok(())
}

fn copy_snapshot_tree(source: &Path, destination: &Path) -> Result<(), Failure> {
    let metadata = fs::symlink_metadata(source).map_err(|error| {
        Failure::cannot("inspect evaluation snapshot entry", quote(source.display())).cause(error)
    })?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        fs::create_dir(destination).map_err(|error| {
            Failure::cannot(
                "create staged evaluation snapshot directory",
                quote(destination.display()),
            )
            .cause(error)
        })?;
        let entries = fs::read_dir(source).map_err(|error| {
            Failure::cannot(
                "read evaluation snapshot directory",
                quote(source.display()),
            )
            .cause(error)
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                Failure::cannot(
                    "read evaluation snapshot directory",
                    quote(source.display()),
                )
                .cause(error)
            })?;
            copy_snapshot_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        fs::set_permissions(destination, permissions).map_err(|error| {
            Failure::cannot(
                "make staged evaluation snapshot directory writable",
                quote(destination.display()),
            )
            .cause(error)
        })?;
    } else if file_type.is_symlink() {
        let target = fs::read_link(source).map_err(|error| {
            Failure::cannot("read evaluation snapshot symlink", quote(source.display()))
                .cause(error)
        })?;
        std::os::unix::fs::symlink(&target, destination).map_err(|error| {
            Failure::cannot(
                "copy evaluation snapshot symlink",
                quote_copy_paths(source, destination),
            )
            .cause(error)
        })?;
    } else if file_type.is_file() {
        fs::copy(source, destination).map_err(|error| {
            Failure::cannot(
                "copy evaluation snapshot file",
                quote_copy_paths(source, destination),
            )
            .cause(error)
        })?;
    } else {
        return Err(Failure::invalid(format!(
            "evaluation snapshot entry {}",
            quote(source.display())
        ))
        .cause(Detail::new("has an unsupported file type")));
    }
    Ok(())
}

fn quote_copy_paths(source: &Path, destination: &Path) -> String {
    format!(
        "{} to {}",
        quote(source.display()),
        quote(destination.display())
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{EvaluationSnapshot, SnapshotStore};
    use crate::failure::{Detail, Failure};
    use crate::watch_files::WatchFiles;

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
                    "nix-moat-evaluation-snapshot-test-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!(
                            "failed to create temp evaluation-snapshot directory under {base:?}: {error}"
                        );
                    }
                }
            }
            panic!("failed to create unique temp evaluation-snapshot directory under {base:?}");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct FakeSnapshotStore {
        archive_path: PathBuf,
        imported_path: Option<PathBuf>,
        archive_error: Option<String>,
        import_error: Option<String>,
        archive_roots: RefCell<Vec<PathBuf>>,
        import_requests: RefCell<Vec<(PathBuf, PathBuf)>>,
    }

    impl FakeSnapshotStore {
        fn new(archive_path: PathBuf) -> Self {
            Self {
                archive_path,
                imported_path: None,
                archive_error: None,
                import_error: None,
                archive_roots: RefCell::new(Vec::new()),
                import_requests: RefCell::new(Vec::new()),
            }
        }

        fn with_imported_path(mut self, imported_path: PathBuf) -> Self {
            self.imported_path = Some(imported_path);
            self
        }

        fn failing_archive(message: &str) -> Self {
            Self {
                archive_path: PathBuf::new(),
                imported_path: None,
                archive_error: Some(message.to_owned()),
                import_error: None,
                archive_roots: RefCell::new(Vec::new()),
                import_requests: RefCell::new(Vec::new()),
            }
        }

        fn failing_import(archive_path: PathBuf, message: &str) -> Self {
            Self {
                archive_path,
                imported_path: None,
                archive_error: None,
                import_error: Some(message.to_owned()),
                archive_roots: RefCell::new(Vec::new()),
                import_requests: RefCell::new(Vec::new()),
            }
        }

        fn archive_roots(&self) -> Vec<PathBuf> {
            self.archive_roots.borrow().clone()
        }

        fn import_requests(&self) -> Vec<(PathBuf, PathBuf)> {
            self.import_requests.borrow().clone()
        }
    }

    impl SnapshotStore for FakeSnapshotStore {
        fn archive_flake_source(&self, project_root: &Path) -> Result<PathBuf, Failure> {
            self.archive_roots
                .borrow_mut()
                .push(project_root.to_path_buf());
            if let Some(message) = &self.archive_error {
                return Err(
                    Failure::cannot("archive", "flake source").cause(Detail::new(message.clone()))
                );
            }
            Ok(self.archive_path.clone())
        }

        fn import_snapshot(
            &self,
            project_root: &Path,
            staged_snapshot: &Path,
        ) -> Result<PathBuf, Failure> {
            self.import_requests
                .borrow_mut()
                .push((project_root.to_path_buf(), staged_snapshot.to_path_buf()));
            if let Some(message) = &self.import_error {
                return Err(Failure::cannot("import", "evaluation snapshot")
                    .cause(Detail::new(message.clone())));
            }
            Ok(self
                .imported_path
                .clone()
                .unwrap_or_else(|| staged_snapshot.to_path_buf()))
        }
    }

    fn watch_files(paths: &[&str]) -> WatchFiles {
        let configured: Vec<std::ffi::OsString> =
            paths.iter().map(std::ffi::OsString::from).collect();
        WatchFiles::new(&configured).expect("test watch paths should validate")
    }

    #[test]
    fn read_only_archive_is_copied_materialized_and_imported() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let imported = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        fs::write(archive.path.join("flake.nix"), "flake-source")
            .expect("archived flake file should be writable");
        fs::write(archive.path.join("stale.lock"), "stale")
            .expect("archived stale watch file should be writable");
        fs::create_dir(archive.path.join("nested"))
            .expect("archived nested directory should be creatable");
        fs::write(archive.path.join("nested/file"), "nested-content")
            .expect("archived nested file should be writable");
        std::os::unix::fs::symlink("flake.nix", archive.path.join("link"))
            .expect("archived symlink should be creatable");
        let store =
            FakeSnapshotStore::new(archive.path.clone()).with_imported_path(imported.path.clone());
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock", "stale.lock"]),
            "moat",
            None,
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let snapshot = result.expect("read-only archive snapshot should be created");
        assert_eq!(
            snapshot.path(),
            imported.path.as_path(),
            "read-only archive result must return the imported store path"
        );
        let requests = store.import_requests();
        assert_eq!(
            requests.len(),
            1,
            "read-only archive result must be imported exactly once"
        );
        let (root, staged) = &requests[0];
        assert_eq!(root, &project.path, "import must name the project root");
        assert_eq!(
            staged,
            &scratch.path.join("snapshot"),
            "import must receive the staged snapshot tree under scratch"
        );
        assert_eq!(
            fs::read_to_string(staged.join("flake.nix")).ok(),
            Some("flake-source".to_owned()),
            "staging must copy archived files"
        );
        assert_eq!(
            fs::read_to_string(staged.join("nested/file")).ok(),
            Some("nested-content".to_owned()),
            "staging must copy archived nested files"
        );
        assert!(
            fs::symlink_metadata(staged.join("link"))
                .is_ok_and(|metadata| metadata.file_type().is_symlink()),
            "staging must copy archived symlinks as symlinks"
        );
        assert_eq!(
            fs::read_link(staged.join("link")).ok().as_deref(),
            Some(Path::new("flake.nix")),
            "staging must preserve symlink targets"
        );
        assert_eq!(
            fs::read_to_string(staged.join("flake.lock")).ok(),
            Some("locked".to_owned()),
            "watch files must be materialized into the staged tree"
        );
        assert!(
            fs::symlink_metadata(staged.join("stale.lock")).is_err(),
            "a watch file missing from the project root must be removed from the staged tree"
        );
        assert!(
            fs::symlink_metadata(archive.path.join("flake.lock")).is_err(),
            "a read-only archive must not be materialized in place"
        );
    }

    const KNOWN_LOCKED_FINGERPRINT: &str =
        "e172c48e72df5e0c6a63eda971d50450d0300200b06add1972b16aa0fcac8af1";
    const DIFFERENT_LOCKED_FINGERPRINT: &str =
        "4ce6bb3781af8d7bef6a1f4967e030edafb936ecf437c3170209c03ee12d6ea8";

    #[test]
    fn matching_expected_fingerprint_yields_verified_imported_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let imported = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        fs::write(imported.path.join("flake.lock"), "locked")
            .expect("imported watch file should be writable");
        let store =
            FakeSnapshotStore::new(archive.path.clone()).with_imported_path(imported.path.clone());
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            Some(KNOWN_LOCKED_FINGERPRINT),
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let snapshot = result.expect("matching expected fingerprint must yield a snapshot");
        assert_eq!(
            snapshot.path(),
            imported.path.as_path(),
            "verified snapshot must expose the imported store path"
        );
    }

    #[test]
    fn mismatched_expected_fingerprint_fails_closed_with_imported_path() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let imported = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        fs::write(imported.path.join("flake.lock"), "different")
            .expect("imported watch file should be writable");
        let store =
            FakeSnapshotStore::new(archive.path.clone()).with_imported_path(imported.path.clone());
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            Some(KNOWN_LOCKED_FINGERPRINT),
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let error = result.expect_err("mismatched fingerprint must fail closed");
        assert_eq!(
            error.to_string(),
            format!(
                "invalid evaluation snapshot '{}': moat devshell fingerprint mismatch: expected '{}', found '{}'; 'moat-server' was not started",
                imported.path.display(),
                KNOWN_LOCKED_FINGERPRINT,
                DIFFERENT_LOCKED_FINGERPRINT
            ),
            "mismatch diagnostic must identify the verified snapshot and keep the existing wording"
        );
    }

    #[test]
    fn absent_snapshot_fingerprint_when_expected_fails_closed_as_found_none() {
        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let store = FakeSnapshotStore::new(archive.path.clone());

        let error = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&[]),
            "moat",
            Some("expected-fingerprint"),
            &scratch.path,
            &store,
        )
        .expect_err("absent snapshot fingerprint must fail closed when one is expected");

        assert_eq!(
            error.to_string(),
            format!(
                "invalid evaluation snapshot '{}': moat devshell fingerprint mismatch: expected 'expected-fingerprint', found none; 'moat-server' was not started",
                archive.path.display()
            ),
            "found-none mismatch diagnostic must preserve the existing wording"
        );
    }

    #[test]
    fn absent_expected_fingerprint_skips_snapshot_verification() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let imported = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        let store =
            FakeSnapshotStore::new(archive.path.clone()).with_imported_path(imported.path.clone());
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            None,
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let snapshot = result.expect("absent expected fingerprint must skip verification");
        assert_eq!(
            snapshot.path(),
            imported.path.as_path(),
            "unverified snapshot must still expose the imported store path"
        );
        assert!(
            fs::symlink_metadata(imported.path.join("flake.lock")).is_err(),
            "the imported path deliberately lacks the watch file so verification would have failed"
        );
    }

    #[test]
    fn archive_adapter_failure_propagates_without_staging_or_importing() {
        let project = TempDir::new();
        let scratch = TempDir::new();
        let store = FakeSnapshotStore::failing_archive("archive unavailable");

        let error = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            Some("expected"),
            &scratch.path,
            &store,
        )
        .expect_err("archive adapter failure must abort snapshot creation");

        assert_eq!(
            error.to_string(),
            "cannot archive flake source: archive unavailable",
            "archive adapter failure must propagate its diagnostic"
        );
        assert!(
            store.import_requests().is_empty(),
            "archive failure must prevent snapshot import"
        );
        assert!(
            fs::symlink_metadata(scratch.path.join("snapshot")).is_err(),
            "archive failure must not create staged snapshot state"
        );
    }

    #[test]
    fn import_adapter_failure_propagates_after_materializing_staged_tree() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        let store = FakeSnapshotStore::failing_import(archive.path.clone(), "import unavailable");
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            None,
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let error = result.expect_err("import adapter failure must abort snapshot creation");
        assert_eq!(
            error.to_string(),
            "cannot import evaluation snapshot: import unavailable",
            "import adapter failure must propagate its diagnostic"
        );
        let requests = store.import_requests();
        assert_eq!(
            requests.len(),
            1,
            "read-only archive must request exactly one import before failing"
        );
        assert_eq!(
            fs::read_to_string(requests[0].1.join("flake.lock")).ok(),
            Some("locked".to_owned()),
            "watch files must be materialized into staging before import is requested"
        );
    }

    #[test]
    fn incompatible_snapshot_watch_file_wraps_fingerprint_failure() {
        use std::os::unix::fs::PermissionsExt;

        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        let imported = TempDir::new();
        fs::create_dir(imported.path.join("watched-dir"))
            .expect("imported watch directory should be creatable");
        let store =
            FakeSnapshotStore::new(archive.path.clone()).with_imported_path(imported.path.clone());
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o555))
            .expect("archive directory should be made read-only");

        let result = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["watched-dir"]),
            "moat",
            Some("expected"),
            &scratch.path,
            &store,
        );
        fs::set_permissions(&archive.path, fs::Permissions::from_mode(0o755))
            .expect("archive directory permissions should be restored");

        let error = result.expect_err("unfingerprintable snapshot must fail closed");
        assert_eq!(
            error.to_string(),
            format!(
                "cannot fingerprint evaluation snapshot '{}': invalid watch file 'watched-dir': is a directory",
                imported.path.display()
            ),
            "fingerprint inspection failure must keep its wrapper summary and cause"
        );
    }

    #[test]
    fn writable_archive_materializes_watch_files_and_returns_archive_path() {
        let project = TempDir::new();
        let scratch = TempDir::new();
        let archive = TempDir::new();
        fs::write(project.path.join("flake.lock"), "locked")
            .expect("project watch file should be writable");
        let store = FakeSnapshotStore::new(archive.path.clone());

        let snapshot = EvaluationSnapshot::create(
            &project.path,
            &watch_files(&["flake.lock"]),
            "moat",
            None,
            &scratch.path,
            &store,
        )
        .expect("writable archive snapshot should be created");

        assert_eq!(
            snapshot.path(),
            archive.path.as_path(),
            "writable archive result must be returned as the snapshot path"
        );
        assert_eq!(
            fs::read_to_string(archive.path.join("flake.lock")).ok(),
            Some("locked".to_owned()),
            "watch files must be materialized into the writable archive"
        );
        assert_eq!(
            store.archive_roots(),
            vec![project.path.clone()],
            "the store must archive the project root"
        );
        assert!(
            store.import_requests().is_empty(),
            "a writable archive result must not be imported"
        );
        assert!(
            fs::symlink_metadata(scratch.path.join("snapshot")).is_err(),
            "a writable archive result must not create staged snapshot state"
        );
    }
}
