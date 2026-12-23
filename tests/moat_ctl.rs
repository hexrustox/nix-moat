//! Black-box integration tests for the compiled `moat-ctl` lifecycle binary.
//!
//! Each test runs `moat-ctl` in a temporary project root with fake `podman` and
//! `nix-store` executables first on `PATH`, recording every invocation in logs.

use std::env;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

mod common;

use common::{expected_watch_files_fingerprint, sha256_hex};

const MOAT_CTL_BIN: &str = env!("CARGO_BIN_EXE_moat-ctl");
const IMAGE_REF: &str = "nix-moat:test-image";
const IMAGE_PATH: &str = "/nix/store/11111111111111111111111111111111-nix-moat-image";
const IMAGE_DRV: &str = "/nix/store/22222222222222222222222222222222-nix-moat-image.drv";
const WATCH_FILES_LABEL: &str = "nix-moat.watch-files-fingerprint";
const OPTIONS_FINGERPRINT_LABEL: &str = "nix-moat.options-fingerprint";
const EMPTY_WATCH_FILES_FINGERPRINT: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const EMPTY_OPTIONS_FINGERPRINT: &str =
    "df3f619804a92fdb4057192dc43dd748ea778adc52bc498ce80524c014b81119";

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
                    write_script(&fake_bin, "podman", FAKE_PODMAN_SCRIPT);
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
        let mut command = self.base_command(cwd);
        command.args(image_args());
        command
    }

    fn base_command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(MOAT_CTL_BIN);
        command
            .current_dir(cwd)
            .env("FAKE_PODMAN_STATE", &self.state_dir)
            .env("FAKE_PODMAN_LOG", &self.podman_log)
            .env("FAKE_NIX_STORE_LOG", &self.nix_store_log)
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

    fn command_with_image(
        &self,
        cwd: &Path,
        image_ref: &str,
        image_path: &str,
        image_drv: &str,
    ) -> Command {
        let mut command = self.base_command(cwd);
        command.args([
            "--image-ref",
            image_ref,
            "--image-path",
            image_path,
            "--image-drv",
            image_drv,
        ]);
        command
    }

    fn command_with_watch_files(&self, cwd: &Path, watch_files: &[&str]) -> Command {
        let mut command = self.command(cwd);
        for watch_file in watch_files {
            command.arg("--watch-file").arg(watch_file);
        }
        command
    }

    fn command_with_podman_create_options(&self, cwd: &Path, options: &[&str]) -> Command {
        let mut command = self.command(cwd);
        for option in options {
            command.arg("--podman-create-option").arg(option);
        }
        command
    }

    fn clear_logs(&self) {
        fs::write(&self.podman_log, "").expect("podman log should be truncatable");
        fs::write(&self.nix_store_log, "").expect("nix-store log should be truncatable");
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
        self.set_container_label_for(name, WATCH_FILES_LABEL, value);
    }

    fn set_options_fingerprint(&self, name: &str, value: &str) {
        self.set_container_label_for(name, OPTIONS_FINGERPRINT_LABEL, value);
    }

    fn set_current_container(&self, name: &str, running: bool, watch_files_fingerprint: &str) {
        self.set_running_with_labels(
            name,
            running,
            watch_files_fingerprint,
            EMPTY_OPTIONS_FINGERPRINT,
        );
    }

    fn set_running_with_labels(
        &self,
        name: &str,
        running: bool,
        watch_files_fingerprint: &str,
        options_fingerprint: &str,
    ) {
        self.set_container_running(name, running);
        self.set_container_label(name, watch_files_fingerprint);
        self.set_options_fingerprint(name, options_fingerprint);
    }

    fn container_label(&self, name: &str) -> Option<String> {
        self.container_label_for(name, WATCH_FILES_LABEL)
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

const FAKE_PODMAN_SCRIPT: &str = r#"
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
      '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}')
        label_file="$FAKE_PODMAN_STATE/$name/label.nix-moat.watch-files-fingerprint"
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

