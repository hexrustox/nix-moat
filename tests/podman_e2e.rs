//! Explicit rootless Podman end-to-end check for the complete moat flow.
//!
//! This test is ignored by default because it requires real Nix, Git, and a
//! working rootless Podman installation. Run it explicitly with:
//!
//! ```sh
//! cargo test --test podman_e2e -- --ignored --nocapture
//! ```

use std::cell::RefCell;
use std::env;
use std::fs::{self, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const HOST_SHELL: &str = "host";
const SERVER_READY_TIMEOUT: Duration = Duration::from_secs(300);

struct TestWorkspace {
    root: PathBuf,
    project: PathBuf,
    container: String,
    wrapper_dir: PathBuf,
    podman_log: PathBuf,
    nix_store_log: PathBuf,
    images_to_remove: RefCell<Vec<String>>,
    nix_paths_to_delete: RefCell<Vec<String>>,
}

impl TestWorkspace {
    fn new() -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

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
                    let container = container_name(&project);
                    let wrapper_dir = root.join("bin");
                    let podman_log = root.join("podman.log");
                    let nix_store_log = root.join("nix-store.log");
                    fs::create_dir(&wrapper_dir).expect("wrapper directory should be creatable");
                    fs::write(&podman_log, "").expect("podman log should be creatable");
                    fs::write(&nix_store_log, "").expect("nix-store log should be creatable");
                    write_tool_wrapper(&wrapper_dir, "podman", &podman_log);
                    write_tool_wrapper(&wrapper_dir, "nix-store", &nix_store_log);
                    return Self {
                        root,
                        project,
                        container,
                        wrapper_dir,
                        podman_log,
                        nix_store_log,
                        images_to_remove: RefCell::new(Vec::new()),
                        nix_paths_to_delete: RefCell::new(Vec::new()),
                    };
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => panic!("failed to create test workspace under {base:?}: {error}"),
            }
        }
        panic!("failed to create unique test workspace under {base:?}");
    }

    fn moat_dir(&self) -> PathBuf {
        self.project.join(".nix-moat")
    }

    fn socket(&self) -> PathBuf {
        self.moat_dir().join("server.sock")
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

    fn reset_nix_store_log(&self) {
        fs::write(&self.nix_store_log, "").unwrap_or_else(|error| {
            panic!(
                "failed to reset nix-store log {:?}: {error}",
                self.nix_store_log
            )
        });
    }

    fn nix_store_log(&self) -> String {
        fs::read_to_string(&self.nix_store_log).unwrap_or_else(|error| {
            panic!(
                "failed to read nix-store log {:?}: {error}",
                self.nix_store_log
            )
        })
    }

    fn reset_tool_logs(&self) {
        self.reset_podman_log();
        self.reset_nix_store_log();
    }

    fn track_image_cleanup(&self, image_ref: &str, nix_image_path: &str) {
        if !podman_image_loaded(image_ref) {
            self.images_to_remove
                .borrow_mut()
                .push(image_ref.to_owned());
        }
        if !Path::new(nix_image_path).exists() {
            self.nix_paths_to_delete
                .borrow_mut()
                .push(nix_image_path.to_owned());
        }
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        remove_container(&self.container);
        for image_ref in self.images_to_remove.borrow().iter() {
            remove_podman_image(image_ref);
        }
        for nix_path in self.nix_paths_to_delete.borrow().iter() {
            let _ = Command::new("nix-store")
                .args(["--delete", nix_path])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct SecondaryProject {
    project: PathBuf,
    container: String,
}

impl SecondaryProject {
    fn new(workspace: &TestWorkspace, name: &str) -> Self {
        let project = workspace.root.join(name);
        fs::create_dir(&project).unwrap_or_else(|error| {
            panic!("secondary project directory {project:?} should be creatable: {error}")
        });
        let project =
            fs::canonicalize(&project).expect("secondary project should be canonicalizable");
        materialize_fixture(&project);
        let container = container_name(&project);
        Self { project, container }
    }

    fn moat_dir(&self) -> PathBuf {
        self.project.join(".nix-moat")
    }

    fn socket(&self) -> PathBuf {
        self.moat_dir().join("server.sock")
    }
}

impl Drop for SecondaryProject {
    fn drop(&mut self) {
        remove_container(&self.container);
    }
}

fn remove_container(container: &str) {
    let _ = Command::new("podman")
        .args(["rm", "-f", container])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn remove_podman_image(image_ref: &str) {
    let local_ref = format!("localhost/{image_ref}");
    for reference in [image_ref, local_ref.as_str()] {
        if podman_image_loaded(reference) {
            let _ = Command::new("podman")
                .args(["rmi", reference])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

struct MoatInvocation {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: i32,
}

struct BackgroundChild(Option<Child>);

impl BackgroundChild {
    fn wait(&mut self) -> ExitStatus {
        self.0
            .take()
            .expect("background child should only be waited on once")
            .wait()
            .expect("background host moat invocation should finish")
    }
}

impl Drop for BackgroundChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn container_name(project: &Path) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sha256sum should spawn");
    child
        .stdin
        .as_mut()
        .expect("sha256sum stdin should be piped")
        .write_all(project.as_os_str().as_bytes())
        .expect("project path should be writable to sha256sum");
    let output = child
        .wait_with_output()
        .expect("sha256sum should run to completion");
    assert!(
        output.status.success(),
        "failed to compute project id from {project:?}; expected sha256sum exit 0; actual status {:?}, stderr: {:?}",
        output.status,
        output_text(&output.stderr)
    );
    let hash_text = output_text(&output.stdout);
    let hash = hash_text
        .split_whitespace()
        .next()
        .expect("sha256sum should print a hash");
    assert!(
        hash.len() >= 12,
        "sha256sum should print at least 12 hex characters; actual: {hash:?}"
    );
    format!("nix-moat-{}", &hash[..12])
}

fn check_prerequisites() {
    require_command("nix", &["--version"]);
    require_command("nix-store", &["--version"]);
    require_command("git", &["--version"]);
    require_command("sha256sum", &["--version"]);
    require_command("podman", &["--version"]);

    let mut command = Command::new("podman");
    command.args(["info", "--format", "{{.Host.Security.Rootless}}"]);
    let output = run_ok(
        &mut command,
        "rootless Podman end-to-end check requires a working rootless Podman installation",
    );
    let rootless = output_text(&output.stdout).trim().to_owned();
    assert_eq!(
        rootless, "true",
        "rootless Podman end-to-end check requires Podman in rootless mode; expected: Rootless=true; actual: Rootless={rootless:?}"
    );
}

fn require_command(name: &str, version_args: &[&str]) {
    let mut command = Command::new(name);
    command.args(version_args);
    let output = command.output().unwrap_or_else(|error| {
        panic!(
            "rootless Podman end-to-end check requires `{name}` on PATH; failed to run `{name} {}`: {error}",
            version_args.join(" ")
        )
    });
    let context = format!(
        "rootless Podman end-to-end check requires a working `{name}`; `{name} {}`",
        version_args.join(" ")
    );
    assert_success(&output, &context);
}

fn materialize_fixture(project: &Path) {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = repository.join("tests/e2e/fixture/flake.nix");
    fs::copy(&fixture, project.join("flake.nix"))
        .unwrap_or_else(|error| panic!("failed to copy fixture flake {fixture:?}: {error}"));
    fs::write(
        project.join(".gitignore"),
        "e2e-server-gate\ne2e-server-release\n",
    )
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
        "fixture flake.lock should be generated from the local nix-moat input",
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

fn nix_develop(
    workspace: &TestWorkspace,
    project: &Path,
    shell: &str,
    command_args: &[&str],
) -> Command {
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .arg("develop")
        .arg(format!(".#{shell}"))
        .arg("--command")
        .args(command_args);
    with_podman_wrapper(workspace, &mut command);
    command
}

fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).find_map(|directory| {
        let candidate = directory.join(name);
        let metadata = fs::metadata(&candidate).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

fn write_tool_wrapper(wrapper_dir: &Path, tool: &str, log: &Path) {
    let real_tool = find_executable_on_path(tool)
        .unwrap_or_else(|| panic!("real `{tool}` executable should be discoverable on PATH"));
    let wrapper = wrapper_dir.join(tool);
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\nexec {real_tool} \"$@\"\n",
        log = shell_quote(path_text(log)),
        real_tool = shell_quote(path_text(&real_tool)),
    );
    fs::write(&wrapper, script)
        .unwrap_or_else(|error| panic!("failed to write `{tool}` wrapper {wrapper:?}: {error}"));
    fs::set_permissions(&wrapper, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to chmod `{tool}` wrapper {wrapper:?}: {error}"));
}

fn with_podman_wrapper(workspace: &TestWorkspace, command: &mut Command) {
    let mut paths = vec![workspace.wrapper_dir.clone()];
    if let Some(path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&path));
    }
    let path = env::join_paths(paths).expect("tool wrapper PATH should be joinable");
    command.env("PATH", path);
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

fn run_ok(command: &mut Command, context: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    assert_success(&output, context);
    output
}

fn run_ok_with_timeout(command: &mut Command, timeout: Duration, context: &str) -> Output {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                child
                    .stdout
                    .take()
                    .expect("timed command stdout should be piped")
                    .read_to_end(&mut stdout)
                    .unwrap_or_else(|error| panic!("{context}; failed to read stdout: {error}"));
                child
                    .stderr
                    .take()
                    .expect("timed command stderr should be piped")
                    .read_to_end(&mut stderr)
                    .unwrap_or_else(|error| panic!("{context}; failed to read stderr: {error}"));
                let output = Output {
                    status,
                    stdout,
                    stderr,
                };
                assert_success(&output, context);
                return output;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("{context}; timed out after {timeout:?} waiting for command");
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => panic!("{context}; failed to wait for command: {error}"),
        }
    }
}

fn run_with_stdin(command: &mut Command, input: &str, context: &str) -> Output {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("{context}; failed to spawn command: {error}"));
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .unwrap_or_else(|error| panic!("{context}; failed to write stdin: {error}"));
    }
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("{context}; failed to wait for command: {error}"))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn path_text(path: &Path) -> &str {
    path.to_str()
        .unwrap_or_else(|| panic!("expected UTF-8 test path; actual: {path:?}"))
}

fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_has_line(text: &str, expected: &str, context: &str) {
    assert!(
        text.lines().any(|line| line == expected),
        "{context}; expected line: {expected:?}; actual text: {text:?}"
    );
}

fn assert_no_line(text: &str, unexpected: &str, context: &str) {
    assert!(
        !text.lines().any(|line| line == unexpected),
        "{context}; expected no line equal to: {unexpected:?}; actual text: {text:?}"
    );
}

fn line_index(text: &str, expected: &str, context: &str) -> usize {
    text.lines()
        .position(|line| line == expected)
        .unwrap_or_else(|| panic!("{context}; expected line: {expected:?}; actual text: {text:?}"))
}

fn assert_mode(path: &Path, expected: u32, context: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("{context}; metadata for {path:?} failed: {error}"));
    let actual = metadata.permissions().mode() & 0o777;
    assert_eq!(
        actual, expected,
        "{context}; path: {path:?}; expected: {expected:04o}; actual: {actual:04o}"
    );
}

fn snapshot_tree(root: &Path) -> Vec<String> {
    let mut entries = Vec::new();
    snapshot_entry(root, root, &mut entries);
    entries.sort();
    entries
}

fn snapshot_entry(root: &Path, path: &Path, entries: &mut Vec<String>) {
    let relative = path
        .strip_prefix(root)
        .expect("snapshot path should be under root");
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to inspect snapshot path {path:?}: {error}"));
    let mode = metadata.permissions().mode() & 0o777;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        entries.push(format!("dir:{mode:o}:{}", relative.display()));
        let mut children = fs::read_dir(path)
            .unwrap_or_else(|error| panic!("failed to read snapshot directory {path:?}: {error}"))
            .map(|entry| {
                entry
                    .unwrap_or_else(|error| {
                        panic!("failed to read entry in snapshot directory {path:?}: {error}")
                    })
                    .path()
            })
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            snapshot_entry(root, &child, entries);
        }
    } else if file_type.is_file() {
        let contents = fs::read(path)
            .unwrap_or_else(|error| panic!("failed to read snapshot file {path:?}: {error}"));
        entries.push(format!("file:{mode:o}:{}:{contents:?}", relative.display()));
    } else if file_type.is_socket() {
        entries.push(format!(
            "socket:{mode:o}:{}:{}",
            relative.display(),
            metadata.ino()
        ));
    } else {
        entries.push(format!("other:{mode:o}:{}", relative.display()));
    }
}

