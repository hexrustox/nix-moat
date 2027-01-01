//! Project-scoped moat devshell cache format, lookup, integrity validation, restoration, staging, and publication.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::failure::{Detail, Failure, quote, spawn_failure};
use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
use crate::sha256_hex;

const CACHE_FORMAT_VERSION: &str = "3";
const FORMAT_VERSION_KEY: &str = "format-version";
const MOAT_DEV_SHELL_FINGERPRINT_KEY: &str = "moat-devshell-fingerprint";
const PROFILE_TARGET_KEY: &str = "profile-target";

const METADATA_FILE: &str = "metadata";
const PROFILE_ROOT_FILE: &str = "profile";

#[derive(Debug, Clone, Copy)]
struct CacheArtifact {
    file: &'static str,
    checksum_key: &'static str,
    description: &'static str,
}

const ENV_SCRIPT: CacheArtifact = CacheArtifact {
    file: "env.sh",
    checksum_key: "env-script-sha256",
    description: "environment script",
};

const CLOSURE_PATHS: CacheArtifact = CacheArtifact {
    file: "closure-paths",
    checksum_key: "closure-paths-sha256",
    description: "closure path list",
};

const PROFILE_EXPORT: CacheArtifact = CacheArtifact {
    file: "profile.export",
    checksum_key: "profile-export-sha256",
    description: "profile export",
};

const ENV_SCRIPT_FILE: &str = ENV_SCRIPT.file;
const CLOSURE_PATHS_FILE: &str = CLOSURE_PATHS.file;
const PROFILE_EXPORT_FILE: &str = PROFILE_EXPORT.file;
const CACHE_ARTIFACTS: [CacheArtifact; 3] = [ENV_SCRIPT, CLOSURE_PATHS, PROFILE_EXPORT];

/// Read-only freshness classification of a project's **moat devshell cache**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevshellCacheFreshness {
    /// No cache state exists in the cache directory.
    Absent,
    /// The cache matches the expected moat devshell fingerprint and its
    /// artifacts are intact.
    Current,
    /// Cache state exists but is stale, fingerprint-mismatched, or corrupt.
    Stale,
}

/// Moat devshell cache bound to one project cache directory.
#[derive(Debug)]
pub struct DevshellCache {
    directory: PathBuf,
}

impl DevshellCache {
    /// Creates a cache value bound to `directory`.
    #[must_use]
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Restores a usable cached environment for the expected moat devshell fingerprint.
    ///
    /// Performs cache lookup and integrity validation, realizes missing closure
    /// paths, imports a missing profile target, and registers the profile GC root
    /// through `store`. Returns `None` silently when the fingerprint is `Empty`,
    /// or when the cache is absent, stale, incompatible, corrupt,
    /// fingerprint-mismatched, or cannot be restored.
    pub fn restore(
        &self,
        moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
        store: &impl DevshellStore,
    ) -> Option<UsableEnvironment> {
        let cached = self.lookup(moat_dev_shell_fingerprint)?;
        restore_cached_environment(&cached, store).ok()?;
        Some(UsableEnvironment::for_cache_dir(&self.directory))
    }

    /// Inspects cache freshness without mutating cache state, realizing Nix
    /// store paths, or invoking store commands.
    ///
    /// Returns [`DevshellCacheFreshness::Absent`] when no cache state exists,
    /// [`DevshellCacheFreshness::Current`] when cache lookup and integrity
    /// validation would succeed for the expected fingerprint, and
    /// [`DevshellCacheFreshness::Stale`] otherwise.
    #[must_use]
    pub fn freshness(
        &self,
        moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
    ) -> DevshellCacheFreshness {
        if !self.has_cache_state() {
            return DevshellCacheFreshness::Absent;
        }
        if self.lookup(moat_dev_shell_fingerprint).is_some() {
            DevshellCacheFreshness::Current
        } else {
            DevshellCacheFreshness::Stale
        }
    }

    fn has_cache_state(&self) -> bool {
        CACHE_ARTIFACTS
            .iter()
            .map(|artifact| artifact.file)
            .chain([METADATA_FILE, PROFILE_ROOT_FILE])
            .any(|file| fs::symlink_metadata(self.directory.join(file)).is_ok())
    }

    fn lookup(
        &self,
        moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
    ) -> Option<CachedEnvironment> {
        let MoatDevShellFingerprint::Active(expected_fingerprint) = moat_dev_shell_fingerprint
        else {
            return None;
        };
        let contents = fs::read_to_string(self.directory.join(METADATA_FILE)).ok()?;
        let metadata = parse_cache_metadata(&contents, expected_fingerprint)?;
        if !cache_files_intact(&self.directory, &metadata) {
            return None;
        }
        let closure = fs::read(self.directory.join(CLOSURE_PATHS_FILE)).ok()?;
        let closure_paths = parse_closure_paths(&closure)?;
        Some(CachedEnvironment {
            directory: self.directory.clone(),
            profile_target: metadata.profile_target,
            closure_paths,
        })
    }

    /// Creates a private staging directory for generating a new cache.
    ///
    /// # Errors
    ///
    /// Returns an error when the staging directory cannot be created or secured.
    pub fn stage(&self) -> Result<StagedCache, Failure> {
        StagedCache::create(&self.directory)
    }

    /// Publishes a staged cache into this cache directory and returns the
    /// resulting usable environment.
    ///
    /// Writes staged metadata with artifact checksums, omitting the fingerprint
    /// line for `Empty`, backs up the previous cache entries, publishes
    /// artifacts derived from the artifact table, registers the profile GC root
    /// through `store`, and publishes metadata last. If any step fails, all
    /// previously published entries are removed and the backed-up cache entries
    /// are restored.
    ///
    /// # Errors
    ///
    /// Returns an error when hashing or writing staged metadata, backing up or
    /// restoring previous cache entries, publishing an artifact or metadata, or
    /// GC-root registration through `store` fails.
    pub fn publish(
        &self,
        staged: StagedCache,
        moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
        profile_target: &Path,
        store: &impl DevshellStore,
    ) -> Result<UsableEnvironment, Failure> {
        staged.write_metadata(moat_dev_shell_fingerprint, profile_target)?;
        let published_files = published_cache_files();
        check_publish_destinations(&self.directory, &published_files)?;
        let backup_directory = staged.directory.join(".previous");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&backup_directory)
            .map_err(|error| {
                Failure::cannot(
                    "prepare cache publication backup",
                    quote(backup_directory.display()),
                )
                .cause(error)
            })?;
        let mut backup = CacheBackup::default();
        for &file in &published_files {
            if let Err(error) = backup.move_aside(&self.directory, &backup_directory, file) {
                let restore = backup.restore(&self.directory, &backup_directory);
                drop(staged);
                return Err(with_restore_error(error, restore));
            }
        }

        let publish_result = (|| -> Result<(), Failure> {
            for artifact in &CACHE_ARTIFACTS {
                publish_file(&staged.directory, &self.directory, artifact.file)?;
            }
            store.register_gc_root(&self.directory.join(PROFILE_ROOT_FILE), profile_target)?;
            publish_file(&staged.directory, &self.directory, METADATA_FILE)?;
            Ok(())
        })();

        match publish_result {
            Ok(()) => {
                let _ = fs::remove_dir_all(&backup_directory);
                drop(staged);
                Ok(UsableEnvironment::for_cache_dir(&self.directory))
            }
            Err(error) => {
                for &file in &published_files {
                    remove_cache_entry(&self.directory.join(file));
                }
                let restore = backup.restore(&self.directory, &backup_directory);
                drop(staged);
                Err(with_restore_error(error, restore))
            }
        }
    }
}

fn published_cache_files() -> Vec<&'static str> {
    CACHE_ARTIFACTS
        .iter()
        .map(|artifact| artifact.file)
        .chain([METADATA_FILE, PROFILE_ROOT_FILE])
        .collect()
}

fn check_publish_destinations(cache_dir: &Path, files: &[&str]) -> Result<(), Failure> {
    for &file in files {
        let destination = cache_dir.join(file);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                return Err(Failure::cannot(
                    "publish cache file",
                    format!("{} to {}", quote(file), quote(destination.display())),
                )
                .cause(Detail::new("destination is a directory")));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(
                    Failure::cannot("inspect cache path", quote(destination.display()))
                        .cause(error),
                );
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct CacheBackup {
    moved: Vec<&'static str>,
}

impl CacheBackup {
    fn move_aside(
        &mut self,
        cache_dir: &Path,
        backup_dir: &Path,
        file: &'static str,
    ) -> Result<(), Failure> {
        let source = cache_dir.join(file);
        match fs::symlink_metadata(&source) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(
                    Failure::cannot("inspect cache file", quote(source.display())).cause(error),
                );
            }
        }
        let backup = backup_dir.join(file);
        fs::rename(&source, &backup).map_err(|error| {
            Failure::cannot(
                "back up cache file",
                format!("{} to {}", quote(source.display()), quote(backup.display())),
            )
            .cause(error)
        })?;
        self.moved.push(file);
        Ok(())
    }

    fn restore(&self, cache_dir: &Path, backup_dir: &Path) -> Result<(), Failure> {
        for &file in self.moved.iter().rev() {
            let source = backup_dir.join(file);
            let destination = cache_dir.join(file);
            fs::rename(&source, &destination).map_err(|error| {
                Failure::cannot(
                    "restore cache file",
                    format!(
                        "{} to {}",
                        quote(source.display()),
                        quote(destination.display())
                    ),
                )
                .cause(error)
            })?;
        }
        Ok(())
    }
}

