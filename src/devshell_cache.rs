//! Project-scoped moat devshell cache format, lookup, integrity validation, staging, and publication.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::failure::{Detail, Failure, quote};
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

    /// Looks up a usable cached environment for the expected moat devshell fingerprint.
    ///
    /// Returns `None` immediately when `moat_dev_shell_fingerprint` is `None`, or
    /// when cache metadata or artifacts are absent, malformed, incompatible,
    /// unreadable, of the wrong file type, or fail checksum or closure-path
    /// validation.
    #[must_use]
    pub fn lookup(&self, moat_dev_shell_fingerprint: Option<&str>) -> Option<CachedEnvironment> {
        let expected_fingerprint = moat_dev_shell_fingerprint?;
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

    /// Returns the published environment script path.
    #[must_use]
    pub fn env_script_path(&self) -> PathBuf {
        self.directory.join(ENV_SCRIPT_FILE)
    }

    /// Creates a private staging directory for generating a new cache.
    ///
    /// # Errors
    ///
    /// Returns an error when the staging directory cannot be created or secured.
    pub fn stage(&self) -> Result<StagedCache, Failure> {
        StagedCache::create(&self.directory)
    }

    /// Publishes a staged cache into this cache directory.
    ///
    /// Writes staged metadata with artifact checksums, invalidates existing
    /// metadata, publishes artifacts derived from the artifact table, invokes
    /// `register_gc_root` with the profile GC root path and `profile_target`,
    /// and publishes metadata last.
    ///
    /// # Errors
    ///
    /// Returns an error when hashing or writing staged metadata, invalidating
    /// metadata, publishing an artifact or metadata, or the GC-root registration
    /// callback fails.
    pub fn publish(
        &self,
        staged: StagedCache,
        moat_dev_shell_fingerprint: Option<&str>,
        profile_target: &Path,
        register_gc_root: impl FnOnce(&Path, &Path) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        staged.write_metadata(moat_dev_shell_fingerprint, profile_target)?;
        let metadata = self.directory.join(METADATA_FILE);
        match fs::remove_file(&metadata) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Failure::cannot(
                    "invalidate cache metadata",
                    quote(metadata.display()),
                )
                .cause(error));
            }
        }

        for artifact in &CACHE_ARTIFACTS {
            publish_file(&staged.directory, &self.directory, artifact.file)?;
        }
        register_gc_root(&self.directory.join(PROFILE_ROOT_FILE), profile_target)?;
        let result = publish_file(&staged.directory, &self.directory, METADATA_FILE);
        drop(staged);
        result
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
        moat_dev_shell_fingerprint: Option<&str>,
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

/// Cached moat devshell environment returned by a successful lookup.
#[derive(Debug)]
pub struct CachedEnvironment {
    directory: PathBuf,
    profile_target: PathBuf,
    closure_paths: Vec<PathBuf>,
}

impl CachedEnvironment {
    /// Returns the cached environment script path.
    #[must_use]
    pub fn env_script_path(&self) -> PathBuf {
        self.directory.join(ENV_SCRIPT_FILE)
    }

    /// Returns the cached profile export path.
    #[must_use]
    pub fn profile_export_path(&self) -> PathBuf {
        self.directory.join(PROFILE_EXPORT_FILE)
    }

    /// Returns the cached profile GC root path.
    #[must_use]
    pub fn profile_root_path(&self) -> PathBuf {
        self.directory.join(PROFILE_ROOT_FILE)
    }

    /// Returns whether the cached profile GC root resolves to the cached profile
    /// target.
    #[must_use]
    pub fn profile_root_matches(&self) -> bool {
        let profile_root = self.profile_root_path();
        match fs::symlink_metadata(&profile_root) {
            Ok(metadata) if metadata.file_type().is_symlink() => {}
            _ => return false,
        }
        matches!(resolve_profile_target(&profile_root), Ok(resolved) if resolved == self.profile_target)
    }

    /// Returns the cached profile target path.
    #[must_use]
    pub fn profile_target(&self) -> &Path {
        &self.profile_target
    }

    /// Returns the cached closure store paths in file order.
    #[must_use]
    pub fn closure_paths(&self) -> &[PathBuf] {
        &self.closure_paths
    }
}

