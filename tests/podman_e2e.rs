//! Explicit rootless Podman end-to-end check for the complete moat flow.
//!
//! This test is ignored by default because it requires real Nix, Git, and a
//! working rootless Podman installation. Run it explicitly with:
//!
//! ```sh
//! cargo test --test podman_e2e -- --ignored --nocapture
//! ```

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
                    return Self {
                        root,
                        project,
                        container,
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
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["rm", "-f", &self.container])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.root);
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

fn materialize_project(workspace: &TestWorkspace) {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture = repository.join("tests/e2e/fixture/flake.nix");
    fs::copy(&fixture, workspace.project.join("flake.nix"))
        .unwrap_or_else(|error| panic!("failed to copy fixture flake {fixture:?}: {error}"));
    fs::write(
        workspace.project.join(".gitignore"),
        "e2e-server-gate\ne2e-server-release\n",
    )
    .expect("fixture .gitignore should be writable");

    let nix_moat_dir = workspace.project.join("nix-moat");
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

    run_git(workspace, &["init", "-q"], "git init should succeed");
    run_git(
        workspace,
        &["config", "user.email", "e2e@example.invalid"],
        "git config user.email should succeed",
    );
    run_git(
        workspace,
        &["config", "user.name", "nix-moat e2e"],
        "git config user.name should succeed",
    );
    run_git(
        workspace,
        &["add", "-A"],
        "git add for fixture files should succeed",
    );
    run_git(
        workspace,
        &["commit", "-q", "-m", "fixture"],
        "initial fixture commit should succeed",
    );

    let mut lock_command = Command::new("nix");
    lock_command
        .current_dir(&workspace.project)
        .args(["flake", "lock"]);
    run_ok(
        &mut lock_command,
        "fixture flake.lock should be generated from the local nix-moat input",
    );
    run_git(
        workspace,
        &["add", "flake.lock"],
        "git add for fixture flake.lock should succeed",
    );
    run_git(
        workspace,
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

fn run_git(workspace: &TestWorkspace, args: &[&str], context: &str) -> Output {
    let mut command = Command::new("git");
    command.current_dir(&workspace.project).args(args);
    run_ok(&mut command, context)
}

fn nix_develop(project: &Path, shell: &str, command_args: &[&str]) -> Command {
    let mut command = Command::new("nix");
    command
        .current_dir(project)
        .arg("develop")
        .arg(format!(".#{shell}"))
        .arg("--command")
        .args(command_args);
    command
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
    let mut command = nix_develop(&workspace.project, HOST_SHELL, &["sh", "-c", &script]);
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
    let child = Command::new("nix")
        .current_dir(&workspace.project)
        .args(["develop", ".#host", "--command", "moat"])
        .args(moat_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("background host moat invocation should spawn");
    BackgroundChild(Some(child))
}

fn assert_container_spec(workspace: &TestWorkspace) {
    let container = &workspace.container;
    let project = path_text(&workspace.project);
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
        project,
        "container working directory must be the canonical project root; container: {container}"
    );
    let mounts = podman_inspect(
        container,
        "{{range .Mounts}}{{.Type}}|{{.Source}}|{{.Destination}}|{{.RW}}{{end}}",
    );
    assert_eq!(
        mounts,
        format!("bind|{project}|{project}|true"),
        "container must mount only the project root read-write at the same absolute path; container: {container}; expected: bind|{project}|{project}|true; actual: {mounts:?}"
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
    let mut eval_command = Command::new("nix");
    eval_command.current_dir(&workspace.project).args([
        "eval",
        "--raw",
        ".#packages.x86_64-linux.image.imageTag",
    ]);
    let expected_tag_output = run_ok(
        &mut eval_command,
        "fixture pinned image tag should be evaluable",
    );
    let expected_image_suffix = format!("nix-moat:{}", output_text(&expected_tag_output.stdout));
    assert!(
        image_name.ends_with(&expected_image_suffix),
        "container must use the fixture's pinned nix-moat image; container: {container}; expected ImageName ending with {expected_image_suffix:?}; actual: {image_name:?}"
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
    let mut command = nix_develop(&workspace.project, HOST_SHELL, &["sh", "-c", host_script]);
    let output = run_ok_with_timeout(
        &mut command,
        SERVER_READY_TIMEOUT,
        "entering fixture host devshell with no pre-existing container should succeed without waiting for server readiness",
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
    let container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_eq!(
        podman_inspect(&workspace.container, "{{.State.Running}}"),
        "true",
        "newly created moat container must be running; container: {}",
        workspace.container
    );
    assert_container_spec(workspace);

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
    container_id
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
    let invocation =
        run_moat_in_host_shell(workspace, "failing", &["sh", "-c", child_script], None);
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

    let host_script = "printf 'host-hook=%s\\n' \"$NIX_MOAT_E2E_HOST_HOOK\"";
    let mut command = nix_develop(&workspace.project, HOST_SHELL, &["sh", "-c", host_script]);
    let output = run_ok(
        &mut command,
        "entering host devshell with a running container should succeed",
    );
    assert_has_line(
        &output_text(&output.stdout),
        "host-hook=host-hook-ok",
        "hostShellHook should still run when reusing a running container",
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.Id}}"),
        container_id,
        "re-entering host devshell with a running container must reuse it; expected container id: {container_id}"
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.State.Running}}"),
        "true",
        "reused container must remain running; container: {}",
        workspace.container
    );
    let after_reuse = snapshot_tree(&moat_dir);
    assert_eq!(
        after_reuse, before_reuse,
        "host shellHook must not create or modify anything in .nix-moat/ when reusing a running container; expected snapshot: {before_reuse:?}; actual snapshot: {after_reuse:?}"
    );

    podman_ok(
        &["stop", "--time", "2", &workspace.container],
        "stopping the moat container should succeed",
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.State.Running}}"),
        "false",
        "container should be stopped before testing restart; container: {}",
        workspace.container
    );
    fs::remove_dir_all(&moat_dir).expect("removing .nix-moat/ while stopped should succeed");
    fs::remove_file(workspace.project.join("e2e-server-release"))
        .expect("removing server release before restart should succeed");

    let mut command = nix_develop(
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
    assert!(
        !moat_dir.exists(),
        "host shellHook must not create .nix-moat/ when starting a stopped container; expected: .nix-moat absent immediately after host devshell entry; actual: path exists at {moat_dir:?}"
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.Id}}"),
        container_id,
        "starting a stopped container must preserve the container; expected container id: {container_id}"
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.State.Running}}"),
        "true",
        "stopped container must be running after host devshell entry; container: {}",
        workspace.container
    );
    fs::write(workspace.project.join("e2e-server-release"), "")
        .expect("server release should be writable");
    let socket = workspace.socket();
    wait_for_server_ready(&workspace.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(&moat_dir, &socket);
}

