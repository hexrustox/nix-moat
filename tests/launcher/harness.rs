//! Shared workspace, fake tools, constants, and assertions for the launcher
//! integration suite.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use crate::common::{
    LAUNCHER_CONFIG_PATH, expected_moat_dev_shell_fingerprint,
    launcher_config_json_with_devshell_name,
};
use crate::support::logged_tool::LoggedTool;
use crate::support::workspace::{
    PreparedCommand, Workspace as SharedWorkspace, find_program_on_path,
};

pub(crate) const LAUNCHER_BIN: &str = env!("CARGO_BIN_EXE_moat-launcher");
pub(crate) const GENERATING_CACHE_PHRASE: &str = "generating moat devshell cache";
pub(crate) const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
pub(crate) const CLOSURE_PATH: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0";
pub(crate) const WATCH_FILES: &[&str] = &["flake.nix"];
pub(crate) const FLAKE_NIX_CONTENT: &str = "{}\n";
pub(crate) const MOAT_DEV_SHELL_FINGERPRINT: &str =
    "879793a43d1cfda86e701ce4d578dc07f2ad1196cc7356f691d9da9517a9ca0d";
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct Workspace {
    pub(crate) shared: SharedWorkspace,
    pub(crate) project: PathBuf,
    pub(crate) server_path: PathBuf,
    pub(crate) snapshot_root: PathBuf,
    pub(crate) nix: LoggedTool,
    pub(crate) nix_store: LoggedTool,
    pub(crate) nix_cwd_log: PathBuf,
    pub(crate) server_log: PathBuf,
    pub(crate) hook_log: PathBuf,
    pub(crate) nix_env_log: PathBuf,
    pub(crate) nix_store_env_log: PathBuf,
    pub(crate) bash_env_log: PathBuf,
    pub(crate) server_env_log: PathBuf,
}

impl Workspace {
    pub(crate) fn new() -> Self {
        Self::with_project_name("project")
    }

    pub(crate) fn with_project_name(project_name: &str) -> Self {
        let shared = SharedWorkspace::new();
        let root = shared.root().to_path_buf();
        let project = shared.create_project(project_name);
        fs::write(project.join("flake.nix"), FLAKE_NIX_CONTENT)
            .expect("flake.nix should be writable");
        let snapshot_root = root.join("snapshots");
        fs::create_dir(&snapshot_root).expect("snapshot directory should be creatable");
        let server_path = shared.install_script_in(
            Path::new("server-bin"),
            "moat-server",
            &bash_path(),
            FAKE_MOAT_SERVER_SCRIPT,
        );
        let nix = LoggedTool::install(&shared, "nix", &sh_path(), FAKE_NIX_SCRIPT);
        let nix_store =
            LoggedTool::install(&shared, "nix-store", &sh_path(), FAKE_NIX_STORE_SCRIPT);
        let nix_cwd_log = create_log(&root, "nix-cwd.log");
        let server_log = create_log(&root, "server.log");
        let hook_log = create_log(&root, "hook.log");
        let nix_env_log = create_log(&root, "nix-env.log");
        let nix_store_env_log = create_log(&root, "nix-store-env.log");
        let bash_env_log = create_log(&root, "bash-env.log");
        let server_env_log = create_log(&root, "server-env.log");
        Self {
            shared,
            project,
            server_path,
            snapshot_root,
            nix,
            nix_store,
            nix_cwd_log,
            server_log,
            hook_log,
            nix_env_log,
            nix_store_env_log,
            bash_env_log,
            server_env_log,
        }
    }

    pub(crate) fn root(&self) -> &Path {
        self.shared.root()
    }

