//! Black-box integration tests for the compiled `moat-ctl` lifecycle binary.
//!
//! Each test runs `moat-ctl` in a temporary project root with fake `podman` and
//! `nix-store` executables first on `PATH`, recording every invocation in logs.

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nix_moat::startup_handshake::{
    STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, STARTUP_SOCKET_PATH,
};

mod common;

use common::{
    expected_moat_dev_shell_fingerprint, launcher_config_json_with_devshell_name, sha256_hex,
};

const SERVER_READY_TOKEN: &[u8] = b"nix-moat:server-ready:v1\n";
const MOAT_CTL_BIN: &str = env!("CARGO_BIN_EXE_moat-ctl");
const IMAGE_REF: &str = "nix-moat:test-image";
const IMAGE_PATH: &str = "/nix/store/11111111111111111111111111111111-nix-moat-image";
const IMAGE_DRV: &str = "/nix/store/22222222222222222222222222222222-nix-moat-image.drv";
const MOAT_DEV_SHELL_FINGERPRINT_LABEL: &str = "nix-moat.moat-devshell-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";
const EMPTY_MOAT_DEV_SHELL_FINGERPRINT: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const EMPTY_OPTIONS_FINGERPRINT: &str =
    "df3f619804a92fdb4057192dc43dd748ea778adc52bc498ce80524c014b81119";

fn launcher_config_json(fingerprint: Option<&str>, watch_files: &[&str]) -> String {
    launcher_config_json_with_devshell_name("moat", fingerprint, watch_files)
}

struct Workspace {
    root: PathBuf,
    fake_bin: PathBuf,
    state_dir: PathBuf,
    podman_log: PathBuf,
    nix_store_log: PathBuf,
    podman_env_log: PathBuf,
    nix_store_env_log: PathBuf,
    auto_handshake: Arc<AtomicBool>,
    stop_watcher: Arc<AtomicBool>,
    watcher: Option<thread::JoinHandle<()>>,
}

impl Workspace {
    fn new() -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

        let base = env::temp_dir();
        for _ in 0..1_000 {
            let id = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!("nix-moat-ctl-test-{}-{id}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => {
                    fs::set_permissions(&root, Permissions::from_mode(0o700))
                        .expect("test workspace should be chmod-able");
                    let fake_bin = root.join("fake-bin");
                    fs::create_dir(&fake_bin).expect("fake bin directory should be writable");
                    let state_dir = root.join("podman-state");
                    fs::create_dir(&state_dir).expect("podman state directory should be writable");
                    let podman_log = root.join("podman.log");
                    let nix_store_log = root.join("nix-store.log");
                    let podman_env_log = root.join("podman-env.log");
                    let nix_store_env_log = root.join("nix-store-env.log");
                    for path in [
                        &podman_log,
                        &nix_store_log,
                        &podman_env_log,
                        &nix_store_env_log,
                    ] {
                        fs::write(path, "").expect("test log should be creatable");
                    }
                    write_script(&fake_bin, "podman", FAKE_PODMAN_SCRIPT);
                    write_script(&fake_bin, "nix-store", fake_nix_store_script());
                    let auto_handshake = Arc::new(AtomicBool::new(true));
                    let stop_watcher = Arc::new(AtomicBool::new(false));
                    let watcher_root = root.clone();
                    let watcher_auto = Arc::clone(&auto_handshake);
                    let watcher_stop = Arc::clone(&stop_watcher);
                    let watcher = thread::spawn(move || {
                        watch_startup_sockets(&watcher_root, &watcher_auto, &watcher_stop);
                    });
                    return Self {
                        root,
                        fake_bin,
                        state_dir,
                        podman_log,
                        nix_store_log,
                        podman_env_log,
                        nix_store_env_log,
                        auto_handshake,
                        stop_watcher,
                        watcher: Some(watcher),
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    panic!("failed to create test workspace under {base:?}: {error}");
                }
            }
        }
        panic!("failed to create unique test workspace under {base:?}");
    }

    fn create_project(&self, name: &str) -> PathBuf {
        let project = self.root.join(name);
        fs::create_dir(&project)
            .unwrap_or_else(|error| panic!("project {project:?} should be creatable: {error}"));
        fs::write(project.join("flake.nix"), "{}\n")
            .unwrap_or_else(|error| panic!("flake.nix in {project:?} should be writable: {error}"));
        fs::canonicalize(&project).expect("project root should canonicalize")
    }

    fn command(&self, cwd: &Path) -> Command {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[])
    }

    fn command_with_config(
        &self,
        cwd: &Path,
        image_ref: &str,
        image_path: &str,
        image_drv: &str,
        watch_files: &[&str],
        podman_create_options: &[&str],
    ) -> Command {
        let mut command = self.base_command(cwd);
        command.env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json(
                image_ref,
                image_path,
                image_drv,
                watch_files,
                podman_create_options,
            ),
        );
        command
    }

    fn command_with_moat_devshell_name(&self, cwd: &Path, moat_dev_shell_name: &str) -> Command {
        self.command_with_moat_devshell_name_and_watch_files(cwd, moat_dev_shell_name, &[])
    }

    fn command_with_moat_devshell_name_and_watch_files(
        &self,
        cwd: &Path,
        moat_dev_shell_name: &str,
        watch_files: &[&str],
    ) -> Command {
        let mut command = self.base_command(cwd);
        command.env(
            "NIX_MOAT_CTL_CONFIG",
            ctl_config_json_with_name(
                moat_dev_shell_name,
                IMAGE_REF,
                IMAGE_PATH,
                IMAGE_DRV,
                watch_files,
                &[],
            ),
        );
        command
    }

    fn base_command(&self, cwd: &Path) -> Command {
        self.base_command_with_program(Path::new(MOAT_CTL_BIN), cwd)
    }

    fn base_command_with_program(&self, program: &Path, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env("FAKE_PODMAN_STATE", &self.state_dir)
            .env("FAKE_PODMAN_LOG", &self.podman_log)
            .env("FAKE_NIX_STORE_LOG", &self.nix_store_log)
            .env("FAKE_PODMAN_ENV_LOG", &self.podman_env_log)
            .env("FAKE_NIX_STORE_ENV_LOG", &self.nix_store_env_log)
            .env_remove("NIX_MOAT_LAUNCHER_CONFIG")
            .env_remove("NIX_MOAT_CTL_CONFIG");
        let mut paths = vec![self.fake_bin.clone()];
        if let Some(path) = env::var_os("PATH") {
            paths.extend(env::split_paths(&path));
        }
        command.env(
            "PATH",
            env::join_paths(paths).expect("test PATH should be joinable"),
        );
        command
    }

    fn command_with_watch_files(&self, cwd: &Path, watch_files: &[&str]) -> Command {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, &[])
    }

    fn command_with_podman_create_options(&self, cwd: &Path, options: &[&str]) -> Command {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], options)
    }

    fn command_with_watch_files_and_options(
        &self,
        cwd: &Path,
        watch_files: &[&str],
        options: &[&str],
    ) -> Command {
        self.command_with_config(cwd, IMAGE_REF, IMAGE_PATH, IMAGE_DRV, watch_files, options)
    }

    fn clear_logs(&self) {
        for path in [
            &self.podman_log,
            &self.nix_store_log,
            &self.podman_env_log,
            &self.nix_store_env_log,
        ] {
            fs::write(path, "").expect("test log should be truncatable");
        }
    }

    fn podman_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.podman_log).expect("podman log should be readable"))
    }

    fn nix_store_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.nix_store_log).expect("nix-store log should be readable"))
    }

    fn assert_children_did_not_inherit_ctl_config(&self, context: &str) {
        for (process, path) in [
            ("podman", &self.podman_env_log),
            ("nix-store", &self.nix_store_env_log),
        ] {
            let contents = fs::read_to_string(path).unwrap_or_else(|error| {
                panic!("{context}: {process} env log should be readable: {error}")
            });
            assert!(
                !contents.is_empty(),
                "{context}: {process} should have been invoked and recorded its environment"
            );
            for line in contents.lines() {
                assert_eq!(
                    line, "ctl-config=<unset>",
                    "{context}: {process} must not inherit NIX_MOAT_CTL_CONFIG; actual log: {contents:?}"
                );
            }
        }
    }

    fn disable_auto_handshake(&self) {
        self.auto_handshake.store(false, Ordering::Relaxed);
    }

    fn set_container_running(&self, name: &str, running: bool) {
        let container = self.state_dir.join(name);
        fs::create_dir_all(&container).expect("fake container directory should be creatable");
        let value = if running { "true\n" } else { "false\n" };
        fs::write(container.join("running"), value).expect("fake running state should be writable");
    }

    fn set_container_label_for(&self, name: &str, label: &str, value: &str) {
        let container = self.state_dir.join(name);
        fs::create_dir_all(&container).expect("fake container directory should be creatable");
        fs::write(
            container.join(format!("label.{label}")),
            format!("{value}\n"),
        )
        .expect("fake label state should be writable");
    }

    fn set_container_label(&self, name: &str, value: &str) {
        self.set_container_label_for(name, MOAT_DEV_SHELL_FINGERPRINT_LABEL, value);
    }

    fn set_options_fingerprint(&self, name: &str, value: &str) {
        self.set_container_label_for(name, OPTIONS_FINGERPRINT_LABEL, value);
    }

    fn set_current_container(&self, name: &str, running: bool, moat_dev_shell_fingerprint: &str) {
        self.set_running_with_labels(
            name,
            running,
            moat_dev_shell_fingerprint,
            EMPTY_OPTIONS_FINGERPRINT,
        );
    }

    fn set_running_with_labels(
        &self,
        name: &str,
        running: bool,
        moat_dev_shell_fingerprint: &str,
        options_fingerprint: &str,
    ) {
        self.set_container_running(name, running);
        self.set_container_label(name, moat_dev_shell_fingerprint);
        self.set_options_fingerprint(name, options_fingerprint);
    }

    fn container_label(&self, name: &str) -> Option<String> {
        self.container_label_for(name, MOAT_DEV_SHELL_FINGERPRINT_LABEL)
    }

    fn container_options_fingerprint(&self, name: &str) -> Option<String> {
        self.container_label_for(name, OPTIONS_FINGERPRINT_LABEL)
    }

    fn container_label_for(&self, name: &str, label: &str) -> Option<String> {
        fs::read_to_string(self.state_dir.join(name).join(format!("label.{label}")))
            .ok()
            .map(|value| value.trim().to_owned())
    }

    fn container_env(&self, name: &str, key: &str) -> Option<String> {
        fs::read_to_string(self.state_dir.join(name).join(format!("env.{key}")))
            .ok()
            .map(|value| value.strip_suffix('\n').unwrap_or(&value).to_owned())
    }

    fn container_running(&self, name: &str) -> bool {
        let path = self.state_dir.join(name).join("running");
        fs::read_to_string(path).expect("fake running state should be readable") == "true\n"
    }

    fn container_exists(&self, name: &str) -> bool {
        self.state_dir.join(name).is_dir()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn watch_startup_sockets(root: &Path, auto_handshake: &AtomicBool, stop: &AtomicBool) {
    let mut notified = HashSet::new();
    while !stop.load(Ordering::Relaxed) {
        if auto_handshake.load(Ordering::Relaxed) {
            let mut sockets = HashSet::new();
            collect_startup_sockets(root, &mut sockets);
            for socket in &sockets {
                if notified.contains(socket) {
                    continue;
                }
                if let Ok(mut stream) = connect_startup_socket(socket)
                    && stream.write_all(SERVER_READY_TOKEN).is_ok()
                {
                    notified.insert(socket.clone());
                }
            }
            notified.retain(|socket| sockets.contains(socket));
        } else {
            notified.clear();
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn connect_startup_socket(socket: &Path) -> std::io::Result<UnixStream> {
    let project_root = socket
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no project root"))?;
    let directory = File::open(project_root)?;
    let path = format!(
        "/proc/self/fd/{}/.nix-moat/startup.sock",
        directory.as_raw_fd()
    );
    UnixStream::connect(path)
}

fn collect_startup_sockets(directory: &Path, sockets: &mut HashSet<PathBuf>) {
    let socket = directory.join(STARTUP_SOCKET_PATH);
    if fs::symlink_metadata(&socket).is_ok() {
        sockets.insert(socket);
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == ".nix-moat") {
            continue;
        }
        collect_startup_sockets(&path, sockets);
    }
}

fn shell_path() -> PathBuf {
    if let Some(paths) = env::var_os("PATH") {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join("sh");
            if let Ok(metadata) = fs::metadata(&candidate)
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return fs::canonicalize(&candidate).unwrap_or(candidate);
            }
        }
    }
    PathBuf::from("/bin/sh")
}

fn write_script(directory: &Path, name: &str, body: &str) {
    let path = directory.join(name);
    let script = format!("#!{}\n{body}\n", shell_path().display());
    fs::write(&path, script)
        .unwrap_or_else(|error| panic!("failed to write script {path:?}: {error}"));
    fs::set_permissions(&path, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to chmod script {path:?}: {error}"));
}

const FAKE_PODMAN_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_PODMAN_ENV_LOG:-}" ]; then
  printf 'ctl-config=%s\n' "${NIX_MOAT_CTL_CONFIG-<unset>}" >> "$FAKE_PODMAN_ENV_LOG"
fi
printf 'CALL\n' >> "$FAKE_PODMAN_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_PODMAN_LOG"
done

fail() {
  if [ -n "${FAKE_PODMAN_FAIL_STDERR+x}" ]; then
    printf '%s' "$FAKE_PODMAN_FAIL_STDERR" >&2
  else
    printf '%s\n' "$1" >&2
  fi
  exit "${FAKE_PODMAN_FAIL_STATUS:-1}"
}

subcommand=$1
shift
case "$subcommand" in
  container)
    if [ "$1" != "exists" ]; then
      fail "unsupported podman container subcommand: $1"
    fi
    if [ -n "${FAKE_PODMAN_EXISTS_STATUS:-}" ]; then
      exit "$FAKE_PODMAN_EXISTS_STATUS"
    fi
    if [ -d "$FAKE_PODMAN_STATE/$2" ]; then
      exit 0
    fi
    exit 1
    ;;
  inspect)
    if [ "${FAKE_PODMAN_FAIL_INSPECT:-0}" = "1" ]; then
      fail "fake podman inspect failure"
    fi
    if [ "$1" != "--format" ]; then
      fail "unexpected inspect args: $*"
    fi
    format=$2
    name=$3
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    case "$format" in
      '{{.State.Running}}')
        read -r running < "$FAKE_PODMAN_STATE/$name/running"
        printf '%s\n' "$running"
        ;;
      '{{index .Config.Labels "nix-moat.moat-devshell-fingerprint"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.moat-devshell-fingerprint"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      '{{index .Config.Labels "nix-moat.options-fingerprint"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.options-fingerprint"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      '{{index .Config.Labels "nix-moat.startup-handshake"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.startup-handshake"
        if [ -f "$label_file" ]; then
          cat "$label_file"
        else
          printf '<no value>\n'
        fi
        ;;
      *)
        fail "unexpected inspect format: $format"
        ;;
    esac
    ;;
  load)
    if [ "${FAKE_PODMAN_FAIL_LOAD:-0}" = "1" ]; then
      fail "fake podman load failure"
    fi
    if [ "$1" != "-i" ]; then
      fail "unexpected load args: $*"
    fi
    ;;
  create)
    if [ "${FAKE_PODMAN_FAIL_CREATE:-0}" = "1" ]; then
      fail "fake podman create failure"
    fi
    name=""
    previous=""
    for arg in "$@"; do
      if [ "$previous" = "--name" ]; then
        name=$arg
      fi
      previous=$arg
    done
    if [ -z "$name" ]; then
      fail "create missing --name"
    fi
    if [ -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "container already exists: $name"
    fi
    mkdir -p "$FAKE_PODMAN_STATE/$name"
    printf 'false\n' > "$FAKE_PODMAN_STATE/$name/running"
    previous=""
    for arg in "$@"; do
      if [ "$previous" = "--label" ]; then
        label_key=${arg%%=*}
        label_value=${arg#*=}
        printf '%s\n' "$label_value" > "$FAKE_PODMAN_STATE/$name/label.$label_key"
      fi
      if [ "$previous" = "--env" ]; then
        env_key=${arg%%=*}
        env_value=${arg#*=}
        printf '%s\n' "$env_value" > "$FAKE_PODMAN_STATE/$name/env.$env_key"
      fi
      previous=$arg
    done
    ;;
  start)
    if [ "${FAKE_PODMAN_FAIL_START:-0}" = "1" ]; then
      fail "fake podman start failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    printf 'true\n' > "$FAKE_PODMAN_STATE/$name/running"
    ;;
  stop)
    if [ "${FAKE_PODMAN_FAIL_STOP:-0}" = "1" ]; then
      fail "fake podman stop failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    printf 'false\n' > "$FAKE_PODMAN_STATE/$name/running"
    ;;
  rm)
    if [ "${FAKE_PODMAN_FAIL_RM:-0}" = "1" ]; then
      fail "fake podman rm failure"
    fi
    name=$1
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    read -r running < "$FAKE_PODMAN_STATE/$name/running"
    if [ "$running" = "true" ]; then
      fail "cannot remove running container: $name"
    fi
    rm -rf "$FAKE_PODMAN_STATE/$name"
    ;;
  *)
    fail "unsupported podman command: $subcommand $*"
    ;;