fn podman(args: &[&str]) -> Output {
    Command::new("podman")
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run `podman {}`: {error}", args.join(" ")))
}

fn podman_ok(args: &[&str], context: &str) -> Output {
    let output = podman(args);
    assert_success(&output, &format!("{context}; `podman {}`", args.join(" ")));
    output
}

fn podman_inspect(container: &str, format: &str) -> String {
    let output = podman_ok(
        &["inspect", "--format", format, container],
        "podman inspect should succeed",
    );
    output_text(&output.stdout).trim().to_owned()
}

fn container_exists(name: &str) -> bool {
    podman(&["container", "exists", name]).status.success()
}

fn podman_logs(container: &str) -> String {
    let output = podman_ok(&["logs", container], "podman logs should succeed");
    format!(
        "{}\n{}",
        output_text(&output.stdout),
        output_text(&output.stderr)
    )
}

fn podman_image_loaded(image_ref: &str) -> bool {
    podman(&["image", "exists", image_ref]).status.success()
        || podman(&["image", "exists", &format!("localhost/{image_ref}")])
            .status
            .success()
}

fn podman_subcommand_count(workspace: &TestWorkspace, subcommand: &str) -> usize {
    let prefix = format!("{subcommand} ");
    workspace
        .podman_log()
        .lines()
        .filter(|line| *line == subcommand || line.starts_with(&prefix))
        .count()
}

fn assert_podman_subcommand_count(
    workspace: &TestWorkspace,
    subcommand: &str,
    expected: usize,
    context: &str,
) {
    let actual = podman_subcommand_count(workspace, subcommand);
    assert_eq!(
        actual,
        expected,
        "{context}; expected podman `{subcommand}` calls: {expected}; actual: {actual}; podman log: {:?}",
        workspace.podman_log()
    );
}

fn assert_podman_lifecycle(
    workspace: &TestWorkspace,
    expected_load: usize,
    expected_create: usize,
    expected_start: usize,
    context: &str,
) {
    assert_podman_subcommand_count(
        workspace,
        "load",
        expected_load,
        &format!("{context}: image load count"),
    );
    assert_podman_subcommand_count(
        workspace,
        "create",
        expected_create,
        &format!("{context}: container create count"),
    );
    assert_podman_subcommand_count(
        workspace,
        "start",
        expected_start,
        &format!("{context}: container start count"),
    );
}