/// Writes moat devshell cache metadata in format version 3 layout.
///
/// Omits the moat devshell fingerprint line when `moat_dev_shell_fingerprint` is `None`.
///
/// # Errors
///
/// Returns an error when the profile target is not valid UTF-8, when the
/// checksum count does not match the cache artifacts, or when writing `path`
/// fails.
fn write_metadata(
    path: &Path,
    moat_dev_shell_fingerprint: Option<&str>,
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
    if let Some(moat_dev_shell_fingerprint) = moat_dev_shell_fingerprint {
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
    use std::error::Error;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CACHE_ARTIFACTS, CLOSURE_PATHS_FILE, DevshellCache, ENV_SCRIPT_FILE, METADATA_FILE,
        PROFILE_EXPORT_FILE, PROFILE_ROOT_FILE, StagedCache, write_metadata,
    };
    use crate::failure::{Detail, Failure, quote};
    use crate::sha256_hex;

    const FINGERPRINT: &str = "known-moat-devshell-fingerprint";
    const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-profile";
    const CLOSURE_A: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-a";
    const CLOSURE_B: &str = "/nix/store/cccccccccccccccccccccccccccccccc-b";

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
                    "nix-moat-devshell-cache-test-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!("failed to create temp cache directory under {base:?}: {error}");
                    }
                }
            }
            panic!("failed to create unique temp cache directory under {base:?}");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_artifact(cache_dir: &Path, file: &str, contents: &[u8]) -> String {
        fs::write(cache_dir.join(file), contents)
            .unwrap_or_else(|error| panic!("artifact {file} should be writable: {error}"));
        sha256_hex(contents)
    }

    fn write_cache_with_closure(cache_dir: &Path, fingerprint: &str, closure: &[u8]) {
        let digests = vec![
            write_artifact(cache_dir, ENV_SCRIPT_FILE, b"environment script"),
            write_artifact(cache_dir, CLOSURE_PATHS_FILE, closure),
            write_artifact(cache_dir, PROFILE_EXPORT_FILE, b"profile export"),
        ];
        write_metadata(
            &cache_dir.join(METADATA_FILE),
            Some(fingerprint),
            Path::new(PROFILE_TARGET),
            &digests,
        )
        .expect("valid cache metadata should be writable");
    }

    fn write_valid_cache(cache_dir: &Path, fingerprint: &str) {
        write_cache_with_closure(
            cache_dir,
            fingerprint,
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
            Some("known-fingerprint"),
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
    fn write_metadata_omits_fingerprint_line_when_none() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec![
            "11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8".to_owned(),
            "86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06".to_owned(),
            "4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1".to_owned(),
        ];

        write_metadata(
            &metadata_path,
            None,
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
    fn lookup_misses_without_comparing_metadata_when_fingerprint_is_none() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(&temp.path);
        write_valid_cache(&temp.path, FINGERPRINT);

        assert!(
            cache.lookup(None).is_none(),
            "a None fingerprint must always miss even when valid cache metadata exists"
        );
        assert!(
            cache.lookup(Some(FINGERPRINT)).is_some(),
            "the same cache must still be usable with the expected Some fingerprint"
        );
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
            Some(FINGERPRINT),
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
    fn publish_replaces_artifacts_and_invokes_gc_root_callback_before_metadata() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let new_profile = "/nix/store/dddddddddddddddddddddddddddddddd-new-profile";
        let new_closure = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-new";
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            &[PathBuf::from(new_closure)],
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();
        let metadata_path = temp.path.join(METADATA_FILE);
        let gc_root_path = temp.path.join("profile");
        let mut callback_calls = 0;
        let mut metadata_absent_during_callback = false;
        let mut artifacts_published_during_callback = false;

        cache
            .publish(
                staged,
                Some("new-fingerprint"),
                Path::new(new_profile),
                |gc_root, profile_target| {
                    callback_calls += 1;
                    metadata_absent_during_callback = !metadata_path.exists();
                    artifacts_published_during_callback =
                        fs::read_to_string(temp.path.join(ENV_SCRIPT_FILE))
                            .ok()
                            .as_deref()
                            == Some("new environment script")
                            && fs::read_to_string(temp.path.join(CLOSURE_PATHS_FILE))
                                .ok()
                                .as_deref()
                                == Some(format!("{new_closure}\n").as_str())
                            && fs::read_to_string(temp.path.join(PROFILE_EXPORT_FILE))
                                .ok()
                                .as_deref()
                                == Some("new profile export");
                    if gc_root != gc_root_path || profile_target != Path::new(new_profile) {
                        return Err(Failure::cannot(
                            "register",
                            format!("GC root {}", quote(gc_root.display())),
                        )
                        .cause(Detail::new(format!(
                            "callback received unexpected GC root {} or profile target {}",
                            quote(gc_root_path.display()),
                            quote(new_profile)
                        ))));
                    }
                    Ok(())
                },
            )
            .expect("publication should succeed");

        assert_eq!(
            callback_calls, 1,
            "publication must invoke GC-root registration once"
        );
        assert!(
            metadata_absent_during_callback,
            "metadata must be invalidated before GC-root registration"
        );
        assert!(
            artifacts_published_during_callback,
            "all artifacts must be published before GC-root registration"
        );
        assert!(
            !staging_dir.exists(),
            "publication must remove the consumed staging directory"
        );
        let cached = cache
            .lookup(Some("new-fingerprint"))
            .expect("published cache should validate under the new fingerprint");
        assert_eq!(
            cached.profile_target(),
            Path::new(new_profile),
            "published metadata must point at the new profile target"
        );
        assert_eq!(
            cached.closure_paths(),
            &[PathBuf::from(new_closure)],
            "published cache must expose the new closure paths"
        );
        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "published cache must no longer validate under the previous fingerprint"
        );
    }

    #[test]
    fn failed_gc_root_callback_aborts_publication_without_valid_metadata() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);
        let staged = prepare_staged_cache(
            &cache,
            b"new environment script",
            &[PathBuf::from(CLOSURE_A)],
            b"new profile export",
        );
        let staging_dir = staged.scratch_dir().to_path_buf();

        let error = cache
            .publish(
                staged,
                Some("new-fingerprint"),
                Path::new(PROFILE_TARGET),
                |_, _| {
                    Err(Failure::cannot("register", "moat devshell GC root")
                        .cause(Detail::new("gc root registration failed")))
                },
            )
            .expect_err("a failing GC-root callback must abort publication");

        assert_eq!(
            error.to_string(),
            "cannot register moat devshell GC root: gc root registration failed",
            "publication must propagate the callback error"
        );
        assert!(
            !temp.path.join(METADATA_FILE).exists(),
            "failed publication must leave no cache metadata"
        );
        assert!(
            cache.lookup(Some("new-fingerprint")).is_none()
                && cache.lookup(Some(FINGERPRINT)).is_none(),
            "failed publication must invalidate both old and new cache metadata"
        );
        assert!(
            !staging_dir.exists(),
            "failed publication must discard the consumed staging directory"
        );
    }

    #[test]
    fn publication_invalidates_old_metadata_before_replacing_artifacts() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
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

        let error = cache
            .publish(
                staged,
                Some("new-fingerprint"),
                Path::new(PROFILE_TARGET),
                |_, _| Ok(()),
            )
            .expect_err("publication must fail when an artifact cannot be replaced");
        let message = error.to_string();

        assert!(
            message.contains("publish") && message.contains(ENV_SCRIPT_FILE),
            "publication failure must identify the failed artifact; actual: {message:?}"
        );
        assert!(
            !temp.path.join(METADATA_FILE).exists(),
            "metadata must be invalidated before artifact replacement begins"
        );
        assert_eq!(
            fs::read_to_string(temp.path.join(CLOSURE_PATHS_FILE))
                .ok()
                .as_deref(),
            Some(format!("{CLOSURE_A}\n{CLOSURE_B}\n").as_str()),
            "artifacts after the failing first artifact must remain untouched"
        );
    }

    #[test]
    fn metadata_round_trips_through_lookup_and_returns_cached_environment() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);

        let cached = cache
            .lookup(Some(FINGERPRINT))
            .expect("valid cache should return the cached environment");

        assert_eq!(
            cached.profile_target(),
            Path::new(PROFILE_TARGET),
            "lookup must return the cached profile target"
        );
        assert_eq!(
            cached.closure_paths(),
            &[PathBuf::from(CLOSURE_A), PathBuf::from(CLOSURE_B)],
            "lookup must return parsed closure paths in file order"
        );
    }

    #[test]
    fn lookup_accepts_reordered_metadata_lines() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let metadata = read_metadata(&temp.path);
        let mut reordered = String::new();
        for line in metadata.lines().rev() {
            reordered.push_str(line);
            reordered.push('\n');
        }
        fs::write(temp.path.join(METADATA_FILE), reordered)
            .expect("reordered metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        let cached = cache
            .lookup(Some(FINGERPRINT))
            .expect("metadata lines in another order should still hit");

        assert_eq!(
            cached.profile_target(),
            Path::new(PROFILE_TARGET),
            "reordered metadata must preserve the profile target"
        );
    }

    #[test]
    fn lookup_accepts_empty_closure_path_list() {
        let temp = TempDir::new();
        write_cache_with_closure(&temp.path, FINGERPRINT, b"");
        let cache = DevshellCache::new(&temp.path);

        let cached = cache
            .lookup(Some(FINGERPRINT))
            .expect("empty closure path list should be a valid cache hit");

        assert!(
            cached.closure_paths().is_empty(),
            "empty closure path list must parse to no closure paths; actual: {:?}",
            cached.closure_paths()
        );
    }

    #[test]
    fn lookup_rejects_invalid_closure_path_lists() {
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
            write_cache_with_closure(&temp.path, FINGERPRINT, closure);
            let cache = DevshellCache::new(&temp.path);

            assert!(
                cache.lookup(Some(FINGERPRINT)).is_none(),
                "{label} in closure path list must be a cache miss; closure: {closure:?}"
            );
        }
    }

    #[test]
    fn lookup_misses_when_metadata_is_absent() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "absent cache metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_cache_directory_is_missing() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(temp.path.join("missing"));

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "missing cache directory must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_is_empty() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "").expect("empty metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "empty metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_line_has_no_separator() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "garbage\n")
            .expect("metadata without separator should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata line without separator must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_has_duplicate_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(
            temp.path.join(METADATA_FILE),
            "format-version=3\nformat-version=3\n",
        )
        .expect("duplicate-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata with a duplicate key must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_value_is_empty() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "format-version=\n")
            .expect("empty-value metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata with an empty value must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_has_unknown_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), "unknown=value\n")
            .expect("unknown-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata with an unknown key must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_is_missing_a_checksum() {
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

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata missing a checksum must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_profile_target_is_relative() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let relative_target = read_metadata(&temp.path).replace(
            &format!("profile-target={PROFILE_TARGET}"),
            "profile-target=relative/profile",
        );
        fs::write(temp.path.join(METADATA_FILE), relative_target)
            .expect("metadata with relative profile target should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata with a relative profile target must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_is_not_utf8() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(temp.path.join(METADATA_FILE), [0xff])
            .expect("non-UTF-8 metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "non-UTF-8 metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_is_unreadable() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(METADATA_FILE)).expect("cache metadata should be removable");
        fs::create_dir(temp.path.join(METADATA_FILE))
            .expect("directory at metadata path should be creatable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "unreadable metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_format_version_is_unsupported() {
        for version in ["1", "2", "999"] {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            let metadata = read_metadata(&temp.path)
                .replace("format-version=3", &format!("format-version={version}"));
            fs::write(temp.path.join(METADATA_FILE), metadata)
                .expect("unsupported version metadata should be writable");
            let cache = DevshellCache::new(&temp.path);

            assert!(
                cache.lookup(Some(FINGERPRINT)).is_none(),
                "unsupported cache format version {version} must be a cache miss"
            );
        }
    }

    #[test]
    fn lookup_misses_when_metadata_uses_old_fingerprint_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let metadata = read_metadata(&temp.path)
            .replace("moat-devshell-fingerprint=", "watch-files-fingerprint=");
        fs::write(temp.path.join(METADATA_FILE), metadata)
            .expect("old-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "metadata using the old watch-files-fingerprint key must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_moat_dev_shell_fingerprint_differs() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some("different-fingerprint")).is_none(),
            "moat devshell fingerprint mismatch must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_artifact_checksum_is_broken() {
        for artifact in CACHE_ARTIFACTS {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            fs::write(temp.path.join(artifact.file), b"tampered").unwrap_or_else(|error| {
                panic!("{}: artifact should be writable: {error}", artifact.file)
            });
            let cache = DevshellCache::new(&temp.path);

            assert!(
                cache.lookup(Some(FINGERPRINT)).is_none(),
                "tampered {} checksum must be a cache miss",
                artifact.file
            );
        }
    }

    #[test]
    fn lookup_misses_when_artifact_is_missing() {
        for artifact in CACHE_ARTIFACTS {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            fs::remove_file(temp.path.join(artifact.file)).unwrap_or_else(|error| {
                panic!("{}: artifact should be removable: {error}", artifact.file)
            });
            let cache = DevshellCache::new(&temp.path);

            assert!(
                cache.lookup(Some(FINGERPRINT)).is_none(),
                "missing {} must be a cache miss",
                artifact.file
            );
        }
    }

    #[test]
    fn lookup_misses_when_artifact_is_a_symlink() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(ENV_SCRIPT_FILE)).expect("env script should be removable");
        let target = temp.path.join("target");
        fs::write(&target, b"environment script").expect("symlink target should be writable");
        std::os::unix::fs::symlink(&target, temp.path.join(ENV_SCRIPT_FILE))
            .expect("artifact symlink should be creatable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "artifact symlink must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_artifact_is_a_directory() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::remove_file(temp.path.join(CLOSURE_PATHS_FILE))
            .expect("closure paths file should be removable");
        fs::create_dir(temp.path.join(CLOSURE_PATHS_FILE))
            .expect("directory at artifact path should be creatable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(Some(FINGERPRINT)).is_none(),
            "directory at artifact path must be a cache miss"
        );
    }
}
