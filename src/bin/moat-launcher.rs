//! `moat-launcher` reuses or generates the moat devshell cache and starts `moat-server`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{
    MOAT_DIR, WATCH_FILE_FLAG, WATCH_FILES_FINGERPRINT_FLAG, command_failure, ensure_gitignore,
    ensure_moat_dir, hex_encode,
    watch_files::{normalize_watch_files, watch_files_fingerprint},
};
use sha2::{Digest, Sha256};

const CACHE_FORMAT_VERSION: &str = "2";
const ENV_SCRIPT_FILE: &str = "env.sh";
const CLOSURE_PATHS_FILE: &str = "closure-paths";
const PROFILE_EXPORT_FILE: &str = "profile.export";
const METADATA_FILE: &str = "metadata";
const PROFILE_ROOT_FILE: &str = "profile";
const FORMAT_VERSION_KEY: &str = "format-version";
const WATCH_FILES_FINGERPRINT_KEY: &str = "watch-files-fingerprint";
const PROFILE_TARGET_KEY: &str = "profile-target";
const ENV_SCRIPT_SHA256_KEY: &str = "env-script-sha256";
const CLOSURE_PATHS_SHA256_KEY: &str = "closure-paths-sha256";
const PROFILE_EXPORT_SHA256_KEY: &str = "profile-export-sha256";

struct CacheArtifact {
    file: &'static str,
    checksum_key: &'static str,
    description: &'static str,
}

const CACHE_ARTIFACTS: [CacheArtifact; 3] = [
    CacheArtifact {
        file: ENV_SCRIPT_FILE,
        checksum_key: ENV_SCRIPT_SHA256_KEY,
        description: "environment script",
    },
    CacheArtifact {
        file: CLOSURE_PATHS_FILE,
        checksum_key: CLOSURE_PATHS_SHA256_KEY,
        description: "closure path list",
    },
    CacheArtifact {
        file: PROFILE_EXPORT_FILE,
        checksum_key: PROFILE_EXPORT_SHA256_KEY,
        description: "profile export",
    },
];

struct Config {
    watch_files_fingerprint: String,
    watch_files: Vec<OsString>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "nix-moat: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let config = parse_args()?;
    let root =
        env::current_dir().map_err(|error| format!("failed to read project root: {error}"))?;
    let moat_dir = root.join(MOAT_DIR);
    ensure_moat_dir(&moat_dir)
        .map_err(|error| format!("failed to prepare '{}': {error}", moat_dir.display()))?;
    ensure_gitignore(&moat_dir.join(".gitignore")).map_err(|error| {
        format!(
            "failed to prepare '{}/.gitignore': {error}",
            moat_dir.display()
        )
    })?;

    if let Some(cached) = read_cached_environment(&moat_dir, &config.watch_files_fingerprint)
        && restore_cached_environment(&root, &moat_dir, &cached).is_ok()
    {
        return exec_server(&moat_dir.join(ENV_SCRIPT_FILE));
    }

    let staging = StagingDir::create(&moat_dir)?;
    let snapshot = prepare_evaluation_snapshot(&root, &config.watch_files, staging.path())?;
    verify_snapshot_fingerprint(&snapshot, &config)?;
    let profile_target = generate_cache(
        &root,
        &snapshot,
        staging.path(),
        &config.watch_files_fingerprint,
    )?;
    publish_cache(&root, &moat_dir, staging.path(), &profile_target)?;
    drop(staging);
    exec_server(&moat_dir.join(ENV_SCRIPT_FILE))
}

struct CacheMetadata {
    profile_target: PathBuf,
    checksums: [String; CACHE_ARTIFACTS.len()],
}

struct CachedEnvironment {
    profile_target: PathBuf,
    closure_paths: Vec<PathBuf>,
}