    pub(crate) fn base_command(&self) -> PreparedCommand<'_> {
        self.shared
            .prepare_command(LAUNCHER_BIN, &self.project)
            .env("FAKE_NIX_CWD_LOG", &self.nix_cwd_log)
            .env("FAKE_SERVER_LOG", &self.server_log)
            .env("FAKE_HOOK_LOG", &self.hook_log)
            .env("FAKE_SNAPSHOT_ROOT", &self.snapshot_root)
            .env("FAKE_PROFILE_TARGET", PROFILE_TARGET)
            .env("FAKE_CLOSURE_PATH", CLOSURE_PATH)
            .env("FAKE_NIX_ENV_LOG", &self.nix_env_log)
            .env("FAKE_NIX_STORE_ENV_LOG", &self.nix_store_env_log)
            .env("FAKE_BASH_ENV_LOG", &self.bash_env_log)
            .env("FAKE_SERVER_ENV_LOG", &self.server_env_log)
            .env("__NIX_MOAT_SERVER_PATH", &self.server_path)
    }

    pub(crate) fn launcher(&self) -> PreparedCommand<'_> {
        self.launcher_with_watch_files(MOAT_DEV_SHELL_FINGERPRINT, WATCH_FILES)
    }

    pub(crate) fn launcher_without_config(&self) -> PreparedCommand<'_> {
        let path = self.project.join(LAUNCHER_CONFIG_PATH);
        let _ = fs::remove_file(path);
        self.base_command()
    }

    pub(crate) fn launcher_config_path(&self) -> PathBuf {
        self.project.join(LAUNCHER_CONFIG_PATH)
    }

    pub(crate) fn write_launcher_config(&self, bytes: &[u8]) {
        let path = self.launcher_config_path();
        let moat_dir = path
            .parent()
            .expect("launcher configuration path should have a parent");
        fs::create_dir_all(moat_dir).unwrap_or_else(|error| {
            panic!("launcher configuration directory {moat_dir:?} should be creatable: {error}")
        });
        fs::write(&path, bytes).unwrap_or_else(|error| {
            panic!(
                "launcher configuration file {} should be writable: {error}",
                path.display()
            )
        });
    }

    pub(crate) fn launcher_with_raw_config(&self, bytes: &[u8]) -> PreparedCommand<'_> {
        self.write_launcher_config(bytes);
        self.base_command()
    }

    pub(crate) fn launcher_with_watch_files(
        &self,
        fingerprint: &str,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint(Some(fingerprint), watch_files)
    }

    pub(crate) fn launcher_with_optional_fingerprint(
        &self,
        fingerprint: Option<&str>,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_name("moat", fingerprint, watch_files)
    }

    pub(crate) fn launcher_with_moat_devshell_name(
        &self,
        moat_dev_shell_name: &str,
    ) -> PreparedCommand<'_> {
        let fingerprint =
            expected_moat_dev_shell_fingerprint(&[("flake.nix", Some(FLAKE_NIX_CONTENT))]);
        self.launcher_with_optional_fingerprint_and_name(
            moat_dev_shell_name,
            Some(&fingerprint),
            WATCH_FILES,
        )
    }

    pub(crate) fn launcher_with_name_watch_files_and_store_paths(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: &str,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            moat_dev_shell_name,
            Some(fingerprint),
            watch_files,
            profile_target,
            closure_path,
        )
    }

    pub(crate) fn launcher_with_optional_fingerprint_and_name(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: Option<&str>,
        watch_files: &[&str],
    ) -> PreparedCommand<'_> {
        let config =
            launcher_config_json_with_devshell_name(moat_dev_shell_name, fingerprint, watch_files);
        self.write_launcher_config(config.as_bytes());
        self.base_command()
    }

    pub(crate) fn launcher_with_fingerprint_and_store_paths(
        &self,
        fingerprint: &str,
        profile_target: &Path,
        closure_path: &Path,
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            Some(fingerprint),
            WATCH_FILES,
            profile_target,
            closure_path,
        )
    }

    pub(crate) fn launcher_with_watch_files_and_store_paths(
        &self,
        fingerprint: &str,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_store_paths(
            Some(fingerprint),
            watch_files,
            profile_target,
            closure_path,
        )
    }

    pub(crate) fn launcher_with_optional_fingerprint_and_store_paths(
        &self,
        fingerprint: Option<&str>,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_name_and_store_paths(
            "moat",
            fingerprint,
            watch_files,
            profile_target,
            closure_path,
        )
    }

    pub(crate) fn launcher_with_optional_fingerprint_and_name_and_store_paths(
        &self,
        moat_dev_shell_name: &str,
        fingerprint: Option<&str>,
        watch_files: &[&str],
        profile_target: &Path,
        closure_path: &Path,
    ) -> PreparedCommand<'_> {
        self.launcher_with_optional_fingerprint_and_name(
            moat_dev_shell_name,
            fingerprint,
            watch_files,
        )
        .env("FAKE_PROFILE_TARGET", profile_target)
        .env("FAKE_CLOSURE_PATH", closure_path)
    }

    pub(crate) fn create_store_path(&self, name: &str) -> PathBuf {
        let path = self.root().join("store").join(name);
        fs::create_dir_all(&path)
            .unwrap_or_else(|error| panic!("store path {path:?} should be creatable: {error}"));
        path
    }

    pub(crate) fn create_store_paths(&self) -> (PathBuf, PathBuf) {
        (
            self.create_store_path(store_path_basename(PROFILE_TARGET)),
            self.create_store_path(store_path_basename(CLOSURE_PATH)),
        )
    }

    pub(crate) fn prime_cache(
        &self,
        fingerprint: &str,
        profile_target: &Path,
        closure_path: &Path,
    ) {
        let output = self
            .launcher_with_fingerprint_and_store_paths(fingerprint, profile_target, closure_path)
            .run("moat-launcher should run");
        assert_success(&output, "first start should generate the cache");
        self.clear_logs();
    }

    pub(crate) fn clear_logs(&self) {
        self.nix.clear();
        self.nix_store.clear();
        for path in [
            &self.nix_cwd_log,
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

    pub(crate) fn assert_children_did_not_inherit_launcher_environment(&self, context: &str) {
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
                        "{context}: {process} must not inherit __NIX_MOAT_LAUNCHER_CONFIG; actual log: {contents:?}"
                    );
                } else if let Some(value) = line.strip_prefix("server-path=") {
                    assert_eq!(
                        value, "<unset>",
                        "{context}: {process} must not inherit __NIX_MOAT_SERVER_PATH; actual log: {contents:?}"
                    );
                } else if let Some(value) = line.strip_prefix("package-list=") {
                    assert_eq!(
                        value, "<unset>",
                        "{context}: {process} must not inherit __NIX_MOAT_COMMAND_WRAPPER_PACKAGES; actual log: {contents:?}"
                    );
                } else if let Some(value) = line.strip_prefix("loaded-fingerprint=") {
                    assert_ne!(
                        value, "<unset>",
                        "{context}: {process} must inherit __NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT; actual log: {contents:?}"
                    );
                } else if let Some(value) = line.strip_prefix("base-environment=") {
                    assert_ne!(
                        value, "<unset>",
                        "{context}: {process} must inherit __NIX_MOAT_BASE_ENVIRONMENT; actual log: {contents:?}"
                    );
                } else {
                    panic!(
                        "{context}: {process} wrote an unexpected environment log line: {line:?}"
                    );
                }
            }
        }
    }

    pub(crate) fn print_dev_env_calls(&self) -> Vec<Vec<String>> {
        self.nix
            .calls()
            .into_iter()
            .filter(|call| {
                call.first()
                    .is_some_and(|argument| argument == "print-dev-env")
            })
            .collect()
    }

    pub(crate) fn archive_calls(&self) -> Vec<Vec<String>> {
        self.nix
            .calls()
            .into_iter()
            .filter(|call| call.first().is_some_and(|argument| argument == "flake"))
            .collect()
    }

    pub(crate) fn nix_cwds(&self) -> Vec<String> {
        fs::read_to_string(&self.nix_cwd_log)
            .expect("nix cwd log should be readable")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn server_log(&self) -> String {
        fs::read_to_string(&self.server_log).expect("server log should be readable")
    }

    pub(crate) fn hook_log(&self) -> String {
        fs::read_to_string(&self.hook_log).expect("hook log should be readable")
    }
}

