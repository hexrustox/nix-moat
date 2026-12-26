//! Integration tests for the compiled `moat` client and `moat-server` over Unix sockets.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[expect(
    dead_code,
    reason = "tests/common is shared across integration test crates that each use a subset"
)]
mod common;

use common::{SERVER_READY_FRAME, STARTUP_SOCKET_PATH};

const CLIENT_BIN: &str = env!("CARGO_BIN_EXE_moat");
const SERVER_BIN: &str = env!("CARGO_BIN_EXE_moat-server");

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new() -> Self {
        static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);

        let base = env::temp_dir();
        for _ in 0..1_000 {
            let id = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("nix-moat-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, Permissions::from_mode(0o700))
                        .expect("test workspace should be chmod-able");
                    return Self { path };
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    panic!("failed to create test workspace under {base:?}: {error}");
                }
            }
        }
        panic!("failed to create unique test workspace under {base:?}");
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn project_root(&self) -> PathBuf {
        let root = self.path.join("project");
        fs::create_dir(&root).expect("test project root should be creatable");
        root
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Server {
    child: Child,
    socket: PathBuf,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

impl Server {
    fn start(root: &Path) -> Self {
        Self::start_with(root, &[], Stdio::null())
    }

    fn start_with(root: &Path, envs: &[(&str, &str)], stdin: Stdio) -> Self {
        let mut server = Self::spawn_with(root, envs, stdin);
        server.wait_until_ready();
        server
    }

    fn spawn_with(root: &Path, envs: &[(&str, &str)], stdin: Stdio) -> Self {
        static NEXT_SERVER: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT_SERVER.fetch_add(1, Ordering::Relaxed);
        let log_dir = root.parent().expect("project root should have a parent");
        let stdout_log = log_dir.join(format!("server-{serial}.stdout"));
        let stderr_log = log_dir.join(format!("server-{serial}.stderr"));

        let mut command = Command::new(SERVER_BIN);
        command
            .current_dir(root)
            .stdin(stdin)
            .stdout(Stdio::from(
                File::create(&stdout_log).expect("server stdout log should be creatable"),
            ))
            .stderr(Stdio::from(
                File::create(&stderr_log).expect("server stderr log should be creatable"),
            ));
        for (key, value) in envs {
            command.env(key, value);
        }
        let child = command.spawn().expect("moat-server should spawn");

        Self {
            child,
            socket: root.join(".nix-moat/server.sock"),
            stdout_log,
            stderr_log,
        }
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let absolute_socket_fits = self.socket.as_os_str().as_bytes().len() < 108;
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .expect("server status should be readable")
            {
                panic!(
                    "moat-server exited before becoming ready with {status}; stderr: {:?}",
                    self.stderr_text()
                );
            }

            if absolute_socket_fits {
                match UnixStream::connect(&self.socket) {
                    Ok(mut probe) => {
                        let _ = probe.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = probe.shutdown(Shutdown::Write);
                        let mut byte = [0_u8; 1];
                        if let Ok(0) = probe.read(&mut byte) {
                            return;
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => {
                        panic!(
                            "unexpected connect error while waiting for server at {:?}: {error}",
                            self.socket
                        );
                    }
                }
            } else if let Ok(metadata) = fs::symlink_metadata(&self.socket)
                && metadata.file_type().is_socket()
                && metadata.permissions().mode() & 0o777 == 0o600
            {
                return;
            }

            assert!(
                Instant::now() < deadline,
                "moat-server did not become ready at {:?}; stderr: {:?}",
                self.socket,
                self.stderr_text()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn stdout_bytes(&self) -> Vec<u8> {
        fs::read(&self.stdout_log).unwrap_or_else(|error| {
            panic!(
                "failed to read server stdout log {:?}: {error}",
                self.stdout_log
            )
        })
    }

    fn stderr_bytes(&self) -> Vec<u8> {
        fs::read(&self.stderr_log).unwrap_or_else(|error| {
            panic!(
                "failed to read server stderr log {:?}: {error}",
                self.stderr_log
            )
        })
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_bytes()).into_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn client(root: &Path) -> Command {
    let mut command = Command::new(CLIENT_BIN);
    command.env("NIX_MOAT_PROJECT_ROOT", root);
    command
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

fn write_script(directory: &Path, name: &str, body: &str) -> PathBuf {
    let path = directory.join(name);
    let script = format!("#!{}\n{body}\n", shell_path().display());
    fs::write(&path, script)
        .unwrap_or_else(|error| panic!("failed to write script {path:?}: {error}"));
    fs::set_permissions(&path, Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("failed to make script executable {path:?}: {error}"));
    path
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_exit_code(output: &Output, expected: i32, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{context}; expected: exit status {expected}; actual: {:?}, stdout: {:?}, stderr: {:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_empty_stdout(output: &Output, context: &str) {
    assert!(
        output.stdout.is_empty(),
        "{context}; expected: empty stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_contains(haystack: &[u8], needle: &str, context: &str) {
    let needle = needle.as_bytes();
    assert!(
        haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "{context}; expected to contain {needle:?}; actual bytes: {:?}",
        String::from_utf8_lossy(haystack)
    );
}

fn assert_not_contains(haystack: &[u8], needle: &str, context: &str) {
    let needle = needle.as_bytes();
    assert!(
        !haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "{context}; expected not to contain {needle:?}; actual bytes: {:?}",
        String::from_utf8_lossy(haystack)
    );
}

fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn encode_request<I, T>(arguments: I) -> Vec<u8>
where
    I: IntoIterator<Item = T>,
    T: AsRef<[u8]>,
{
    let arguments: Vec<T> = arguments.into_iter().collect();
    let count = u32::try_from(arguments.len()).expect("test argv count should fit in u32");
    let mut request = count.to_le_bytes().to_vec();
    for argument in &arguments {
        let bytes = argument.as_ref();
        let length = u32::try_from(bytes.len()).expect("test argument length should fit in u32");
        request.extend_from_slice(&length.to_le_bytes());
        request.extend_from_slice(bytes);
    }
    request
}

fn raw_exchange(root: &Path, request: &[u8]) -> Vec<u8> {
    let socket = root.join(".nix-moat/server.sock");
    let mut stream = UnixStream::connect(&socket)
        .unwrap_or_else(|error| panic!("failed to connect to server socket {socket:?}: {error}"));
    stream
        .write_all(request)
        .unwrap_or_else(|error| panic!("failed to write raw request {request:?}: {error}"));
    stream
        .shutdown(Shutdown::Write)
        .unwrap_or_else(|error| panic!("failed to half-close raw connection: {error}"));
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .unwrap_or_else(|error| panic!("failed to read raw response: {error}"));
    response
}

fn accept_with_deadline(listener: &UnixListener, context: &str) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("dummy listener should become nonblocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _address)) => return stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let timed_out = Instant::now() >= deadline;
                assert!(
                    !timed_out,
                    "{context}; expected client connection within 10s; actual: timed out"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{context}; dummy listener failed to accept client: {error}"),
        }
    }
}

fn wait_for_path(path: &Path, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if path.exists() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected path to appear: {path:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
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
fn server_creates_private_moat_directory_gitignore_and_socket() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let root_gitignore = root.join(".gitignore");
    fs::write(&root_gitignore, "keep-root-gitignore\n")
        .expect("test root .gitignore should be writable");

    let server = Server::start(&root);

    let moat_dir = root.join(".nix-moat");
    let metadata = fs::symlink_metadata(&moat_dir)
        .unwrap_or_else(|error| panic!("expected .nix-moat at {moat_dir:?}: {error}"));
    assert!(
        metadata.is_dir(),
        "expected .nix-moat to be a directory; path: {moat_dir:?}"
    );
    assert_mode(&moat_dir, 0o700, "moat directory must be private");

    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect("server should create .nix-moat/.gitignore");
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "expected .nix-moat/.gitignore to contain a '*' line; actual: {gitignore:?}"
    );

    let socket_metadata = fs::symlink_metadata(&server.socket)
        .unwrap_or_else(|error| panic!("expected socket at {:?}: {error}", server.socket));
    assert!(
        std::os::unix::fs::FileTypeExt::is_socket(&socket_metadata.file_type()),
        "expected {:?} to be a Unix socket; actual file type: {:?}",
        server.socket,
        socket_metadata.file_type()
    );
    assert_mode(&server.socket, 0o600, "server socket must be private");

    let actual_root_gitignore =
        fs::read_to_string(&root_gitignore).expect("root .gitignore should remain readable");
    let expected_root_gitignore = "keep-root-gitignore\n";
    assert_eq!(
        actual_root_gitignore, expected_root_gitignore,
        "server must not modify the project root .gitignore; path: {root_gitignore:?}; expected: {expected_root_gitignore:?}; actual: {actual_root_gitignore:?}"
    );
    assert!(
        server.stderr_text().is_empty(),
        "empty readiness connections should not log errors; actual stderr: {:?}",
        server.stderr_text()
    );
}

#[test]
fn server_sends_framed_ready_after_binding_and_securing_command_socket() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat");
    let startup_socket = root.join(STARTUP_SOCKET_PATH);
    let listener =
        UnixListener::bind(&startup_socket).expect("test should bind startup handshake socket");

    let server = Server::spawn_with(&root, &[], Stdio::null());
    let mut stream = accept_with_deadline(
        &listener,
        "input: server startup handshake; expected: server connects to startup socket",
    );
    let socket_metadata = fs::symlink_metadata(&server.socket).unwrap_or_else(|error| {
        panic!(
            "input: server sends startup handshake; expected command socket {:?} to exist; actual error: {error}",
            server.socket
        )
    });
    assert!(
        std::os::unix::fs::FileTypeExt::is_socket(&socket_metadata.file_type()),
        "input: server startup handshake; expected command socket {:?} to be a Unix socket; actual file type: {:?}",
        server.socket,
        socket_metadata.file_type()
    );
    assert_mode(
        &server.socket,
        0o600,
        "input: server startup handshake; expected command socket secured before handshake",
    );

    let mut frame = Vec::new();
    stream
        .read_to_end(&mut frame)
        .expect("input: accepted startup connection; expected: readable server-ready frame");

    assert_eq!(
        frame, SERVER_READY_FRAME,
        "input: server ready startup frame; expected bytes: {SERVER_READY_FRAME:?}; actual: {frame:?}"
    );
}

#[test]
fn server_starts_when_startup_handshake_connect_is_undeliverable() {
    for (label, create_stale_socket) in [("missing listener", false), ("stale socket", true)] {
        let workspace = TempWorkspace::new();
        let root = workspace.project_root();
        if create_stale_socket {
            let moat_dir = root.join(".nix-moat");
            fs::create_dir(&moat_dir).unwrap_or_else(|error| {
                panic!("input: {label}; expected: .nix-moat to be creatable; actual error: {error}")
            });
            let listener =
                UnixListener::bind(root.join(STARTUP_SOCKET_PATH)).unwrap_or_else(|error| {
                    panic!(
                        "input: {label}; expected: stale socket bind success; actual error: {error}"
                    )
                });
            drop(listener);
        }
        let script = write_script(
            &root,
            "after-undeliverable-startup-handshake",
            "printf 'served\\n'",
        );
        let server = Server::start(&root);

        let output = client(&root)
            .arg(&script)
            .output()
            .expect("moat client should run");

        let context =
            format!("input: {label} startup handshake connect; expected: server starts and serves");
        assert_success(&output, &context);
        let stdout = server.stdout_bytes();
        assert_contains(
            &stdout,
            "served\n",
            &format!("{context}; expected command output"),
        );
    }
}

#[test]
fn client_without_command_reports_clap_usage_error_and_exits_two() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root).output().expect("moat client should run");

    let context = "input: no command";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error:",
        &format!("{context}; expected: clap error prefix"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_contains(
        &output.stderr,
        "For more information, try '--help'.",
        &format!("{context}; expected: clap help hint"),
    );
    assert_not_contains(
        &output.stderr,
        "moat: invalid invocation",
        &format!("{context}; expected: no structured invocation diagnostic"),
    );
}

#[test]
fn client_rejects_unknown_option_before_command_with_clap_usage_and_exits_two() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .arg("--not-a-client-option")
        .output()
        .expect("moat client should run");

    let context = "input: unknown client option --not-a-client-option";
    assert_exit_code(&output, 2, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "error: unexpected argument '--not-a-client-option' found",
        &format!("{context}; expected: clap unknown-argument error"),
    );
    assert_contains(
        &output.stderr,
        "Usage: moat",
        &format!("{context}; expected: clap usage line"),
    );
    assert_not_contains(
        &output.stderr,
        "moat: ",
        &format!("{context}; expected: no structured runtime diagnostic"),
    );
}

#[test]
fn client_help_describes_the_client_and_exits_zero() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .env_remove("NIX_MOAT_PROJECT_ROOT")
        .arg("--help")
        .output()
        .expect("moat client should run");

    let context = "input: --help before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &output.stdout,
        "Forward commands to the project's moat server",
        &format!("{context}; expected: client description"),
    );
    assert_contains(
        &output.stdout,
        "Usage: moat",
        &format!("{context}; expected: client usage line"),
    );
    assert_contains(
        &output.stdout,
        "--help",
        &format!("{context}; expected: client help option"),
    );
    assert_contains(
        &output.stdout,
        "--version",
        &format!("{context}; expected: client version option"),
    );
}

#[test]
fn client_version_reports_client_version_and_exits_zero() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .env_remove("NIX_MOAT_PROJECT_ROOT")
        .arg("--version")
        .output()
        .expect("moat client should run");

    let context = "input: --version before any command";
    assert_success(&output, context);
    assert!(
        output.stderr.is_empty(),
        "{context}; expected: empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8_lossy(&output.stdout);
    let expected = format!("moat {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(
        actual, expected,
        "{context}; expected: {expected:?}; actual: {actual:?}"
    );
}

#[test]
fn client_without_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .env_remove("NIX_MOAT_PROJECT_ROOT")
        .arg("anything")
        .output()
        .expect("moat client should run");

    let context = "input: missing NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable NIX_MOAT_PROJECT_ROOT: value is not set\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_empty_project_root_reports_invalid_environment_variable_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .env("NIX_MOAT_PROJECT_ROOT", "")
        .arg("anything")
        .output()
        .expect("moat client should run");

    let context = "input: empty NIX_MOAT_PROJECT_ROOT";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: invalid environment variable NIX_MOAT_PROJECT_ROOT: value is empty\n",
            "moat: hint: enter the host devshell\n",
        )
        .as_bytes(),
        "{context}; expected: structured diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_with_nonexistent_project_root_reports_chdir_failure_and_exits_one() {
    let workspace = TempWorkspace::new();
    let missing_root = workspace.path().join("does-not-exist");

    let output = client(&missing_root)
        .arg("anything")
        .output()
        .expect("moat client should run");

    let context = format!("input: nonexistent project root {missing_root:?}");
    assert_exit_code(&output, 1, &context);
    assert_empty_stdout(&output, &context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        missing_root.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected: {expected:?}; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_without_server_reports_socket_failure_with_moat_devshell_hint_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let output = client(&root)
        .arg("anything")
        .output()
        .expect("moat client should run");

    let context = "input: no listening server";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        concat!(
            "moat: cannot connect to socket '.nix-moat/server.sock': No such file or directory (os error 2)\n",
            "moat: hint: start the moat devshell to launch the server\n",
        )
        .as_bytes(),
        "{context}; expected: structured socket diagnostic with moat devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_delivers_command_and_exits_zero_when_child_exits_nonzero() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "fail-command",
        "printf 'child-out\\n'\nprintf 'child-err\\n' >&2\nexit 7",
    );
    let server = Server::start(&root);

    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        "moat must exit 0 after delivery even if child fails",
    );
    assert!(
        output.stdout.is_empty(),
        "client must not forward child stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "successful client must not print child stderr or diagnostics; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stdout_bytes(),
        "child-out\n",
        "child stdout must be inherited by the server",
    );
    assert_contains(
        &server.stderr_bytes(),
        "child-err\n",
        "child stderr must be inherited by the server",
    );
    assert_contains(
        &server.stderr_bytes(),
        "exit status: 7",
        "server must log the child's exit status",
    );
    assert_contains(
        &server.stderr_bytes(),
        "command:",
        "server must log the requested command line",
    );
}

#[test]
fn client_forwards_option_like_arguments_from_command_onward_verbatim() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "dump-args",
        "for arg do\n  printf '%s\\n' \"$arg\"\n done",
    );
    let server = Server::start(&root);

    let forwarded = [
        "--env",
        "MOAT_TEST_VALUE=child",
        "--cwd",
        "/tmp",
        "--help",
        "--version",
        "--",
        "-x",
    ];
    let output = client(&root)
        .arg(&script)
        .args(forwarded)
        .output()
        .expect("moat client should run");

    let context = "input: option-like arguments after command";
    assert_success(&output, context);
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{context}; expected: client prints neither child output nor diagnostics; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = format!("{}\n", forwarded.join("\n"));
    let actual = server.stdout_bytes();
    assert_eq!(
        actual,
        expected.as_bytes(),
        "{context}; expected: server stdout {expected:?}; actual: {:?}",
        String::from_utf8_lossy(&actual)
    );
}

#[test]
fn client_accepts_double_dash_before_command_starting_with_hyphen() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    write_script(&root, "-dash-command", "printf 'dash-ran\\n'");
    let path = {
        let existing = env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![root.clone()];
        paths.extend(env::split_paths(&existing));
        env::join_paths(paths)
            .expect("test PATH should join")
            .to_string_lossy()
            .into_owned()
    };
    let server = Server::start_with(&root, &[("PATH", &path)], Stdio::null());

    let output = client(&root)
        .arg("--")
        .arg("-dash-command")
        .arg("--help")
        .output()
        .expect("moat client should run");

    let context = "input: -- -dash-command --help";
    assert_success(&output, context);
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{context}; expected: client prints neither child output nor diagnostics; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stdout_bytes(),
        "dash-ran\n",
        &format!("{context}; expected: forwarded command to run"),
    );
    assert_contains(
        &server.stderr_bytes(),
        "command: -dash-command --help",
        &format!("{context}; expected: server to receive command and trailing option verbatim"),
    );
}

