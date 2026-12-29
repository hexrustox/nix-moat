//! Shared workspace, prerequisite, command, and observation helpers for the
//! ignored rootless Podman checks.

use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use nix_moat::hex_encode;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) const HOST_SHELL: &str = "host";
pub(crate) const FIXTURE_MOAT_TOOL: &str = "moat-e2e-moat-tool";
pub(crate) const FIXTURE_MOAT_OUTPUT: &str = "moat-tool";
pub(crate) const FIXTURE_FORWARDED_ENV: &str =
    r#"forwarded 'single' "double" $dollar \backslash space"#;
pub(crate) const SERVER_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

pub(crate) const REUSE_ONLY_ENV: &str = "NIX_MOAT_E2E_REUSE_ONLY";
pub(crate) const FIXTURE_CONTEXT_ENV: &str = "NIX_MOAT_E2E_FIXTURE_CONTEXT";
pub(crate) const PHASE_TIMINGS_ENV: &str = "NIX_MOAT_E2E_PHASE_TIMINGS";
pub(crate) const LOCK_WAITING_MARKER_ENV: &str = "NIX_MOAT_E2E_LOCK_WAITING_MARKER";
pub(crate) const LOCK_ACQUIRED_MARKER_ENV: &str = "NIX_MOAT_E2E_LOCK_ACQUIRED_MARKER";
pub(crate) const LAYER_KEY_LABEL: &str = "nix-moat.layer-key";
pub(crate) const IMAGE_PACKAGE_ATTR: &str = ".#packages.x86_64-linux.image";

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static PHASE_STACK: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(crate) struct Phase {
    path: String,
    started: Instant,
}

impl Phase {
    pub(crate) fn new(label: impl Into<String>) -> Self {
        let started = Instant::now();
        let label = label.into();
        let path = PHASE_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            let path = if stack.is_empty() {
                label.clone()
            } else {
                format!("{}/{}", stack.join("/"), label)
            };
            stack.push(label);
            path
        });
        Self { path, started }
    }

    pub(crate) fn context() -> PhaseContext {
        PhaseContext {
            stack: PHASE_STACK.with(|stack| stack.borrow().clone()),
        }
    }
}

pub(crate) struct PhaseContext {
    stack: Vec<String>,
}

impl PhaseContext {
    pub(crate) fn run<T>(self, f: impl FnOnce() -> T) -> T {
        struct Restore(Vec<String>);

        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = std::mem::take(&mut self.0);
                PHASE_STACK.with(|stack| {
                    *stack.borrow_mut() = previous;
                });
            }
        }

        let previous =
            PHASE_STACK.with(|stack| std::mem::replace(&mut *stack.borrow_mut(), self.stack));
        let _restore = Restore(previous);
        f()
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed().as_secs_f64();
        PHASE_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
        if env::var(PHASE_TIMINGS_ENV).is_ok_and(|value| value == "1") {
            eprintln!("nix-moat e2e phase: {}: {elapsed:.3}s", self.path);
        }
    }
}

/// Runs submitted tasks on a bounded pool of scoped worker threads.
///
/// Workers inherit the caller's phase stack through [`PhaseContext`], execute
/// tasks with captured outputs, and join in fixed submission order. The first
/// task panic in submission order is resumed after all workers finish.
pub(crate) struct BoundedTasks<'a, T> {
    tasks: Vec<Box<dyn FnOnce() -> T + Send + 'a>>,
}

impl<'a, T> BoundedTasks<'a, T> {
    pub(crate) fn new() -> Self {
        Self { tasks: Vec::new() }
    }

    pub(crate) fn push(&mut self, task: impl FnOnce() -> T + Send + 'a) {
        self.tasks.push(Box::new(task));
    }
}

impl<'a, T: Send + 'a> BoundedTasks<'a, T> {
    pub(crate) fn run(self) -> Vec<T> {
        let task_count = self.tasks.len();
        if task_count == 0 {
            return Vec::new();
        }
        let worker_count = thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(task_count);
        let queued = Mutex::new(self.tasks.into_iter().enumerate().collect::<VecDeque<_>>());
        let results = Mutex::new(
            std::iter::repeat_with(|| None)
                .take(task_count)
                .collect::<Vec<Option<Result<T, Box<dyn Any + Send>>>>>(),
        );
        let queued_ref = &queued;
        let results_ref = &results;
        thread::scope(|scope| {
            for _ in 0..worker_count {
                let context = Phase::context();
                scope.spawn(move || {
                    context.run(|| {
                        loop {
                            let next = {
                                let mut queue = lock_ignoring_poison(queued_ref);
                                queue.pop_front()
                            };
                            let Some((index, task)) = next else {
                                break;
                            };
                            let outcome = panic::catch_unwind(AssertUnwindSafe(task));
                            lock_ignoring_poison(results_ref)[index] = Some(outcome);
                        }
                    });
                });
            }
        });
        let results = results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut values = Vec::with_capacity(task_count);
        let mut first_panic = None;
        for (index, result) in results.into_iter().enumerate() {
            let outcome = result
                .unwrap_or_else(|| panic!("bounded worker did not record task {index} output"));
            match outcome {
                Ok(value) => {
                    if first_panic.is_none() {
                        values.push(value);
                    }
                }
                Err(payload) => {
                    if first_panic.is_none() {
                        first_panic = Some(payload);
                    }
                }
            }
        }
        if let Some(payload) = first_panic {
            panic::resume_unwind(payload);
        }
        values
    }
}

