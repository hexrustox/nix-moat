//! Black-box integration tests for the compiled `moat-launcher` executable.
//!
//! Each test runs `moat-launcher` in a temporary project root with fake `nix`,
//! `nix-store`, and `moat-server` executables recording every invocation.

use std::env;
use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[expect(
    dead_code,
    reason = "tests/common is shared across integration test crates that each use a subset"
)]
mod common;

#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

use common::{
    expected_moat_dev_shell_fingerprint, launcher_config_json_with_devshell_name,
    launcher_state_frame,
};
use support::process::{RunningChild, run_command};

const LAUNCHER_BIN: &str = env!("CARGO_BIN_EXE_moat-launcher");
const GENERATING_CACHE_PHRASE: &str = "generating moat devshell cache";
const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
const CLOSURE_PATH: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0";
const WATCH_FILES: &[&str] = &["flake.nix"];
const FLAKE_NIX_CONTENT: &str = "{}\n";
const MOAT_DEV_SHELL_FINGERPRINT: &str =
    "6b99ad9d68ad54c65fc70ac6e2c85fd29160be79dd6842c3735a7b8632d8fcf4";

struct Workspace {
    root: PathBuf,
    project: PathBuf,
    fake_bin: PathBuf,
    server_bin: PathBuf,
    snapshot_root: PathBuf,
    nix_log: PathBuf,
    nix_cwd_log: PathBuf,
    nix_store_log: PathBuf,
    server_log: PathBuf,
    hook_log: PathBuf,
    nix_env_log: PathBuf,
    nix_store_env_log: PathBuf,
    bash_env_log: PathBuf,
    server_env_log: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        Self::with_project_name("project")
    }

    fn with_project_name(project_name: &str) -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

        let base = env::temp_dir();
        for _ in 0..1_000 {
            let id = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!(
                "nix-moat-launcher-test-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&root) {
                Ok(()) => {
                    fs::set_permissions(&root, Permissions::from_mode(0o700))
                        .expect("test workspace should be chmod-able");
                    let project = root.join(project_name);
                    fs::create_dir(&project).expect("project directory should be creatable");
                    fs::write(project.join("flake.nix"), FLAKE_NIX_CONTENT)
                        .expect("flake.nix should be writable");
                    let fake_bin = root.join("fake-bin");
                    fs::create_dir(&fake_bin).expect("fake bin directory should be creatable");
                    let server_bin = root.join("server-bin");
                    fs::create_dir(&server_bin).expect("server bin directory should be creatable");
                    let snapshot_root = root.join("snapshots");
                    fs::create_dir(&snapshot_root).expect("snapshot directory should be creatable");
                    let nix_log = root.join("nix.log");
                    let nix_cwd_log = root.join("nix-cwd.log");
                    let nix_store_log = root.join("nix-store.log");
                    let server_log = root.join("server.log");
                    let hook_log = root.join("hook.log");
                    let nix_env_log = root.join("nix-env.log");
                    let nix_store_env_log = root.join("nix-store-env.log");
                    let bash_env_log = root.join("bash-env.log");
                    let server_env_log = root.join("server-env.log");
                    for path in [
                        &nix_log,
                        &nix_cwd_log,
                        &nix_store_log,
                        &server_log,
                        &hook_log,
                        &nix_env_log,
                        &nix_store_env_log,
                        &bash_env_log,
                        &server_env_log,
                    ] {
                        fs::write(path, "").expect("test log should be creatable");
                    }
                    write_script(&fake_bin, "nix", FAKE_NIX_SCRIPT, &sh_path());
                    write_script(&fake_bin, "nix-store", FAKE_NIX_STORE_SCRIPT, &sh_path());
                    write_script(
                        &server_bin,
                        "moat-server",
                        FAKE_MOAT_SERVER_SCRIPT,
                        &bash_path(),
                    );
                    let project =
                        fs::canonicalize(&project).expect("project root should canonicalize");
                    return Self {
                        root,
                        project,
                        fake_bin,
                        server_bin,
                        snapshot_root,
                        nix_log,
                        nix_cwd_log,
                        nix_store_log,
                        server_log,
                        hook_log,
                        nix_env_log,
                        nix_store_env_log,
                        bash_env_log,
                        server_env_log,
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

    fn base_command(&self) -> Command {
        let mut command = Command::new(LAUNCHER_BIN);
        command
            .current_dir(&self.project)
            .env("FAKE_NIX_LOG", &self.nix_log)
            .env("FAKE_NIX_CWD_LOG", &self.nix_cwd_log)
            .env("FAKE_NIX_STORE_LOG", &self.nix_store_log)
            .env("FAKE_SERVER_LOG", &self.server_log)
            .env("FAKE_HOOK_LOG", &self.hook_log)
            .env("FAKE_SNAPSHOT_ROOT", &self.snapshot_root)
            .env("FAKE_PROFILE_TARGET", PROFILE_TARGET)
            .env("FAKE_CLOSURE_PATH", CLOSURE_PATH)
            .env("FAKE_NIX_ENV_LOG", &self.nix_env_log)
            .env("FAKE_NIX_STORE_ENV_LOG", &self.nix_store_env_log)
            .env("FAKE_BASH_ENV_LOG", &self.bash_env_log)
            .env("FAKE_SERVER_ENV_LOG", &self.server_env_log)
            .env("NIX_MOAT_SERVER_PATH", self.server_bin.join("moat-server"))
            .env_remove("NIX_MOAT_LAUNCHER_CONFIG");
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

    fn launcher(&self) -> Command {
        self.launcher_with_watch_files(MOAT_DEV_SHELL_FINGERPRINT, WATCH_FILES)
    }

    fn launcher_without_config(&self) -> Command {
        self.base_command()
    }

    fn launcher_with_watch_files(&self, fingerprint: &str, watch_files: &[&str]) -> Command {
        self.launcher_with_optional_fingerprint(Some(fingerprint), watch_files)
    }

    fn launcher_with_optional_fingerprint(
        &self,
        fingerprint: Option<&str>,
        watch_files: &[&str],
    ) -> Command {
        self.launcher_with_optional_fingerprint_and_name("moat", fingerprint, watch_files)
    }

    fn launcher_with_moat_devshell_name(&self, moat_dev_shell_name: &str) -> Command {
        let fingerprint = expected_moat_dev_shell_fingerprint(
            moat_dev_shell_name,
            &[("flake.nix", Some(FLAKE_NIX_CONTENT))],
        );
        self.launcher_with_optional_fingerprint_and_name(
            moat_dev_shell_name,
            Some(&fingerprint),
            WATCH_FILES,
        )
    }

    fn launcher_with_name_watch_files_and_store_paths(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: &str,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            moat_dev_shell_name,
            Some(fingerprint),
            watch_files,
            profile_target,
            closure_path,
        )
    }

    fn launcher_with_optional_fingerprint_and_name(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: Option<&str>,
        watch_files: &[&str],
    ) -> Command {
        let mut command = self.base_command();
        command.env(
            "NIX_MOAT_LAUNCHER_CONFIG",
            launcher_config_json_with_devshell_name(moat_dev_shell_name, fingerprint, watch_files),
        );
        command
    }

    fn launcher_with_fingerprint_and_store_paths(
        &self,
        fingerprint: &str,
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(fingerprint),
            WATCH_FILES,
            profile_target,
            closure_path,
        )
    }

    fn launcher_with_watch_files_and_store_paths(
        &self,
        fingerprint: &str,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        self.launcher_with_optional_fingerprint_and_store_paths(
            Some(fingerprint),
            watch_files,
            profile_target,
            closure_path,
        )
    }

    fn launcher_with_optional_fingerprint_and_store_paths(
        &self,
        fingerprint: Option<&str>,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            fingerprint,
            watch_files,
            profile_target,
            closure_path,
        )
    }

    fn launcher_with_optional_fingerprint_and_name_and_store_paths(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: Option<&str>,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        let mut command = self.launcher_with_optional_fingerprint_and_name(
            moat_dev_shell_name,
            fingerprint,
            watch_files,
        );
        command
            .env("FAKE_PROFILE_TARGET", profile_target)
            .env("FAKE_CLOSURE_PATH", closure_path);
        command
    }

    fn create_store_path(&self, name: &str) -> PathBuf {
        let path = self.root.join("store").join(name);
        fs::create_dir_all(&path)
            .unwrap_or_else(|error| panic!("store path {path:?} should be creatable: {error}"));
        path
    }

    fn create_store_paths(&self) -> (PathBuf, PathBuf) {
        (
            self.create_store_path(store_path_basename(PROFILE_TARGET)),
            self.create_store_path(store_path_basename(CLOSURE_PATH)),
        )
    }

    fn prime_cache(&self, fingerprint: &str, profile_target: &Path, closure_path: &Path) {
        let output = run_command(
            &mut self.launcher_with_fingerprint_and_store_paths(
                fingerprint,
                profile_target,
                closure_path,
            ),
            "moat-launcher should run",
        );
        assert_success(&output, "first start should generate the cache");
        self.clear_logs();
    }

    fn clear_logs(&self) {
        for path in [
            &self.nix_log,
            &self.nix_cwd_log,
            &self.nix_store_log,
            &self.server_log,
            &self.hook_log,
            &self.nix_env_log,
            &self.nix_store_env_log,
            &self.bash_env_log,
            &self.server_env_log,
        ] {
            fs::write(path, "")
                .unwrap_or_else(|error| panic!("test log {path:?} should be truncatable: {error}"));
        }
    }

    fn assert_children_did_not_inherit_launcher_environment(&self, context: &str) {
        for (process, path) in [
            ("nix", &self.nix_env_log),
            ("nix-store", &self.nix_store_env_log),
            ("bash", &self.bash_env_log),
            ("moat-server", &self.server_env_log),
        ] {
            let contents = fs::read_to_string(path).unwrap_or_else(|error| {
                panic!("{context}: {process} env log should be readable: {error}")
            });
            for line in contents.lines() {
                if let Some(value) = line.strip_prefix("launcher-config=") {
                    assert_eq!(
                        value, "<unset>",
                        "{context}: {process} must not inherit NIX_MOAT_LAUNCHER_CONFIG; actual log: {contents:?}"
                    );
                } else if let Some(value) = line.strip_prefix("server-path=") {
                    assert_eq!(
                        value, "<unset>",
                        "{context}: {process} must not inherit NIX_MOAT_SERVER_PATH; actual log: {contents:?}"
                    );
                } else {
                    panic!(
                        "{context}: {process} wrote an unexpected environment log line: {line:?}"
                    );
                }
            }
        }
    }

    fn nix_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.nix_log).expect("nix log should be readable"))
    }

    fn print_dev_env_calls(&self) -> Vec<Vec<String>> {
        self.nix_calls()
            .into_iter()
            .filter(|call| {
                call.first()
                    .is_some_and(|argument| argument == "print-dev-env")
            })
            .collect()
    }

    fn archive_calls(&self) -> Vec<Vec<String>> {
        self.nix_calls()
            .into_iter()
            .filter(|call| call.first().is_some_and(|argument| argument == "flake"))
            .collect()
    }

    fn nix_store_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.nix_store_log).expect("nix-store log should be readable"))
    }

    fn nix_cwds(&self) -> Vec<String> {
        fs::read_to_string(&self.nix_cwd_log)
            .expect("nix cwd log should be readable")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn server_log(&self) -> String {
        fs::read_to_string(&self.server_log).expect("server log should be readable")
    }

    fn hook_log(&self) -> String {
        fs::read_to_string(&self.hook_log).expect("hook log should be readable")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn find_program(name: &str, fallback: &str) -> PathBuf {
    if let Some(paths) = env::var_os("PATH") {
        for directory in env::split_paths(&paths) {
            let candidate = directory.join(name);
            if let Ok(metadata) = fs::metadata(&candidate)
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return fs::canonicalize(&candidate).unwrap_or(candidate);
            }
        }
    }
    PathBuf::from(fallback)
}

fn store_path_basename(store_path: &str) -> &str {
    Path::new(store_path)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("store path should have a UTF-8 basename")
}

fn sh_path() -> PathBuf {
    find_program("sh", "/bin/sh")
}

fn bash_path() -> PathBuf {
    find_program("bash", "/bin/bash")
}

fn write_script(directory: &Path, name: &str, body: &str, interpreter: &Path) {
    let path = directory.join(name);
    let script = format!("#!{}\n{body}\n", interpreter.display());
    fs::write(&path, script)
        .unwrap_or_else(|error| panic!("failed to write script {path:?}: {error}"));
    fs::set_permissions(&path, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to chmod script {path:?}: {error}"));
}

const FAKE_NIX_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_NIX_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_NIX_ENV_LOG"
  printf 'server-path=%s\n' "${NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_NIX_ENV_LOG"
fi
printf 'CALL\n' >> "$FAKE_NIX_LOG"
printf '%s\n' "$PWD" >> "$FAKE_NIX_CWD_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_NIX_LOG"
done

if [ -n "${FAKE_NIX_BEFORE_HOOK:-}" ]; then
  eval "$FAKE_NIX_BEFORE_HOOK" || exit 1
fi

if [ "${FAKE_NIX_FAIL:-0}" = "1" ]; then
  if [ "${FAKE_NIX_FAIL_STDERR+x}" = x ]; then
    printf '%s' "$FAKE_NIX_FAIL_STDERR" >&2
  else
    printf 'fake nix failure\n' >&2
  fi
  exit "${FAKE_NIX_FAIL_STATUS:-1}"
fi

if [ "$1" = "flake" ]; then
  if [ "$2" != "archive" ]; then
    printf 'unexpected nix flake subcommand: %s\n' "$2" >&2
    exit 1
  fi
  shift 2
  json=0
  no_update_lock=0
  source=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --json)
        json=1
        shift
        ;;
      --no-update-lock-file)
        no_update_lock=1
        shift
        ;;
      .)
        source=.
        shift
        ;;
      *)
        printf 'unexpected nix flake archive argument: %s\n' "$1" >&2
        exit 1
        ;;
    esac
  done
  if [ "$json" != "1" ] || [ "$no_update_lock" != "1" ] || [ -z "$source" ]; then
    printf 'nix flake archive requires --json --no-update-lock-file .\n' >&2
    exit 1
  fi
  if [ "${FAKE_NIX_LOCK_FAIL:-0}" = "1" ]; then
    printf "error: flake '%s' does not have an up-to-date lock file\n" "$PWD" >&2
    exit 1
  fi
  mkdir -p "$FAKE_SNAPSHOT_ROOT"
  counter_file="$FAKE_SNAPSHOT_ROOT/counter"
  count=0
  if [ -f "$counter_file" ]; then
    count=$(cat "$counter_file")
  fi
  count=$((count + 1))
  printf '%s\n' "$count" > "$counter_file"
  snapshot_dir="$FAKE_SNAPSHOT_ROOT/snapshot-$count"
  rm -rf "$snapshot_dir"
  mkdir -p "$snapshot_dir"
  cp -a "$PWD/." "$snapshot_dir/"
  rm -rf "$snapshot_dir/.nix-moat"
  if [ -n "${FAKE_NIX_SNAPSHOT_HOOK:-}" ]; then
    (cd "$snapshot_dir" && eval "$FAKE_NIX_SNAPSHOT_HOOK") || exit 1
  fi
  printf '{"inputs":{},"path":"%s"}\n' "$snapshot_dir"
  exit 0