esac
"#;

fn fake_nix_store_script() -> &'static str {
    r#"
set -u
if [ -n "${FAKE_NIX_STORE_ENV_LOG:-}" ]; then
  printf 'ctl-config=%s\n' "${NIX_MOAT_CTL_CONFIG-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
fi
printf 'CALL\n' >> "$FAKE_NIX_STORE_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_NIX_STORE_LOG"
done

if [ "${FAKE_NIX_STORE_FAIL:-0}" = "1" ]; then
  if [ -n "${FAKE_NIX_STORE_FAIL_STDERR+x}" ]; then
    printf '%s' "$FAKE_NIX_STORE_FAIL_STDERR" >&2
  else
    printf 'fake nix-store failure\n' >&2
  fi
  exit "${FAKE_NIX_STORE_FAIL_STATUS:-1}"
fi

if [ "$1" != "--realise" ]; then
  printf 'unexpected nix-store args: %s\n' "$*" >&2
  exit 1
fi
"#
}

fn parse_calls(bytes: &[u8]) -> Vec<Vec<String>> {
    let text = String::from_utf8_lossy(bytes);
    let mut calls: Vec<Vec<String>> = Vec::new();
    for line in text.split_terminator('\n') {
        if line == "CALL" {
            calls.push(Vec::new());
        } else {
            calls
                .last_mut()
                .unwrap_or_else(|| panic!("log line outside call: {line:?}"))
                .push(line.to_owned());
        }
    }
    calls
}

fn string_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn wait_for_startup_socket(project: &Path, context: &str) {
    let socket = project.join(STARTUP_SOCKET_PATH);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if fs::symlink_metadata(&socket).is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: expected startup handshake socket {socket:?} to appear"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn send_startup_message(project: &Path, message: &[u8], context: &str) {
    let socket = project.join(STARTUP_SOCKET_PATH);
    let mut stream = connect_startup_socket(&socket)
        .unwrap_or_else(|error| panic!("{context}: failed to connect startup socket: {error}"));
    stream
        .write_all(message)
        .unwrap_or_else(|error| panic!("{context}: failed to write startup message: {error}"));
}

