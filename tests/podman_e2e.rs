//! Explicit rootless Podman warm-only check for the layered end-to-end store.
//!
//! This test is ignored by default because it requires real Nix, Git, a
//! working rootless Podman installation, and network or substituter access
//! when a shared layer store volume is cold. Run it explicitly with:
//!
//! ```sh
//! cargo test --test podman_e2e -- --ignored --nocapture
//! ```

use std::cell::RefCell;
use std::env;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

const DEPS_VOLUME: &str = "nix-moat-e2e-test-store-deps";
const CRATES_VOLUME: &str = "nix-moat-e2e-test-store-crates";
const BINARIES_VOLUME: &str = "nix-moat-e2e-test-store-binaries";
const LAYER_KEY_LABEL: &str = "nix-moat.layer-key";
const STALE_SENTINEL: &str = "e2e-stale-volume-sentinel";
const DEPS_COPY_SENTINEL: &str = "e2e-crates-copy-deps-sentinel";
const DEPS_COPY_SENTINEL_CONTENT: &str = "deps untouched\n";
const CRATES_COPY_SENTINEL: &str = "e2e-binaries-copy-crates-sentinel";
const CRATES_COPY_SENTINEL_CONTENT: &str = "crates untouched\n";
const DEPS_KEY_ATTR: &str = ".#layerKeys.x86_64-linux.deps";
const DEPS_PATHS_ATTR: &str = ".#layerPaths.x86_64-linux.deps";
const DEPS_TARGET_ATTR: &str = ".#packages.x86_64-linux.layer-deps";
const CRATES_KEY_ATTR: &str = ".#layerKeys.x86_64-linux.crates";
const CRATES_PATHS_ATTR: &str = ".#layerPaths.x86_64-linux.crates";
const CRATES_TARGET_ATTR: &str = ".#packages.x86_64-linux.layer-crates";
const BINARIES_KEY_ATTR: &str = ".#layerKeys.x86_64-linux.binaries";
const BINARIES_PATHS_ATTR: &str = ".#layerPaths.x86_64-linux.binaries";
const BINARIES_TARGET_ATTR: &str = ".#packages.x86_64-linux.layer-binaries";
const IMAGE_TAG_ATTR: &str = ".#packages.x86_64-linux.image.imageTag";
const IMAGE_PACKAGE_ATTR: &str = ".#packages.x86_64-linux.image";

static NEXT_STAGING_VOLUME: AtomicU64 = AtomicU64::new(0);
static NEXT_WARM_CONTAINER: AtomicU64 = AtomicU64::new(0);

fn check_prerequisites() {
    require_command("nix", &["--version"], "rootless Podman warm-only check");
    require_command("git", &["--version"], "rootless Podman warm-only check");
    require_command("podman", &["--version"], "rootless Podman warm-only check");

    let mut command = Command::new("podman");
    command.args(["info", "--format", "{{.Host.Security.Rootless}}"]);
    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "rootless Podman warm-only check requires a working rootless Podman installation; failed to run `podman info`: {error}"
        )
    });
    assert_success(
        &output,
        "rootless Podman warm-only check requires a working rootless Podman installation",
    );
    let rootless = output_text(&output.stdout).trim().to_owned();
    assert_eq!(
        rootless, "true",
        "rootless Podman warm-only check requires Podman in rootless mode; expected: Rootless=true; actual: Rootless={rootless:?}"
    );
}

fn require_command(name: &str, version_args: &[&str], requirement: &str) {
    let mut command = Command::new(name);
    command.args(version_args);
    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "{requirement} requires '{name}' on PATH; failed to run `{name} {}`: {error}",
            version_args.join(" ")
        )
    });
    let context = format!(
        "{requirement} requires a working '{name}'; `{name} {}`",
        version_args.join(" ")
    );
    assert_success(&output, &context);
}

struct StoreLayersLock {
    file: fs::File,
}

impl StoreLayersLock {
    fn acquire() -> Self {
        let path = store_layers_lock_path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap_or_else(|error| {
                panic!(
                    "failed to open exclusive store-layer lock '{}': {error}",
                    path.display()
                )
            });
        file.lock().unwrap_or_else(|error| {
            panic!(
                "failed to acquire exclusive store-layer lock '{}': {error}",
                path.display()
            )
        });
        Self { file }
    }
}

impl Drop for StoreLayersLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn store_layers_lock_path() -> PathBuf {
    if let Some(directory) = env::var_os("XDG_RUNTIME_DIR") {
        let directory = PathBuf::from(directory);
        if directory.is_dir() {
            return directory.join("nix-moat-e2e-store-layers.lock");
        }
    }
    let uid = fs::metadata("/proc/self").map_or(0, |metadata| metadata.uid());
    env::temp_dir().join(format!("nix-moat-e2e-store-layers-{uid}.lock"))
}

struct TestWorkspace {
    root: PathBuf,
    project: PathBuf,
    wrapper_dir: PathBuf,
    real_podman: PathBuf,
    podman_log: PathBuf,
    containers_to_remove: RefCell<Vec<String>>,
    volumes_to_remove: RefCell<Vec<String>>,
    images_to_remove: RefCell<Vec<String>>,
}