#[test]
fn server_passes_arguments_directly_without_shell_and_preserves_non_utf8_bytes() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "dump-args",
        "for arg do\n  printf '%s' \"$arg\"\n  printf '\\000'\n done",
    );
    let server = Server::start(&root);

    let arguments = vec![
        OsString::from("two words"),
        OsString::from("$MOAT_TEST_ENV"),
        OsString::from("*.rs"),
        OsString::from("; echo injected"),
        OsString::new(),
        OsString::from_vec(vec![0xff, 0xfe, b'a']),
    ];
    let mut command_args = Vec::with_capacity(arguments.len() + 1);
    command_args.push(script.into_os_string());
    command_args.extend(arguments.iter().cloned());

    let output = client(&root)
        .args(&command_args)
        .output()
        .expect("moat client should run");

    assert_success(&output, "moat must deliver literal arguments");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "client must not print child output or errors; stdout: {:?}, stderr: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let mut expected = Vec::new();
    for argument in &arguments {
        expected.extend_from_slice(argument.as_encoded_bytes());
        expected.push(0);
    }
    let actual = server.stdout_bytes();
    assert_eq!(
        actual, expected,
        "server must pass literal raw argument bytes without shell parsing; expected: {expected:?}; actual: {actual:?}"
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "two words",
        "server command log must include forwarded argument text",
    );
    assert_contains(
        &server_stderr,
        "dump-args",
        "server command log must include the command path",
    );
}