fn read_cached_environment(
    moat_dir: &Path,
    watch_files_fingerprint: &str,
) -> Option<CachedEnvironment> {
    let contents = fs::read_to_string(moat_dir.join(METADATA_FILE)).ok()?;
    let metadata = parse_cache_metadata(&contents, watch_files_fingerprint)?;
    if !cache_files_intact(moat_dir, &metadata) {
        return None;
    }
    let closure = fs::read(moat_dir.join(CLOSURE_PATHS_FILE)).ok()?;
    let closure_paths = parse_closure_paths(&closure)?;
    Some(CachedEnvironment {
        profile_target: metadata.profile_target,
        closure_paths,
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

fn restore_cached_environment(
    root: &Path,
    moat_dir: &Path,
    cached: &CachedEnvironment,
) -> Result<(), String> {
    let missing_closure_paths: Vec<&Path> = cached
        .closure_paths
        .iter()
        .filter(|path| fs::metadata(path).is_err())
        .map(PathBuf::as_path)
        .collect();
    let closure_missing = !missing_closure_paths.is_empty();
    if closure_missing {
        realize_closure_paths(root, &missing_closure_paths)?;
        if missing_closure_paths
            .iter()
            .any(|path| fs::metadata(path).is_err())
        {
            return Err(
                "nix-store --realise did not restore every missing moat devshell closure path"
                    .to_owned(),
            );
        }
    }

    let profile_missing = fs::metadata(&cached.profile_target).is_err();
    if profile_missing {
        import_profile_target(root, &moat_dir.join(PROFILE_EXPORT_FILE))?;
        if fs::metadata(&cached.profile_target).is_err() {
            return Err(format!(
                "nix-store --import did not restore the moat devshell profile target '{}'",
                cached.profile_target.display()
            ));
        }
    }

    let profile_root = moat_dir.join(PROFILE_ROOT_FILE);
    let profile_root_is_current = profile_root_matches(&profile_root, &cached.profile_target);
    if closure_missing || profile_missing || !profile_root_is_current {
        register_gc_root(root, &profile_root, &cached.profile_target)?;
        if !profile_root_matches(&profile_root, &cached.profile_target) {
            return Err(format!(
                "registered moat devshell GC root '{}' does not point to '{}'",
                profile_root.display(),
                cached.profile_target.display()
            ));
        }
    }
    Ok(())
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

fn cache_files_intact(moat_dir: &Path, metadata: &CacheMetadata) -> bool {
    CACHE_ARTIFACTS
        .iter()
        .zip(&metadata.checksums)
        .all(|(artifact, expected_sha256)| {
            cache_file_matches(&moat_dir.join(artifact.file), expected_sha256)
        })
}

fn cache_file_matches(path: &Path, expected_sha256: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(entry) if entry.file_type().is_file() => {}
        _ => return false,
    }
    fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == expected_sha256)
}

fn profile_root_matches(profile_root: &Path, profile_target: &Path) -> bool {
    match fs::symlink_metadata(profile_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {}
        _ => return false,
    }
    matches!(resolve_profile_target(profile_root), Ok(resolved) if resolved == profile_target)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn parse_args() -> Result<Config, String> {
    let mut arguments = env::args_os().skip(1);
    let mut watch_files_fingerprint: Option<String> = None;
    let mut watch_files = Vec::new();

    while let Some(argument) = arguments.next() {
        let flag = argument
            .to_str()
            .ok_or_else(|| format!("unrecognized argument '{}'", argument.to_string_lossy()))?;
        if flag == WATCH_FILE_FLAG {
            let value = next_value(&mut arguments, flag)?;
            watch_files.push(value);
            continue;
        }
        if flag != WATCH_FILES_FINGERPRINT_FLAG {
            return Err(format!("unrecognized argument '{flag}'"));
        }
        if watch_files_fingerprint.is_some() {
            return Err(format!("argument '{flag}' was provided more than once"));
        }
        let value = next_value(&mut arguments, flag)?;
        let value = value
            .into_string()
            .map_err(|_| format!("argument '{flag}' must be valid UTF-8"))?;
        if value.is_empty() || value.contains(['\n', '\r']) {
            return Err(format!(
                "argument '{flag}' must be a non-empty single-line value"
            ));
        }
        watch_files_fingerprint = Some(value);
    }

    let watch_files_fingerprint = watch_files_fingerprint
        .ok_or_else(|| format!("missing required argument '{WATCH_FILES_FINGERPRINT_FLAG}'"))?;
    Ok(Config {
        watch_files_fingerprint,
        watch_files,
    })
}

fn next_value<I>(arguments: &mut I, flag: &str) -> Result<OsString, String>
where
    I: Iterator<Item = OsString>,
{
    arguments
        .next()
        .ok_or_else(|| format!("argument '{flag}' requires a value"))
}

struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    fn create(moat_dir: &Path) -> Result<Self, String> {
        let process_id = std::process::id();
        for attempt in 0..1_000 {
            let path = moat_dir.join(format!(".cache-staging-{process_id}-{attempt}"));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).map_err(
                        |error| {
                            let _ = fs::remove_dir(&path);
                            format!(
                                "failed to secure staging directory '{}': {error}",
                                path.display()
                            )
                        },
                    )?;
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(format!(
                        "failed to create cache staging directory in '{}': {error}",
                        moat_dir.display()
                    ));
                }
            }
        }
        Err(format!(
            "failed to create a unique cache staging directory in '{}'",
            moat_dir.display()
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_evaluation_snapshot(root: &Path) -> Result<PathBuf, String> {
    let output = Command::new("nix")
        .arg("flake")
        .arg("archive")
        .arg("--json")
        .arg("--no-update-lock-file")
        .arg(".")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            tool_spawn_error("nix", "create the immutable evaluation snapshot", &error)
        })?;
    if !output.status.success() {
        return Err(command_failure(
            "nix flake archive failed while creating the evaluation snapshot (flake.lock must be present and up to date)",
            &output,
        ));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| "nix flake archive returned non-UTF-8 output".to_owned())?;
    let snapshot = parse_flake_archive_path(stdout)?;
    validate_snapshot_directory(&snapshot)?;
    Ok(snapshot)
}

fn prepare_evaluation_snapshot(
    root: &Path,
    watch_files: &[OsString],
    staging: &Path,
) -> Result<PathBuf, String> {
    let archived = create_evaluation_snapshot(root)?;
    let archived_metadata = fs::metadata(&archived).map_err(|error| {
        format!(
            "failed to inspect evaluation snapshot '{}': {error}",
            archived.display()
        )
    })?;
    if !archived_metadata.permissions().readonly() {
        copy_watch_files_into_snapshot(root, &archived, watch_files)?;
        return Ok(archived);
    }

    let staged = staging.join("snapshot");
    copy_snapshot_tree(&archived, &staged)?;
    copy_watch_files_into_snapshot(root, &staged, watch_files)?;
    import_evaluation_snapshot(root, &staged)
}

fn validate_snapshot_directory(snapshot: &Path) -> Result<(), String> {
    let metadata = fs::metadata(snapshot).map_err(|error| {
        format!(
            "evaluation snapshot '{}' is unavailable: {error}",
            snapshot.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "evaluation snapshot '{}' is not a directory",
            snapshot.display()
        ));
    }
    Ok(())
}

fn copy_snapshot_tree(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source).map_err(|error| {
        format!(
            "failed to inspect evaluation snapshot entry '{}': {error}",
            source.display()
        )
    })?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        fs::create_dir(destination).map_err(|error| {
            format!(
                "failed to create staged evaluation snapshot directory '{}': {error}",
                destination.display()
            )
        })?;
        let entries = fs::read_dir(source).map_err(|error| {
            format!(
                "failed to read evaluation snapshot directory '{}': {error}",
                source.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "failed to read evaluation snapshot directory '{}': {error}",
                    source.display()
                )
            })?;
            copy_snapshot_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | 0o700);
        fs::set_permissions(destination, permissions).map_err(|error| {
            format!(
                "failed to make staged evaluation snapshot directory '{}' writable: {error}",
                destination.display()
            )
        })?;
    } else if file_type.is_symlink() {
        let target = fs::read_link(source).map_err(|error| {
            format!(
                "failed to read evaluation snapshot symlink '{}': {error}",
                source.display()
            )
        })?;
        std::os::unix::fs::symlink(&target, destination).map_err(|error| {
            format!(
                "failed to copy evaluation snapshot symlink '{}': {error}",
                source.display()
            )
        })?;
    } else if file_type.is_file() {
        fs::copy(source, destination).map_err(|error| {
            format!(
                "failed to copy evaluation snapshot file '{}': {error}",
                source.display()
            )
        })?;
    } else {
        return Err(format!(
            "evaluation snapshot entry '{}' has an unsupported file type",
            source.display()
        ));
    }
    Ok(())
}