impl TestWorkspace {
    fn new() -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);
        let real_podman = find_executable_on_path("podman").unwrap_or_else(|| {
            panic!(
                "rootless Podman warm-only check requires 'podman' on PATH to create the test workspace"
            )
        });

        let base = env::temp_dir();
        for _ in 0..1_000 {
            let id = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!("nix-moat-podman-e2e-{}-{id}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => {
                    fs::set_permissions(&root, Permissions::from_mode(0o700))
                        .expect("test workspace should be chmod-able");
                    let project = root.join("project");
                    fs::create_dir(&project).expect("test project should be creatable");
                    let project =
                        fs::canonicalize(&project).expect("test project should be canonicalizable");
                    let wrapper_dir = root.join("bin");
                    let podman_log = root.join("podman.log");
                    fs::create_dir(&wrapper_dir).expect("wrapper directory should be creatable");
                    fs::write(&podman_log, "").expect("podman log should be creatable");
                    write_podman_wrapper(&wrapper_dir, &real_podman, &podman_log);
                    return Self {
                        root,
                        project,
                        wrapper_dir,
                        real_podman,
                        podman_log,
                        containers_to_remove: RefCell::new(Vec::new()),
                        volumes_to_remove: RefCell::new(Vec::new()),
                        images_to_remove: RefCell::new(Vec::new()),
                    };
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => panic!("failed to create test workspace under {base:?}: {error}"),
            }
        }
        panic!("failed to create unique test workspace under {base:?}");
    }

    fn with_podman_wrapper(&self, command: &mut Command) {
        let mut paths = vec![self.wrapper_dir.clone()];
        if let Some(path) = env::var_os("PATH") {
            paths.extend(env::split_paths(&path));
        }
        command.env(
            "PATH",
            env::join_paths(paths).expect("tool wrapper PATH should be joinable"),
        );
    }

    fn podman_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("podman");
        command.args(args);
        self.with_podman_wrapper(&mut command);
        command
    }

    fn podman(&self, args: &[&str]) -> Output {
        self.podman_command(args)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("failed to run `podman {}`: {error}", args.join(" ")))
    }

    fn podman_ok(&self, args: &[&str], context: &str) -> Output {
        let output = self.podman(args);
        assert_success(&output, &format!("{context}; `podman {}`", args.join(" ")));
        output
    }

    fn reset_podman_log(&self) {
        fs::write(&self.podman_log, "").unwrap_or_else(|error| {
            panic!("failed to reset podman log {:?}: {error}", self.podman_log)
        });
    }

    fn podman_log(&self) -> String {
        fs::read_to_string(&self.podman_log).unwrap_or_else(|error| {
            panic!("failed to read podman log {:?}: {error}", self.podman_log)
        })
    }

    fn track_temp_container(&self, name: &str) {
        self.containers_to_remove.borrow_mut().push(name.to_owned());
    }

    fn untrack_temp_container(&self, name: &str) {
        self.containers_to_remove
            .borrow_mut()
            .retain(|tracked| tracked != name);
    }

    fn track_temp_volume(&self, name: &str) {
        self.volumes_to_remove.borrow_mut().push(name.to_owned());
    }

    fn track_image_for_cleanup(&self, image_ref: &str) {
        self.images_to_remove
            .borrow_mut()
            .push(image_ref.to_owned());
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        for container in self.containers_to_remove.borrow().iter() {
            let _ = Command::new(&self.real_podman)
                .args(["rm", "--force", container])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        for volume in self.volumes_to_remove.borrow().iter() {
            let _ = Command::new(&self.real_podman)
                .args(["volume", "rm", "--force", volume])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        for image_ref in self.images_to_remove.borrow().iter() {
            let local_ref = format!("localhost/{image_ref}");
            for reference in [image_ref, &local_ref] {
                let _ = Command::new(&self.real_podman)
                    .args(["rmi", "--force", reference])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_podman_wrapper(wrapper_dir: &Path, real_podman: &Path, log: &Path) {
    let wrapper = wrapper_dir.join("podman");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\nexec {real_podman} \"$@\"\n",
        log = shell_quote(path_text(log)),
        real_podman = shell_quote(path_text(real_podman)),
    );
    fs::write(&wrapper, script)
        .unwrap_or_else(|error| panic!("failed to write `podman` wrapper {wrapper:?}: {error}"));
    fs::set_permissions(&wrapper, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to chmod `podman` wrapper {wrapper:?}: {error}"));
}

fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).find_map(|directory| {
        let candidate = directory.join(name);
        let metadata = fs::metadata(&candidate).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

struct EvaluatedLayer {
    key: String,
    paths: Vec<String>,
    target: String,
}

struct Fixture {
    deps_key: String,
    deps_paths: Vec<String>,
    deps_target: String,
    crates_key: String,
    crates_paths: Vec<String>,
    crates_target: String,
    binaries_key: String,
    binaries_paths: Vec<String>,
    binaries_target: String,
    image_ref: String,
}

impl Fixture {
    fn evaluate(project: &Path) -> Self {
        let deps = evaluate_layer(
            project,
            "deps",
            DEPS_KEY_ATTR,
            DEPS_PATHS_ATTR,
            DEPS_TARGET_ATTR,
        );
        let crates = evaluate_layer(
            project,
            "crates",
            CRATES_KEY_ATTR,
            CRATES_PATHS_ATTR,
            CRATES_TARGET_ATTR,
        );
        let binaries = evaluate_layer(
            project,
            "binaries",
            BINARIES_KEY_ATTR,
            BINARIES_PATHS_ATTR,
            BINARIES_TARGET_ATTR,
        );
        let image_tag = nix_eval_raw(
            project,
            IMAGE_TAG_ATTR,
            "fixture pinned moat image tag should be evaluable",
        );
        assert!(
            !image_tag.is_empty(),
            "fixture pinned moat image tag must be non-empty; actual: {image_tag:?}"
        );

        Self {
            deps_key: deps.key,
            deps_paths: deps.paths,
            deps_target: deps.target,
            crates_key: crates.key,
            crates_paths: crates.paths,
            crates_target: crates.target,
            binaries_key: binaries.key,
            binaries_paths: binaries.paths,
            binaries_target: binaries.target,
            image_ref: format!("nix-moat:{image_tag}"),
        }
    }
}

fn evaluate_layer(
    project: &Path,
    layer_name: &str,
    key_attr: &str,
    paths_attr: &str,
    target_attr: &str,
) -> EvaluatedLayer {
    let key = nix_eval_raw(
        project,
        key_attr,
        &format!(
            "fixture {layer_name} layer key should be evaluable; the warm-only check requires Nix with flakes enabled"
        ),
    );
    let target = nix_eval_raw(
        project,
        target_attr,
        &format!("fixture canonical {layer_name} layer target should be evaluable"),
    );
    let paths = nix_eval_json_paths(
        project,
        paths_attr,
        &format!("fixture {layer_name} layer store paths should be evaluable"),
    );
    assert!(
        !key.is_empty(),
        "fixture {layer_name} layer key must be non-empty; actual: {key:?}"
    );
    assert!(
        target.starts_with("/nix/store/"),
        "fixture {layer_name} layer target must be a Nix store path; actual: {target:?}"
    );
    assert!(
        !paths.is_empty(),
        "fixture {layer_name} layer store paths must be non-empty"
    );
    EvaluatedLayer { key, paths, target }
}

fn nix_eval_raw(project: &Path, attribute: &str, context: &str) -> String {
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--raw", attribute]);
    let output = run_ok(&mut command, context);
    output_text(&output.stdout).trim().to_owned()
}

fn nix_eval_json_paths(project: &Path, attribute: &str, context: &str) -> Vec<String> {
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .args(["eval", "--json", attribute]);
    let output = run_ok(&mut command, context);
    let text = output_text(&output.stdout);
    let paths: Vec<String> = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{context}; invalid JSON {text:?}: {error}"));
    for path in &paths {
        assert!(
            path.starts_with("/nix/store/"),
            "{context}; expected Nix store path; actual: {path:?}"
        );
    }
    paths
}

fn materialize_fixture(project: &Path) {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = repository.join("tests/e2e/fixture/flake.nix");
    fs::copy(&fixture, project.join("flake.nix"))
        .unwrap_or_else(|error| panic!("failed to copy fixture flake {fixture:?}: {error}"));
    fs::write(project.join(".gitignore"), ".nix-moat/\n")
        .expect("fixture .gitignore should be writable");

    let nix_moat_dir = project.join("nix-moat");
    fs::create_dir(&nix_moat_dir).expect("fixture nix-moat directory should be creatable");
    for entry in [
        "Cargo.toml",
        "Cargo.lock",
        "flake.nix",
        "flake.lock",
        "lib",
        "src",
        "tests",
    ] {
        copy_recursive(&repository.join(entry), &nix_moat_dir.join(entry));
    }

    run_git(project, &["init", "-q"], "git init should succeed");
    run_git(
        project,
        &["config", "user.email", "e2e@example.invalid"],
        "git config user.email should succeed",
    );
    run_git(
        project,
        &["config", "user.name", "nix-moat e2e"],
        "git config user.name should succeed",
    );
    run_git(
        project,
        &["add", "-A"],
        "git add for fixture files should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "fixture"],
        "initial fixture commit should succeed",
    );

    let mut lock_command = Command::new("nix");
    lock_command.current_dir(project).args(["flake", "lock"]);
    run_ok(
        &mut lock_command,
        "fixture flake.lock should be generated from the local nix-moat input; generating a cold lock requires network access or configured substituters",
    );
    run_git(
        project,
        &["add", "flake.lock"],
        "git add for fixture flake.lock should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "lock"],
        "fixture lock commit should succeed",
    );
}

fn copy_recursive(source: &Path, destination: &Path) {
    let metadata = fs::metadata(source)
        .unwrap_or_else(|error| panic!("failed to inspect fixture source {source:?}: {error}"));
    if metadata.is_dir() {
        fs::create_dir_all(destination).unwrap_or_else(|error| {
            panic!("failed to create fixture directory {destination:?}: {error}")
        });
        let entries = fs::read_dir(source)
            .unwrap_or_else(|error| panic!("failed to read fixture directory {source:?}: {error}"));
        for entry in entries {
            let entry =
                entry.unwrap_or_else(|error| panic!("failed to read entry in {source:?}: {error}"));
            copy_recursive(&entry.path(), &destination.join(entry.file_name()));
        }
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).unwrap_or_else(|error| {
                panic!("failed to create fixture parent directory {parent:?}: {error}")
            });
        }
        fs::copy(source, destination).unwrap_or_else(|error| {
            panic!("failed to copy fixture file {source:?} to {destination:?}: {error}")
        });
    }
}

fn run_git(project: &Path, args: &[&str], context: &str) -> Output {
    let mut command = Command::new("git");
    command.current_dir(project).args(args);
    run_ok(&mut command, context)
}

fn run_ok(command: &mut Command, context: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    assert_success(&output, context);
    output
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
}

fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn path_text(path: &Path) -> &str {
    path.to_str()
        .unwrap_or_else(|| panic!("expected UTF-8 test path; actual: {path:?}"))
}

struct VolumeInfo {
    label: Option<String>,
    created_at: String,
    mountpoint: PathBuf,
}

fn inspect_volume(workspace: &TestWorkspace, name: &str) -> Option<VolumeInfo> {
    let exists = workspace.podman(&["volume", "exists", name]);
    match exists.status.code() {
        Some(0) => {}
        Some(1) => return None,
        _ => panic!(
            "cannot check whether Podman volume '{name}' exists; expected exit status 0 or 1; actual: status {:?}, stdout: {:?}, stderr: {:?}",
            exists.status,
            output_text(&exists.stdout),
            output_text(&exists.stderr)
        ),
    }

    let output = workspace.podman_ok(
        &["volume", "inspect", name],
        "Podman volume should be inspectable",
    );
    let text = output_text(&output.stdout);
    let value: Value = serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!("cannot parse `podman volume inspect {name}` JSON {text:?}: {error}")
    });
    let object = value
        .as_array()
        .and_then(|volumes| volumes.first())
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("unexpected `podman volume inspect {name}` JSON: {text:?}"));
    let label = object
        .get("Labels")
        .and_then(Value::as_object)
        .and_then(|labels| labels.get(LAYER_KEY_LABEL))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let created_at = object
        .get("CreatedAt")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("volume '{name}' inspect output lacks CreatedAt: {text:?}"))
        .to_owned();
    let mountpoint = object
        .get("Mountpoint")
        .and_then(Value::as_str)
        .map_or_else(
            || panic!("volume '{name}' inspect output lacks Mountpoint: {text:?}"),
            PathBuf::from,
        );
    Some(VolumeInfo {
        label,
        created_at,
        mountpoint,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootstrapOutcome {
    Reused,
    Rebuilt,
}

#[derive(Debug, PartialEq, Eq)]
struct StoreLayersBootstrap {
    deps: BootstrapOutcome,
    crates: BootstrapOutcome,
    binaries: BootstrapOutcome,
}

fn bootstrap_store_layers(workspace: &TestWorkspace, fixture: &Fixture) -> StoreLayersBootstrap {
    let deps = bootstrap_deps_layer(workspace, fixture);
    let crates = bootstrap_crates_layer(workspace, fixture, deps);
    let binaries = bootstrap_binaries_layer(workspace, fixture, crates);
    StoreLayersBootstrap {
        deps,
        crates,
        binaries,
    }
}

fn bootstrap_deps_layer(workspace: &TestWorkspace, fixture: &Fixture) -> BootstrapOutcome {
    let state = inspect_volume(workspace, DEPS_VOLUME);
    if state.as_ref().and_then(|volume| volume.label.as_deref()) == Some(fixture.deps_key.as_str())
    {
        return BootstrapOutcome::Reused;
    }

    let image_ref = ensure_pinned_image(workspace, fixture);
    let sequence = NEXT_STAGING_VOLUME.fetch_add(1, Ordering::Relaxed);
    let staging = format!("{DEPS_VOLUME}-staging-{}-{sequence}", std::process::id());
    workspace.track_temp_volume(&staging);

    let label = format!("{LAYER_KEY_LABEL}={}", fixture.deps_key);
    workspace.podman_ok(
        &["volume", "create", "--label", &label, &staging],
        "staging deps layer volume should be creatable",
    );
    warm_layer(
        workspace,
        &image_ref,
        &staging,
        &workspace.project,
        "deps",
        "shared deps layer",
        DEPS_TARGET_ATTR,
    );

    if state.is_some() {
        workspace.podman_ok(
            &["volume", "rm", DEPS_VOLUME],
            "stale deps layer volume should be removed",
        );
    }
    workspace.podman_ok(
        &["volume", "rename", &staging, DEPS_VOLUME],
        "warmed deps layer volume should replace the base volume name",
    );
    BootstrapOutcome::Rebuilt
}

fn bootstrap_crates_layer(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    deps_outcome: BootstrapOutcome,
) -> BootstrapOutcome {
    let state = inspect_volume(workspace, CRATES_VOLUME);
    let matches = state.as_ref().and_then(|volume| volume.label.as_deref())
        == Some(fixture.crates_key.as_str());
    if deps_outcome == BootstrapOutcome::Reused && matches {
        return BootstrapOutcome::Reused;
    }

    let image_ref = ensure_pinned_image(workspace, fixture);
    let sequence = NEXT_STAGING_VOLUME.fetch_add(1, Ordering::Relaxed);
    let staging = format!("{CRATES_VOLUME}-staging-{}-{sequence}", std::process::id());
    workspace.track_temp_volume(&staging);

    let label = format!("{LAYER_KEY_LABEL}={}", fixture.crates_key);
    workspace.podman_ok(
        &["volume", "create", "--label", &label, &staging],
        "staging crates layer volume should be creatable",
    );
    copy_volume(workspace, DEPS_VOLUME, &staging);
    warm_layer(
        workspace,
        &image_ref,
        &staging,
        &workspace.project,
        "crates",
        "cargo crate layer",
        CRATES_TARGET_ATTR,
    );
    verify_volume_store_paths(
        workspace,
        &image_ref,
        &staging,
        &fixture.crates_paths,
        &fixture.crates_target,
        "warmed crates layer volume should contain crate store paths consistent with its Nix validity database",
    );

    if state.is_some() {
        workspace.podman_ok(
            &["volume", "rm", CRATES_VOLUME],
            "stale crates layer volume should be removed",
        );
    }
    workspace.podman_ok(
        &["volume", "rename", &staging, CRATES_VOLUME],
        "warmed crates layer volume should replace the base volume name",
    );
    BootstrapOutcome::Rebuilt
}

fn bootstrap_binaries_layer(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    crates_outcome: BootstrapOutcome,
) -> BootstrapOutcome {
    let state = inspect_volume(workspace, BINARIES_VOLUME);
    let matches = state.as_ref().and_then(|volume| volume.label.as_deref())
        == Some(fixture.binaries_key.as_str());
    if crates_outcome == BootstrapOutcome::Reused && matches {
        return BootstrapOutcome::Reused;
    }

    let image_ref = ensure_pinned_image(workspace, fixture);
    let sequence = NEXT_STAGING_VOLUME.fetch_add(1, Ordering::Relaxed);
    let staging = format!(
        "{BINARIES_VOLUME}-staging-{}-{sequence}",
        std::process::id()
    );
    workspace.track_temp_volume(&staging);

    let label = format!("{LAYER_KEY_LABEL}={}", fixture.binaries_key);
    workspace.podman_ok(
        &["volume", "create", "--label", &label, &staging],
        "staging binaries layer volume should be creatable",
    );
    copy_volume(workspace, CRATES_VOLUME, &staging);
    warm_layer(
        workspace,
        &image_ref,
        &staging,
        &workspace.project,
        "binaries",
        "project binaries layer",
        BINARIES_TARGET_ATTR,
    );
    verify_volume_store_paths(
        workspace,
        &image_ref,
        &staging,
        &fixture.binaries_paths,
        &fixture.binaries_target,
        "warmed binaries layer volume should contain project binary store paths consistent with its Nix validity database",
    );

    if state.is_some() {
        workspace.podman_ok(
            &["volume", "rm", BINARIES_VOLUME],
            "stale binaries layer volume should be removed",
        );
    }
    workspace.podman_ok(
        &["volume", "rename", &staging, BINARIES_VOLUME],
        "warmed binaries layer volume should replace the base volume name",
    );
    BootstrapOutcome::Rebuilt
}

fn ensure_pinned_image(workspace: &TestWorkspace, fixture: &Fixture) -> String {
    if podman_image_loaded(workspace, &fixture.image_ref) {
        return loaded_image_reference(workspace, &fixture.image_ref);
    }

    let mut build = Command::new("nix");
    build.current_dir(&workspace.project).args([
        "build",
        "--no-link",
        "--print-out-paths",
        "--no-write-lock-file",
        IMAGE_PACKAGE_ATTR,
    ]);
    let output = run_ok(
        &mut build,
        "pinned fixture moat image should build; a cold build requires network access or configured substituters",
    );
    let image_path = output_text(&output.stdout).trim().to_owned();
    assert!(
        !image_path.is_empty() && Path::new(&image_path).is_file(),
        "built pinned fixture moat image should be a file; actual: {image_path:?}"
    );

    workspace.track_image_for_cleanup(&fixture.image_ref);
    workspace.podman_ok(
        &["load", "-i", &image_path],
        "pinned fixture moat image should load into Podman",
    );
    assert!(
        podman_image_loaded(workspace, &fixture.image_ref),
        "pinned fixture moat image {:?} should be loaded after `podman load -i {image_path}`",
        fixture.image_ref
    );
    loaded_image_reference(workspace, &fixture.image_ref)
}

fn podman_image_exists(workspace: &TestWorkspace, reference: &str) -> bool {
    workspace
        .podman(&["image", "exists", reference])
        .status
        .success()
}

fn podman_image_loaded(workspace: &TestWorkspace, canonical_ref: &str) -> bool {
    podman_image_exists(workspace, canonical_ref)
        || podman_image_exists(workspace, &format!("localhost/{canonical_ref}"))
}

fn loaded_image_reference(workspace: &TestWorkspace, canonical_ref: &str) -> String {
    if podman_image_exists(workspace, canonical_ref) {
        canonical_ref.to_owned()
    } else {
        let local_ref = format!("localhost/{canonical_ref}");
        assert!(
            podman_image_exists(workspace, &local_ref),
            "pinned fixture moat image {canonical_ref:?} should be loaded in Podman before warming"
        );
        local_ref
    }
}

fn warm_layer(
    workspace: &TestWorkspace,
    image_ref: &str,
    volume: &str,
    project: &Path,
    layer_name: &str,
    layer_description: &str,
    target_attr: &str,
) {
    let sequence = NEXT_WARM_CONTAINER.fetch_add(1, Ordering::Relaxed);
    let container = format!(
        "nix-moat-e2e-warm-{layer_name}-{}-{sequence}",
        std::process::id()
    );
    workspace.track_temp_container(&container);

    let project_text = path_text(project);
    let volume_mount = format!("{volume}:/nix");
    let project_mount = format!("{project_text}:{project_text}:rw");
    let script = format!(
        "set -eu\nnix flake archive --json . >/dev/null\nnix build --no-link --no-write-lock-file {target_attr}"
    );
    let mut command = workspace.podman_command(&[
        "run",
        "--name",
        &container,
        "--volume",
        &volume_mount,
        "--volume",
        &project_mount,
        "--workdir",
        project_text,
        image_ref,
        "sh",
        "-c",
        &script,
    ]);
    command.stdin(Stdio::null());
    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "failed to start warming container '{container}' from pinned moat image '{image_ref}': {error}"
        )
    });

    let remove_output = workspace.podman(&["rm", "--force", &container]);
    let remove_succeeded = remove_output.status.success();
    if remove_succeeded {
        workspace.untrack_temp_container(&container);
    }

    assert!(
        output.status.success(),
        "cannot warm {layer_description} in Podman volume '{volume}' from pinned moat image '{image_ref}': archiving fixture flake inputs and running `nix build {target_attr}` failed; warming a cold layer requires network access or configured substituters; status: {:?}; stdout: {:?}; stderr: {:?}; podman rm status: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr),
        remove_output.status
    );
    assert!(
        remove_succeeded,
        "temporary warming container '{container}' should be removable after warming {layer_description}; status: {:?}, stderr: {:?}",
        remove_output.status,
        output_text(&remove_output.stderr)
    );
}

