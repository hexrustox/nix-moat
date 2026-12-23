//! `moat-launcher` reuses or generates the moat devshell cache and starts `moat-server`.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{
    MOAT_DIR, WATCH_FILES_FINGERPRINT_FLAG, command_failure, ensure_gitignore, ensure_moat_dir,
};
use sha2::{Digest, Sha256};

const CACHE_FORMAT_VERSION: &str = "1";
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

struct Config {
    watch_files_fingerprint: String,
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

    if cached_profile_target(&moat_dir, &config.watch_files_fingerprint).is_some() {
        return exec_server(&moat_dir.join(ENV_SCRIPT_FILE));
    }

    let staging = StagingDir::create(&moat_dir)?;
    let profile_target = generate_cache(&root, staging.path(), &config.watch_files_fingerprint)?;
    publish_cache(&root, &moat_dir, staging.path(), &profile_target)?;
    drop(staging);
    exec_server(&moat_dir.join(ENV_SCRIPT_FILE))
}

struct CacheMetadata {
    profile_target: PathBuf,
    env_script_sha256: Option<String>,
    closure_paths_sha256: Option<String>,
    profile_export_sha256: Option<String>,
}

fn cached_profile_target(moat_dir: &Path, watch_files_fingerprint: &str) -> Option<PathBuf> {
    let contents = fs::read_to_string(moat_dir.join(METADATA_FILE)).ok()?;
    let metadata = parse_cache_metadata(&contents, watch_files_fingerprint)?;
    if !cache_files_intact(moat_dir, &metadata) {
        return None;
    }
    let closure = fs::read(moat_dir.join(CLOSURE_PATHS_FILE)).ok()?;
    if !store_paths_available(&metadata.profile_target, &closure) {
        return None;
    }
    if !profile_root_matches(&moat_dir.join(PROFILE_ROOT_FILE), &metadata.profile_target) {
        return None;
    }
    Some(metadata.profile_target)
}

