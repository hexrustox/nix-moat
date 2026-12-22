//! Black-box integration tests for the compiled `moat-ctl` lifecycle binary.
//!
//! Each test runs `moat-ctl` in a temporary project root with fake `podman` and
//! `nix-store` executables first on `PATH`, recording every invocation in logs.

use std::env;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const MOAT_CTL_BIN: &str = env!("CARGO_BIN_EXE_moat-ctl");
const IMAGE_REF: &str = "nix-moat:test-image";
const IMAGE_PATH: &str = "/nix/store/11111111111111111111111111111111-nix-moat-image";
const IMAGE_DRV: &str = "/nix/store/22222222222222222222222222222222-nix-moat-image.drv";

struct Workspace {
    root: PathBuf,
    fake_bin: PathBuf,
    state_dir: PathBuf,
    podman_log: PathBuf,
    nix_store_log: PathBuf,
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
                    fs::write(&podman_log, "").expect("podman log should be creatable");
                    fs::write(&nix_store_log, "").expect("nix-store log should be creatable");
                    write_script(&fake_bin, "podman", fake_podman_script());
                    write_script(&fake_bin, "nix-store", fake_nix_store_script());
                    return Self {
                        root,
                        fake_bin,
                        state_dir,
                        podman_log,
                        nix_store_log,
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
        let mut command = Command::new(MOAT_CTL_BIN);
        command
            .current_dir(cwd)
            .args(image_args())
            .env("FAKE_PODMAN_STATE", &self.state_dir)
            .env("FAKE_PODMAN_LOG", &self.podman_log)
            .env("FAKE_NIX_STORE_LOG", &self.nix_store_log);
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

    fn podman_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.podman_log).expect("podman log should be readable"))
    }

    fn nix_store_calls(&self) -> Vec<Vec<String>> {
        parse_calls(&fs::read(&self.nix_store_log).expect("nix-store log should be readable"))
    }

    fn set_container_running(&self, name: &str, running: bool) {
        let container = self.state_dir.join(name);
        fs::create_dir_all(&container).expect("fake container directory should be creatable");
        let value = if running { "true\n" } else { "false\n" };
        fs::write(container.join("running"), value).expect("fake running state should be writable");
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
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn image_args() -> Vec<&'static str> {
    vec![
        "--image-ref",
        IMAGE_REF,
        "--image-path",
        IMAGE_PATH,
        "--image-drv",
        IMAGE_DRV,
    ]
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

fn fake_podman_script() -> &'static str {
    r#"
set -u
printf 'CALL\n' >> "$FAKE_PODMAN_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_PODMAN_LOG"
done

fail() {
  printf '%s\n' "$1" >&2
  exit 1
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
    if [ "$1" != "--format" ] || [ "$2" != "{{.State.Running}}" ]; then
      fail "unexpected inspect args: $*"
    fi
    name=$3
    if [ ! -d "$FAKE_PODMAN_STATE/$name" ]; then
      fail "no such container: $name"
    fi
    read -r running < "$FAKE_PODMAN_STATE/$name/running"
    printf '%s\n' "$running"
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
  *)
    fail "unsupported podman command: $subcommand $*"
    ;;
esac
"#
}

fn fake_nix_store_script() -> &'static str {
    r#"
set -u
printf 'CALL\n' >> "$FAKE_NIX_STORE_LOG"
for arg in "$@"; do
  printf '%s\n' "$arg" >> "$FAKE_NIX_STORE_LOG"
done

if [ "${FAKE_NIX_STORE_FAIL:-0}" = "1" ]; then
  printf 'fake nix-store failure\n' >&2
  exit 1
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
    assert!(
        output.stdout.is_empty(),
        "{context}; failure must not print assignments to stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sha256sum should spawn");
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("sha256sum stdin should be piped")
            .write_all(bytes)
            .expect("sha256sum input should be writable");
    }
    let output = child.wait_with_output().expect("sha256sum should finish");
    assert_success(&output, "sha256sum should hash test input");
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .next()
        .expect("sha256sum should print a digest")
        .to_owned()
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