fn verify_recreation(workspace: &TestWorkspace, old_container_id: &str) {
    podman_ok(
        &["rm", "-f", &workspace.container],
        "manual podman rm -f teardown should succeed",
    );
    assert!(
        !container_exists(&workspace.container),
        "container must be removed after manual teardown; expected missing: {}",
        workspace.container
    );
    let moat_dir = workspace.moat_dir();
    let socket = workspace.socket();
    assert!(
        socket.exists(),
        "manual teardown must leave .nix-moat/server.sock for the next server to replace; expected: {socket:?} exists"
    );
    let before_recreation = snapshot_tree(&moat_dir);
    fs::remove_file(workspace.project.join("e2e-server-release"))
        .expect("removing server release before recreation should succeed");

    let mut command = nix_develop(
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
    assert!(
        container_exists(&workspace.container),
        "host shellHook must create a new container after manual teardown; expected container exists: {}",
        workspace.container
    );
    let new_container_id = podman_inspect(&workspace.container, "{{.Id}}");
    assert_ne!(
        new_container_id, old_container_id,
        "manual teardown and host re-entry must create a new container; expected: id different from {old_container_id}; actual: {new_container_id}"
    );
    assert_eq!(
        podman_inspect(&workspace.container, "{{.State.Running}}"),
        "true",
        "recreated container must be running; container: {}",
        workspace.container
    );
    let after_recreation = snapshot_tree(&moat_dir);
    assert_eq!(
        after_recreation, before_recreation,
        "host shellHook must not modify .nix-moat/ when recreating a container; expected snapshot: {before_recreation:?}; actual snapshot: {after_recreation:?}"
    );

    fs::write(workspace.project.join("e2e-server-release"), "")
        .expect("server release should be writable");
    wait_for_server_ready(&workspace.container, &socket, SERVER_READY_TIMEOUT);
    assert_server_created_files(&moat_dir, &socket);
    let invocation = run_moat_in_host_shell(
        workspace,
        "recreated-command",
        &["sh", "-c", "printf 'recreated-command\\n'"],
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
}

#[test]
#[ignore = "requires Nix, Git, sha256sum, and a working rootless Podman; run with `cargo test --test podman_e2e -- --ignored --nocapture`"]
fn rootless_podman_end_to_end_moat_flow() {
    check_prerequisites();
    let workspace = TestWorkspace::new();
    materialize_project(&workspace);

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
    // container reuse, restart, and manual teardown/recreation.
    let container_id = verify_first_host_entry(&workspace);
    verify_failing_command(&workspace);
    verify_stdin_is_dev_null(&workspace);
    verify_argv_is_not_shell_interpreted(&workspace);
    verify_sequential_queue(&workspace);
    verify_reuse_and_restart(&workspace, &container_id);
    verify_recreation(&workspace, &container_id);
}