fi

if [ "$1" != "print-dev-env" ]; then
  printf 'unexpected nix arguments: %s\n' "$*" >&2
  exit 1
fi

if [ "${FAKE_NIX_FAIL_PRINT_DEV_ENV:-0}" = "1" ]; then
  if [ "${FAKE_NIX_PRINT_DEV_ENV_STDERR+x}" = x ]; then
    printf '%s' "$FAKE_NIX_PRINT_DEV_ENV_STDERR" >&2
  else
    printf 'fake nix print-dev-env failure\n' >&2
  fi
  exit "${FAKE_NIX_PRINT_DEV_ENV_STATUS:-1}"
fi

profile=""
installable=""
shift
while [ $# -gt 0 ]; do
  case "$1" in
    --profile)
      profile=$2
      shift 2
      ;;
    *#*)
      installable=$1
      shift
      ;;
    *)
      printf 'unexpected nix print-dev-env argument: %s\n' "$1" >&2
      exit 1
      ;;
  esac
done

if [ -z "$profile" ] || [ -z "$installable" ]; then
  printf 'missing --profile or flake installable argument\n' >&2
  exit 1
fi

if [ -n "${FAKE_NIX_AVAILABLE_OUTPUT:-}" ]; then
  attribute=${installable##*#}
  if [ "$attribute" != "$FAKE_NIX_AVAILABLE_OUTPUT" ]; then
    printf "error: flake '%s' does not provide attribute '%s'\n" "${installable%%#*}" "$attribute" >&2
    exit 1
  fi
fi

ln -s "$FAKE_PROFILE_TARGET" "${profile}-1-link"
ln -s "${profile##*/}-1-link" "$profile"

if [ "${FAKE_NIX_FAIL_ENV:-0}" = "1" ]; then
  printf 'return %s\n' "${FAKE_NIX_FAIL_ENV_STATUS:-1}"
  exit 0
fi

cat <<'ENV'
unset shellHook
if [ -n "${FAKE_BASH_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_BASH_ENV_LOG"
  printf 'server-path=%s\n' "${NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_BASH_ENV_LOG"
fi
export PATH
FAKE_DEVSHELL_VARIABLE=from-devshell
export FAKE_DEVSHELL_VARIABLE
FAKE_DEVSHELL_PLAIN=plain-devshell
fake_devshell_function () {
  printf 'function:%s\n' "$1"
}
shellHook='printf "hook\n" >> "$FAKE_HOOK_LOG"'
export shellHook
eval "${shellHook:-}"
ENV
"#;

fn bind_startup_listener(project: &Path) -> UnixListener {
    let moat_dir = project.join(".nix-moat");
    fs::create_dir_all(&moat_dir)
        .unwrap_or_else(|error| panic!("failed to create moat directory {moat_dir:?}: {error}"));
    UnixListener::bind(moat_dir.join("startup.sock"))
        .unwrap_or_else(|error| panic!("failed to bind test startup socket: {error}"))
}

#[test]
fn cache_miss_sends_one_launcher_state_frame_before_snapshot_creation() {
    let workspace = Workspace::new();
    let listener = bind_startup_listener(&workspace.project);
    let marker = workspace.root.join("state-frame-received");
    let marker_for_thread = marker.clone();
    let acceptor = thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("test startup listener should accept nonblocking");
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "input: cache miss launch; expected: moat-launcher connects to startup socket within 30s; actual: no connection before deadline"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!(
                    "input: cache miss startup listener accept; expected: success; actual error: {error}"
                ),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("accepted startup connection should switch to blocking");
        let mut frame = Vec::new();
        stream
            .read_to_end(&mut frame)
            .expect("test should read the launcher state frame");
        fs::write(&marker_for_thread, "received\n")
            .expect("test should record the received launcher state frame");
        (listener, frame)
    });

    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_STATE_RECEIVED_MARKER", &marker)
            .env(
                "FAKE_NIX_BEFORE_HOOK",
                r#"if [ "$1" = "flake" ] && [ "$2" = "archive" ]; then
  count=0
  while [ ! -e "$FAKE_STATE_RECEIVED_MARKER" ]; do
    count=$((count + 1))
    if [ "$count" -ge 3000 ]; then
      printf 'launcher state frame was not received before snapshot creation\n' >&2
      exit 1
    fi
    sleep 0.01
  done
fi"#,
            ),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "input: cache miss with startup listener; expected: state frame before snapshot creation and exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache miss; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache miss with startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
    let (listener, frame) = acceptor
        .join()
        .expect("input: cache miss startup acceptor; expected: thread completion; actual: panic");
    let expected_frame = launcher_state_frame(GENERATING_CACHE_PHRASE);
    assert_eq!(
        frame, expected_frame,
        "input: cache miss launcher state; expected frame bytes: {expected_frame:?}; actual: {frame:?}"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: cache miss after first state frame; expected: no second connection; actual: connection accepted"
        ),
        Err(error) => panic!(
            "input: cache miss extra-frame check; expected: WouldBlock; actual error: {error}"
        ),
    }
}

#[test]
fn cache_miss_without_startup_listener_still_starts_moat_server() {
    let workspace = Workspace::new();
    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");

    assert_success(
        &output,
        "input: cache miss with no startup listener; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache miss with no startup listener; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache miss with no startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
}

#[test]
fn cache_hit_sends_no_launcher_state_frame() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let listener = bind_startup_listener(&workspace.project);

    let output = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "input: cache hit with startup listener; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: cache hit; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: cache hit with startup listener; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
    listener
        .set_nonblocking(true)
        .expect("test startup listener should switch to nonblocking");
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!(
            "input: cache hit with startup listener; expected: no connection; actual: connection accepted"
        ),
        Err(error) => panic!(
            "input: cache hit extra-frame check; expected: WouldBlock; actual error: {error}"
        ),
    }
}

#[test]
fn cache_miss_ignores_unconnectable_startup_socket() {
    let workspace = Workspace::new();
    let listener = bind_startup_listener(&workspace.project);
    drop(listener);

    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");

    assert_success(
        &output,
        "input: stale startup socket connect failure; expected: launch succeeds with exit status 0",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "input: stale startup socket connect failure; expected: empty launcher stderr; actual: {stderr:?}"
    );
    let server_log = workspace.server_log();
    assert_eq!(
        server_log, "started\n",
        "input: stale startup socket connect failure; expected server log: \"started\\n\"; actual: {server_log:?}"
    );
}

const FAKE_NIX_STORE_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_NIX_STORE_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
  printf 'server-path=%s\n' "${NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
fi
printf 'CALL\n' >> "$FAKE_NIX_STORE_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_NIX_STORE_LOG"
done

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