fn assert_nix_store_invocation_count(workspace: &TestWorkspace, expected: usize, context: &str) {
    let log = workspace.nix_store_log();
    let actual = log.lines().count();
    assert_eq!(
        actual, expected,
        "{context}; expected nix-store invocations: {expected}; actual: {actual}; nix-store log: {log:?}"
    );
}

fn wait_for_log_line(container: &str, expected: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let logs = podman_logs(container);
        if logs.lines().any(|line| line == expected) {
            return logs;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for podman logs line {expected:?}; actual logs: {logs:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_server_ready(container: &str, socket: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let socket_private = fs::symlink_metadata(socket).is_ok_and(|metadata| {
            metadata.file_type().is_socket() && metadata.permissions().mode() & 0o777 == 0o600
        });
        if socket_private {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    drop(stream);
                    return;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => panic!("failed to probe moat server socket {socket:?}: {error}"),
            }
        }

        let running = podman_inspect(container, "{{.State.Running}}");
        if running != "true" {
            let logs = podman_logs(container);
            panic!(
                "moat container stopped before server became ready at {socket:?}; state running={running}; logs: {logs}"
            );
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for moat server at {socket:?}; container logs: {:?}",
            podman_logs(container)
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn run_moat_in_host_shell(
    workspace: &TestWorkspace,
    project: &Path,
    capture_name: &str,
    moat_args: &[&str],
    stdin: Option<&str>,
) -> MoatInvocation {
    let capture_dir = workspace.root.join("capture");
    fs::create_dir_all(&capture_dir).expect("capture directory should be creatable");
    let stdout_path = capture_dir.join(format!("{capture_name}.stdout"));
    let stderr_path = capture_dir.join(format!("{capture_name}.stderr"));
    let status_path = capture_dir.join(format!("{capture_name}.status"));

    let quoted_args = moat_args
        .iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "moat {quoted_args} >{stdout} 2>{stderr}\nstatus=$?\nprintf '%s' \"$status\" >{status}\n",
        stdout = shell_quote(path_text(&stdout_path)),
        stderr = shell_quote(path_text(&stderr_path)),
        status = shell_quote(path_text(&status_path)),
    );
    let mut command = nix_develop(workspace, project, HOST_SHELL, &["sh", "-c", &script]);
    let context = format!("host devshell moat invocation `{capture_name}` should succeed");
    if let Some(input) = stdin {
        let output = run_with_stdin(&mut command, input, &context);
        assert_success(&output, &context);
    } else {
        run_ok(&mut command, &context);
    }

    let status_text = fs::read_to_string(&status_path)
        .unwrap_or_else(|error| panic!("failed to read moat status {status_path:?}: {error}"));
    let status = status_text.trim().parse::<i32>().unwrap_or_else(|error| {
        panic!("failed to parse moat exit status from {status_path:?}: {error}; actual: {status_text:?}")
    });
    let stdout = fs::read(&stdout_path)
        .unwrap_or_else(|error| panic!("failed to read moat stdout {stdout_path:?}: {error}"));
    let stderr = fs::read(&stderr_path)
        .unwrap_or_else(|error| panic!("failed to read moat stderr {stderr_path:?}: {error}"));
    MoatInvocation {
        stdout,
        stderr,
        status,
    }
}

fn spawn_moat_in_host(workspace: &TestWorkspace, moat_args: &[&str]) -> BackgroundChild {
    let mut command_args = Vec::with_capacity(moat_args.len() + 1);
    command_args.push("moat");
    command_args.extend_from_slice(moat_args);
    let mut command = nix_develop(workspace, &workspace.project, HOST_SHELL, &command_args);
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("background host moat invocation should spawn");
    BackgroundChild(Some(child))
}

fn expected_image_ref(project: &Path) -> String {
    let mut eval_command = Command::new("nix");
    eval_command.current_dir(project).args([
        "eval",
        "--raw",
        ".#packages.x86_64-linux.image.imageTag",
    ]);
    let expected_tag_output = run_ok(
        &mut eval_command,
        "fixture pinned image tag should be evaluable",
    );
    format!("nix-moat:{}", output_text(&expected_tag_output.stdout))
}

fn expected_image_output_path(project: &Path) -> String {
    let mut eval_command = Command::new("nix");
    eval_command
        .current_dir(project)
        .args(["eval", "--raw", ".#packages.x86_64-linux.image"]);
    let output = run_ok(
        &mut eval_command,
        "fixture pinned image path should be evaluable",
    );
    output_text(&output.stdout)
}

struct DriftState {
    reference: String,
    path: String,
    marker: String,
}

fn assert_container_spec(project: &Path, container: &str) {
    let project_path = path_text(project);
    assert_eq!(
        podman_inspect(container, "{{.HostConfig.Init}}"),
        "true",
        "container must be created with Podman --init; container: {container}"
    );
    assert_eq!(
        podman_inspect(container, "{{.HostConfig.AutoRemove}}"),
        "false",
        "container must be created without auto-remove; container: {container}"
    );
    assert_eq!(
        podman_inspect(container, "{{.Config.WorkingDir}}"),
        project_path,
        "container working directory must be the canonical project root; container: {container}"
    );
    let mounts = podman_inspect(
        container,
        "{{range .Mounts}}{{.Type}}|{{.Source}}|{{.Destination}}|{{.RW}}{{end}}",
    );
    assert_eq!(
        mounts,
        format!("bind|{project_path}|{project_path}|true"),
        "container must mount only the project root read-write at the same absolute path; container: {container}; expected: bind|{project_path}|{project_path}|true; actual: {mounts:?}"
    );
    assert_eq!(
        podman_inspect(container, "{{len .HostConfig.Devices}}"),
        "0",
        "container must not add devices; container: {container}"
    );
    let network_mode = podman_inspect(container, "{{.HostConfig.NetworkMode}}");
    assert!(
        network_mode == "pasta" || network_mode == "slirp4netns",
        "container must use default rootless user-mode networking (pasta or slirp4netns); container: {container}; expected: one of [\"pasta\", \"slirp4netns\"]; actual: {network_mode:?}"
    );
    assert_eq!(
        podman_inspect(container, "{{len .HostConfig.PortBindings}}"),
        "0",
        "container must not publish ports; container: {container}"
    );
    assert_eq!(
        podman_inspect(container, "{{len .NetworkSettings.Ports}}"),
        "0",
        "container must not expose published ports; container: {container}"
    );
    let image_name = podman_inspect(container, "{{.ImageName}}");
    let expected_image_ref = expected_image_ref(project);
    assert!(
        image_name.ends_with(&expected_image_ref),
        "container must use the fixture's pinned nix-moat image; container: {container}; expected ImageName ending with {expected_image_ref:?}; actual: {image_name:?}"
    );
    podman_ok(
        &["image", "exists", image_name.as_str()],
        "pinned image must be loaded into Podman",
    );
}

fn assert_server_created_files(moat_dir: &Path, socket: &Path) {
    assert_mode(
        moat_dir,
        0o700,
        "server must create .nix-moat/ with mode 0700",
    );
    let socket_metadata = fs::symlink_metadata(socket)
        .unwrap_or_else(|error| panic!("expected moat server socket at {socket:?}: {error}"));
    assert!(
        socket_metadata.file_type().is_socket(),
        "expected {socket:?} to be a Unix socket; actual file type: {:?}",
        socket_metadata.file_type()
    );
    assert_mode(socket, 0o600, "server must bind the socket with mode 0600");

    let gitignore_path = moat_dir.join(".gitignore");
    let gitignore = fs::read_to_string(&gitignore_path)
        .unwrap_or_else(|error| panic!("expected .gitignore at {gitignore_path:?}: {error}"));
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "expected {gitignore_path:?} to contain a '*' line; actual: {gitignore:?}"
    );
}

fn verify_first_host_entry(workspace: &TestWorkspace) -> String {
    let project = path_text(&workspace.project).to_owned();
    let host_script = r#"
printf 'project-root=%s\n' "$NIX_MOAT_PROJECT_ROOT"
printf 'container-name=%s\n' "$NIX_MOAT_CONTAINER"
printf 'host-hook=%s\n' "$NIX_MOAT_E2E_HOST_HOOK"
printf 'cwd=%s\n' "$(pwd -P)"
command -v moat-e2e-host-tool >/dev/null || { printf '%s\n' 'missing host package tool' >&2; exit 1; }
if command -v moat-e2e-moat-tool >/dev/null; then printf '%s\n' 'host devshell unexpectedly exposes moat package tool' >&2; exit 1; fi
"#;
    fs::write(workspace.project.join("e2e-server-gate"), "")
        .expect("server gate should be writable");
    let initial_image_ref = expected_image_ref(&workspace.project);
    let initial_image_path = expected_image_output_path(&workspace.project);
    workspace.track_image_cleanup(&initial_image_ref, &initial_image_path);
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        HOST_SHELL,
        &["sh", "-c", host_script],
    );
    let output = run_ok_with_timeout(
        &mut command,
        SERVER_READY_TIMEOUT,
        "entering fixture host devshell with no pre-existing container should succeed without waiting for server readiness",
    );
    assert_podman_lifecycle(
        workspace,
        1,
        1,
        1,
        "first host devshell entry should load the pinned image, create the moat container, and start it",
    );
    assert_nix_store_invocation_count(
        workspace,
        1,
        "first host devshell entry should realize the pinned image before loading it",
    );
    assert!(
        Path::new(&initial_image_path).exists(),
        "first host devshell entry must realize the pinned image; expected path exists: {initial_image_path:?}; actual: missing"
    );
    let stdout = output_text(&output.stdout);
    assert_has_line(
        &stdout,
        &format!("project-root={project}"),
        "host devshell must export the canonical project root",
    );
    assert_has_line(
        &stdout,
        &format!("container-name={}", workspace.container),
        "host devshell must export the deterministic container name",
    );
    assert_has_line(
        &stdout,
        "host-hook=host-hook-ok",
        "hostShellHook must run after managed setup and export its environment",
    );
    assert_has_line(
        &stdout,
        &format!("cwd={project}"),
        "host devshell command must run from the project root",
    );

    let moat_dir = workspace.moat_dir();
    assert!(
        !moat_dir.exists(),
        "host shellHook must not create .nix-moat/ and must not wait for server readiness; expected: .nix-moat absent immediately after host devshell entry; actual: path exists at {moat_dir:?}"
    );
    assert!(
        container_exists(&workspace.container),
        "host shellHook must create the moat container; expected container exists: {}; actual: missing",
        workspace.container
    );
    let initial_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    let initial_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        initial_running, "true",
        "newly created moat container must be running; container: {}; expected running: true; actual running: {initial_running}",
        workspace.container
    );
    assert_container_spec(&workspace.project, &workspace.container);

    fs::write(workspace.project.join("e2e-server-release"), "")
        .expect("server release should be writable");
    let socket = workspace.socket();
    wait_for_server_ready(&workspace.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(&moat_dir, &socket);

    let mut status_command = Command::new("git");
    status_command
        .current_dir(&workspace.project)
        .args(["status", "--porcelain"]);
    let status_output = run_ok(&mut status_command, "git status should succeed");
    let status_text = output_text(&status_output.stdout);
    assert!(
        status_text.trim().is_empty(),
        "server-created .nix-moat/ must be self-ignored and keep git status clean; expected: empty status; actual: {status_text:?}"
    );
    initial_container_id
}

fn verify_failing_command(workspace: &TestWorkspace) {
    let project = path_text(&workspace.project).to_owned();
    let child_script = r#"
printf 'pwd=%s\n' "$PWD"
printf 'moat-hook=%s\n' "$NIX_MOAT_E2E_MOAT_HOOK"
moat_tool="$(command -v moat-e2e-moat-tool)" || exit 11
printf 'moat-tool-path=%s\n' "$moat_tool"
if command -v moat-e2e-host-tool >/dev/null; then exit 13; fi
printf 'child-out\n'
printf 'child-err\n' >&2
exit 7
"#;
    let invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "failing",
        &["sh", "-c", child_script],
        None,
    );
    assert_eq!(
        invocation.status, 0,
        "moat client must exit 0 even when the forwarded child exits nonzero; expected status: 0; actual: {:?}",
        invocation.status
    );
    assert!(
        invocation.stdout.is_empty(),
        "moat client must not forward child stdout to the host; expected: empty; actual: {:?}",
        output_text(&invocation.stdout)
    );
    assert!(
        invocation.stderr.is_empty(),
        "moat client must not forward child stderr or exit status to the host; expected: empty; actual: {:?}",
        output_text(&invocation.stderr)
    );

    let logs = wait_for_log_line(
        &workspace.container,
        "child exited: exit status: 7",
        Duration::from_secs(30),
    );
    assert_has_line(
        &logs,
        &format!("pwd={project}"),
        "forwarded command must run in the moat devshell working directory",
    );
    assert_has_line(
        &logs,
        "moat-hook=moat-hook-ok",
        "moatShellHook environment must be inherited by the server and executed commands",
    );
    let moat_tool_path = logs
        .lines()
        .find_map(|line| line.strip_prefix("moat-tool-path="))
        .unwrap_or_else(|| {
            panic!("expected moat-tool-path output in podman logs; actual logs: {logs:?}")
        });
    assert!(
        moat_tool_path.starts_with("/nix/store/")
            && moat_tool_path.ends_with("/bin/moat-e2e-moat-tool"),
        "moat devshell must expose the moat package tool path; expected: /nix/store/.../bin/moat-e2e-moat-tool; actual: {moat_tool_path:?}"
    );
    assert_has_line(
        &logs,
        "child-out",
        "child stdout must appear in podman logs",
    );
    assert_has_line(
        &logs,
        "child-err",
        "child stderr must appear in podman logs",
    );
    assert_has_line(
        &logs,
        "child exited: exit status: 7",
        "child exit information must appear in podman logs",
    );
    assert!(
        logs.lines().any(|line| line.starts_with("command: sh -c ")),
        "server must log the requested command line; expected line starting with \"command: sh -c \"; actual logs: {logs:?}"
    );
}

