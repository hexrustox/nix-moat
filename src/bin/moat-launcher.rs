//! `moat-launcher` reuses or generates the moat devshell cache and starts `moat-server`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{
    Detail, Failure, MOAT_DIR,
    devshell_cache::{CachedEnvironment, DevshellCache, StagedCache},
    ensure_gitignore, ensure_moat_dir,
    evaluation_snapshot::{EvaluationSnapshot, NixSnapshotStore},
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    quote,
    watch_files::WatchFiles,
};

struct Config {
    moat_dev_shell_fingerprint: Option<String>,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: String,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli_line(env!("CARGO_BIN_NAME"));
            let _ = io::stderr().lock().write_all(rendered.as_bytes());
            ExitCode::from(failure.exit_code())
        }
    }
}

fn run() -> Result<(), Failure> {
    let config = parse_config()?;
    let watch_files = WatchFiles::new(&config.watch_files)?;
    let root =
        env::current_dir().map_err(|error| Failure::cannot("read", "project root").cause(error))?;
    let moat_dir = root.join(MOAT_DIR);
    ensure_moat_dir(&moat_dir)
        .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
    let gitignore = moat_dir.join(".gitignore");
    ensure_gitignore(&gitignore)
        .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;

    let cache = DevshellCache::new(&moat_dir);
    if let Some(cached) = cache.lookup(config.moat_dev_shell_fingerprint.as_deref())
        && restore_cached_environment(&root, &cached).is_ok()
    {
        return exec_server(&cached.env_script_path());
    }

    let staged = cache.stage()?;
    let snapshot = EvaluationSnapshot::create(
        &root,
        &watch_files,
        &config.moat_dev_shell_name,
        config.moat_dev_shell_fingerprint.as_deref(),
        staged.scratch_dir(),
        &NixSnapshotStore,
    )?;
    let profile_target =
        generate_cache(&root, snapshot.path(), &staged, &config.moat_dev_shell_name)?;
    cache.publish(
        staged,
        config.moat_dev_shell_fingerprint.as_deref(),
        &profile_target,
        |gc_root, target| register_gc_root(&root, gc_root, target),
    )?;
    exec_server(&cache.env_script_path())
}

fn restore_cached_environment(root: &Path, cached: &CachedEnvironment) -> Result<(), Failure> {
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
            return Err(
                Failure::cannot("restore", "moat devshell closure paths").cause(Detail::new(
                    format!(
                        "nix-store --realise did not restore {}",
                        still_missing.join(", ")
                    ),
                )),
            );
        }
    }

    let profile_target = cached.profile_target();
    let profile_missing = fs::metadata(profile_target).is_err();
    if profile_missing {
        import_profile_target(root, &cached.profile_export_path())?;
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

    let profile_root = cached.profile_root_path();
    let profile_root_is_current = cached.profile_root_matches();
    if closure_missing || profile_missing || !profile_root_is_current {
        register_gc_root(root, &profile_root, profile_target)?;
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
        moat_dev_shell_fingerprint: config.moat_dev_shell_fingerprint().map(str::to_owned),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
        moat_dev_shell_name: config.moat_dev_shell_name().to_owned(),
    })
}

fn generate_cache(
    root: &Path,
    snapshot: &Path,
    staged: &StagedCache,
    moat_dev_shell_name: &str,
) -> Result<PathBuf, Failure> {
    let env_script = staged.create_env_script()?;
    run_nix_print_dev_env(
        root,
        snapshot,
        &staged.profile_link_path(),
        env_script,
        moat_dev_shell_name,
    )?;
    let profile_target = staged.resolve_profile_target()?;
    let closure_paths = query_closure_paths(root, &profile_target)?;
    staged.write_closure_paths(&closure_paths)?;
    let profile_export = staged.create_profile_export()?;
    export_profile_target(root, &profile_target, &profile_export)?;
    Ok(profile_target)
}

fn run_nix_print_dev_env(
    root: &Path,
    snapshot: &Path,
    staging_profile: &Path,
    env_script: File,
    moat_dev_shell_name: &str,
) -> Result<(), Failure> {
    let mut installable = snapshot.as_os_str().to_owned();
    installable.push("#");
    installable.push(moat_dev_shell_name);
    let output = Command::new("nix")
        .arg("print-dev-env")
        .arg("--profile")
        .arg(staging_profile)
        .arg(installable)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(env_script))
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

fn query_closure_paths(root: &Path, profile_target: &Path) -> Result<Vec<PathBuf>, Failure> {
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
        closure.push(PathBuf::from(OsStr::from_bytes(line)));
    }
    Ok(closure)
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
    output_file: &File,
) -> Result<(), Failure> {
    let export_output = output_file.try_clone().map_err(|error| {
        Failure::cannot("duplicate", "staged profile export handle").cause(error)
    })?;
    let output = Command::new("nix-store")
        .arg("--export")
        .arg(profile_target)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(export_output))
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
    let export_length = output_file
        .metadata()
        .map_err(|error| Failure::cannot("inspect", "staged profile export").cause(error))?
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