fn read_pipe(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    bytes
}

fn copy_volume(workspace: &TestWorkspace, source: &str, destination: &str) {
    let mut export = workspace
        .podman_command(&["volume", "export", source])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            panic!(
                "failed to start `podman volume export {source}` for copying to '{destination}': {error}"
            )
        });
    let mut import = workspace
        .podman_command(&["volume", "import", destination, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            let _ = export.kill();
            let _ = export.wait();
            panic!(
                "failed to start `podman volume import {destination} -` from '{source}': {error}"
            )
        });

    let export_stderr = export
        .stderr
        .take()
        .expect("volume export stderr should be piped");
    let import_stderr = import
        .stderr
        .take()
        .expect("volume import stderr should be piped");
    let export_stderr_reader = std::thread::spawn(move || read_pipe(export_stderr));
    let import_stderr_reader = std::thread::spawn(move || read_pipe(import_stderr));

    let mut export_stdout = export
        .stdout
        .take()
        .expect("volume export stdout should be piped");
    let mut import_stdin = import
        .stdin
        .take()
        .expect("volume import stdin should be piped");
    let copy_result = std::io::copy(&mut export_stdout, &mut import_stdin);
    drop(import_stdin);
    drop(export_stdout);

    let export_status = export.wait().unwrap_or_else(|error| {
        panic!("failed to wait for `podman volume export {source}`: {error}")
    });
    let import_status = import.wait().unwrap_or_else(|error| {
        panic!("failed to wait for `podman volume import {destination} -`: {error}")
    });
    let export_stderr = export_stderr_reader
        .join()
        .unwrap_or_else(|_| b"failed to read stderr".to_vec());
    let import_stderr = import_stderr_reader
        .join()
        .unwrap_or_else(|_| b"failed to read stderr".to_vec());

    assert!(
        copy_result.is_ok() && export_status.success() && import_status.success(),
        "cannot copy Podman volume '{source}' to '{destination}' using volume export/import; copy error: {:?}, export status: {:?}, export stderr: {:?}, import status: {:?}, import stderr: {:?}",
        copy_result.err(),
        export_status,
        output_text(&export_stderr),
        import_status,
        output_text(&import_stderr)
    );
}