fn remove_cache_entry(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn with_restore_error(error: Failure, restore: Result<(), Failure>) -> Failure {
    match restore {
        Ok(()) => error,
        Err(restore_error) => {
            Failure::cannot("restore", "previous moat devshell cache").cause(Detail::new(format!(
                "{error}; cache restoration failed: {restore_error}"
            )))
        }
    }
}

fn publish_file(staging: &Path, cache_dir: &Path, file: &str) -> Result<(), Failure> {
    let destination = cache_dir.join(file);
    fs::rename(staging.join(file), &destination).map_err(|error| {
        Failure::cannot(
            "publish cache file",
            format!("{} to {}", quote(file), quote(destination.display())),
        )
        .cause(error)
    })
}

/// Private staging directory containing cache artifacts before publication.
#[derive(Debug)]
pub struct StagedCache {
    directory: PathBuf,
}

impl StagedCache {
    fn create(cache_dir: &Path) -> Result<Self, Failure> {
        let process_id = std::process::id();
        for attempt in 0..1_000 {
            let path = cache_dir.join(format!(".cache-staging-{process_id}-{attempt}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).map_err(
                        |error| {
                            let _ = fs::remove_dir(&path);
                            Failure::cannot("secure staging directory", quote(path.display()))
                                .cause(error)
                        },
                    )?;
                    return Ok(Self { directory: path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Failure::cannot(
                        "create cache staging directory",
                        quote(cache_dir.display()),
                    )
                    .cause(error));
                }
            }
        }
        Err(Failure::cannot(
            "create unique cache staging directory",
            quote(cache_dir.display()),
        )
        .cause(Detail::new("all candidate directories already exist")))
    }

    /// Returns the private scratch directory for generation intermediates.
    ///
    /// The directory is removed when this staged cache is dropped.
    #[must_use]
    pub fn scratch_dir(&self) -> &Path {
        &self.directory
    }

    fn artifact_path(&self, artifact: &CacheArtifact) -> PathBuf {
        self.directory.join(artifact.file)
    }

    fn create_artifact(&self, artifact: &CacheArtifact) -> Result<File, Failure> {
        let path = self.artifact_path(artifact);
        File::create(&path).map_err(|error| {
            Failure::cannot(
                format!("create staged {}", artifact.description),
                quote(path.display()),
            )
            .cause(error)
        })
    }

    /// Creates the staged environment script.
    ///
    /// # Errors
    ///
    /// Returns an error when the environment script cannot be created.
    pub fn create_env_script(&self) -> Result<File, Failure> {
        self.create_artifact(&ENV_SCRIPT)
    }

    /// Returns the staged profile link path passed to `nix print-dev-env`.
    #[must_use]
    pub fn profile_link_path(&self) -> PathBuf {
        self.directory.join(PROFILE_ROOT_FILE)
    }

    /// Writes the staged closure path list.
    ///
    /// # Errors
    ///
    /// Returns an error when the closure path list cannot be written.
    pub fn write_closure_paths(&self, paths: &[impl AsRef<Path>]) -> Result<(), Failure> {
        let mut contents = Vec::new();
        for path in paths {
            contents.extend_from_slice(path.as_ref().as_os_str().as_bytes());
            contents.push(b'\n');
        }
        let path = self.artifact_path(&CLOSURE_PATHS);
        fs::write(&path, contents).map_err(|error| {
            Failure::cannot("write staged closure path list", quote(path.display())).cause(error)
        })
    }

    /// Creates the staged profile export.
    ///
    /// # Errors
    ///
    /// Returns an error when the profile export cannot be created.
    pub fn create_profile_export(&self) -> Result<File, Failure> {
        self.create_artifact(&PROFILE_EXPORT)
    }

    /// Resolves the staged profile link to its Nix store target.
    ///
    /// # Errors
    ///
    /// Returns an error when the staged profile link cannot be resolved or its
    /// symlink chain is too deep.
    pub fn resolve_profile_target(&self) -> Result<PathBuf, Failure> {
        resolve_profile_target(&self.profile_link_path())
    }

    fn write_metadata(
        &self,
        moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
        profile_target: &Path,
    ) -> Result<(), Failure> {
        let digests = CACHE_ARTIFACTS
            .iter()
            .map(|artifact| hash_staged_file(&self.artifact_path(artifact), artifact.description))
            .collect::<Result<Vec<_>, _>>()?;
        write_metadata(
            &self.directory.join(METADATA_FILE),
            moat_dev_shell_fingerprint,
            profile_target,
            &digests,
        )
    }
}

fn resolve_profile_target(profile_path: &Path) -> Result<PathBuf, Failure> {
    let mut current = profile_path.to_path_buf();
    for _ in 0..16 {
        match fs::read_link(&current) {
            Ok(target) => {
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(target)
                };
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                return Ok(current);
            }
            Err(error) => {
                return Err(Failure::cannot(
                    "resolve devshell profile target",
                    quote(profile_path.display()),
                )
                .cause(error));
            }
        }
    }
    Err(Failure::cannot(
        "resolve devshell profile target",
        quote(profile_path.display()),
    )
    .cause(Detail::new("symlink chain is too deep")))
}

fn hash_staged_file(path: &Path, description: &str) -> Result<String, Failure> {
    let bytes = fs::read(path).map_err(|error| {
        Failure::cannot(format!("hash staged {description}"), quote(path.display())).cause(error)
    })?;
    Ok(sha256_hex(&bytes))
}

impl Drop for StagedCache {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct CacheMetadata {
    profile_target: PathBuf,
    checksums: [String; CACHE_ARTIFACTS.len()],
}

struct CachedEnvironment {
    directory: PathBuf,
    profile_target: PathBuf,
    closure_paths: Vec<PathBuf>,
}

impl CachedEnvironment {
    fn profile_export_path(&self) -> PathBuf {
        self.directory.join(PROFILE_EXPORT_FILE)
    }

    fn profile_root_path(&self) -> PathBuf {
        self.directory.join(PROFILE_ROOT_FILE)
    }

    fn profile_root_matches(&self) -> bool {
        let profile_root = self.profile_root_path();
        match fs::symlink_metadata(&profile_root) {
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            _ => return false,
        }
        matches!(resolve_profile_target(&profile_root), Ok(resolved) if resolved == self.profile_target)
    }
}

/// Opaque restored moat devshell environment.
#[derive(Debug)]
pub struct UsableEnvironment {
    env_script_path: PathBuf,
}

impl UsableEnvironment {
    fn for_cache_dir(directory: &Path) -> Self {
        Self {
            env_script_path: directory.join(ENV_SCRIPT_FILE),
        }
    }

    /// Returns the environment script path to source.
    #[must_use]
    pub fn env_script_path(&self) -> &Path {
        &self.env_script_path
    }
}

/// External Nix store operations needed to restore and publish the moat devshell cache.
pub trait DevshellStore {
    /// Realizes the missing closure `paths` in the Nix store.
    ///
    /// # Errors
    ///
    /// Returns an error when the realization command cannot be run or fails.
    fn realize_closure_paths(&self, paths: &[&Path]) -> Result<(), Failure>;

    /// Imports the Nix store export at `profile_export`.
    ///
    /// # Errors
    ///
    /// Returns an error when the profile export cannot be opened, or when the
    /// import command cannot be run or fails.
    fn import_profile(&self, profile_export: &Path) -> Result<(), Failure>;

    /// Registers `gc_root` as a GC root pointing to `profile_target`.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing root cannot be cleared, or when the
    /// GC-root registration command cannot be run or fails.
    fn register_gc_root(&self, gc_root: &Path, profile_target: &Path) -> Result<(), Failure>;
}

/// Production [`DevshellStore`] backed by `nix-store`.
#[derive(Debug)]
pub struct NixDevshellStore {
    project_root: PathBuf,
}

impl NixDevshellStore {
    /// Creates a store adapter that runs commands in `project_root`.
    #[must_use]
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        Self {
            project_root: project_root.into(),
        }
    }
}

impl DevshellStore for NixDevshellStore {
    fn realize_closure_paths(&self, paths: &[&Path]) -> Result<(), Failure> {
        let output = Command::new("nix-store")
            .arg("--realise")
            .args(paths)
            .current_dir(&self.project_root)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure("nix-store", error))?;
        if !output.status.success() {
            return Err(Failure::cannot("restore", "moat devshell closure paths")
                .command_failure("nix-store", &output));
        }
        Ok(())
    }

    fn import_profile(&self, profile_export: &Path) -> Result<(), Failure> {
        let input = File::open(profile_export).map_err(|error| {
            Failure::cannot(
                "open cached profile export",
                quote(profile_export.display()),
            )
            .cause(error)
        })?;
        let output = Command::new("nix-store")
            .arg("--import")
            .current_dir(&self.project_root)
            .stdin(Stdio::from(input))
            .output()
            .map_err(|error| spawn_failure("nix-store", error))?;
        if !output.status.success() {
            return Err(Failure::cannot("import", "moat devshell profile")
                .command_failure("nix-store", &output));
        }
        Ok(())
    }

    fn register_gc_root(&self, gc_root: &Path, profile_target: &Path) -> Result<(), Failure> {
        clear_existing_gc_root(gc_root)?;
        let output = Command::new("nix-store")
            .arg("--add-root")
            .arg(gc_root)
            .arg("--realise")
            .arg(profile_target)
            .current_dir(&self.project_root)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| spawn_failure("nix-store", error))?;
        if !output.status.success() {
            return Err(Failure::cannot(
                "register moat devshell GC root",
                quote(gc_root.display()),
            )
            .command_failure("nix-store", &output));
        }
        Ok(())
    }
}