#[test]
fn command_inherits_server_working_directory_and_environment_and_ignores_client_cwd() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "inspect-environment",
        "pwd -P\nprintf '%s\\n' \"$MOAT_TEST_SERVER_ENV\"",
    );
    let server = Server::start_with(
        &root,
        &[("MOAT_TEST_SERVER_ENV", "from-server")],
        Stdio::null(),
    );

    let output = client(&root)
        .current_dir(workspace.path())
        .env("MOAT_TEST_SERVER_ENV", "from-client")
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        "client must chdir to NIX_MOAT_PROJECT_ROOT and deliver",
    );
    let canonical_root = fs::canonicalize(&root).expect("project root should canonicalize");
    let expected = format!("{}\nfrom-server\n", canonical_root.display());
    let actual = server.stdout_bytes();
    assert_eq!(
        actual,
        expected.as_bytes(),
        "child must inherit server cwd and env, not client's; expected: {expected:?}; actual: {:?}",
        String::from_utf8_lossy(&actual)
    );
}

#[test]
fn client_does_not_forward_stdin_stdout_stderr_or_exit_status() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "io-command",
        "printf 'child-out\\n'\nprintf 'child-err\\n' >&2\nif read line; then\n  printf 'read-stdin:%s\\n' \"$line\"\nelse\n  printf 'stdin-eof\\n'\nfi\nexit 9",
    );
    let mut server = Server::start_with(&root, &[], Stdio::piped());
    let mut server_stdin = server
        .child
        .stdin
        .take()
        .expect("server stdin should be piped");
    server_stdin
        .write_all(b"server-stdin-leak\n")
        .expect("test should write to server stdin pipe");
    drop(server_stdin);

    let mut child = client(&root)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let mut client_stdin = child.stdin.take().expect("client stdin should be piped");
    let _ = client_stdin.write_all(b"client-stdin-leak\n");
    drop(client_stdin);
    let output = child.wait_with_output().expect("client should finish");

    assert_success(&output, "client must exit zero after delivery");
    assert!(
        output.stdout.is_empty(),
        "client must not forward child stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "client must not forward child stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let server_stdout = server.stdout_bytes();
    assert_contains(
        &server_stdout,
        "child-out\n",
        "child stdout must reach server stdout",
    );
    assert_contains(
        &server_stdout,
        "stdin-eof\n",
        "child stdin must be /dev/null",
    );
    assert_not_contains(
        &server_stdout,
        "read-stdin",
        "child must not read server or client stdin",
    );
    assert_not_contains(
        &server_stdout,
        "server-stdin-leak",
        "server stdin data must not leak into child",
    );
    assert_not_contains(
        &server_stdout,
        "client-stdin-leak",
        "client stdin data must not be forwarded",
    );

    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "child-err\n",
        "child stderr must reach server stderr",
    );
    assert_contains(
        &server_stderr,
        "exit status: 9",
        "server must log child nonzero status",
    );
}