fn import_evaluation_snapshot(root: &Path, staged: &Path) -> Result<PathBuf, String> {
    let output = Command::new("nix-store")
        .arg("--add")
        .arg(staged)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| tool_spawn_error("nix-store", "import the evaluation snapshot", &error))?;
    if !output.status.success() {
        return Err(command_failure(
            "nix-store --add failed while importing the evaluation snapshot",
            &output,
        ));
    }
    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|_| "nix-store --add returned non-UTF-8 output".to_owned())?;
    let path = stdout.trim();
    if path.is_empty() || path.contains(['\n', '\r']) {
        return Err("nix-store --add returned an invalid evaluation snapshot path".to_owned());
    }
    let snapshot = PathBuf::from(path);
    validate_snapshot_directory(&snapshot)?;
    Ok(snapshot)
}

fn copy_watch_files_into_snapshot(
    root: &Path,
    snapshot: &Path,
    configured: &[OsString],
) -> Result<(), String> {
    for watch_file in normalize_watch_files(configured)? {
        copy_watch_file_into_snapshot(root, snapshot, watch_file)?;
    }
    Ok(())
}

fn copy_watch_file_into_snapshot(
    root: &Path,
    snapshot: &Path,
    watch_file: &OsStr,
) -> Result<(), String> {
    let display = watch_file.to_string_lossy();
    let source = root.join(watch_file);
    let destination = snapshot.join(watch_file);
    let metadata = match fs::metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A watch file missing from the project root must also be absent from
            // the snapshot so it fingerprints with the missing-file encoding.
            remove_snapshot_watch_file(&destination, watch_file)?;
            return Ok(());
        }
        Err(error) => {
            return Err(format!("failed to inspect watch file '{display}': {error}"));
        }
    };
    if metadata.is_dir() {
        return Err(format!("watch file '{display}' is a directory"));
    }
    if !metadata.is_file() {
        return Err(format!("watch file '{display}' is not a regular file"));
    }

    match fs::symlink_metadata(&destination) {
        // Keep the snapshot's existing copy rather than overwriting it from the
        // project root: the snapshot's own bytes are the fingerprint input.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to inspect evaluation snapshot watch file '{display}': {error}"
            ));
        }
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create directory for evaluation snapshot watch file '{display}': {error}"
            )
        })?;
    }
    match fs::copy(&source, &destination) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            remove_snapshot_watch_file(&destination, watch_file)
        }
        Err(error) => Err(format!(
            "failed to copy watch file '{display}' into evaluation snapshot '{}': {error}",
            snapshot.display()
        )),
    }
}

