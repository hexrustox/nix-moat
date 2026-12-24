//! `moat-launcher` reuses or generates the moat devshell cache and starts `moat-server`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{
    Detail, Failure, MOAT_DIR,
    devshell_cache::{
        CachedEnvironment, DevshellCache, ENV_SCRIPT_FILE, PROFILE_EXPORT_FILE, PROFILE_ROOT_FILE,
        StagedCache,
    },
    ensure_gitignore, ensure_moat_dir,
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    quote,
    watch_files::{normalize_watch_files, watch_files_fingerprint},
};
use serde::Deserialize;

struct Config {
    watch_files_fingerprint: Option<String>,
    watch_files: Vec<OsString>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli(env!("CARGO_BIN_NAME"));
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(rendered.as_bytes());
            if !rendered.ends_with('\n') {
                let _ = writeln!(stderr);
            }
            ExitCode::from(failure.exit_code())
        }
    }
}

fn run() -> Result<(), Failure> {
    let config = parse_config()?;
    let root =
        env::current_dir().map_err(|error| Failure::cannot("read", "project root").cause(error))?;
    let moat_dir = root.join(MOAT_DIR);
    ensure_moat_dir(&moat_dir)
        .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
    let gitignore = moat_dir.join(".gitignore");
    ensure_gitignore(&gitignore)
        .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;

    let cache = DevshellCache::new(&moat_dir);
    if let Some(cached) = cache.lookup(config.watch_files_fingerprint.as_deref())
        && restore_cached_environment(&root, &moat_dir, &cached).is_ok()
    {
        return exec_server(&moat_dir.join(ENV_SCRIPT_FILE));
    }

    let staged = cache.stage()?;
    let snapshot = prepare_evaluation_snapshot(&root, &config.watch_files, staged.path())?;
    if let Some(watch_files_fingerprint) = config.watch_files_fingerprint.as_deref() {
        verify_snapshot_fingerprint(&snapshot, watch_files_fingerprint, &config.watch_files)?;
    }
    let profile_target = generate_cache(
        &root,
        &snapshot,
        &staged,
        config.watch_files_fingerprint.as_deref(),
    )?;
    cache.publish(staged, |gc_root| {
        register_gc_root(&root, gc_root, &profile_target)
    })?;
    exec_server(&moat_dir.join(ENV_SCRIPT_FILE))
}