#[test]
fn fresh_entry_realizes_loads_creates_and_starts_container_and_leaves_moat_dir_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let subdirectory = project.join("nested/deeper");
    fs::create_dir_all(&subdirectory).expect("nested project directory should be creatable");
    let container = expected_container_name("project", &project);

    let output = workspace
        .command(&subdirectory)
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "fresh host entry should succeed");
    assert!(
        output.stderr.is_empty(),
        "fresh host entry must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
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
            string_args(&[
                "create",
                "--name",
                &container,
                "--init",
                "--workdir",
                project.to_str().expect("test project path should be UTF-8"),
                "--volume",
                &format!("{}:{}:rw", project.display(), project.display()),
                IMAGE_REF,
                "/bin/nix",
                "develop",
                ".#moat",
                "--command",
                "moat-server",
            ]),
            string_args(&["start", &container]),
        ],
        "fresh entry must check existence, load the image, create the container with managed flags, then start it"
    );
    assert!(
        workspace.container_exists(&container) && workspace.container_running(&container),
        "fresh entry must leave the newly created container running"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "setup must never create or modify .nix-moat"
    );
}

#[test]
fn existing_running_container_is_left_untouched() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "running container reuse should succeed");
    assert!(
        output.stderr.is_empty(),
        "successful reuse must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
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
        ],
        "reuse must only check existence and running state, leaving the running container untouched"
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
    workspace.set_container_running(&container, false);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "stopped container start should succeed");
    assert!(
        output.stderr.is_empty(),
        "starting a stopped container must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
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
            string_args(&["start", &container]),
        ],
        "stopped container must be inspected and started without load or create"
    );
    assert!(
        workspace.container_running(&container),
        "started container must be running"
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

    assert_success(&output, "symlinked subdirectory discovery should succeed");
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

        assert_success(
            &output,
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("flake.nix"),
        "missing flake error must mention flake.nix; actual: {stderr:?}"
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

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "hostile project path should still succeed");
    assert!(
        output.stderr.is_empty(),
        "hostile project path setup must not log errors; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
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
        stderr.contains("podman"),
        "missing podman error must mention podman; actual: {stderr:?}"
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
    write_script(&podman_only_bin, "podman", fake_podman_script());

    let output = workspace
        .command(&project)
        .env("PATH", &podman_only_bin)
        .output()
        .expect("moat-ctl should run");

    assert_failure(&output, "missing nix-store must fail setup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nix-store"),
        "missing nix-store error must mention nix-store; actual: {stderr:?}"
    );
    let container = expected_container_name("project", &project);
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("realize") && stderr.contains(IMAGE_REF),
        "realization error must mention realizing the image reference; actual: {stderr:?}"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("load") && stderr.contains(IMAGE_REF),
        "load error must mention loading the image reference; actual: {stderr:?}"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("exists") && stderr.contains("exited 2"),
        "exists failure must mention the check and Podman exit status; actual: {stderr:?}"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("inspect") && stderr.contains(&container),
        "inspection error must name the failed inspection and container; actual: {stderr:?}"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("create") && stderr.contains(&container),
        "creation error must mention creating the container; actual: {stderr:?}"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("start") && stderr.contains(&container),
        "new-container start error must mention starting the container; actual: {stderr:?}"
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
    workspace.set_container_running(&container, false);

    let output = workspace
        .command(&project)
        .env("FAKE_PODMAN_FAIL_START", "1")
        .output()
        .expect("moat-ctl should run");

    assert_failure(
        &output,
        "starting an existing stopped container failure must fail setup",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("start") && stderr.contains(&container),
        "existing-container start error must mention starting the container; actual: {stderr:?}"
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

    assert_success(
        &output,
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
