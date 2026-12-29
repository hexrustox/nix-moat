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
    devshell_cache::{DevshellCache, NixDevshellStore, StagedCache},
    devshell_name::MoatDevShellSelector,
    ensure_gitignore, ensure_moat_dir,
    evaluation_snapshot::{EvaluationSnapshot, NixSnapshotStore},
    launcher_config::{LAUNCHER_CONFIG_ENV, LauncherConfig},
    moat_dev_shell_fingerprint::MoatDevShellFingerprint,
    quote, spawn_failure,
    startup_handshake::notify_launcher_state,
    take_env_var,
    watch_files::WatchFiles,
};

const SERVER_PATH_ENV: &str = "NIX_MOAT_SERVER_PATH";
const DEFAULT_SERVER_PATH: &str = "/bin/moat-server";
const GENERATING_CACHE_STATE: &str = "generating moat devshell cache";
const INTERNAL_PUBLISH_FD: i32 = 9;
const INTERNAL_PUBLISH_TOKEN: &[u8] = b"nix-moat-internal-publish-runtime-wrappers\n";

struct Config {
    moat_dev_shell_fingerprint: MoatDevShellFingerprint,
    watch_files: Vec<OsString>,
    moat_dev_shell_name: MoatDevShellSelector,
}

fn main() -> ExitCode {
    let result = if internal_publish_requested() {
        publish_runtime_wrappers()
    } else {
        run()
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

fn publish_runtime_wrappers() -> Result<(), Failure> {
    let project_root = env::args_os().nth(1).map(PathBuf::from).ok_or_else(|| {
        Failure::cannot("publish", "runtime command wrappers")
            .cause(Detail::new("missing project root argument"))
    })?;
    runtime_command_wrappers::publish(&project_root)
}

fn run() -> Result<(), Failure> {
    let config = parse_config()?;
    let server_path = configured_server_path();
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
    let store = NixDevshellStore::new(&root);
    if let Some(usable) = cache.restore(&config.moat_dev_shell_fingerprint, &store) {
        return exec_server(usable.env_script_path(), &server_path, &root);
    }

    notify_launcher_state(GENERATING_CACHE_STATE);
    let staged = cache.stage()?;
    let snapshot = EvaluationSnapshot::create(
        &root,
        &watch_files,
        config.moat_dev_shell_name.as_str(),
        &config.moat_dev_shell_fingerprint,
        staged.scratch_dir(),
        &NixSnapshotStore,
    )?;
    let profile_target =
        generate_cache(&root, snapshot.path(), &staged, &config.moat_dev_shell_name)?;
    let usable = cache.publish(
        staged,
        &config.moat_dev_shell_fingerprint,
        &profile_target,
        &store,
    )?;
    exec_server(usable.env_script_path(), &server_path, &root)
}

fn configured_server_path() -> OsString {
    select_server_path(take_env_var(SERVER_PATH_ENV))
}

fn select_server_path(configured: Option<OsString>) -> OsString {
    configured.unwrap_or_else(|| OsString::from(DEFAULT_SERVER_PATH))
}

fn parse_config() -> Result<Config, Failure> {
    let value = take_env_var(LAUNCHER_CONFIG_ENV).ok_or_else(|| {
        Failure::invalid(format!("environment variable {LAUNCHER_CONFIG_ENV}"))
            .cause(Detail::new("value is not set"))
            .hint("enter the host devshell")
    })?;
    let config = LauncherConfig::parse(value.as_bytes())
        .map_err(|failure| failure.hint("enter the host devshell"))?;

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

fn exec_server(env_script: &Path, server_path: &OsStr, project_root: &Path) -> Result<(), Failure> {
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
        .arg(launcher_path);
    // SAFETY: the child callback only invokes async-signal-safe dup2 and fcntl
    // on descriptors created before fork, then returns any OS error to exec.
    unsafe {
        command.pre_exec(move || configure_internal_publish_handoff(handoff_fd));
    }
    let error = command.exec();
    Err(spawn_failure("bash", error))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::select_server_path;

    #[test]
    fn unset_server_path_defaults_to_bin_moat_server() {
        assert_eq!(
            select_server_path(None),
            OsString::from("/bin/moat-server"),
            "an unset server path should default to /bin/moat-server"
        );
    }

    #[test]
    fn configured_server_path_replaces_bin_moat_server() {
        assert_eq!(
            select_server_path(Some(OsString::from("/tmp/fake moat-server"))),
            OsString::from("/tmp/fake moat-server"),
            "a configured server path should be used instead of /bin/moat-server"
        );
    }
}