fn verify_volume_store_paths(
    workspace: &TestWorkspace,
    image_ref: &str,
    volume: &str,
    paths: &[String],
    target: &str,
    context: &str,
) {
    let volume_mount = format!("{volume}:/nix");
    let mut args = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "--volume".to_owned(),
        volume_mount,
        image_ref.to_owned(),
        "nix".to_owned(),
        "store".to_owned(),
        "verify".to_owned(),
        "--no-trust".to_owned(),
    ];
    args.extend(paths.iter().cloned());
    args.push(target.to_owned());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = workspace.podman(&arg_refs);
    assert_success(&output, &format!("{context}; `podman {}`", args.join(" ")));
}

fn assert_volume_store_paths(
    volume: &VolumeInfo,
    volume_name: &str,
    description: &str,
    paths: &[String],
    target: &str,
) {
    for store_path in paths
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(target))
    {
        let relative = store_path.strip_prefix("/nix/").unwrap_or_else(|| {
            panic!("expected warmed {description} store path under /nix; actual: {store_path:?}")
        });
        let host_path = volume.mountpoint.join(relative);
        assert!(
            host_path.exists(),
            "{description} in layer volume '{volume_name}' should contain store path '{store_path}' at '{}'; actual: missing; expected paths: {paths:?}, target: {target:?}",
            host_path.display()
        );
    }
}