fn restore_cached_environment(
    root: &Path,
    moat_dir: &Path,
    cached: &CachedEnvironment,
) -> Result<(), Failure> {
    let missing_closure_paths: Vec<&Path> = cached
        .closure_paths()
        .iter()
        .filter(|path| fs::metadata(path).is_err())
        .map(PathBuf::as_path)
        .collect();
    let closure_missing = !missing_closure_paths.is_empty();
    if closure_missing {
        realize_closure_paths(root, &missing_closure_paths)?;
        let still_missing: Vec<String> = missing_closure_paths
            .iter()
            .filter(|path| fs::metadata(path).is_err())
            .map(|path| quote(path.display()))
            .collect();
        if !still_missing.is_empty() {
            return Err(Failure::cannot(
                "restore moat devshell closure paths",
                still_missing.join(", "),
            )
            .cause(Detail::new(
                "nix-store --realise did not restore every missing path",
            )));
        }
    }

    let profile_target = cached.profile_target();
    let profile_missing = fs::metadata(profile_target).is_err();
    if profile_missing {
        import_profile_target(root, &moat_dir.join(PROFILE_EXPORT_FILE))?;
        if fs::metadata(profile_target).is_err() {
            return Err(Failure::cannot(
                "restore moat devshell profile target",
                quote(profile_target.display()),
            )
            .cause(Detail::new(
                "nix-store --import did not create the profile target",
            )));
        }
    }

    let profile_root = moat_dir.join(PROFILE_ROOT_FILE);
    let profile_root_is_current = profile_root_matches(&profile_root, profile_target);
    if closure_missing || profile_missing || !profile_root_is_current {
        register_gc_root(root, &profile_root, profile_target)?;
        if !profile_root_matches(&profile_root, profile_target) {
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

fn profile_root_matches(profile_root: &Path, profile_target: &Path) -> bool {
    match fs::symlink_metadata(profile_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {}
        _ => return false,
    }
    matches!(resolve_profile_target(profile_root), Ok(resolved) if resolved == profile_target)
}

fn parse_config() -> Result<Config, Failure> {
    let value = env::var_os(LAUNCHER_CONFIG_ENV).ok_or_else(|| {
        Failure::invalid(format!("environment variable {LAUNCHER_CONFIG_ENV}"))
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    let config = LauncherConfig::parse(value.as_bytes())
        .map_err(|failure| failure.hint("enter the host devshell"))?;

    // SAFETY: The launcher is single-threaded during startup, so no other code
    // accesses the process environment concurrently.
    unsafe {
        env::remove_var(LAUNCHER_CONFIG_ENV);
    }

    Ok(Config {
        watch_files_fingerprint: config.watch_files_fingerprint().map(str::to_owned),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
    })
}

fn create_evaluation_snapshot(root: &Path) -> Result<PathBuf, Failure> {
    let output = Command::new("nix")
        .arg("flake")
        .arg("archive")
        .arg("--json")
        .arg("--no-update-lock-file")
        .arg(".")
        .current_dir(root)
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

fn prepare_evaluation_snapshot(
    root: &Path,
    watch_files: &[OsString],
    staging: &Path,
) -> Result<PathBuf, Failure> {
    let archived = create_evaluation_snapshot(root)?;
    let archived_metadata = fs::metadata(&archived).map_err(|error| {
        Failure::cannot("inspect evaluation snapshot", quote(archived.display())).cause(error)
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
                format!(
                    "{} to {}",
                    quote(source.display()),
                    quote(destination.display())
                ),
            )
            .cause(error)
        })?;
    } else if file_type.is_file() {
        fs::copy(source, destination).map_err(|error| {
            Failure::cannot(
                "copy evaluation snapshot file",
                format!(
                    "{} to {}",
                    quote(source.display()),
                    quote(destination.display())
                ),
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

fn import_evaluation_snapshot(root: &Path, staged: &Path) -> Result<PathBuf, Failure> {
    let output = Command::new("nix-store")
        .arg("--add")
        .arg(staged)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(
            Failure::cannot("import", "evaluation snapshot").command_failure("nix-store", &output)
        );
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

fn copy_watch_files_into_snapshot(
    root: &Path,
    snapshot: &Path,
    configured: &[OsString],
) -> Result<(), Failure> {
    for watch_file in normalize_watch_files(configured)? {
        copy_watch_file_into_snapshot(root, snapshot, watch_file)?;
    }
    Ok(())
}

fn copy_watch_file_into_snapshot(
    root: &Path,
    snapshot: &Path,
    watch_file: &OsStr,
) -> Result<(), Failure> {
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
            return Err(Failure::cannot("inspect watch file", quote(&display)).cause(error));
        }
    };
    if metadata.is_dir() {
        return Err(Failure::invalid(format!("watch file {}", quote(&display)))
            .cause(Detail::new("is a directory")));
    }
    if !metadata.is_file() {
        return Err(Failure::invalid(format!("watch file {}", quote(&display)))
            .cause(Detail::new("is not a regular file")));
    }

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
    match fs::copy(&source, &destination) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            remove_snapshot_watch_file(&destination, watch_file)
        }
        Err(error) => Err(Failure::cannot(
            "copy watch file",
            format!(
                "{} into evaluation snapshot {}",
                quote(&display),
                quote(snapshot.display())
            ),
        )
        .cause(error)),
    }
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

fn verify_snapshot_fingerprint(
    snapshot: &Path,
    expected_fingerprint: &str,
    watch_files: &[OsString],
) -> Result<(), Failure> {
    let fingerprint = watch_files_fingerprint(snapshot, watch_files)
        .map_err(|failure| {
            Failure::cannot("fingerprint evaluation snapshot", quote(snapshot.display()))
                .cause(failure)
        })?
        .ok_or_else(|| {
            Failure::invalid(format!("evaluation snapshot {}", quote(snapshot.display()))).cause(
                Detail::new(format!(
                    "watch-files fingerprint mismatch: expected {expected_fingerprint}, found none; moat-server was not started"
                )),
            )
        })?;
    if fingerprint != expected_fingerprint {
        return Err(
            Failure::invalid(format!("evaluation snapshot {}", quote(snapshot.display()))).cause(
                Detail::new(format!(
                    "watch-files fingerprint mismatch: expected {expected_fingerprint}, found {fingerprint}; moat-server was not started"
                )),
            ),
        );
    }
    Ok(())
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

fn generate_cache(
    root: &Path,
    snapshot: &Path,
    staged: &StagedCache,
    watch_files_fingerprint: Option<&str>,
) -> Result<PathBuf, Failure> {
    let staging_profile = staged.profile_root_path();
    let env_script = staged.env_script_path();
    let closure_paths = staged.closure_paths_path();
    let profile_export = staged.profile_export_path();
    run_nix_print_dev_env(root, snapshot, &staging_profile, &env_script)?;
    let profile_target = resolve_profile_target(&staging_profile)?;
    write_closure_paths(root, &profile_target, &closure_paths)?;
    export_profile_target(root, &profile_target, &profile_export)?;
    staged.write_metadata(watch_files_fingerprint, &profile_target)?;
    Ok(profile_target)
}

fn run_nix_print_dev_env(
    root: &Path,
    snapshot: &Path,
    staging_profile: &Path,
    env_script: &Path,
) -> Result<(), Failure> {
    let output_file = File::create(env_script).map_err(|error| {
        Failure::cannot(
            "create staged environment script",
            quote(env_script.display()),
        )
        .cause(error)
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
        .map_err(|error| spawn_failure("nix", error))?;
    if !output.status.success() {
        return Err(
            Failure::cannot("regenerate", "moat devshell cache").command_failure("nix", &output)
        );
    }
    Ok(())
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

fn write_closure_paths(
    root: &Path,
    profile_target: &Path,
    output_path: &Path,
) -> Result<(), Failure> {
    let output = Command::new("nix-store")
        .arg("--query")
        .arg("--requisites")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "query moat devshell closure",
            quote(profile_target.display()),
        )
        .command_failure("nix-store", &output));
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
        Failure::cannot(
            "write staged closure path list",
            quote(output_path.display()),
        )
        .cause(error)
    })
}

fn realize_closure_paths(root: &Path, paths: &[&Path]) -> Result<(), Failure> {
    let output = Command::new("nix-store")
        .arg("--realise")
        .args(paths)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot("restore", "moat devshell closure paths")
            .command_failure("nix-store", &output));
    }
    Ok(())
}

fn import_profile_target(root: &Path, profile_export: &Path) -> Result<(), Failure> {
    let input = File::open(profile_export).map_err(|error| {
        Failure::cannot(
            "open cached profile export",
            quote(profile_export.display()),
        )
        .cause(error)
    })?;
    let output = Command::new("nix-store")
        .arg("--import")
        .current_dir(root)
        .stdin(Stdio::from(input))
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot("import", "moat devshell profile")
            .command_failure("nix-store", &output));
    }
    Ok(())
}

fn export_profile_target(
    root: &Path,
    profile_target: &Path,
    output_path: &Path,
) -> Result<(), Failure> {
    let output_file = File::create(output_path).map_err(|error| {
        Failure::cannot("create staged profile export", quote(output_path.display())).cause(error)
    })?;
    let output = Command::new("nix-store")
        .arg("--export")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(output_file))
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(Failure::cannot(
            "export moat devshell profile",
            quote(profile_target.display()),
        )
        .command_failure("nix-store", &output));
    }
    let export_length = fs::metadata(output_path)
        .map_err(|error| {
            Failure::cannot(
                "inspect staged profile export",
                quote(output_path.display()),
            )
            .cause(error)
        })?
        .len();
    if export_length == 0 {
        return Err(Failure::cannot(
            "export moat devshell profile",
            quote(profile_target.display()),
        )
        .cause(Detail::new("nix-store --export produced an empty export")));
    }
    Ok(())
}

fn register_gc_root(root: &Path, gc_root: &Path, profile_target: &Path) -> Result<(), Failure> {
    clear_existing_gc_root(gc_root)?;
    let output = Command::new("nix-store")
        .arg("--add-root")
        .arg(gc_root)
        .arg("--realise")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| spawn_failure("nix-store", error))?;
    if !output.status.success() {
        return Err(
            Failure::cannot("register moat devshell GC root", quote(gc_root.display()))
                .command_failure("nix-store", &output),
        );
    }
    Ok(())
}