fn remove_snapshot_watch_file(destination: &Path, watch_file: &OsStr) -> Result<(), String> {
    let result = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir(destination),
        Ok(_) => fs::remove_file(destination),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    result.map_err(|error| {
        format!(
            "failed to remove stale snapshot watch file '{}': {error}",
            watch_file.to_string_lossy()
        )
    })
}

fn verify_snapshot_fingerprint(snapshot: &Path, config: &Config) -> Result<(), String> {
    let fingerprint = watch_files_fingerprint(snapshot, &config.watch_files).map_err(|error| {
        format!(
            "failed to fingerprint evaluation snapshot '{}': {error}; moat-server was not started",
            snapshot.display()
        )
    })?;
    if fingerprint != config.watch_files_fingerprint {
        return Err(format!(
            "evaluation snapshot watch-files fingerprint mismatch: expected {}, found {}; moat-server was not started",
            config.watch_files_fingerprint, fingerprint
        ));
    }
    Ok(())
}

const MALFORMED_ARCHIVE_JSON: &str = "nix flake archive returned malformed JSON";

fn parse_flake_archive_path(json: &str) -> Result<PathBuf, String> {
    let mut parser = JsonParser {
        bytes: json.as_bytes(),
        index: 0,
    };
    parser.skip_whitespace();
    parser.expect(b'{')?;
    parser.skip_whitespace();
    if parser.consume(b'}') {
        return Err("nix flake archive output is missing 'path'".to_owned());
    }
    loop {
        parser.skip_whitespace();
        let key = parser.parse_string()?;
        parser.skip_whitespace();
        parser.expect(b':')?;
        parser.skip_whitespace();
        if key == "path" {
            let path = parser.parse_string()?;
            if path.is_empty() {
                return Err("nix flake archive returned an empty snapshot path".to_owned());
            }
            return Ok(PathBuf::from(path));
        }
        parser.skip_value()?;
        parser.skip_whitespace();
        if parser.consume(b',') {
            continue;
        }
        parser.expect(b'}')?;
        return Err("nix flake archive output is missing 'path'".to_owned());
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl JsonParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn consume(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        if self.consume(expected) {
            Ok(())
        } else {
            Err(MALFORMED_ARCHIVE_JSON.to_owned())
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.index += 1;
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut output = String::new();
        loop {
            let byte = self
                .peek()
                .ok_or_else(|| MALFORMED_ARCHIVE_JSON.to_owned())?;
            self.index += 1;
            match byte {
                b'"' => return Ok(output),
                b'\\' => {
                    let escaped = self
                        .peek()
                        .ok_or_else(|| MALFORMED_ARCHIVE_JSON.to_owned())?;
                    self.index += 1;
                    match escaped {
                        b'"' => output.push('"'),
                        b'\\' => output.push('\\'),
                        b'/' => output.push('/'),
                        b'b' => output.push('\u{0008}'),
                        b'f' => output.push('\u{000c}'),
                        b'n' => output.push('\n'),
                        b'r' => output.push('\r'),
                        b't' => output.push('\t'),
                        _ => {
                            return Err(
                                "nix flake archive returned unsupported JSON escape".to_owned()
                            );
                        }
                    }
                }
                byte if byte < 0x20 => {
                    return Err(MALFORMED_ARCHIVE_JSON.to_owned());
                }
                byte => {
                    if byte < 0x80 {
                        output.push(char::from(byte));
                    } else {
                        let start = self.index - 1;
                        let width =
                            utf8_width(byte).ok_or_else(|| MALFORMED_ARCHIVE_JSON.to_owned())?;
                        let end = start + width;
                        let bytes = self
                            .bytes
                            .get(start..end)
                            .ok_or_else(|| MALFORMED_ARCHIVE_JSON.to_owned())?;
                        let character = std::str::from_utf8(bytes)
                            .map_err(|_| MALFORMED_ARCHIVE_JSON.to_owned())?
                            .chars()
                            .next()
                            .ok_or_else(|| MALFORMED_ARCHIVE_JSON.to_owned())?;
                        output.push(character);
                        self.index = end;
                    }
                }
            }
        }
    }

    fn skip_value(&mut self) -> Result<(), String> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'"') => {
                self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.index += 1;
                self.skip_whitespace();
                if self.consume(b'}') {
                    return Ok(());
                }
                loop {
                    self.skip_whitespace();
                    self.parse_string()?;
                    self.skip_whitespace();
                    self.expect(b':')?;
                    self.skip_value()?;
                    self.skip_whitespace();
                    if self.consume(b',') {
                        continue;
                    }
                    self.expect(b'}')?;
                    return Ok(());
                }
            }
            Some(b'[') => {
                self.index += 1;
                self.skip_whitespace();
                if self.consume(b']') {
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_whitespace();
                    if self.consume(b',') {
                        continue;
                    }
                    self.expect(b']')?;
                    return Ok(());
                }
            }
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => {
                while matches!(
                    self.peek(),
                    Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                ) {
                    self.index += 1;
                }
                Ok(())
            }
            Some(b't') => self.skip_literal(b"true"),
            Some(b'f') => self.skip_literal(b"false"),
            Some(b'n') => self.skip_literal(b"null"),
            _ => Err(MALFORMED_ARCHIVE_JSON.to_owned()),
        }
    }

    fn skip_literal(&mut self, literal: &[u8]) -> Result<(), String> {
        let bytes = self.bytes.get(self.index..self.index + literal.len());
        if bytes != Some(literal) {
            return Err(MALFORMED_ARCHIVE_JSON.to_owned());
        }
        self.index += literal.len();
        Ok(())
    }
}