fn wait_for_child_output(mut child: Child, context: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child
            .try_wait()
            .unwrap_or_else(|error| panic!("{context}: failed to poll child: {error}"))
            .is_some()
        {
            return child.wait_with_output().unwrap_or_else(|error| {
                panic!("{context}: failed to collect child output: {error}")
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{context}: child did not exit within 10 seconds");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn expected_state_messages(lines: &[&str]) -> String {
    let mut messages = String::new();
    for line in lines {
        messages.push_str("moat-ctl: ");
        messages.push_str(line);
        messages.push('\n');
    }
    messages
}

fn assert_success_with_stderr(output: &Output, expected_stderr: &str, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{context}; expected exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "{context}; expected stderr: {expected_stderr:?}; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_success_with_states(output: &Output, expected_states: &[&str], context: &str) {
    assert_success_with_stderr(output, &expected_state_messages(expected_states), context);
}

fn assert_success(output: &Output, context: &str) {
    assert_success_with_stderr(output, "", context);
}

fn assert_failure(output: &Output, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{context}; expected exit status 1; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("moat-ctl: "),
        "{context}; expected stderr prefixed with 'moat-ctl: '; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "{context}; failure must not print assignments to stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_startup_socket_removed(project: &Path, context: &str) {
    let moat_dir = project.join(".nix-moat");
    assert!(
        moat_dir.is_dir(),
        "{context}: expected runtime directory {moat_dir:?} to exist"
    );
    assert!(
        !project.join(STARTUP_SOCKET_PATH).exists(),
        "{context}: expected startup handshake socket to be removed after success"
    );
    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .unwrap_or_else(|error| panic!("{context}: expected .nix-moat/.gitignore: {error}"));
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "{context}: expected .nix-moat/.gitignore to contain '*'; actual: {gitignore:?}"
    );
}

fn expected_options_fingerprint(options: &[&str]) -> String {
    let mut data = Vec::new();
    let count = u32::try_from(options.len()).expect("test option count should fit in u32");
    data.extend_from_slice(&count.to_le_bytes());
    for option in options {
        let option_bytes = option.as_bytes();
        data.extend_from_slice(
            &u32::try_from(option_bytes.len())
                .expect("test option should fit in u32")
                .to_le_bytes(),
        );
        data.extend_from_slice(option_bytes);
    }
    sha256_hex(&data)
}

fn project_id(project: &Path) -> String {
    let digest = sha256_hex(project.as_os_str().as_bytes());
    digest[..12].to_owned()
}

fn expected_container_name(basename: &str, project: &Path) -> String {
    format!("nix-moat-{basename}-{}", project_id(project))
}

fn expected_stdout(project: &Path, container: &str) -> String {
    format!(
        "export NIX_MOAT_PROJECT_ROOT='{}'\nexport NIX_MOAT_CONTAINER='{container}'\n",
        project.display()
    )
}

fn expected_create_call(
    project: &Path,
    container: &str,
    options: &[&str],
    options_fingerprint: &str,
) -> Vec<String> {
    expected_create_call_with_watch_files(
        project,
        container,
        None,
        options,
        options_fingerprint,
        &[],
    )
}

fn expected_create_call_with_watch_files(
    project: &Path,
    container: &str,
    moat_dev_shell_fingerprint: Option<&str>,
    options: &[&str],
    options_fingerprint: &str,
    watch_files: &[&str],
) -> Vec<String> {
    expected_create_call_with_name_and_watch_files(
        "moat",
        project,
        container,
        moat_dev_shell_fingerprint,
        options,
        options_fingerprint,
        watch_files,
    )
}

fn expected_create_call_with_name_and_watch_files(
    moat_dev_shell_name: &str,
    project: &Path,
    container: &str,
    moat_dev_shell_fingerprint: Option<&str>,
    options: &[&str],
    options_fingerprint: &str,
    watch_files: &[&str],
) -> Vec<String> {
    let root = project.to_str().expect("test project path should be UTF-8");
    let volume = format!("{root}:{root}:rw");
    let moat_dev_shell_fingerprint_label = moat_dev_shell_fingerprint
        .map(|fingerprint| format!("{MOAT_DEV_SHELL_FINGERPRINT_LABEL}={fingerprint}"));
    let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={options_fingerprint}");
    let handshake_label = format!("{STARTUP_HANDSHAKE_LABEL}={STARTUP_HANDSHAKE_VERSION}");
    let launcher_config = format!(
        "NIX_MOAT_LAUNCHER_CONFIG={}",
        launcher_config_json_with_devshell_name(
            moat_dev_shell_name,
            moat_dev_shell_fingerprint,
            watch_files
        )
    );
    let mut args = string_args(&[
        "create",
        "--name",
        container,
        "--init",
        "--workdir",
        root,
        "--volume",
        &volume,
    ]);
    args.extend(options.iter().map(|option| (*option).to_owned()));
    if let Some(label) = &moat_dev_shell_fingerprint_label {
        args.push("--label".to_owned());
        args.push(label.clone());
    }
    args.extend(string_args(&[
        "--label",
        &options_label,
        "--label",
        &handshake_label,
        "--env",
        &launcher_config,
    ]));
    args.extend(string_args(&[IMAGE_REF, "/bin/moat-launcher"]));
    args
}

#[test]
fn fresh_entry_realizes_loads_creates_and_starts_container_and_waits_for_handshake() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let subdirectory = project.join("nested/deeper");
    fs::create_dir_all(&subdirectory).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&subdirectory)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh host entry should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "moat-ctl must print safely quoted export assignments for the project root and container"
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "fresh entry must realize the pinned image derivation exactly once"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "fresh entry must check existence, load the image, create the container with managed flags and label, then start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh entry must leave the newly created container running"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "fresh entry with empty watchFiles must omit the moat devshell fingerprint label"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "fresh entry with empty podmanCreateOptions must store the deterministic empty options fingerprint"
    );
    assert_eq!(
        workspace.container_label_for(&container, STARTUP_HANDSHAKE_LABEL),
        Some(STARTUP_HANDSHAKE_VERSION.to_owned()),
        "fresh entry must label the container with the startup handshake version v1"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(None, &[])),
        "fresh entry with empty watchFiles must pass an explicit empty moat devshell fingerprint state"
    );
    assert_startup_socket_removed(&project, "fresh entry handshake");
}

#[test]
fn fresh_entry_selects_launcher_and_passes_current_moat_dev_shell_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a watch file should succeed",
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    let launcher_index = create
        .iter()
        .position(|arg| arg == "/bin/moat-launcher")
        .unwrap_or_else(|| panic!("create must select the launcher; actual args: {create:?}"));
    assert!(
        create[launcher_index + 1..].is_empty(),
        "launcher command must have no arguments; actual create args: {create:?}"
    );
    let config = launcher_config_json(Some(&fingerprint), &["flake.lock"]);
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={config}")),
        "create must pass the current computed moat devshell fingerprint and watch files in launcher configuration; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "created container label must match the fingerprint passed to the launcher"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(config),
        "created container environment must record the launcher configuration"
    );
    assert_startup_socket_removed(&project, "fresh entry with a watch file after handshake");
}

#[test]
fn fresh_entry_passes_configured_moat_devshell_name_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command_with_moat_devshell_name(&project, "my-moat")
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a custom moat devshell name should succeed",
    );
    let expected_config = launcher_config_json_with_devshell_name("my-moat", None, &[]);
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured moat devshell name in launcher configuration; actual create args: {create:?}"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "created container environment must record the configured moat devshell name"
    );
}

#[test]
fn fresh_entry_combines_moat_devshell_name_with_watch_files_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let default_name_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let expected_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    assert_ne!(
        default_name_fingerprint, expected_fingerprint,
        "different moat devshell names must produce different fingerprints"
    );

    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with a custom moat devshell name and watch file should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint.clone()),
        "container label must record the fingerprint combined from the configured name and watch files"
    );
    let expected_config = launcher_config_json_with_devshell_name(
        "my-moat",
        Some(&expected_fingerprint),
        &["flake.lock"],
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config.clone()),
        "created container environment must pass the configured name, combined fingerprint, and watch files"
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "create must pass the configured name and combined fingerprint to the launcher; actual create args: {create:?}"
    );
}

#[test]
fn changing_only_moat_devshell_name_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let renamed_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);

    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(original_fingerprint.clone()),
        "initial container must record the default-name combined fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing only the moat devshell name should recreate the running container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "name-triggered recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_name_and_watch_files(
                "my-moat",
                &project,
                &container,
                Some(&renamed_fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "changing only the moat devshell name must stop, remove, recreate with the renamed fingerprint, and start the container"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(renamed_fingerprint.clone()),
        "recreated container must carry the fingerprint combined with the configured name"
    );
    assert_ne!(
        original_fingerprint, renamed_fingerprint,
        "the default-name and renamed-name fingerprints must differ"
    );
}

#[test]
fn unchanged_configured_moat_devshell_name_and_watch_files_reuse_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    let first = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation with a configured moat devshell name should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint),
        "initial container must record the configured moat devshell name fingerprint"
    );
    workspace.clear_logs();

    let second = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[],
        "keeping the moat devshell name and watch files unchanged should reuse the running container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "matching configured-name container reuse must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "unchanged name and watch files must leave the running container untouched"
    );
}

#[test]
fn empty_watch_files_with_configured_name_omit_fingerprint_and_always_recreate() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command_with_moat_devshell_name_and_watch_files(&project, "my-moat", &[])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watch files with a configured moat devshell name must always recreate the container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "unconditional recreation with a configured moat devshell name must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_name_and_watch_files(
                "my-moat",
                &project,
                &container,
                None,
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &[],
            ),
            string_args(&["start", &container]),
        ],
        "empty watch files with a configured moat devshell name must stop, remove, recreate without a fingerprint label, and start"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "empty watch files must omit the fingerprint label regardless of the configured name"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json_with_devshell_name(
            "my-moat",
            None,
            &[]
        )),
        "empty watch files must pass an explicit empty fingerprint state and the configured name to the launcher"
    );
}

#[test]
fn fresh_entry_passes_all_configured_watch_files_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    let expected = expected_moat_dev_shell_fingerprint(
        "moat",
        &[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))],
    );

    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with multiple watch files should succeed",
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    let launcher_index = create
        .iter()
        .position(|arg| arg == "/bin/moat-launcher")
        .unwrap_or_else(|| panic!("create must select the launcher; actual args: {create:?}"));
    assert!(
        create[launcher_index + 1..].is_empty(),
        "launcher command must have no arguments; actual create args: {create:?}"
    );
    let expected_config = launcher_config_json(Some(&expected), &["b.lock", "a.lock", "a.lock"]);
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}")),
        "launcher configuration must receive the authoritative fingerprint and every configured watch file in configured order; actual: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "container label must record the normalized fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "container environment must preserve configured watch-file order"
    );
}

#[test]
fn fresh_entry_serializes_json_special_characters_safely_in_launcher_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let watch_files = [
        "spaced name.lock",
        "quoted \"name\".lock",
        "back\\slash.lock",
        "naïve-日本語.lock",
    ];
    for (index, watch_file) in watch_files.iter().enumerate() {
        fs::write(project.join(watch_file), format!("content-{index}")).unwrap_or_else(|error| {
            panic!("watch file {watch_file:?} should be writable: {error}")
        });
    }
    let expected_fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[
            ("back\\slash.lock", Some("content-2")),
            ("naïve-日本語.lock", Some("content-3")),
            ("quoted \"name\".lock", Some("content-1")),
            ("spaced name.lock", Some("content-0")),
        ],
    );

    let output = workspace
        .command_with_watch_files(&project, &watch_files)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "JSON-special watch file paths should serialize safely into launcher configuration",
    );
    let expected_config = launcher_config_json(Some(&expected_fingerprint), &watch_files);
    assert!(
        workspace
            .podman_calls()
            .iter()
            .any(|call| call.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={expected_config}"))),
        "create must pass a valid JSON environment value with escaped special characters"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_config),
        "container environment must store the exact JSON launcher configuration"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_fingerprint),
        "special-character watch files must fingerprint normally"
    );
}