fn verify_stdin_is_dev_null(workspace: &TestWorkspace) {
    let stdin_script = "if read -r line; then printf 'stdin-received=%s\\n' \"$line\"; else printf 'stdin-eof\\n'; fi";
    let stdin_invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "stdin",
        &["sh", "-c", stdin_script],
        Some("host-input\n"),
    );
    assert_eq!(
        stdin_invocation.status, 0,
        "moat client should exit 0 for stdin probe; expected: 0; actual: {:?}",
        stdin_invocation.status
    );
    assert!(
        stdin_invocation.stdout.is_empty() && stdin_invocation.stderr.is_empty(),
        "moat client must not forward stdin probe output; expected: empty stdout and stderr; actual stdout: {:?}, stderr: {:?}",
        output_text(&stdin_invocation.stdout),
        output_text(&stdin_invocation.stderr)
    );
    let logs = wait_for_log_line(&workspace.container, "stdin-eof", Duration::from_secs(30));
    assert_has_line(
        &logs,
        "stdin-eof",
        "forwarded command stdin must be /dev/null rather than host stdin",
    );
    assert_no_line(
        &logs,
        "stdin-received=host-input",
        "host stdin must not reach forwarded commands",
    );
}

fn verify_argv_is_not_shell_interpreted(workspace: &TestWorkspace) {
    let literal_invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "literal",
        &["echo", "literal; echo $HOME > shell-injection-marker"],
        None,
    );
    assert_eq!(
        literal_invocation.status, 0,
        "moat client should exit 0 for literal argv probe; expected: 0; actual: {:?}",
        literal_invocation.status
    );
    assert!(
        literal_invocation.stdout.is_empty() && literal_invocation.stderr.is_empty(),
        "moat client must not forward literal probe output; expected: empty stdout and stderr; actual stdout: {:?}, stderr: {:?}",
        output_text(&literal_invocation.stdout),
        output_text(&literal_invocation.stderr)
    );
    let logs = wait_for_log_line(
        &workspace.container,
        "literal; echo $HOME > shell-injection-marker",
        Duration::from_secs(30),
    );
    assert_has_line(
        &logs,
        "literal; echo $HOME > shell-injection-marker",
        "argv must be executed directly without shell interpretation",
    );
    let injection_marker = workspace.project.join("shell-injection-marker");
    assert!(
        !injection_marker.exists(),
        "shell syntax in an argument must not be interpreted; expected: no file at {injection_marker:?}; actual: file exists"
    );
}

