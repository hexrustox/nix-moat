//! Black-box integration tests for the compiled `moat-launcher` executable.
//!
//! Each test runs `moat-launcher` in a temporary project root with fake `nix`,
//! `nix-store`, and `moat-server` executables recording every invocation.

use std::env;
use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const LAUNCHER_BIN: &str = env!("CARGO_BIN_EXE_moat-launcher");
const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
const CLOSURE_PATH: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0";
const WATCH_FILES_FINGERPRINT: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Workspace {
    root: PathBuf,
    project: PathBuf,
    fake_bin: PathBuf,
    server_bin: PathBuf,
    nix_log: PathBuf,
    nix_cwd_log: PathBuf,
    nix_store_log: PathBuf,
    server_log: PathBuf,
    hook_log: PathBuf,
}

impl Workspace {
    fn new() -> Self {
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
                    let project = root.join("project");
                    fs::create_dir(&project).expect("project directory should be creatable");
                    fs::write(project.join("flake.nix"), "{}\n")
                        .expect("flake.nix should be writable");
                    let fake_bin = root.join("fake-bin");
                    fs::create_dir(&fake_bin).expect("fake bin directory should be creatable");
                    let server_bin = root.join("server-bin");
                    fs::create_dir(&server_bin).expect("server bin directory should be creatable");
                    let nix_log = root.join("nix.log");
                    let nix_cwd_log = root.join("nix-cwd.log");
                    let nix_store_log = root.join("nix-store.log");
                    let server_log = root.join("server.log");
                    let hook_log = root.join("hook.log");
                    for path in [
                        &nix_log,
                        &nix_cwd_log,
                        &nix_store_log,
                        &server_log,
                        &hook_log,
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
                        nix_log,
                        nix_cwd_log,
                        nix_store_log,
                        server_log,
                        hook_log,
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
            .env("FAKE_SERVER_BIN", &self.server_bin)
            .env("FAKE_PROFILE_TARGET", PROFILE_TARGET)
            .env("FAKE_CLOSURE_PATH", CLOSURE_PATH);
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
        let mut command = self.base_command();
        command
            .arg("--watch-files-fingerprint")
            .arg(WATCH_FILES_FINGERPRINT);
        command
    }

    fn launcher_without_fingerprint(&self) -> Command {
        self.base_command()
    }

    fn launcher_with_fingerprint(&self, fingerprint: &str) -> Command {
        let mut command = self.base_command();
        command.arg("--watch-files-fingerprint").arg(fingerprint);
        command
    }

    fn launcher_with_fingerprint_and_store_paths(
        &self,
        fingerprint: &str,
        profile_target: &Path,
        closure_path: &Path,
    ) -> Command {
        let mut command = self.launcher_with_fingerprint(fingerprint);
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
            self.create_store_path("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env"),
            self.create_store_path("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0"),
        )
    }

    fn clear_logs(&self) {
        for path in [
            &self.nix_log,
            &self.nix_cwd_log,
            &self.nix_store_log,
            &self.server_log,
            &self.hook_log,
        ] {
            fs::write(path, "")
                .unwrap_or_else(|error| panic!("test log {path:?} should be truncatable: {error}"));
        }
    }

    fn nix_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.nix_log).expect("nix log should be readable"))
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
printf 'CALL\n' >> "$FAKE_NIX_LOG"
printf '%s\n' "$PWD" >> "$FAKE_NIX_CWD_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_NIX_LOG"
done

if [ "${FAKE_NIX_FAIL:-0}" = "1" ]; then
  printf 'fake nix failure\n' >&2
  exit 1
fi

if [ "$1" != "print-dev-env" ]; then
  printf 'unexpected nix arguments: %s\n' "$*" >&2
  exit 1
fi

profile=""
shift
while [ $# -gt 0 ]; do
  case "$1" in
    --profile)
      profile=$2
      shift 2
      ;;
    .#moat)
      shift
      ;;
    *)
      printf 'unexpected nix print-dev-env argument: %s\n' "$1" >&2
      exit 1
      ;;
  esac
done

if [ -z "$profile" ]; then
  printf 'missing --profile argument\n' >&2
  exit 1
fi

ln -s "$FAKE_PROFILE_TARGET" "${profile}-1-link"
ln -s "${profile##*/}-1-link" "$profile"

if [ "${FAKE_NIX_FAIL_ENV:-0}" = "1" ]; then
  printf 'return 1\n'
  exit 0
fi

cat <<'ENV'
unset shellHook
PATH="$FAKE_SERVER_BIN:$PATH"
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