fn restore_cached_environment(
    cached: &CachedEnvironment,
    store: &impl DevshellStore,
) -> Result<(), Failure> {
    let missing_closure_paths: Vec<&Path> = cached
        .closure_paths
        .iter()
        .filter(|path| fs::metadata(path).is_err())
        .map(PathBuf::as_path)
        .collect();
    let closure_missing = !missing_closure_paths.is_empty();
    if closure_missing {
        store.realize_closure_paths(&missing_closure_paths)?;
        let still_missing: Vec<String> = missing_closure_paths
            .iter()
            .filter(|path| fs::metadata(path).is_err())
            .map(|path| quote(path.display()))
            .collect();
        if !still_missing.is_empty() {
            return Err(
                Failure::cannot("restore", "moat devshell closure paths").cause(Detail::new(
                    format!(
                        "'nix-store --realise' did not restore {}",
                        still_missing.join(", ")
                    ),
                )),
            );
        }
    }

    let profile_target = &cached.profile_target;
    let profile_missing = fs::metadata(profile_target).is_err();
    if profile_missing {
        store.import_profile(&cached.profile_export_path())?;
        if fs::metadata(profile_target).is_err() {
            return Err(Failure::cannot(
                "restore moat devshell profile target",
                quote(profile_target.display()),
            )
            .cause(Detail::new(
                "'nix-store --import' did not create the profile target",
            )));
        }
    }

    let profile_root = cached.profile_root_path();
    let profile_root_is_current = cached.profile_root_matches();
    if closure_missing || profile_missing || !profile_root_is_current {
        store.register_gc_root(&profile_root, profile_target)?;
        if !cached.profile_root_matches() {
            return Err(Failure::cannot(
                "verify moat devshell GC root",
                quote(profile_root.display()),
            )
            .cause(Detail::new(format!(
                "registered root does not point to {}",
                quote(profile_target.display())
            ))));
        }
    }
    Ok(())
}

fn clear_existing_gc_root(gc_root: &Path) -> Result<(), Failure> {
    remove_gc_root_entry(gc_root).map_err(|error| {
        Failure::cannot(
            "clear existing moat devshell GC root",
            quote(gc_root.display()),
        )
        .cause(error)
    })
}

fn remove_gc_root_entry(gc_root: &Path) -> io::Result<()> {
    match fs::symlink_metadata(gc_root) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(gc_root),
        Ok(_) => fs::remove_file(gc_root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Writes moat devshell cache metadata in format version 3 layout.
///
/// Omits the moat devshell fingerprint line when `moat_dev_shell_fingerprint` is empty.
///
/// # Errors
///
/// Returns an error when the profile target is not valid UTF-8, when the
/// checksum count does not match the cache artifacts, or when writing `path`
/// fails.
fn write_metadata(
    path: &Path,
    moat_dev_shell_fingerprint: &MoatDevShellFingerprint,
    profile_target: &Path,
    digests: &[String],
) -> Result<(), Failure> {
    let profile_target = profile_target.to_str().ok_or_else(|| {
        Failure::invalid(format!(
            "generated profile target {}",
            quote(profile_target.display())
        ))
        .cause(Detail::new("path is not valid UTF-8"))
    })?;
    if digests.len() != CACHE_ARTIFACTS.len() {
        return Err(
            Failure::invalid("cache artifact checksums").cause(Detail::new(format!(
                "expected {} checksums, found {}",
                CACHE_ARTIFACTS.len(),
                digests.len()
            ))),
        );
    }
    let mut contents = format!("{FORMAT_VERSION_KEY}={CACHE_FORMAT_VERSION}\n");
    if let MoatDevShellFingerprint::Active(moat_dev_shell_fingerprint) = moat_dev_shell_fingerprint
    {
        contents.push_str(MOAT_DEV_SHELL_FINGERPRINT_KEY);
        contents.push('=');
        contents.push_str(moat_dev_shell_fingerprint);
        contents.push('\n');
    }
    contents.push_str(PROFILE_TARGET_KEY);
    contents.push('=');
    contents.push_str(profile_target);
    contents.push('\n');
    for (artifact, digest) in CACHE_ARTIFACTS.iter().zip(digests) {
        contents.push_str(artifact.checksum_key);
        contents.push('=');
        contents.push_str(digest);
        contents.push('\n');
    }
    fs::write(path, contents).map_err(|error| {
        Failure::cannot("write staged cache metadata", quote(path.display())).cause(error)
    })
}

fn parse_closure_paths(closure: &[u8]) -> Option<Vec<PathBuf>> {
    if closure.is_empty() {
        return Some(Vec::new());
    }
    let lines = closure.strip_suffix(b"\n")?;
    if lines.is_empty() {
        return None;
    }
    lines
        .split(|byte| *byte == b'\n')
        .map(|line| {
            if line.first() != Some(&b'/') {
                return None;
            }
            Some(PathBuf::from(OsStr::from_bytes(line)))
        })
        .collect()
}

fn parse_cache_metadata(contents: &str, expected_fingerprint: &str) -> Option<CacheMetadata> {
    let mut format_version: Option<&str> = None;
    let mut moat_dev_shell_fingerprint: Option<&str> = None;
    let mut profile_target: Option<&str> = None;
    let mut checksums: [Option<&str>; CACHE_ARTIFACTS.len()] = [None; CACHE_ARTIFACTS.len()];

    for line in contents.lines() {
        if line.is_empty() {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if value.is_empty() {
            return None;
        }
        match key {
            FORMAT_VERSION_KEY => set_once(&mut format_version, value)?,
            MOAT_DEV_SHELL_FINGERPRINT_KEY => set_once(&mut moat_dev_shell_fingerprint, value)?,
            PROFILE_TARGET_KEY => set_once(&mut profile_target, value)?,
            _ => {
                let index = CACHE_ARTIFACTS
                    .iter()
                    .position(|artifact| artifact.checksum_key == key)?;
                set_once(&mut checksums[index], value)?;
            }
        }
    }

    if format_version? != CACHE_FORMAT_VERSION
        || moat_dev_shell_fingerprint? != expected_fingerprint
    {
        return None;
    }
    let profile_target = PathBuf::from(profile_target?);
    if !profile_target.is_absolute() {
        return None;
    }
    let checksums = checksums
        .into_iter()
        .map(|value| value.map(str::to_owned))
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()?;
    Some(CacheMetadata {
        profile_target,
        checksums,
    })
}

fn set_once<'a>(slot: &mut Option<&'a str>, value: &'a str) -> Option<()> {
    if slot.replace(value).is_some() {
        None
    } else {
        Some(())
    }
}

fn cache_files_intact(cache_dir: &Path, metadata: &CacheMetadata) -> bool {
    CACHE_ARTIFACTS
        .iter()
        .zip(&metadata.checksums)
        .all(|(artifact, expected_sha256)| {
            cache_file_matches(&cache_dir.join(artifact.file), expected_sha256)
        })
}

fn cache_file_matches(path: &Path, expected_sha256: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(entry) if entry.file_type().is_file() => {}
        _ => return false,
    }
    fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == expected_sha256)
}

#[cfg(test)]
mod tests {
    use super::{
        CACHE_ARTIFACTS, CLOSURE_PATHS_FILE, DevshellCache, DevshellStore, ENV_SCRIPT_FILE,
        METADATA_FILE, PROFILE_EXPORT_FILE, PROFILE_ROOT_FILE, StagedCache, remove_gc_root_entry,
        write_metadata,
    };
    use crate::failure::{Detail, Failure, quote};
    use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
    use crate::sha256_hex;
    use crate::test_support::TempDir;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    const FINGERPRINT: &str = "known-moat-devshell-fingerprint";
    const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-profile";
    const CLOSURE_A: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-a";
    const CLOSURE_B: &str = "/nix/store/cccccccccccccccccccccccccccccccc-b";

    fn active(value: &str) -> MoatDevShellFingerprint {
        MoatDevShellFingerprint::active(value.to_owned()).expect("test fingerprint should be valid")
    }

    fn empty() -> MoatDevShellFingerprint {
        MoatDevShellFingerprint::Empty
    }

    fn write_artifact(cache_dir: &Path, file: &str, contents: &[u8]) -> String {
        fs::write(cache_dir.join(file), contents)
            .unwrap_or_else(|error| panic!("artifact {file} should be writable: {error}"));
        sha256_hex(contents)
    }