fn verify_sequential_queue(workspace: &TestWorkspace) {
    let mut first = spawn_moat_in_host(
        workspace,
        &[
            "sh",
            "-c",
            "printf 'queue-a-start\\n'; sleep 10; printf 'queue-a-end\\n'",
        ],
    );
    wait_for_log_line(
        &workspace.container,
        "queue-a-start",
        Duration::from_secs(60),
    );

    let second = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "queue-b",
        &["sh", "-c", "printf 'queue-b\\n'"],
        None,
    );
    assert_eq!(
        second.status, 0,
        "queued moat client should exit 0; expected: 0; actual: {:?}",
        second.status
    );
    let first_status = first.wait();
    assert!(
        first_status.success(),
        "first background host moat invocation should exit 0; expected: exit status 0; actual: {first_status:?}"
    );

    let logs = wait_for_log_line(&workspace.container, "queue-b", Duration::from_secs(30));
    let start = line_index(
        &logs,
        "queue-a-start",
        "first queued command should log its start",
    );
    let end = line_index(
        &logs,
        "queue-a-end",
        "first queued command should log its end",
    );
    let second_index = line_index(
        &logs,
        "queue-b",
        "second queued command should log its output",
    );
    assert!(
        start < end && end < second_index,
        "queued invocations must run one at a time in order; expected line order: queue-a-start < queue-a-end < queue-b; actual indices: start={start}, end={end}, queue-b={second_index}; logs: {logs:?}"
    );
}

fn verify_reuse_and_restart(workspace: &TestWorkspace, container_id: &str) {
    let moat_dir = workspace.moat_dir();
    let sentinel = moat_dir.join("host-sentinel");
    fs::write(&sentinel, "keep\n").expect("sentinel should be writable");
    fs::set_permissions(&sentinel, Permissions::from_mode(0o600))
        .expect("sentinel should be chmod-able");
    let before_reuse = snapshot_tree(&moat_dir);

    verify_running_container_reuse(workspace, container_id, &moat_dir, &before_reuse);
    verify_stopped_container_restart(workspace, container_id, &moat_dir);
}

fn verify_running_container_reuse(
    workspace: &TestWorkspace,
    container_id: &str,
    moat_dir: &Path,
    before_reuse: &[String],
) {
    let state_write = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "state-write",
        &[
            "sh",
            "-c",
            "printf 'container-state-preserved\\n' > /nix-moat-e2e-state; printf 'state-written\\n'",
        ],
        None,
    );
    assert_eq!(
        state_write.status, 0,
        "moat client should write container-local state; expected: 0; actual: {:?}",
        state_write.status
    );
    wait_for_log_line(
        &workspace.container,
        "state-written",
        Duration::from_secs(30),
    );

    workspace.reset_tool_logs();
    let host_script = "printf 'host-hook=%s\\n' \"$NIX_MOAT_E2E_HOST_HOOK\"";
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        HOST_SHELL,
        &["sh", "-c", host_script],
    );
    let output = run_ok(
        &mut command,
        "entering host devshell with a running container should succeed",
    );
    assert_has_line(
        &output_text(&output.stdout),
        "host-hook=host-hook-ok",
        "hostShellHook should still run when reusing a running container",
    );
    assert_podman_lifecycle(
        workspace,
        0,
        0,
        0,
        "re-entering the host devshell with a running container must skip image and container lifecycle work",
    );
    assert_nix_store_invocation_count(
        workspace,
        0,
        "re-entering the host devshell with a running container must not realize image work",
    );
    let actual_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_eq!(
        actual_container_id, container_id,
        "re-entering host devshell with a running container must reuse it; expected container id: {container_id}; actual container id: {actual_container_id}"
    );
    let actual_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "reused container must remain running; container: {}; expected running: true; actual running: {actual_running}",
        workspace.container
    );
    let after_reuse = snapshot_tree(moat_dir);
    assert_eq!(
        after_reuse.as_slice(),
        before_reuse,
        "host shellHook must not create or modify anything in .nix-moat/ when reusing a running container; expected snapshot: {before_reuse:?}; actual snapshot: {after_reuse:?}"
    );
}

fn verify_stopped_container_restart(
    workspace: &TestWorkspace,
    container_id: &str,
    moat_dir: &Path,
) {
    podman_ok(
        &["stop", "--time", "2", &workspace.container],
        "stopping the moat container should succeed",
    );
    let stopped_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        stopped_running, "false",
        "container should be stopped before testing restart; container: {}; expected running: false; actual running: {stopped_running}",
        workspace.container
    );
    fs::remove_dir_all(moat_dir).expect("removing .nix-moat/ while stopped should succeed");
    fs::remove_file(workspace.project.join("e2e-server-release"))
        .expect("removing server release before restart should succeed");

    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        HOST_SHELL,
        &["sh", "-c", "printf 'started\\n'"],
    );
    let output = run_ok(
        &mut command,
        "entering host devshell with a stopped container should start it",
    );
    assert_has_line(
        &output_text(&output.stdout),
        "started",
        "host devshell command should run after starting the stopped container",
    );
    assert_podman_lifecycle(
        workspace,
        0,
        0,
        1,
        "starting a stopped container must skip image loading and container creation, starting it exactly once",
    );
    assert_nix_store_invocation_count(
        workspace,
        0,
        "starting a stopped container must not realize image work",
    );
    assert!(
        !moat_dir.exists(),
        "host shellHook must not create .nix-moat/ when starting a stopped container; expected: .nix-moat absent immediately after host devshell entry; actual: path exists at {moat_dir:?}"
    );
    let actual_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_eq!(
        actual_container_id, container_id,
        "starting a stopped container must preserve the container; expected container id: {container_id}; actual container id: {actual_container_id}"
    );
    let actual_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "stopped container must be running after host devshell entry; container: {}; expected running: true; actual running: {actual_running}",
        workspace.container
    );
    fs::write(workspace.project.join("e2e-server-release"), "")
        .expect("server release should be writable");
    let socket = workspace.socket();
    wait_for_server_ready(&workspace.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(moat_dir, &socket);

    let state_read = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "state-read",
        &["sh", "-c", "cat /nix-moat-e2e-state"],
        None,
    );
    assert_eq!(
        state_read.status, 0,
        "moat client should read container-local state after restart; expected: 0; actual: {:?}",
        state_read.status
    );
    wait_for_log_line(
        &workspace.container,
        "container-state-preserved",
        Duration::from_secs(30),
    );
}

