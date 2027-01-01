//! `moat-launcher` reuses or generates the moat devshell cache and starts `moat-server`.

#[path = "moat-launcher/runtime_command_wrappers.rs"]
mod runtime_command_wrappers;

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_moat::{
    Detail, Failure, MOAT_DIR,
    devshell_cache::{DevshellCache, NixDevshellStore, StagedCache, UsableEnvironment},
    devshell_name::MoatDevShellSelector,
    ensure_gitignore, ensure_moat_dir,
    environment_snapshot::EnvironmentSnapshot,
    evaluation_snapshot::{EvaluationSnapshot, NixSnapshotStore},
    launcher_config::LauncherConfig,
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    owned_environment::{
        BASE_ENVIRONMENT_ENV, HOST_DEVSHELL_HINT, LOADED_DEVSHELL_FINGERPRINT_ENV,
        OWNERSHIP_MANIFEST, OwnedEnvironment, OwnedVariable, Owner, PresenceFailure,
    },
    quote, spawn_failure,
    startup_handshake::notify_launcher_state,
    watch_files::WatchFiles,
};

const DEFAULT_SERVER_PATH: &str = "/bin/moat-server";
const GENERATING_CACHE_STATE: &str = "generating moat devshell cache";
const CACHE_PREPARATION_ARG: &str = "--prepare-cache";
const INTERNAL_PUBLISH_FD: i32 = 9;
const INTERNAL_PUBLISH_TOKEN: &[u8] = b"nix-moat-internal-publish-runtime-wrappers\n";

struct Config {
    moat_dev_shell_fingerprint: MoatDevShellFingerprint,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: MoatDevShellSelector,
}

fn main() -> ExitCode {
    let environment = OwnedEnvironment::capture(Owner::MoatLauncher);
    let result = if internal_publish_requested() {
        publish_runtime_wrappers(&environment)
    } else {
        match launch_request() {
            LaunchRequest::PrepareCache(project_root) => {
                prepare_cache_only(project_root.as_deref())
            }
            LaunchRequest::Run => run(&environment),
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let rendered = failure.render_cli_line(env!("CARGO_BIN_NAME"));
            let _ = io::stderr().lock().write_all(&rendered);
            ExitCode::from(failure.exit_code())
        }
    }
}

enum LaunchRequest {
    Run,
    PrepareCache(Option<PathBuf>),
}

fn launch_request() -> LaunchRequest {
    let mut arguments = env::args_os().skip(1);
    let Some(first) = arguments.next() else {
        return LaunchRequest::Run;
    };
    let is_prepare = first == CACHE_PREPARATION_ARG
        || first == "prepare-cache"
        || first == "--cache-preparation";
    if !is_prepare {
        return LaunchRequest::Run;
    }
    LaunchRequest::PrepareCache(arguments.next().map(PathBuf::from))
}