fn utf8_width(leading: u8) -> Option<usize> {
    match leading {
        0x00..=0x7f => Some(1),
        0xc0..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf7 => Some(4),
        _ => None,
    }
}

fn generate_cache(
    root: &Path,
    snapshot: &Path,
    staging: &Path,
    watch_files_fingerprint: &str,
) -> Result<PathBuf, String> {
    let staging_profile = staging.join(PROFILE_ROOT_FILE);
    let env_script = staging.join(ENV_SCRIPT_FILE);
    let closure_paths = staging.join(CLOSURE_PATHS_FILE);
    let profile_export = staging.join(PROFILE_EXPORT_FILE);
    run_nix_print_dev_env(root, snapshot, &staging_profile, &env_script)?;
    let profile_target = resolve_profile_target(&staging_profile)?;
    write_closure_paths(root, &profile_target, &closure_paths)?;
    export_profile_target(root, &profile_target, &profile_export)?;
    let digests = CACHE_ARTIFACTS
        .iter()
        .map(|artifact| hash_staged_file(&staging.join(artifact.file), artifact.description))
        .collect::<Result<Vec<_>, _>>()?;
    write_metadata(
        &staging.join(METADATA_FILE),
        watch_files_fingerprint,
        &profile_target,
        &digests,
    )?;
    Ok(profile_target)
}