#[test]
fn absolute_and_escaping_watch_paths_fail_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let cases = [
        ("/etc/passwd", "must be relative to the project root"),
        ("..", "escapes the project root"),
        ("../outside", "escapes the project root"),
        ("nested/../../outside", "escapes the project root"),
    ];

    for (watch_file, expected_detail) in cases {
        let output = workspace
            .command_with_watch_files(&project, &[watch_file])
            .output()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("watch path {watch_file:?} should be rejected"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("moat-ctl: invalid watch file path '{watch_file}': {expected_detail}\n"),
            "watch path {watch_file:?} error must name the path and rejection reason in standard format"
        );
    }

    assert!(
        workspace.podman_calls().is_empty(),
        "invalid watch paths must fail before invoking podman; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "invalid watch paths must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn missing_watch_file_fingerprints_with_existence_zero() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", None)]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "missing watch file should still be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "missing watch file must contribute path bytes and existence byte 0"
    );
}

#[test]
fn broken_watch_symlink_fingerprints_with_existence_zero() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    std::os::unix::fs::symlink("missing-target", project.join("broken.lock"))
        .expect("broken symlink should be creatable");
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("broken.lock", None)]);

    let output = workspace
        .command_with_watch_files(&project, &["broken.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "broken watch symlink should still be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "broken watch symlink must be fingerprinted as missing with existence byte 0"
    );
}

#[test]
fn symlink_to_watch_file_is_read_through() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("real.lock"), "lock-content").expect("watch target should be writable");
    std::os::unix::fs::symlink("real.lock", project.join("link.lock"))
        .expect("watch symlink should be creatable");
    let expected =
        expected_moat_dev_shell_fingerprint("moat", &[("link.lock", Some("lock-content"))]);

    let output = workspace
        .command_with_watch_files(&project, &["link.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "symlinked watch file should fingerprint target content",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "watch symlink must fingerprint its configured path with the target file's content"
    );
}

#[test]
fn reordered_and_duplicate_watch_files_fingerprint_identically() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    let expected = expected_moat_dev_shell_fingerprint(
        "moat",
        &[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))],
    );

    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "reordered and duplicate watch files should be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "watch files must be deduplicated and sorted by raw path bytes before fingerprinting"
    );
}

#[test]
fn dot_prefixed_and_plain_watch_paths_remain_distinct() {
    let workspace = Workspace::new();
    let plain_project = workspace.create_project("plain");
    let dot_project = workspace.create_project("dot");
    fs::write(plain_project.join("a.lock"), "same").expect("plain watch file should be writable");
    fs::write(dot_project.join("a.lock"), "same").expect("dot watch file should be writable");
    let plain_container = expected_container_name("plain", &plain_project);
    let dot_container = expected_container_name("dot", &dot_project);
    let plain_expected = expected_moat_dev_shell_fingerprint("moat", &[("a.lock", Some("same"))]);
    let dot_expected = expected_moat_dev_shell_fingerprint("moat", &[("./a.lock", Some("same"))]);

    let plain_output = workspace
        .command_with_watch_files(&plain_project, &["a.lock"])
        .output()
        .expect("moat-ctl should run");
    let dot_output = workspace
        .command_with_watch_files(&dot_project, &["./a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &plain_output,
        &[
            &format!("creating moat container '{plain_container}'"),
            "waiting for moat server",
        ],
        "plain watch path should be fingerprinted",
    );
    assert_success_with_states(
        &dot_output,
        &[
            &format!("creating moat container '{dot_container}'"),
            "waiting for moat server",
        ],
        "dot-prefixed watch path should be fingerprinted",
    );
    assert_eq!(
        workspace.container_label(&plain_container),
        Some(plain_expected),
        "plain watch path must fingerprint its configured bytes"
    );
    assert_eq!(
        workspace.container_label(&dot_container),
        Some(dot_expected),
        "dot-prefixed watch path must fingerprint its configured bytes"
    );
    assert_ne!(
        workspace.container_label(&plain_container),
        workspace.container_label(&dot_container),
        "a.lock and ./a.lock must remain distinct watch path strings"
    );
}

#[test]
fn directory_watch_path_fails_clearly_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    fs::create_dir(project.join("watched-dir")).expect("watched directory should be creatable");

    let output = workspace
        .command_with_watch_files(&project, &["watched-dir"])
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "directory watch path must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: invalid watch file 'watched-dir': is a directory\n",
        "directory watch path error must identify the path and directory rejection in standard format"
    );
    assert!(
        workspace.podman_calls().is_empty(),
        "directory watch path must fail before invoking podman; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "directory watch path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn unreadable_watch_path_fails_clearly_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let secret = project.join("secret.lock");
    fs::write(&secret, "hidden").expect("unreadable watch file should be writable");
    fs::set_permissions(&secret, Permissions::from_mode(0o000))
        .expect("unreadable watch file should be chmod-able");
    if fs::read(&secret).is_ok() {
        // Privileged test runners can read mode-000 files, so permission denial
        // cannot be exercised in this environment.
        return;
    }

    let output = workspace
        .command_with_watch_files(&project, &["secret.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "unreadable watch path must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot read watch file 'secret.lock': "),
        "unreadable watch path error should identify the path and read failure; actual: {stderr:?}"
    );
    assert!(
        workspace.podman_calls().is_empty(),
        "unreadable watch path must fail before invoking podman; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "unreadable watch path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn existing_running_container_is_left_untouched() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, true, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(&output, &[], "running container reuse should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "reuse must still print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "reuse must not realize the image; actual nix-store calls: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "reuse must check existence, running state, and moat devshell fingerprint label, leaving the running container untouched"
    );
    assert!(
        workspace.container_running(&container),
        "reused running container must remain running"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "reuse must never touch .nix-moat"
    );
}

#[test]
fn existing_stopped_container_is_started_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "stopped container start should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "starting a stopped container must print assignments"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "starting a stopped container must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "matching stopped container must be inspected and started without load or create"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
    );
}

#[test]
fn ctl_waits_for_server_token_and_ignores_empty_probe_connections() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "waiting for handshake");
    let early_status = child
        .try_wait()
        .expect("moat-ctl status should be readable");
    assert!(
        early_status.is_none(),
        "moat-ctl must block before the server sends the startup token; actual status: {early_status:?}"
    );

    send_startup_message(&project, b"", "empty probe");
    thread::sleep(Duration::from_millis(150));
    let status_after_probe = child
        .try_wait()
        .expect("moat-ctl status should be readable");
    assert!(
        status_after_probe.is_none(),
        "empty probe connections must not satisfy the handshake; actual status: {status_after_probe:?}"
    );

    send_startup_message(&project, SERVER_READY_TOKEN, "server ready token");
    let output = wait_for_child_output(child, "handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "server token should complete the handshake",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&project, &container),
        "moat-ctl must print assignments only after the handshake"
    );
    assert_startup_socket_removed(&project, "completed handshake");
}

#[test]
fn ctl_accepts_exact_token_even_when_peer_stays_open() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "open-peer handshake");
    let mut stream = connect_startup_socket(&project.join(STARTUP_SOCKET_PATH))
        .expect("server-side peer should connect to startup socket");
    stream
        .write_all(SERVER_READY_TOKEN)
        .expect("server-side peer should send readiness token");
    thread::sleep(Duration::from_millis(400));
    let output = wait_for_child_output(child, "open-peer handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "exact token should complete handshake without waiting for peer close",
    );
    drop(stream);
}

#[test]
fn ctl_rejects_unexpected_startup_handshake_message() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "unexpected handshake");
    send_startup_message(&project, b"nope", "unexpected token");
    let output = wait_for_child_output(child, "unexpected handshake failure");

    assert_failure(&output, "unexpected handshake message must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': unexpected message 'nope'\n"
        ),
        "unexpected handshake must report the preceding state messages and protocol mismatch"
    );
    assert_startup_socket_removed(&project, "failed handshake cleanup");
}

#[test]
fn ctl_ignores_startup_connection_that_times_out_before_bytes() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let mut child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "silent connection timeout");
    let _silent_peer = connect_startup_socket(&project.join(STARTUP_SOCKET_PATH))
        .expect("silent peer should connect to startup socket");
    thread::sleep(Duration::from_millis(400));
    let early_status = child
        .try_wait()
        .expect("moat-ctl status should be readable");
    assert!(
        early_status.is_none(),
        "a connection timing out before sending bytes must be ignored; actual status: {early_status:?}"
    );

    send_startup_message(&project, SERVER_READY_TOKEN, "token after silent timeout");
    let output = wait_for_child_output(child, "silent timeout then handshake completion");
    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "timeout before handshake bytes should be ignored",
    );
    assert_startup_socket_removed(&project, "silent timeout handshake");
}

#[test]
fn ctl_rejects_truncated_startup_handshake() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "truncated handshake");
    send_startup_message(
        &project,
        b"nix-moat:server-ready:v1",
        "truncated server ready token",
    );
    let output = wait_for_child_output(child, "truncated handshake failure");

    assert_failure(&output, "truncated handshake must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': unexpected message 'nix-moat:server-ready:v1'\n"
        ),
        "truncated handshake must report a protocol mismatch"
    );
    assert_startup_socket_removed(&project, "truncated handshake cleanup");
}

#[test]
fn ctl_rejects_startup_handshake_that_times_out_after_bytes() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "partial timeout handshake");
    let partial_message = b"nix-moat:server-ready";
    let mut stream = connect_startup_socket(&project.join(STARTUP_SOCKET_PATH))
        .expect("server-side peer should connect to startup socket");
    stream
        .write_all(partial_message)
        .expect("server-side peer should send partial handshake");

    // Keep the peer open so the read times out after handshake bytes have arrived.
    let output = wait_for_child_output(child, "partial timeout handshake failure");

    assert_failure(&output, "timeout after handshake bytes must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': unexpected message 'nix-moat:server-ready'\n"
        ),
        "timeout after handshake bytes must report a protocol mismatch"
    );
    assert_startup_socket_removed(&project, "partial timeout handshake cleanup");
    drop(stream);
}

#[test]
fn ctl_rejects_startup_handshake_with_control_bytes_using_safe_reason() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let child = workspace
        .command(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");

    wait_for_startup_socket(&project, "control-byte handshake");
    send_startup_message(&project, b"bad\x1b\nnext", "control-byte token");
    let output = wait_for_child_output(child, "control-byte handshake failure");

    assert_failure(
        &output,
        "invalid handshake with control bytes must fail setup safely",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: waiting for moat server\nmoat-ctl: cannot verify server-start handshake from socket '.nix-moat/startup.sock': unexpected message 'bad\\u{{1b}}\\nnext'\n"
        ),
        "invalid handshake must escape control bytes in its diagnostic reason"
    );
    assert_startup_socket_removed(&project, "control-byte handshake cleanup");
}