fn internal_publish_requested() -> bool {
    // SAFETY: zero-initialized `libc::stat` is valid plain data for fstat to fill.
    let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `INTERNAL_PUBLISH_FD` is only inspected through fstat; a closed or
    // unrelated descriptor leaves the launcher in its normal server-start path.
    let stat_result = unsafe { libc::fstat(INTERNAL_PUBLISH_FD, &raw mut metadata) };
    if stat_result != 0 || metadata.st_mode & libc::S_IFMT != libc::S_IFIFO {
        return false;
    }
    let mut poll_descriptor = libc::pollfd {
        fd: INTERNAL_PUBLISH_FD,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll_descriptor` is a valid initialized `pollfd` with a zero timeout,
    // so this never blocks normal startup when the handoff pipe is absent.
    let ready = unsafe { libc::poll(&raw mut poll_descriptor, 1, 0) };
    if ready <= 0 || poll_descriptor.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
        return false;
    }
    let mut buffer = [0u8; 64];
    // SAFETY: `buffer` is writable for its full length and `INTERNAL_PUBLISH_FD`
    // was confirmed open and readable by fstat and poll.
    let read = unsafe {
        libc::read(
            INTERNAL_PUBLISH_FD,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let Ok(read) = usize::try_from(read) else {
        return false;
    };
    read == INTERNAL_PUBLISH_TOKEN.len() && &buffer[..read] == INTERNAL_PUBLISH_TOKEN
}

fn publish_runtime_wrappers(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let project_root = env::args_os().nth(1).map(PathBuf::from).ok_or_else(|| {
        Failure::cannot("publish", "runtime command wrappers")
            .cause(Detail::new("missing project root argument"))
    })?;
    runtime_command_wrappers::publish(&project_root, environment)
}

fn run(environment: &OwnedEnvironment) -> Result<(), Failure> {
    let base_environment = capture_base_environment();
    let root =
        env::current_dir().map_err(|error| Failure::cannot("read", "project root").cause(error))?;
    let config = parse_config(&root)?;
    let server_path = configured_server_path(environment)?;
    let usable = prepare_cache(&root, &config)?;
    exec_server(
        usable.env_script_path(),
        &server_path,
        &root,
        &config.moat_dev_shell_fingerprint,
        &base_environment,
    )
}

fn prepare_cache_only(project_root: Option<&Path>) -> Result<(), Failure> {
    let root = match project_root {
        Some(root) => root.to_path_buf(),
        None => env::current_dir()
            .map_err(|error| Failure::cannot("read", "project root").cause(error))?,
    };
    let config = parse_config(&root)?;
    prepare_cache(&root, &config).map(|_usable| ())
}

fn capture_base_environment() -> EnvironmentSnapshot {
    EnvironmentSnapshot::capture_filtered(|key| {
        !OWNERSHIP_MANIFEST
            .iter()
            .any(|entry| entry.variable().name().as_bytes() == key.as_bytes())
    })
}

fn prepare_cache(root: &Path, config: &Config) -> Result<UsableEnvironment, Failure> {
    let watch_files = WatchFiles::new(&config.watch_files)?;
    let moat_dir = root.join(MOAT_DIR);
    ensure_moat_dir(&moat_dir)
        .map_err(|error| Failure::cannot("prepare", quote(moat_dir.display())).cause(error))?;
    let gitignore = moat_dir.join(".gitignore");
    ensure_gitignore(&gitignore)
        .map_err(|error| Failure::cannot("prepare", quote(gitignore.display())).cause(error))?;

    let cache = DevshellCache::new(&moat_dir);
    let store = NixDevshellStore::new(root);
    if let Some(usable) = cache.restore(&config.moat_dev_shell_fingerprint, &store) {
        return Ok(usable);
    }

    notify_launcher_state(GENERATING_CACHE_STATE);
    let staged = cache.stage()?;
    let snapshot = EvaluationSnapshot::create(
        root,
        &watch_files,
        &config.moat_dev_shell_fingerprint,
        staged.scratch_dir(),
        &NixSnapshotStore,
    )?;
    let profile_target =
        generate_cache(root, snapshot.path(), &staged, &config.moat_dev_shell_name)?;
    cache.publish(
        staged,
        &config.moat_dev_shell_fingerprint,
        &profile_target,
        &store,
    )
}

fn configured_server_path(environment: &OwnedEnvironment) -> Result<OsString, Failure> {
    environment
        .default_when_unset(OwnedVariable::ServerPath, OsStr::new(DEFAULT_SERVER_PATH))
        .map_err(PresenceFailure::into_failure)
}

fn parse_config(root: &Path) -> Result<Config, Failure> {
    let config = LauncherConfig::load(root).map_err(|failure| failure.hint(HOST_DEVSHELL_HINT))?;

    Ok(Config {
        moat_dev_shell_fingerprint: config.moat_dev_shell_fingerprint().clone(),
        watch_files: config.watch_files().iter().map(OsString::from).collect(),
        moat_dev_shell_name: config.moat_dev_shell_selector().clone(),
    })
}

fn generate_cache(
    root: &Path,
    snapshot: &Path,
    staged: &StagedCache,
    moat_dev_shell_name: &MoatDevShellSelector,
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
    moat_dev_shell_name: &MoatDevShellSelector,
) -> Result<(), Failure> {
    let installable = moat_dev_shell_name.installable(snapshot);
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
        .cause(Detail::new("'nix-store --export' produced an empty export")));
    }
    Ok(())
}

fn configure_internal_publish_handoff(handoff_fd: i32) -> io::Result<()> {
    // SAFETY: `handoff_fd` is an open owned read end in the forked child.
    let duplicated = unsafe { libc::dup2(handoff_fd, INTERNAL_PUBLISH_FD) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl reads the descriptor flags of the newly duplicated fd.
    let flags = unsafe { libc::fcntl(INTERNAL_PUBLISH_FD, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl clears FD_CLOEXEC so bash and the internal launcher
    // invocation inherit the handoff pipe on the fixed descriptor.
    let cleared = unsafe {
        libc::fcntl(
            INTERNAL_PUBLISH_FD,
            libc::F_SETFD,
            flags & !libc::FD_CLOEXEC,
        )
    };
    if cleared < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn exec_server(
    env_script: &Path,
    server_path: &OsStr,
    project_root: &Path,
    loaded_fingerprint: &MoatDevShellFingerprint,
    base_environment: &EnvironmentSnapshot,
) -> Result<(), Failure> {
    let loaded_fingerprint = serde_json::to_string(loaded_fingerprint)
        .map_err(|error| Failure::cannot("encode", "moat devshell fingerprint").cause(error))?;
    let base_environment = base_environment
        .encode()
        .map_err(|error| Failure::cannot("encode", "base environment snapshot").cause(error))?;
    let launcher_path = env::current_exe()
        .map_err(|error| Failure::cannot("locate", "moat-launcher executable").cause(error))?;
    let (reader, mut writer) = io::pipe().map_err(|error| {
        Failure::cannot("prepare", "runtime command wrapper publication handoff").cause(error)
    })?;
    writer.write_all(INTERNAL_PUBLISH_TOKEN).map_err(|error| {
        Failure::cannot("prepare", "runtime command wrapper publication handoff").cause(error)
    })?;
    drop(writer);
    let handoff_fd = reader.as_raw_fd();
    let mut script = String::from(
        r#"
__nix_moat_server_path=$2
__nix_moat_project_root=$3
__nix_moat_launcher_path=$4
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
"$__nix_moat_launcher_path" "$__nix_moat_project_root"
__nix_moat_publish_status=$?
if [ "$__nix_moat_publish_status" -ne 0 ]; then
  exit "$__nix_moat_publish_status"
fi
"#,
    );
    script.push_str("unset");
    for variable in Owner::MoatLauncher.owned_variables() {
        script.push(' ');
        script.push_str(variable.name());
    }
    script.push('\n');
    script.push_str("exec ");
    script.push_str(&INTERNAL_PUBLISH_FD.to_string());
    script.push_str("<&-\n");
    script.push_str(
        r#"while IFS= read -r line; do
  export -f "${line##* }" || exit $?
done < <(declare -F)
exec "$__nix_moat_server_path"
"#,
    );
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .arg("moat-launcher")
        .arg(env_script)
        .arg(server_path)
        .arg(project_root)
        .arg(launcher_path)
        .env(LOADED_DEVSHELL_FINGERPRINT_ENV, loaded_fingerprint)
        .env(BASE_ENVIRONMENT_ENV, base_environment);
    // SAFETY: the child callback only invokes async-signal-safe dup2 and fcntl
    // on descriptors created before fork, then returns any OS error to exec.
    unsafe {
        command.pre_exec(move || configure_internal_publish_handoff(handoff_fd));
    }
    let error = command.exec();
    Err(spawn_failure("bash", error))
}