    fn write_cache_with_closure(
        cache_dir: &Path,
        fingerprint: &str,
        profile_target: &Path,
        closure: &[u8],
    ) {
        let digests = vec![
            write_artifact(cache_dir, ENV_SCRIPT_FILE, b"environment script"),
            write_artifact(cache_dir, CLOSURE_PATHS_FILE, closure),
            write_artifact(cache_dir, PROFILE_EXPORT_FILE, b"profile export"),
        ];
        write_metadata(
            &cache_dir.join(METADATA_FILE),
            &active(fingerprint),
            profile_target,
            &digests,
        )
        .expect("valid cache metadata should be writable");
    }

    fn write_valid_cache(cache_dir: &Path, fingerprint: &str) {
        write_cache_with_closure(
            cache_dir,
            fingerprint,
            Path::new(PROFILE_TARGET),
            format!("{CLOSURE_A}\n{CLOSURE_B}\n").as_bytes(),
        );
    }

    fn read_metadata(cache_dir: &Path) -> String {
        fs::read_to_string(cache_dir.join(METADATA_FILE))
            .expect("cache metadata should be readable")
    }

    fn prepare_staged_cache(
        cache: &DevshellCache,
        env_script: &[u8],
        closure_paths: &[PathBuf],
        profile_export: &[u8],
    ) -> StagedCache {
        let staged = cache.stage().expect("staging should succeed");
        staged
            .create_env_script()
            .expect("staged environment script should be creatable")
            .write_all(env_script)
            .expect("staged environment script should be writable");
        staged
            .write_closure_paths(closure_paths)
            .expect("staged closure paths should be writable");
        staged
            .create_profile_export()
            .expect("staged profile export should be creatable")
            .write_all(profile_export)
            .expect("staged profile export should be writable");
        staged
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CacheFilesSnapshot {
        files: BTreeMap<String, String>,
    }

    impl CacheFilesSnapshot {
        fn capture(cache_dir: &Path) -> Result<Self, Failure> {
            let entries = fs::read_dir(cache_dir).map_err(|error| {
                Failure::cannot(
                    "inspect",
                    format!("cache directory {}", quote(cache_dir.display())),
                )
                .cause(error)
            })?;
            let mut files = BTreeMap::new();
            for entry in entries {
                let entry = entry.map_err(|error| {
                    Failure::cannot(
                        "inspect",
                        format!("cache directory {}", quote(cache_dir.display())),
                    )
                    .cause(error)
                })?;
                let metadata = entry.metadata().map_err(|error| {
                    Failure::cannot(
                        "inspect",
                        format!("cache entry {}", quote(entry.path().display())),
                    )
                    .cause(error)
                })?;
                if metadata.is_file() {
                    let path = entry.path();
                    let contents = fs::read_to_string(&path).map_err(|error| {
                        Failure::cannot("read", format!("cache file {}", quote(path.display())))
                            .cause(error)
                    })?;
                    files.insert(entry.file_name().to_string_lossy().into_owned(), contents);
                }
            }
            Ok(Self { files })
        }
    }

    struct FakeDevshellStore {
        realize_requests: RefCell<Vec<Vec<PathBuf>>>,
        import_requests: RefCell<Vec<PathBuf>>,
        register_requests: RefCell<Vec<(PathBuf, PathBuf)>>,
        register_snapshots: RefCell<Vec<CacheFilesSnapshot>>,
        realize_failure: Option<String>,
        import_failure: Option<String>,
        register_failure: Option<String>,
        create_realized_paths: bool,
        import_creates_path: Option<PathBuf>,
        register_creates_root: bool,
        block_metadata_path: Option<PathBuf>,
    }

    impl FakeDevshellStore {
        fn new() -> Self {
            Self {
                realize_requests: RefCell::new(Vec::new()),
                import_requests: RefCell::new(Vec::new()),
                register_requests: RefCell::new(Vec::new()),
                register_snapshots: RefCell::new(Vec::new()),
                realize_failure: None,
                import_failure: None,
                register_failure: None,
                create_realized_paths: true,
                import_creates_path: None,
                register_creates_root: true,
                block_metadata_path: None,
            }
        }

        fn failing_realize(mut self, message: &str) -> Self {
            self.realize_failure = Some(message.to_owned());
            self
        }

        fn failing_import(mut self, message: &str) -> Self {
            self.import_failure = Some(message.to_owned());
            self
        }

        fn failing_register(mut self, message: &str) -> Self {
            self.register_failure = Some(message.to_owned());
            self
        }

        fn importing(mut self, path: &Path) -> Self {
            self.import_creates_path = Some(path.to_path_buf());
            self
        }

        fn without_realize_effect(mut self) -> Self {
            self.create_realized_paths = false;
            self
        }

        fn without_register_effect(mut self) -> Self {
            self.register_creates_root = false;
            self
        }

        fn blocking_metadata_publication(mut self, metadata_path: &Path) -> Self {
            self.block_metadata_path = Some(metadata_path.to_path_buf());
            self
        }

        fn realize_requests(&self) -> Vec<Vec<PathBuf>> {
            self.realize_requests.borrow().clone()
        }

        fn import_requests(&self) -> Vec<PathBuf> {
            self.import_requests.borrow().clone()
        }

        fn register_requests(&self) -> Vec<(PathBuf, PathBuf)> {
            self.register_requests.borrow().clone()
        }

        fn register_snapshots(&self) -> Vec<CacheFilesSnapshot> {
            self.register_snapshots.borrow().clone()
        }
    }

    impl DevshellStore for FakeDevshellStore {
        fn realize_closure_paths(&self, paths: &[&Path]) -> Result<(), Failure> {
            self.realize_requests
                .borrow_mut()
                .push(paths.iter().map(|path| path.to_path_buf()).collect());
            if let Some(message) = &self.realize_failure {
                return Err(Failure::cannot("realize", "moat devshell closure paths")
                    .cause(Detail::new(message.clone())));
            }
            if self.create_realized_paths {
                for path in paths {
                    fs::create_dir_all(path).map_err(|error| {
                        Failure::cannot("prepare", "realized closure fixture").cause(error)
                    })?;
                }
            }
            Ok(())
        }

        fn import_profile(&self, profile_export: &Path) -> Result<(), Failure> {
            self.import_requests
                .borrow_mut()
                .push(profile_export.to_path_buf());
            if let Some(message) = &self.import_failure {
                return Err(Failure::cannot("import", "moat devshell profile")
                    .cause(Detail::new(message.clone())));
            }
            if let Some(path) = &self.import_creates_path {
                fs::create_dir_all(path).map_err(|error| {
                    Failure::cannot("prepare", "profile target fixture").cause(error)
                })?;
            }
            Ok(())
        }

        fn register_gc_root(&self, gc_root: &Path, profile_target: &Path) -> Result<(), Failure> {
            self.register_requests
                .borrow_mut()
                .push((gc_root.to_path_buf(), profile_target.to_path_buf()));
            if let Some(cache_dir) = gc_root.parent() {
                let snapshot = CacheFilesSnapshot::capture(cache_dir)?;
                self.register_snapshots.borrow_mut().push(snapshot);
            }
            if let Some(message) = &self.register_failure {
                return Err(Failure::cannot(
                    "register",
                    format!("moat devshell GC root {}", quote(gc_root.display())),
                )
                .cause(Detail::new(message.clone())));
            }
            if self.register_creates_root {
                remove_gc_root_entry(gc_root).map_err(|error| {
                    Failure::cannot(
                        "clear",
                        format!("GC root fixture {}", quote(gc_root.display())),
                    )
                    .cause(error)
                })?;
                symlink(profile_target, gc_root)
                    .map_err(|error| Failure::cannot("prepare", "GC root fixture").cause(error))?;
            }
            if let Some(metadata) = &self.block_metadata_path {
                fs::create_dir(metadata).map_err(|error| {
                    Failure::cannot("prepare", "blocking metadata directory fixture").cause(error)
                })?;
            }
            Ok(())
        }
    }

    fn assert_no_store_operations(store: &FakeDevshellStore, context: &str) {
        let realize_requests = store.realize_requests();
        assert!(
            realize_requests.is_empty(),
            "input: {context}; expected: no realize requests; actual: {realize_requests:?}"
        );
        let import_requests = store.import_requests();
        assert!(
            import_requests.is_empty(),
            "input: {context}; expected: no import requests; actual: {import_requests:?}"
        );
        let register_requests = store.register_requests();
        assert!(
            register_requests.is_empty(),
            "input: {context}; expected: no GC-root registration requests; actual: {register_requests:?}"
        );
    }

    struct RestorableCache {
        temp: TempDir,
        profile_target: PathBuf,
        closure_a: PathBuf,
        closure_b: PathBuf,
        cache: DevshellCache,
    }

    impl RestorableCache {
        fn new() -> Self {
            let temp = TempDir::new();
            let store_dir = temp.path.join("store");
            let profile_target = store_dir.join("profile-target");
            let closure_a = store_dir.join("closure-a");
            let closure_b = store_dir.join("closure-b");
            let cache = DevshellCache::new(&temp.path);
            Self {
                temp,
                profile_target,
                closure_a,
                closure_b,
                cache,
            }
        }

        fn cache_dir(&self) -> &Path {
            &self.temp.path
        }

        fn profile_root_path(&self) -> PathBuf {
            self.temp.path.join(PROFILE_ROOT_FILE)
        }

        fn write_cache_with_closure(&self, fingerprint: &str, closure: &[u8]) {
            write_cache_with_closure(&self.temp.path, fingerprint, &self.profile_target, closure);
        }

        fn write_valid_cache(&self, fingerprint: &str) {
            self.write_cache_with_closure(
                fingerprint,
                format!(
                    "{}\n{}\n",
                    self.closure_a.display(),
                    self.closure_b.display()
                )
                .as_bytes(),
            );
        }

        fn create_profile_target(&self) {
            fs::create_dir_all(&self.profile_target)
                .unwrap_or_else(|error| panic!("create profile target fixture: {error}"));
        }

        fn create_closure_paths(&self) {
            fs::create_dir_all(&self.closure_a)
                .unwrap_or_else(|error| panic!("create closure fixture: {error}"));
            fs::create_dir_all(&self.closure_b)
                .unwrap_or_else(|error| panic!("create closure fixture: {error}"));
        }

        fn link_gc_root_to(&self, target: &Path) {
            let gc_root = self.profile_root_path();
            remove_gc_root_entry(&gc_root).unwrap_or_else(|error| {
                panic!("clear GC root fixture {}: {error}", gc_root.display())
            });
            symlink(target, &gc_root).unwrap_or_else(|error| {
                panic!("create GC root fixture {}: {error}", gc_root.display())
            });
        }

        fn create_matching_gc_root(&self) {
            self.link_gc_root_to(&self.profile_target);
        }

        fn make_restorable(&self, fingerprint: &str) {
            self.write_valid_cache(fingerprint);
            self.create_profile_target();
            self.create_closure_paths();
            self.create_matching_gc_root();
        }
    }

    #[test]
    fn write_metadata_matches_format_version_three_bytes() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec![
            "11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8".to_owned(),
            "86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06".to_owned(),
            "4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1".to_owned(),
        ];

        write_metadata(
            &metadata_path,
            &active("known-fingerprint"),
            Path::new("/nix/store/known-profile"),
            &digests,
        )
        .expect("metadata should be written");

        let actual = fs::read_to_string(&metadata_path).expect("metadata should be readable");
        let expected = concat!(
            "format-version=3\n",
            "moat-devshell-fingerprint=known-fingerprint\n",
            "profile-target=/nix/store/known-profile\n",
            "env-script-sha256=11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8\n",
            "closure-paths-sha256=86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06\n",
            "profile-export-sha256=4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1\n",
        );
        assert_eq!(
            actual, expected,
            "metadata must preserve format version 3 byte layout; actual: {actual:?}"
        );
    }