#[test]
fn active_startup_listener_fails_before_container_actions() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
        .expect("active startup listener should bind");

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "active startup listener must reject a concurrent moat-ctl",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': another moat-ctl is already waiting\n",
        "active startup listener must report the concurrent moat-ctl"
    );
    let container = expected_container_name("project", &project);
    assert_eq!(
        workspace.podman_calls(),
        vec![string_args(&["container", "exists", &container])],
        "active startup listener must fail before mutating the container; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "active startup listener must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        project.join(STARTUP_SOCKET_PATH).exists(),
        "moat-ctl must not remove another process's active startup socket"
    );
    drop(listener);
}

#[test]
fn stale_startup_socket_is_replaced_before_container_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    {
        let listener = UnixListener::bind(project.join(STARTUP_SOCKET_PATH))
            .expect("stale startup listener should bind");
        drop(listener);
    }

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "stale startup socket should be replaced",
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container should be created and started after replacing stale startup socket"
    );
    assert_startup_socket_removed(&project, "stale socket replacement");
}

#[test]
fn non_socket_startup_path_fails_without_removing_it() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    let startup_path = project.join(STARTUP_SOCKET_PATH);
    fs::write(&startup_path, "keep-me").expect("non-socket startup path should be writable");

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "non-socket startup path must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "moat-ctl: cannot acquire startup handshake socket '.nix-moat/startup.sock': path exists but is not a Unix socket\n",
        "non-socket startup path must report the invalid path"
    );
    assert_eq!(
        fs::read_to_string(&startup_path).expect("non-socket startup path should remain readable"),
        "keep-me",
        "moat-ctl must not delete a non-socket startup path"
    );
    let container = expected_container_name("project", &project);
    assert_eq!(
        workspace.podman_calls(),
        vec![string_args(&["container", "exists", &container])],
        "non-socket startup path must fail before mutating the container; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "non-socket startup path must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn existing_stopped_labeled_container_waits_for_handshake() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);
    workspace.set_container_label_for(
        &container,
        STARTUP_HANDSHAKE_LABEL,
        STARTUP_HANDSHAKE_VERSION,
    );

    let mut child = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");
    wait_for_startup_socket(&project, "labeled stopped container start");
    let early_status = child
        .try_wait()
        .expect("moat-ctl status should be readable");
    assert!(
        early_status.is_none(),
        "labeled stopped container start must wait for the handshake; actual status: {early_status:?}"
    );

    send_startup_message(&project, SERVER_READY_TOKEN, "labeled stopped start token");
    let output = wait_for_child_output(child, "labeled stopped container start");
    assert_success_with_states(
        &output,
        &[
            &format!("starting moat container '{container}'"),
            "waiting for moat server",
        ],
        "labeled stopped container start should succeed",
    );
    assert_startup_socket_removed(&project, "labeled stopped container start");
}

#[test]
fn existing_stopped_legacy_container_starts_without_waiting() {
    let workspace = Workspace::new();
    workspace.disable_auto_handshake();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let child = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-ctl should spawn");
    let output = wait_for_child_output(child, "legacy stopped container start");

    assert_success_with_states(
        &output,
        &[&format!("starting moat container '{container}'")],
        "legacy stopped container start should succeed",
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "legacy stopped containers must not create a startup handshake socket"
    );
}

#[test]
fn empty_watch_files_always_recreate_existing_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_running_with_labels(&container, true, &"0".repeat(64), EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watchFiles must always recreate an existing container",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "unconditional recreation must realize the pinned image once"
    );
    let expected_podman_calls = vec![
        string_args(&["container", "exists", &container]),
        string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        string_args(&["stop", &container]),
        string_args(&["rm", &container]),
        string_args(&["load", "-i", IMAGE_PATH]),
        expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
        string_args(&["start", &container]),
    ];
    assert_eq!(
        workspace.podman_calls(),
        expected_podman_calls,
        "empty watchFiles must stop, remove, recreate, and start without comparing labels"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "unconditionally recreated container must not carry a moat devshell fingerprint label"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "unconditionally recreated container must exist and be running"
    );

    workspace.clear_logs();
    let second = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "empty watchFiles must recreate again even when the existing container has no fingerprint label",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "second unconditional recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_calls(),
        expected_podman_calls,
        "empty watchFiles must keep recreating label-less containers without inspecting labels"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "repeatedly recreated container must still omit the moat devshell fingerprint label"
    );
}

#[test]
fn reordered_or_duplicated_watch_files_reuse_matching_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");

    let first_output = workspace
        .command_with_watch_files(&project, &["a.lock", "b.lock"])
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    let second_output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[],
        "reordered and duplicated watch files should reuse the container",
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "matching container reuse must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "reordered or duplicated watch files must not stop, remove, or recreate the matching container"
    );
}

#[test]
fn existing_running_container_with_missing_moat_dev_shell_fingerprint_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "missing moat devshell fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "missing label must stop the running container, remove it, recreate it with the label, and start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must exist and be running"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the current moat devshell fingerprint"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "recreated container must carry the current options fingerprint"
    );
    assert_startup_socket_removed(&project, "recreation with missing label");
}

#[test]
fn existing_running_container_with_old_moat_dev_shell_fingerprint_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label_for(&container, "nix-moat.watch-files-fingerprint", &expected);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "old fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation must realize the pinned image once"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the renamed fingerprint label"
    );
    assert_eq!(
        workspace.container_label_for(&container, "nix-moat.watch-files-fingerprint"),
        None,
        "recreated container must not carry the old fingerprint label"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must exist and be running"
    );
}

#[test]
fn existing_stopped_container_with_mismatching_moat_dev_shell_fingerprint_label_is_recreated_without_stop()
 {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("flake.lock should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));
    let expected = expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("new-lock"))]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "mismatching moat devshell fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "recreation of a stale stopped container must realize the image once"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "stale stopped container must be removed without stop, then recreated and started"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the new moat devshell fingerprint"
    );
}

#[test]
fn changed_watch_file_content_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "version-1").expect("flake.lock should be writable");

    let first_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    fs::write(project.join("flake.lock"), "version-2").expect("flake.lock should be writable");
    let expected =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    let second_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changed watch file content should trigger recreation",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&expected),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "changed watch file content must stop, remove, recreate, and start the running container"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "recreated container must carry the updated moat devshell fingerprint"
    );
}

#[test]
fn stop_failure_for_outdated_container_aborts_before_removal_or_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_STOP", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "stop failure for outdated container must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: recreating moat container '{container}'\nmoat-ctl: cannot stop outdated container '{container}': 'podman' exited with status 1\nfake podman stop failure\n"
        ),
        "stop failure must keep the recreating state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
        ],
        "stop failure must abort before removal, image work, or creation"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "stop failure must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "container must remain untouched after stop failure"
    );
}

#[test]
fn remove_failure_for_outdated_container_aborts_before_creation() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_RM", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "removal failure for outdated container must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: recreating moat container '{container}'\nmoat-ctl: cannot remove outdated container '{container}': 'podman' exited with status 1\nfake podman rm failure\n"
        ),
        "removal failure must keep the recreating state message and name the container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
        ],
        "removal failure must abort before image work or creation"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "removal failure must not realize the image; actual: {:?}",
        workspace.nix_store_calls()
    );
    assert!(
        workspace.container_exists(&container) && !workspace.container_running(&container),
        "container must remain stopped and unremoved after removal failure"
    );
}

#[test]
fn project_root_is_nearest_ancestor_flake_after_canonicalizing_symlinks() {
    let workspace = Workspace::new();
    let outer = workspace.create_project("outer");
    let inner = outer.join("inner");
    fs::create_dir(&inner).expect("inner project directory should be creatable");
    fs::write(inner.join("flake.nix"), "{}\n").expect("inner flake.nix should be writable");
    let deep = inner.join("one/two");
    fs::create_dir_all(&deep).expect("deep project directory should be creatable");

    let symlink = workspace.root.join("symlink-to-deep");
    std::os::unix::fs::symlink(&deep, &symlink).expect("symlink to deep directory should work");
    let canonical_inner = fs::canonicalize(&inner).expect("inner root should canonicalize");
    let container = expected_container_name("inner", &canonical_inner);

    let output = workspace
        .command(&symlink)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "symlinked subdirectory discovery should succeed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected_stdout(&canonical_inner, &container),
        "project root must be the canonical nearest ancestor containing flake.nix"
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh project must create a container");
    assert!(
        create.contains(&canonical_inner.to_string_lossy().into_owned()),
        "create must use the canonical nearest project root; actual create args: {create:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "container named from canonical nearest root should exist"
    );
}

#[test]
fn container_basename_is_sanitized_deterministically() {
    let workspace = Workspace::new();
    let cases = [
        ("my project", "my-project"),
        (".hidden", "hidden"),
        ("keep_a.b-c", "keep_a.b-c"),
        ("!!!", "project"),
    ];

    for (directory_name, expected_basename) in cases {
        let project = workspace.create_project(directory_name);
        let container = expected_container_name(expected_basename, &project);

        let output = workspace
            .command(&project)
            .output()
            .expect("moat-ctl should run");

        assert_success_with_states(
            &output,
            &[
                &format!("creating moat container '{container}'"),
                "waiting for moat server",
            ],
            &format!("project directory name {directory_name:?} should be accepted"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected_stdout(&project, &container),
            "project directory name {directory_name:?} must produce sanitized container name"
        );
        assert!(
            workspace.container_exists(&container),
            "sanitized container {container:?} should be created for {directory_name:?}"
        );
    }
}

#[test]
fn missing_flake_nix_fails_clearly_without_invoking_tools() {
    let workspace = Workspace::new();
    let directory = workspace.root.join("no-flake");
    fs::create_dir(&directory).expect("directory without flake should be creatable");

    let output = workspace
        .command(&directory)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing flake.nix must fail setup");
    let canonical = fs::canonicalize(&directory).expect("directory should canonicalize");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot find flake.nix in '{}' or any parent directory\n",
            canonical.display()
        ),
        "missing flake error must identify the searched directory in standard format"
    );
    assert!(
        workspace.podman_calls().is_empty(),
        "missing flake must fail before invoking podman; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing flake must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn exported_assignments_remain_exported_and_safe_to_evaluate_for_hostile_paths() {
    let workspace = Workspace::new();
    let directory_name = "pro ject's \"$(touch pwned)\"; echo &";
    let project = workspace.create_project(directory_name);
    let expected_id = project_id(&project);
    let expected_suffix = format!("-{expected_id}");
    let container = expected_container_name("pro-ject-s----touch-pwned----echo--", &project);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "hostile project path should still succeed",
    );

    let assignments_path = workspace.root.join("assignments.sh");
    fs::write(&assignments_path, &output.stdout).expect("assignments should be writable");
    let eval_script = r#"