fn apply_drift(workspace: &TestWorkspace, image_drift: &str) {
    let project = &workspace.project;
    let flake_path = project.join("flake.nix");
    let flake = fs::read_to_string(&flake_path)
        .unwrap_or_else(|error| panic!("failed to read fixture flake {flake_path:?}: {error}"));
    let old_hook = r#"export NIX_MOAT_E2E_MOAT_HOOK="moat-hook-ok""#;
    let new_hook = r#"export NIX_MOAT_E2E_MOAT_HOOK="moat-hook-drifted""#;
    let old_tool = r"printf 'moat-tool\n'";
    let new_tool = r"printf 'moat-tool-drifted\n'";
    let old_input = r#"    nix-moat.url = "path:./nix-moat";"#;
    let new_input = r#"    drift.url = "path:./drift-flake";
    nix-moat.url = "path:./nix-moat";"#;
    let drifted_flake = flake
        .replace(old_hook, new_hook)
        .replace(old_tool, new_tool)
        .replace(old_input, new_input);
    assert!(
        drifted_flake.contains(new_hook)
            && !drifted_flake.contains(old_hook)
            && drifted_flake.contains(new_tool)
            && !drifted_flake.contains(old_tool)
            && drifted_flake.contains(new_input),
        "precondition: fixture flake must contain the expected moat hook, package, and input snippets; expected to replace {old_hook:?}, {old_tool:?}, and {old_input:?}; actual flake: {flake:?}"
    );
    fs::write(&flake_path, drifted_flake).unwrap_or_else(|error| {
        panic!("failed to write drifted fixture flake {flake_path:?}: {error}")
    });

    let drift_flake_dir = project.join("drift-flake");
    fs::create_dir(&drift_flake_dir)
        .unwrap_or_else(|error| panic!("failed to create {drift_flake_dir:?}: {error}"));
    fs::write(
        drift_flake_dir.join("flake.nix"),
        "{ outputs = { self }: { }; }\n",
    )
    .expect("drift flake should be writable");

    let nix_moat_lib_path = project.join("nix-moat/lib/default.nix");
    let nix_moat_lib = fs::read_to_string(&nix_moat_lib_path).unwrap_or_else(|error| {
        panic!("failed to read nix-moat input {nix_moat_lib_path:?}: {error}")
    });
    let old_env = r#""SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt""#;
    let new_env = format!(
        "\"SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt\"\n            \"NIX_MOAT_E2E_IMAGE_DRIFT={image_drift}\""
    );
    let old_shell_hook = "shellHook = moatShellHook;";
    let new_shell_hook = "shellHook = \"export NIX_MOAT_E2E_INPUT_DRIFT=nix-moat-input-drifted\\n\" + moatShellHook;";
    let drifted_lib = nix_moat_lib
        .replace(old_env, &new_env)
        .replace(old_shell_hook, new_shell_hook);
    assert!(
        drifted_lib.contains(image_drift)
            && drifted_lib.contains(new_shell_hook)
            && !drifted_lib.contains(old_shell_hook),
        "precondition: nix-moat image and moatDevShell configuration must contain the expected snippets; expected to replace {old_env:?} with image drift {image_drift:?} and {old_shell_hook:?}; actual nix-moat input: {nix_moat_lib:?}"
    );
    fs::write(&nix_moat_lib_path, drifted_lib).unwrap_or_else(|error| {
        panic!("failed to write drifted nix-moat input {nix_moat_lib_path:?}: {error}")
    });

    run_git(
        project,
        &["add", "-A"],
        "git add for drift changes should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "drift fixture and nix-moat input"],
        "drift commit should succeed",
    );

    let lock_path = project.join("flake.lock");
    let old_lock = fs::read_to_string(&lock_path)
        .unwrap_or_else(|error| panic!("failed to read fixture lock {lock_path:?}: {error}"));
    let mut lock_command = Command::new("nix");
    lock_command.current_dir(project).args(["flake", "lock"]);
    run_ok(
        &mut lock_command,
        "fixture flake.lock should gain the drifted input after drift",
    );
    let new_lock = fs::read_to_string(&lock_path).unwrap_or_else(|error| {
        panic!("failed to read drifted fixture lock {lock_path:?}: {error}")
    });
    assert!(
        new_lock != old_lock && new_lock.contains("./drift-flake"),
        "precondition: drifting flake.lock must record the new input; expected lock different from {old_lock:?} and containing \"./drift-flake\"; actual: {new_lock:?}"
    );
    run_git(
        project,
        &["add", "flake.lock"],
        "git add for drifted flake.lock should succeed",
    );
    run_git(
        project,
        &["commit", "-q", "-m", "drift lock"],
        "drift lock commit should succeed",
    );
}

fn verify_changes_require_manual_teardown(
    workspace: &TestWorkspace,
    container_id: &str,
) -> DriftState {
    let previous_image_ref = expected_image_ref(&workspace.project);
    let old_image_name = podman_inspect(&workspace.container, "{{.ImageName}}");
    assert!(
        old_image_name.ends_with(&previous_image_ref),
        "precondition: existing container must use the current pinned image; expected ImageName ending with {previous_image_ref:?}; actual: {old_image_name:?}"
    );

    let image_drift = format!("drifted-{}", workspace.container);
    apply_drift(workspace, &image_drift);
    let new_image_ref = expected_image_ref(&workspace.project);
    let new_image_path = expected_image_output_path(&workspace.project);
    assert_ne!(
        previous_image_ref, new_image_ref,
        "precondition: drifting the image configuration must produce a new image tag; expected tag different from {previous_image_ref:?}; actual tag: {new_image_ref:?}"
    );
    workspace.track_image_cleanup(&new_image_ref, &new_image_path);
    assert!(
        !podman_image_loaded(&new_image_ref),
        "precondition: drifted image {new_image_ref:?} must not be loaded into Podman before host devshell re-entry; expected loaded: false; actual loaded: true"
    );
    assert!(
        !Path::new(&new_image_path).exists(),
        "precondition: drifted image output must not exist in the Nix store before host devshell re-entry; expected absent: {new_image_path:?}; actual: exists"
    );
    let state = DriftState {
        reference: new_image_ref,
        path: new_image_path,
        marker: image_drift,
    };

    verify_drift_reentry(workspace, container_id, &old_image_name, &state);
    verify_unchanged_after_drift(workspace, &state.marker);
    state
}