fn parse_cache_metadata(contents: &str, expected_fingerprint: &str) -> Option<CacheMetadata> {
    let mut format_version: Option<&str> = None;
    let mut watch_files_fingerprint: Option<&str> = None;
    let mut profile_target: Option<&str> = None;
    let mut env_script_sha256: Option<&str> = None;
    let mut closure_paths_sha256: Option<&str> = None;
    let mut profile_export_sha256: Option<&str> = None;

    for line in contents.lines() {
        if line.is_empty() {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        if value.is_empty() {
            return None;
        }
        let slot = match key {
            FORMAT_VERSION_KEY => &mut format_version,
            WATCH_FILES_FINGERPRINT_KEY => &mut watch_files_fingerprint,
            PROFILE_TARGET_KEY => &mut profile_target,
            ENV_SCRIPT_SHA256_KEY => &mut env_script_sha256,
            CLOSURE_PATHS_SHA256_KEY => &mut closure_paths_sha256,
            PROFILE_EXPORT_SHA256_KEY => &mut profile_export_sha256,
            _ => return None,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }

    if format_version? != CACHE_FORMAT_VERSION || watch_files_fingerprint? != expected_fingerprint {
        return None;
    }
    let profile_target = PathBuf::from(profile_target?);
    if !profile_target.is_absolute() {
        return None;
    }
    Some(CacheMetadata {
        profile_target,
        env_script_sha256: env_script_sha256.map(str::to_owned),
        closure_paths_sha256: closure_paths_sha256.map(str::to_owned),
        profile_export_sha256: profile_export_sha256.map(str::to_owned),
    })
}

fn cache_files_intact(moat_dir: &Path, metadata: &CacheMetadata) -> bool {
    cache_file_matches(
        &moat_dir.join(ENV_SCRIPT_FILE),
        metadata.env_script_sha256.as_deref(),
        true,
    ) && cache_file_matches(
        &moat_dir.join(CLOSURE_PATHS_FILE),
        metadata.closure_paths_sha256.as_deref(),
        false,
    ) && cache_file_matches(
        &moat_dir.join(PROFILE_EXPORT_FILE),
        metadata.profile_export_sha256.as_deref(),
        true,
    )
}

fn cache_file_matches(path: &Path, expected_sha256: Option<&str>, require_non_empty: bool) -> bool {
    match fs::symlink_metadata(path) {
        Ok(entry) if entry.file_type().is_file() => {}
        _ => return false,
    }
    fs::read(path).is_ok_and(|bytes| {
        (!require_non_empty || !bytes.is_empty())
            && expected_sha256.is_none_or(|expected| sha256_hex(&bytes) == expected)
    })
}

fn store_paths_available(profile_target: &Path, closure: &[u8]) -> bool {
    if fs::metadata(profile_target).is_err() {
        return false;
    }
    if closure.is_empty() {
        return true;
    }
    let Some(lines) = closure.strip_suffix(b"\n") else {
        return false;
    };
    if lines.is_empty() {
        return false;
    }
    lines.split(|byte| *byte == b'\n').all(|line| {
        line.first() == Some(&b'/') && fs::metadata(Path::new(OsStr::from_bytes(line))).is_ok()
    })
}

fn profile_root_matches(profile_root: &Path, profile_target: &Path) -> bool {
    match fs::symlink_metadata(profile_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {}
        _ => return false,
    }
    matches!(resolve_profile_target(profile_root), Ok(resolved) if resolved == profile_target)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn parse_args() -> Result<Config, String> {
    let mut arguments = env::args_os().skip(1);
    let mut watch_files_fingerprint: Option<String> = None;

    while let Some(argument) = arguments.next() {
        let flag = argument
            .to_str()
            .ok_or_else(|| format!("unrecognized argument '{}'", argument.to_string_lossy()))?;
        if flag != WATCH_FILES_FINGERPRINT_FLAG {
            return Err(format!("unrecognized argument '{flag}'"));
        }
        if watch_files_fingerprint.is_some() {
            return Err(format!("argument '{flag}' was provided more than once"));
        }
        let value = arguments
            .next()
            .ok_or_else(|| format!("argument '{flag}' requires a value"))?;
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
    })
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

struct CacheDigests {
    env_script: String,
    closure_paths: String,
    profile_export: String,
}

fn generate_cache(
    root: &Path,
    staging: &Path,
    watch_files_fingerprint: &str,
) -> Result<PathBuf, String> {
    let staging_profile = staging.join(PROFILE_ROOT_FILE);
    let env_script = staging.join(ENV_SCRIPT_FILE);
    let closure_paths = staging.join(CLOSURE_PATHS_FILE);
    let profile_export = staging.join(PROFILE_EXPORT_FILE);
    run_nix_print_dev_env(root, &staging_profile, &env_script)?;
    let profile_target = resolve_profile_target(&staging_profile)?;
    write_closure_paths(root, &profile_target, &closure_paths)?;
    export_profile_target(root, &profile_target, &profile_export)?;
    let digests = CacheDigests {
        env_script: hash_staged_file(&env_script, "environment script")?,
        closure_paths: hash_staged_file(&closure_paths, "closure path list")?,
        profile_export: hash_staged_file(&profile_export, "profile export")?,
    };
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
    staging_profile: &Path,
    env_script: &Path,
) -> Result<(), String> {
    let output_file = File::create(env_script).map_err(|error| {
        format!(
            "failed to create staged environment script '{}': {error}",
            env_script.display()
        )
    })?;
    let output = Command::new("nix")
        .arg("print-dev-env")
        .arg("--profile")
        .arg(staging_profile)
        .arg(".#moat")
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

fn write_metadata(
    metadata_path: &Path,
    watch_files_fingerprint: &str,
    profile_target: &Path,
    digests: &CacheDigests,
) -> Result<(), String> {
    let profile_target = profile_target.to_str().ok_or_else(|| {
        format!(
            "generated profile target '{}' is not valid UTF-8",
            profile_target.display()
        )
    })?;
    let contents = format!(
        "{FORMAT_VERSION_KEY}={CACHE_FORMAT_VERSION}\n{WATCH_FILES_FINGERPRINT_KEY}={watch_files_fingerprint}\n{PROFILE_TARGET_KEY}={profile_target}\n{ENV_SCRIPT_SHA256_KEY}={}\n{CLOSURE_PATHS_SHA256_KEY}={}\n{PROFILE_EXPORT_SHA256_KEY}={}\n",
        digests.env_script, digests.closure_paths, digests.profile_export
    );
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