fn assert_layer_volume_contents(
    workspace: &TestWorkspace,
    volume_name: &str,
    layer_name: &str,
    expected_key: &str,
    expected_paths: &[String],
    target: &str,
) -> VolumeInfo {
    let volume = inspect_volume(workspace, volume_name).unwrap_or_else(|| {
        panic!("{layer_name} layer volume '{volume_name}' should exist after bootstrap")
    });
    assert_eq!(
        volume.label.as_deref(),
        Some(expected_key),
        "{layer_name} layer volume '{volume_name}' should carry the evaluated {layer_name} key label '{LAYER_KEY_LABEL}'; actual label: {:?}",
        volume.label
    );
    assert_volume_store_paths(
        &volume,
        volume_name,
        &format!("{layer_name} layer"),
        expected_paths,
        target,
    );

    let validity_db = volume.mountpoint.join("var/nix/db/db.sqlite");
    assert!(
        validity_db.is_file(),
        "{layer_name} layer volume '{volume_name}' should include the Nix store validity database at '{}'; actual: missing",
        validity_db.display()
    );
    volume
}

fn assert_deps_volume_contents(workspace: &TestWorkspace, fixture: &Fixture) -> VolumeInfo {
    assert_layer_volume_contents(
        workspace,
        DEPS_VOLUME,
        "deps",
        &fixture.deps_key,
        &fixture.deps_paths,
        &fixture.deps_target,
    )
}

