//! Project-scoped moat devshell cache format, lookup, and integrity validation.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::sha256_hex;

const CACHE_FORMAT_VERSION: &str = "2";
const FORMAT_VERSION_KEY: &str = "format-version";
const WATCH_FILES_FINGERPRINT_KEY: &str = "watch-files-fingerprint";
const PROFILE_TARGET_KEY: &str = "profile-target";

/// Metadata file name inside the moat devshell cache directory.
pub const METADATA_FILE: &str = "metadata";

/// Profile GC root symlink name inside the moat devshell cache directory.
pub const PROFILE_ROOT_FILE: &str = "profile";

/// Description of one moat devshell cache artifact.
#[derive(Debug, Clone, Copy)]
pub struct CacheArtifact {
    /// File name inside the cache directory.
    pub file: &'static str,
    /// Metadata key holding the artifact's SHA-256 checksum.
    pub checksum_key: &'static str,
    /// Human-readable description used in diagnostics.
    pub description: &'static str,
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

/// Environment script file name inside the cache directory.
pub const ENV_SCRIPT_FILE: &str = ENV_SCRIPT.file;

/// Closure path list file name inside the cache directory.
pub const CLOSURE_PATHS_FILE: &str = CLOSURE_PATHS.file;

/// Profile export file name inside the cache directory.
pub const PROFILE_EXPORT_FILE: &str = PROFILE_EXPORT.file;

/// Artifacts whose presence and checksums make a cache usable.
pub const CACHE_ARTIFACTS: [CacheArtifact; 3] = [ENV_SCRIPT, CLOSURE_PATHS, PROFILE_EXPORT];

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

    /// Looks up a usable cached environment for the expected watch-files fingerprint.
    ///
    /// Returns `None` when cache metadata or artifacts are absent, malformed,
    /// incompatible, unreadable, of the wrong file type, or fail checksum or
    /// closure-path validation.
    #[must_use]
    pub fn lookup(&self, watch_files_fingerprint: &str) -> Option<CachedEnvironment> {
        let contents = fs::read_to_string(self.directory.join(METADATA_FILE)).ok()?;
        let metadata = parse_cache_metadata(&contents, watch_files_fingerprint)?;
        if !cache_files_intact(&self.directory, &metadata) {
            return None;
        }
        let closure = fs::read(self.directory.join(CLOSURE_PATHS_FILE)).ok()?;
        let closure_paths = parse_closure_paths(&closure)?;
        Some(CachedEnvironment {
            profile_target: metadata.profile_target,
            closure_paths,
        })
    }
}

struct CacheMetadata {
    profile_target: PathBuf,
    checksums: [String; CACHE_ARTIFACTS.len()],
}

/// Cached moat devshell environment returned by a successful lookup.
#[derive(Debug)]
pub struct CachedEnvironment {
    profile_target: PathBuf,
    closure_paths: Vec<PathBuf>,
}