case "$1" in
  --query)
    if [ "${FAKE_NIX_STORE_FAIL_QUERY:-0}" = "1" ]; then
      fail "fake nix-store query failure"
    fi
    if [ "$2" != "--requisites" ]; then
      fail "unexpected query args: $*"
    fi
    printf '%s\n' "$3" "$FAKE_CLOSURE_PATH"
    ;;
  --export)
    if [ "${FAKE_NIX_STORE_FAIL_EXPORT:-0}" = "1" ]; then
      fail "fake nix-store export failure"
    fi
    printf 'FAKE_EXPORT\n'
    ;;
  --realise)
    if [ "${FAKE_NIX_STORE_FAIL_REALISE:-0}" = "1" ]; then
      fail "fake nix-store realise failure"
    fi
    shift
    if [ $# -eq 0 ]; then
      fail "missing realise paths"
    fi
    for path in "$@"; do
      case "$path" in
        -*) fail "unexpected realise argument: $path" ;;
      esac
      mkdir -p -- "$path" || fail "failed to create realised path: $path"
      printf '%s\n' "$path"
    done
    ;;
  --import)
    if [ "${FAKE_NIX_STORE_FAIL_IMPORT:-0}" = "1" ]; then
      fail "fake nix-store import failure"
    fi
    import_data=$(cat)
    if [ -z "$import_data" ]; then
      fail "empty import input"
    fi
    mkdir -p -- "$FAKE_PROFILE_TARGET" || fail "failed to import profile target"
    printf '%s\n' "$FAKE_PROFILE_TARGET"
    ;;
  --add)
    if [ "${FAKE_NIX_STORE_FAIL_ADD:-0}" = "1" ]; then
      fail "fake nix-store add failure"
    fi
    shift
    if [ $# -ne 1 ]; then
      fail "unexpected add args: $*"
    fi
    mkdir -p "$FAKE_SNAPSHOT_ROOT"
    add_counter_file="$FAKE_SNAPSHOT_ROOT/add-counter"
    add_count=0
    if [ -f "$add_counter_file" ]; then
      add_count=$(cat "$add_counter_file")
    fi
    add_count=$((add_count + 1))
    printf '%s\n' "$add_count" > "$add_counter_file"
    added_snapshot="$FAKE_SNAPSHOT_ROOT/store-$add_count"
    rm -rf "$added_snapshot"
    mkdir -p "$added_snapshot"
    cp -a "$1/." "$added_snapshot/"
    printf '%s\n' "$added_snapshot"
    ;;
  --add-root)
    if [ "${FAKE_NIX_STORE_FAIL_ADD_ROOT:-0}" = "1" ] || { [ "${FAKE_NIX_STORE_FAIL_ADD_ROOT_ONCE:-0}" = "1" ] && [ ! -e "${FAKE_NIX_STORE_LOG}.add-root-failed" ]; }; then
      : > "${FAKE_NIX_STORE_LOG}.add-root-failed"
      fail "fake nix-store add-root failure"
    fi
    if [ "$3" != "--realise" ]; then
      fail "unexpected add-root args: $*"
    fi
    ln -sfn "$4" "$2"
    printf '%s\n' "$2"
    ;;
  *)
    fail "unsupported nix-store command: $*"
    ;;
esac
"#;

const FAKE_MOAT_SERVER_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_SERVER_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
  printf 'server-path=%s\n' "${NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
fi
printf 'started\n' >> "$FAKE_SERVER_LOG"
if [ "${FAKE_SERVER_WAIT_FOR_RELEASE:-0}" = "1" ]; then
  printf 'server-ready\n' > "${FAKE_SERVER_READY_FILE:?}"
  while [ ! -e "${FAKE_SERVER_RELEASE_FILE:?}" ]; do
    sleep 0.01
  done
fi
printf 'variable=%s\n' "${FAKE_DEVSHELL_VARIABLE:-<unset>}"
printf 'plain=%s\n' "${FAKE_DEVSHELL_PLAIN:-<unset>}"
if declare -F fake_devshell_function >/dev/null 2>&1; then
  fake_devshell_function from-server
else
  printf 'function=<missing>\n'
fi
count=0
while IFS= read -r _line; do
  count=$((count + 1))
done < "$FAKE_HOOK_LOG"
printf 'hook-count=%s\n' "$count"
"#;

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

type InvalidLauncherConfigCase = (&'static str, OsString, &'static str);

fn active_fingerprint_json(fingerprint: &str) -> String {
    format!(r#"{{"state":"active","fingerprint":"{fingerprint}"}}"#)
}

fn empty_fingerprint_json() -> &'static str {
    r#"{"state":"empty"}"#
}

fn invalid_launcher_config_syntax_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    vec![
        (
            "malformed JSON",
            OsString::from("{"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "non-JSON",
            OsString::from("not json"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "non-object JSON",
            OsString::from("[]"),
            "NIX_MOAT_LAUNCHER_CONFIG",
        ),
        (
            "duplicate fingerprint field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
        (
            "duplicate watch files field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
        (
            "duplicate moatDevShellName field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat","moatDevShellName":"moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "unknown field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat","extra":true}}"#
            )),
            "extra",
        ),
        (
            "old fingerprint field name",
            OsString::from(format!(
                r#"{{"watchFilesFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "watchFilesFingerprint",
        ),
        (
            "trailing data",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}} {{}}"#
            )),
            "trailing",
        ),
        (
            "malformed UTF-8",
            OsString::from_vec(
                b"{\"moatDevShellFingerprint\":{\"state\":\"active\",\"fingerprint\":\"\xff\"},\"watchFiles\":[\"flake.nix\"],\"moatDevShellName\":\"moat\"}".to_vec(),
            ),
            "UTF-8",
        ),
        (
            "malformed UTF-8 moatDevShellName",
            OsString::from_vec(
                format!(
                    r#"{{"moatDevShellFingerprint":{active},"watchFiles":["flake.nix"],"moatDevShellName":""#
                )
                .into_bytes()
                .into_iter()
                .chain([0xff])
                .chain("}".bytes())
                .collect(),
            ),
            "UTF-8",
        ),
    ]
}

fn invalid_launcher_config_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_watch_schema_cases();
    cases.extend(invalid_launcher_moat_devshell_name_schema_cases());
    cases
}

fn invalid_launcher_watch_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_fingerprint_schema_cases();
    cases.extend(invalid_launcher_watch_files_schema_cases());
    cases
}

fn invalid_launcher_fingerprint_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    let empty = empty_fingerprint_json();
    vec![
        (
            "missing fingerprint field",
            OsString::from(r#"{"watchFiles":[],"moatDevShellName":"moat"}"#),
            "moatDevShellFingerprint",
        ),
        (
            "legacy string fingerprint",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":"{fp}","watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moat devshell fingerprint",
        ),
        (
            "legacy null fingerprint",
            OsString::from(
                r#"{"moatDevShellFingerprint":null,"watchFiles":[],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "wrong fingerprint type",
            OsString::from(
                r#"{"moatDevShellFingerprint":1,"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint missing state",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{{"fingerprint":"{fp}"}},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "state",
        ),
        (
            "active fingerprint missing value",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "fingerprint",
        ),
        (
            "empty fingerprint with content",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"empty","fingerprint":"unexpected"},"watchFiles":[],"moatDevShellName":"moat"}"#,
            ),
            "fingerprint",
        ),
        (
            "empty fingerprint",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":""},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint containing CR",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\rbreak"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "fingerprint containing LF",
            OsString::from(
                r#"{"moatDevShellFingerprint":{"state":"active","fingerprint":"line\nbreak"},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}"#,
            ),
            "moat devshell fingerprint",
        ),
        (
            "empty fingerprint with non-empty watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":["flake.nix"],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
        (
            "digest fingerprint with empty watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[],"moatDevShellName":"moat"}}"#
            )),
            "moatDevShellFingerprint",
        ),
    ]
}

fn invalid_launcher_watch_files_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let fp = MOAT_DEV_SHELL_FINGERPRINT;
    let active = active_fingerprint_json(fp);
    vec![
        (
            "missing watch files field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
        (
            "non-array watch files",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":"a.lock","moatDevShellName":"moat"}}"#
            )),
            "expected a sequence",
        ),
        (
            "wrong watch file entry type",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[1],"moatDevShellName":"moat"}}"#
            )),
            "expected a string",
        ),
        (
            "empty watch file entry",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{active},"watchFiles":[""],"moatDevShellName":"moat"}}"#
            )),
            "watchFiles",
        ),
    ]
}

fn invalid_launcher_moat_devshell_name_schema_cases() -> Vec<InvalidLauncherConfigCase> {
    let empty = empty_fingerprint_json();
    vec![
        (
            "missing moatDevShellName field",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[]}}"#
            )),
            "moatDevShellName",
        ),
        (
            "wrong moatDevShellName type",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":1}}"#
            )),
            "expected a string",
        ),
        (
            "empty moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":""}}"#
            )),
            "moatDevShellName",
        ),
        (
            "dotted moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"my.moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "whitespace moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"my moat"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "hash moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat#shell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "quoted moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat\"shell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "control-character moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"moat\nshell"}}"#
            )),
            "moatDevShellName",
        ),
        (
            "leading-digit moatDevShellName",
            OsString::from(format!(
                r#"{{"moatDevShellFingerprint":{empty},"watchFiles":[],"moatDevShellName":"1moat"}}"#
            )),
            "moatDevShellName",
        ),
    ]
}

fn invalid_launcher_config_cases() -> Vec<InvalidLauncherConfigCase> {
    let mut cases = invalid_launcher_config_syntax_cases();
    cases.extend(invalid_launcher_config_schema_cases());
    cases
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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
        String::from_utf8_lossy(&output.stderr).starts_with("moat-launcher: "),
        "{context}; expected stderr prefixed with 'moat-launcher: '; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_mode(path: &Path, expected: u32, context: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("{context}: metadata for {path:?} failed: {error}"));
    let actual = metadata.permissions().mode() & 0o777;
    assert_eq!(
        actual, expected,
        "{context}; path: {path:?}; expected: {expected:04o}; actual: {actual:04o}"
    );
}

#[test]
fn first_start_sources_devshell_environment_and_starts_moat_server() {
    let workspace = Workspace::new();
    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");

    assert_success(&output, "first start with no cache should succeed");
    assert_eq!(
        output.status.code(),
        Some(0),
        "successful launcher run must exit with status 0"
    );
    assert!(
        output.stderr.is_empty(),
        "first start must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "moat-server must inherit exported and plain devshell variables, exported functions, and one hook run"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "moat-server must be executed as the foreground server process"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "devshell shellHook must run exactly once before moat-server starts"
    );
}

