//! `moat-launcher` generates the moat devshell cache and starts `moat-server`.

use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

use nix_moat::{MOAT_DIR, ensure_gitignore, ensure_moat_dir};

const WATCH_FILES_FINGERPRINT_FLAG: &str = "--watch-files-fingerprint";
const CACHE_FORMAT_VERSION: &str = "1";
const ENV_SCRIPT_FILE: &str = "env.sh";
const CLOSURE_PATHS_FILE: &str = "closure-paths";
const PROFILE_EXPORT_FILE: &str = "profile.export";
const METADATA_FILE: &str = "metadata";
const PROFILE_ROOT_FILE: &str = "profile";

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

    let staging = StagingDir::create(&moat_dir)?;
    generate_cache(
        &root,
        &moat_dir,
        staging.path(),
        &config.watch_files_fingerprint,
    )?;
    publish_cache(&moat_dir, staging.path())?;
    drop(staging);
    exec_server(&moat_dir.join(ENV_SCRIPT_FILE))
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

fn generate_cache(
    root: &Path,
    moat_dir: &Path,
    staging: &Path,
    watch_files_fingerprint: &str,
) -> Result<(), String> {
    let staging_profile = staging.join("profile");
    let env_script = staging.join(ENV_SCRIPT_FILE);
    run_nix_print_dev_env(root, &staging_profile, &env_script)?;
    let profile_target = resolve_profile_target(&staging_profile)?;
    write_closure_paths(root, &profile_target, &staging.join(CLOSURE_PATHS_FILE))?;
    export_profile_target(root, &profile_target, &staging.join(PROFILE_EXPORT_FILE))?;
    register_gc_root(root, &moat_dir.join(PROFILE_ROOT_FILE), &profile_target)?;
    write_metadata(
        &staging.join(METADATA_FILE),
        watch_files_fingerprint,
        &profile_target,
    )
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
) -> Result<(), String> {
    let profile_target = profile_target.to_str().ok_or_else(|| {
        format!(
            "generated profile target '{}' is not valid UTF-8",
            profile_target.display()
        )
    })?;
    let contents = format!(
        "format-version={CACHE_FORMAT_VERSION}\nwatch-files-fingerprint={watch_files_fingerprint}\nprofile-target={profile_target}\n"
    );
    fs::write(metadata_path, contents).map_err(|error| {
        format!(
            "failed to write staged cache metadata '{}': {error}",
            metadata_path.display()
        )
    })
}

fn publish_cache(moat_dir: &Path, staging: &Path) -> Result<(), String> {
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

    for file in [
        ENV_SCRIPT_FILE,
        CLOSURE_PATHS_FILE,
        PROFILE_EXPORT_FILE,
        METADATA_FILE,
    ] {
        let destination = moat_dir.join(file);
        fs::rename(staging.join(file), &destination).map_err(|error| {
            format!(
                "failed to publish cache file '{}' to '{}': {error}",
                file,
                destination.display()
            )
        })?;
    }
    Ok(())
}

fn exec_server(env_script: &Path) -> Result<(), String> {
    let script = r#"
set -a
if ! source "$1"; then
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

fn command_failure(context: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("{context} ({})", output.status)
    } else {
        format!("{context}: {detail}")
    }
}