fn assert_crates_volume_contents(workspace: &TestWorkspace, fixture: &Fixture) -> VolumeInfo {
    let volume = assert_layer_volume_contents(
        workspace,
        CRATES_VOLUME,
        "crates",
        &fixture.crates_key,
        &fixture.crates_paths,
        &fixture.crates_target,
    );
    assert_volume_store_paths(
        &volume,
        CRATES_VOLUME,
        "copied deps layer",
        &fixture.deps_paths,
        &fixture.deps_target,
    );
    volume
}

fn assert_binaries_volume_contents(workspace: &TestWorkspace, fixture: &Fixture) -> VolumeInfo {
    let volume = assert_layer_volume_contents(
        workspace,
        BINARIES_VOLUME,
        "binaries",
        &fixture.binaries_key,
        &fixture.binaries_paths,
        &fixture.binaries_target,
    );
    assert_volume_store_paths(
        &volume,
        BINARIES_VOLUME,
        "copied crates layer",
        &fixture.crates_paths,
        &fixture.crates_target,
    );
    assert_volume_store_paths(
        &volume,
        BINARIES_VOLUME,
        "copied deps layer",
        &fixture.deps_paths,
        &fixture.deps_target,
    );
    volume
}

#[derive(Debug, PartialEq, Eq)]
struct FileState {
    path: PathBuf,
    len: u64,
    modified: std::time::SystemTime,
}

#[derive(Debug, PartialEq, Eq)]
struct VolumeMutationSnapshot {
    store_modified: std::time::SystemTime,
    db_files: Vec<FileState>,
}