fn expected_launcher_config_json(fingerprint: &str, watch_files: &[&str]) -> String {
    let fingerprint = serde_json::to_string(fingerprint)
        .expect("test fingerprint should serialize to a JSON string");
    let watch_files = watch_files
        .iter()
        .map(|watch_file| {
            serde_json::to_string(watch_file)
                .expect("test watch file should serialize to a JSON string")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"watchFilesFingerprint\":{fingerprint},\"watchFiles\":[{watch_files}]}}")
}

fn expected_create_call(
    project: &Path,
    container: &str,
    watch_files_fingerprint: &str,
    options: &[&str],
    options_fingerprint: &str,
) -> Vec<String> {
    expected_create_call_with_watch_files(
        project,
        container,
        watch_files_fingerprint,
        options,
        options_fingerprint,
        &[],
    )
}

fn expected_create_call_with_watch_files(
    project: &Path,
    container: &str,
    watch_files_fingerprint: &str,
    options: &[&str],
    options_fingerprint: &str,
    watch_files: &[&str],
) -> Vec<String> {
    let root = project.to_str().expect("test project path should be UTF-8");
    let volume = format!("{root}:{root}:rw");
    let watch_label = format!("{WATCH_FILES_LABEL}={watch_files_fingerprint}");
    let options_label = format!("{OPTIONS_FINGERPRINT_LABEL}={options_fingerprint}");
    let launcher_config = format!(
        "NIX_MOAT_LAUNCHER_CONFIG={}",
        expected_launcher_config_json(watch_files_fingerprint, watch_files)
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
    args.extend(string_args(&[
        "--label",
        &watch_label,
        "--label",
        &options_label,
        "--env",
        &launcher_config,
    ]));
    args.extend(string_args(&[IMAGE_REF, "/bin/moat-launcher"]));
    args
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
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &[],
                EMPTY_OPTIONS_FINGERPRINT
            ),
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
        Some(EMPTY_WATCH_FILES_FINGERPRINT.to_owned()),
        "fresh entry with empty watchFiles must store the deterministic empty watch-files fingerprint"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "fresh entry with empty podmanCreateOptions must store the deterministic empty options fingerprint"
    );
    assert_eq!(
        workspace.container_env(&container, "NIX_MOAT_LAUNCHER_CONFIG"),
        Some(expected_launcher_config_json(
            EMPTY_WATCH_FILES_FINGERPRINT,
            &[]
        )),
        "fresh entry must store the launcher configuration in container environment configuration"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "setup must never create or modify .nix-moat"
    );
}

#[test]
fn fresh_entry_selects_launcher_and_passes_current_watch_files_fingerprint() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "locked").expect("watch file should be writable");
    let fingerprint = expected_watch_files_fingerprint(&[("flake.lock", Some("locked"))]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "fresh entry with a watch file should succeed");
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
    let config = expected_launcher_config_json(&fingerprint, &["flake.lock"]);
    assert!(
        create.contains(&format!("NIX_MOAT_LAUNCHER_CONFIG={config}")),
        "create must pass the current computed watch-files fingerprint and watch files in launcher configuration; actual create args: {create:?}"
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
    assert!(
        !project.join(".nix-moat").exists(),
        "moat-ctl must not read or modify .nix-moat while creating the container"
    );
}