pub(crate) fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn unique_name(prefix: &str) -> String {
    let counter = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{prefix}-{}-{nanos}-{counter}", std::process::id())
}

pub(crate) fn check_prerequisites(requirement: &str) {
    let _phase = Phase::new("check_prerequisites");
    require_command("nix", &["--version"], requirement);
    require_command("nix-store", &["--version"], requirement);
    require_command("git", &["--version"], requirement);
    require_command("podman", &["--version"], requirement);

    let mut command = Command::new("podman");
    command.args(["info", "--format", "{{.Host.Security.Rootless}}"]);
    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "{requirement} requires a working rootless Podman installation; failed to run `podman info`: {error}"
        )
    });
    assert_success(
        &output,
        &format!("{requirement} requires a working rootless Podman installation"),
    );
    let rootless = output_text(&output.stdout).trim().to_owned();
    assert_eq!(
        rootless, "true",
        "{requirement} requires Podman in rootless mode; expected: Rootless=true; actual: Rootless={rootless:?}"
    );
}

pub(crate) fn overlay_volume_spec(lower_volume: &str, upper_dir: &Path, work_dir: &Path) -> String {
    overlay_volume_spec_for_destination(lower_volume, "/nix", upper_dir, work_dir)
}

fn overlay_volume_spec_for_destination(
    lower_volume: &str,
    destination: &str,
    upper_dir: &Path,
    work_dir: &Path,
) -> String {
    format!(
        "{lower_volume}:{destination}:O,upperdir={},workdir={}",
        path_text(upper_dir),
        path_text(work_dir)
    )
}

pub(crate) fn create_overlay_upper_work_volume(
    workspace: &TestWorkspace,
    volume: &str,
    context: &str,
) -> (VolumeInfo, PathBuf, PathBuf) {
    workspace.podman_ok(
        &["volume", "create", volume],
        &format!("{context}; overlay upper/work volume '{volume}' should be creatable"),
    );
    let info = inspect_volume_untraced(workspace, volume).unwrap_or_else(|| {
        panic!("{context}; overlay upper/work volume '{volume}' should exist after creation")
    });
    let upper_dir = info.mountpoint.join("upper");
    let work_dir = info.mountpoint.join("work");
    for (label, directory) in [("upper", &upper_dir), ("work", &work_dir)] {
        fs::create_dir(directory).unwrap_or_else(|error| {
            panic!(
                "{context}; failed to create overlay {label} directory '{}' for volume '{volume}': {error}",
                directory.display()
            )
        });
    }
    (info, upper_dir, work_dir)
}