fn verify_drift_reentry(
    workspace: &TestWorkspace,
    container_id: &str,
    old_image_name: &str,
    state: &DriftState,
) {
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        HOST_SHELL,
        &["sh", "-c", "printf 'host-entry-after-drift\\n'"],
    );
    let output = run_ok(
        &mut command,
        "entering host devshell after fixture and image drift with an existing container should succeed",
    );
    assert_has_line(
        &output_text(&output.stdout),
        "host-entry-after-drift",
        "host devshell command should run after drift re-entry",
    );
    assert_podman_lifecycle(
        workspace,
        0,
        0,
        0,
        "drift re-entry with an existing container must skip image and container lifecycle work",
    );
    assert_nix_store_invocation_count(
        workspace,
        0,
        "drift re-entry with an existing container must not realize image work",
    );
    let actual_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_eq!(
        actual_container_id, container_id,
        "changing the moat devshell, flake.lock, image, and nix-moat input must not recreate the existing container; expected container id: {container_id}; actual container id: {actual_container_id}"
    );
    let actual_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "existing container must remain running after drift re-entry; container: {}; expected running: true; actual running: {actual_running}",
        workspace.container
    );
    let actual_image_name = podman_inspect(&workspace.container, "{{.ImageName}}");
    assert_eq!(
        actual_image_name, old_image_name,
        "existing container must keep its original image after drift re-entry; container: {}; expected ImageName: {old_image_name}; actual ImageName: {actual_image_name}",
        workspace.container
    );
    assert!(
        !podman_image_loaded(&state.reference),
        "drift re-entry with an existing container must not load the new image; expected loaded: false for {:?}; actual loaded: true; podman log: {:?}",
        state.reference,
        workspace.podman_log()
    );
    assert!(
        !Path::new(&state.path).exists(),
        "drift re-entry with an existing container must not build the new image; expected absent path: {:?}; actual: exists; nix-store log: {:?}",
        state.path,
        workspace.nix_store_log()
    );
}

fn verify_unchanged_after_drift(workspace: &TestWorkspace, image_drift: &str) {
    let invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "drift-before-teardown",
        &[
            "sh",
            "-c",
            r#"printf 'drift-hook=%s\n' "$NIX_MOAT_E2E_MOAT_HOOK"; printf 'image-drift=%s\n' "${NIX_MOAT_E2E_IMAGE_DRIFT:-missing}"; printf 'input-drift=%s\n' "${NIX_MOAT_E2E_INPUT_DRIFT:-missing}"; printf 'drift-tool='; moat-e2e-moat-tool"#,
        ],
        None,
    );
    assert_eq!(
        invocation.status, 0,
        "moat client should work against the unchanged container after drift; expected: 0; actual: {:?}",
        invocation.status
    );
    let logs = wait_for_log_line(
        &workspace.container,
        "drift-hook=moat-hook-ok",
        Duration::from_secs(30),
    );
    assert_has_line(
        &logs,
        "image-drift=missing",
        "existing container must keep its original image environment until manual teardown",
    );
    assert_has_line(
        &logs,
        "input-drift=missing",
        "existing container must keep its original nix-moat input environment until manual teardown",
    );
    assert_has_line(
        &logs,
        "drift-tool=moat-tool",
        "existing container must keep its original moat devshell packages until manual teardown",
    );
    assert_no_line(
        &logs,
        "drift-hook=moat-hook-drifted",
        "drift changes to the moat devshell must not take effect without manual teardown",
    );
    assert_no_line(
        &logs,
        &format!("image-drift={image_drift}"),
        "drift changes to the image must not take effect without manual teardown",
    );
    assert_no_line(
        &logs,
        "input-drift=nix-moat-input-drifted",
        "drift changes to the nix-moat input must not take effect without manual teardown",
    );
    assert_no_line(
        &logs,
        "drift-tool=moat-tool-drifted",
        "drift changes to the moat devshell packages must not take effect without manual teardown",
    );
}

fn verify_recreation(workspace: &TestWorkspace, old_container_id: &str, state: &DriftState) {
    let moat_dir = workspace.moat_dir();
    let teardown_sentinel = moat_dir.join("teardown-sentinel");
    fs::write(&teardown_sentinel, "keep-for-next-server\n")
        .expect("teardown sentinel should be writable");
    podman_ok(
        &["rm", "-f", &workspace.container],
        "manual podman rm -f teardown should succeed",
    );
    assert!(
        !container_exists(&workspace.container),
        "container must be removed after manual teardown; expected missing: {}; actual: container still exists",
        workspace.container
    );
    let socket = workspace.socket();
    assert!(
        socket.exists(),
        "manual teardown must leave .nix-moat/server.sock for the next server to replace; expected: {socket:?} exists; actual: missing"
    );
    assert!(
        teardown_sentinel.exists(),
        "manual teardown must leave .nix-moat/ for the next server; expected: {teardown_sentinel:?} exists; actual: missing"
    );
    let before_recreation = snapshot_tree(&moat_dir);
    fs::remove_file(workspace.project.join("e2e-server-release"))
        .expect("removing server release before recreation should succeed");

    verify_recreated_container_start(
        workspace,
        old_container_id,
        state,
        &moat_dir,
        &before_recreation,
    );

    fs::write(workspace.project.join("e2e-server-release"), "")
        .expect("server release should be writable");
    wait_for_server_ready(&workspace.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(&moat_dir, &socket);
    let sentinel_contents = fs::read_to_string(&teardown_sentinel).unwrap_or_else(|error| {
        panic!("failed to read teardown sentinel {teardown_sentinel:?}: {error}")
    });
    assert_eq!(
        sentinel_contents, "keep-for-next-server\n",
        "next moat server must reuse the teardown-left .nix-moat/ contents; path: {teardown_sentinel:?}; expected: \"keep-for-next-server\\n\"; actual: {sentinel_contents:?}"
    );

    verify_recreated_command(workspace, &state.marker);
}

fn verify_recreated_container_start(
    workspace: &TestWorkspace,
    old_container_id: &str,
    state: &DriftState,
    moat_dir: &Path,
    before_recreation: &[String],
) {
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &workspace.project,
        HOST_SHELL,
        &["sh", "-c", "printf 'recreated\\n'"],
    );
    let output = run_ok(
        &mut command,
        "entering host devshell after manual teardown should recreate the container",
    );
    assert_has_line(
        &output_text(&output.stdout),
        "recreated",
        "host devshell command should run after recreating the container",
    );
    assert_podman_lifecycle(
        workspace,
        1,
        1,
        1,
        "manual teardown and re-entry should realize, load, create, and start the fresh container",
    );
    assert_nix_store_invocation_count(
        workspace,
        1,
        "manual teardown and re-entry should realize the pinned image again",
    );
    assert!(
        Path::new(&state.path).exists(),
        "manual teardown and re-entry must realize the drifted image; expected path exists: {:?}; actual: missing",
        state.path
    );
    assert!(
        container_exists(&workspace.container),
        "host shellHook must create a new container after manual teardown; expected container exists: {}; actual: missing",
        workspace.container
    );
    let new_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "manual teardown and host re-entry must create a new container; expected id different from {old_container_id}; actual id: {new_container_id}"
    );
    let actual_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "recreated container must be running; container: {}; expected running: true; actual running: {actual_running}",
        workspace.container
    );
    assert_container_spec(&workspace.project, &workspace.container);
    assert!(
        podman_image_loaded(&state.reference),
        "recreated container's new pinned image must be loaded into Podman; expected loaded: true for {:?}; actual loaded: false",
        state.reference
    );
    let after_recreation = snapshot_tree(moat_dir);
    assert_eq!(
        after_recreation.as_slice(),
        before_recreation,
        "host shellHook must not modify .nix-moat/ when recreating a container; expected snapshot: {before_recreation:?}; actual snapshot: {after_recreation:?}"
    );
}