#[test]
fn server_logs_spawn_failure_and_continues_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let missing = workspace.path().join("missing-command");
    let script = write_script(&root, "after-failure", "printf 'after\\n'");
    let server = Server::start(&root);

    // Workflow: log the spawn failure, then confirm the server still serves a later command.
    let missing_output = client(&root)
        .arg(&missing)
        .output()
        .expect("moat client should run");
    assert_success(
        &missing_output,
        &format!(
            "input: missing command {missing:?}; client must exit zero when server fails to spawn it"
        ),
    );

    let after_output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &after_output,
        &format!("input: script {script:?}; server must keep serving after spawn failure"),
    );
    assert_contains(
        &server.stderr_bytes(),
        "failed to spawn command",
        "server must log spawn failures",
    );
    assert_contains(
        &server.stdout_bytes(),
        "after\n",
        "later command must still run after spawn failure",
    );
}

#[test]
fn server_replaces_stale_socket_and_preserves_existing_gitignore_content() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat directory");
    fs::write(moat_dir.join(".gitignore"), "custom-entry\n")
        .expect("test should create existing .gitignore");
    let stale_socket = moat_dir.join("server.sock");
    let stale_listener =
        UnixListener::bind(&stale_socket).expect("test should create stale socket file");
    drop(stale_listener);
    let stale_metadata = fs::symlink_metadata(&stale_socket);
    assert!(
        stale_metadata.is_ok(),
        "precondition: expected stale socket path {stale_socket:?} to exist; actual: {stale_metadata:?}"
    );

    // Workflow: starting the server replaces the stale socket and serves a command.
    let server = Server::start(&root);
    assert_mode(
        &moat_dir,
        0o700,
        "existing moat directory must be tightened to private mode",
    );
    let script = write_script(&root, "after-stale", "printf 'stale-replaced\\n'");
    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        &format!("input: script {script:?}; server must replace the stale socket and serve"),
    );
    assert_contains(
        &server.stdout_bytes(),
        "stale-replaced\n",
        "command must run after replacing stale socket",
    );
    assert_mode(&server.socket, 0o600, "replacement socket must be private");

    let gitignore = fs::read_to_string(moat_dir.join(".gitignore"))
        .expect("server should keep existing .gitignore readable");
    assert!(
        gitignore.lines().any(|line| line == "custom-entry"),
        "existing .gitignore content must be preserved; actual: {gitignore:?}"
    );
    assert!(
        gitignore.lines().any(|line| line == "*"),
        "existing .gitignore must be ensured to contain '*'; actual: {gitignore:?}"
    );
}