const FAKE_NIX_STORE_SCRIPT: &str = r#"
set -u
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
  --add-root)
    if [ "${FAKE_NIX_STORE_FAIL_ADD_ROOT:-0}" = "1" ]; then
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
printf 'started\n' >> "$FAKE_SERVER_LOG"
if [ "${FAKE_SERVER_WAIT_FOR_INPUT:-0}" = "1" ]; then
  printf 'server-ready\n'
  IFS= read -r _ || true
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
    assert!(
        !output.status.success(),
        "{context}; expected nonzero exit status; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with("nix-moat: "),
        "{context}; expected stderr prefixed with 'nix-moat: '; actual: {:?}",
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
    let output = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");

    assert_success(&output, "first start with no cache should succeed");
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
        "moatShellHook must run exactly once before moat-server starts"
    );
}

#[test]
fn first_start_generates_devshell_cache_with_nix_and_nix_store() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");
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
        vec![workspace.project.display().to_string()],
        "nix print-dev-env must run from the project root"
    );
    let nix_calls = workspace.nix_calls();
    assert_eq!(
        nix_calls.len(),
        1,
        "first start must invoke nix exactly once; actual calls: {nix_calls:?}"
    );
    let nix_call = &nix_calls[0];
    assert_eq!(
        (
            nix_call.first().map(String::as_str),
            nix_call.get(1).map(String::as_str),
            nix_call.get(3).map(String::as_str)
        ),
        (Some("print-dev-env"), Some("--profile"), Some(".#moat")),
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
fn first_start_publishes_env_closure_profile_and_metadata() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");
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
        metadata.contains("format-version=1")
            && metadata.contains(&format!(
                "watch-files-fingerprint={WATCH_FILES_FINGERPRINT}"
            ))
            && metadata.contains(&format!("profile-target={PROFILE_TARGET}")),
        "cache metadata must record format version, watch-files fingerprint, and profile target; actual: {metadata:?}"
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
fn missing_watch_fingerprint_argument_fails_without_running_tools() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher_without_fingerprint()
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "missing fingerprint argument must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--watch-files-fingerprint"),
        "missing fingerprint error must name the required argument; actual: {stderr:?}"
    );
    assert!(
        workspace.nix_calls().is_empty()
            && workspace.nix_store_calls().is_empty()
            && workspace.server_log().is_empty(),
        "missing fingerprint must fail before invoking tools or starting moat-server"
    );
    assert!(
        !workspace.project.join(".nix-moat").exists(),
        "argument validation must fail before creating .nix-moat"
    );
}

#[test]
fn failed_generation_leaves_no_usable_cache_and_does_not_start_moat_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL", "1")
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "failed nix print-dev-env must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nix print-dev-env") && stderr.contains("fake nix failure"),
        "generation failure must report the command and tool stderr; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty(),
        "failed generation must not start moat-server; actual server log: {:?}",
        workspace.server_log()
    );
    assert!(
        workspace.hook_log().is_empty(),
        "failed generation must not run moatShellHook"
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
fn failed_nix_store_export_leaves_no_usable_cache_or_server() {
    let workspace = Workspace::new();
    let output = workspace
        .launcher()
        .env("FAKE_NIX_STORE_FAIL_EXPORT", "1")
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "failed profile export must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("export") && stderr.contains("fake nix-store export failure"),
        "profile export failure must identify the failed step and tool stderr; actual: {stderr:?}"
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
    let output = workspace
        .launcher()
        .env("FAKE_NIX_STORE_FAIL_ADD_ROOT", "1")
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "failed GC-root registration must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("GC root")
            && stderr.contains("add-root")
            && stderr.contains("fake nix-store add-root failure"),
        "GC-root failure must identify the step and tool stderr; actual: {stderr:?}"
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

    let output = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "failed cache publication must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("publish") && stderr.contains("closure-paths"),
        "publication failure must identify the failed cache file; actual: {stderr:?}"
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
    let output = workspace
        .launcher()
        .env("FAKE_NIX_FAIL_ENV", "1")
        .output()
        .expect("moat-launcher should run");

    assert_failure(&output, "failed environment sourcing must fail startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to source") && stderr.contains("moat devshell environment"),
        "sourcing failure must report a clear error; actual: {stderr:?}"
    );
    assert!(
        workspace.server_log().is_empty() && workspace.hook_log().is_empty(),
        "sourcing failure must not run moatShellHook or start moat-server"
    );
}