fn clear_existing_gc_root(gc_root: &Path) -> Result<(), Failure> {
    let result = match fs::symlink_metadata(gc_root) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(gc_root),
        Ok(_) => fs::remove_file(gc_root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => Err(error),
    };
    result.map_err(|error| {
        Failure::cannot(
            "clear existing moat devshell GC root",
            quote(gc_root.display()),
        )
        .cause(error)
    })
}

fn exec_server(env_script: &Path) -> Result<(), Failure> {
    let script = r#"
set -a
if source "$1"; then
  :
else
  status=$?
  case "$1" in
    *"'"*) source_path="\"$1\"" ;;
    *) source_path="'$1'" ;;
  esac
  printf 'moat-launcher: cannot source moat devshell environment %s: exited with status %s\n' "$source_path" "$status" >&2
  exit "$status"
fi
set +a
while IFS= read -r line; do
  export -f "${line##* }" || exit $?
done < <(declare -F)
if ! command -v moat-server >/dev/null 2>&1; then
  printf "moat-launcher: invalid moat devshell environment: 'moat-server' was not found after sourcing the moat devshell environment\n" >&2
  printf "moat-launcher: hint: delete '.nix-moat' to regenerate the moat devshell cache\n" >&2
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
    Err(spawn_failure("bash", error))
}

fn spawn_failure(program: &str, error: io::Error) -> Failure {
    Failure::cannot("run", quote(program)).cause(error)
}