set -eu
eval "$(cat "$1")"
printf '%s\0' "$NIX_MOAT_PROJECT_ROOT" "$NIX_MOAT_CONTAINER"
sh -c 'printf "%s\0" "$NIX_MOAT_PROJECT_ROOT" "$NIX_MOAT_CONTAINER"'
"#;
    let evaluated = Command::new(shell_path())
        .arg("-c")
        .arg(eval_script)
        .arg("sh")
        .arg(&assignments_path)
        .current_dir(&workspace.root)
        .output()
        .expect("shell should evaluate assignments");
    assert_success(
        &evaluated,
        "assignments must evaluate successfully in a shell",
    );

    let fields: Vec<&[u8]> = evaluated
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    assert_eq!(
        fields.len(),
        4,
        "expected evaluated root/container and exported child copies; actual fields: {fields:?}"
    );
    assert_eq!(
        fields[0],
        project.as_os_str().as_bytes(),
        "NIX_MOAT_PROJECT_ROOT must equal the canonical project root after shell evaluation"
    );
    assert_eq!(
        fields[2], fields[0],
        "NIX_MOAT_PROJECT_ROOT must be exported to child processes"
    );
    assert_eq!(
        fields[1], fields[3],
        "NIX_MOAT_CONTAINER must be exported to child processes"
    );
    let container = String::from_utf8_lossy(fields[1]);
    assert!(
        container.starts_with("nix-moat-") && container.ends_with(&expected_suffix),
        "container name must keep the expected prefix and project id; actual: {container:?}, expected suffix: {expected_suffix:?}"
    );
    assert!(
        workspace.container_exists(&container),
        "evaluated container name must match the created container"
    );
    assert!(
        !workspace.root.join("pwned").exists(),
        "evaluating assignments must not execute shell metacharacters from the path"
    );
}

#[test]
fn missing_podman_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let empty_bin = workspace.root.join("empty-bin");
    fs::create_dir(&empty_bin).expect("empty bin directory should be creatable");

    let output = workspace
        .command(&project)
        .env("PATH", &empty_bin)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing podman must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: cannot run 'podman': ")
            && stderr.contains("No such file or directory"),
        "missing podman error must report running podman with the operating-system cause; actual: {stderr:?}"
    );
    assert!(
        !workspace.container_exists(&expected_container_name("project", &project)),
        "missing podman must not create a container"
    );
}

#[test]
fn missing_nix_store_reports_clear_error_and_fails() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let podman_only_bin = workspace.root.join("podman-only-bin");
    fs::create_dir(&podman_only_bin).expect("podman-only bin directory should be creatable");
    write_script(&podman_only_bin, "podman", FAKE_PODMAN_SCRIPT);

    let output = workspace
        .command(&project)
        .env("PATH", &podman_only_bin)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing nix-store must fail setup");
    let container = expected_container_name("project", &project);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot run 'nix-store': "
    );
    assert!(
        stderr.starts_with(&expected_prefix) && stderr.contains("No such file or directory"),
        "missing nix-store error must keep the creating state message and report running nix-store with the operating-system cause; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![string_args(&["container", "exists", &container])],
        "missing nix-store must abort before loading or creating the container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "missing nix-store executable cannot have recorded calls"
    );
}

#[test]
fn nix_store_realize_failure_reports_error_and_aborts_before_image_load() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_NIX_STORE_FAIL", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "image realization failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot realize pinned image '{IMAGE_REF}' from '{IMAGE_DRV}': 'nix-store' exited with status 1\nfake nix-store failure\n"
        ),
        "realization failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![string_args(&["container", "exists", &container])],
        "realization failure must abort before loading or creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "realization failure must not create a container"
    );
}

#[test]
fn image_load_failure_reports_error_and_aborts_before_create() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_LOAD", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "image load failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot load pinned image '{IMAGE_REF}' into Podman: 'podman' exited with status 1\nfake podman load failure\n"
        ),
        "load failure must keep the creating state message and identify the image, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
        ],
        "load failure must abort before creating the container"
    );
    assert!(
        !workspace.container_exists(&container),
        "load failure must not create a container"
    );
}

#[test]
fn container_exists_failure_status_reports_error_without_other_tool_calls() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_EXISTS_STATUS", "2")
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "unexpected container-exists status must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot check whether container '{container}' exists: 'podman' exited with status 2\n"
        ),
        "exists failure must mention the check and Podman exit status and omit empty stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![string_args(&["container", "exists", &container])],
        "exists failure must not continue lifecycle"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "exists failure must not realize the image"
    );
}

#[test]
fn external_command_failure_preserves_raw_stderr_verbatim() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    let raw_stderr = "\n  indented line\n\tTabbed\n\n";

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STATUS", "23")
        .env("FAKE_PODMAN_FAIL_STDERR", raw_stderr)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect container '{container}': 'podman' exited with status 23\n{raw_stderr}"
        ),
        "raw stderr must appear verbatim after the main diagnostic"
    );
}

#[test]
fn external_command_failure_without_hint_preserves_unterminated_stderr() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "unterminated")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect container '{container}': 'podman' exited with status 1\nunterminated"
        ),
        "unterminated raw stderr without a hint must be preserved without appending a newline"
    );
}

#[test]
fn external_command_failure_omits_empty_stderr_block() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .env("FAKE_PODMAN_FAIL_STDERR", "")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "external command failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect container '{container}': 'podman' exited with status 1\n"
        ),
        "empty captured stderr must not render a blank stderr block"
    );
}

#[test]
fn inspect_failure_reports_error_and_leaves_existing_container_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_INSPECT", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "inspection failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: cannot inspect container '{container}': 'podman' exited with status 1\nfake podman inspect failure\n"
        ),
        "inspection error must name the failed operation, container, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
        ],
        "inspection failure must not start, stop, or remove the container"
    );
    assert!(
        workspace.container_running(&container),
        "container must be left untouched after inspection failure"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "inspection failure must not realize the image"
    );
}

#[test]
fn create_failure_reports_error_and_does_not_start_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_CREATE", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "container creation failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot create container '{container}' from image '{IMAGE_REF}': 'podman' exited with status 1\nfake podman create failure\n"
        ),
        "creation error must keep the creating state message and name the container, image, tool status, and raw stderr"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| call.first().is_some_and(|arg| arg != "start")),
        "creation failure must not attempt to start the container; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        !workspace.container_exists(&container),
        "failed create must not leave a container"
    );
}

#[test]
fn start_failure_for_new_container_reports_error() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_START", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "starting a new container failure must fail setup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: creating moat container '{container}'\nmoat-ctl: cannot start newly created container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "new-container start error must keep the creating state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.container_exists(&container),
        "container created before failed start should still exist"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must not be running"
    );
}

#[test]
fn start_failure_for_existing_stopped_container_reports_error_without_image_work() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_current_container(&container, false, &fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .env("FAKE_PODMAN_FAIL_START", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "starting an existing stopped container failure must fail setup",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "moat-ctl: starting moat container '{container}'\nmoat-ctl: cannot start existing container '{container}': 'podman' exited with status 1\nfake podman start failure\n"
        ),
        "existing-container start error must keep the starting state message and name the container, tool status, and raw stderr"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "existing container start failure must not realize the image"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.startup-handshake\"}}",
                &container,
            ]),
            string_args(&["start", &container]),
        ],
        "existing container start failure must not load or create the container"
    );
    assert!(
        !workspace.container_running(&container),
        "container whose start failed must remain stopped"
    );
}

#[test]
fn forbidden_podman_create_options_fail_before_invoking_tools() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let forbidden = [
        "--name",
        "--name=other-container",
        "--rm",
        "--rm=true",
        "--replace",
        "--replace=true",
    ];

    for option in forbidden {
        let output = workspace
            .command_with_podman_create_options(&project, &[option])
            .output()
            .expect("moat-ctl should run");

        assert_failure(
            &output,
            &format!("forbidden podman create option {option:?} should be rejected"),
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "moat-ctl: invalid podman create option '{option}': is not allowed because nix-moat manages container identity and persistence\n"
            ),
            "forbidden option error must name the rejected token in standard format"
        );
    }

    assert!(
        workspace.podman_calls().is_empty(),
        "forbidden podman create options must fail before invoking podman; actual: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "forbidden podman create options must fail before invoking nix-store; actual: {:?}",
        workspace.nix_store_calls()
    );
}

#[test]
fn podman_create_options_are_forwarded_verbatim_in_order_between_managed_flags_and_labels() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let options = [
        "--env",
        "MESSAGE=hello world",
        "--device=/dev/null",
        "--add-host",
        "example.test:127.0.0.1",
    ];
    let expected_fingerprint = expected_options_fingerprint(&options);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "allowed podman create options should be forwarded",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &options,
                &expected_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "consumer options must stay verbatim and ordered after base flags and before managed labels and image"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_fingerprint),
        "container must store the length-prefixed options fingerprint label"
    );
}

#[test]
fn reordering_podman_create_options_changes_fingerprint_and_recreates_running_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let first_options = ["--env", "A=1", "--env", "B=2"];
    let second_options = ["--env", "B=2", "--env", "A=1"];
    let first_fingerprint = expected_options_fingerprint(&first_options);
    let second_fingerprint = expected_options_fingerprint(&second_options);
    assert_ne!(
        first_fingerprint, second_fingerprint,
        "reordering options must change the expected fingerprint"
    );
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);

    let first_output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &first_options)
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first_output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial options creation should succeed",
    );
    workspace.clear_logs();

    let second_output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &second_options)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second_output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "reordered podman create options should recreate the container",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &second_options,
                &second_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "reordered options must stop, remove, recreate in new order, and start the running container"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(second_fingerprint),
        "recreated container must carry the reordered options fingerprint"
    );
}

#[test]
fn existing_running_container_with_missing_options_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_container_running(&container, true);
    workspace.set_container_label(&container, &moat_dev_shell_fingerprint);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "missing options-fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "missing options label must stop, remove, recreate with the label, and start the container"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "recreated container must carry the current options fingerprint"
    );
}

#[test]
fn existing_running_container_with_mismatching_options_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let options = ["--env", "MODE=selinux"];
    let expected_fingerprint = expected_options_fingerprint(&options);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let moat_dev_shell_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    workspace.set_running_with_labels(
        &container,
        true,
        &moat_dev_shell_fingerprint,
        &"0".repeat(64),
    );

    let output = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "mismatching options-fingerprint label should trigger recreation",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
            string_args(&["stop", &container]),
            string_args(&["rm", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call_with_watch_files(
                &project,
                &container,
                Some(&moat_dev_shell_fingerprint),
                &options,
                &expected_fingerprint,
                &["flake.lock"],
            ),
            string_args(&["start", &container]),
        ],
        "mismatching options label must recreate the running container with new options"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_fingerprint),
        "recreated container must carry the current options fingerprint"
    );
}