pub(crate) fn verify_rootless_overlay_prerequisite(
    workspace: &TestWorkspace,
    image_ref: &str,
    requirement: &str,
) {
    let _phase = Phase::new("overlay_prerequisite");
    let canary_lower = unique_name("nix-moat-e2e-overlay-canary-lower");
    let canary_upper = unique_name("nix-moat-e2e-overlay-canary-upper");
    let canary_container = unique_name("nix-moat-e2e-overlay-canary");
    workspace.track_temp_volume(&canary_lower);
    workspace.track_temp_volume(&canary_upper);
    workspace.track_temp_container(&canary_container);

    workspace.podman_ok(
        &["volume", "create", &canary_lower],
        &format!("{requirement}; overlay prerequisite canary lower volume should be creatable"),
    );
    workspace.track_temp_volume(&canary_upper);
    let (_upper_volume, upper_dir, work_dir) = create_overlay_upper_work_volume(
        workspace,
        &canary_upper,
        &format!("{requirement}; overlay prerequisite canary"),
    );
    let lower = inspect_volume_untraced(workspace, &canary_lower).unwrap_or_else(|| {
        panic!(
            "{requirement}; overlay prerequisite canary lower volume '{canary_lower}' should exist after creation"
        )
    });
    let sentinel = lower.mountpoint.join("sentinel");
    fs::write(&sentinel, "overlay-canary-sentinel\n").unwrap_or_else(|error| {
        panic!(
            "{requirement}; failed to write overlay prerequisite canary sentinel '{}': {error}",
            sentinel.display()
        )
    });

    let volume_spec =
        overlay_volume_spec_for_destination(&canary_lower, "/probe", &upper_dir, &work_dir);
    let output = workspace.podman(&[
        "run",
        "--name",
        &canary_container,
        "--volume",
        &volume_spec,
        image_ref,
        "sh",
        "-c",
        "set -eu\ntest \"$(cat /probe/sentinel)\" = overlay-canary-sentinel\nprintf 'overlay-canary-new\\n' > /probe/new\n",
    ]);
    let upper_new = fs::read_to_string(upper_dir.join("new")).ok();
    let lower_sentinel = fs::read_to_string(&sentinel).ok();
    let lower_has_new = lower.mountpoint.join("new").exists();

    cleanup_overlay_canary(
        workspace,
        &canary_lower,
        &canary_upper,
        &canary_container,
        requirement,
    );

    assert!(
        output.status.success(),
        "{requirement} requires rootless Podman overlay volume support with explicit upperdir and workdir; overlay prerequisite canary failed; unsupported rootless overlay mode is an explicit prerequisite failure; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
    assert_eq!(
        upper_new.as_deref(),
        Some("overlay-canary-new\n"),
        "{requirement}; overlay prerequisite canary should write new files into the per-run upper directory; actual upper content: {upper_new:?}"
    );
    assert_eq!(
        lower_sentinel.as_deref(),
        Some("overlay-canary-sentinel\n"),
        "{requirement}; overlay prerequisite canary must leave the lower directory unchanged; actual sentinel content: {lower_sentinel:?}"
    );
    assert!(
        !lower_has_new,
        "{requirement}; overlay prerequisite canary must not write new files into the lower directory"
    );
}

fn cleanup_overlay_canary(
    workspace: &TestWorkspace,
    canary_lower: &str,
    canary_upper: &str,
    canary_container: &str,
    requirement: &str,
) {
    let remove_container = force_remove_temp_container(workspace, canary_container);
    assert!(
        !workspace.container_exists(canary_container),
        "{requirement}; overlay prerequisite canary container '{canary_container}' should be removed after the prerequisite check; podman rm status: {:?}, stderr: {:?}",
        remove_container.status,
        output_text(&remove_container.stderr)
    );

    for (kind, volume) in [("lower", canary_lower), ("upper/work", canary_upper)] {
        let remove = force_remove_temp_volume(workspace, volume);
        assert!(
            !workspace.volume_exists(volume),
            "{requirement}; overlay prerequisite canary {kind} volume '{volume}' should be removed after the prerequisite check; podman rm status: {:?}, stderr: {:?}",
            remove.status,
            output_text(&remove.stderr)
        );
    }
}

pub(crate) fn force_remove_temp_container(workspace: &TestWorkspace, container: &str) -> Output {
    let output = workspace.podman(&["rm", "--force", container]);
    if !workspace.container_exists(container) {
        workspace.untrack_temp_container(container);
    }
    output
}

pub(crate) fn force_remove_temp_volume(workspace: &TestWorkspace, volume: &str) -> Output {
    let output = workspace.podman(&["volume", "rm", "--force", volume]);
    if !workspace.volume_exists(volume) {
        workspace.untrack_temp_volume(volume);
    }
    output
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

pub(crate) struct StoreLayersLock {
    file: fs::File,
}

impl StoreLayersLock {
    pub(crate) fn acquire() -> Self {
        let _phase = Phase::new("acquire_layers_lock");
        write_marker_from_env(LOCK_WAITING_MARKER_ENV);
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
        write_marker_from_env(LOCK_ACQUIRED_MARKER_ENV);
        Self { file }
    }
}

impl Drop for StoreLayersLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn write_marker_from_env(variable: &str) {
    let Some(path) = env::var_os(variable) else {
        return;
    };
    let path = PathBuf::from(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|error| {
            panic!(
                "failed to create lock marker directory '{}': {error}",
                parent.display()
            )
        });
    }
    fs::write(&path, b"ready\n").unwrap_or_else(|error| {
        panic!("failed to write lock marker '{}': {error}", path.display())
    });
}

fn store_layers_lock_path() -> PathBuf {
    if let Some(directory) = env::var_os("XDG_RUNTIME_DIR") {
        let directory = PathBuf::from(directory);
        if directory.is_dir() {
            return directory.join("nix-moat-e2e-store-layers.lock");
        }
    }
    let uid = fs::metadata("/proc/self").map_or(0, |metadata| {
        use std::os::unix::fs::MetadataExt;
        metadata.uid()
    });
    env::temp_dir().join(format!("nix-moat-e2e-store-layers-{uid}.lock"))
}

pub(crate) struct TestWorkspace {
    pub(crate) root: PathBuf,
    pub(crate) project: PathBuf,
    wrapper_dir: PathBuf,
    real_podman: PathBuf,
    podman_log: PathBuf,
    nix_store_log: PathBuf,
    containers_to_remove: Mutex<Vec<String>>,
    volumes_to_remove: Mutex<Vec<String>>,
    images_to_remove: Mutex<Vec<String>>,
}

impl TestWorkspace {
    pub(crate) fn new() -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);
        let _phase = Phase::new("create_workspace");
        let real_podman = find_executable_on_path("podman").unwrap_or_else(|| {
            panic!("rootless Podman checks require 'podman' on PATH to create the test workspace")
        });
        let real_nix_store = find_executable_on_path("nix-store").unwrap_or_else(|| {
            panic!(
                "rootless Podman checks require 'nix-store' on PATH to create the test workspace"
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
                    let nix_store_log = root.join("nix-store.log");
                    fs::create_dir(&wrapper_dir).expect("wrapper directory should be creatable");
                    fs::write(&podman_log, "").expect("podman log should be creatable");
                    fs::write(&nix_store_log, "").expect("nix-store log should be creatable");
                    write_tool_wrapper(&wrapper_dir, "podman", &real_podman, &podman_log);
                    write_tool_wrapper(&wrapper_dir, "nix-store", &real_nix_store, &nix_store_log);
                    return Self {
                        root,
                        project,
                        wrapper_dir,
                        real_podman,
                        podman_log,
                        nix_store_log,
                        containers_to_remove: Mutex::new(Vec::new()),
                        volumes_to_remove: Mutex::new(Vec::new()),
                        images_to_remove: Mutex::new(Vec::new()),
                    };
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => panic!("failed to create test workspace under {base:?}: {error}"),
            }
        }
        panic!("failed to create unique test workspace under {base:?}");
    }

    pub(crate) fn with_tool_wrappers(&self, command: &mut Command) {
        let mut paths = vec![self.wrapper_dir.clone()];
        if let Some(path) = env::var_os("PATH") {
            paths.extend(env::split_paths(&path));
        }
        command.env(
            "PATH",
            env::join_paths(paths).expect("tool wrapper PATH should be joinable"),
        );
    }

    pub(crate) fn podman_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("podman");
        command.args(args);
        self.with_tool_wrappers(&mut command);
        command
    }

    fn raw_podman_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.real_podman);
        command.args(args);
        command
    }

    fn execute_podman_command(command: &mut Command, args: &[&str]) -> Output {
        command
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("failed to run `podman {}`: {error}", args.join(" ")))
    }

    pub(crate) fn podman(&self, args: &[&str]) -> Output {
        let mut command = self.podman_command(args);
        Self::execute_podman_command(&mut command, args)
    }

    pub(crate) fn raw_podman(&self, args: &[&str]) -> Output {
        let mut command = self.raw_podman_command(args);
        Self::execute_podman_command(&mut command, args)
    }

    fn assert_podman_success(output: &Output, args: &[&str], context: &str) {
        assert_success(output, &format!("{context}; `podman {}`", args.join(" ")));
    }

    pub(crate) fn podman_ok(&self, args: &[&str], context: &str) -> Output {
        let output = self.podman(args);
        Self::assert_podman_success(&output, args, context);
        output
    }

    pub(crate) fn raw_podman_ok(&self, args: &[&str], context: &str) -> Output {
        // Bypass the workspace logging wrapper for concurrent checks so they
        // do not perturb lifecycle invocation-count assertions.
        let output = self.raw_podman(args);
        Self::assert_podman_success(&output, args, context);
        output
    }

    pub(crate) fn reset_podman_log(&self) {
        fs::write(&self.podman_log, "").unwrap_or_else(|error| {
            panic!("failed to reset podman log {:?}: {error}", self.podman_log)
        });
    }

    pub(crate) fn podman_log(&self) -> String {
        fs::read_to_string(&self.podman_log).unwrap_or_else(|error| {
            panic!("failed to read podman log {:?}: {error}", self.podman_log)
        })
    }

    pub(crate) fn reset_nix_store_log(&self) {
        fs::write(&self.nix_store_log, "").unwrap_or_else(|error| {
            panic!(
                "failed to reset nix-store log {:?}: {error}",
                self.nix_store_log
            )
        });
    }

    pub(crate) fn nix_store_log(&self) -> String {
        fs::read_to_string(&self.nix_store_log).unwrap_or_else(|error| {
            panic!(
                "failed to read nix-store log {:?}: {error}",
                self.nix_store_log
            )
        })
    }

    pub(crate) fn reset_tool_logs(&self) {
        self.reset_podman_log();
        self.reset_nix_store_log();
    }

    pub(crate) fn track_temp_container(&self, name: &str) {
        lock_ignoring_poison(&self.containers_to_remove).push(name.to_owned());
    }

    pub(crate) fn untrack_temp_container(&self, name: &str) {
        lock_ignoring_poison(&self.containers_to_remove).retain(|tracked| tracked != name);
    }

    pub(crate) fn track_temp_volume(&self, name: &str) {
        lock_ignoring_poison(&self.volumes_to_remove).push(name.to_owned());
    }

    pub(crate) fn untrack_temp_volume(&self, name: &str) {
        lock_ignoring_poison(&self.volumes_to_remove).retain(|tracked| tracked != name);
    }

    pub(crate) fn track_image_for_cleanup(&self, image_ref: &str) {
        lock_ignoring_poison(&self.images_to_remove).push(image_ref.to_owned());
    }

    pub(crate) fn container_exists(&self, name: &str) -> bool {
        run_quiet_podman(&self.real_podman, &["container", "exists", name])
            .is_some_and(|status| status.success())
    }

    pub(crate) fn volume_exists(&self, name: &str) -> bool {
        run_quiet_podman(&self.real_podman, &["volume", "exists", name])
            .is_some_and(|status| status.success())
    }

    pub(crate) fn inspect_container(&self, container: &str, format: &str) -> String {
        let output = Command::new(&self.real_podman)
            .args(["inspect", "--format", format, container])
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("failed to inspect container '{container}': {error}"));
        assert_success(
            &output,
            &format!("Podman container '{container}' should be inspectable"),
        );
        output_text(&output.stdout).trim().to_owned()
    }

    pub(crate) fn inspect_container_mounts(&self, container: &str) -> Vec<ContainerMount> {
        let mounts = self.inspect_container(
            container,
            "{{range .Mounts}}{{.Type}}|{{.Name}}|{{.Source}}|{{.Destination}}|{{.RW}}|{{range .Options}}{{.}},{{end}};{{end}}",
        );
        parse_container_mounts(&mounts, container)
    }

    pub(crate) fn container_env(&self, container: &str, key: &str) -> Option<String> {
        let environment = self.inspect_container(container, "{{range .Config.Env}}{{.}}\n{{end}}");
        let prefix = format!("{key}=");
        environment
            .lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
    }

    pub(crate) fn container_logs(&self, container: &str) -> String {
        let output = Command::new(&self.real_podman)
            .args(["logs", container])
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| {
                panic!("failed to read logs for container '{container}': {error}")
            });
        assert_success(
            &output,
            &format!("Podman logs for container '{container}' should be readable"),
        );
        format!(
            "{}\n{}",
            output_text(&output.stdout),
            output_text(&output.stderr)
        )
    }

    pub(crate) fn exec_container(&self, container: &str, args: &[&str], context: &str) -> Output {
        let output = Command::new(&self.real_podman)
            .arg("exec")
            .arg(container)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| {
                panic!(
                    "{context}; failed to run `podman exec {container} {}`: {error}",
                    args.join(" ")
                )
            });
        assert_success(
            &output,
            &format!("{context}; `podman exec {container} {}`", args.join(" ")),
        );
        output
    }

    pub(crate) fn real_podman(&self) -> &Path {
        &self.real_podman
    }

    fn cleanup_tracked(
        tracked: &Mutex<Vec<String>>,
        phase_prefix: &str,
        remove: impl Fn(&str) + Sync,
    ) {
        let items = std::mem::take(&mut *lock_ignoring_poison(tracked));
        let remove = &remove;
        let mut tasks = BoundedTasks::<()>::new();
        for item in items {
            let phase = format!("{phase_prefix}/{item}");
            tasks.push(move || {
                let _phase = Phase::new(phase);
                remove(item.as_str());
            });
        }
        tasks.run();
    }

    pub(crate) fn cleanup_tracked_containers(&self) {
        Self::cleanup_tracked(&self.containers_to_remove, "container", |container| {
            let _ = run_quiet_podman(&self.real_podman, &["rm", "--force", container]);
        });
    }

    pub(crate) fn cleanup_tracked_volumes(&self) {
        Self::cleanup_tracked(&self.volumes_to_remove, "volume", |volume| {
            let _ = run_quiet_podman(&self.real_podman, &["volume", "rm", "--force", volume]);
        });
    }

    pub(crate) fn cleanup_tracked_images(&self) {
        Self::cleanup_tracked(&self.images_to_remove, "image", |image_ref| {
            let local_ref = format!("localhost/{image_ref}");
            for reference in [image_ref, &local_ref] {
                let _ = run_quiet_podman(&self.real_podman, &["rmi", "--force", reference]);
            }
        });
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _cleanup = Phase::new("cleanup");
        self.cleanup_tracked_containers();
        self.cleanup_tracked_volumes();
        self.cleanup_tracked_images();
        let _phase = Phase::new("workspace");
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn run_quiet_podman(
    real_podman: &Path,
    args: &[&str],
) -> Option<std::process::ExitStatus> {
    Command::new(real_podman)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
}

fn package_build_command(project: &Path, attributes: &[&str]) -> Command {
    let mut command = Command::new("nix");
    command.current_dir(project).args([
        "build",
        "--no-link",
        "--print-out-paths",
        "--no-write-lock-file",
    ]);
    command.args(attributes);
    command
}

pub(crate) fn build_package_image(project: &Path, attribute: &str) -> String {
    let _phase = Phase::new(format!("build_package/{attribute}"));
    let mut command = package_build_command(project, &[attribute]);
    let output = run_ok(
        &mut command,
        &format!(
            "package '{attribute}' should build; a cold build requires network access or configured substituters"
        ),
    );
    let path = output_text(&output.stdout).trim().to_owned();
    assert!(
        !path.is_empty() && PathBuf::from(&path).is_file(),
        "built package '{attribute}' should be a file; expected: existing file path; actual: {path:?}"
    );
    path
}

pub(crate) fn build_package_images<const N: usize>(
    project: &Path,
    attributes: [&str; N],
) -> [String; N] {
    let _phase = Phase::new("build_packages");
    let attribute_list = attributes
        .iter()
        .map(|attribute| format!("'{attribute}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut command = package_build_command(project, &attributes);
    let context = format!(
        "packages {attribute_list} should build; a cold build requires network access or configured substituters"
    );
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    if !output.status.success() {
        // A batched Nix build reports only the group, losing the per-attribute
        // build context and file-path diagnostics from `build_package_image`.
        // Fall back to individual builds in submission order on the failure
        // path only, so success stays a single multi-attribute build.
        eprintln!(
            "nix-moat e2e multi-attribute package build failed; falling back to per-attribute builds: status: {:?}, stdout: {:?}, stderr: {:?}",
            output.status,
            output_text(&output.stdout),
            output_text(&output.stderr)
        );
        return std::array::from_fn(|index| build_package_image(project, attributes[index]));
    }
    let stdout = output_text(&output.stdout);
    let paths = stdout
        .lines()
        .map(str::trim)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        paths.len(),
        N,
        "multi-attribute package build should print one output path per package; input: packages {attribute_list}; expected: {N} output paths in installable order; actual stdout: {stdout:?}"
    );
    let paths: [String; N] = paths.try_into().unwrap_or_else(|actual: Vec<String>| {
        panic!(
            "multi-attribute package build should map one output path per package; expected: {N} output paths in installable order; actual paths: {actual:?}"
        )
    });
    for (attribute, path) in attributes.iter().zip(&paths) {
        assert!(
            PathBuf::from(path).is_file(),
            "built package '{attribute}' should be a file; expected: existing file path; actual: {path:?}"
        );
    }
    paths
}

pub(crate) fn load_image_package(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
) -> String {
    load_image_package_with(workspace, canonical_ref, image_path, false)
}

pub(crate) fn load_image_package_untraced(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
) -> String {
    load_image_package_with(workspace, canonical_ref, image_path, true)
}

fn load_image_package_with(
    workspace: &TestWorkspace,
    canonical_ref: &str,
    image_path: &str,
    untraced: bool,
) -> String {
    let _phase = Phase::new("load_image");
    workspace.track_image_for_cleanup(canonical_ref);
    let context = format!(
        "pinned fixture moat image '{canonical_ref}' should load into Podman from '{image_path}'"
    );
    if untraced {
        workspace.raw_podman_ok(&["load", "-i", image_path], &context);
    } else {
        workspace.podman_ok(&["load", "-i", image_path], &context);
    }
    let loaded = loaded_image_reference(workspace, canonical_ref);
    assert!(
        podman_image_loaded(workspace, canonical_ref),
        "pinned fixture moat image '{canonical_ref}' should be loaded after `podman load -i '{image_path}'`; expected: loaded reference, actual: loaded reference '{loaded}'"
    );
    loaded
}

pub(crate) fn podman_image_exists(workspace: &TestWorkspace, reference: &str) -> bool {
    // Invoke Podman directly rather than through the logging wrapper so
    // image-presence checks do not perturb observed invocation logs.
    run_quiet_podman(workspace.real_podman(), &["image", "exists", reference])
        .is_some_and(|status| status.success())
}

pub(crate) fn podman_image_loaded(workspace: &TestWorkspace, canonical_ref: &str) -> bool {
    podman_image_exists(workspace, canonical_ref)
        || podman_image_exists(workspace, &format!("localhost/{canonical_ref}"))
}

pub(crate) fn loaded_image_reference(workspace: &TestWorkspace, canonical_ref: &str) -> String {
    if podman_image_exists(workspace, canonical_ref) {
        canonical_ref.to_owned()
    } else {
        let local_ref = format!("localhost/{canonical_ref}");
        assert!(
            podman_image_exists(workspace, &local_ref),
            "pinned fixture moat image should be loaded in Podman; expected reference: '{canonical_ref}' or '{local_ref}'; actual: neither is loaded"
        );
        local_ref
    }
}

fn write_tool_wrapper(wrapper_dir: &Path, tool: &str, real_tool: &Path, log: &Path) {
    let wrapper = wrapper_dir.join(tool);
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\nexec {real_tool} \"$@\"\n",
        log = shell_quote(path_text(log)),
        real_tool = shell_quote(path_text(real_tool)),
    );
    fs::write(&wrapper, script)
        .unwrap_or_else(|error| panic!("failed to write `{tool}` wrapper {wrapper:?}: {error}"));
    fs::set_permissions(&wrapper, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to chmod `{tool}` wrapper {wrapper:?}: {error}"));
}

pub(crate) fn run_interactive_pty(
    workspace: &TestWorkspace,
    command: &mut Command,
    input: &str,
    context: &str,
) -> Output {
    let master = open_pty_master(context);
    let slave = open_pty_slave(master.as_raw_fd(), context);
    workspace.with_tool_wrappers(command);
    command
        .stdin(pty_stdio(slave.as_raw_fd(), context))
        .stdout(pty_stdio(slave.as_raw_fd(), context))
        .stderr(pty_stdio(slave.as_raw_fd(), context));
    let setup = || {
        // SAFETY: `setsid` takes no arguments and is async-signal-safe.
        if unsafe { libc::setsid() } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: descriptor 0 is the PTY slave and `TIOCSCTTY` only reads the
        // integer argument 0.
        if unsafe { libc::ioctl(0, libc::TIOCSCTTY, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the closure runs in the child after setting up standard streams
    // and before exec; it only calls async-signal-safe session and TTY setup
    // functions.
    unsafe {
        command.pre_exec(setup);
    }
    let mut child = command.spawn().unwrap_or_else(|error| {
        panic!("{context}; failed to spawn interactive command in PTY: {error}")
    });
    set_pty_nonblocking(master.as_raw_fd(), context);
    let deadline = Instant::now() + std::time::Duration::from_secs(120);
    let mut output = Vec::new();
    let mut buffer = [0_u8; 4096];
    // Wait for the interactive shell prompt before sending input; writing
    // before the shell configures the terminal can race with input flushes.
    loop {
        read_master_available(master.as_raw_fd(), &mut buffer, &mut output, context);
        if prompt_ready(&output) {
            break;
        }
        if let Some(status) = child.try_wait().unwrap_or_else(|error| {
            panic!("{context}; failed to poll interactive PTY child: {error}")
        }) {
            panic!(
                "{context}; interactive command exited before showing a prompt; status: {status:?}; output: {:?}",
                output_text(&output)
            );
        }
        assert!(
            Instant::now() < deadline,
            "{context}; timed out waiting for interactive PTY shell prompt; partial output: {:?}",
            output_text(&output)
        );
        thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut status = None;
    for line in input.lines().filter(|line| !line.is_empty()) {
        let prompt_start = output.len();
        (&master)
            .write_all(format!("{line}\n").as_bytes())
            .unwrap_or_else(|error| {
                panic!("{context}; failed to write interactive PTY input {line:?}: {error}")
            });
        loop {
            read_master_available(master.as_raw_fd(), &mut buffer, &mut output, context);
            if let Some(child_status) = child.try_wait().unwrap_or_else(|error| {
                panic!("{context}; failed to poll interactive PTY child: {error}")
            }) {
                status = Some(child_status);
                break;
            }
            if prompt_ready(&output[prompt_start..]) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{context}; timed out waiting for interactive prompt after input {line:?}; partial output: {:?}",
                output_text(&output)
            );
            thread::sleep(std::time::Duration::from_millis(20));
        }
        if status.is_some() {
            break;
        }
    }
    let status = match status {
        Some(status) => status,
        None => loop {
            read_master_available(master.as_raw_fd(), &mut buffer, &mut output, context);
            if let Some(status) = child.try_wait().unwrap_or_else(|error| {
                panic!("{context}; failed to poll interactive PTY child: {error}")
            }) {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "{context}; timed out waiting for interactive PTY command to exit; partial output: {:?}",
                output_text(&output)
            );
            thread::sleep(std::time::Duration::from_millis(20));
        },
    };
    read_master_available(master.as_raw_fd(), &mut buffer, &mut output, context);
    Output {
        status,
        stdout: output,
        stderr: Vec::new(),
    }
}

fn prompt_ready(output: &[u8]) -> bool {
    let text = String::from_utf8_lossy(output);
    let Some(line) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let stripped = strip_ansi_escapes(line);
    stripped.ends_with("$ ") || stripped.ends_with("# ")
}

fn strip_ansi_escapes(line: &str) -> String {
    let mut stripped = String::new();
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else {
            stripped.push(character);
        }
    }
    stripped
}

fn read_master_available(master_fd: RawFd, buffer: &mut [u8], output: &mut Vec<u8>, context: &str) {
    loop {
        // SAFETY: `master_fd` is an open PTY master and `buffer` is a valid
        // writable slice for `read`.
        let result = unsafe { libc::read(master_fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if result > 0 {
            let length = usize::try_from(result).expect("PTY read length should fit in usize");
            output.extend_from_slice(&buffer[..length]);
            continue;
        }
        if result == 0 {
            return;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return,
            _ if error.raw_os_error() == Some(libc::EIO) => return,
            _ => panic!("{context}; failed to read interactive PTY output: {error}"),
        }
    }
}

fn open_pty_master(context: &str) -> File {
    // SAFETY: `posix_openpt` takes only flags and returns a new descriptor or
    // `-1`; `O_CLOEXEC` keeps the master out of the child process.
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    assert!(
        master_raw >= 0,
        "{context}; expected PTY master allocation success; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `posix_openpt` succeeded and returned a fresh descriptor.
    let master = unsafe { File::from_raw_fd(master_raw) };
    // SAFETY: `master` is an open PTY master; `grantpt` updates slave
    // permissions and ownership.
    let grant_result = unsafe { libc::grantpt(master.as_raw_fd()) };
    assert_eq!(
        grant_result,
        0,
        "{context}; expected PTY grantpt success; actual result: {grant_result}, error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `master` is an open PTY master; `unlockpt` unlocks the slave.
    let unlock_result = unsafe { libc::unlockpt(master.as_raw_fd()) };
    assert_eq!(
        unlock_result,
        0,
        "{context}; expected PTY unlockpt success; actual result: {unlock_result}, error: {}",
        io::Error::last_os_error()
    );
    master
}

fn open_pty_slave(master_fd: RawFd, context: &str) -> File {
    let mut buffer = [0_i8; 128];
    // SAFETY: `master_fd` is an open PTY master and `buffer` is a valid
    // writable buffer for `ptsname_r`.
    let result = unsafe { libc::ptsname_r(master_fd, buffer.as_mut_ptr(), buffer.len()) };
    assert_eq!(
        result,
        0,
        "{context}; expected ptsname_r success; actual result: {result}, error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: on success `ptsname_r` wrote a NUL-terminated path into `buffer`.
    let slave_path: CString = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_owned();
    // SAFETY: `slave_path` is a valid NUL-terminated path and `open` only reads
    // it; `O_CLOEXEC` keeps the harness slave out of the spawned child.
    let slave_raw = unsafe {
        libc::open(
            slave_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    assert!(
        slave_raw >= 0,
        "{context}; expected PTY slave open success at {slave_path:?}; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `open` succeeded and returned a fresh descriptor.
    unsafe { File::from_raw_fd(slave_raw) }
}

fn pty_stdio(slave_fd: RawFd, context: &str) -> Stdio {
    // SAFETY: `slave_fd` is an open descriptor and `F_DUPFD_CLOEXEC` returns a
    // fresh close-on-exec duplicate.
    let duplicate = unsafe { libc::fcntl(slave_fd, libc::F_DUPFD_CLOEXEC, 0) };
    assert!(
        duplicate >= 0,
        "{context}; expected PTY slave duplicate success; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `fcntl` succeeded and returned a fresh descriptor whose ownership
    // transfers to `Stdio`.
    unsafe { Stdio::from_raw_fd(duplicate) }
}

fn set_pty_nonblocking(fd: RawFd, context: &str) {
    // SAFETY: `fd` is an open descriptor and `F_GETFL` reads status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "{context}; expected F_GETFL success; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `fd` is open and `flags` came from `F_GETFL`; `F_SETFL` updates
    // the status flags with `O_NONBLOCK`.
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(
        result,
        0,
        "{context}; expected nonblocking PTY master setup success; actual error: {}",
        io::Error::last_os_error()
    );
}

pub(crate) fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).find_map(|directory| {
        let candidate = directory.join(name);
        let metadata = fs::metadata(&candidate).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

pub(crate) fn run_ok(command: &mut Command, context: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    assert_success(&output, context);
    output
}

pub(crate) fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stdout),
        output_text(&output.stderr)
    );
}

pub(crate) fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn output_value(output: &Output, key: &str, context: &str) -> String {
    let prefix = format!("{key}=");
    let stdout = output_text(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| {
            panic!(
                "{context} output should contain '{key}=...'; actual stdout: {stdout:?}; stderr: {:?}",
                output_text(&output.stderr)
            )
        });
    line.strip_prefix(&prefix)
        .expect("matched output key prefix should strip")
        .to_owned()
}

pub(crate) fn shell_quote(value: &str) -> String {
    String::from_utf8(nix_moat::shell_quote(value.as_bytes()))
        .expect("shell quoting a UTF-8 string should remain UTF-8")
}

pub(crate) fn path_text(path: &Path) -> &str {
    path.to_str()
        .unwrap_or_else(|| panic!("expected UTF-8 test path; actual: {path:?}"))
}

pub(crate) fn assert_has_line(text: &str, expected: &str, context: &str) {
    assert!(
        text.lines().any(|line| line == expected),
        "{context}; expected line: {expected:?}; actual text: {text:?}"
    );
}

pub(crate) fn log_line_count(text: &str, expected: &str) -> usize {
    text.lines().filter(|line| *line == expected).count()
}

pub(crate) fn podman_subcommand_count(workspace: &TestWorkspace, subcommand: &str) -> usize {
    let prefix = format!("{subcommand} ");
    workspace
        .podman_log()
        .lines()
        .filter(|line| *line == subcommand || line.starts_with(&prefix))
        .count()
}

pub(crate) fn assert_podman_subcommand_count(
    workspace: &TestWorkspace,
    subcommand: &str,
    expected: usize,
    context: &str,
) {
    let actual = podman_subcommand_count(workspace, subcommand);
    assert_eq!(
        actual,
        expected,
        "{context}; expected podman '{subcommand}' calls: {expected}; actual: {actual}; podman log: {:?}",
        workspace.podman_log()
    );
}

pub(crate) fn assert_nix_store_invocation_count(
    workspace: &TestWorkspace,
    expected: usize,
    context: &str,
) {
    let log = workspace.nix_store_log();
    let actual = log.lines().count();
    assert_eq!(
        actual, expected,
        "{context}; expected nix-store invocations: {expected}; actual: {actual}; nix-store log: {log:?}"
    );
}

pub(crate) fn assert_reuse_without_layer_work(workspace: &TestWorkspace, context: &str) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainerMount {
    pub(crate) mount_type: String,
    pub(crate) name: String,
    pub(crate) source: String,
    pub(crate) destination: String,
    pub(crate) read_write: bool,
    pub(crate) options: Vec<String>,
}

fn parse_container_mounts(mounts: &str, container: &str) -> Vec<ContainerMount> {
    mounts
        .split(';')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let fields: Vec<&str> = entry.split('|').collect();
            assert!(
                fields.len() == 6,
                "container '{container}' mount inspection entry should have 6 fields; actual fields: {fields:?}; raw mounts: {mounts:?}"
            );
            let read_write = match fields[4] {
                "true" => true,
                "false" => false,
                actual => panic!(
                    "container '{container}' mount inspection should report RW as true or false; actual: {actual:?}; raw mounts: {mounts:?}"
                ),
            };
            ContainerMount {
                mount_type: fields[0].to_owned(),
                name: fields[1].to_owned(),
                source: fields[2].to_owned(),
                destination: fields[3].to_owned(),
                read_write,
                options: fields[5]
                    .split(',')
                    .filter(|option| !option.is_empty())
                    .map(str::to_owned)
                    .collect(),
            }
        })
        .collect()
}

#[derive(Clone)]
pub(crate) struct VolumeInfo {
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) created_at: String,
    pub(crate) mountpoint: PathBuf,
}

pub(crate) fn inspect_volume(workspace: &TestWorkspace, name: &str) -> Option<VolumeInfo> {
    inspect_volume_with(name, |args| workspace.podman(args))
}

pub(crate) fn inspect_volume_untraced(workspace: &TestWorkspace, name: &str) -> Option<VolumeInfo> {
    // Bypass the workspace logging wrapper for concurrent read-only checks so
    // they do not perturb lifecycle invocation-count assertions.
    inspect_volume_with(name, |args| workspace.raw_podman(args))
}

fn inspect_volume_with(name: &str, run_podman: impl Fn(&[&str]) -> Output) -> Option<VolumeInfo> {
    let exists = run_podman(&["volume", "exists", name]);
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

    let output = run_podman(&["volume", "inspect", name]);
    assert_success(
        &output,
        &format!("Podman volume should be inspectable; `podman volume inspect {name}`"),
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
        name: name.to_owned(),
        label,
        created_at,
        mountpoint,
    })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

pub(crate) fn container_name(project: &Path) -> String {
    let name = project
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed =
        sanitized.trim_start_matches(|character: char| !character.is_ascii_alphanumeric());
    let basename = if trimmed.is_empty() {
        "project"
    } else {
        trimmed
    };
    let digest = Sha256::digest(project.as_os_str().as_bytes());
    let mut id = hex_encode(&digest);
    id.truncate(12);
    format!("nix-moat-{basename}-{id}")
}