#[test]
fn server_and_client_use_relative_socket_for_long_project_root_paths() {
    let workspace = TempWorkspace::new();
    let mut root = workspace.path().join("project");
    for component in [
        "component-one-is-long",
        "component-two-is-long",
        "component-three-is-long",
        "component-four-is-long",
    ] {
        root.push(component);
    }
    fs::create_dir_all(&root).expect("long project root should be creatable");
    let root_length = root.as_os_str().as_bytes().len();
    assert!(
        root_length > 108,
        "precondition: expected project root path length > 108; actual length: {root_length}"
    );
    let script = write_script(&root, "long-path", "printf 'long-ok\\n'");

    let server = Server::start(&root);
    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        "client and server must work via relative socket in long root",
    );
    assert_contains(
        &server.stdout_bytes(),
        "long-ok\n",
        "command must execute under long project root",
    );
}

#[test]
fn server_handles_empty_connections_harmlessly() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-empty", "printf 'after-empty\\n'");
    let server = Server::start(&root);

    // Workflow: send clean/EOF connections, verify no error logs, then serve a command.
    let empty_response = raw_exchange(&root, b"");
    assert!(
        empty_response.is_empty(),
        "input: empty EOF connection; expected: no response bytes; actual: {empty_response:?}"
    );
    {
        let stream = UnixStream::connect(&server.socket).expect("empty probe should connect");
        drop(stream);
    }
    assert!(
        server.stderr_bytes().is_empty(),
        "input: empty connections; expected: no error logs; actual stderr: {:?}",
        server.stderr_text()
    );

    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "input: valid command; server must serve after empty connections",
    );
    assert_contains(
        &server.stdout_bytes(),
        "after-empty\n",
        "input: valid command; server must execute after empty connections",
    );
}