fn snapshot_volume_for_mutation(volume: &VolumeInfo) -> VolumeMutationSnapshot {
    let store_modified = fs::metadata(volume.mountpoint.join("store"))
        .unwrap_or_else(|error| {
            panic!(
                "failed to inspect store in volume '{:?}': {error}",
                volume.mountpoint
            )
        })
        .modified()
        .unwrap_or_else(|error| panic!("failed to read store modification time: {error}"));
    let db_dir = volume.mountpoint.join("var/nix/db");
    let mut db_files: Vec<FileState> = fs::read_dir(&db_dir)
        .unwrap_or_else(|error| {
            panic!(
                "failed to read Nix database directory '{}': {error}",
                db_dir.display()
            )
        })
        .map(|entry| {
            entry.unwrap_or_else(|error| panic!("failed to read Nix database entry: {error}"))
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .map(|path| {
            let metadata = fs::metadata(&path)
                .unwrap_or_else(|error| panic!("failed to inspect '{}': {error}", path.display()));
            let modified = metadata.modified().unwrap_or_else(|error| {
                panic!(
                    "failed to read modification time of '{}': {error}",
                    path.display()
                )
            });
            FileState {
                len: metadata.len(),
                path,
                modified,
            }
        })
        .collect();
    db_files.sort_by(|left, right| left.path.cmp(&right.path));
    VolumeMutationSnapshot {
        store_modified,
        db_files,
    }
}

fn assert_reuse_without_layer_work(workspace: &TestWorkspace, context: &str) {
    let log = workspace.podman_log();
    for line in log.lines() {
        let read_only_query =
            line.starts_with("volume exists ") || line.starts_with("volume inspect ");
        assert!(
            read_only_query,
            "{context}; expected only read-only volume queries, unexpected podman invocation: {line:?}; podman log: {log:?}"
        );
    }
}

fn mark_stale_volume(volume: &VolumeInfo, layer_name: &str) {
    let sentinel = volume.mountpoint.join(STALE_SENTINEL);
    fs::write(&sentinel, "stale\n").unwrap_or_else(|error| {
        panic!("failed to mark stale {layer_name} volume at {sentinel:?}: {error}")
    });
}

fn assert_stale_volume_replaced(old: &VolumeInfo, new: &VolumeInfo, layer_name: &str) {
    assert_ne!(
        new.created_at, old.created_at,
        "missing, stale, or cascaded {layer_name} volume should be removed and recreated in place; old CreatedAt: {}, new CreatedAt: {}",
        old.created_at, new.created_at
    );
    let sentinel = new.mountpoint.join(STALE_SENTINEL);
    assert!(
        !sentinel.exists(),
        "recreated {layer_name} volume should not retain contents of the stale or cascaded volume; unexpected sentinel: {}",
        sentinel.display()
    );
}

fn bootstrap_and_check_deps_layer(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    initial: Option<&VolumeInfo>,
    initial_matches: bool,
) -> (BootstrapOutcome, VolumeInfo) {
    workspace.reset_podman_log();
    let outcome = bootstrap_deps_layer(workspace, fixture);
    if initial_matches {
        assert_eq!(
            outcome,
            BootstrapOutcome::Reused,
            "pre-existing deps volume with matching key '{LAYER_KEY_LABEL}' should be reused"
        );
        assert_reuse_without_layer_work(
            workspace,
            "bootstrapping with a matching deps key must not recreate or rewarm the deps volume",
        );
    } else {
        assert_eq!(
            outcome,
            BootstrapOutcome::Rebuilt,
            "missing or stale deps volume should be created and warmed from the pinned moat image"
        );
    }

    let volume = assert_deps_volume_contents(workspace, fixture);
    if !initial_matches && let Some(old) = initial {
        assert_stale_volume_replaced(old, &volume, "deps");
    }
    (outcome, volume)
}

fn bootstrap_and_check_crates_layer(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    deps_outcome: BootstrapOutcome,
    initial: Option<&VolumeInfo>,
    expect_rebuild: bool,
) -> (BootstrapOutcome, VolumeInfo) {
    workspace.reset_podman_log();
    let outcome = bootstrap_crates_layer(workspace, fixture, deps_outcome);
    if expect_rebuild {
        assert_eq!(
            outcome,
            BootstrapOutcome::Rebuilt,
            "missing, stale, or cascaded crates volume should be created from a copy of the deps volume and warmed from the pinned moat image"
        );
    } else {
        assert_eq!(
            outcome,
            BootstrapOutcome::Reused,
            "re-running with matching deps and crates keys should reuse the crates volume"
        );
        assert_reuse_without_layer_work(
            workspace,
            "re-running with matching deps and crates keys must reuse the crates volume without copying or warming it again",
        );
    }

    let volume = assert_crates_volume_contents(workspace, fixture);
    if expect_rebuild {
        if let Some(old) = initial {
            assert_stale_volume_replaced(old, &volume, "crates");
        }
    } else if let Some(old) = initial {
        assert_eq!(
            volume.created_at, old.created_at,
            "reusing the crates volume must not recreate it; old CreatedAt: {}, new CreatedAt: {}",
            old.created_at, volume.created_at
        );
    }
    (outcome, volume)
}

fn bootstrap_and_check_binaries_layer(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    crates_outcome: BootstrapOutcome,
    initial: Option<&VolumeInfo>,
    expect_rebuild: bool,
) -> VolumeInfo {
    workspace.reset_podman_log();
    let outcome = bootstrap_binaries_layer(workspace, fixture, crates_outcome);
    if expect_rebuild {
        assert_eq!(
            outcome,
            BootstrapOutcome::Rebuilt,
            "missing, stale, or cascaded binaries volume should be created from a copy of the crates volume and warmed from the pinned moat image"
        );
    } else {
        assert_eq!(
            outcome,
            BootstrapOutcome::Reused,
            "re-running with matching deps, crates, and binaries keys should reuse the binaries volume"
        );
        assert_reuse_without_layer_work(
            workspace,
            "re-running with matching deps, crates, and binaries keys must reuse the binaries volume without copying or warming it again",
        );
    }

    let volume = assert_binaries_volume_contents(workspace, fixture);
    if expect_rebuild {
        if let Some(old) = initial {
            assert_stale_volume_replaced(old, &volume, "binaries");
        }
    } else if let Some(old) = initial {
        assert_eq!(
            volume.created_at, old.created_at,
            "reusing the binaries volume must not recreate it; old CreatedAt: {}, new CreatedAt: {}",
            old.created_at, volume.created_at
        );
    }
    volume
}

fn mark_deps_for_crates_copy(deps_volume: &VolumeInfo) -> PathBuf {
    let marker = deps_volume.mountpoint.join(DEPS_COPY_SENTINEL);
    fs::write(&marker, DEPS_COPY_SENTINEL_CONTENT).unwrap_or_else(|error| {
        panic!("failed to mark deps volume before crates rebuild at {marker:?}: {error}")
    });
    marker
}

fn assert_crates_rebuild_preserved_deps(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    deps_before: &VolumeInfo,
    deps_snapshot_before: &VolumeMutationSnapshot,
    crates_after: &VolumeInfo,
    deps_marker: Option<&Path>,
) {
    let deps_after = assert_deps_volume_contents(workspace, fixture);
    assert_eq!(
        deps_after.created_at, deps_before.created_at,
        "rebuilding crates must not recreate or replace the deps volume; deps CreatedAt before: {}, after: {}",
        deps_before.created_at, deps_after.created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&deps_after),
        *deps_snapshot_before,
        "rebuilding crates must not mutate the deps volume store or validity database"
    );
    if let Some(marker) = deps_marker {
        let contents = fs::read_to_string(marker).unwrap_or_else(|error| {
            panic!("failed to read deps marker '{}': {error}", marker.display())
        });
        assert_eq!(
            contents,
            DEPS_COPY_SENTINEL_CONTENT,
            "rebuilding crates must not remove or change files in the deps volume; marker '{}'",
            marker.display()
        );
        let copied_marker = crates_after.mountpoint.join(DEPS_COPY_SENTINEL);
        let copied_contents = fs::read_to_string(&copied_marker).unwrap_or_else(|error| {
            panic!(
                "crates volume should be copied from the deps volume and contain marker '{}': {error}",
                copied_marker.display()
            )
        });
        assert_eq!(
            copied_contents,
            DEPS_COPY_SENTINEL_CONTENT,
            "crates volume should copy the deps volume contents; marker '{}'",
            copied_marker.display()
        );
        fs::remove_file(marker).unwrap_or_else(|error| {
            panic!(
                "failed to remove deps marker '{}': {error}",
                marker.display()
            )
        });
        fs::remove_file(&copied_marker).unwrap_or_else(|error| {
            panic!(
                "failed to remove copied marker '{}': {error}",
                copied_marker.display()
            )
        });
    }
}

fn mark_crates_for_binaries_copy(crates_volume: &VolumeInfo) -> PathBuf {
    let marker = crates_volume.mountpoint.join(CRATES_COPY_SENTINEL);
    fs::write(&marker, CRATES_COPY_SENTINEL_CONTENT).unwrap_or_else(|error| {
        panic!("failed to mark crates volume before binaries rebuild at {marker:?}: {error}")
    });
    marker
}

struct VolumeBaseline<'a> {
    volume: &'a VolumeInfo,
    snapshot: VolumeMutationSnapshot,
}

fn assert_binaries_rebuild_preserved_earlier_layers(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    deps_before: &VolumeBaseline<'_>,
    crates_before: &VolumeBaseline<'_>,
    binaries_after: &VolumeInfo,
    crates_marker: Option<&Path>,
) {
    let deps_after = assert_deps_volume_contents(workspace, fixture);
    assert_eq!(
        deps_after.created_at, deps_before.volume.created_at,
        "rebuilding binaries must not recreate or replace the deps volume; deps CreatedAt before: {}, after: {}",
        deps_before.volume.created_at, deps_after.created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&deps_after),
        deps_before.snapshot,
        "rebuilding binaries must not mutate the deps volume store or validity database"
    );
    let crates_after = assert_crates_volume_contents(workspace, fixture);
    assert_eq!(
        crates_after.created_at, crates_before.volume.created_at,
        "rebuilding binaries must not recreate or replace the crates volume; crates CreatedAt before: {}, after: {}",
        crates_before.volume.created_at, crates_after.created_at
    );
    assert_eq!(
        snapshot_volume_for_mutation(&crates_after),
        crates_before.snapshot,
        "rebuilding binaries must not mutate the crates volume store or validity database"
    );
    if let Some(marker) = crates_marker {
        let contents = fs::read_to_string(marker).unwrap_or_else(|error| {
            panic!(
                "failed to read crates marker '{}': {error}",
                marker.display()
            )
        });
        assert_eq!(
            contents,
            CRATES_COPY_SENTINEL_CONTENT,
            "rebuilding binaries must not remove or change files in the crates volume; marker '{}'",
            marker.display()
        );
        let copied_marker = binaries_after.mountpoint.join(CRATES_COPY_SENTINEL);
        let copied_contents = fs::read_to_string(&copied_marker).unwrap_or_else(|error| {
            panic!(
                "binaries volume should be copied from the crates volume and contain marker '{}': {error}",
                copied_marker.display()
            )
        });
        assert_eq!(
            copied_contents,
            CRATES_COPY_SENTINEL_CONTENT,
            "binaries volume should copy the crates volume contents; marker '{}'",
            copied_marker.display()
        );
        fs::remove_file(marker).unwrap_or_else(|error| {
            panic!(
                "failed to remove crates marker '{}': {error}",
                marker.display()
            )
        });
        fs::remove_file(&copied_marker).unwrap_or_else(|error| {
            panic!(
                "failed to remove copied marker '{}': {error}",
                copied_marker.display()
            )
        });
    }
}