#[test]
fn first_start_generates_devshell_cache_with_nix_and_nix_store() {
    let workspace = Workspace::new();
    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");
    assert_success(&output, "first start with no cache should succeed");

    let moat_dir = workspace.project.join(".nix-moat");
    assert!(moat_dir.is_dir(), "launcher must create .nix-moat");
    assert_mode(&moat_dir, 0o700, ".nix-moat must be private");
    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect(".nix-moat/.gitignore should be readable");
    assert!(
        gitignore.lines().any(|line| line == "*"),
        ".nix-moat/.gitignore must ignore everything; actual: {gitignore:?}"
    );

    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "snapshot creation and nix print-dev-env must run from the project root"
    );
    let archive_calls = workspace.archive_calls();
    assert_eq!(
        archive_calls,
        vec![string_args(&[
            "flake",
            "archive",
            "--json",
            "--no-update-lock-file",
            "."
        ])],
        "first start must create an immutable evaluation snapshot without updating flake.lock"
    );
    let print_dev_env_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_dev_env_calls.len(),
        1,
        "first start must invoke nix print-dev-env exactly once; actual calls: {print_dev_env_calls:?}"
    );
    let nix_call = &print_dev_env_calls[0];
    assert_eq!(
        (
            nix_call.first().map(String::as_str),
            nix_call.get(1).map(String::as_str)
        ),
        (Some("print-dev-env"), Some("--profile")),
        "launcher must run nix print-dev-env with a profile for the moat devshell; actual: {nix_call:?}"
    );
    let staging_profile = Path::new(&nix_call[2]);
    assert!(
        staging_profile.starts_with(&moat_dir)
            && staging_profile
                .file_name()
                .is_some_and(|name| name == "profile"),
        "nix print-dev-env profile must be staged under .nix-moat; actual: {staging_profile:?}"
    );
    let installable = nix_call
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "nix print-dev-env must evaluate the immutable snapshot through its store path; actual: {installable:?}"
    );

    let expected_nix_store_calls = vec![
        string_args(&["--query", "--requisites", PROFILE_TARGET]),
        string_args(&["--export", PROFILE_TARGET]),
        vec![
            "--add-root".to_owned(),
            moat_dir.join("profile").display().to_string(),
            "--realise".to_owned(),
            PROFILE_TARGET.to_owned(),
        ],
    ];
    assert_eq!(
        workspace.nix_store_calls(),
        expected_nix_store_calls,
        "launcher must record the closure, export the profile target, and register the final profile GC root"
    );
}

#[test]
fn custom_moat_devshell_name_selects_that_flake_output() {
    let workspace = Workspace::new();
    let output = run_command(
        &mut workspace.launcher_with_moat_devshell_name("my-moat"),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "first start with a custom moat devshell name should succeed",
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "custom moat devshell name must invoke nix print-dev-env exactly once; actual calls: {print_calls:?}"
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#my-moat"),
        "nix print-dev-env must evaluate the configured moat devshell output #my-moat; actual: {installable:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "custom moat devshell output must start moat-server"
    );
}

#[test]
fn missing_moat_devshell_output_fails_without_starting_moat_server() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace
            .launcher_with_moat_devshell_name("missing-shell")
            .env("FAKE_NIX_AVAILABLE_OUTPUT", "moat"),
        "moat-launcher should run",
    );

    assert_failure(
        &output,
        "missing moat devshell output must fail through the nix command-failure path",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n"
        ) && stderr.contains("does not provide attribute 'missing-shell'"),
        "missing output error must report the existing command failure and raw nix stderr; actual: {stderr:?}"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "missing moat devshell output must attempt nix print-dev-env once; actual calls: {print_calls:?}"
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.ends_with("#missing-shell"),
        "missing output failure must evaluate the configured moat devshell output; actual: {installable:?}"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "missing moat devshell output must not run devshell shellHook or start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "missing moat devshell output must not publish cache metadata"
    );
}

#[test]
fn first_start_publishes_env_closure_profile_and_metadata() {
    let workspace = Workspace::new();
    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");
    assert_success(&output, "first start with no cache should succeed");

    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");
    assert_eq!(
        fs::read_to_string(moat_dir.join("closure-paths"))
            .expect("closure path list should be readable"),
        format!("{CLOSURE_PATH}\n"),
        "closure path list must contain the profile dependencies without the separately exported profile target"
    );
    assert!(
        moat_dir.join("env.sh").is_file(),
        "published cache must include the generated environment script"
    );
    assert_eq!(
        fs::read(moat_dir.join("profile.export")).expect("profile export should be readable"),
        b"FAKE_EXPORT\n",
        "profile target export must be published"
    );
    let metadata =
        fs::read_to_string(moat_dir.join("metadata")).expect("cache metadata should be readable");
    assert!(
        metadata.contains("format-version=3")
            && metadata.contains(&format!(
                "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
            ))
            && metadata.contains(&format!("profile-target={PROFILE_TARGET}")),
        "cache metadata must record format version, moat devshell fingerprint, and profile target; actual: {metadata:?}"
    );
    assert_eq!(
        fs::read_link(&profile_root).expect("profile GC root symlink should exist"),
        PathBuf::from(PROFILE_TARGET),
        "profile GC root must point at the generated profile target"
    );

    let mut entries: Vec<String> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            ".gitignore",
            "closure-paths",
            "env.sh",
            "metadata",
            "profile",
            "profile.export",
        ],
        "published cache must contain only the expected files and leave no staging directory behind"
    );
}

#[test]
fn missing_launcher_config_fails_without_running_tools() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace.launcher_without_config().args([
            "--moat-devshell-fingerprint",
            MOAT_DEV_SHELL_FINGERPRINT,
            "--watch-file",
            "flake.lock",
        ]),
        "moat-launcher should run",
    );

    assert_failure(&output, "missing launcher configuration must fail");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: invalid environment variable NIX_MOAT_LAUNCHER_CONFIG: value is not set\n",
            "moat-launcher: hint: enter the host devshell\n",
        ),
        "missing configuration error must name the environment variable and include the host-devshell hint"
    );
    assert!(
        workspace.nix_calls().is_empty()
            && workspace.nix_store_calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "missing configuration must fail before invoking tools or starting moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat").exists(),
        "missing configuration must fail before creating .nix-moat"
    );
}

#[test]
fn invalid_launcher_config_fails_without_touching_cache_or_running_tools() {
    for (label, value, expected_detail) in invalid_launcher_config_cases() {
        let workspace = Workspace::new();
        let output = run_command(
            workspace
                .launcher_without_config()
                .env("NIX_MOAT_LAUNCHER_CONFIG", &value),
            "moat-launcher should run",
        );

        assert_failure(&output, &format!("{label} must fail startup"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("NIX_MOAT_LAUNCHER_CONFIG") && stderr.contains(expected_detail),
            "{label} error must name NIX_MOAT_LAUNCHER_CONFIG and the violated contract ({expected_detail:?}); actual: {stderr:?}"
        );
        assert!(
            stderr.contains("moat-launcher: hint: enter the host devshell"),
            "{label} error must include the host-devshell hint; actual: {stderr:?}"
        );
        assert!(
            workspace.nix_calls().is_empty()
                && workspace.nix_store_calls().is_empty()
                && workspace.server_log().is_empty()
                && workspace.hook_log().is_empty(),
            "{label} must fail before invoking tools or starting moat-server"
        );
        assert!(
            !workspace.project.join(".nix-moat").exists(),
            "{label} must fail before touching the moat devshell cache"
        );
    }
}

#[test]
fn invalid_launcher_config_leaves_existing_cache_untouched() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let before: Vec<(PathBuf, Vec<u8>)> = ["metadata", "env.sh", "closure-paths", "profile.export"]
        .iter()
        .map(|file| {
            let path = moat_dir.join(file);
            let contents = fs::read(&path)
                .unwrap_or_else(|error| panic!("cache file {file} should be readable: {error}"));
            (path, contents)
        })
        .collect();

    let output = run_command(
        workspace
            .launcher_without_config()
            .env("NIX_MOAT_LAUNCHER_CONFIG", "{"),
        "moat-launcher should run",
    );

    assert_failure(&output, "invalid launcher configuration must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NIX_MOAT_LAUNCHER_CONFIG")
            && stderr.contains("moat-launcher: hint: enter the host devshell"),
        "invalid configuration error must name the environment variable and include the host-devshell hint; actual: {stderr:?}"
    );
    assert!(
        workspace.nix_calls().is_empty()
            && workspace.nix_store_calls().is_empty()
            && workspace.server_log().is_empty()
            && workspace.hook_log().is_empty(),
        "invalid configuration must fail before invoking tools or starting moat-server"
    );
    for (path, expected) in before {
        assert_eq!(
            fs::read(&path).expect("cache file should remain readable"),
            expected,
            "invalid configuration must not modify cached file {}",
            path.display()
        );
    }
}

#[test]
fn launcher_ignores_command_line_arguments() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let mut command = workspace.launcher_with_watch_files_and_store_paths(
        &fingerprint,
        &["flake.lock"],
        &profile_target,
        &closure_path,
    );
    command.args([
        "--moat-devshell-fingerprint",
        "wrong-fingerprint",
        "--watch-file",
        "missing.lock",
        "positional",
    ]);

    let output = run_command(&mut command, "moat-launcher should run");

    assert_success(
        &output,
        "launcher must ignore command-line arguments and use environment configuration",
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}")),
        "environment-configured fingerprint must be used instead of command-line arguments; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "launcher with ignored arguments must still start moat-server"
    );
}

#[test]
fn child_processes_never_inherit_launcher_environment() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    let first = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&first, "first start should succeed");
    workspace.assert_children_did_not_inherit_launcher_environment("first start");
    assert!(
        !fs::read_to_string(&workspace.nix_env_log)
            .expect("nix env log should be readable")
            .is_empty()
            && !fs::read_to_string(&workspace.nix_store_env_log)
                .expect("nix-store env log should be readable")
                .is_empty()
            && !fs::read_to_string(&workspace.bash_env_log)
                .expect("bash env log should be readable")
                .is_empty()
            && !fs::read_to_string(&workspace.server_env_log)
                .expect("server env log should be readable")
                .is_empty(),
        "first start should exercise nix, nix-store, bash, and moat-server"
    );

    workspace.clear_logs();
    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&second, "cache-hit start should succeed");
    workspace.assert_children_did_not_inherit_launcher_environment("cache-hit start");
    assert!(
        workspace.nix_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "cache hit should not invoke nix or nix-store"
    );
    assert!(
        !fs::read_to_string(&workspace.bash_env_log)
            .expect("bash env log should be readable")
            .is_empty()
            && !fs::read_to_string(&workspace.server_env_log)
                .expect("server env log should be readable")
                .is_empty(),
        "cache-hit start should still exercise bash and moat-server"
    );
}

#[test]
fn launcher_config_watch_files_support_json_special_characters() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let watch_file = "weird \"quote\" \\ slash/naïve 日本語.lock";
    let watch_path = workspace.project.join(watch_file);
    fs::create_dir_all(
        watch_path
            .parent()
            .expect("nested watch file should have a parent"),
    )
    .expect("nested watch file directory should be creatable");
    fs::write(&watch_path, "special-content").expect("special watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[(watch_file, Some("special-content"))]);

    let output = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &[watch_file],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "JSON-special watch file paths should round-trip through launcher configuration",
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1").join(watch_file)).ok(),
        Some("special-content".to_owned()),
        "special-character watch file must be copied into the evaluation snapshot"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "special-character watch file configuration must start moat-server"
    );
}

#[test]
fn failed_generation_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace.launcher().env("FAKE_NIX_FAIL", "1"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed nix flake archive must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
            "fake nix failure\n",
            "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
        ),
        "generation failure must render the operation summary, tool status, raw stderr, and hint"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed generation must not start moat-server; actual server log: {:?}",
        workspace.server_log()
    );
    assert!(
        workspace.hook_log().is_empty(),
        "failed generation must not run devshell shellHook"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        moat_dir.is_dir(),
        "launcher must create .nix-moat before generation"
    );
    assert_mode(&moat_dir, 0o700, ".nix-moat must remain private");
    assert!(
        !moat_dir.join("metadata").exists()
            && !moat_dir.join("env.sh").exists()
            && !moat_dir.join("closure-paths").exists()
            && !moat_dir.join("profile.export").exists(),
        "failed generation must leave no published cache files"
    );
    let entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        entries,
        vec![".gitignore".to_owned()],
        "failed generation must clean up staging files; actual entries: {entries:?}"
    );
}