#[test]
fn old_style_container_name_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let old_container = format!("nix-moat-{}", project_id(&project));
    workspace.set_container_running(&old_container, true);
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "creating the readable container name should succeed",
    );
    assert!(
        workspace.container_exists(&old_container) && workspace.container_running(&old_container),
        "old-name container must be left untouched"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .all(|call| !call.iter().any(|argument| argument == &old_container)),
        "moat-ctl must never inspect, stop, remove, or otherwise touch old-name containers; actual calls: {:?}",
        workspace.podman_calls()
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "new readable-name container should be created and started"
    );
}

struct SeededCache {
    moat_dir: PathBuf,
    files: Vec<(&'static str, Vec<u8>)>,
    profile_target: PathBuf,
}

impl SeededCache {
    fn assert_intact(&self, context: &str) {
        for (name, expected) in &self.files {
            let actual = fs::read(self.moat_dir.join(name)).unwrap_or_else(|error| {
                panic!("{context}: cache file {name} should be readable: {error}")
            });
            assert_eq!(
                actual, *expected,
                "{context}: cache file {name} must remain unchanged"
            );
        }
        let profile_target = fs::read_link(self.moat_dir.join("profile")).unwrap_or_else(|error| {
            panic!("{context}: profile GC root should remain readable: {error}")
        });
        assert_eq!(
            profile_target, self.profile_target,
            "{context}: profile GC root must remain unchanged"
        );
    }
}

fn seed_devshell_cache(project: &Path, fingerprint: &str) -> SeededCache {
    const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
    let moat_dir = project.join(".nix-moat");
    fs::create_dir_all(&moat_dir).expect("cache directory should be creatable");
    let env_script = b"# cached devshell environment\n".to_vec();
    let closure_paths = b"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0\n".to_vec();
    let profile_export = b"FAKE_EXPORT\n".to_vec();
    let metadata = format!(
        "format-version=3\nmoat-devshell-fingerprint={fingerprint}\nprofile-target={PROFILE_TARGET}\nenv-script-sha256={}\nclosure-paths-sha256={}\nprofile-export-sha256={}\n",
        sha256_hex(&env_script),
        sha256_hex(&closure_paths),
        sha256_hex(&profile_export),
    );
    let cache = SeededCache {
        moat_dir: moat_dir.clone(),
        files: vec![
            (".gitignore", b"*\n".to_vec()),
            (".cache-marker", b"preserve-me\n".to_vec()),
            ("env.sh", env_script),
            ("closure-paths", closure_paths),
            ("profile.export", profile_export),
            ("metadata", metadata.into_bytes()),
        ],
        profile_target: PathBuf::from(PROFILE_TARGET),
    };
    for (name, contents) in &cache.files {
        fs::write(moat_dir.join(name), contents)
            .unwrap_or_else(|error| panic!("cache file {name} should be writable: {error}"));
    }
    std::os::unix::fs::symlink(&cache.profile_target, moat_dir.join("profile"))
        .expect("profile GC root symlink should be creatable");
    cache
}

#[test]
fn changed_podman_create_options_recreate_container_without_discarding_cached_devshell() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);

    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation should succeed",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(combined_fingerprint.clone()),
        "initial container must carry the combined fingerprint keying the seeded cache"
    );
    cache.assert_intact("initial container creation");
    workspace.clear_logs();

    let options = ["--env", "MODE=changed"];
    let expected_options = expected_options_fingerprint(&options);
    let second = workspace
        .command_with_watch_files_and_options(&project, &["flake.lock"], &options)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "changing only Podman creation options should recreate the container",
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_options),
        "recreated container must carry the updated options fingerprint"
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(combined_fingerprint),
        "options-only recreation must keep the combined moat devshell fingerprint unchanged"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "recreated container must be running"
    );
    cache.assert_intact("options-triggered container recreation");
}

#[test]
fn manual_teardown_preserves_cached_devshell_and_next_entry_recreates_container() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);

    let first = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &first,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "initial container creation should succeed",
    );
    let container_state = workspace.state_dir.join(&container);
    fs::remove_dir_all(&container_state)
        .expect("manual teardown should remove the container state");
    cache.assert_intact("manual teardown");
    workspace.clear_logs();

    let second = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &second,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "entry after manual teardown should create a fresh container",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(&project, &container, &[], EMPTY_OPTIONS_FINGERPRINT),
            string_args(&["start", &container]),
        ],
        "manual teardown must create and start a fresh container without stop or remove calls"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh container after manual teardown must be running"
    );
    cache.assert_intact("fresh container creation after manual teardown");
}

#[test]
fn changed_moat_image_arguments_leave_matching_container_and_cache_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let first = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");
    let creating = format!("creating moat container '{container}'");
    assert_success_with_states(
        &first,
        &[&creating, "waiting for moat server"],
        "initial container creation should succeed",
    );
    let combined_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let cache = seed_devshell_cache(&project, &combined_fingerprint);
    workspace.clear_logs();
    let changed_ref = "nix-moat:changed-image";
    let changed_path = "/nix/store/cccccccccccccccccccccccccccccccc-nix-moat-image";
    let changed_drv = "/nix/store/dddddddddddddddddddddddddddddddd-nix-moat-image.drv";

    let second = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .output()
        .expect("moat-ctl should run");
    assert_success_with_states(
        &second,
        &[],
        "changed image arguments should leave a matching container untouched",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.moat-devshell-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "changing only the image must not stop, remove, or recreate a matching container"
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "changed image must not be realized when the matching container is reused; actual: {:?}",
        workspace.nix_store_calls()
    );
    cache.assert_intact("changed image with reused container");
    fs::remove_dir_all(workspace.state_dir.join(&container))
        .expect("simulated manual teardown should remove the container");
    workspace.clear_logs();
    let third = workspace
        .command_with_config(
            &project,
            changed_ref,
            changed_path,
            changed_drv,
            &["flake.lock"],
            &[],
        )
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &third,
        &[&creating, "waiting for moat server"],
        "fresh container after manual teardown should use the changed image",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", changed_drv])],
        "fresh container must realize the changed image derivation"
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|argument| argument == "create"))
        .expect("fresh container creation must be recorded");
    assert!(
        create.contains(&changed_ref.to_owned()),
        "fresh container must use the changed image reference; actual create args: {create:?}"
    );
    cache.assert_intact("fresh container with changed image after manual teardown");
}

fn ctl_config_json(
    image_ref: &str,
    image_path: &str,
    image_drv: &str,
    watch_files: &[&str],
    podman_create_options: &[&str],
) -> String {
    ctl_config_json_with_name(
        "moat",
        image_ref,
        image_path,
        image_drv,
        watch_files,
        podman_create_options,
    )
}

fn ctl_config_json_with_name(
    moat_dev_shell_name: &str,
    image_ref: &str,
    image_path: &str,
    image_drv: &str,
    watch_files: &[&str],
    podman_create_options: &[&str],
) -> String {
    serde_json::json!({
        "imageRef": image_ref,
        "imagePath": image_path,
        "imageDrv": image_drv,
        "watchFiles": watch_files,
        "moatDevShellName": moat_dev_shell_name,
        "podmanCreateOptions": podman_create_options,
    })
    .to_string()
}

type InvalidCtlConfigCase = (&'static str, OsString, &'static str);

fn base_ctl_config_value() -> serde_json::Value {
    serde_json::json!({
        "imageRef": IMAGE_REF,
        "imagePath": IMAGE_PATH,
        "imageDrv": IMAGE_DRV,
        "watchFiles": [],
        "moatDevShellName": "moat",
        "podmanCreateOptions": [],
    })
}

fn invalid_ctl_config_syntax_cases() -> Vec<InvalidCtlConfigCase> {
    vec![
        ("malformed JSON", OsString::from("{"), "NIX_MOAT_CTL_CONFIG"),
        (
            "non-JSON",
            OsString::from("not json"),
            "NIX_MOAT_CTL_CONFIG",
        ),
        (
            "non-object JSON",
            OsString::from("[]"),
            "NIX_MOAT_CTL_CONFIG",
        ),
        (
            "duplicate imageRef field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[]}}"#
            )),
            "imageRef",
        ),
        (
            "duplicate watchFiles field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[]}}"#
            )),
            "watchFiles",
        ),
        (
            "duplicate moatDevShellName field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","moatDevShellName":"moat","podmanCreateOptions":[]}}"#
            )),
            "moatDevShellName",
        ),
        (
            "unknown field",
            OsString::from(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":"moat","podmanCreateOptions":[],"extra":true}}"#
            )),
            "extra",
        ),
        (
            "trailing data",
            OsString::from(format!(
                "{} {{}}",
                ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[])
            )),
            "trailing",
        ),
        (
            "malformed UTF-8",
            OsString::from_vec(b"{\"imageRef\":\"\xff\"}".to_vec()),
            "UTF-8",
        ),
        (
            "malformed UTF-8 moatDevShellName",
            OsString::from_vec(format!(
                r#"{{"imageRef":"{IMAGE_REF}","imagePath":"{IMAGE_PATH}","imageDrv":"{IMAGE_DRV}","watchFiles":[],"moatDevShellName":""#
            ).into_bytes().into_iter().chain([0xff]).chain(
                r#"","podmanCreateOptions":[]}"#.bytes()
            ).collect()),
            "UTF-8",
        ),
    ]
}

fn invalid_ctl_config_schema_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = invalid_ctl_config_missing_field_cases();
    cases.extend(invalid_ctl_config_field_cases());
    cases.extend(invalid_ctl_config_moat_devshell_name_cases());
    cases
}

fn invalid_ctl_config_missing_field_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for field in [
        "imageRef",
        "imagePath",
        "imageDrv",
        "watchFiles",
        "moatDevShellName",
        "podmanCreateOptions",
    ] {
        let mut value = base_ctl_config_value();
        value
            .as_object_mut()
            .expect("base config should be an object")
            .remove(field);
        cases.push(("missing field", OsString::from(value.to_string()), field));
    }
    cases
}