fn create_log(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    fs::write(&path, "").expect("test log should be creatable");
    path
}

fn store_path_basename(store_path: &str) -> &str {
    Path::new(store_path)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("store path should have a UTF-8 basename")
}

fn sh_path() -> PathBuf {
    find_program_on_path("sh").unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

fn bash_path() -> PathBuf {
    find_program_on_path("bash").unwrap_or_else(|| PathBuf::from("/bin/bash"))
}

const FAKE_NIX_SCRIPT: &str = r##"
set -u
if [ -n "${FAKE_NIX_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${__NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_NIX_ENV_LOG"
  printf 'server-path=%s\n' "${__NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_NIX_ENV_LOG"
  printf 'package-list=%s\n' "${__NIX_MOAT_COMMAND_WRAPPER_PACKAGES-<unset>}" >> "$FAKE_NIX_ENV_LOG"
fi
printf '%s\n' "$PWD" >> "$FAKE_NIX_CWD_LOG"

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
    -*)
      printf 'unexpected nix print-dev-env argument: %s\n' "$1" >&2
      exit 1
      ;;
    *)
      if [ -n "$installable" ]; then
        printf 'unexpected extra nix print-dev-env argument: %s\n' "$1" >&2
        exit 1
      fi
      installable=$1
      shift
      ;;
  esac