#[test]
fn moat_shell_hook_runs_exactly_once_on_every_start() {
    let workspace = Workspace::new();
    let first = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "first start must run moatShellHook exactly once"
    );

    fs::write(&workspace.server_log, "").expect("server log should be truncatable");
    fs::write(&workspace.hook_log, "").expect("hook log should be truncatable");
    let second = workspace
        .launcher()
        .output()
        .expect("moat-launcher should run");
    assert_success(&second, "second start should succeed");
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "each start must run moatShellHook exactly once, not skip or duplicate it"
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

    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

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
        "cache hit must run moatShellHook exactly once through the sourced environment"
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "cache hit must start moat-server with the cached devshell environment"
    );
}

#[test]
fn changed_watch_fingerprint_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let changed_fingerprint = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            changed_fingerprint,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(&second, "changed fingerprint should regenerate the cache");
    assert_eq!(
        workspace.nix_calls().len(),
        1,
        "changed fingerprint must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let metadata = fs::read_to_string(workspace.project.join(".nix-moat/metadata"))
        .expect("regenerated metadata should be readable");
    assert!(
        metadata.contains(&format!("watch-files-fingerprint={changed_fingerprint}"))
            && !metadata.contains(&format!(
                "watch-files-fingerprint={WATCH_FILES_FINGERPRINT}"
            )),
        "regenerated metadata must record the new watch-files fingerprint; actual: {metadata:?}"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "regenerated cache start must still run moatShellHook exactly once"
    );
}

#[test]
fn compatible_cache_from_another_nix_moat_version_is_reused() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut reordered_metadata = String::new();
    for line in metadata.lines().rev() {
        reordered_metadata.push_str(line);
        reordered_metadata.push('\n');
    }
    fs::write(&metadata_path, reordered_metadata).expect("reordered metadata should be writable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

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
        "compatible cache reuse must still run moatShellHook exactly once"
    );
}