#[test]
fn server_rejects_malformed_request_without_stopping() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-malformed", "printf 'after-malformed\\n'");
    let server = Server::start(&root);

    // Workflow: reject a zero-argument frame, then verify the server still serves.
    let zero_count_request = encode_request(Vec::<Vec<u8>>::new());
    let zero_response = raw_exchange(&root, &zero_count_request);
    assert!(
        zero_response.is_empty(),
        "input: zero-count request {zero_count_request:?}; expected: no response bytes; actual: {zero_response:?}"
    );

    let server_stderr = server.stderr_bytes();
    let malformed_count = count_occurrences(&server_stderr, b"malformed request");
    assert_eq!(
        malformed_count,
        1,
        "input: zero-count request; expected malformed log count: 1; actual: {malformed_count}; stderr: {:?}",
        String::from_utf8_lossy(&server_stderr)
    );

    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "input: valid command; server must still serve after malformed request",
    );
    assert_contains(
        &server.stdout_bytes(),
        "after-malformed\n",
        "input: valid command; server must execute after malformed request",
    );
}

#[test]
fn server_rejects_truncated_requests_without_stopping() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-truncated", "printf 'after-truncated\\n'");
    let server = Server::start(&root);

    // Workflow: reject a partial count and a partial argument body, then verify service.
    let partial_count = 1_u32.to_le_bytes();
    raw_exchange(&root, &partial_count[..2]);

    let mut truncated_body = Vec::new();
    truncated_body.extend_from_slice(&1_u32.to_le_bytes());
    truncated_body.extend_from_slice(&5_u32.to_le_bytes());
    truncated_body.extend_from_slice(b"ab");
    raw_exchange(&root, &truncated_body);

    let server_stderr = server.stderr_bytes();
    let truncated_count = count_occurrences(&server_stderr, b"truncated request");
    assert_eq!(
        truncated_count,
        2,
        "input: partial count plus partial body; expected truncated log count: 2; actual: {truncated_count}; stderr: {:?}",
        String::from_utf8_lossy(&server_stderr)
    );

    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "input: valid command; server must still serve after truncated requests",
    );
    assert_contains(
        &server.stdout_bytes(),
        "after-truncated\n",
        "input: valid command; server must execute after truncated requests",
    );
}

#[test]
fn server_rejects_oversized_requests_without_stopping() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-oversized", "printf 'after-oversized\\n'");
    let server = Server::start(&root);

    // Workflow: reject an oversized argument length and oversized arg count, then serve.
    let mut oversized_argument = Vec::new();
    oversized_argument.extend_from_slice(&1_u32.to_le_bytes());
    oversized_argument.extend_from_slice(
        &u32::try_from(1_048_576_usize)
            .expect("1 MiB fits in u32")
            .to_le_bytes(),
    );
    raw_exchange(&root, &oversized_argument);
    raw_exchange(&root, &u32::MAX.to_le_bytes());

    let server_stderr = server.stderr_bytes();
    let oversized_count = count_occurrences(&server_stderr, b"oversized request");
    assert_eq!(
        oversized_count,
        2,
        "input: oversized argument length plus oversized count; expected oversized log count: 2; actual: {oversized_count}; stderr: {:?}",
        String::from_utf8_lossy(&server_stderr)
    );

    let output = client(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "input: valid command; server must still serve after oversized requests",
    );
    assert_contains(
        &server.stdout_bytes(),
        "after-oversized\n",
        "input: valid command; server must execute after oversized requests",
    );
}

#[test]
fn server_accepts_valid_raw_request_below_one_mebibyte_cap() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "count-args", "printf '%s' \"$#\"");
    let server = Server::start(&root);

    let mut arguments = vec![script.as_os_str().as_bytes().to_vec()];
    for _ in 0..100 {
        arguments.push(vec![b'x'; 8_000]);
    }
    let request = encode_request(&arguments);
    let request_size = request.len();
    assert!(
        request_size < 1_048_576 && request_size > 800_000,
        "precondition: expected request size in (800_000, 1_048_576); actual: {request_size}"
    );

    let response = raw_exchange(&root, &request);
    assert!(
        response.is_empty(),
        "server must not send a response payload; actual: {response:?}"
    );
    assert_contains(
        &server.stdout_bytes(),
        "100",
        "server must execute a raw valid request below the cap",
    );
}