fn hash_staged_file(path: &Path, description: &str) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| {
        format!(
            "failed to hash staged {description} '{}': {error}",
            path.display()
        )
    })?;
    Ok(sha256_hex(&bytes))
}

fn run_nix_print_dev_env(
    root: &Path,
    snapshot: &Path,
    staging_profile: &Path,
    env_script: &Path,
) -> Result<(), String> {
    let output_file = File::create(env_script).map_err(|error| {
        format!(
            "failed to create staged environment script '{}': {error}",
            env_script.display()
        )
    })?;
    let mut installable = snapshot.as_os_str().to_owned();
    installable.push("#moat");
    let output = Command::new("nix")
        .arg("print-dev-env")
        .arg("--profile")
        .arg(staging_profile)
        .arg(installable)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output_file))
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| tool_spawn_error("nix", "regenerate the moat devshell cache", &error))?;
    if !output.status.success() {
        return Err(command_failure(
            "nix print-dev-env failed while regenerating the moat devshell cache",
            &output,
        ));
    }
    Ok(())
}

fn resolve_profile_target(profile_path: &Path) -> Result<PathBuf, String> {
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
                return Err(format!(
                    "failed to resolve devshell profile target from '{}': {error}",
                    profile_path.display()
                ));
            }
        }
    }
    Err(format!(
        "devshell profile symlink chain from '{}' is too deep",
        profile_path.display()
    ))
}

fn write_closure_paths(
    root: &Path,
    profile_target: &Path,
    output_path: &Path,
) -> Result<(), String> {
    let output = Command::new("nix-store")
        .arg("--query")
        .arg("--requisites")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            tool_spawn_error("nix-store", "query the moat devshell closure", &error)
        })?;
    if !output.status.success() {
        return Err(command_failure(
            "nix-store --query --requisites failed while generating the moat devshell cache",
            &output,
        ));
    }

    let target_bytes = profile_target.as_os_str().as_bytes();
    let mut closure = Vec::new();
    for line in output.stdout.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line == target_bytes {
            continue;
        }
        closure.extend_from_slice(line);
        closure.push(b'\n');
    }
    fs::write(output_path, closure).map_err(|error| {
        format!(
            "failed to write staged closure path list '{}': {error}",
            output_path.display()
        )
    })
}

fn realize_closure_paths(root: &Path, paths: &[&Path]) -> Result<(), String> {
    let output = Command::new("nix-store")
        .arg("--realise")
        .args(paths)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            tool_spawn_error(
                "nix-store",
                "realize missing moat devshell closure paths",
                &error,
            )
        })?;
    if !output.status.success() {
        return Err(command_failure(
            "nix-store --realise failed while restoring the moat devshell cache",
            &output,
        ));
    }
    Ok(())
}

fn import_profile_target(root: &Path, profile_export: &Path) -> Result<(), String> {
    let input = File::open(profile_export).map_err(|error| {
        format!(
            "failed to open cached profile export '{}': {error}",
            profile_export.display()
        )
    })?;
    let output = Command::new("nix-store")
        .arg("--import")
        .current_dir(root)
        .stdin(Stdio::from(input))
        .output()
        .map_err(|error| {
            tool_spawn_error("nix-store", "import the moat devshell profile", &error)
        })?;
    if !output.status.success() {
        return Err(command_failure(
            "nix-store --import failed while restoring the moat devshell cache",
            &output,
        ));
    }
    Ok(())
}