#[test]
fn metadata_truncated_at_line_boundary_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    let mut truncated_metadata = String::new();
    for line in metadata.lines().take(3) {
        truncated_metadata.push_str(line);
        truncated_metadata.push('\n');
    }
    fs::write(&metadata_path, truncated_metadata).expect("truncated metadata should be writable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(
        &second,
        "metadata truncated at a line boundary should regenerate the cache",
    );
    assert_eq!(
        workspace.nix_calls().len(),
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
    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    let metadata_path = workspace.project.join(".nix-moat/metadata");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::write(
        &metadata_path,
        metadata.replace("format-version=1", "format-version=999"),
    )
    .expect("metadata should be writable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(
        &second,
        "incompatible cache format version should regenerate the cache",
    );
    assert_eq!(
        workspace.nix_calls().len(),
        1,
        "incompatible format version must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    let regenerated =
        fs::read_to_string(&metadata_path).expect("regenerated metadata should be readable");
    assert!(
        regenerated.contains("format-version=1") && !regenerated.contains("format-version=999"),
        "regenerated metadata must record the current format version; actual: {regenerated:?}"
    );
}

#[test]
fn missing_cache_files_regenerate_cache() {
    for entry in [
        "env.sh",
        "closure-paths",
        "profile.export",
        "metadata",
        "profile",
    ] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        let first = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");
        assert_success(&first, "first start should generate the cache");
        let entry_path = workspace.project.join(".nix-moat").join(entry);
        assert!(
            fs::symlink_metadata(&entry_path).is_ok(),
            "generated cache should contain {entry}"
        );
        fs::remove_file(&entry_path)
            .unwrap_or_else(|error| panic!("cache entry {entry} should be removable: {error}"));
        workspace.clear_logs();

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");

        assert_success(
            &second,
            &format!("missing {entry} should regenerate the cache"),
        );
        assert_eq!(
            workspace.nix_calls().len(),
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
    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("cache directory should be removable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(
        &second,
        "deleted cache directory should regenerate the cache",
    );
    assert_eq!(
        workspace.nix_calls().len(),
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
        let first = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");
        assert_success(&first, "first start should generate the cache");
        fs::write(workspace.project.join(".nix-moat").join(entry), contents)
            .unwrap_or_else(|error| panic!("{label}: cache entry should be writable: {error}"));
        workspace.clear_logs();

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");

        assert_success(&second, &format!("{label} should regenerate the cache"));
        assert_eq!(
            workspace.nix_calls().len(),
            1,
            "{label} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "{label}: regenerated cache must run moatShellHook exactly once"
        );
    }
}

#[test]
fn corrupted_profile_gc_root_regenerates_cache() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let first = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");
    assert_success(&first, "first start should generate the cache");
    let profile_root = workspace.project.join(".nix-moat/profile");
    fs::remove_file(&profile_root).expect("profile GC root should be removable");
    std::os::unix::fs::symlink(workspace.root.join("wrong-target"), &profile_root)
        .expect("corrupt profile GC root should be creatable");
    workspace.clear_logs();

    let second = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(
        &second,
        "corrupted profile GC root should regenerate the cache",
    );
    assert_eq!(
        workspace.nix_calls().len(),
        1,
        "corrupted profile GC root must invoke nix print-dev-env exactly once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert_eq!(
        fs::read_link(&profile_root).expect("profile GC root should remain a symlink"),
        profile_target,
        "regeneration must restore the profile GC root to the profile target"
    );
}

#[test]
fn unavailable_store_paths_regenerate_cache() {
    for missing in ["profile target", "closure path"] {
        let workspace = Workspace::new();
        let (profile_target, closure_path) = workspace.create_store_paths();
        let first = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");
        assert_success(&first, "first start should generate the cache");
        let removed = if missing == "profile target" {
            &profile_target
        } else {
            &closure_path
        };
        fs::remove_dir_all(removed)
            .unwrap_or_else(|error| panic!("{missing} should be removable: {error}"));
        workspace.clear_logs();

        let second = workspace
            .launcher_with_fingerprint_and_store_paths(
                WATCH_FILES_FINGERPRINT,
                &profile_target,
                &closure_path,
            )
            .output()
            .expect("moat-launcher should run");

        assert_success(
            &second,
            &format!("unavailable {missing} should regenerate the cache"),
        );
        assert_eq!(
            workspace.nix_calls().len(),
            1,
            "unavailable {missing} must invoke nix print-dev-env exactly once; actual calls: {:?}",
            workspace.nix_calls()
        );
        assert_eq!(
            workspace.server_log(),
            "started\n",
            "unavailable {missing}: regenerated cache must start moat-server"
        );
        assert_eq!(
            workspace.hook_log(),
            "hook\n",
            "unavailable {missing}: regenerated cache must run moatShellHook exactly once"
        );
    }
}

#[test]
fn deleting_cache_while_server_runs_does_not_disturb_it_and_next_start_regenerates() {
    let workspace = Workspace::new();
    let (profile_target, closure_path) = workspace.create_store_paths();
    let mut child = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .env("FAKE_SERVER_WAIT_FOR_INPUT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat-launcher should spawn");
    let mut stdin = child.stdin.take().expect("launcher stdin should be piped");
    let stdout = child
        .stdout
        .take()
        .expect("launcher stdout should be piped");
    let mut stdout = BufReader::new(stdout);
    let mut ready = String::new();
    stdout
        .read_line(&mut ready)
        .expect("server-ready line should be readable");
    assert_eq!(
        ready, "server-ready\n",
        "fake moat-server should signal readiness before the cache is deleted"
    );

    let moat_dir = workspace.project.join(".nix-moat");
    fs::remove_dir_all(&moat_dir).expect("running server cache should be removable");
    stdin
        .write_all(b"\n")
        .expect("running server should be releasable");
    drop(stdin);
    let status = child.wait().expect("launcher should finish");
    assert!(
        status.success(),
        "deleting cache while moat-server runs must not disturb it; status: {status:?}"
    );
    let mut output = String::new();
    stdout
        .read_to_string(&mut output)
        .expect("remaining server output should be readable");
    assert_eq!(
        output,
        "variable=from-devshell\nplain=plain-devshell\nfunction:from-server\nhook-count=1\n",
        "running moat-server must still complete with its cached devshell environment"
    );
    assert_eq!(
        workspace.hook_log(),
        "hook\n",
        "running server start must still have run moatShellHook exactly once"
    );

    workspace.clear_logs();
    let next = workspace
        .launcher_with_fingerprint_and_store_paths(
            WATCH_FILES_FINGERPRINT,
            &profile_target,
            &closure_path,
        )
        .output()
        .expect("moat-launcher should run");

    assert_success(
        &next,
        "next start after cache deletion should regenerate the cache",
    );
    assert_eq!(
        workspace.nix_calls().len(),
        1,
        "next start after deleting the cache must invoke nix print-dev-env once; actual calls: {:?}",
        workspace.nix_calls()
    );
    assert!(
        moat_dir.join("metadata").is_file() && moat_dir.join("env.sh").is_file(),
        "next start must publish a complete cache after deletion"
    );
}