done

if [ -z "$profile" ] || [ -z "$installable" ]; then
  printf 'missing --profile or flake installable argument\n' >&2
  exit 1
fi

case "$installable" in
  *"#"*) flake_path=${installable%%#*} ;;
  *) flake_path=$installable ;;
esac
if [ ! -d "$flake_path" ]; then
  printf "error: path '%s' does not exist\n" "$flake_path" >&2
  exit 1
fi
if [ ! -f "$flake_path/flake.nix" ]; then
  printf "error: path '%s' is not a flake (because it doesn't contain a 'flake.nix' file)\n" "$flake_path" >&2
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
  printf 'launcher-config=%s\n' "${__NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_BASH_ENV_LOG"
  printf 'server-path=%s\n' "${__NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_BASH_ENV_LOG"
  printf 'package-list=%s\n' "${__NIX_MOAT_COMMAND_WRAPPER_PACKAGES-<unset>}" >> "$FAKE_BASH_ENV_LOG"
fi
export __NIX_MOAT_COMMAND_WRAPPER_PACKAGES='[]'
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
if [ -n "${FAKE_NIX_ENV_EXTRA:-}" ]; then
  printf '%s\n' "$FAKE_NIX_ENV_EXTRA"
fi
"##;

const FAKE_NIX_STORE_SCRIPT: &str = r#"
set -u
if [ -n "${FAKE_NIX_STORE_ENV_LOG:-}" ]; then
  printf 'launcher-config=%s\n' "${__NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
  printf 'server-path=%s\n' "${__NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
  printf 'package-list=%s\n' "${__NIX_MOAT_COMMAND_WRAPPER_PACKAGES-<unset>}" >> "$FAKE_NIX_STORE_ENV_LOG"
fi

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
  printf 'launcher-config=%s\n' "${__NIX_MOAT_LAUNCHER_CONFIG-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
  printf 'server-path=%s\n' "${__NIX_MOAT_SERVER_PATH-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
  printf 'package-list=%s\n' "${__NIX_MOAT_COMMAND_WRAPPER_PACKAGES-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
  printf 'loaded-fingerprint=%s\n' "${__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
  printf 'base-environment=%s\n' "${__NIX_MOAT_BASE_ENVIRONMENT-<unset>}" >> "$FAKE_SERVER_ENV_LOG"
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

pub(crate) fn string_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

pub(crate) fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn assert_failure(output: &Output, context: &str) {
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

pub(crate) fn assert_mode(path: &Path, expected: u32, context: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("{context}: metadata for {path:?} failed: {error}"));
    let actual = metadata.permissions().mode() & 0o777;
    assert_eq!(
        actual, expected,
        "{context}; path: {path:?}; expected: {expected:04o}; actual: {actual:04o}"
    );
}