#[test]
fn server_runs_clients_sequentially_and_client_waits_for_child_exit() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let hold = workspace.path().join("first.hold");
    let gate = workspace.path().join("first.gate");
    let second_started = workspace.path().join("second.started");
    let hold_value = hold.to_string_lossy().into_owned();
    let gate_value = gate.to_string_lossy().into_owned();
    let second_value = second_started.to_string_lossy().into_owned();
    let first_script = write_script(
        &root,
        "first-command",
        ": > \"$MOAT_HOLD_FILE\"\nwhile [ ! -e \"$MOAT_GATE_FILE\" ]; do :; done\nprintf 'first-end\\n'",
    );
    let second_script = write_script(
        &root,
        "second-command",
        ": > \"$MOAT_SECOND_STARTED\"\nprintf 'second-end\\n'",
    );
    let server = Server::start_with(
        &root,
        &[
            ("MOAT_HOLD_FILE", &hold_value),
            ("MOAT_GATE_FILE", &gate_value),
            ("MOAT_SECOND_STARTED", &second_value),
        ],
        Stdio::null(),
    );

    // Workflow: hold the first command, queue the second client, then release first.
    let mut first = client(&root)
        .arg(&first_script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("first client should spawn");
    wait_for_path(&hold, "first command should start and create hold marker");
    let first_early_status = first
        .try_wait()
        .expect("first client status should be readable");
    assert!(
        first_early_status.is_none(),
        "input: gate not released at {gate:?}; expected: first client still running (None); actual: {first_early_status:?}"
    );

    let mut second = client(&root)
        .arg(&second_script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("second client should spawn");
    // A concurrent server would execute the second command and create this marker while
    // the first still holds the gate; observe a bounded window so it can misbehave.
    let backlog_deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < backlog_deadline {
        let second_started_exists = second_started.exists();
        assert!(
            !second_started_exists,
            "input: first command holding gate {gate:?}; expected second marker {second_started:?} absent; actual: {second_started_exists}"
        );
        let second_early_status = second
            .try_wait()
            .expect("second client status should be readable");
        assert!(
            second_early_status.is_none(),
            "input: first command still holding gate {gate:?}; expected second client running (None); actual: {second_early_status:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }

    fs::write(&gate, "go").expect("test should release the first command gate");
    let first_output = first
        .wait_with_output()
        .expect("first client should finish");
    let second_output = second
        .wait_with_output()
        .expect("second client should finish");
    assert_success(
        &first_output,
        &format!(
            "input: first script {first_script:?}; first client must exit zero after delivery"
        ),
    );
    assert_success(
        &second_output,
        &format!(
            "input: second script {second_script:?}; second client must exit zero after delivery"
        ),
    );
    let second_started_exists = second_started.exists();
    assert!(
        second_started_exists,
        "input: after releasing gate {gate:?}; expected second marker {second_started:?} exists; actual: {second_started_exists}"
    );

    let stdout = server.stdout_bytes();
    let first_position = find_subslice(&stdout, b"first-end\n").unwrap_or_else(|| {
        panic!("input: server stdout; expected substring 'first-end\\n'; actual: {stdout:?}")
    });
    let second_position = find_subslice(&stdout, b"second-end\n").unwrap_or_else(|| {
        panic!("input: server stdout; expected substring 'second-end\\n'; actual: {stdout:?}")
    });
    assert!(
        first_position < second_position,
        "input: concurrent clients; expected first-end position < second-end position; actual positions: first={first_position}, second={second_position}; stdout: {:?}",
        String::from_utf8_lossy(&stdout)
    );
}

#[test]
fn server_keeps_running_child_after_client_disconnects() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let started = workspace.path().join("started");
    let gate = workspace.path().join("gate");
    let finished = workspace.path().join("finished");
    let next = workspace.path().join("next");
    let started_value = started.to_string_lossy().into_owned();
    let gate_value = gate.to_string_lossy().into_owned();
    let finished_value = finished.to_string_lossy().into_owned();
    let next_value = next.to_string_lossy().into_owned();
    let wait_script = write_script(
        &root,
        "wait-after-disconnect",
        ": > \"$MOAT_STARTED\"\nwhile [ ! -e \"$MOAT_GATE\" ]; do :; done\n: > \"$MOAT_FINISHED\"",
    );
    let next_script = write_script(&root, "next-command", ": > \"$MOAT_NEXT\"");
    let server = Server::start_with(
        &root,
        &[
            ("MOAT_STARTED", &started_value),
            ("MOAT_GATE", &gate_value),
            ("MOAT_FINISHED", &finished_value),
            ("MOAT_NEXT", &next_value),
        ],
        Stdio::null(),
    );

    // Workflow: send a request, drop the requesting client, then verify the child still completes.
    let request = encode_request([wait_script.as_os_str().as_bytes().to_vec()]);
    {
        let mut stream =
            UnixStream::connect(&server.socket).expect("raw client should connect to server");
        stream
            .write_all(&request)
            .expect("raw client should send complete request");
    }
    wait_for_path(&started, "server must start child after receiving request");
    let finished_before_gate = finished.exists();
    assert!(
        !finished_before_gate,
        "input: gate {gate:?} not released; expected finished marker {finished:?} absent; actual exists: {finished_before_gate}"
    );

    fs::write(&gate, "go").expect("test should release child gate");
    wait_for_path(
        &finished,
        "child must finish even though requesting client disconnected",
    );
    assert_not_contains(
        &server.stderr_bytes(),
        "rejected request",
        "complete request from disconnected client must not be rejected",
    );

    let output = client(&root)
        .arg(&next_script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        &format!(
            "input: next script {next_script:?}; server must still accept new commands after disconnect"
        ),
    );
    let next_exists = next.exists();
    assert!(
        next_exists,
        "input: next script {next_script:?}; expected marker {next:?} exists after server close; actual: {next_exists}"
    );
}

#[test]
fn project_roots_are_isolated_from_each_other() {
    let workspace = TempWorkspace::new();
    let root_a = workspace.path().join("project-a");
    let root_b = workspace.path().join("project-b");
    fs::create_dir(&root_a).expect("root A should be creatable");
    fs::create_dir(&root_b).expect("root B should be creatable");
    let script_a = write_script(
        &root_a,
        "run-a",
        "pwd -P\nprintf '%s\\n' \"$MOAT_ENV\"\n: > marker-a",
    );
    let script_b = write_script(
        &root_b,
        "run-b",
        "pwd -P\nprintf '%s\\n' \"$MOAT_ENV\"\n: > marker-b",
    );
    let server_a = Server::start_with(&root_a, &[("MOAT_ENV", "A")], Stdio::null());
    let server_b = Server::start_with(&root_b, &[("MOAT_ENV", "B")], Stdio::null());

    // Workflow: run commands in two roots and verify their cwd/env/side effects stay separate.
    let output_a = client(&root_a)
        .arg(&script_a)
        .output()
        .expect("client for root A should run");
    let output_b = client(&root_b)
        .arg(&script_b)
        .output()
        .expect("client for root B should run");

    assert_success(
        &output_a,
        &format!("input: script {script_a:?} in root {root_a:?}; root A command should succeed"),
    );
    assert_success(
        &output_b,
        &format!("input: script {script_b:?} in root {root_b:?}; root B command should succeed"),
    );
    let canonical_a = fs::canonicalize(&root_a).expect("root A should canonicalize");
    let canonical_b = fs::canonicalize(&root_b).expect("root B should canonicalize");
    let expected_a = format!("{}\nA\n", canonical_a.display());
    let expected_b = format!("{}\nB\n", canonical_b.display());
    let actual_a = server_a.stdout_bytes();
    let actual_b = server_b.stdout_bytes();
    assert_eq!(
        actual_a,
        expected_a.as_bytes(),
        "input: root A {root_a:?}; expected server A stdout: {expected_a:?}; actual: {:?}",
        String::from_utf8_lossy(&actual_a)
    );
    assert_eq!(
        actual_b,
        expected_b.as_bytes(),
        "input: root B {root_b:?}; expected server B stdout: {expected_b:?}; actual: {:?}",
        String::from_utf8_lossy(&actual_b)
    );
    let a_marker_in_a = root_a.join("marker-a").exists();
    let a_marker_in_b = root_b.join("marker-a").exists();
    assert!(
        a_marker_in_a && !a_marker_in_b,
        "input: root A command; expected marker-a only in root A ({a_marker_in_a}) and absent from root B ({a_marker_in_b})"
    );
    let b_marker_in_b = root_b.join("marker-b").exists();
    let b_marker_in_a = root_a.join("marker-b").exists();
    assert!(
        b_marker_in_b && !b_marker_in_a,
        "input: root B command; expected marker-b only in root B ({b_marker_in_b}) and absent from root A ({b_marker_in_a})"
    );
}

#[test]
fn client_send_failure_reports_structured_error_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat");
    let listener = UnixListener::bind(moat_dir.join("server.sock"))
        .expect("dummy listener should bind socket");

    let mut command = client(&root);
    command.arg("send-failure-command");
    for _ in 0..31 {
        command.arg(OsString::from("x".repeat(32 * 1024)));
    }
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");

    // Workflow: accept client then immediately close peer, forcing the large send to fail.
    let context = "input: peer closed during request send";
    let peer = accept_with_deadline(&listener, context);
    drop(peer);
    let output = child
        .wait_with_output()
        .expect("moat client should finish after send failure");

    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot send request: ",
        "input: peer closed during request send; expected: structured send diagnostic",
    );
    assert_not_contains(
        &output.stderr,
        "moat: hint:",
        "input: peer closed during request send; expected: no hint",
    );
}

#[test]
fn client_wait_failure_reports_structured_error_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let moat_dir = root.join(".nix-moat");
    fs::create_dir(&moat_dir).expect("test should create .nix-moat");
    let listener = UnixListener::bind(moat_dir.join("server.sock"))
        .expect("dummy listener should bind socket");
    let request = encode_request(["wait-failure-command"]);

    let child = client(&root)
        .arg("wait-failure-command")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");

    // Workflow: read all but one request byte, then close with data still unread so the
    // client's wait-for-close read is reset instead of seeing a clean EOF.
    let context = "input: peer closed with an unread request byte";
    let mut peer = accept_with_deadline(&listener, context);
    let mut received = vec![0_u8; request.len() - 1];
    peer.read_exact(&mut received)
        .expect("dummy listener should receive the request prefix");
    drop(peer);
    let output = child
        .wait_with_output()
        .expect("moat client should finish after wait failure");

    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_eq!(
        output.stderr,
        b"moat: cannot wait for server to close: Connection reset by peer (os error 104)\n",
        "input: peer closed with unread request data; expected: structured wait diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}