#[test]
fn fresh_entry_passes_all_configured_watch_files_to_launcher() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    let expected =
        expected_watch_files_fingerprint(&[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))]);

    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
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
    let expected_config = expected_launcher_config_json(&expected, &["b.lock", "a.lock", "a.lock"]);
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
    let expected_fingerprint = expected_watch_files_fingerprint(&[
        ("back\\slash.lock", Some("content-2")),
        ("naïve-日本語.lock", Some("content-3")),
        ("quoted \"name\".lock", Some("content-1")),
        ("spaced name.lock", Some("content-0")),
    ]);

    let output = workspace
        .command_with_watch_files(&project, &watch_files)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "JSON-special watch file paths should serialize safely into launcher configuration",
    );
    let expected_config = expected_launcher_config_json(&expected_fingerprint, &watch_files);
    let parsed: serde_json::Value =
        serde_json::from_str(&expected_config).expect("expected config should be valid JSON");
    assert_eq!(
        parsed["watchFiles"],
        serde_json::json!(watch_files),
        "test expectation should preserve special characters"
    );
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
        ("/etc/passwd", "must be relative"),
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
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("watch file")
                && stderr.contains(expected_detail)
                && stderr.contains(watch_file),
            "watch path {watch_file:?} error should name the path and rejection reason; actual: {stderr:?}"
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
    let expected = expected_watch_files_fingerprint(&[("flake.lock", None)]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "missing watch file should still be fingerprinted");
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
    let expected = expected_watch_files_fingerprint(&[("broken.lock", None)]);

    let output = workspace
        .command_with_watch_files(&project, &["broken.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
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
    let expected = expected_watch_files_fingerprint(&[("link.lock", Some("lock-content"))]);

    let output = workspace
        .command_with_watch_files(&project, &["link.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "symlinked watch file should fingerprint target content",
    );
    assert_eq!(
        workspace.container_label(&container),
        Some(expected),
        "watch symlink must fingerprint its configured path with the target file's content"
    );
}

#[test]
fn reordered_and_duplicate_watch_files_fingerprint_as_sorted_unique_paths() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("b.lock"), "bravo").expect("b.lock should be writable");
    fs::write(project.join("a.lock"), "alpha").expect("a.lock should be writable");
    let expected =
        expected_watch_files_fingerprint(&[("a.lock", Some("alpha")), ("b.lock", Some("bravo"))]);

    let output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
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
    let plain_expected = expected_watch_files_fingerprint(&[("a.lock", Some("same"))]);
    let dot_expected = expected_watch_files_fingerprint(&[("./a.lock", Some("same"))]);

    let plain_output = workspace
        .command_with_watch_files(&plain_project, &["a.lock"])
        .output()
        .expect("moat-ctl should run");
    let dot_output = workspace
        .command_with_watch_files(&dot_project, &["./a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(&plain_output, "plain watch path should be fingerprinted");
    assert_success(
        &dot_output,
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("watch file")
            && stderr.contains("watched-dir")
            && stderr.contains("directory"),
        "directory watch path error should identify the path and directory rejection; actual: {stderr:?}"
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
        stderr.contains("watch file") && stderr.contains("secret.lock") && stderr.contains("read"),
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
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_current_container(&container, true, EMPTY_WATCH_FILES_FINGERPRINT);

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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
        ],
        "reuse must check existence, running state, and watch-files label, leaving the running container untouched"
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
    workspace.set_current_container(&container, false, EMPTY_WATCH_FILES_FINGERPRINT);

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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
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
    assert_success(
        &first_output,
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    let second_output = workspace
        .command_with_watch_files(&project, &["b.lock", "a.lock", "a.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second_output,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
fn existing_running_container_with_missing_watch_label_is_recreated() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    workspace.set_container_running(&container, true);
    workspace.set_options_fingerprint(&container, EMPTY_OPTIONS_FINGERPRINT);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "missing watch-files label should trigger recreation",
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &[],
                EMPTY_OPTIONS_FINGERPRINT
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
        Some(EMPTY_WATCH_FILES_FINGERPRINT.to_owned()),
        "recreated container must carry the current watch-files fingerprint"
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(EMPTY_OPTIONS_FINGERPRINT.to_owned()),
        "recreated container must carry the current options fingerprint"
    );
    assert!(
        !project.join(".nix-moat").exists(),
        "recreation must never touch .nix-moat"
    );
}

#[test]
fn existing_stopped_container_with_mismatching_watch_label_is_recreated_without_stop() {
    let workspace = Workspace::new();
    let project = workspace.create_project("project");
    let container = expected_container_name("project", &project);
    fs::write(project.join("flake.lock"), "new-lock").expect("flake.lock should be writable");
    workspace.set_current_container(&container, false, &"0".repeat(64));
    let expected = expected_watch_files_fingerprint(&[("flake.lock", Some("new-lock"))]);

    let output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
        "mismatching watch-files label should trigger recreation",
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
                &expected,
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
        "recreated container must carry the new watch-files fingerprint"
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
    assert_success(
        &first_output,
        "initial watched container creation should succeed",
    );
    workspace.clear_logs();

    fs::write(project.join("flake.lock"), "version-2").expect("flake.lock should be writable");
    let expected = expected_watch_files_fingerprint(&[("flake.lock", Some("version-2"))]);
    let second_output = workspace
        .command_with_watch_files(&project, &["flake.lock"])
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second_output,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
                &expected,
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
        "recreated container must carry the updated watch-files fingerprint"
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stop") && stderr.contains(&container),
        "stop failure error must mention stopping the container; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
                &container,
            ]),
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("remove") && stderr.contains(&container),
        "removal failure error must mention removing the container; actual: {stderr:?}"
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["inspect", "--format", "{{.State.Running}}", &container]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
    write_script(&podman_only_bin, "podman", FAKE_PODMAN_SCRIPT);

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
    workspace.set_current_container(&container, false, EMPTY_WATCH_FILES_FINGERPRINT);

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
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
                &container,
            ]),
            string_args(&[
                "inspect",
                "--format",
                "{{index .Config.Labels \"nix-moat.options-fingerprint\"}}",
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
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(option) && stderr.contains("podman"),
            "forbidden option error should name the rejected token and Podman options; actual: {stderr:?}"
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

    let output = workspace
        .command_with_podman_create_options(&project, &options)
        .output()
        .expect("moat-ctl should run");

    assert_success(&output, "allowed podman create options should be forwarded");
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &options,
                &expected_fingerprint,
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

    let first_output = workspace
        .command_with_podman_create_options(&project, &first_options)
        .output()
        .expect("moat-ctl should run");
    assert_success(&first_output, "initial options creation should succeed");
    workspace.clear_logs();

    let second_output = workspace
        .command_with_podman_create_options(&project, &second_options)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second_output,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &second_options,
                &second_fingerprint,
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
    workspace.set_container_running(&container, true);
    workspace.set_container_label(&container, EMPTY_WATCH_FILES_FINGERPRINT);

    let output = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &[],
                EMPTY_OPTIONS_FINGERPRINT,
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
    workspace.set_running_with_labels(
        &container,
        true,
        EMPTY_WATCH_FILES_FINGERPRINT,
        &"0".repeat(64),
    );

    let output = workspace
        .command_with_podman_create_options(&project, &options)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &output,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &options,
                &expected_fingerprint,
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

fn seed_devshell_cache(project: &Path) -> SeededCache {
    const PROFILE_TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-nix-shell-env";
    let moat_dir = project.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("cache directory should be creatable");
    let env_script = b"# cached devshell environment\n".to_vec();
    let closure_paths = b"/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-hello-1.0\n".to_vec();
    let profile_export = b"FAKE_EXPORT\n".to_vec();
    let metadata = format!(
        "format-version=1\nwatch-files-fingerprint={EMPTY_WATCH_FILES_FINGERPRINT}\nprofile-target={PROFILE_TARGET}\nenv-script-sha256={}\nclosure-paths-sha256={}\nprofile-export-sha256={}\n",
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
    let cache = seed_devshell_cache(&project);

    let first = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");
    assert_success(&first, "initial container creation should succeed");
    cache.assert_intact("initial container creation");
    workspace.clear_logs();

    let options = ["--env", "MODE=changed"];
    let expected_options = expected_options_fingerprint(&options);
    let second = workspace
        .command_with_podman_create_options(&project, &options)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second,
        "changing only Podman creation options should recreate the container",
    );
    assert_eq!(
        workspace.container_options_fingerprint(&container),
        Some(expected_options),
        "recreated container must carry the updated options fingerprint"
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
    let cache = seed_devshell_cache(&project);

    let first = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");
    assert_success(&first, "initial container creation should succeed");
    let container_state = workspace.state_dir.join(&container);
    fs::remove_dir_all(&container_state)
        .expect("manual teardown should remove the container state");
    cache.assert_intact("manual teardown");
    workspace.clear_logs();

    let second = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second,
        "entry after manual teardown should create a fresh container",
    );
    assert_eq!(
        workspace.podman_calls(),
        vec![
            string_args(&["container", "exists", &container]),
            string_args(&["load", "-i", IMAGE_PATH]),
            expected_create_call(
                &project,
                &container,
                EMPTY_WATCH_FILES_FINGERPRINT,
                &[],
                EMPTY_OPTIONS_FINGERPRINT
            ),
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
    let first = workspace
        .command(&project)
        .output()
        .expect("moat-ctl should run");
    assert_success(&first, "initial container creation should succeed");
    let cache = seed_devshell_cache(&project);
    workspace.clear_logs();
    let changed_ref = "nix-moat:changed-image";
    let changed_path = "/nix/store/cccccccccccccccccccccccccccccccc-nix-moat-image";
    let changed_drv = "/nix/store/dddddddddddddddddddddddddddddddd-nix-moat-image.drv";

    let second = workspace
        .command_with_image(&project, changed_ref, changed_path, changed_drv)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &second,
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
                "{{index .Config.Labels \"nix-moat.watch-files-fingerprint\"}}",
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
        .command_with_image(&project, changed_ref, changed_path, changed_drv)
        .output()
        .expect("moat-ctl should run");

    assert_success(
        &third,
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