fn verify_recreated_command(workspace: &TestWorkspace, image_drift: &str) {
    let invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "recreated-command",
        &[
            "sh",
            "-c",
            r#"printf 'recreated-command\n'; printf 'drift-hook=%s\n' "$NIX_MOAT_E2E_MOAT_HOOK"; printf 'image-drift=%s\n' "${NIX_MOAT_E2E_IMAGE_DRIFT:-missing}"; printf 'input-drift=%s\n' "${NIX_MOAT_E2E_INPUT_DRIFT:-missing}"; printf 'drift-tool='; moat-e2e-moat-tool"#,
        ],
        None,
    );
    assert_eq!(
        invocation.status, 0,
        "moat client should work against recreated container; expected: 0; actual: {:?}",
        invocation.status
    );
    let logs = wait_for_log_line(
        &workspace.container,
        "recreated-command",
        Duration::from_secs(30),
    );
    assert_has_line(
        &logs,
        "recreated-command",
        "command should run through recreated container server",
    );
    assert_has_line(
        &logs,
        "drift-hook=moat-hook-drifted",
        "moat devshell changes must take effect after manual teardown and re-entry",
    );
    assert_has_line(
        &logs,
        &format!("image-drift={image_drift}"),
        "image changes must take effect after manual teardown and re-entry",
    );
    assert_has_line(
        &logs,
        "input-drift=nix-moat-input-drifted",
        "nix-moat input changes must take effect after manual teardown and re-entry",
    );
    assert_has_line(
        &logs,
        "drift-tool=moat-tool-drifted",
        "moat devshell package changes must take effect after manual teardown and re-entry",
    );
}

fn verify_separate_project_roots(workspace: &TestWorkspace) {
    let main_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    let secondary = SecondaryProject::new(workspace, "secondary-project");
    assert_ne!(
        secondary.container, workspace.container,
        "separate project roots must produce separate container names; actual: both are {}",
        workspace.container
    );
    assert!(
        !container_exists(&secondary.container),
        "precondition: secondary project should not start with a pre-existing container; expected missing: {}; actual: container exists",
        secondary.container
    );

    verify_secondary_project_first_entry(workspace, &secondary, &main_container_id);

    let socket = secondary.socket();
    wait_for_server_ready(&secondary.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(&secondary.moat_dir(), &socket);

    verify_separate_project_commands(workspace, &secondary, &main_container_id);

    let secondary_container = secondary.container.clone();
    drop(secondary);
    assert!(
        !container_exists(&secondary_container),
        "dropping the secondary project must remove its container; expected missing: {secondary_container}; actual: container exists"
    );
}

fn verify_secondary_project_first_entry(
    workspace: &TestWorkspace,
    secondary: &SecondaryProject,
    main_container_id: &str,
) {
    workspace.reset_tool_logs();
    let mut command = nix_develop(
        workspace,
        &secondary.project,
        HOST_SHELL,
        &[
            "sh",
            "-c",
            r#"printf 'secondary-root=%s\n' "$NIX_MOAT_PROJECT_ROOT""#,
        ],
    );
    let output = run_ok(
        &mut command,
        "entering host devshell for a separate project root should create its own container",
    );
    assert_has_line(
        &output_text(&output.stdout),
        &format!("secondary-root={}", path_text(&secondary.project)),
        "secondary host devshell must export its own canonical project root",
    );
    assert_podman_lifecycle(
        workspace,
        1,
        1,
        1,
        "creating a separate project's first container should load the pinned image, create one container, and start it once",
    );
    assert_nix_store_invocation_count(
        workspace,
        1,
        "creating a separate project's first container should realize the pinned image",
    );
    assert!(
        container_exists(&secondary.container),
        "separate project root must have its own container; expected exists: {}; actual: missing",
        secondary.container
    );
    let secondary_container_id = podman_inspect(&secondary.container, "{{.Id}}");
    assert_ne!(
        secondary_container_id, main_container_id,
        "separate project roots must receive different containers; expected id different from main container {main_container_id}; actual: {secondary_container_id}"
    );
    let actual_running = podman_inspect(&secondary.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "secondary project container must be running; container: {}; expected running: true; actual running: {actual_running}",
        secondary.container
    );
    assert_container_spec(&secondary.project, &secondary.container);
}

fn verify_separate_project_commands(
    workspace: &TestWorkspace,
    secondary: &SecondaryProject,
    main_container_id: &str,
) {
    let secondary_invocation = run_moat_in_host_shell(
        workspace,
        &secondary.project,
        "secondary-command",
        &["sh", "-c", "printf 'secondary-command-output\\n'"],
        None,
    );
    assert_eq!(
        secondary_invocation.status, 0,
        "moat client should work in separate project root; expected: 0; actual: {:?}",
        secondary_invocation.status
    );
    let secondary_logs = wait_for_log_line(
        &secondary.container,
        "secondary-command-output",
        Duration::from_secs(30),
    );
    assert_has_line(
        &secondary_logs,
        "secondary-command-output",
        "separate project command should run in its own container",
    );
    let main_logs = podman_logs(&workspace.container);
    assert_no_line(
        &main_logs,
        "secondary-command-output",
        "separate project command must not appear in the other project's container logs",
    );

    let actual_main_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_eq!(
        actual_main_id, main_container_id,
        "running a separate project must not replace the main project's container; expected id: {main_container_id}; actual id: {actual_main_id}"
    );
    let actual_running = podman_inspect(&workspace.container, "{{.State.Running}}");
    assert_eq!(
        actual_running, "true",
        "main project container must remain running while separate project runs; container: {}; expected running: true; actual running: {actual_running}",
        workspace.container
    );
    let main_invocation = run_moat_in_host_shell(
        workspace,
        &workspace.project,
        "main-after-secondary",
        &["sh", "-c", "printf 'main-still-works\\n'"],
        None,
    );
    assert_eq!(
        main_invocation.status, 0,
        "moat client should still work in the main project after running a separate project; expected: 0; actual: {:?}",
        main_invocation.status
    );
    let main_logs = wait_for_log_line(
        &workspace.container,
        "main-still-works",
        Duration::from_secs(30),
    );
    assert_has_line(
        &main_logs,
        "main-still-works",
        "main project command should run after a separate project runs",
    );
}

#[test]
#[ignore = "requires Nix, Git, sha256sum, and a working rootless Podman; run with `cargo test --test podman_e2e -- --ignored --nocapture`"]
fn rootless_podman_end_to_end_moat_flow() {
    check_prerequisites();
    let workspace = TestWorkspace::new();
    materialize_fixture(&workspace.project);

    assert!(
        !container_exists(&workspace.container),
        "disposable project should not start with a pre-existing container; unexpected container: {}",
        workspace.container
    );
    assert!(
        !workspace.moat_dir().exists(),
        "disposable project should not start with .nix-moat/; expected absent: {:?}",
        workspace.moat_dir()
    );

    // The calls below are one end-to-end workflow: create the fixture
    // container and server, exercise forwarding and queueing, then cover
    // container reuse, restart with state preservation, drift requiring
    // manual teardown, recreation, and separate project roots.
    let container_id = verify_first_host_entry(&workspace);
    verify_failing_command(&workspace);
    verify_stdin_is_dev_null(&workspace);
    verify_argv_is_not_shell_interpreted(&workspace);
    verify_sequential_queue(&workspace);
    verify_reuse_and_restart(&workspace, &container_id);
    let drift = verify_changes_require_manual_teardown(&workspace, &container_id);
    verify_recreation(&workspace, &container_id, &drift);
    verify_separate_project_roots(&workspace);
}