fn assert_store_layers_reused_after_warm(
    workspace: &TestWorkspace,
    fixture: &Fixture,
    first_deps_volume: &VolumeInfo,
    first_crates_volume: &VolumeInfo,
    first_binaries_volume: &VolumeInfo,
) {
    workspace.reset_podman_log();
    let second = bootstrap_store_layers(workspace, fixture);
    assert_eq!(
        second,
        StoreLayersBootstrap {
            deps: BootstrapOutcome::Reused,
            crates: BootstrapOutcome::Reused,
            binaries: BootstrapOutcome::Reused,
        },
        "subsequent bootstrap with matching deps, crates, and binaries keys should reuse all three base volumes"
    );
    assert_reuse_without_layer_work(
        workspace,
        "subsequent run with matching deps, crates, and binaries keys must reuse all three volumes without recreating, copying, or rewarming them",
    );
    let second_deps_volume = assert_deps_volume_contents(workspace, fixture);
    let second_crates_volume = assert_crates_volume_contents(workspace, fixture);
    let second_binaries_volume = assert_binaries_volume_contents(workspace, fixture);
    assert_eq!(
        second_deps_volume.created_at, first_deps_volume.created_at,
        "reusing the deps volume must not recreate it; first CreatedAt: {}, second CreatedAt: {}",
        first_deps_volume.created_at, second_deps_volume.created_at
    );
    assert_eq!(
        second_crates_volume.created_at, first_crates_volume.created_at,
        "reusing the crates volume must not recreate it; first CreatedAt: {}, second CreatedAt: {}",
        first_crates_volume.created_at, second_crates_volume.created_at
    );
    assert_eq!(
        second_binaries_volume.created_at, first_binaries_volume.created_at,
        "reusing the binaries volume must not recreate it; first CreatedAt: {}, second CreatedAt: {}",
        first_binaries_volume.created_at, second_binaries_volume.created_at
    );
}

#[test]
#[ignore = "requires Nix, Git, a working rootless Podman installation, and cold-cache network/substituters; run with `cargo test --test podman_e2e -- --ignored --nocapture`"]
fn warm_only_bootstraps_shared_dependency_store_layer() {
    check_prerequisites();
    // Hold the shared lock before creating the disposable workspace so its
    // cleanup, including any newly loaded pinned image, completes before
    // another bootstrap can start.
    let _lock = StoreLayersLock::acquire();
    let workspace = TestWorkspace::new();
    materialize_fixture(&workspace.project);
    let fixture = Fixture::evaluate(&workspace.project);

    let initial_deps = inspect_volume(&workspace, DEPS_VOLUME);
    let initial_deps_matches = initial_deps
        .as_ref()
        .and_then(|volume| volume.label.as_deref())
        == Some(fixture.deps_key.as_str());
    let initial_crates = inspect_volume(&workspace, CRATES_VOLUME);
    let initial_crates_matches = initial_crates
        .as_ref()
        .and_then(|volume| volume.label.as_deref())
        == Some(fixture.crates_key.as_str());
    let initial_binaries = inspect_volume(&workspace, BINARIES_VOLUME);
    let initial_binaries_matches = initial_binaries
        .as_ref()
        .and_then(|volume| volume.label.as_deref())
        == Some(fixture.binaries_key.as_str());
    let expect_crates_rebuild = !initial_deps_matches || !initial_crates_matches;
    let expect_binaries_rebuild = expect_crates_rebuild || !initial_binaries_matches;

    if let Some(volume) = initial_deps.as_ref()
        && !initial_deps_matches
    {
        mark_stale_volume(volume, "deps");
    }
    if let Some(volume) = initial_crates.as_ref()
        && expect_crates_rebuild
    {
        mark_stale_volume(volume, "crates");
    }
    if let Some(volume) = initial_binaries.as_ref()
        && expect_binaries_rebuild
    {
        mark_stale_volume(volume, "binaries");
    }

    let (first_deps, first_deps_volume) = bootstrap_and_check_deps_layer(
        &workspace,
        &fixture,
        initial_deps.as_ref(),
        initial_deps_matches,
    );
    let deps_before_crates = snapshot_volume_for_mutation(&first_deps_volume);
    let deps_marker = expect_crates_rebuild.then(|| mark_deps_for_crates_copy(&first_deps_volume));
    let (first_crates, first_crates_volume) = bootstrap_and_check_crates_layer(
        &workspace,
        &fixture,
        first_deps,
        initial_crates.as_ref(),
        expect_crates_rebuild,
    );
    assert_crates_rebuild_preserved_deps(
        &workspace,
        &fixture,
        &first_deps_volume,
        &deps_before_crates,
        &first_crates_volume,
        deps_marker.as_deref(),
    );

    let deps_before_binaries = VolumeBaseline {
        volume: &first_deps_volume,
        snapshot: snapshot_volume_for_mutation(&first_deps_volume),
    };
    let crates_before_binaries = VolumeBaseline {
        volume: &first_crates_volume,
        snapshot: snapshot_volume_for_mutation(&first_crates_volume),
    };
    let crates_marker =
        expect_binaries_rebuild.then(|| mark_crates_for_binaries_copy(&first_crates_volume));
    let first_binaries_volume = bootstrap_and_check_binaries_layer(
        &workspace,
        &fixture,
        first_crates,
        initial_binaries.as_ref(),
        expect_binaries_rebuild,
    );
    assert_binaries_rebuild_preserved_earlier_layers(
        &workspace,
        &fixture,
        &deps_before_binaries,
        &crates_before_binaries,
        &first_binaries_volume,
        crates_marker.as_deref(),
    );

    assert_store_layers_reused_after_warm(
        &workspace,
        &fixture,
        &first_deps_volume,
        &first_crates_volume,
        &first_binaries_volume,
    );
}