    #[test]
    fn write_metadata_omits_fingerprint_line_when_empty() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec![
            "11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8".to_owned(),
            "86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06".to_owned(),
            "4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1".to_owned(),
        ];

        write_metadata(
            &metadata_path,
            &empty(),
            Path::new("/nix/store/known-profile"),
            &digests,
        )
        .expect("metadata without a fingerprint should be written");

        let actual = fs::read_to_string(&metadata_path).expect("metadata should be readable");
        let expected = concat!(
            "format-version=3\n",
            "profile-target=/nix/store/known-profile\n",
            "env-script-sha256=11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8\n",
            "closure-paths-sha256=86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06\n",
            "profile-export-sha256=4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1\n",
        );
        assert_eq!(
            actual, expected,
            "metadata with no fingerprint must omit the fingerprint line; actual: {actual:?}"
        );
    }

    #[test]
    fn restore_misses_without_consulting_store_when_fingerprint_is_empty() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let store = FakeDevshellStore::new();

        let restored = fixture.cache.restore(&empty(), &store);

        assert!(
            restored.is_none(),
            "input: Empty fingerprint with valid cache present; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "Empty fingerprint restore");
    }

    #[test]
    fn restore_with_matching_fingerprint_succeeds_after_empty_fingerprint_miss() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let store = FakeDevshellStore::new();

        // Workflow: an Empty-fingerprint miss must leave the cache usable for a later matching hit.
        let miss = fixture.cache.restore(&empty(), &store);
        assert!(
            miss.is_none(),
            "input: Empty fingerprint before matching restore; expected: None; actual: {miss:?}"
        );
        assert_no_store_operations(&store, "Empty fingerprint restore before matching hit");

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("the same cache must still restore with the expected active fingerprint");
        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: matching fingerprint {FINGERPRINT} after Empty-fingerprint miss; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(&store, "matching restore after Empty-fingerprint miss");
    }

    #[test]
    fn staged_cache_cleans_up_when_generation_fails() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(&temp.path);

        let result = fail_generation(&cache);

        assert_eq!(
            result.expect_err("generation should fail").to_string(),
            "cannot generate cache: generation failed",
            "generation failure must propagate its structured error"
        );
        let entries: Vec<_> = fs::read_dir(&temp.path)
            .expect("cache directory should be readable")
            .collect();
        assert!(
            entries.is_empty(),
            "generation failure must remove the staging directory; actual: {entries:?}"
        );
    }

    fn fail_generation(cache: &DevshellCache) -> Result<(), Failure> {
        let staged = cache.stage()?;
        staged
            .create_env_script()
            .expect("partial environment script should be creatable")
            .write_all(b"partial")
            .expect("partial artifact should be writable");
        Err(Failure::cannot("generate", "cache").cause(Detail::new("generation failed")))
    }

    #[test]
    fn stage_creates_private_unique_scratch_directory_and_cleans_up_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new();
        let occupied = temp
            .path
            .join(format!(".cache-staging-{}-0", std::process::id()));
        fs::create_dir(&occupied).expect("pre-existing staging path should be creatable");
        let cache = DevshellCache::new(&temp.path);

        let staged = cache
            .stage()
            .expect("staging should retry past a taken name");
        let staging_dir = staged.scratch_dir().to_path_buf();

        assert!(
            staging_dir.starts_with(&temp.path),
            "staging directory must live under the cache directory; actual: {staging_dir:?}"
        );
        assert_ne!(
            staging_dir, occupied,
            "staging must retry with a unique name instead of reusing an existing directory"
        );
        assert_eq!(
            staged.profile_link_path(),
            staging_dir.join(PROFILE_ROOT_FILE),
            "staged profile link must live inside staging"
        );
        let mode = fs::symlink_metadata(&staging_dir)
            .expect("staging metadata should be readable")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "staging directory must be private");

        staged
            .create_env_script()
            .expect("staged environment script should be creatable")
            .write_all(b"staged")
            .expect("staged environment script should be writable");
        staged
            .write_closure_paths(&[PathBuf::from(CLOSURE_A)])
            .expect("staged closure paths should be writable");
        staged
            .create_profile_export()
            .expect("staged profile export should be creatable")
            .write_all(b"export")
            .expect("staged profile export should be writable");
        assert_eq!(
            fs::read_to_string(staging_dir.join(ENV_SCRIPT_FILE))
                .ok()
                .as_deref(),
            Some("staged"),
            "staged environment script must be written inside staging"
        );
        assert_eq!(
            fs::read_to_string(staging_dir.join(CLOSURE_PATHS_FILE))
                .ok()
                .as_deref(),
            Some(format!("{CLOSURE_A}\n").as_str()),
            "staged closure path list must be written inside staging"
        );
        assert_eq!(
            fs::read_to_string(staging_dir.join(PROFILE_EXPORT_FILE))
                .ok()
                .as_deref(),
            Some("export"),
            "staged profile export must be written inside staging"
        );
        drop(staged);

        assert!(
            !staging_dir.exists(),
            "dropping a staged cache must remove its staging directory"
        );
        assert!(
            occupied.is_dir(),
            "dropping a staged cache must leave unrelated directories untouched"
        );
    }

    #[test]
    fn write_metadata_rejects_mismatched_digest_count() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec!["only-one-digest".to_owned()];

        let error = write_metadata(
            &metadata_path,
            &active(FINGERPRINT),
            Path::new(PROFILE_TARGET),
            &digests,
        )
        .expect_err("metadata with the wrong digest count must fail");
        let message = error.to_string();

        assert!(
            message.contains("checksums"),
            "digest count error must mention checksums; actual: {message:?}"
        );
        assert!(
            error.source().is_some(),
            "digest count error must expose its expected and actual counts as the source"
        );
        assert!(
            !metadata_path.exists(),
            "failed metadata write must not create {METADATA_FILE}"
        );
    }

    #[test]
    fn valid_cache_restores_usable_environment_without_store_operations() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("a complete valid cache must restore");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: complete valid cache for {FINGERPRINT}; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(&store, "complete valid cache restore");
    }

    #[test]
    fn missing_closure_paths_are_realized_in_cache_order_and_restored() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_dir_all(&fixture.closure_a).expect("closure a fixture should be removable");
        fs::remove_dir_all(&fixture.closure_b).expect("closure b fixture should be removable");
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("missing closure paths should be realized and restored");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: cache missing closure paths {} and {}; expected: environment script {}; actual: {}",
            fixture.closure_a.display(),
            fixture.closure_b.display(),
            expected.display(),
            actual.display()
        );
        let actual = store.realize_requests();
        let expected = vec![vec![fixture.closure_a.clone(), fixture.closure_b.clone()]];
        assert_eq!(
            actual,
            expected,
            "input: missing closure paths {} and {}; expected: realize requests {expected:?}; actual: {actual:?}",
            fixture.closure_a.display(),
            fixture.closure_b.display()
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: missing closure paths with existing profile target; expected: no import requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target)];
        assert_eq!(
            actual, expected,
            "input: closure-path repair; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
    }

    #[test]
    fn failed_closure_realization_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_dir_all(&fixture.closure_a).expect("closure a fixture should be removable");
        let store = FakeDevshellStore::new().failing_realize("realization failed");

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: failing realization for missing closure path {}; expected: None; actual: {restored:?}",
            fixture.closure_a.display()
        );
        let actual = store.realize_requests();
        let expected = vec![vec![fixture.closure_a.clone()]];
        assert_eq!(
            actual,
            expected,
            "input: missing closure path {}; expected: realize requests {expected:?}; actual: {actual:?}",
            fixture.closure_a.display()
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: failed realization; expected: no import requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        assert!(
            actual.is_empty(),
            "input: failed realization; expected: no GC-root registration requests; actual: {actual:?}"
        );
    }

    #[test]
    fn ineffective_closure_realization_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_dir_all(&fixture.closure_a).expect("closure a fixture should be removable");
        let store = FakeDevshellStore::new().without_realize_effect();

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: realization leaves missing closure path {}; expected: None; actual: {restored:?}",
            fixture.closure_a.display()
        );
        let actual = store.realize_requests();
        let expected = vec![vec![fixture.closure_a.clone()]];
        assert_eq!(
            actual,
            expected,
            "input: missing closure path {}; expected: realize requests {expected:?}; actual: {actual:?}",
            fixture.closure_a.display()
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective realization; expected: no import requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective realization; expected: no GC-root registration requests; actual: {actual:?}"
        );
    }

    #[test]
    fn missing_profile_target_is_imported_and_restored() {
        let fixture = RestorableCache::new();
        fixture.write_valid_cache(FINGERPRINT);
        fixture.create_closure_paths();
        fixture.create_matching_gc_root();
        let store = FakeDevshellStore::new().importing(&fixture.profile_target);

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("missing profile target should be imported and restored");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: missing profile target {}; expected: environment script {}; actual: {}",
            fixture.profile_target.display(),
            expected.display(),
            actual.display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: existing closure paths with missing profile target; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        let expected = vec![fixture.cache_dir().join(PROFILE_EXPORT_FILE)];
        assert_eq!(
            actual,
            expected,
            "input: missing profile target {}; expected: import requests {expected:?}; actual: {actual:?}",
            fixture.profile_target.display()
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target)];
        assert_eq!(
            actual, expected,
            "input: profile-target repair; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
    }

    #[test]
    fn failed_profile_import_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.write_valid_cache(FINGERPRINT);
        fixture.create_closure_paths();
        fixture.create_matching_gc_root();
        let store = FakeDevshellStore::new().failing_import("import failed");

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: failing import for missing profile target {}; expected: None; actual: {restored:?}",
            fixture.profile_target.display()
        );
        let actual = store.import_requests();
        let expected = vec![fixture.cache_dir().join(PROFILE_EXPORT_FILE)];
        assert_eq!(
            actual,
            expected,
            "input: missing profile target {}; expected: import requests {expected:?}; actual: {actual:?}",
            fixture.profile_target.display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: failed profile import; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        assert!(
            actual.is_empty(),
            "input: failed profile import; expected: no GC-root registration requests; actual: {actual:?}"
        );
    }

    #[test]
    fn ineffective_profile_import_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.write_valid_cache(FINGERPRINT);
        fixture.create_closure_paths();
        fixture.create_matching_gc_root();
        let store = FakeDevshellStore::new();

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: import leaves missing profile target {}; expected: None; actual: {restored:?}",
            fixture.profile_target.display()
        );
        let actual = store.import_requests();
        let expected = vec![fixture.cache_dir().join(PROFILE_EXPORT_FILE)];
        assert_eq!(
            actual,
            expected,
            "input: missing profile target {}; expected: import requests {expected:?}; actual: {actual:?}",
            fixture.profile_target.display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective profile import; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective profile import; expected: no GC-root registration requests; actual: {actual:?}"
        );
    }

    #[test]
    fn missing_gc_root_is_registered_and_restored() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_file(fixture.profile_root_path()).expect("GC root fixture should be removable");
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("missing GC root should be registered and restored");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: missing GC root {}; expected: environment script {}; actual: {}",
            fixture.profile_root_path().display(),
            expected.display(),
            actual.display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: existing closure paths with missing GC root; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: existing profile target with missing GC root; expected: no import requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target)];
        assert_eq!(
            actual, expected,
            "input: missing GC root; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
    }

    #[test]
    fn mismatched_gc_root_is_registered_and_restored() {
        let fixture = RestorableCache::new();
        fixture.write_valid_cache(FINGERPRINT);
        fixture.create_profile_target();
        fixture.create_closure_paths();
        fixture.link_gc_root_to(&fixture.closure_a);
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("mismatched GC root should be registered and restored");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: GC root pointing at {} instead of {}; expected: environment script {}; actual: {}",
            fixture.closure_a.display(),
            fixture.profile_target.display(),
            expected.display(),
            actual.display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: existing closure paths with mismatched GC root; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: existing profile target with mismatched GC root; expected: no import requests; actual: {actual:?}"
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target)];
        assert_eq!(
            actual, expected,
            "input: mismatched GC root; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
    }

    #[test]
    fn failed_gc_root_registration_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_file(fixture.profile_root_path()).expect("GC root fixture should be removable");
        let store = FakeDevshellStore::new().failing_register("registration failed");

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: failing GC-root registration for missing root {}; expected: None; actual: {restored:?}",
            fixture.profile_root_path().display()
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target.clone())];
        assert_eq!(
            actual,
            expected,
            "input: missing GC root {}; expected: GC-root registration requests {expected:?}; actual: {actual:?}",
            fixture.profile_root_path().display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: failed GC-root registration; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: failed GC-root registration; expected: no import requests; actual: {actual:?}"
        );
    }

    #[test]
    fn ineffective_gc_root_registration_returns_no_environment() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        fs::remove_file(fixture.profile_root_path()).expect("GC root fixture should be removable");
        let store = FakeDevshellStore::new().without_register_effect();

        let restored = fixture.cache.restore(&active(FINGERPRINT), &store);

        assert!(
            restored.is_none(),
            "input: registration leaves missing GC root {}; expected: None; actual: {restored:?}",
            fixture.profile_root_path().display()
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), fixture.profile_target.clone())];
        assert_eq!(
            actual,
            expected,
            "input: missing GC root {}; expected: GC-root registration requests {expected:?}; actual: {actual:?}",
            fixture.profile_root_path().display()
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective GC-root registration; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: ineffective GC-root registration; expected: no import requests; actual: {actual:?}"
        );
    }

    #[test]
    fn publish_returns_usable_environment_and_records_new_fingerprint() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let store_dir = temp.path.join("store");
        let new_profile = store_dir.join("new-profile");
        let new_closure = store_dir.join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let gc_root_path = temp.path.join(PROFILE_ROOT_FILE);
        let store = FakeDevshellStore::new();

        let usable = cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect("publication should succeed");

        let actual = usable.env_script_path().to_path_buf();
        let expected = temp.path.join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: published cache in {}; expected: environment script {}; actual: {}",
            temp.path.display(),
            expected.display(),
            actual.display()
        );
        let actual = store.register_requests();
        let expected = vec![(gc_root_path, new_profile)];
        assert_eq!(
            actual, expected,
            "input: publish new cache for fingerprint new-fingerprint; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
        let actual = store.realize_requests();
        assert!(
            actual.is_empty(),
            "input: publish new cache; expected: no realize requests; actual: {actual:?}"
        );
        let actual = store.import_requests();
        assert!(
            actual.is_empty(),
            "input: publish new cache; expected: no import requests; actual: {actual:?}"
        );
        let metadata = read_metadata(&temp.path);
        assert!(
            metadata.contains("moat-devshell-fingerprint=new-fingerprint"),
            "input: metadata after publication; expected: fingerprint line for new-fingerprint; actual: {metadata:?}"
        );
    }

    #[test]
    fn publish_registers_gc_root_after_artifacts_and_before_metadata() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let store_dir = temp.path.join("store");
        let new_profile = store_dir.join("new-profile");
        let new_closure = store_dir.join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let store = FakeDevshellStore::new();

        cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect("publication should succeed");

        let actual = store.register_snapshots();
        let expected = vec![CacheFilesSnapshot {
            files: BTreeMap::from([
                (
                    ENV_SCRIPT_FILE.to_owned(),
                    "new environment script".to_owned(),
                ),
                (
                    CLOSURE_PATHS_FILE.to_owned(),
                    format!("{}\n", new_closure.display()),
                ),
                (
                    PROFILE_EXPORT_FILE.to_owned(),
                    "new profile export".to_owned(),
                ),
            ]),
        }];
        assert_eq!(
            actual, expected,
            "input: publish new cache; expected: GC-root registration sees published artifacts and no metadata: {expected:?}; actual: {actual:?}"
        );
    }

    #[test]
    fn publish_removes_consumed_staging_directory() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let store_dir = temp.path.join("store");
        let new_profile = store_dir.join("new-profile");
        let new_closure = store_dir.join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();
        let store = FakeDevshellStore::new();

        cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect("publication should succeed");

        let still_exists = staging_dir.exists();
        assert!(
            !still_exists,
            "input: staged cache at {}; expected: staging directory removed; actual: still exists = {still_exists}",
            staging_dir.display()
        );
    }

    #[test]
    fn published_cache_restores_under_new_fingerprint_and_misses_under_previous() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let store_dir = temp.path.join("store");
        let new_profile = store_dir.join("new-profile");
        let new_closure = store_dir.join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let store = FakeDevshellStore::new();
        cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect("publication should succeed");
        let restore_store = FakeDevshellStore::new();

        let restored = cache
            .restore(&active("new-fingerprint"), &restore_store)
            .expect("published cache should restore under the new fingerprint");
        let actual = restored.env_script_path().to_path_buf();
        let expected = temp.path.join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: published cache restored with new-fingerprint; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(
            &restore_store,
            "published cache restore under new fingerprint",
        );

        let previous = cache.restore(&active(FINGERPRINT), &restore_store);
        assert!(
            previous.is_none(),
            "input: previous fingerprint {FINGERPRINT} against cache published under new-fingerprint; expected: None; actual: {previous:?}"
        );
        assert_no_store_operations(
            &restore_store,
            "previous fingerprint restore after publication",
        );
    }

    #[test]
    fn failed_gc_root_registration_preserves_previous_cache() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let before = CacheFilesSnapshot::capture(fixture.cache_dir())
            .expect("previous cache snapshot should be capturable");
        let old_profile_root = fs::read_link(fixture.profile_root_path())
            .expect("previous profile GC root should be readable");
        let new_profile = fixture.temp.path.join("store").join("new-profile");
        let new_closure = fixture.temp.path.join("store").join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &fixture.cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();
        let store = FakeDevshellStore::new().failing_register("gc root registration failed");
        let gc_root = fixture.profile_root_path();

        let error = fixture
            .cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect_err("a failing GC-root registration must abort publication");

        let actual_error = error.to_string();
        let expected_error = format!(
            "cannot register moat devshell GC root {}: gc root registration failed",
            quote(gc_root.display())
        );
        assert_eq!(
            actual_error, expected_error,
            "input: publish under new-fingerprint with failing GC-root registration; expected: {expected_error:?}; actual: {actual_error:?}"
        );
        let actual = store.register_requests();
        let expected = vec![(gc_root.clone(), new_profile)];
        assert_eq!(
            actual, expected,
            "input: publish under new-fingerprint; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
        let after = CacheFilesSnapshot::capture(fixture.cache_dir())
            .expect("cache snapshot after failed publication should be capturable");
        assert_eq!(
            after, before,
            "input: failed GC-root registration during publication; expected: previous cache files restored exactly"
        );
        assert_eq!(
            fs::read_link(&gc_root).expect("profile GC root should remain readable"),
            old_profile_root,
            "input: failed GC-root registration during publication; expected: previous profile GC root restored"
        );
        let restore_store = FakeDevshellStore::new();
        let old_restore = fixture
            .cache
            .restore(&active(FINGERPRINT), &restore_store)
            .expect("previous cache must remain usable after a failed publication");
        let actual_script = old_restore.env_script_path().to_path_buf();
        let expected_script = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual_script,
            expected_script,
            "input: previous cache restore after failed publication; expected: environment script {}; actual: {}",
            expected_script.display(),
            actual_script.display()
        );
        assert_no_store_operations(
            &restore_store,
            "previous cache restore after failed publication",
        );
        let new_restore = fixture
            .cache
            .restore(&active("new-fingerprint"), &restore_store);
        assert!(
            new_restore.is_none(),
            "input: restore under failed new-fingerprint; expected: None; actual: {new_restore:?}"
        );
        assert!(
            !staging_dir.exists(),
            "input: failed GC-root registration with staging {}; expected: staging directory removed; actual: still exists",
            staging_dir.display()
        );
    }

    #[test]
    fn publish_rejects_directory_destination_before_modifying_previous_cache_entries() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let metadata_before =
            fs::read(temp.path.join(METADATA_FILE)).expect("metadata fixture should be readable");
        fs::remove_file(temp.path.join(ENV_SCRIPT_FILE))
            .expect("old environment script should be removable");
        fs::create_dir(temp.path.join(ENV_SCRIPT_FILE))
            .expect("blocking directory should be creatable");
        let cache = DevshellCache::new(&temp.path);
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            &[PathBuf::from(CLOSURE_A)],
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();
        let store = FakeDevshellStore::new();

        let error = cache
            .publish(
                staged,
                &active("new-fingerprint"),
                Path::new(PROFILE_TARGET),
                &store,
            )
            .expect_err("publication must fail when a destination is a directory");
        let message = error.to_string();

        assert!(
            message.contains("publish") && message.contains(ENV_SCRIPT_FILE),
            "input: blocking artifact {} during publish under new-fingerprint; expected: failure names publish and {}; actual: {message:?}",
            temp.path.join(ENV_SCRIPT_FILE).display(),
            ENV_SCRIPT_FILE
        );
        assert!(
            store.register_requests().is_empty(),
            "input: blocked destination; expected: no GC-root registration requests; actual: {:?}",
            store.register_requests()
        );
        assert_eq!(
            fs::read(temp.path.join(METADATA_FILE)).expect("metadata should remain readable"),
            metadata_before,
            "input: blocked destination; expected: previous metadata left untouched"
        );
        let actual = fs::read_to_string(temp.path.join(CLOSURE_PATHS_FILE)).ok();
        let expected = Some(format!("{CLOSURE_A}\n{CLOSURE_B}\n"));
        assert_eq!(
            actual, expected,
            "input: blocked destination; expected: later previous artifacts remain {expected:?}; actual: {actual:?}"
        );
        assert!(
            !staging_dir.exists(),
            "input: failed destination check with staging {}; expected: staging directory removed; actual: still exists",
            staging_dir.display()
        );
    }

    #[test]
    fn failed_metadata_publication_preserves_previous_cache() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let before = CacheFilesSnapshot::capture(fixture.cache_dir())
            .expect("previous cache snapshot should be capturable");
        let old_profile_root = fs::read_link(fixture.profile_root_path())
            .expect("previous profile GC root should be readable");
        let new_profile = fixture.temp.path.join("store").join("new-profile");
        let new_closure = fixture.temp.path.join("store").join("new-closure");
        fs::create_dir_all(&new_profile).expect("new profile fixture should be creatable");
        fs::create_dir_all(&new_closure).expect("new closure fixture should be creatable");
        let staged = prepare_staged_cache(
            &fixture.cache,
            b"new environment script",
            std::slice::from_ref(&new_closure),
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();
        let metadata_path = fixture.cache_dir().join(METADATA_FILE);
        let store = FakeDevshellStore::new().blocking_metadata_publication(&metadata_path);

        let error = fixture
            .cache
            .publish(staged, &active("new-fingerprint"), &new_profile, &store)
            .expect_err("blocked metadata publication must fail");
        let message = error.to_string();

        assert!(
            message.contains("publish") && message.contains(METADATA_FILE),
            "input: blocked metadata path {} during publish under new-fingerprint; expected: failure names publish and {}; actual: {message:?}",
            metadata_path.display(),
            METADATA_FILE
        );
        let actual = store.register_requests();
        let expected = vec![(fixture.profile_root_path(), new_profile)];
        assert_eq!(
            actual, expected,
            "input: blocked metadata publication; expected: GC-root registration requests {expected:?}; actual: {actual:?}"
        );
        let after = CacheFilesSnapshot::capture(fixture.cache_dir())
            .expect("cache snapshot after failed publication should be capturable");
        assert_eq!(
            after, before,
            "input: failed metadata publication; expected: previous cache files restored exactly"
        );
        assert_eq!(
            fs::read_link(fixture.profile_root_path())
                .expect("profile GC root should remain readable"),
            old_profile_root,
            "input: failed metadata publication; expected: previous profile GC root restored"
        );
        let restore_store = FakeDevshellStore::new();
        let old_restore = fixture
            .cache
            .restore(&active(FINGERPRINT), &restore_store)
            .expect("previous cache must remain usable after a failed metadata publication");
        let actual_script = old_restore.env_script_path().to_path_buf();
        let expected_script = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual_script,
            expected_script,
            "input: previous cache restore after failed metadata publication; expected: environment script {}; actual: {}",
            expected_script.display(),
            actual_script.display()
        );
        assert_no_store_operations(
            &restore_store,
            "previous cache restore after failed metadata publication",
        );
        let new_restore = fixture
            .cache
            .restore(&active("new-fingerprint"), &restore_store);
        assert!(
            new_restore.is_none(),
            "input: restore under failed new-fingerprint; expected: None; actual: {new_restore:?}"
        );
        assert!(
            !staging_dir.exists(),
            "input: failed metadata publication with staging {}; expected: staging directory removed; actual: still exists",
            staging_dir.display()
        );
    }

    #[test]
    fn metadata_round_trips_through_restore_and_returns_usable_environment() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("valid cache should return a usable environment");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: metadata round-trip for {FINGERPRINT}; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(&store, "metadata round-trip restore");
    }

    #[test]
    fn restore_accepts_reordered_metadata_lines() {
        let fixture = RestorableCache::new();
        fixture.make_restorable(FINGERPRINT);
        let metadata = read_metadata(fixture.cache_dir());
        let mut reordered = String::new();
        for line in metadata.lines().rev() {
            reordered.push_str(line);
            reordered.push('\n');
        }
        fs::write(fixture.cache_dir().join(METADATA_FILE), reordered)
            .expect("reordered metadata should be writable");
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("metadata lines in another order should still restore");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: reordered metadata for {FINGERPRINT}; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(&store, "reordered metadata restore");
    }

    #[test]
    fn restore_accepts_empty_closure_path_list() {
        let fixture = RestorableCache::new();
        fixture.write_cache_with_closure(FINGERPRINT, b"");
        fixture.create_profile_target();
        fixture.create_matching_gc_root();
        let store = FakeDevshellStore::new();

        let usable = fixture
            .cache
            .restore(&active(FINGERPRINT), &store)
            .expect("empty closure path list should restore");

        let actual = usable.env_script_path().to_path_buf();
        let expected = fixture.cache_dir().join(ENV_SCRIPT_FILE);
        assert_eq!(
            actual,
            expected,
            "input: empty closure path list for {FINGERPRINT}; expected: environment script {}; actual: {}",
            expected.display(),
            actual.display()
        );
        assert_no_store_operations(&store, "empty closure restore");
    }

    #[test]
    fn restore_rejects_invalid_closure_path_lists() {
        for (label, closure) in [
            (
                "relative path",
                b"/nix/store/good\nrelative/path\n".as_slice(),
            ),
            ("missing trailing newline", b"/nix/store/good".as_slice()),
            ("blank line", b"/nix/store/good\n\n".as_slice()),
            ("only newline", b"\n".as_slice()),
            (
                "empty path line",
                b"/nix/store/good\n\n/nix/store/other\n".as_slice(),
            ),
        ] {
            let temp = TempDir::new();
            write_cache_with_closure(&temp.path, FINGERPRINT, Path::new(PROFILE_TARGET), closure);
            let cache = DevshellCache::new(&temp.path);
            let store = FakeDevshellStore::new();

            let restored = cache.restore(&active(FINGERPRINT), &store);
            assert!(
                restored.is_none(),
                "input: {label} in closure path list {closure:?}; expected: None; actual: {restored:?}"
            );
            assert_no_store_operations(&store, label);
        }
    }

    #[test]
    fn restore_misses_when_metadata_is_absent() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: cache directory {} without metadata; expected: None; actual: {restored:?}",
            temp.path.display()
        );
        assert_no_store_operations(&store, "absent metadata");
    }

    #[test]
    fn restore_misses_when_cache_directory_is_missing() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(temp.path.join("missing"));
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: missing cache directory {}; expected: None; actual: {restored:?}",
            temp.path.join("missing").display()
        );
        assert_no_store_operations(&store, "missing cache directory");
    }

    #[test]
    fn restore_misses_when_metadata_is_empty() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "").expect("empty metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: empty metadata for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "empty metadata");
    }

    #[test]
    fn restore_misses_when_metadata_line_has_no_separator() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "garbage\n")
            .expect("metadata without separator should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: metadata line without separator for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "metadata without separator");
    }

    #[test]
    fn restore_misses_when_metadata_has_duplicate_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(
            temp.path.join(METADATA_FILE),
            "format-version=3\nformat-version=3\n",
        )
        .expect("duplicate-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: duplicate format-version key in metadata for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "duplicate metadata key");
    }

    #[test]
    fn restore_misses_when_metadata_value_is_empty() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "format-version=\n")
            .expect("empty-value metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: empty metadata value for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "empty metadata value");
    }

    #[test]
    fn restore_misses_when_metadata_has_unknown_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "unknown=value\n")
            .expect("unknown-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: unknown metadata key for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "unknown metadata key");
    }

    #[test]
    fn restore_misses_when_metadata_is_missing_a_checksum() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let valid = read_metadata(&temp.path);
        let mut missing_checksum = String::new();
        for line in valid
            .lines()
            .filter(|line| !line.starts_with("profile-export-sha256="))
        {
            missing_checksum.push_str(line);
            missing_checksum.push('\n');
        }
        fs::write(temp.path.join(METADATA_FILE), missing_checksum)
            .expect("metadata missing a checksum should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: metadata missing profile-export-sha256 checksum for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "metadata missing checksum");
    }

    #[test]
    fn restore_misses_when_metadata_profile_target_is_relative() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let relative_target = read_metadata(&temp.path).replace(
            &format!("profile-target={PROFILE_TARGET}"),
            "profile-target=relative/profile",
        );
        fs::write(temp.path.join(METADATA_FILE), relative_target)
            .expect("metadata with relative profile target should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: relative profile target for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "relative profile target");
    }

    #[test]
    fn restore_misses_when_metadata_is_not_utf8() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), [0xff])
            .expect("non-UTF-8 metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: non-UTF-8 metadata for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "non-UTF-8 metadata");
    }

    #[test]
    fn restore_misses_when_metadata_is_unreadable() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(METADATA_FILE)).expect("cache metadata should be removable");
        fs::create_dir(temp.path.join(METADATA_FILE))
            .expect("directory at metadata path should be creatable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: directory at metadata path for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "unreadable metadata");
    }

    #[test]
    fn restore_misses_when_format_version_is_unsupported() {
        for version in ["1", "2", "999"] {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            let metadata = read_metadata(&temp.path)
                .replace("format-version=3", &format!("format-version={version}"));
            fs::write(temp.path.join(METADATA_FILE), metadata)
                .expect("unsupported version metadata should be writable");
            let cache = DevshellCache::new(&temp.path);
            let store = FakeDevshellStore::new();

            let restored = cache.restore(&active(FINGERPRINT), &store);
            assert!(
                restored.is_none(),
                "input: format version {version} for {FINGERPRINT}; expected: None; actual: {restored:?}"
            );
            assert_no_store_operations(&store, &format!("unsupported format version {version}"));
        }
    }

    #[test]
    fn restore_misses_when_metadata_uses_old_fingerprint_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let metadata = read_metadata(&temp.path)
            .replace("moat-devshell-fingerprint=", "watch-files-fingerprint=");
        fs::write(temp.path.join(METADATA_FILE), metadata)
            .expect("old-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: old watch-files-fingerprint metadata key for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "old fingerprint key");
    }

    #[test]
    fn restore_misses_when_moat_dev_shell_fingerprint_differs() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active("different-fingerprint"), &store);
        assert!(
            restored.is_none(),
            "input: expected fingerprint different-fingerprint, cached {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "fingerprint mismatch");
    }

    #[test]
    fn restore_misses_when_artifact_checksum_is_broken() {
        for artifact in CACHE_ARTIFACTS {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            fs::write(temp.path.join(artifact.file), b"tampered").unwrap_or_else(|error| {
                panic!("{}: artifact should be writable: {error}", artifact.file)
            });
            let cache = DevshellCache::new(&temp.path);
            let store = FakeDevshellStore::new();

            let restored = cache.restore(&active(FINGERPRINT), &store);
            assert!(
                restored.is_none(),
                "input: tampered artifact {} checksum for {FINGERPRINT}; expected: None; actual: {restored:?}",
                artifact.file
            );
            assert_no_store_operations(&store, &format!("tampered {}", artifact.file));
        }
    }

    #[test]
    fn restore_misses_when_artifact_is_missing() {
        for artifact in CACHE_ARTIFACTS {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            fs::remove_file(temp.path.join(artifact.file)).unwrap_or_else(|error| {
                panic!("{}: artifact should be removable: {error}", artifact.file)
            });
            let cache = DevshellCache::new(&temp.path);
            let store = FakeDevshellStore::new();

            let restored = cache.restore(&active(FINGERPRINT), &store);
            assert!(
                restored.is_none(),
                "input: missing artifact {} for {FINGERPRINT}; expected: None; actual: {restored:?}",
                artifact.file
            );
            assert_no_store_operations(&store, &format!("missing {}", artifact.file));
        }
    }

    #[test]
    fn restore_misses_when_artifact_is_a_symlink() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(ENV_SCRIPT_FILE)).expect("env script should be removable");
        let target = temp.path.join("target");
        fs::write(&target, b"environment script").expect("symlink target should be writable");
        symlink(&target, temp.path.join(ENV_SCRIPT_FILE))
            .expect("artifact symlink should be creatable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: symlink at artifact {ENV_SCRIPT_FILE} for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "artifact symlink");
    }

    #[test]
    fn restore_misses_when_artifact_is_a_directory() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(CLOSURE_PATHS_FILE))
            .expect("closure paths file should be removable");
        fs::create_dir(temp.path.join(CLOSURE_PATHS_FILE))
            .expect("directory at artifact path should be creatable");
        let cache = DevshellCache::new(&temp.path);
        let store = FakeDevshellStore::new();

        let restored = cache.restore(&active(FINGERPRINT), &store);
        assert!(
            restored.is_none(),
            "input: directory at artifact {CLOSURE_PATHS_FILE} for {FINGERPRINT}; expected: None; actual: {restored:?}"
        );
        assert_no_store_operations(&store, "artifact directory");
    }
}
