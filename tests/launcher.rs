//! Black-box integration tests for the compiled `moat-launcher` executable.
//!
//! Each test runs `moat-launcher` in a temporary project root with fake `nix`,
//! `nix-store`, and `moat-server` executables recording every invocation.

use std::env;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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