fn export_profile_target(
    root: &Path,
    profile_target: &Path,
    output_path: &Path,
) -> Result<(), String> {
    let output_file = File::create(output_path).map_err(|error| {
        format!(
            "failed to create staged profile export '{}': {error}",
            output_path.display()
        )
    })?;
    let output = Command::new("nix-store")
        .arg("--export")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output_file))
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            tool_spawn_error("nix-store", "export the moat devshell profile", &error)
        })?;
    if !output.status.success() {
        return Err(command_failure(
            "nix-store --export failed while generating the moat devshell cache",
            &output,
        ));
    }
    let export_length = fs::metadata(output_path)
        .map_err(|error| {
            format!(
                "failed to inspect staged profile export '{}': {error}",
                output_path.display()
            )
        })?
        .len();
    if export_length == 0 {
        return Err(format!(
            "nix-store --export produced an empty profile export for '{}'",
            profile_target.display()
        ));
    }
    Ok(())
}

fn register_gc_root(root: &Path, gc_root: &Path, profile_target: &Path) -> Result<(), String> {
    clear_existing_gc_root(gc_root)?;
    let output = Command::new("nix-store")
        .arg("--add-root")
        .arg(gc_root)
        .arg("--realise")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            tool_spawn_error("nix-store", "register the moat devshell GC root", &error)
        })?;
    if !output.status.success() {
        return Err(command_failure(
            &format!(
                "nix-store --add-root failed to register the moat devshell GC root '{}'",
                gc_root.display()
            ),
            &output,
        ));
    }
    Ok(())
}

fn clear_existing_gc_root(gc_root: &Path) -> Result<(), String> {
    let result = match fs::symlink_metadata(gc_root) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(gc_root),
        Ok(_) => fs::remove_file(gc_root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    result.map_err(|error| {
        format!(
            "failed to clear existing moat devshell GC root '{}': {error}",
            gc_root.display()
        )
    })
}

fn write_metadata(
    metadata_path: &Path,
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
    let mut contents = format!(
        "{FORMAT_VERSION_KEY}={CACHE_FORMAT_VERSION}\n{WATCH_FILES_FINGERPRINT_KEY}={watch_files_fingerprint}\n{PROFILE_TARGET_KEY}={profile_target}\n"
    );
    for (artifact, digest) in CACHE_ARTIFACTS.iter().zip(digests) {
        contents.push_str(artifact.checksum_key);
        contents.push('=');
        contents.push_str(digest);
        contents.push('\n');
    }
    fs::write(metadata_path, contents).map_err(|error| {
        format!(
            "failed to write staged cache metadata '{}': {error}",
            metadata_path.display()
        )
    })
}

fn publish_cache(
    root: &Path,
    moat_dir: &Path,
    staging: &Path,
    profile_target: &Path,
) -> Result<(), String> {
    let metadata = moat_dir.join(METADATA_FILE);
    match fs::remove_file(&metadata) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to publish cache: could not invalidate old metadata '{}': {error}",
                metadata.display()
            ));
        }
    }

    for file in [ENV_SCRIPT_FILE, CLOSURE_PATHS_FILE, PROFILE_EXPORT_FILE] {
        publish_file(staging, moat_dir, file)?;
    }
    register_gc_root(root, &moat_dir.join(PROFILE_ROOT_FILE), profile_target)?;
    publish_file(staging, moat_dir, METADATA_FILE)
}

fn publish_file(staging: &Path, moat_dir: &Path, file: &str) -> Result<(), String> {
    let destination = moat_dir.join(file);
    fs::rename(staging.join(file), &destination).map_err(|error| {
        format!(
            "failed to publish cache file '{}' to '{}': {error}",
            file,
            destination.display()
        )
    })
}

fn exec_server(env_script: &Path) -> Result<(), String> {
    let script = r#"
set -a
if source "$1"; then
  :
else
  status=$?
  printf 'nix-moat: failed to source moat devshell environment %s\n' "$1" >&2
  exit "$status"
fi
set +a
while IFS= read -r line; do
  export -f "${line##* }" || exit $?
done < <(declare -F)
if ! command -v moat-server >/dev/null 2>&1; then
  printf 'nix-moat: moat-server was not found after sourcing the moat devshell environment\n' >&2
  exit 127
fi
exec moat-server
"#;
    let error = Command::new("bash")
        .arg("-c")
        .arg(script)
        .arg("moat-launcher")
        .arg(env_script)
        .exec();
    Err(tool_spawn_error(
        "bash",
        "source the moat devshell cache and start moat-server",
        &error,
    ))
}

fn tool_spawn_error(program: &str, action: &str, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        format!("'{program}' is required on PATH to {action}, but was not found")
    } else {
        format!("failed to run '{program}' to {action}: {error}")
    }
}