#[test]
fn failed_print_dev_env_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let output = run_command(
        workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_FAIL_PRINT_DEV_ENV", "1"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed nix print-dev-env must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n",
            "fake nix print-dev-env failure\n",
        ),
        "print-dev-env failure must render the operation summary, tool status, and raw stderr"
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "snapshot creation should succeed before print-dev-env fails; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed print-dev-env must be attempted exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "failed print-dev-env must not run devshell shellHook or start moat-server"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    assert!(
        !moat_dir.join("metadata").exists()
            && !moat_dir.join("env.sh").exists()
            && !moat_dir.join("closure-paths").exists()
            && !moat_dir.join("profile.export").exists(),
        "failed print-dev-env must leave no published cache files"
    );
    let entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        entries,
        vec![".gitignore".to_owned()],
        "failed print-dev-env must discard staging files; actual entries: {entries:?}"
    );
}

#[test]
fn failed_nix_store_export_leaves_no_usable_cache_or_server() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace.launcher().env("FAKE_NIX_STORE_FAIL_EXPORT", "1"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed profile export must fail startup");
    let expected = format!(
        "moat-launcher: cannot export moat devshell profile '{PROFILE_TARGET}': 'nix-store' exited with status 1\nfake nix-store export failure\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "profile export failure must identify the profile and tool status and preserve raw stderr"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed profile export must not start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "failed profile export must not publish cache metadata"
    );
}

#[test]
fn failed_gc_root_registration_leaves_no_usable_cache_or_server() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed GC-root registration must fail startup");
    let profile_root = workspace.project.join(".nix-moat/profile");
    let expected = format!(
        "moat-launcher: cannot register moat devshell GC root '{}': 'nix-store' exited with status 1\nfake nix-store add-root failure\n",
        profile_root.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "GC-root failure must identify the GC root and tool status and preserve raw stderr"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed GC-root registration must not start moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat/metadata").exists(),
        "failed GC-root registration must not publish cache metadata"
    );
}

#[test]
fn failed_publication_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let moat_dir = workspace.project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect(".nix-moat should be creatable");
    fs::set_permissions(&moat_dir, Permissions::from_mode(0o700))
        .expect(".nix-moat should be private");
    fs::create_dir(moat_dir.join("closure-paths")).expect("blocking directory should be creatable");

    let output = run_command(&mut workspace.launcher(), "moat-launcher should run");

    assert_failure(&output, "failed cache publication must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefix = format!(
        "moat-launcher: cannot publish cache file 'closure-paths' to '{}': ",
        moat_dir.join("closure-paths").display()
    );
    assert!(
        stderr.starts_with(&expected_prefix),
        "publication failure must identify the failed cache artifact and path; expected prefix: {expected_prefix:?}; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed publication must not start moat-server"
    );
    assert!(
        !moat_dir.join("metadata").exists(),
        "metadata must be published last, so failed publication leaves no valid cache metadata"
    );
    assert!(
        fs::symlink_metadata(moat_dir.join("profile")).is_err(),
        "GC-root registration must happen during publication, not before cache files are published"
    );
}

#[test]
fn failed_environment_sourcing_reports_error_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace.launcher().env("FAKE_NIX_FAIL_ENV", "1"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed environment sourcing must fail startup");
    let env_script = workspace.project.join(".nix-moat/env.sh");
    let expected = format!(
        "moat-launcher: cannot source moat devshell environment '{}': exited with status 1\n",
        env_script.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "sourcing failure must name the sourced path and status in the standard format"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "sourcing failure must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn failed_environment_sourcing_propagates_status_and_quotes_path_with_single_quote() {
    let workspace = Workspace::with_project_name("project's");
    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_NIX_FAIL_ENV", "1")
            .env("FAKE_NIX_FAIL_ENV_STATUS", "7"),
        "moat-launcher should run",
    );

    assert_eq!(
        output.status.code(),
        Some(7),
        "sourcing failure must propagate the sourced script's exit status; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let env_script = workspace.project.join(".nix-moat/env.sh");
    let expected = format!(
        "moat-launcher: cannot source moat devshell environment \"{}\": exited with status 7\n",
        env_script.display()
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "sourcing failure must double-quote a path containing a single quote and report its status"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "sourcing failure must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn missing_configured_server_fails_after_sourcing_without_cache_regeneration_hint() {
    let workspace = Workspace::new();
    let missing_server = workspace.root.join("missing-server");
    let output = run_command(
        workspace
            .launcher()
            .env("NIX_MOAT_SERVER_PATH", &missing_server),
        "moat-launcher should run",
    );

    assert_eq!(
        output.status.code(),
        Some(127),
        "an exec failure for the configured server must exit with status 127; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("delete '.nix-moat'"),
        "a missing image server must not suggest regenerating the moat devshell cache; stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.server_log().is_empty(),
        "a missing configured server must not start another moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "the configured server is executed only after sourcing runs the devshell shellHook exactly once"
    );
}

#[test]
fn external_command_failure_preserves_raw_stderr_between_diagnostic_and_hint() {
    let workspace = Workspace::new();
    let raw_stderr = "\n  indented line\n\tTabbed\n\n";
    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_NIX_FAIL", "1")
            .env("FAKE_NIX_FAIL_STATUS", "23")
            .env("FAKE_NIX_FAIL_STDERR", raw_stderr),
        "moat-launcher should run",
    );

    assert_failure(
        &output,
        "external command failure must still exit with the launcher runtime status",
    );
    let expected = format!(
        "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 23\n{raw_stderr}moat-launcher: hint: ensure 'flake.lock' is present and up to date\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected,
        "raw stderr must appear verbatim after the main diagnostic and before the hint"
    );
}

#[test]
fn external_command_failure_without_hint_preserves_unterminated_stderr() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_NIX_FAIL_PRINT_DEV_ENV", "1")
            .env("FAKE_NIX_PRINT_DEV_ENV_STDERR", "unterminated"),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed nix print-dev-env must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot regenerate moat devshell cache: 'nix' exited with status 1\n",
            "unterminated",
        ),
        "unterminated raw stderr without a hint must be preserved without appending a newline"
    );
}

#[test]
fn external_command_failure_omits_empty_stderr_block() {
    let workspace = Workspace::new();
    let output = run_command(
        workspace
            .launcher()
            .env("FAKE_NIX_FAIL", "1")
            .env("FAKE_NIX_FAIL_STDERR", ""),
        "moat-launcher should run",
    );

    assert_failure(&output, "failed nix flake archive must fail startup");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        concat!(
            "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
            "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
        ),
        "empty captured stderr must not render a blank stderr block"
    );
}

#[test]
fn missing_external_tool_reports_run_failure_with_os_cause() {
    let workspace = Workspace::new();
    let empty_bin = workspace.root.join("empty-bin");
    fs::create_dir(&empty_bin).expect("empty PATH directory should be creatable");
    let output = run_command(
        workspace.launcher().env("PATH", &empty_bin),
        "moat-launcher should run",
    );

    assert_failure(&output, "missing nix tool must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat-launcher: cannot run 'nix': ")
            && stderr.contains("No such file or directory"),
        "missing tool must report a run failure with the operating-system cause; actual: {stderr:?}"
    );
}

#[test]
fn devshell_shell_hook_runs_exactly_once_on_every_start() {
    let workspace = Workspace::new();
    let first = run_command(&mut workspace.launcher(), "moat-launcher should run");
    assert_success(&first, "first start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "first start must run devshell shellHook exactly once"
    );

    fs::write(&workspace.server_log, "").expect("server log should be truncatable");
    fs::write(&workspace.hook_log, "").expect("hook log should be truncatable");
    let second = run_command(&mut workspace.launcher(), "moat-launcher should run");
    assert_success(&second, "second start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "each start must run devshell shellHook exactly once, not skip or duplicate it"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "second start must start moat-server exactly once"
    );
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("hook-count=1\n"),
        "moat-server must observe one hook run on each start; actual stdout: {:?}",
        String::from_utf8_lossy(&second.stdout)
    );
}

#[test]
fn cache_hit_sources_cached_environment_without_evaluating_devshell() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(&second, "cache hit should still start moat-server");
    assert!(
        second.stderr.is_empty(),
        "cache hit must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix_calls().is_empty(),
        "cache hit must not invoke nix print-dev-env; actual nix calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.nix_store_calls().is_empty(),
        "cache hit must not invoke nix-store; actual nix-store calls: {:?}",
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "cache hit must run devshell shellHook exactly once through the sourced environment"
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "cache hit must start moat-server with the cached devshell environment"
    );
}

#[test]
fn empty_watch_files_always_regenerates_cache_without_fingerprint_metadata() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let primed = fs::read_to_string(&metadata_path).expect("primed metadata should be readable");
    assert!(
        primed.contains(&format!(
            "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
        )),
        "primed cache should have a normal fingerprint before the empty-watchFiles run; actual: {primed:?}"
    );

    let first = run_command(
        &mut workspace.launcher_with_optional_fingerprint_and_store_paths(
            None,
            &[],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(
        &first,
        "empty watchFiles must regenerate instead of restoring the primed cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "empty watchFiles must skip cache lookup and evaluate the devshell; actual nix calls: {:?}",
        workspace.nix_calls()
    );
    let first_metadata =
        fs::read_to_string(&metadata_path).expect("published metadata should be readable");
    assert!(
        first_metadata.contains("format-version=3")
            && first_metadata.contains(&format!("profile-target={}", profile_target.display()))
            && !first_metadata.contains("moat-devshell-fingerprint="),
        "empty watchFiles metadata must omit the moat devshell fingerprint line; actual: {first_metadata:?}"
    );

    workspace.clear_logs();
    let second = run_command(
        &mut workspace.launcher_with_optional_fingerprint_and_store_paths(
            None,
            &[],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(
        &second,
        "empty watchFiles must regenerate again even after publishing a cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "empty watchFiles must never restore the previously published cache; actual nix calls: {:?}",
        workspace.nix_calls()
    );
    let second_metadata =
        fs::read_to_string(&metadata_path).expect("republished metadata should be readable");
    assert!(
        second_metadata.contains("format-version=3")
            && !second_metadata.contains("moat-devshell-fingerprint="),
        "republished empty-watchFiles metadata must still omit the fingerprint line; actual: {second_metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "each empty-watchFiles regeneration must still run devshell shellHook exactly once"
    );
}

#[test]
fn empty_watch_files_with_configured_name_always_regenerate_without_fingerprint() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();

    for attempt in ["first", "second"] {
        let output = run_command(
            &mut workspace.launcher_with_optional_fingerprint_and_name_and_store_paths(
                "my-moat",
                None,
                &[],
                &profile_target,
                &closure_path,
            ),
            "moat-launcher should run",
        );
        assert_success(
            &output,
            &format!(
                "{attempt} empty-watchFiles start with a configured moat devshell name must regenerate"
            ),
        );
        let print_calls = workspace.print_dev_env_calls();
        assert_eq!(
            print_calls.len(),
            1,
            "{attempt} empty-watchFiles start must evaluate the selected devshell once; actual calls: {:?}",
            workspace.nix_calls()
        );
        let installable = print_calls[0]
            .get(3)
            .expect("print-dev-env must pass an installable");
        assert!(
            installable.ends_with("#my-moat"),
            "{attempt} empty-watchFiles start must evaluate #my-moat; actual: {installable:?}"
        );
        let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
            .expect("cache metadata should be readable");
        assert!(
            metadata.contains("format-version=3")
                && !metadata.contains("moat-devshell-fingerprint="),
            "{attempt} empty-watchFiles metadata must omit the fingerprint regardless of name; actual: {metadata:?}"
        );
        workspace.clear_logs();
    }
}

#[test]
fn fresh_container_cache_hit_restores_store_objects_profile_and_gc_root_without_evaluating() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&profile_target).expect("profile target should be removable");
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");
    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");
    assert!(
        fs::symlink_metadata(&profile_root).is_ok(),
        "simulated fresh container should retain the project-mounted profile root symlink"
    );

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "fresh container cache hit should restore the cached environment",
    );
    assert!(
        second.stderr.is_empty(),
        "fresh container restoration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix_calls().is_empty(),
        "fresh container cache hit must not invoke nix print-dev-env; actual nix calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.nix_store_calls(),
        vec![
            vec!["--realise".to_owned(), closure_path.display().to_string()],
            string_args(&["--import"]),
            vec![
                "--add-root".to_owned(),
                profile_root.display().to_string(),
                "--realise".to_owned(),
                profile_target.display().to_string(),
            ],
        ],
        "fresh container cache hit must realize missing closure paths, import the profile target, and re-register the GC root"
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "fresh container cache hit must start moat-server with the cached devshell environment"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "fresh container cache hit must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "fresh container cache hit must run devshell shellHook exactly once"
    );
    assert!(
        profile_target.is_dir() && closure_path.is_dir(),
        "restoration must recreate the profile target and closure store paths"
    );
    assert_eq!(
        fs::read_link(&profile_root).expect("profile GC root should remain a symlink"),
        profile_target,
        "restoration must register the profile GC root at the cached profile target"
    );
}