fn invalid_ctl_config_field_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for (label, field, invalid_value, expected_detail) in [
        (
            "wrong imageRef type",
            "imageRef",
            serde_json::json!(1),
            "expected a string",
        ),
        (
            "wrong imagePath type",
            "imagePath",
            serde_json::json!(true),
            "expected a string",
        ),
        (
            "wrong imageDrv type",
            "imageDrv",
            serde_json::json!(null),
            "expected a string",
        ),
        (
            "non-array watchFiles",
            "watchFiles",
            serde_json::json!("flake.lock"),
            "expected a sequence",
        ),
        (
            "wrong watchFiles entry type",
            "watchFiles",
            serde_json::json!([1]),
            "expected a string",
        ),
        (
            "wrong moatDevShellName type",
            "moatDevShellName",
            serde_json::json!(1),
            "expected a string",
        ),
        (
            "non-array podmanCreateOptions",
            "podmanCreateOptions",
            serde_json::json!("--rm"),
            "expected a sequence",
        ),
        (
            "wrong podmanCreateOptions entry type",
            "podmanCreateOptions",
            serde_json::json!([true]),
            "expected a string",
        ),
        (
            "empty imageRef",
            "imageRef",
            serde_json::json!(""),
            "imageRef",
        ),
        (
            "empty imagePath",
            "imagePath",
            serde_json::json!(""),
            "imagePath",
        ),
        (
            "empty imageDrv",
            "imageDrv",
            serde_json::json!(""),
            "imageDrv",
        ),
        (
            "empty watchFiles entry",
            "watchFiles",
            serde_json::json!([""]),
            "watchFiles",
        ),
        (
            "empty podmanCreateOptions entry",
            "podmanCreateOptions",
            serde_json::json!([""]),
            "podmanCreateOptions",
        ),
    ] {
        let mut value = base_ctl_config_value();
        value[field] = invalid_value;
        cases.push((label, OsString::from(value.to_string()), expected_detail));
    }
    cases
}

fn invalid_ctl_config_moat_devshell_name_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = Vec::new();
    for (label, invalid_value) in [
        ("empty moatDevShellName", ""),
        ("dotted moatDevShellName", "my.moat"),
        ("whitespace moatDevShellName", "my moat"),
        ("hash moatDevShellName", "moat#shell"),
        ("quoted moatDevShellName", "moat\"shell"),
        ("control-character moatDevShellName", "moat\nshell"),
        ("leading-digit moatDevShellName", "1moat"),
    ] {
        let mut value = base_ctl_config_value();
        value["moatDevShellName"] = serde_json::json!(invalid_value);
        cases.push((label, OsString::from(value.to_string()), "moatDevShellName"));
    }
    cases
}

fn invalid_ctl_config_cases() -> Vec<InvalidCtlConfigCase> {
    let mut cases = invalid_ctl_config_syntax_cases();
    cases.extend(invalid_ctl_config_schema_cases());
    cases
}

#[test]
fn missing_ctl_config_fails_even_with_command_line_arguments() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");

    let output = workspace
        .base_command(&project)
        .args([
            "--image-ref",
            IMAGE_REF,
            "--image-path",
            IMAGE_PATH,
            "--image-drv",
            IMAGE_DRV,
        ])
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "missing NIX_MOAT_CTL_CONFIG must fail even when old flags are passed",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: value is not set\n",
            "moat-ctl: hint: enter the host devshell\n",
        ),
        "missing configuration error must name the environment variable and include the host-devshell hint"
    );
    assert!(
        workspace.podman_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "missing configuration must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
        workspace.podman_calls(),
        workspace.nix_store_calls()
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "missing configuration must fail before any filesystem or cache action"
    );
}

#[test]
fn invalid_ctl_config_fails_before_tool_cache_or_container_actions() {
    for (label, value, expected_detail) in invalid_ctl_config_cases() {
        let workspace = Workspace::new();
        let project = workspace.create_project("project");
        let output = workspace
            .base_command(&project)
            .env("NIX_MOAT_CTL_CONFIG", &value)
            .output()
            .expect("moat-ctl should run");

        assert_failure(&output, &format!("{label} must fail startup"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
                && stderr.contains(expected_detail),
            "{label} error must start with the parsed configuration diagnostic and include the violated contract ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-ctl: hint: enter the host devshell"),
            "{label} error must include the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.podman_calls().is_empty() && workspace.nix_store_calls().is_empty(),
            "{label} must fail before invoking podman or nix-store; podman: {:?}, nix-store: {:?}",
            workspace.podman_calls(),
            workspace.nix_store_calls()
        );
        assert!(
            !project.join(".nix-moat").exists(),
            "{label} must fail before creating or modifying .nix-moat"
        );
        assert!(
            fs::read_dir(&workspace.state_dir)
                .expect("state directory should be readable")
                .next()
                .is_none(),
            "{label} must fail before touching container state"
        );
    }
}

#[test]
fn invalid_ctl_config_preserves_existing_cache() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let cache = seed_devshell_cache(&project, EMPTY_MOAT_DEV_SHELL_FINGERPRINT);
    let output = workspace
        .base_command(&project)
        .env("NIX_MOAT_CTL_CONFIG", "{")
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "malformed configuration must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-ctl: invalid environment variable NIX_MOAT_CTL_CONFIG: ")
            && stderr.contains("moat-ctl: hint: enter the host devshell"),
        "malformed configuration error must start with the parsed configuration diagnostic and include the host-devshell hint; actual: {stderr:?}"
    );
    cache.assert_intact("malformed configuration failure");
    assert!(
        workspace.podman_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "malformed configuration must not invoke podman or nix-store"
    );
}

#[test]
fn moat_ctl_ignores_command_line_arguments() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let output = workspace
        .command(&project)
        .args([
            "--image-ref",
            "ignored-image",
            "--image-path",
            "/ignored/image",
            "--image-drv",
            "/ignored/image.drv",
            "--watch-file",
            "missing-watch-file",
            "--podman-create-option",
            "--rm",
            "positional",
        ])
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "moat-ctl must ignore command-line arguments and use environment configuration",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", IMAGE_DRV])],
        "ignored arguments must not replace the configured image derivation"
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(
        create.contains(&IMAGE_REF.to_owned()) && !create.contains(&"ignored-image".to_owned()),
        "create must use the image reference from NIX_MOAT_CTL_CONFIG; actual: {create:?}"
    );
    assert_eq!(
        workspace.container_label(&container),
        None,
        "ignored --watch-file arguments must not create a moat devshell fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(None, &[])),
        "ignored --watch-file arguments must not enter the launcher configuration"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "ignored --podman-create-option arguments must not enter the options fingerprint"
    );
}

#[test]
fn child_processes_never_inherit_ctl_config() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "fresh entry with environment configuration should succeed",
    );
    workspace.assert_children_did_not_inherit_ctl_config("fresh entry");
}

#[test]
fn manual_invocations_reuse_exported_config_and_refresh_on_reentry() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let first_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &[], &[]);
    let second_config = ctl_config_json(IMAGE_REF, IMAGE_PATH, IMAGE_DRV, &["flake.lock"], &[]);
    let script = r#"
set -eu
moat_ctl=$1
first=$2
second=$3
export NIX_MOAT_CTL_CONFIG="$first"
"$moat_ctl" >/dev/null
if [ "$NIX_MOAT_CTL_CONFIG" != "$first" ]; then
  printf 'parent config changed after first invocation\n' >&2
  exit 1
fi
export NIX_MOAT_CTL_CONFIG="$second"
"$moat_ctl" >/dev/null
if [ "$NIX_MOAT_CTL_CONFIG" != "$second" ]; then
  printf 'parent config changed after second invocation\n' >&2
  exit 1
fi
"#;
    let output = workspace
        .base_command_with_program(&shell_path(), &project)
        .args([
            "-c",
            script,
            "sh",
            MOAT_CTL_BIN,
            &first_config,
            &second_config,
        ])
        .output()
        .expect("shell script should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
            &format!("recreating moat container '{container}'"),
            "waiting for moat server",
        ],
        "exported NIX_MOAT_CTL_CONFIG must survive moat-ctl invocations and be refreshed by re-exporting",
    );
    let create_count = workspace
        .podman_calls()
        .into_iter()
        .filter(|call| call.first().is_some_and(|arg| arg == "create"))
        .count();
    assert_eq!(
        create_count,
        2,
        "re-exporting refreshed configuration with a new watch file must recreate the container; calls: {:?}",
        workspace.podman_calls()
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(fingerprint.clone()),
        "second manual invocation must use the refreshed watch-files configuration"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(Some(&fingerprint), &["flake.lock"])),
        "second manual invocation must create the container with the refreshed launcher configuration"
    );
    workspace.assert_children_did_not_inherit_ctl_config("manual invocations");
}

#[test]
fn ctl_config_serializes_special_characters_safely() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    let image_ref = "nix-moat:test \"quoted\" back\\slash naïve";
    let image_path = "/nix/store/1111 path with spaces \"quotes\" and 'single' naïve/image";
    let image_drv = "/nix/store/2222-drv \"quoted\" back\\slash naïve/image.drv";
    let watch_files = [
        "spaced name.lock",
        "quoted \"name\".lock",
        "back\\slash.lock",
        "naïve-日本語.lock",
    ];
    for (index, watch_file) in watch_files.iter().enumerate() {
        fs::write(project.join(watch_file), format!("content-{index}")).unwrap_or_else(|error| {
            panic!("watch file {watch_file:?} should be writable: {error}")
        });
    }
    let options = [
        "--env",
        "MESSAGE=quoted \"value\" back\\slash naïve",
        "--add-host",
        "example.test:127.0.0.1",
    ];
    let expected_moat_dev_shell_fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[
            ("back\\slash.lock", Some("content-2")),
            ("naïve-日本語.lock", Some("content-3")),
            ("quoted \"name\".lock", Some("content-1")),
            ("spaced name.lock", Some("content-0")),
        ],
    );
    let expected_options_fingerprint = expected_options_fingerprint(&options);

    let output = workspace
        .command_with_config(
            &project,
            image_ref,
            image_path,
            image_drv,
            &watch_files,
            &options,
        )
        .output()
        .expect("moat-ctl should run");

    assert_success_with_states(
        &output,
        &[
            &format!("creating moat container '{container}'"),
            "waiting for moat server",
        ],
        "JSON-special values in NIX_MOAT_CTL_CONFIG should be accepted safely",
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![string_args(&["--realise", image_drv])],
        "image derivation with JSON-special characters must be passed verbatim to nix-store"
    );
    assert!(
        workspace
            .podman_calls()
            .iter()
            .any(|call| call == &string_args(&["load", "-i", image_path])),
        "image path with JSON-special characters must be passed verbatim to podman load; calls: {:?}",
        workspace.podman_calls()
    );
    let create = workspace
        .podman_calls()
        .into_iter()
        .find(|call| call.first().is_some_and(|arg| arg == "create"))
        .expect("fresh entry must create a container");
    assert!(create.contains(&image_ref.to_owned()));
    for option in options {
        assert!(
            create.contains(&option.to_owned()),
            "create must forward option {option:?} verbatim; actual: {create:?}"
        );
    }
    assert_eq!(
        workspace.container_label(&container),
        Some(expected_moat_dev_shell_fingerprint.clone()),
        "special-character watch files must fingerprint normally"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_options_fingerprint),
        "special-character options must fingerprint normally"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(launcher_config_json(
            Some(&expected_moat_dev_shell_fingerprint),
            &watch_files
        )),
        "container environment must preserve the special-character watch files in order"
    );
}