impl CachedEnvironment {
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

/// Writes moat devshell cache metadata in format version 2 layout.
///
/// # Errors
///
/// Returns an error when the profile target is not valid UTF-8, when the
/// checksum count does not match the cache artifacts, or when writing `path`
/// fails.
pub fn write_metadata(
    path: &Path,
    watch_files_fingerprint: &str,
    profile_target: &Path,
    digests: &[String],
) -> Result<(), String> {
    let profile_target = profile_target.to_str().ok_or_else(|| {
        format!(
            "generated profile target '{}' is not valid UTF-8",
            profile_target.display()
        )
    })?;
    if digests.len() != CACHE_ARTIFACTS.len() {
        return Err(format!(
            "expected {} cache artifact checksums, found {}",
            CACHE_ARTIFACTS.len(),
            digests.len()
        ));
    }
    let mut contents = format!(
        "{FORMAT_VERSION_KEY}={CACHE_FORMAT_VERSION}\n{WATCH_FILES_FINGERPRINT_KEY}={watch_files_fingerprint}\n{PROFILE_TARGET_KEY}={profile_target}\n"
    );
    for (artifact, digest) in CACHE_ARTIFACTS.iter().zip(digests) {
        contents.push_str(artifact.checksum_key);
        contents.push('=');
        contents.push_str(digest);
        contents.push('\n');
    }
    fs::write(path, contents).map_err(|error| {
        format!(
            "failed to write staged cache metadata '{}': {error}",
            path.display()
        )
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
    let mut watch_files_fingerprint: Option<&str> = None;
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
            WATCH_FILES_FINGERPRINT_KEY => set_once(&mut watch_files_fingerprint, value)?,
            PROFILE_TARGET_KEY => set_once(&mut profile_target, value)?,
            _ => {
                let index = CACHE_ARTIFACTS
                    .iter()
                    .position(|artifact| artifact.checksum_key == key)?;
                set_once(&mut checksums[index], value)?;
            }
        }
    }

    if format_version? != CACHE_FORMAT_VERSION || watch_files_fingerprint? != expected_fingerprint {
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
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CACHE_ARTIFACTS, CLOSURE_PATHS_FILE, DevshellCache, ENV_SCRIPT_FILE, METADATA_FILE,
        PROFILE_EXPORT_FILE, write_metadata,
    };
    use crate::sha256_hex;

    const FINGERPRINT: &str = "watch-files-fingerprint";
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
            fingerprint,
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

    #[test]
    fn write_metadata_matches_format_version_two_bytes() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec![
            "11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8".to_owned(),
            "86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06".to_owned(),
            "4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1".to_owned(),
        ];

        write_metadata(
            &metadata_path,
            "known-fingerprint",
            Path::new("/nix/store/known-profile"),
            &digests,
        )
        .expect("metadata should be written");

        let actual = fs::read_to_string(&metadata_path).expect("metadata should be readable");
        let expected = concat!(
            "format-version=2\n",
            "watch-files-fingerprint=known-fingerprint\n",
            "profile-target=/nix/store/known-profile\n",
            "env-script-sha256=11bc47645bb7019ff254bf65c87549cd6501070e45f7acdc9b69d4e5faf079b8\n",
            "closure-paths-sha256=86157527f4e20f2dd18125c44ec965c5718250ad6615f3b93a87ed8e78712f06\n",
            "profile-export-sha256=4c1eefe6d1dfd484a2c5d733ddeeff75c58bb6480b1d9ee446731d02a996efb1\n",
        );
        assert_eq!(
            actual, expected,
            "metadata must preserve format version 2 byte layout; actual: {actual:?}"
        );
    }

    #[test]
    fn write_metadata_rejects_mismatched_digest_count() {
        let temp = TempDir::new();
        let metadata_path = temp.path.join(METADATA_FILE);
        let digests = vec!["only-one-digest".to_owned()];

        let error = write_metadata(
            &metadata_path,
            FINGERPRINT,
            Path::new(PROFILE_TARGET),
            &digests,
        )
        .expect_err("metadata with the wrong digest count must fail");

        assert!(
            error.contains("checksums"),
            "digest count error must mention checksums; actual: {error:?}"
        );
        assert!(
            !metadata_path.exists(),
            "failed metadata write must not create {METADATA_FILE}"
        );
    }

    #[test]
    fn metadata_round_trips_through_lookup_and_returns_cached_environment() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);

        let cached = cache
            .lookup(FINGERPRINT)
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
            .lookup(FINGERPRINT)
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
            .lookup(FINGERPRINT)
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
                cache.lookup(FINGERPRINT).is_none(),
                "{label} in closure path list must be a cache miss; closure: {closure:?}"
            );
        }
    }

    #[test]
    fn lookup_misses_when_metadata_is_absent() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(FINGERPRINT).is_none(),
            "absent cache metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_cache_directory_is_missing() {
        let temp = TempDir::new();
        let cache = DevshellCache::new(temp.path.join("missing"));

        assert!(
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
            "metadata line without separator must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_metadata_has_duplicate_key() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        fs::write(
            temp.path.join(METADATA_FILE),
            "format-version=2\nformat-version=2\n",
        )
        .expect("duplicate-key metadata should be writable");
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
            "unreadable metadata must be a cache miss"
        );
    }

    #[test]
    fn lookup_misses_when_format_version_is_unsupported() {
        for version in ["1", "999"] {
            let temp = TempDir::new();
            write_valid_cache(&temp.path, FINGERPRINT);
            let metadata = read_metadata(&temp.path)
                .replace("format-version=2", &format!("format-version={version}"));
            fs::write(temp.path.join(METADATA_FILE), metadata)
                .expect("unsupported version metadata should be writable");
            let cache = DevshellCache::new(&temp.path);

            assert!(
                cache.lookup(FINGERPRINT).is_none(),
                "unsupported cache format version {version} must be a cache miss"
            );
        }
    }

    #[test]
    fn lookup_misses_when_watch_files_fingerprint_differs() {
        let temp = TempDir::new();
        write_valid_cache(&temp.path, FINGERPRINT);
        let cache = DevshellCache::new(&temp.path);

        assert!(
            cache.lookup("different-fingerprint").is_none(),
            "watch-files fingerprint mismatch must be a cache miss"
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
                cache.lookup(FINGERPRINT).is_none(),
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
                cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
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
            cache.lookup(FINGERPRINT).is_none(),
            "directory at artifact path must be a cache miss"
        );
    }
}