#[test]
fn changed_moat_dev_shell_fingerprint_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-1"))]);
    let first = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &original_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("watch file should be writable");
    let changed_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    let second = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &changed_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(&second, "changed fingerprint should regenerate the cache");
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "changed fingerprint must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={changed_fingerprint}"))
            && !metadata.contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "regenerated metadata must record the new moat devshell fingerprint; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "regenerated cache start must still run devshell shellHook exactly once"
    );
}

#[test]
fn changing_only_moat_devshell_name_misses_cache_and_regenerates_selected_output() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let original_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let renamed_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    assert_ne!(
        original_fingerprint, renamed_fingerprint,
        "changing only the moat devshell name must change the fingerprint"
    );

    let first = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "moat",
            &original_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(
        &first,
        "first name-selected start should generate the cache",
    );
    let first_prints = workspace.print_dev_env_calls();
    assert_eq!(
        first_prints.len(),
        1,
        "first start must evaluate the selected moat devshell once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let first_installable = first_prints[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        first_installable.ends_with("#moat"),
        "first start must evaluate the configured #moat output; actual: {first_installable:?}"
    );
    let first_metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        first_metadata.contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "first cache metadata must record the original-name fingerprint; actual: {first_metadata:?}"
    );
    workspace.clear_logs();

    let second = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &renamed_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(
        &second,
        "changing only the moat devshell name should miss the cache and regenerate",
    );
    let second_prints = workspace.print_dev_env_calls();
    assert_eq!(
        second_prints.len(),
        1,
        "name-changed cache miss must evaluate the selected moat devshell once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let second_installable = second_prints[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        second_installable.ends_with("#my-moat"),
        "regenerated cache must evaluate the newly selected #my-moat output; actual: {second_installable:?}"
    );
    let second_metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        second_metadata.contains(&format!("moat-devshell-fingerprint={renamed_fingerprint}"))
            && !second_metadata
                .contains(&format!("moat-devshell-fingerprint={original_fingerprint}")),
        "regenerated metadata must record only the renamed fingerprint; actual: {second_metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "regenerated named cache must start moat-server"
    );
}

#[test]
fn unchanged_moat_devshell_name_and_watch_files_reuse_cache_entry() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("locked"))]);
    let first = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(
        &first,
        "first configured moat devshell name start should generate the cache",
    );
    workspace.clear_logs();

    let second = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "keeping the name and watch files unchanged should reuse the valid cache entry",
    );
    assert!(
        workspace.nix_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "unchanged name and watch files must restore the cache without evaluating the devshell; nix: {:?}, nix-store: {:?}",
        workspace.nix_calls(),
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "cache hit for the unchanged name must start moat-server"
    );
}

#[test]
fn compatible_cache_from_another_nix_moat_version_is_reused() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut reordered_metadata = String::new();
    for line in metadata.lines().rev() {
        reordered_metadata.push_str(line);
        reordered_metadata.push('\n');
    }
    fs::write(&metadata_path, reordered_metadata).expect("reordered metadata should be writable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "compatible cache metadata from another nix-moat version should be reused",
    );
    assert!(
        workspace.nix_calls().is_empty() && workspace.nix_store_calls().is_empty(),
        "compatible cache reuse must not invoke nix or nix-store; actual nix: {:?}, nix-store: {:?}",
        workspace.nix_calls(),
        workspace.nix_store_calls()
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "compatible cache reuse must still run devshell shellHook exactly once"
    );
}

#[test]
fn metadata_truncated_at_line_boundary_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut truncated_metadata = String::new();
    for line in metadata.lines().take(3) {
        truncated_metadata.push_str(line);
        truncated_metadata.push('\n');
    }
    fs::write(&metadata_path, truncated_metadata).expect("truncated metadata should be writable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "metadata truncated at a line boundary should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "truncated metadata must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let restored = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    assert!(
        restored.contains("env-script-sha256=")
            && restored.contains("closure-paths-sha256=")
            && restored.contains("profile-export-sha256="),
        "regeneration must restore all cache integrity fields; actual: {restored:?}"
    );
}

#[test]
fn incompatible_cache_format_version_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("format-version=3", "format-version=999"),
    )
    .expect("metadata should be writable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "incompatible cache format version should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "incompatible format version must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains("format-version=3") && !regenerated.contains("format-version=999"),
        "regenerated metadata must record the current format version; actual: {regenerated:?}"
    );
}

#[test]
fn previous_cache_format_version_two_is_treated_as_incompatible_and_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("format-version=3", "format-version=2"),
    )
    .expect("metadata should be writable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "previous cache format version two should be regenerated",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "previous format version must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains("format-version=3") && !regenerated.contains("format-version=2"),
        "regenerated metadata must record the current format version; actual: {regenerated:?}"
    );
}

#[test]
fn old_fingerprint_metadata_key_is_treated_as_incompatible_and_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("moat-devshell-fingerprint=", "watch-files-fingerprint="),
    )
    .expect("metadata should be writable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "old fingerprint metadata key should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "old fingerprint metadata key must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains(&format!(
            "moat-devshell-fingerprint={MOAT_DEV_SHELL_FINGERPRINT}"
        )) && !regenerated.contains("watch-files-fingerprint="),
        "regenerated metadata must use the renamed fingerprint key; actual: {regenerated:?}"
    );
}

#[test]
fn missing_cache_files_regenerate_cache() {
    for entry in ["env.sh", "closure-paths", "profile.export", "metadata"] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let entry_path = workspace.project.join(".nix-moat").join(entry);
        assert!(
            fs::symlink_metadata(&entry_path).is_ok(),
            "generated cache should contain {entry}"
        );
        fs::remove_file(&entry_path)
            .unwrap_or_else(|error| panic!("cache entry {entry} should be removable: {error}"));

        let second = run_command(
            &mut workspace.launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            ),
            "moat-launcher should run",
        );

        assert_success(
            &second,
            &format!("missing {entry} should regenerate the cache"),
        );
        assert_eq!(
            workspace.print_dev_env_calls().len(),
            1,
            "missing {entry} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert!(
            fs::symlink_metadata(&entry_path).is_ok(),
            "regeneration must restore missing cache entry {entry}"
        );
    }
}

#[test]
fn manually_deleted_cache_directory_is_regenerated() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("cache directory should be removable");

    let second = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "deleted cache directory should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "deleted cache directory must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        moat_dir.join("metadata").is_file() && moat_dir.join("env.sh").is_file(),
        "regeneration after deleting .nix-moat must publish a complete cache"
    );
    assert_mode(&moat_dir, 0o700, "regenerated .nix-moat must be private");
}

#[test]
fn truncated_or_corrupt_cache_files_regenerate_cache() {
    let mutations: [(&str, &str, &[u8]); 5] = [
        ("truncated env.sh", "env.sh", b"unset shellHook\n"),
        (
            "corrupt closure paths",
            "closure-paths",
            b"not-a-store-path\n",
        ),
        ("truncated profile export", "profile.export", b"FAKE"),
        ("corrupt metadata", "metadata", b"garbage\n"),
        ("empty metadata", "metadata", b""),
    ];

    for (label, entry, contents) in mutations {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        fs::write(workspace.project.join(".nix-moat").join(entry), contents)
            .unwrap_or_else(|error| panic!("{label}: cache entry should be writable: {error}"));

        let second = run_command(
            &mut workspace.launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            ),
            "moat-launcher should run",
        );

        assert_success(&second, &format!("{label} should regenerate the cache"));
        assert_eq!(
            workspace.print_dev_env_calls().len(),
            1,
            "{label} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "{label}: regenerated cache must run devshell shellHook exactly once"
        );
    }
}

#[test]
fn missing_or_corrupted_profile_gc_root_is_restored_without_evaluating_devshell() {
    for corrupt in [false, true] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let profile_root = workspace.project.join(".nix-moat/profile");
        fs::remove_file(&profile_root).expect("profile GC root should be removable");
        if corrupt {
            std::os::unix::fs::symlink(workspace.root.join("wrong-target"), &profile_root)
                .expect("corrupt profile GC root should be creatable");
        }

        let second = run_command(
            &mut workspace.launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            ),
            "moat-launcher should run",
        );

        assert_success(
            &second,
            &format!("profile GC root restoration (corrupt={corrupt}) should succeed"),
        );
        assert!(
            second.stderr.is_empty(),
            "profile GC root restoration (corrupt={corrupt}) must not log errors; actual: {:?}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            workspace.nix_calls().is_empty(),
            "profile GC root restoration (corrupt={corrupt}) must not invoke nix print-dev-env; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert_eq!(
            workspace.nix_store_calls(),
            vec![vec![
                "--add-root".to_owned(),
                profile_root.display().to_string(),
                "--realise".to_owned(),
                profile_target.display().to_string(),
            ]],
            "profile GC root restoration (corrupt={corrupt}) must only register the GC root"
        );
        assert_eq!(
            fs::read_link(&profile_root).expect("profile GC root should remain a symlink"),
            profile_target,
            "restoration must point the profile GC root at the profile target"
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "profile GC root restoration (corrupt={corrupt}) must run devshell shellHook exactly once"
        );
    }
}

#[test]
fn unavailable_store_paths_are_restored_from_cache_on_cache_hit() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    let moat_dir = workspace.project.join(".nix-moat");
    let profile_root = moat_dir.join("profile");

    for (missing, removed, expected_store_calls) in [
        (
            "profile target",
            &profile_target,
            vec![
                string_args(&["--import"]),
                vec![
                    "--add-root".to_owned(),
                    profile_root.display().to_string(),
                    "--realise".to_owned(),
                    profile_target.display().to_string(),
                ],
            ],
        ),
        (
            "closure path",
            &closure_path,
            vec![
                vec!["--realise".to_owned(), closure_path.display().to_string()],
                vec![
                    "--add-root".to_owned(),
                    profile_root.display().to_string(),
                    "--realise".to_owned(),
                    profile_target.display().to_string(),
                ],
            ],
        ),
    ] {
        fs::remove_dir_all(removed)
            .unwrap_or_else(|error| panic!("{missing} should be removable: {error}"));

        let second = run_command(
            &mut workspace.launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            ),
            "moat-launcher should run",
        );

        assert_success(
            &second,
            &format!("unavailable {missing} should be restored from the cache"),
        );
        assert!(
            second.stderr.is_empty(),
            "unavailable {missing} restoration must not log errors; actual: {:?}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            workspace.nix_calls().is_empty(),
            "unavailable {missing} must not invoke nix print-dev-env; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert_eq!(
            workspace.nix_store_calls(),
            expected_store_calls,
            "unavailable {missing} must restore only the missing cache objects"
        );
        assert!(
            removed.is_dir(),
            "unavailable {missing} must be restored in the container store"
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "unavailable {missing}: restored cache must start moat-server"
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "unavailable {missing}: restored cache must run devshell shellHook exactly once"
        );
        workspace.clear_logs();
    }
}

#[test]
fn failed_realization_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");

    let second = run_command(
        workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_STORE_FAIL_REALISE", "1"),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "failed realization should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed realization must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
}

#[test]
fn failed_profile_import_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&profile_target).expect("profile target should be removable");

    let second = run_command(
        workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_STORE_FAIL_IMPORT", "1"),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "failed profile import should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed profile import must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
}

#[test]
fn failed_gc_root_restoration_falls_back_to_regeneration() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
    fs::remove_dir_all(&closure_path).expect("closure path should be removable");
    let moat_dir = workspace.project.join(".nix-moat");

    let second = run_command(
        workspace
            .launcher_with_fingerprint_and_store_paths(
                MOAT_DEV_SHELL_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_STORE_FAIL_ADD_ROOT_ONCE", "1"),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "failed GC-root restoration should fall back to regeneration",
    );
    assert!(
        second.stderr.is_empty(),
        "successful fallback regeneration must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "failed GC-root restoration must fall back to nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.nix_cwds(),
        vec![
            workspace.project.display().to_string(),
            workspace.project.display().to_string()
        ],
        "fallback regeneration must run nix from the project root"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "successful fallback regeneration must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "successful fallback regeneration must run devshell shellHook exactly once"
    );
    assert_eq!(
        fs::read_link(moat_dir.join("profile")).expect("profile GC root should be a symlink"),
        profile_target,
        "fallback regeneration must register the profile GC root"
    );
}

#[test]
fn failed_restoration_and_regeneration_reports_error_and_does_not_start_server() {
    enum Failure {
        Realization,
        Import,
        GcRoot,
    }

    for (label, failure) in [
        ("realization", Failure::Realization),
        ("import", Failure::Import),
        ("GC root", Failure::GcRoot),
    ] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        workspace.prime_cache(MOAT_DEV_SHELL_FINGERPRINT, &profile_target, &closure_path);
        let mut command = workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        );
        match failure {
            Failure::Realization => {
                fs::remove_dir_all(&closure_path).expect("closure path should be removable");
                command
                    .env("FAKE_NIX_STORE_FAIL_REALISE", "1")
                    .env("FAKE_NIX_FAIL", "1");
            }
            Failure::Import => {
                fs::remove_dir_all(&profile_target).expect("profile target should be removable");
                command
                    .env("FAKE_NIX_STORE_FAIL_IMPORT", "1")
                    .env("FAKE_NIX_FAIL", "1");
            }
            Failure::GcRoot => {
                fs::remove_dir_all(&closure_path).expect("closure path should be removable");
                command.env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1");
            }
        }

        let second = run_command(&mut command, "moat-launcher should run");
        assert_failure(
            &second,
            &format!("failed {label} restoration and regeneration must fail startup"),
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        match failure {
            Failure::Realization | Failure::Import => {
                assert_eq!(
                    stderr,
                    concat!(
                        "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n",
                        "fake nix failure\n",
                        "moat-launcher: hint: ensure 'flake.lock' is present and up to date\n",
                    ),
                    "failed {label} restoration and regeneration must report the failed regeneration, tool status, raw stderr, and hint"
                );
            }
            Failure::GcRoot => {
                let profile_root = workspace.project.join(".nix-moat/profile");
                let expected = format!(
                    "moat-launcher: cannot register moat devshell GC root '{}': 'nix-store' exited with status 1\nfake nix-store add-root failure\n",
                    profile_root.display()
                );
                assert_eq!(
                    stderr, expected,
                    "failed {label} restoration and regeneration must report the failed GC-root registration, tool status, and raw stderr"
                );
            }
        }
        assert!(
            workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
            "failed {label} restoration and regeneration must not run devshell shellHook or start moat-server"
        );
    }
}

#[test]
fn deleting_cache_while_server_runs_does_not_disturb_it_and_next_start_regenerates() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let ready_file = workspace.root.join("server-ready");
    let release_file = workspace.root.join("server-release");
    let mut command = workspace.launcher_with_fingerprint_and_store_paths(
        MOAT_DEV_SHELL_FINGERPRINT,
        &profile_target,
        &closure_path,
    );
    command
        .env("FAKE_SERVER_WAIT_FOR_RELEASE", "1")
        .env("FAKE_SERVER_READY_FILE", &ready_file)
        .env("FAKE_SERVER_RELEASE_FILE", &release_file);
    let mut child = RunningChild::spawn(&mut command, "moat-launcher should spawn");
    let deadline = Instant::now() + Duration::from_secs(30);
    let ready = loop {
        if let Ok(contents) = fs::read_to_string(&ready_file)
            && contents == "server-ready\n"
        {
            break contents;
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait("fake moat-server should signal readiness before exiting");
                panic!(
                    "fake moat-server exited before signaling readiness; status: {:?}, stdout: {:?}, stderr: {:?}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(None) => {}
            Err(error) => panic!(
                "input: fake moat-server readiness wait; expected readable process status; actual error: {error}"
            ),
        }
        assert!(
            Instant::now() < deadline,
            "input: fake moat-server readiness; expected: {ready_file:?} to contain \"server-ready\\n\" within 30s; actual: {:?}",
            fs::read_to_string(&ready_file).ok()
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        ready, "server-ready\n",
        "fake moat-server should signal readiness before the cache is deleted"
    );

    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("running server cache should be removable");
    fs::write(&release_file, "release\n").expect("running server should be releasable");
    let output = child.wait("launcher should finish");
    assert!(
        output.status.success(),
        "deleting cache while moat-server runs must not disturb it; status: {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout,
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "running moat-server must still complete with its cached devshell environment"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "running server start must still have run devshell shellHook exactly once"
    );

    workspace.clear_logs();
    let next = run_command(
        &mut workspace.launcher_with_fingerprint_and_store_paths(
            MOAT_DEV_SHELL_FINGERPRINT,
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &next,
        "next start after cache deletion should regenerate the cache",
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "next start after deleting the cache must invoke nix print-dev-env once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        moat_dir.join("metadata").is_file() && moat_dir.join("env.sh").is_file(),
        "next start must publish a complete cache after deletion"
    );
}

#[test]
fn snapshot_fingerprint_mismatch_fails_closed_without_starting_server() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "live-lock")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("live-lock"))]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["flake.lock"],
                &profile_target,
                &closure_path,
            )
            .env(
                "FAKE_NIX_SNAPSHOT_HOOK",
                "printf 'snapshot-lock' > flake.lock",
            ),
        "moat-launcher should run",
    );

    assert_failure(&output, "snapshot fingerprint mismatch must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the fingerprint mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "generation must create one evaluation snapshot before failing; actual nix calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
    assert!(
        fs::read_to_string(workspace.project.join("flake.lock"))
            .ok()
            .as_deref()
            == Some("live-lock"),
        "launcher must leave the live project root unchanged on mismatch"
    );
    let moat_dir = workspace.project.join(".nix-moat");
    let entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        entries,
        vec![".gitignore".to_owned()],
        "mismatch must discard the unpublished cache candidate; actual entries: {entries:?}"
    );
}

#[test]
fn snapshot_fingerprint_mismatch_preserves_published_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let first_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-1"))]);
    let first = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &first_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();
    let moat_dir = workspace.project.join(".nix-moat");
    let published_files = ["metadata", "env.sh", "closure-paths", "profile.export"];
    let before: Vec<Vec<u8>> = published_files
        .iter()
        .map(|file| fs::read(moat_dir.join(file)).expect("published cache file should be readable"))
        .collect();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("watch file should be writable");
    let second_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    let second = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &second_fingerprint,
                &["flake.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_SNAPSHOT_HOOK", "printf 'version-3' > flake.lock"),
        "moat-launcher should run",
    );

    assert_failure(
        &second,
        "mismatched snapshot must fail even when the live project root matches the authoritative fingerprint",
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the fingerprint mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
    for (file, expected) in published_files.iter().zip(&before) {
        let actual =
            fs::read(moat_dir.join(file)).expect("published cache file should be readable");
        assert_eq!(
            actual, *expected,
            "mismatch must preserve published cache file {file}; expected: {expected:?}, actual: {actual:?}"
        );
    }
    let mut entries: Vec<_> = fs::read_dir(&moat_dir)
        .expect(".nix-moat should be readable")
        .map(|entry| {
            entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            ".gitignore".to_owned(),
            "closure-paths".to_owned(),
            "env.sh".to_owned(),
            "metadata".to_owned(),
            "profile".to_owned(),
            "profile.export".to_owned(),
        ],
        "mismatch must discard only the unpublished candidate; actual entries: {entries:?}"
    );
}

#[test]
fn snapshot_fingerprint_verification_includes_moat_devshell_name_and_preserves_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let published_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-1"))]);
    let first = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "moat",
            &published_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&first, "first watched start should publish the cache");
    workspace.clear_logs();
    let moat_dir = workspace.project.join(".nix-moat");
    let published_files = ["metadata", "env.sh", "closure-paths", "profile.export"];
    let before: Vec<Vec<u8>> = published_files
        .iter()
        .map(|file| fs::read(moat_dir.join(file)).expect("published cache file should be readable"))
        .collect();

    fs::write(workspace.project.join("flake.lock"), "version-2")
        .expect("updated watch file should be writable");
    let mismatched_fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-2"))]);
    let snapshot_fingerprint =
        expected_moat_dev_shell_fingerprint("my-moat", &[("flake.lock", Some("version-2"))]);
    assert_ne!(
        mismatched_fingerprint, snapshot_fingerprint,
        "snapshot verification must distinguish fingerprints computed with different names"
    );
    let second = run_command(
        &mut workspace.launcher_with_name_watch_files_and_store_paths(
            "my-moat",
            &mismatched_fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_failure(
        &second,
        "snapshot fingerprint computed with another moat devshell name must fail closed",
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "name-specific mismatch diagnostic must identify the mismatch and lack of a started server; actual: {stderr:?}"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "name-specific snapshot mismatch must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "name-specific snapshot mismatch must not run devshell shellHook or start moat-server"
    );
    for (file, expected) in published_files.iter().zip(&before) {
        let actual =
            fs::read(moat_dir.join(file)).expect("published cache file should remain readable");
        assert_eq!(
            actual, *expected,
            "name-specific snapshot mismatch must preserve published cache file {file}"
        );
    }
    let metadata = fs::read_to_string(moat_dir.join("metadata"))
        .expect("published metadata should remain readable");
    assert!(
        metadata.contains(&format!(
            "moat-devshell-fingerprint={published_fingerprint}"
        )),
        "preserved metadata must still record the previously published fingerprint; actual: {metadata:?}"
    );
}

#[test]
fn cache_hit_restores_without_snapshot_or_fingerprint_verification() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "version-1")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("version-1"))]);
    let first = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );
    assert_success(&first, "first watched start should generate the cache");
    workspace.clear_logs();
    fs::remove_dir_all(&workspace.snapshot_root).expect("snapshots should be removable");

    fs::write(workspace.project.join("flake.lock"), "changed-after-prime")
        .expect("watch file should be writable");
    let second = run_command(
        &mut workspace.launcher_with_watch_files_and_store_paths(
            &fingerprint,
            &["flake.lock"],
            &profile_target,
            &closure_path,
        ),
        "moat-launcher should run",
    );

    assert_success(
        &second,
        "cache hit should restore without re-verifying changed watch files",
    );
    assert!(
        second.stderr.is_empty(),
        "cache hit must not log errors; actual: {:?}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        workspace.nix_calls().is_empty(),
        "cache hit must not create a snapshot or evaluate nix; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        !workspace.snapshot_root.exists(),
        "cache hit must not create an evaluation snapshot"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "cache hit must start moat-server"
    );
}

#[test]
fn snapshot_matching_watch_files_is_evaluated_and_published_with_verified_fingerprint() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("flake.lock"), "locked")
        .expect("watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", Some("locked"))]);
    let mut command = workspace.launcher_with_watch_files_and_store_paths(
        &fingerprint,
        &["flake.lock"],
        &profile_target,
        &closure_path,
    );

    let output = run_command(&mut command, "moat-launcher should run");

    assert_success(&output, "matching snapshot should generate the cache");
    assert!(
        output.stderr.is_empty(),
        "matching snapshot generation must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        workspace.archive_calls().len(),
        1,
        "generation must create one immutable evaluation snapshot; actual calls: {:?}",
        workspace.nix_calls()
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "matching snapshot must be evaluated once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let installable = print_calls[0].get(3).unwrap_or_else(|| {
        panic!(
            "print-dev-env must pass an installable after `--profile <path>`; actual: {:?}",
            print_calls[0]
        )
    });
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "matching snapshot must be evaluated through its immutable store path; actual: {installable:?}"
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("cache metadata should be readable");
    assert!(
        metadata.contains(&format!("moat-devshell-fingerprint={fingerprint}"))
            && metadata.contains("format-version=3"),
        "published cache must record the verified fingerprint and current format; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "matching snapshot must start moat-server"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "matching snapshot must run devshell shellHook exactly once"
    );
}

#[test]
fn missing_or_stale_lock_file_fails_closed_without_updating_snapshot_or_project_root() {
    for (label, initial_lock) in [("missing", None), ("stale", Some("stale-lock"))] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        if let Some(contents) = initial_lock {
            fs::write(workspace.project.join("flake.lock"), contents)
                .expect("stale lock file should be writable");
        }
        let fingerprint =
            expected_moat_dev_shell_fingerprint("moat", &[("flake.lock", initial_lock)]);

        let output = run_command(
            workspace
                .launcher_with_watch_files_and_store_paths(
                    &fingerprint,
                    &["flake.lock"],
                    &profile_target,
                    &closure_path,
                )
                .env("FAKE_NIX_LOCK_FAIL", "1"),
            "moat-launcher should run",
        );

        assert_failure(
            &output,
            &format!("{label} lock file must fail generation closed"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(
                "moat-launcher: cannot create evaluation snapshot: 'nix' exited with status 1\n"
            ) && stderr.contains("lock file"),
            "{label} lock failure must report the create-snapshot summary, tool status, and lock problem; actual: {stderr:?}"
        );
        assert!(
            workspace.print_dev_env_calls().is_empty(),
            "{label} lock failure must not evaluate the dev environment; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert!(
            workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
            "{label} lock failure must not run devshell shellHook or start moat-server"
        );
        let live_lock = fs::read_to_string(workspace.project.join("flake.lock")).ok();
        assert_eq!(
            live_lock.as_deref(),
            initial_lock,
            "{label} lock failure must not create or update the live lock file; expected: {initial_lock:?}, actual: {live_lock:?}"
        );
        let snapshot_entries: Vec<_> = fs::read_dir(&workspace.snapshot_root)
            .expect("snapshot directory should be readable")
            .collect();
        assert!(
            snapshot_entries.is_empty(),
            "{label} lock failure must not create or update an immutable snapshot"
        );
        assert!(
            !workspace.project.join(".nix-moat/metadata").exists(),
            "{label} lock failure must not publish cache metadata"
        );
    }
}

#[test]
fn ignored_watch_file_omitted_from_flake_source_is_copied_into_snapshot() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join(".gitignore"), "ignored.lock\n")
        .expect(".gitignore should be writable");
    fs::write(workspace.project.join("ignored.lock"), "ignored-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("ignored.lock", Some("ignored-content"))]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["ignored.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -f ignored.lock"),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "ignored watch file omitted from the flake source should be copied into the snapshot",
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("ignored-content".to_owned()),
        "evaluation snapshot must contain the live ignored watch file contents"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "matching snapshot must be evaluated exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "matching snapshot must start moat-server"
    );
}

#[test]
fn snapshot_watch_file_contents_are_fingerprinted_instead_of_project_root_contents() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "live-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("ignored.lock", Some("live-content"))]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["ignored.lock"],
                &profile_target,
                &closure_path,
            )
            .env(
                "FAKE_NIX_SNAPSHOT_HOOK",
                "printf 'snapshot-content' > ignored.lock",
            ),
        "moat-launcher should run",
    );

    assert_failure(
        &output,
        "snapshot watch file contents differing from the live worktree must be rejected",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the snapshot fingerprint mismatch; actual: {stderr:?}"
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("snapshot-content".to_owned()),
        "snapshot fingerprinting must use the snapshot's copy without overwriting it from the project root"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn changed_ignored_watch_file_is_rejected_after_copying_into_snapshot() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "changed-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("ignored.lock", Some("original-content"))]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["ignored.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -f ignored.lock"),
        "moat-launcher should run",
    );

    assert_failure(
        &output,
        "copied ignored watch file differing from the authoritative fingerprint must be rejected",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("moat devshell fingerprint mismatch")
            && stderr.contains("'moat-server' was not started"),
        "mismatch diagnostic must identify the snapshot fingerprint mismatch; actual: {stderr:?}"
    );
    assert_eq!(
        fs::read_to_string(workspace.snapshot_root.join("snapshot-1/ignored.lock")).ok(),
        Some("changed-content".to_owned()),
        "copying an omitted watch file must place the live contents in the snapshot"
    );
    assert!(
        workspace.print_dev_env_calls().is_empty(),
        "mismatched snapshot must not evaluate the dev environment; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "mismatched snapshot must not run devshell shellHook or start moat-server"
    );
}

#[test]
fn missing_watch_file_remains_absent_in_snapshot_and_fingerprints_as_missing() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let fingerprint = expected_moat_dev_shell_fingerprint("moat", &[("missing.lock", None)]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["missing.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_SNAPSHOT_HOOK", "printf 'stale' > missing.lock"),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "missing watch file must fingerprint as missing even when the flake source contains a stale copy",
    );
    assert!(
        fs::symlink_metadata(workspace.snapshot_root.join("snapshot-1/missing.lock")).is_err(),
        "missing watch file must remain absent in the evaluation snapshot"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "missing watch file matching the authoritative fingerprint must be evaluated once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "missing watch file matching the authoritative fingerprint must start moat-server"
    );
}

#[test]
fn nested_ignored_watch_file_is_copied_with_missing_parent_directories() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::create_dir_all(workspace.project.join("nested"))
        .expect("nested directory should be creatable");
    fs::write(
        workspace.project.join("nested/ignored.lock"),
        "nested-content",
    )
    .expect("nested ignored watch file should be writable");
    let fingerprint = expected_moat_dev_shell_fingerprint(
        "moat",
        &[("nested/ignored.lock", Some("nested-content"))],
    );

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["nested/ignored.lock"],
                &profile_target,
                &closure_path,
            )
            .env("FAKE_NIX_SNAPSHOT_HOOK", "rm -rf nested"),
        "moat-launcher should run",
    );

    assert_success(
        &output,
        "nested ignored watch file omitted with its parent directory should be copied into the snapshot",
    );
    assert_eq!(
        fs::read_to_string(
            workspace
                .snapshot_root
                .join("snapshot-1/nested/ignored.lock")
        )
        .ok(),
        Some("nested-content".to_owned()),
        "copying an omitted nested watch file must create missing parent directories in the snapshot"
    );
    assert_eq!(
        workspace.print_dev_env_calls().len(),
        1,
        "nested watch file matching the authoritative fingerprint must be evaluated once; actual calls: {:?}",
        workspace.nix_calls()
    );
}

#[test]
fn read_only_flake_source_is_copied_and_reimported_with_ignored_watch_file() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    fs::write(workspace.project.join("ignored.lock"), "ignored-content")
        .expect("ignored watch file should be writable");
    let fingerprint =
        expected_moat_dev_shell_fingerprint("moat", &[("ignored.lock", Some("ignored-content"))]);

    let output = run_command(
        workspace
            .launcher_with_watch_files_and_store_paths(
                &fingerprint,
                &["ignored.lock"],
                &profile_target,
                &closure_path,
            )
            .env(
                "FAKE_NIX_SNAPSHOT_HOOK",
                "rm -f ignored.lock && chmod 555 .",
            ),
        "moat-launcher should run",
    );

    let snapshot = workspace.snapshot_root.join("snapshot-1");
    let _ = fs::set_permissions(&snapshot, Permissions::from_mode(0o755));
    assert_success(
        &output,
        "read-only flake source should be copied and reimported with omitted watch files",
    );
    let imported = workspace.snapshot_root.join("store-1");
    assert_eq!(
        fs::read_to_string(imported.join("ignored.lock")).ok(),
        Some("ignored-content".to_owned()),
        "reimported evaluation snapshot must contain the ignored watch file contents"
    );
    let print_calls = workspace.print_dev_env_calls();
    assert_eq!(
        print_calls.len(),
        1,
        "reimported evaluation snapshot must be evaluated exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let installable = print_calls[0]
        .get(3)
        .expect("print-dev-env must pass an installable");
    assert!(
        installable.starts_with(&workspace.snapshot_root.display().to_string())
            && installable.ends_with("#moat"),
        "reimported snapshot must be evaluated through its immutable store path; actual: {installable:?}"
    );
    assert_eq!(
        workspace.server_log(),
        "started\n",
        "reimported evaluation snapshot must start moat-server"
    );
}
