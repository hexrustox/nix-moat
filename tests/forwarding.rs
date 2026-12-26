//! Integration tests for the compiled `moat` client and `moat-server` over Unix sockets.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[expect(
    dead_code,
    reason = "tests/common is shared across integration test crates that each use a subset"
)]
mod common;

use common::{SERVER_READY_FRAME, STARTUP_SOCKET_PATH};

const CLIENT_BIN: &str = env!("CARGO_BIN_EXE_moat");
const SERVER_BIN: &str = env!("CARGO_BIN_EXE_moat-server");
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Test-owned forwarding protocol wire facts. Tests intentionally do not
/// import production protocol framing code so wire drift fails these tests.
mod wire {
    #![expect(
        dead_code,
        reason = "complete test-owned wire fact table documents every frame kind"
    )]

    pub(super) const VERSION: u32 = 1;
    pub(super) const MAGIC: &[u8; 8] = b"nix-moat";
    pub(super) const HEADER_BYTES: usize = 5;
    pub(super) const MAX_PAYLOAD: usize = 64 * 1024;
    pub(super) const MAX_COMMAND_FRAME: usize = 1024 * 1024;
    pub(super) const KIND_CLIENT_HELLO: u8 = 0x01;
    pub(super) const KIND_SERVER_HELLO: u8 = 0x02;
    pub(super) const KIND_COMMAND: u8 = 0x03;
    pub(super) const KIND_STDIN_DATA: u8 = 0x04;
    pub(super) const KIND_STDIN_EOF: u8 = 0x05;
    pub(super) const KIND_STDOUT_DATA: u8 = 0x06;
    pub(super) const KIND_STDERR_DATA: u8 = 0x07;
    pub(super) const KIND_SIGNAL: u8 = 0x08;
    pub(super) const KIND_EXIT_STATUS: u8 = 0x09;
    pub(super) const KIND_ERROR: u8 = 0x0a;
    pub(super) const KIND_PROBE: u8 = 0x0b;
    pub(super) const KIND_PONG: u8 = 0x0c;
    pub(super) const KIND_CREDIT: u8 = 0x0d;

    pub(super) const INITIAL_CREDIT: usize = 256 * 1024;
    pub(super) const OUTPUT_BYTES_OVER_WINDOW: usize = 512 * 1024;

    pub(super) const ERROR_CHDIR: u8 = 1;
    pub(super) const ERROR_SPAWN_NOT_FOUND: u8 = 2;
    pub(super) const ERROR_SPAWN_OTHER: u8 = 3;
}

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
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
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
        Self::start_configured(root, envs, stdin, |_| {})
    }

    fn start_ignoring_job_control_signals(root: &Path) -> Self {
        Self::start_configured(root, &[], Stdio::null(), ignore_job_control_signals)
    }

    fn start_configured(
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut server = Self::spawn_configured(root, envs, stdin, configure);
        server.wait_until_ready();
        server
    }

    fn spawn_with(root: &Path, envs: &[(&str, &str)], stdin: Stdio) -> Self {
        Self::spawn_configured(root, envs, stdin, |_| {})
    }

    fn spawn_configured(
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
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
        configure(&mut command);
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
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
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
                "input: moat-server socket {:?}; expected: ready within timeout; actual: not ready; stderr: {:?}",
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
        signal_test_process(self.child.id(), "TERM");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(None) | Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ignore_job_control_signals_in_child() -> io::Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid starting point whose fields
    // are filled in before `sigaction` is called.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_IGN;
    action.sa_flags = 0;
    // SAFETY: `action.sa_mask` is a valid `sigset_t` field and `sigemptyset`
    // only initializes that field.
    if unsafe { libc::sigemptyset(&raw mut action.sa_mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCONT] {
        // SAFETY: `action` is initialized and remains valid for the call; a
        // null old-action pointer is permitted.
        if unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn ignore_job_control_signals(command: &mut Command) {
    // SAFETY: the closure runs after fork before exec and only calls
    // async-signal-safe libc signal-state functions without allocating.
    unsafe {
        command.pre_exec(ignore_job_control_signals_in_child);
    }
}

fn client(root: &Path) -> Command {
    let mut command = Command::new(CLIENT_BIN);
    command.env("NIX_MOAT_PROJECT_ROOT", root);
    command
}

struct RunningClient {
    child: Option<Child>,
    stdout: Option<JoinHandle<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

impl RunningClient {
    fn spawn(mut command: Command, context: &str) -> Self {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| {
                panic!("{context}; expected client process to spawn; actual error: {error}")
            });
        let stdout = child
            .stdout
            .take()
            .expect("spawned client should have piped stdout");
        let stderr = child
            .stderr
            .take()
            .expect("spawned client should have piped stderr");
        let stdout = thread::spawn(move || read_pipe_to_end(stdout));
        let stderr = thread::spawn(move || read_pipe_to_end(stderr));
        Self {
            child: Some(child),
            stdout: Some(stdout),
            stderr: Some(stderr),
        }
    }

    fn pid(&self) -> u32 {
        self.child
            .as_ref()
            .expect("running client must still own its child handle")
            .id()
    }

    fn kill(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr.take() {
            let _ = handle.join();
        }
    }

    fn wait(mut self, deadline: Instant, context: &str) -> Output {
        let status = loop {
            let child = self
                .child
                .as_mut()
                .expect("running client must still own its child handle");
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        self.child = None;
                        let stdout = join_pipe_reader(self.stdout.take(), context, "stdout");
                        let stderr = join_pipe_reader(self.stderr.take(), context, "stderr");
                        panic!(
                            "{context}; expected client to finish before deadline; actual: still running; partial stdout: {:?}, stderr: {:?}",
                            String::from_utf8_lossy(&stdout),
                            String::from_utf8_lossy(&stderr)
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    panic!("{context}; expected readable client status; actual error: {error}")
                }
            }
        };
        self.child = None;
        let stdout = join_pipe_reader(self.stdout.take(), context, "stdout");
        let stderr = join_pipe_reader(self.stderr.take(), context, "stderr");
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

impl Drop for RunningClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr.take() {
            let _ = handle.join();
        }
    }
}

fn read_pipe_to_end(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    bytes
}

fn join_pipe_reader(handle: Option<JoinHandle<Vec<u8>>>, context: &str, stream: &str) -> Vec<u8> {
    handle
        .unwrap_or_else(|| panic!("{context}; expected {stream} reader handle"))
        .join()
        .unwrap_or_else(|_| panic!("{context}; expected {stream} reader to finish"))
}

struct PanicRelease {
    path: PathBuf,
}

impl PanicRelease {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for PanicRelease {
    fn drop(&mut self) {
        let _ = fs::write(&self.path, b"release\n");
    }
}

fn wait_for_path(path: &Path, context: &str) {
    wait_for_path_within(path, Duration::from_secs(10), context);
}

fn wait_for_path_within(path: &Path, timeout: Duration, context: &str) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{context}; expected path {path:?} to appear within {timeout:?}; actual: path exists = {}",
            path.exists()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_file_contains(path: &Path, needle: &str, context: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(contents) = fs::read_to_string(path)
            && contents.contains(needle)
        {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected {path:?} to contain {needle:?} within 10s; actual contents: {:?}",
            fs::read_to_string(path).ok()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_file_occurrences(path: &Path, needle: &str, minimum: usize, context: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(contents) = fs::read_to_string(path) {
            let count = contents.matches(needle).count();
            if count >= minimum {
                return contents;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected {path:?} to contain {needle:?} at least {minimum} times within 10s; actual contents: {:?}",
            fs::read_to_string(path).ok()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_process_state<F>(
    pid: u32,
    description: &str,
    predicate: F,
    context: &str,
) -> ProcessStat
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(stat) = process_stat(pid)
            && predicate(&stat.state)
        {
            return stat;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected process {pid} state to be {description} within 10s; actual /proc/{pid}/stat: {:?}",
            fs::read_to_string(format!("/proc/{pid}/stat")).ok()
        );
        thread::sleep(Duration::from_millis(5));
    }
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

fn write_non_executable_script(directory: &Path, name: &str, body: &str) -> PathBuf {
    let path = directory.join(name);
    let script = format!("#!{}\n{body}\n", shell_path().display());
    fs::write(&path, script)
        .unwrap_or_else(|error| panic!("failed to write script {path:?}: {error}"));
    fs::set_permissions(&path, Permissions::from_mode(0o644))
        .unwrap_or_else(|error| panic!("failed to make script non-executable {path:?}: {error}"));
    path
}

struct ProcessStat {
    state: String,
    ppid: u32,
    pgrp: u32,
}

fn process_stat(pid: u32) -> Option<ProcessStat> {
    let contents = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = contents.get(contents.rfind(')')? + 1..)?;
    let mut fields = after_name.split_whitespace();
    Some(ProcessStat {
        state: fields.next()?.to_owned(),
        ppid: fields.next()?.parse().ok()?,
        pgrp: fields.next()?.parse().ok()?,
    })
}

fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn zombie_children_of(parent_pid: u32) -> Vec<u32> {
    let mut zombies = Vec::new();
    let entries = fs::read_dir("/proc").expect("test should read /proc");
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(stat) = process_stat(pid)
            && stat.ppid == parent_pid
            && stat.state == "Z"
        {
            zombies.push(pid);
        }
    }
    zombies
}

fn read_pid_file(path: &Path, context: &str) -> u32 {
    let contents = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("{context}; expected pid file {path:?}; actual error: {error}")
    });
    contents.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected numeric pid in {path:?}; actual contents: {contents:?}; error: {error}")
    })
}

fn default_pipe_capacity(context: &str) -> usize {
    let mut fds = [-1_i32; 2];
    // SAFETY: `fds` points to two valid integer slots for `pipe` to write.
    let result = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(
        result,
        0,
        "{context}; expected default pipe creation result 0; actual: {result}, error: {:?}",
        io::Error::last_os_error()
    );
    // SAFETY: `fds[0]` is an open pipe read descriptor and `F_GETPIPE_SZ` reads
    // its capacity without further arguments.
    let capacity = unsafe { libc::fcntl(fds[0], libc::F_GETPIPE_SZ) };
    // SAFETY: `fds[0]` is an open descriptor returned by `pipe` above.
    let closed_read = unsafe { libc::close(fds[0]) };
    // SAFETY: `fds[1]` is an open descriptor returned by `pipe` above.
    let closed_write = unsafe { libc::close(fds[1]) };
    assert_eq!(
        closed_read, 0,
        "{context}; expected default pipe read end close result 0; actual: {closed_read}"
    );
    assert_eq!(
        closed_write, 0,
        "{context}; expected default pipe write end close result 0; actual: {closed_write}"
    );
    assert!(
        capacity > 0,
        "{context}; expected positive default pipe capacity; actual: {capacity}"
    );
    usize::try_from(capacity).unwrap_or(0)
}

fn signal_test_process(pid: u32, signal: &str) {
    let _ = Command::new(shell_path())
        .arg("-c")
        .arg(format!("kill -{signal} -- {pid} >/dev/null 2>&1"))
        .status();
}

struct ProcessGuard {
    pid: u32,
}

impl ProcessGuard {
    fn new(pid: u32) -> Self {
        Self { pid }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if process_exists(self.pid) {
            signal_test_process(self.pid, "KILL");
        }
    }
}

fn wait_until_process_gone(pid: u32, timeout: Duration, context: &str) {
    let deadline = Instant::now() + timeout;
    while process_exists(pid) {
        if Instant::now() >= deadline {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
            panic!(
                "{context}; expected process {pid} to be gone; actual /proc/{pid}/stat: {stat:?}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_process_gone(pid: u32, context: &str) {
    if process_exists(pid) {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        panic!("{context}; expected process {pid} to be gone; actual /proc/{pid}/stat: {stat:?}");
    }
}

fn wait_for_server_exit(server: &mut Server, timeout: Duration, context: &str) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        match server.child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = server.child.kill();
                    let status = server.child.wait();
                    panic!(
                        "{context}; expected server exit within {timeout:?}; actual still running; after kill status: {status:?}; stderr: {:?}",
                        server.stderr_text()
                    );
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                panic!("{context}; expected readable server status; actual error: {error}")
            }
        }
    }
}

fn run_client_with_timeout(command: &mut Command, timeout: Duration, context: &str) -> Output {
    run_client_with_stdin_timeout(command, Stdio::null(), timeout, context)
}

fn run_client_with_stdin_timeout(
    command: &mut Command,
    stdin: Stdio,
    timeout: Duration,
    context: &str,
) -> Output {
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| {
            panic!("{context}; expected client spawn success; actual error: {error}")
        });
    let stdout = child.stdout.take().expect("client stdout should be piped");
    let stderr = child.stderr.take().expect("client stderr should be piped");
    let stdout_reader = thread::spawn(move || {
        let mut stdout = stdout;
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut stderr = stderr;
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap_or_else(|error| {
            panic!("{context}; expected client status; actual error: {error}")
        }) {
            let stdout = stdout_reader
                .join()
                .unwrap_or_else(|_| panic!("{context}; client stdout reader panicked"));
            let stderr = stderr_reader
                .join()
                .unwrap_or_else(|_| panic!("{context}; client stderr reader panicked"));
            return Output {
                status,
                stdout,
                stderr,
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let status = child.wait().unwrap_or_else(|error| {
                panic!("{context}; expected killed client status; actual error: {error}")
            });
            let stdout = stdout_reader
                .join()
                .unwrap_or_else(|_| panic!("{context}; client stdout reader panicked"));
            let stderr = stderr_reader
                .join()
                .unwrap_or_else(|_| panic!("{context}; client stderr reader panicked"));
            panic!(
                "{context}; expected client exit within {timeout:?}; actual timed out; after kill status: {status:?}, stdout: {:?}, stderr: {:?}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn parse_process_pair_line(line: &str, label: &str, context: &str) -> (u32, u32) {
    let fields: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(
        fields.len(),
        3,
        "{context}; expected '<{label}> <pid> <pgrp>'; actual line: {line:?}"
    );
    assert_eq!(
        fields[0], label,
        "{context}; expected line label {label:?}; actual line: {line:?}"
    );
    let pid = fields[1].parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected pid in line {line:?}; actual error: {error}")
    });
    let pgrp = fields[2].parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected pgrp in line {line:?}; actual error: {error}")
    });
    (pid, pgrp)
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

fn assert_terminated_by_signal(output: &Output, expected: i32, context: &str) {
    assert_eq!(
        output.status.signal(),
        Some(expected),
        "{context}; expected: terminated by signal {expected}; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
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

fn assert_not_contains(haystack: &[u8], needle: &[u8], context: &str) {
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

fn assert_mode(path: &Path, expected: u32, context: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("{context}: metadata for {path:?} failed: {error}"));
    let actual = metadata.permissions().mode() & 0o777;
    assert_eq!(
        actual, expected,
        "{context}; path: {path:?}; expected: {expected:04o}; actual: {actual:04o}"
    );
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("test frame payload length should fit in u32");
    let mut bytes = Vec::with_capacity(wire::HEADER_BYTES + payload.len());
    bytes.push(kind);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn frame_header(kind: u8, payload_length: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(wire::HEADER_BYTES);
    bytes.push(kind);
    bytes.extend_from_slice(&payload_length.to_le_bytes());
    bytes
}

fn client_hello_payload(version: u32) -> Vec<u8> {
    let mut payload = wire::MAGIC.to_vec();
    payload.extend_from_slice(&version.to_le_bytes());
    payload
}

fn server_hello_payload(version: u32) -> Vec<u8> {
    version.to_le_bytes().to_vec()
}

fn command_payload(argv: &[&[u8]], cwd: &[u8], env: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(
        &u32::try_from(argv.len())
            .expect("test argv count should fit in u32")
            .to_le_bytes(),
    );
    for argument in argv {
        payload.extend_from_slice(
            &u32::try_from(argument.len())
                .expect("test argument length should fit in u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(argument);
    }
    payload.extend_from_slice(
        &u32::try_from(cwd.len())
            .expect("test cwd length should fit in u32")
            .to_le_bytes(),
    );
    payload.extend_from_slice(cwd);
    payload.extend_from_slice(
        &u32::try_from(env.len())
            .expect("test env count should fit in u32")
            .to_le_bytes(),
    );
    for (key, value) in env {
        payload.extend_from_slice(
            &u32::try_from(key.len())
                .expect("test env key length should fit in u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(key);
        payload.extend_from_slice(
            &u32::try_from(value.len())
                .expect("test env value length should fit in u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(value);
    }
    payload
}

fn error_payload(kind: u8, message: &str) -> Vec<u8> {
    let mut payload = vec![kind];
    payload.extend_from_slice(message.as_bytes());
    payload
}

fn credit_payload(bytes: u32) -> Vec<u8> {
    bytes.to_le_bytes().to_vec()
}

fn exit_status_payload(code: u32) -> Vec<u8> {
    let mut payload = vec![0_u8];
    payload.extend_from_slice(&code.to_le_bytes());
    payload
}

fn decode_credit_payload(payload: &[u8]) -> u32 {
    let bytes: [u8; 4] = payload
        .try_into()
        .unwrap_or_else(|_| panic!("expected 4-byte credit payload; actual: {payload:?}"));
    u32::from_le_bytes(bytes)
}

fn decode_exit_status_payload(payload: &[u8]) -> (u8, u32) {
    assert_eq!(
        payload.len(),
        5,
        "expected 5-byte exit status payload; actual: {payload:?}"
    );
    let value = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    (payload[0], value)
}

fn command_cwd(payload: &[u8]) -> Vec<u8> {
    fn read_u32(cursor: &mut &[u8], context: &str) -> u32 {
        let bytes: [u8; 4] = cursor
            .get(..4)
            .unwrap_or_else(|| panic!("{context}: command payload should have four length bytes"))
            .try_into()
            .expect("four bytes should convert into a u32 array");
        *cursor = &cursor[4..];
        u32::from_le_bytes(bytes)
    }

    let mut cursor = payload;
    let argument_count = usize::try_from(read_u32(&mut cursor, "argument count"))
        .expect("argument count should fit in usize");
    for _ in 0..argument_count {
        let length = usize::try_from(read_u32(&mut cursor, "argument length"))
            .expect("argument length should fit in usize");
        assert!(
            cursor.len() >= length,
            "input: command payload argument length {length}; expected: remaining bytes >= {length}; actual remaining bytes: {}",
            cursor.len()
        );
        cursor = &cursor[length..];
    }
    let length = usize::try_from(read_u32(&mut cursor, "cwd length"))
        .expect("cwd length should fit in usize");
    assert!(
        cursor.len() >= length,
        "input: command payload cwd length {length}; expected: remaining bytes >= {length}; actual remaining bytes: {}",
        cursor.len()
    );
    cursor[..length].to_vec()
}

fn read_test_frame(stream: &mut UnixStream) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut header = [0_u8; wire::HEADER_BYTES];
    let mut filled = 0_usize;
    while filled < header.len() {
        match stream.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated test frame header",
                ));
            }
            Ok(bytes_read) => filled += bytes_read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let kind = header[0];
    let length = usize::try_from(u32::from_le_bytes([
        header[1], header[2], header[3], header[4],
    ]))
    .expect("test frame length should fit in usize");
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload)?;
    Ok(Some((kind, payload)))
}

fn connect_with_timeout(root: &Path) -> UnixStream {
    let socket = root.join(".nix-moat/server.sock");
    let stream = UnixStream::connect(&socket)
        .unwrap_or_else(|error| panic!("failed to connect to server socket {socket:?}: {error}"));
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("test stream should accept read timeout");
    stream
        .set_write_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("test stream should accept write timeout");
    stream
}

fn raw_exchange(root: &Path, bytes: &[u8]) -> Vec<u8> {
    let mut stream = connect_with_timeout(root);
    stream
        .write_all(bytes)
        .unwrap_or_else(|error| panic!("failed to write raw bytes {bytes:?}: {error}"));
    stream
        .shutdown(Shutdown::Write)
        .unwrap_or_else(|error| panic!("failed to half-close raw connection: {error}"));
    let mut response = Vec::new();
    match stream.read_to_end(&mut response) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("failed to read raw response: {error}"),
    }
    response
}

fn raw_handshake(root: &Path, version: u32) -> (UnixStream, (u8, Vec<u8>)) {
    let mut stream = connect_with_timeout(root);
    stream
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(version),
        ))
        .expect("raw client hello should be writable");
    let response = read_test_frame(&mut stream)
        .expect("raw client should read server hello")
        .expect("server must send a hello frame");
    (stream, response)
}

fn spawn_stalled_handshake_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let mut stream = connect_with_timeout(&root);
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("stalled handshake stream should accept read timeout");
        let started = Instant::now();
        stream
            .write_all(&frame_header(wire::KIND_CLIENT_HELLO, 20))
            .expect("stalled handshake header should be writable");
        wait_for_stream_close(&mut stream, &context);
        started.elapsed()
    })
}

fn spawn_stalled_command_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let (mut stream, _) = raw_handshake(&root, wire::VERSION);
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("stalled command stream should accept read timeout");
        let started = Instant::now();
        let mut partial = frame_header(wire::KIND_COMMAND, 10);
        partial.extend_from_slice(b"ab");
        stream
            .write_all(&partial)
            .expect("stalled command bytes should be writable");
        wait_for_stream_close(&mut stream, &context);
        started.elapsed()
    })
}

fn spawn_slow_drip_request_close(root: &Path, context: &str) -> JoinHandle<Duration> {
    let root = root.to_path_buf();
    let context = context.to_owned();
    thread::spawn(move || {
        let mut stream = connect_with_timeout(&root);
        let started = Instant::now();
        let hello = frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        );
        for byte in &hello {
            if stream.write_all(&[*byte]).is_err() {
                return started.elapsed();
            }
            thread::sleep(Duration::from_millis(200));
        }
        let response = read_test_frame(&mut stream)
            .expect("slow-drip client should read server hello")
            .expect("server must send hello after a complete slow-drip handshake");
        assert_eq!(
            response.0,
            wire::KIND_SERVER_HELLO,
            "{context}; input: slow-drip handshake; expected: server hello kind 0x{:02x}; actual kind: 0x{:02x}",
            wire::KIND_SERVER_HELLO,
            response.0
        );
        let command = frame(wire::KIND_COMMAND, &[0_u8; 64]);
        for byte in &command {
            if stream.write_all(&[*byte]).is_err() {
                return started.elapsed();
            }
            thread::sleep(Duration::from_millis(200));
        }
        started.elapsed()
    })
}

fn wait_for_stream_close(stream: &mut UnixStream, context: &str) {
    let mut buffer = [0_u8; 64];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(bytes) => panic!(
                "{context}; expected server to close stalled connection without frames; actual {bytes} bytes"
            ),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => panic!(
                "{context}; failed reading stalled connection while waiting for close: {error}"
            ),
        }
    }
}

fn raw_session(root: &Path, frames: &[Vec<u8>]) -> Vec<(u8, Vec<u8>)> {
    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "test handshake expected server hello kind; actual kind: 0x{hello_kind:02x}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "test handshake expected matching server version; actual: {hello_payload:?}"
    );
    for outbound in frames {
        stream
            .write_all(outbound)
            .expect("raw session frame should be writable");
    }
    stream
        .shutdown(Shutdown::Write)
        .expect("raw session write half should shut down");
    let mut responses = Vec::new();
    loop {
        match read_test_frame(&mut stream) {
            Ok(Some(response)) => responses.push(response),
            Ok(None) => return responses,
            Err(error) => panic!("failed to read raw session frame: {error}"),
        }
    }
}

fn collect_data(frames: &[(u8, Vec<u8>)], kind: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for (frame_kind, payload) in frames {
        if *frame_kind == kind {
            data.extend_from_slice(payload);
        }
    }
    data
}

fn find_frame(frames: &[(u8, Vec<u8>)], kind: u8) -> Option<&[u8]> {
    frames
        .iter()
        .find(|(frame_kind, _)| *frame_kind == kind)
        .map(|(_, payload)| payload.as_slice())
}

fn raw_exit_code(frames: &[(u8, Vec<u8>)]) -> Option<u32> {
    let payload = find_frame(frames, wire::KIND_EXIT_STATUS)?;
    assert_eq!(
        payload.len(),
        5,
        "test exit status payload should be five bytes; actual: {:?}",
        payload.len()
    );
    assert_eq!(
        payload[0], 0,
        "test exit status should encode a normal exit code; actual: {:?}",
        payload[0]
    );
    Some(u32::from_le_bytes([
        payload[1], payload[2], payload[3], payload[4],
    ]))
}

fn encode_old_argv_payload(arguments: &[&[u8]]) -> Vec<u8> {
    let mut payload = u32::try_from(arguments.len())
        .expect("old argv count should fit in u32")
        .to_le_bytes()
        .to_vec();
    for argument in arguments {
        payload.extend_from_slice(
            &u32::try_from(argument.len())
                .expect("old argument length should fit in u32")
                .to_le_bytes(),
        );
        payload.extend_from_slice(argument);
    }
    payload
}

fn bind_fake_server(
    root: &Path,
    handler: impl FnOnce(UnixStream) + Send + 'static,
) -> JoinHandle<()> {
    let moat_dir = root.join(".nix-moat");
    fs::create_dir_all(&moat_dir).expect("fake server should create .nix-moat");
    let listener = UnixListener::bind(moat_dir.join("server.sock"))
        .expect("fake server should bind command socket");
    thread::spawn(move || {
        let (stream, _) = listener.accept().expect("fake server should accept client");
        stream
            .set_read_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake server stream should accept read timeout");
        stream
            .set_write_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake server stream should accept write timeout");
        handler(stream);
    })
}

fn server_handshake_on_stream(stream: &mut UnixStream) {
    let (kind, payload) = read_test_frame(stream)
        .expect("fake server should read handshake")
        .expect("client handshake must arrive");
    assert_eq!(
        kind,
        wire::KIND_CLIENT_HELLO,
        "fake server expected client magic/version frame kind; actual: {kind:?}"
    );
    assert_eq!(
        payload,
        client_hello_payload(wire::VERSION),
        "fake server expected matching client hello payload; actual: {payload:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_SERVER_HELLO,
            &server_hello_payload(wire::VERSION),
        ))
        .expect("fake server should write server hello");
}

fn read_command_on_stream(stream: &mut UnixStream) {
    let (kind, _) = read_test_frame(stream)
        .expect("fake server should read command")
        .expect("command frame must arrive");
    assert_eq!(
        kind,
        wire::KIND_COMMAND,
        "fake server expected command frame kind; actual: {kind:?}"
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
    let is_directory = metadata.is_dir();
    assert!(
        is_directory,
        "input: .nix-moat path {moat_dir:?}; expected: directory; actual is_dir: {is_directory}"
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
        socket_metadata.file_type().is_socket(),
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
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "empty readiness connections should only produce the readiness log; actual stderr: {stderr:?}"
    );
    assert!(
        lines[0].contains("INFO moat-server: listening on '.nix-moat/server.sock'"),
        "expected readiness log line; actual stderr: {stderr:?}"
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
        socket_metadata.file_type().is_socket(),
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

fn accept_with_deadline(listener: &UnixListener, context: &str) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("dummy listener should become nonblocking");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _address)) => return stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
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
            .current_dir(&root)
            .arg(&script)
            .output()
            .expect("moat client should run");

        let context =
            format!("input: {label} startup handshake connect; expected: server starts and serves");
        assert_success(&output, &context);
        assert_eq!(
            output.stdout,
            b"served\n",
            "{context}; expected child stdout on client stdout: {:?}; actual: {:?}",
            String::from_utf8_lossy(b"served\n"),
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            server.stdout_bytes().is_empty(),
            "{context}; child output must not be mirrored to server stdout; actual: {:?}",
            server.stdout_bytes()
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
        b"moat: invalid invocation",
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
        b"moat: ",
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
fn client_without_server_reports_socket_failure_with_host_devshell_hint_and_exits_one() {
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
            "moat: hint: start the host devshell to launch the moat server\n",
        )
        .as_bytes(),
        "{context}; expected: structured socket diagnostic with host devshell hint; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_forwards_stdout_stderr_and_exit_status_without_mirroring_to_server_logs() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "fail-command",
        "printf 'child-out\\n'\nprintf 'child-err\\n' >&2\nexit 7",
    );
    let server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: child prints stdout and stderr then exits 7";
    assert_exit_code(&output, 7, context);
    assert_eq!(
        output.stdout,
        b"child-out\n",
        "{context}; expected stdout: {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"child-out\n"),
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        output.stderr,
        b"child-err\n",
        "{context}; expected stderr: {:?}; actual stderr: {:?}",
        String::from_utf8_lossy(b"child-err\n"),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; child stdout must not reach server stdout; actual: {:?}",
        server.stdout_bytes()
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "accepted '",
        &format!("{context}; server must log accepted commands"),
    );
    assert_contains(
        &server_stderr,
        "exited with status 7",
        &format!("{context}; server must log the exit status"),
    );
    assert_not_contains(
        &server_stderr,
        b"child-out",
        &format!("{context}; child stdout must not be mirrored into server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"child-err",
        &format!("{context}; child stderr must not be mirrored into server logs"),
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
        .current_dir(&root)
        .arg(&script)
        .args(forwarded)
        .output()
        .expect("moat client should run");

    let context = "input: option-like arguments after command";
    assert_success(&output, context);
    let expected = format!("{}\n", forwarded.join("\n"));
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected forwarded args on client stdout: {expected:?}; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "accepted '",
        &format!("{context}; server must log accepted commands"),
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
        .current_dir(&root)
        .arg("--")
        .arg("-dash-command")
        .arg("--help")
        .output()
        .expect("moat client should run");

    let context = "input: -- -dash-command --help";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"dash-ran\n",
        "{context}; expected stdout: {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"dash-ran\n"),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "accepted '-dash-command' '--help' in",
        &format!("{context}; expected server to receive command and trailing option verbatim"),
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
        .current_dir(&root)
        .args(&command_args)
        .output()
        .expect("moat client should run");

    let context = "input: literal raw arguments including non-UTF-8";
    assert_success(&output, context);
    let mut expected = Vec::new();
    for argument in &arguments {
        expected.extend_from_slice(argument.as_encoded_bytes());
        expected.push(0);
    }
    assert_eq!(
        output.stdout, expected,
        "{context}; client stdout must preserve literal raw argument bytes; actual: {:?}",
        output.stdout
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "two words",
        &format!("{context}; server command log must include forwarded argument text"),
    );
    assert_contains(
        &server_stderr,
        "dump-args",
        &format!("{context}; server command log must include the command path"),
    );
}

#[test]
fn server_logs_untrusted_arguments_escaped_in_formatted_single_lines() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "log-escaped-args", "exit 0");
    let server = Server::start(&root);
    let arguments = [
        OsString::from("line\nwith\rcarriage"),
        OsString::from("quote'back\\slash"),
        OsString::from_vec(vec![0xff, 0xfe]),
    ];
    let mut command = client(&root);
    command.current_dir(&root).arg(&script).args(&arguments);
    let output = command.output().expect("moat client should run");
    let context = "input: arguments with newline, control, quote, backslash, and non-UTF-8 bytes";
    assert_success(&output, context);

    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "{context}; expected readiness, acceptance, and outcome lines; actual stderr: {stderr:?}"
    );
    for line in &lines {
        assert_log_line_format(line);
    }
    assert_eq!(
        log_event(lines[0]),
        "listening on '.nix-moat/server.sock'",
        "{context}; expected readiness event; actual stderr: {stderr:?}"
    );
    let expected_acceptance = format!(
        "command 0: accepted '{}' 'line\\nwith\\rcarriage' \"quote'back\\\\slash\" '\\xff\\xfe' in '{}'",
        script.display(),
        root.display()
    );
    assert_eq!(
        log_event(lines[1]),
        expected_acceptance,
        "{context}; expected quoted and escaped acceptance event; actual stderr: {stderr:?}"
    );
    assert_eq!(
        log_event(lines[2]),
        "command 0: exited with status 0",
        "{context}; expected outcome event with command ID; actual stderr: {stderr:?}"
    );
}

#[test]
fn server_truncates_oversized_log_line_keeping_prefix_and_command_id() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "log-truncated-arg", "exit 0");
    let server = Server::start(&root);
    let large_argument = "y".repeat(5_000);
    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .arg(&large_argument)
        .output()
        .expect("moat client should run");
    let context = "input: forwarded argument producing oversized log line";
    assert_success(&output, context);

    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "{context}; expected readiness, acceptance, and outcome lines; actual stderr: {stderr:?}"
    );
    for line in &lines {
        assert_log_line_format(line);
    }
    let acceptance = lines[1];
    assert!(
        acceptance.len() < 4096,
        "{context}; expected finished log line at most 4096 bytes including newline; actual acceptance length: {}",
        acceptance.len() + 1
    );
    assert!(
        acceptance.contains(" INFO moat-server: command 0: accepted '"),
        "{context}; expected fixed prefix and command ID intact; actual acceptance: {acceptance:?}"
    );
    assert!(
        acceptance.ends_with(" ... [truncated]"),
        "{context}; expected truncation marker; actual acceptance tail: {:?}",
        &acceptance[acceptance.len().saturating_sub(60)..]
    );
    assert_eq!(
        log_event(lines[2]),
        "command 0: exited with status 0",
        "{context}; expected outcome event with command ID; actual stderr: {stderr:?}"
    );
}

#[test]
fn client_defaults_cwd_to_original_host_cwd_and_inherits_server_environment() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let subdir = root.join("nested").join("work");
    fs::create_dir_all(&subdir).expect("nested client cwd should be creatable");
    let script = write_script(
        &root,
        "inspect-environment",
        "pwd -P\nprintf '%s\\n' \"$MOAT_TEST_SERVER_ENV\"",
    );
    let _server = Server::start_with(
        &root,
        &[("MOAT_TEST_SERVER_ENV", "from-server")],
        Stdio::null(),
    );

    let output = client(&root)
        .current_dir(&subdir)
        .env("MOAT_TEST_SERVER_ENV", "from-client")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: client started in nested host cwd";
    assert_success(&output, context);
    let canonical_subdir = fs::canonicalize(&subdir).expect("nested cwd should canonicalize");
    let expected = format!("{}\nfrom-server\n", canonical_subdir.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected stdout for captured cwd: {:?}; actual stdout: {:?}",
        expected,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_uses_cwd_option_with_relative_lexical_dot_and_parent_components() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let client_cwd = root.join("nested").join("start");
    let target = root.join("nested").join("sibling");
    fs::create_dir_all(&client_cwd).expect("nested client cwd should be creatable");
    fs::create_dir_all(target.join("child")).expect("relative cwd target should be creatable");
    let script = write_script(&root, "print-cwd", "pwd -P");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&client_cwd)
        .arg("--cwd")
        .arg("../sibling/./child/..")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: relative --cwd ../sibling/./child/.. from nested host cwd";
    assert_success(&output, context);
    let canonical_target =
        fs::canonicalize(&target).expect("relative cwd target should canonicalize");
    let expected = format!("{}\n", canonical_target.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected child cwd {}, actual stdout: {:?}",
        canonical_target.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_clamps_relative_cwd_parent_components_at_filesystem_root() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "print-cwd", "pwd -P");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir("/")
        .arg("--cwd")
        .arg("../../../../..")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: relative --cwd ../../../../.. from host cwd /";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"/\n",
        "{context}; expected lexical cwd clamped to /, actual stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_passes_absolute_cwd_outside_project_root_unchanged() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let outside = workspace.path().join("outside project root");
    fs::create_dir(&outside).expect("outside project root directory should be creatable");
    let script = write_script(&root, "print-cwd", "pwd -P");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg(&outside)
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: absolute --cwd outside project root";
    assert_success(&output, context);
    let canonical_outside =
        fs::canonicalize(&outside).expect("outside project root directory should canonicalize");
    let expected = format!("{}\n", canonical_outside.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected child cwd {}, actual stdout: {:?}",
        canonical_outside.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_reports_missing_cwd_as_structured_diagnostic_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "never-runs", "printf 'never\\n'");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg("missing-dir")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let resolved = root.join("missing-dir");
    let context = "input: missing relative --cwd missing-dir";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        resolved.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured missing-cwd diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_reports_non_directory_cwd_as_structured_diagnostic_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    fs::write(root.join("not-a-dir"), b"file content")
        .expect("non-directory cwd target should be creatable");
    let script = write_script(&root, "never-runs", "printf 'never\\n'");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg("not-a-dir")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let resolved = root.join("not-a-dir");
    let context = "input: non-directory relative --cwd not-a-dir";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': Not a directory (os error 20)\n",
        resolved.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured non-directory cwd diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_sends_resolved_absolute_cwd_in_command_frame_for_relative_option() {
    use std::sync::mpsc;

    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let client_cwd = root.join("nested").join("start");
    let target = root.join("nested").join("sibling");
    fs::create_dir_all(&client_cwd).expect("nested client cwd should be creatable");
    fs::create_dir_all(&target).expect("relative cwd target should be creatable");
    let (cwd_sender, cwd_receiver) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        cwd_sender
            .send(command_cwd(&payload))
            .expect("fake server should send captured cwd");
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status");
    });

    let output = client(&root)
        .current_dir(&client_cwd)
        .arg("--cwd")
        .arg("../sibling/./")
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join()
        .expect("fake cwd-capturing server should finish");

    let context = "input: relative --cwd ../sibling/./";
    assert_success(&output, context);
    let sent_cwd = cwd_receiver
        .recv()
        .expect("fake server should have captured command cwd");
    let expected = target.as_os_str().as_bytes();
    assert_eq!(
        sent_cwd, expected,
        "{context}; expected command frame cwd bytes {expected:?}, actual: {sent_cwd:?}"
    );
    assert_eq!(
        sent_cwd.first(),
        Some(&b'/'),
        "{context}; command frame cwd must be absolute; actual: {:?}",
        String::from_utf8_lossy(&sent_cwd)
    );
}

#[test]
fn client_sends_absolute_cwd_option_bytes_unchanged_in_command_frame() {
    use std::sync::mpsc;

    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let absolute_cwd = format!("{}/./unchanged/..", root.display());
    let expected_cwd = absolute_cwd.as_bytes().to_vec();
    let (cwd_sender, cwd_receiver) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        cwd_sender
            .send(command_cwd(&payload))
            .expect("fake server should send captured cwd");
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status");
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg(&absolute_cwd)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join()
        .expect("fake cwd-capturing server should finish");

    let context = "input: absolute --cwd containing dot and parent components";
    assert_success(&output, context);
    let sent_cwd = cwd_receiver
        .recv()
        .expect("fake server should have captured command cwd");
    assert_eq!(
        sent_cwd, expected_cwd,
        "{context}; expected unchanged command frame cwd bytes {expected_cwd:?}, actual: {sent_cwd:?}"
    );
}

#[test]
fn client_resolves_relative_cwd_lexically_without_filesystem_lookup() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "print-cwd", "pwd -P");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg("does-not-exist/..")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: relative --cwd does-not-exist/.. where does-not-exist is absent";
    assert_success(&output, context);
    let canonical_root = fs::canonicalize(&root).expect("project root should canonicalize");
    let expected = format!("{}\n", canonical_root.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected lexical cwd {} without filesystem lookup, actual stdout: {:?}",
        canonical_root.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_resolves_relative_cwd_lexically_without_symlink_resolution() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let target = root.join("actual").join("inner");
    fs::create_dir_all(&target).expect("symlink target directory should be creatable");
    std::os::unix::fs::symlink(&target, root.join("link"))
        .expect("symlink for lexical cwd test should be creatable");
    let script = write_script(&root, "print-cwd", "pwd -P");
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg("--cwd")
        .arg("link/..")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: relative --cwd link/.. where link points to actual/inner";
    assert_success(&output, context);
    let canonical_root = fs::canonicalize(&root).expect("project root should canonicalize");
    let expected = format!("{}\n", canonical_root.display());
    assert_eq!(
        output.stdout,
        expected.as_bytes(),
        "{context}; expected lexical cwd {} rather than symlink target parent, actual stdout: {:?}",
        canonical_root.display(),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_forwards_stdin_raw_bytes_until_eof_and_closes_child_stdin() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "echo-stdin", "exec cat");
    let server = Server::start(&root);
    let payload = vec![0_u8, 1, 2, b'\n', 0xff, b'a', b'-', 0xfe];

    let mut child = client(&root)
        .current_dir(&root)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    {
        let mut stdin = child.stdin.take().expect("client stdin should be piped");
        stdin
            .write_all(&payload)
            .expect("test should write raw stdin bytes");
    }
    let output = child
        .wait_with_output()
        .expect("client should finish after stdin EOF");

    let context = "input: raw stdin payload including NUL and non-UTF-8 bytes";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, payload,
        "{context}; child stdin must receive raw bytes and forward cat output back; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn client_preserves_per_stream_byte_order_and_drains_output_before_exit() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "ordered-output",
        "i=0\nwhile [ \"$i\" -lt 50 ]; do\n  printf 'out-%03d\\n' \"$i\"\n  printf 'err-%03d\\n' \"$i\" >&2\n  i=$((i+1))\ndone\nprintf '\\377out-tail\\n'\nprintf '\\376err-tail\\n' >&2",
    );
    let server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: 50 numbered lines on each stream plus raw tails";
    assert_success(&output, context);
    let mut expected_stdout = Vec::new();
    let mut expected_stderr = Vec::new();
    for index in 0..50 {
        expected_stdout.extend_from_slice(format!("out-{index:03}\n").as_bytes());
        expected_stderr.extend_from_slice(format!("err-{index:03}\n").as_bytes());
    }
    expected_stdout.extend_from_slice(b"\xffout-tail\n");
    expected_stderr.extend_from_slice(b"\xfeerr-tail\n");
    assert_eq!(
        output.stdout, expected_stdout,
        "{context}; stdout bytes must preserve per-stream order and raw bytes; actual: {:?}",
        output.stdout
    );
    assert_eq!(
        output.stderr, expected_stderr,
        "{context}; stderr bytes must preserve per-stream order and raw bytes; actual: {:?}",
        output.stderr
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"out-000",
        &format!("{context}; child stdout must not be mirrored to server logs"),
    );
    assert_not_contains(
        &server_stderr,
        b"err-000",
        &format!("{context}; child stderr must not be mirrored to server logs"),
    );
}

#[test]
fn client_mirrors_child_signal_termination() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "signal-command",
        "printf 'before-signal\\n'\nkill -TERM $$",
    );
    let server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: child terminates itself with SIGTERM";
    assert_terminated_by_signal(&output, 15, context);
    assert_eq!(
        output.stdout, b"before-signal\n",
        "{context}; pre-signal output must be delivered before mirroring signal; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected no diagnostics on mirrored signal; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_contains(
        &server.stderr_bytes(),
        "signal",
        &format!("{context}; server must log signal termination"),
    );
}

#[test]
fn client_reports_spawn_enoent_as_127_and_server_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let missing = workspace.path().join("missing-command");
    let script = write_script(&root, "after-spawn-failure", "printf 'after\\n'");
    let server = Server::start(&root);

    let missing_output = client(&root)
        .current_dir(&root)
        .arg(&missing)
        .output()
        .expect("moat client should run");

    let context = format!("input: missing executable {missing:?}");
    assert_exit_code(&missing_output, 127, &context);
    assert_empty_stdout(&missing_output, &context);
    let stderr = String::from_utf8_lossy(&missing_output.stderr);
    assert!(
        stderr.starts_with(&format!("moat: cannot run '{}': ", missing.display())),
        "{context}; expected structured spawn diagnostic; actual: {stderr:?}"
    );
    assert_contains(
        &missing_output.stderr,
        "No such file or directory",
        &format!("{context}; expected OS error cause"),
    );

    let after_output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &after_output,
        "server must keep serving after spawn failure",
    );
    assert_eq!(
        after_output.stdout, b"after\n",
        "later command must run after spawn failure; actual: {:?}",
        after_output.stdout
    );
    let server_stderr = server.stderr_bytes();
    assert_contains(
        &server_stderr,
        "failed to start: cannot run",
        "server must log spawn failures",
    );
}

#[test]
fn client_reports_other_spawn_failure_as_126() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_non_executable_script(&root, "not-executable", "printf 'never\\n'");
    let server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = format!("input: non-executable script {script:?}");
    assert_exit_code(&output, 126, &context);
    assert_empty_stdout(&output, &context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!("moat: cannot run '{}': ", script.display())),
        "{context}; expected structured spawn diagnostic; actual: {stderr:?}"
    );
    assert_contains(
        &output.stderr,
        "Permission denied",
        &format!("{context}; expected permission cause"),
    );
    assert_contains(
        &server.stderr_bytes(),
        "failed to start: cannot run",
        "server must log other spawn failures",
    );
}

#[test]
fn client_reports_incompatible_old_server_with_manual_teardown_hint() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        let _ = read_test_frame(&mut stream);
        let _ = stream.shutdown(Shutdown::Write);
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join().expect("fake old server should finish");

    let context = "input: old server accepts and closes without hello";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("incompatible moat server"),
        "{context}; expected incompatible moat server summary; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("manual teardown"),
        "{context}; expected manual teardown hint; actual: {stderr:?}"
    );
}

#[test]
fn client_reports_server_protocol_version_mismatch_and_exits_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read client hello")
            .expect("client hello must arrive");
        assert_eq!(
            kind,
            wire::KIND_CLIENT_HELLO,
            "fake server expected client hello frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(
                wire::KIND_SERVER_HELLO,
                &server_hello_payload(wire::VERSION + 1),
            ))
            .expect("fake server should send mismatched server hello");
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join()
        .expect("fake version-mismatch server should finish");

    let context = "input: server sends protocol version 2";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("incompatible moat server") && stderr.contains("version"),
        "{context}; expected structured version mismatch diagnostic; actual: {stderr:?}"
    );
    assert!(
        stderr.contains("manual teardown"),
        "{context}; expected manual teardown hint; actual: {stderr:?}"
    );
}

#[test]
fn client_reports_connection_loss_mid_command_after_partial_output() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read client hello")
            .expect("client hello must arrive");
        assert_eq!(
            kind,
            wire::KIND_CLIENT_HELLO,
            "fake server expected client hello frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(
                wire::KIND_SERVER_HELLO,
                &server_hello_payload(wire::VERSION),
            ))
            .expect("fake server should send server hello");
        let (kind, _) = read_test_frame(&mut stream)
            .expect("fake server should read command")
            .expect("command frame must arrive");
        assert_eq!(
            kind,
            wire::KIND_COMMAND,
            "fake server expected command frame kind; actual: {kind:?}"
        );
        stream
            .write_all(&frame(wire::KIND_STDOUT_DATA, b"partial-out"))
            .expect("fake server should send partial stdout");
        stream
            .shutdown(Shutdown::Write)
            .expect("fake server should half-close its write side");
        let mut discarded = Vec::new();
        let _ = stream.read_to_end(&mut discarded);
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join()
        .expect("fake connection-loss server should finish");

    let context = "input: server sends partial output then closes before exit frame";
    assert_exit_code(&output, 1, context);
    assert_eq!(
        output.stdout, b"partial-out",
        "{context}; already-delivered partial output must reach client stdout; actual: {:?}",
        output.stdout
    );
    assert_contains(
        &output.stderr,
        "moat: cannot receive exit status from moat server:",
        &format!("{context}; expected structured connection-loss diagnostic"),
    );
}

#[test]
fn client_reports_handshake_transport_failure_without_manual_teardown_hint() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |stream| {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let length = libc::socklen_t::try_from(std::mem::size_of::<libc::linger>())
            .expect("linger option size should fit socklen_t");
        // SAFETY: `stream` is an open Unix socket and `linger` is a valid
        // option value of the stated length.
        let result = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                std::ptr::from_ref(&linger).cast(),
                length,
            )
        };
        assert_eq!(
            result,
            0,
            "input: fake server Unix stream; expected SO_LINGER reset setup result 0; actual: {result}, error: {:?}",
            io::Error::last_os_error()
        );
        drop(stream);
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join().expect("fake reset server should finish");

    let context = "input: server drops connection abruptly during client hello";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected_prefixes = [
        "moat: cannot receive moat server hello: ",
        "moat: cannot send moat client hello: ",
    ];
    assert!(
        expected_prefixes
            .iter()
            .any(|prefix| stderr.starts_with(prefix)),
        "{context}; expected structured transport diagnostic; expected prefix one of {expected_prefixes:?}; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("incompatible moat server"),
        "{context}; expected no incompatible-moat-server summary for transport failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("manual teardown"),
        "{context}; expected no manual teardown hint for transport failure; actual stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains("moat server hello: cannot")
            && !stderr.contains("moat client hello: cannot"),
        "{context}; expected no nested chained cannot cause; actual stderr: {stderr:?}"
    );
}

#[test]
fn client_reports_stdin_read_error_as_structured_exit_one_and_sends_eof() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let (eof_tx, eof_rx) = mpsc::channel();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        loop {
            match read_test_frame(&mut stream) {
                Ok(Some((kind, payload))) if kind == wire::KIND_STDIN_EOF => {
                    let _ = eof_tx.send(payload.is_empty());
                    let mut discarded = Vec::new();
                    let _ = stream.read_to_end(&mut discarded);
                    return;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = eof_tx.send(false);
                    return;
                }
            }
        }
    });
    let stdin_directory = root.join("stdin-directory");
    fs::create_dir(&stdin_directory).expect("test stdin directory should be creatable");
    let directory_stdin = File::open(&stdin_directory).expect("test stdin directory should open");
    let context = "input: client stdin is a directory descriptor";

    let output = run_client_with_stdin_timeout(
        client(&root).current_dir(&root).arg("/bin/true"),
        Stdio::from(directory_stdin),
        Duration::from_secs(5),
        context,
    );
    fake.join().expect("fake stdin-error server should finish");

    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("moat: cannot read 'stdin': "),
        "{context}; expected structured stdin read diagnostic; actual stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("Is a directory"),
        "{context}; expected directory-read OS error cause; actual stderr: {stderr:?}"
    );
    let sent_empty_eof = eof_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|error| {
            panic!("{context}; expected client to send stdin EOF frame; actual wait error: {error}")
        });
    assert!(
        sent_empty_eof,
        "{context}; expected empty STDIN_EOF frame before closing; actual sent_empty_eof: {sent_empty_eof}"
    );
}

#[test]
fn client_reports_server_chdir_failure_as_structured_exit_one() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        stream
            .write_all(&frame(
                wire::KIND_ERROR,
                &error_payload(wire::ERROR_CHDIR, "No such file or directory (os error 2)"),
            ))
            .expect("fake server should send chdir error");
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join().expect("fake chdir-error server should finish");

    let context = "input: server reports chdir failure for requested cwd";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    let expected = format!(
        "moat: cannot change working directory to '{}': No such file or directory (os error 2)\n",
        root.display()
    );
    assert_eq!(
        output.stderr,
        expected.as_bytes(),
        "{context}; expected structured chdir diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn server_rejects_client_version_mismatch_and_bad_magic_with_logs() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-handshake-reject", "printf 'served\\n'");
    let server = Server::start(&root);

    let mut wrong_version = connect_with_timeout(&root);
    wrong_version
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION + 1),
        ))
        .expect("wrong-version hello should be writable");
    wrong_version
        .shutdown(Shutdown::Write)
        .expect("wrong-version stream should half-close");
    let mut response = Vec::new();
    wrong_version
        .read_to_end(&mut response)
        .expect("wrong-version response should be readable");
    assert_eq!(
        response,
        frame(
            wire::KIND_SERVER_HELLO,
            &server_hello_payload(wire::VERSION)
        ),
        "server must advertise its version to a mismatched client; actual: {response:?}"
    );

    let mut wrong_magic = client_hello_payload(wire::VERSION);
    wrong_magic[0] ^= 0xff;
    let response = raw_exchange(&root, &frame(wire::KIND_CLIENT_HELLO, &wrong_magic));
    assert!(
        response.is_empty(),
        "server must close without executing on bad magic; actual: {response:?}"
    );

    wait_for_stderr_contains(
        &server,
        "client protocol version 2 does not match server version 1",
        "server must log client version mismatch",
    );
    wait_for_stderr_contains(
        &server,
        "client hello magic does not match",
        "server must log bad client magic",
    );

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "server must keep serving after handshake rejections",
    );
    assert_eq!(
        output.stdout, b"served\n",
        "valid command must run after handshake rejections; actual: {:?}",
        output.stdout
    );
}

fn log_event(line: &str) -> &str {
    let Some((_, event)) = line.split_once(" moat-server: ") else {
        panic!("log line must contain fixed moat-server prefix; actual: {line:?}");
    };
    event
}

fn assert_log_line_format(line: &str) {
    let Some((fixed, _)) = line.split_once(" moat-server: ") else {
        panic!("log line must contain fixed moat-server prefix; actual: {line:?}");
    };
    let Some((timestamp, level)) = fixed.split_once(' ') else {
        panic!("log line must contain timestamp and level; actual: {line:?}");
    };
    let bytes = timestamp.as_bytes();
    let timestamp_shape_ok = bytes.len() == 24
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'T'
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b':'
        && bytes[14..16].iter().all(u8::is_ascii_digit)
        && bytes[16] == b':'
        && bytes[17..19].iter().all(u8::is_ascii_digit)
        && bytes[19] == b'.'
        && bytes[20..23].iter().all(u8::is_ascii_digit)
        && bytes[23] == b'Z';
    assert!(
        timestamp_shape_ok,
        "log timestamp must be UTC RFC 3339 with millisecond precision; actual line: {line:?}"
    );
    assert!(
        matches!(level, "ERROR" | "WARNING" | "INFO" | "DEBUG"),
        "log level must be ERROR, WARNING, INFO, or DEBUG; actual line: {line:?}"
    );
}

fn assert_log_lines_timestamp_order(stderr: &str) {
    let mut previous: Option<&str> = None;
    for line in stderr.lines() {
        assert_log_line_format(line);
        let timestamp = &line[..24];
        if let Some(previous) = previous {
            assert!(
                previous <= timestamp,
                "log timestamps must agree with serialized line order; previous: {previous}, current: {timestamp}, line: {line:?}"
            );
        }
        previous = Some(timestamp);
    }
}

fn wait_for_stderr_contains(server: &Server, needle: &str, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = server.stderr_text();
        if stderr.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected log to contain {needle:?}; actual stderr: {stderr:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_stderr_occurrences(server: &Server, needle: &[u8], minimum: usize, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stderr = server.stderr_bytes();
        let count = count_occurrences(&stderr, needle);
        if count >= minimum {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}; expected at least {minimum} occurrences of {:?}; actual count: {count}; stderr: {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&stderr)
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn server_rejects_old_argv_only_payload_without_executing() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let marker = root.join("old-argv-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = write_script(
        &root,
        "old-argv-command",
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let server = Server::start(&root);
    let old_payload = encode_old_argv_payload(&[script.as_os_str().as_bytes()]);

    let response = raw_exchange(&root, &old_payload);

    assert!(
        response.is_empty(),
        "new server must close old argv-only connection without response; actual: {response:?}"
    );
    let marker_exists = marker.exists();
    assert!(
        !marker_exists,
        "input: old argv-only bytes; expected marker {marker:?} absent; actual marker_exists: {marker_exists}"
    );
    let stderr = server.stderr_text();
    assert!(
        stderr.contains("rejected connection")
            && (stderr.contains("oversized") || stderr.contains("malformed")),
        "new server must log old connection rejection; actual stderr: {stderr:?}"
    );
}

#[test]
fn server_rejects_relative_cwd_with_log_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let marker = root.join("relative-cwd-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = write_script(
        &root,
        "relative-cwd-command",
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let server = Server::start(&root);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(&[script.as_os_str().as_bytes()], b"relative/path", &[]),
    );

    let responses = raw_session(&root, &[command]);

    assert!(
        responses.is_empty(),
        "relative cwd must be rejected without response frames; actual: {responses:?}"
    );
    let marker_exists = marker.exists();
    assert!(
        !marker_exists,
        "input: relative cwd command; expected marker {marker:?} absent; actual marker_exists: {marker_exists}"
    );
    wait_for_stderr_contains(
        &server,
        "command working directory is not absolute",
        "server must log relative cwd rejection",
    );

    let follow_up = write_script(&root, "after-relative-cwd", "printf 'ok\\n'");
    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run");
    assert_success(&output, "server must serve after relative cwd rejection");
    assert_eq!(
        output.stdout, b"ok\n",
        "valid command must run after relative cwd rejection; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_rejects_stdin_data_beyond_granted_credit_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release-overrun");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "credit-overrun-command",
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release-overrun ]; do
  sleep 0.02
done"#,
    );
    let follow_up = write_script(&root, "after-overrun", "printf 'after-overrun\\n'");
    let server = Server::start(&root);
    let context = "input: raw client sends stdin data beyond actually granted credit";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual kind: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("started"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);

    let pipe_capacity = default_pipe_capacity(context);
    let replenish = 64 * 1024_usize;
    let max_granted = wire::INITIAL_CREDIT + (pipe_capacity / replenish) * replenish;
    let frames_to_send = max_granted / wire::MAX_PAYLOAD + 2;
    let payload = vec![b'c'; wire::MAX_PAYLOAD];
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("credit-overrun stream should accept write timeout");
    for index in 0..frames_to_send {
        let frame = frame(wire::KIND_STDIN_DATA, &payload);
        if let Err(error) = stream.write_all(&frame) {
            assert!(
                index > 0,
                "{context}; expected server to accept stdin frames until credit overrun; actual write error on frame {index}: {error}"
            );
            break;
        }
    }

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; overrun must terminate command group"),
    );
    wait_for_stderr_contains(
        &server,
        "malformed frame: peer exceeded granted stdin credit",
        &format!("{context}; server must reject overrun as malformed"),
    );
    assert_not_contains(
        &server.stderr_bytes(),
        b"peer sent",
        &format!("{context}; overrun rejection must not echo wire byte counts"),
    );
    drop(stream);

    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after credit overrun");
    assert_success(
        &output,
        "input: follow-up command after credit overrun; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"after-overrun\n",
        "input: follow-up command after credit overrun; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-overrun\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_reports_chdir_failure_as_structured_error_frame() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let missing = root.join("missing-dir");
    let script = write_script(&root, "unused-chdir", "printf 'never\\n'");
    let server = Server::start(&root);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            missing.as_os_str().as_bytes(),
            &[],
        ),
    );

    let responses = raw_session(&root, &[command]);

    let error_payload = find_frame(&responses, wire::KIND_ERROR)
        .expect("server must send structured error frame for chdir failure");
    assert_eq!(
        error_payload.first(),
        Some(&wire::ERROR_CHDIR),
        "chdir failure error frame must carry chdir classification; actual: {:?}",
        error_payload.first()
    );
    let message = String::from_utf8_lossy(&error_payload[1..]);
    assert!(
        message.contains("No such file or directory"),
        "chdir error message must carry OS cause; actual: {message:?}"
    );
    assert!(
        find_frame(&responses, wire::KIND_EXIT_STATUS).is_none(),
        "input: chdir failure; expected: no exit status frame; actual exit status payload: {:?}",
        find_frame(&responses, wire::KIND_EXIT_STATUS)
    );
    wait_for_stderr_contains(
        &server,
        "failed to start: cannot change directory",
        "server must log chdir failure",
    );
}

#[test]
fn server_applies_raw_env_overrides_for_one_command_without_logging_values() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "show-env", "exec env");
    let server = Server::start_with(&root, &[("MOAT_OVERRIDE", "server-value")], Stdio::null());
    let raw_key: Vec<u8> = vec![b'R', 0xff, b'_', b'K'];
    let raw_value: Vec<u8> = vec![b'v', 0xfe, b'!', b'='];
    let mut expected_pair = raw_key.clone();
    expected_pair.push(b'=');
    expected_pair.extend_from_slice(&raw_value);
    let command = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            root.as_os_str().as_bytes(),
            &[(&raw_key, &raw_value), (b"MOAT_OVERRIDE", b"secret-value")],
        ),
    );

    let responses = raw_session(&root, &[command, frame(wire::KIND_STDIN_EOF, &[])]);

    assert_eq!(
        raw_exit_code(&responses),
        Some(0),
        "command with env overrides must exit 0; actual: {:?}",
        raw_exit_code(&responses)
    );
    let stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
    let position = find_subslice(&stdout, &expected_pair).unwrap_or_else(|| {
        panic!(
            "raw env key/value bytes must appear in child environment; expected bytes: {expected_pair:?}; actual stdout: {:?}",
            String::from_utf8_lossy(&stdout)
        )
    });
    assert!(
        position < stdout.len(),
        "input: raw env override pair; expected: found in child env output; actual position: {position}, stdout length: {}",
        stdout.len()
    );
    assert_contains(
        &stdout,
        "MOAT_OVERRIDE=secret-value",
        "explicit env override must replace server inherited value",
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"secret-value",
        "server logs must never include env override values",
    );
    assert_not_contains(
        &server_stderr,
        &raw_value,
        "server logs must never include raw env override values",
    );

    let next_script = write_script(
        &root,
        "check-env-isolation",
        "printf '%s\\n' \"$MOAT_OVERRIDE\"",
    );
    let output = client(&root)
        .current_dir(&root)
        .arg(&next_script)
        .output()
        .expect("moat client should run");
    assert_success(&output, "server must serve after env override command");
    assert_eq!(
        output.stdout, b"server-value\n",
        "env overrides must apply only to the overridden forwarded command; actual: {:?}",
        output.stdout
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow exercises every rejected frame class then server recovery"
)]
fn server_rejects_malformed_truncated_and_oversized_frames_while_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-bad-frames", "printf 'after-bad\\n'");
    let server = Server::start(&root);

    let malformed = frame(
        wire::KIND_COMMAND,
        &command_payload(
            &[script.as_os_str().as_bytes()],
            root.as_os_str().as_bytes(),
            &[],
        ),
    );
    let wrong_kind_response = raw_exchange(&root, &malformed);
    assert!(
        wrong_kind_response.is_empty(),
        "unexpected frame kind must close connection without response; actual: {wrong_kind_response:?}"
    );

    let bad_command = frame(wire::KIND_COMMAND, b"garbage");
    let bad_command_responses = raw_session(&root, &[bad_command]);
    assert!(
        bad_command_responses.is_empty(),
        "malformed command frame must produce no response frames; actual: {bad_command_responses:?}"
    );

    let mut truncated = connect_with_timeout(&root);
    truncated
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("truncated test handshake should write client hello");
    let hello = read_test_frame(&mut truncated)
        .expect("truncated test should read server hello")
        .expect("truncated test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "truncated test expected server hello kind; actual: {:?}",
        hello.0
    );
    let mut partial_command = frame_header(wire::KIND_COMMAND, 10);
    partial_command.extend_from_slice(b"ab");
    truncated
        .write_all(&partial_command)
        .expect("truncated command bytes should be writable");
    drop(truncated);

    let oversized_data_header = frame_header(
        wire::KIND_STDIN_DATA,
        u32::try_from(wire::MAX_PAYLOAD + 1).expect("payload limit should fit in u32"),
    );
    let mut oversized_data = connect_with_timeout(&root);
    oversized_data
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("oversized data test handshake should write client hello");
    let hello = read_test_frame(&mut oversized_data)
        .expect("oversized data test should read server hello")
        .expect("oversized data test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "oversized data test expected server hello kind; actual: {:?}",
        hello.0
    );
    oversized_data
        .write_all(&oversized_data_header)
        .expect("oversized data header should be writable");
    drop(oversized_data);

    let oversized_command_length = u32::try_from(wire::MAX_COMMAND_FRAME - wire::HEADER_BYTES + 1)
        .expect("oversized command length should fit in u32");
    let oversized_command_header = frame_header(wire::KIND_COMMAND, oversized_command_length);
    let mut oversized_command = connect_with_timeout(&root);
    oversized_command
        .write_all(&frame(
            wire::KIND_CLIENT_HELLO,
            &client_hello_payload(wire::VERSION),
        ))
        .expect("oversized command test handshake should write client hello");
    let hello = read_test_frame(&mut oversized_command)
        .expect("oversized command test should read server hello")
        .expect("oversized command test expected server hello");
    assert_eq!(
        hello.0,
        wire::KIND_SERVER_HELLO,
        "oversized command test expected server hello kind; actual: {:?}",
        hello.0
    );
    oversized_command
        .write_all(&oversized_command_header)
        .expect("oversized command header should be writable");
    drop(oversized_command);

    wait_for_stderr_contains(
        &server,
        "malformed frame",
        "server must log malformed frames",
    );
    wait_for_stderr_contains(
        &server,
        "truncated frame",
        "server must log truncated frames",
    );
    wait_for_stderr_occurrences(
        &server,
        b"oversized frame",
        2,
        "server must log both data and command oversized frames",
    );
    let stderr = server.stderr_bytes();
    let oversized_count = count_occurrences(&stderr, b"oversized frame");
    assert!(
        oversized_count >= 2,
        "server must log both data and command oversized frames; actual count: {oversized_count}; stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(&output, "server must keep serving after malformed frames");
    assert_eq!(
        output.stdout, b"after-bad\n",
        "valid command must run after malformed frames; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_accepts_valid_raw_command_below_one_mebibyte_cap() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "count-args", "printf '%s' \"$#\"");
    let server = Server::start(&root);

    let mut arguments: Vec<Vec<u8>> = vec![script.as_os_str().as_bytes().to_vec()];
    for _ in 0..100 {
        arguments.push(vec![b'x'; 8_000]);
    }
    let borrowed: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
    let payload = command_payload(&borrowed, root.as_os_str().as_bytes(), &[]);
    let total_frame_bytes = wire::HEADER_BYTES + payload.len();
    assert!(
        total_frame_bytes < wire::MAX_COMMAND_FRAME && total_frame_bytes > 800_000,
        "precondition: expected command frame in (800_000, {}) bytes; actual: {total_frame_bytes}",
        wire::MAX_COMMAND_FRAME
    );

    let responses = raw_session(&root, &[frame(wire::KIND_COMMAND, &payload)]);

    let exit_code = raw_exit_code(&responses);
    assert_eq!(
        exit_code,
        Some(0),
        "input: raw valid command below 1 MiB cap; expected exit code 0; actual: {exit_code:?}"
    );
    let actual_stdout = collect_data(&responses, wire::KIND_STDOUT_DATA);
    assert_eq!(
        actual_stdout,
        b"100",
        "input: 100 forwarded arguments; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"100"),
        String::from_utf8_lossy(&actual_stdout)
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "input: raw valid command output; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn server_runs_forwarded_commands_concurrently() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let first_script = write_script(
        &root,
        "first-concurrent",
        ": > first.started\nwhile [ ! -e second.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\nprintf 'first-end\\n'",
    );
    let second_script = write_script(
        &root,
        "second-concurrent",
        ": > second.started\nwhile [ ! -e first.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\nprintf 'second-end\\n'",
    );
    let server = Server::start(&root);

    // Workflow: start both clients before either can leave its barrier.
    let mut first_command = client(&root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first concurrent client");
    let mut second_command = client(&root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second concurrent client");
    let deadline = Instant::now() + Duration::from_secs(10);

    let first_output = first.wait(deadline, "input: first concurrent client");
    let second_output = second.wait(deadline, "input: second concurrent client");

    let context = "input: two clients waiting on each other's started marker";
    assert_success(&first_output, &format!("{context}; first client"));
    assert_success(&second_output, &format!("{context}; second client"));
    assert_eq!(
        first_output.stdout, b"first-end\n",
        "{context}; first client expected its own output; actual: {:?}",
        first_output.stdout
    );
    assert_eq!(
        second_output.stdout, b"second-end\n",
        "{context}; second client expected its own output; actual: {:?}",
        second_output.stdout
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn server_isolates_stdout_and_stderr_across_concurrent_connections() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script_body = |name: &str, peer: &str| {
        format!(
            ": > {name}.started\nwhile [ ! -e {peer}.started ]; do\n  if [ -e release ]; then exit 90; fi\ndone\ni=0\nwhile [ \"$i\" -lt 50 ]; do\n  printf '{name}-out-%03d\\n' \"$i\"\n  printf '{name}-err-%03d\\n' \"$i\" >&2\n  i=$((i+1))\ndone\nprintf '{name}-tail-out\\n'\nprintf '{name}-tail-err\\n' >&2"
        )
    };
    let first_script = write_script(&root, "first-isolated", &script_body("first", "second"));
    let second_script = write_script(&root, "second-isolated", &script_body("second", "first"));
    let server = Server::start(&root);

    // Workflow: run two clients whose output overlaps after a shared barrier.
    let mut first_command = client(&root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first isolated client");
    let mut second_command = client(&root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second isolated client");
    let deadline = Instant::now() + Duration::from_secs(10);
    let first_output = first.wait(deadline, "input: first isolated client");
    let second_output = second.wait(deadline, "input: second isolated client");

    let expected = |name: &str| {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for index in 0..50 {
            stdout.extend_from_slice(format!("{name}-out-{index:03}\n").as_bytes());
            stderr.extend_from_slice(format!("{name}-err-{index:03}\n").as_bytes());
        }
        stdout.extend_from_slice(format!("{name}-tail-out\n").as_bytes());
        stderr.extend_from_slice(format!("{name}-tail-err\n").as_bytes());
        (stdout, stderr)
    };
    let (expected_first_stdout, expected_first_stderr) = expected("first");
    let (expected_second_stdout, expected_second_stderr) = expected("second");
    let context = "input: two concurrent clients emitting numbered stdout and stderr";
    assert_success(&first_output, &format!("{context}; first client"));
    assert_success(&second_output, &format!("{context}; second client"));
    assert_eq!(
        first_output.stdout, expected_first_stdout,
        "{context}; first client stdout must contain only first command output; actual: {:?}",
        first_output.stdout
    );
    assert_eq!(
        first_output.stderr, expected_first_stderr,
        "{context}; first client stderr must contain only first command stderr; actual: {:?}",
        first_output.stderr
    );
    assert_eq!(
        second_output.stdout, expected_second_stdout,
        "{context}; second client stdout must contain only second command output; actual: {:?}",
        second_output.stdout
    );
    assert_eq!(
        second_output.stderr, expected_second_stderr,
        "{context}; second client stderr must contain only second command stderr; actual: {:?}",
        second_output.stderr
    );
    let server_stderr = server.stderr_bytes();
    for forbidden in [
        "first-out-000",
        "first-err-000",
        "second-out-000",
        "second-err-000",
    ] {
        assert_not_contains(
            &server_stderr,
            forbidden.as_bytes(),
            &format!("{context}; child output must not reach server logs"),
        );
    }
    assert!(
        server.stdout_bytes().is_empty(),
        "{context}; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies write-time ordering and timestamp agreement for interleaved command logs"
)]
fn server_logs_concurrent_commands_in_write_order_not_connection_arrival_order() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release-first");
    let _release_guard = PanicRelease::new(release.clone());
    let first_script = write_script(
        &root,
        "first-logged",
        ": > first.started\nwhile [ ! -e release-first ]; do :; done\nprintf 'first-done\\n'",
    );
    let second_script = write_script(&root, "second-logged", "printf 'second-done\\n'");
    let server = Server::start(&root);

    let mut first_command = client(&root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: gated first logged client");
    wait_for_path(
        &root.join("first.started"),
        "input: first logged command start",
    );
    let first_command_line = format!(
        "command 0: accepted '{}' in '{}'",
        first_script.display(),
        root.display()
    );
    wait_for_stderr_contains(
        &server,
        &first_command_line,
        "server must log the first command while it runs",
    );

    let mut second_command = client(&root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second logged client");
    let deadline = Instant::now() + Duration::from_secs(10);
    let second_output = second.wait(deadline, "input: second logged client");
    assert_success(
        &second_output,
        "second logged client must finish while first is gated",
    );
    assert_eq!(
        second_output.stdout, b"second-done\n",
        "second logged client must receive its own output before first is released; actual: {:?}",
        second_output.stdout
    );

    let second_command_line = format!(
        "command 1: accepted '{}' in '{}'",
        second_script.display(),
        root.display()
    );
    wait_for_stderr_contains(
        &server,
        &second_command_line,
        "server must log the second command while first is gated",
    );
    wait_for_stderr_contains(
        &server,
        "command 1: exited with status 0",
        "server must log the second exit while first is gated",
    );
    let stderr_before_release = server.stderr_text();
    assert_log_lines_timestamp_order(&stderr_before_release);
    let events_before_release: Vec<String> = stderr_before_release
        .lines()
        .map(|line| log_event(line).to_owned())
        .collect();
    assert_eq!(
        events_before_release,
        vec![
            "listening on '.nix-moat/server.sock'".to_owned(),
            first_command_line.clone(),
            second_command_line.clone(),
            "command 1: exited with status 0".to_owned(),
        ],
        "log lines before releasing first must follow write time, not group by connection; actual: {events_before_release:?}"
    );

    fs::write(&release, b"release\n").expect("test should release the first command gate");
    let first_output = first.wait(deadline, "input: gated first logged client");
    assert_success(
        &first_output,
        "first logged client must finish after gate release",
    );
    assert_eq!(
        first_output.stdout, b"first-done\n",
        "first logged client must receive its own output; actual: {:?}",
        first_output.stdout
    );

    let final_stderr = server.stderr_text();
    assert_log_lines_timestamp_order(&final_stderr);
    let final_events: Vec<String> = final_stderr
        .lines()
        .map(|line| log_event(line).to_owned())
        .collect();
    assert_eq!(
        final_events,
        vec![
            "listening on '.nix-moat/server.sock'".to_owned(),
            first_command_line,
            second_command_line,
            "command 1: exited with status 0".to_owned(),
            "command 0: exited with status 0".to_owned(),
        ],
        "final log must preserve write-time order with complete serialized lines; actual: {final_events:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts concurrent commands and verifies every serialized log event"
)]
fn server_serializes_log_lines_from_concurrent_commands() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release.clone());
    let client_count = 4_usize;
    let server = Server::start(&root);
    let mut clients = Vec::new();
    let mut forwarded_commands = Vec::new();
    for index in 0..client_count {
        let script = write_script(
            &root,
            &format!("serialized-{index}"),
            &format!(
                ": > started-{index}\nwhile [ ! -e release ]; do\n  sleep 0.01\ndone\nprintf 'client-{index}-done\\n'"
            ),
        );
        let token = format!("{index:02}-{}", "x".repeat(1024));
        forwarded_commands.push((script.clone(), token.clone()));
        let mut command = client(&root);
        command.current_dir(&root).arg(&script).arg(&token);
        clients.push(RunningClient::spawn(
            command,
            &format!("input: serialized log client {index}"),
        ));
    }
    for index in 0..client_count {
        wait_for_path(
            &root.join(format!("started-{index}")),
            &format!("input: serialized log client {index} started marker"),
        );
    }
    fs::write(&release, b"release\n").expect("test should release all serialized log clients");
    for (index, client_run) in clients.into_iter().enumerate() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let output = client_run.wait(deadline, &format!("input: serialized log client {index}"));
        assert_success(&output, &format!("input: serialized log client {index}"));
        let expected_stdout = format!("client-{index}-done\n");
        assert_eq!(
            output.stdout,
            expected_stdout.as_bytes(),
            "input: serialized log client {index}; expected stdout {expected_stdout:?}; actual stdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    let stderr = server.stderr_bytes();
    assert!(
        stderr.ends_with(b"\n"),
        "input: concurrent log lines; expected trailing newline; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    let stderr_text = std::str::from_utf8(&stderr).expect("server log output must be UTF-8");
    assert_log_lines_timestamp_order(stderr_text);
    let lines: Vec<&str> = stderr_text.lines().collect();
    assert_eq!(
        lines.len(),
        1 + client_count * 2,
        "input: {client_count} concurrent long commands; expected readiness, acceptance, and outcome line per command; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        log_event(lines[0]),
        "listening on '.nix-moat/server.sock'",
        "expected readiness event first; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    let mut events_by_command_id: HashMap<String, Vec<String>> = HashMap::new();
    for line in &lines[1..] {
        let event = log_event(line);
        let (command_field, event_body) = event
            .strip_prefix("command ")
            .and_then(|rest| rest.split_once(": "))
            .unwrap_or_else(|| panic!("expected command-scoped event; actual line: {line:?}"));
        events_by_command_id
            .entry(command_field.to_owned())
            .or_default()
            .push(event_body.to_owned());
    }
    assert_eq!(
        events_by_command_id.len(),
        client_count,
        "input: {client_count} concurrent commands; expected unique command IDs; actual keys: {:?}; stderr: {:?}",
        events_by_command_id.keys().collect::<Vec<_>>(),
        String::from_utf8_lossy(&stderr)
    );
    let mut assigned_ids = HashSet::new();
    for (script, token) in &forwarded_commands {
        let expected_prefix = format!("accepted '{}'", script.display());
        let matching: Vec<&String> = events_by_command_id
            .iter()
            .filter(|(_, events)| {
                events
                    .iter()
                    .any(|event| event.starts_with(&expected_prefix))
            })
            .map(|(command_id, _)| command_id)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "expected one accepted event per forwarded script {}; actual: {:?}; stderr: {:?}",
            script.display(),
            events_by_command_id,
            String::from_utf8_lossy(&stderr)
        );
        let command_id = matching[0].clone();
        assert!(
            assigned_ids.insert(command_id.clone()),
            "each command ID must map to one script; duplicate assignment: {command_id}; stderr: {:?}",
            String::from_utf8_lossy(&stderr)
        );
        let expected_accepted = format!(
            "command {command_id}: accepted '{}' '{token}' in '{}'",
            script.display(),
            root.display()
        );
        let events = &events_by_command_id[&command_id];
        assert_eq!(
            events.len(),
            2,
            "each command must log acceptance and outcome; actual events for command {command_id}: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| { format!("command {command_id}: {event}") == expected_accepted }),
            "expected complete accepted event {expected_accepted:?}; actual events: {events:?}"
        );
        assert!(
            events.iter().any(|event| event == "exited with status 0"),
            "expected complete exited event for command {command_id}; actual events: {events:?}"
        );
    }
}

#[test]
fn server_serves_other_connections_when_malformed_connection_is_rejected() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release.clone());
    let active_script = write_script(
        &root,
        "active-during-rejection",
        ": > active.started\nwhile [ ! -e release ]; do :; done\nprintf 'active-done\\n'",
    );
    let follow_up_script =
        write_script(&root, "follow-up-during-rejection", "printf 'follow-up\\n'");
    let server = Server::start(&root);

    let mut active_command = client(&root);
    active_command.current_dir(&root).arg(&active_script);
    let active = RunningClient::spawn(active_command, "input: active command during rejection");
    wait_for_path(
        &root.join("active.started"),
        "input: active command before malformed connection",
    );

    let mut malformed = connect_with_timeout(&root);
    malformed
        .write_all(&frame(wire::KIND_COMMAND, b"not a handshake"))
        .expect("malformed handshake should be writable");
    malformed
        .shutdown(Shutdown::Write)
        .expect("malformed handshake should half-close");
    wait_for_stderr_contains(
        &server,
        "expected client magic/version frame",
        "server must reject malformed connection while active command runs",
    );
    let mut malformed_response = Vec::new();
    match malformed.read_to_end(&mut malformed_response) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("malformed connection response should be readable: {error}"),
    }
    assert!(
        malformed_response.is_empty(),
        "malformed connection must be closed without response; actual: {malformed_response:?}"
    );

    let mut follow_up_command = client(&root);
    follow_up_command.current_dir(&root).arg(&follow_up_script);
    let follow_up = RunningClient::spawn(
        follow_up_command,
        "input: follow-up command after rejection",
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let follow_up_output = follow_up.wait(deadline, "input: follow-up command after rejection");
    assert_success(
        &follow_up_output,
        "input: follow-up command while malformed connection is rejected",
    );
    assert_eq!(
        follow_up_output.stdout, b"follow-up\n",
        "valid connection must run while another command is active and malformed connection rejected; actual: {:?}",
        follow_up_output.stdout
    );

    fs::write(&release, b"release\n").expect("test should release the active command");
    let active_output = active.wait(deadline, "input: active command during rejection");
    assert_success(
        &active_output,
        "active command must survive malformed connection",
    );
    assert_eq!(
        active_output.stdout, b"active-done\n",
        "active command output must be delivered after malformed connection rejection; actual: {:?}",
        active_output.stdout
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

    let server = Server::start(&root);
    assert_mode(
        &moat_dir,
        0o700,
        "existing moat directory must be tightened to private mode",
    );
    let script = write_script(&root, "after-stale", "printf 'stale-replaced\\n'");
    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        &format!("input: script {script:?}; server must replace the stale socket and serve"),
    );
    assert_eq!(
        output.stdout,
        b"stale-replaced\n",
        "input: command after stale socket replacement; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"stale-replaced\n"),
        String::from_utf8_lossy(&output.stdout)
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
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");

    assert_success(
        &output,
        "client and server must work via relative socket in long root",
    );
    assert_eq!(
        output.stdout, b"long-ok\n",
        "command must execute under long project root and return output to client; actual: {:?}",
        output.stdout
    );
    assert!(
        server.stdout_bytes().is_empty(),
        "input: mirrored child output check; expected: empty server stdout; actual: {:?}",
        String::from_utf8_lossy(&server.stdout_bytes())
    );
}

#[test]
fn server_handles_empty_connections_harmlessly() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "after-empty", "printf 'after-empty\\n'");
    let server = Server::start(&root);

    let empty_response = raw_exchange(&root, b"");
    assert!(
        empty_response.is_empty(),
        "input: empty EOF connection; expected: no response bytes; actual: {empty_response:?}"
    );
    {
        let stream = UnixStream::connect(&server.socket).expect("empty probe should connect");
        drop(stream);
    }
    let stderr = server.stderr_text();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "input: empty connections; expected only readiness log; actual stderr: {stderr:?}"
    );
    assert!(
        lines[0].contains("INFO moat-server: listening on '.nix-moat/server.sock'"),
        "input: empty connections; expected readiness log; actual stderr: {stderr:?}"
    );

    let output = client(&root)
        .current_dir(&root)
        .arg(&script)
        .output()
        .expect("moat client should run");
    assert_success(
        &output,
        "input: valid command; server must serve after empty connections",
    );
    assert_eq!(
        output.stdout,
        b"after-empty\n",
        "input: valid command after empty connections; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-empty\n"),
        String::from_utf8_lossy(&output.stdout)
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

    let output_a = client(&root_a)
        .current_dir(&root_a)
        .arg(&script_a)
        .output()
        .expect("client for root A should run");
    let output_b = client(&root_b)
        .current_dir(&root_b)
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
    assert_eq!(
        output_a.stdout,
        expected_a.as_bytes(),
        "input: root A {root_a:?}; expected client A stdout: {expected_a:?}; actual: {:?}",
        output_a.stdout
    );
    assert_eq!(
        output_b.stdout,
        expected_b.as_bytes(),
        "input: root B {root_b:?}; expected client B stdout: {expected_b:?}; actual: {:?}",
        output_b.stdout
    );
    assert!(
        server_a.stdout_bytes().is_empty() && server_b.stdout_bytes().is_empty(),
        "input: both project roots; expected: empty server stdout for both; actual server A stdout={:?}, server B stdout={:?}",
        String::from_utf8_lossy(&server_a.stdout_bytes()),
        String::from_utf8_lossy(&server_b.stdout_bytes())
    );
    let a_marker_in_a = root_a.join("marker-a").exists();
    let a_marker_in_b = root_b.join("marker-a").exists();
    assert!(
        a_marker_in_a && !a_marker_in_b,
        "input: root A command; expected marker-a only in root A (true) and absent from root B (false); actual in root A: {a_marker_in_a}, in root B: {a_marker_in_b}"
    );
    let b_marker_in_b = root_b.join("marker-b").exists();
    let b_marker_in_a = root_a.join("marker-b").exists();
    assert!(
        b_marker_in_b && !b_marker_in_a,
        "input: root B command; expected marker-b only in root B (true) and absent from root A (false); actual in root B: {b_marker_in_b}, in root A: {b_marker_in_a}"
    );
}

#[test]
fn client_rejects_command_frame_over_one_mebibyte_before_connecting() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let mut command = client(&root);
    command.current_dir(&root).arg("oversized-command");
    for _ in 0..33 {
        command.arg(OsString::from("x".repeat(32 * 1024)));
    }
    let output = command
        .output()
        .expect("moat client should run and reject oversized command");

    let context = "input: command arguments exceed 1 MiB command frame cap";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot encode command frame: oversized frame",
        &format!("{context}; expected structured command frame limit diagnostic"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks initial window, blocking, replenishment, and exit"
)]
fn server_bounds_output_to_initial_credit_until_client_grants_more() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "large-output",
        &format!("head -c {} /dev/zero", wire::OUTPUT_BYTES_OVER_WINDOW),
    );
    let _server = Server::start(&root);
    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "test handshake expected server hello kind; actual kind: 0x{hello_kind:02x}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "test handshake expected matching server version; actual: {hello_payload:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");

    let mut received = Vec::new();
    while received.len() < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("server should send stdout frame")
            .expect("server must keep sending stdout until the credit window is exhausted");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "expected stdout data while draining initial credit; actual kind: 0x{kind:02x}"
        );
        received.extend_from_slice(&payload);
    }
    assert_eq!(
        received.len(),
        wire::INITIAL_CREDIT,
        "server must send exactly the initial credit window before blocking; actual bytes: {}",
        received.len()
    );

    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("test stream should accept short read timeout");
    match read_test_frame(&mut stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        other => panic!(
            "expected no server frames after initial credit window was exhausted; actual: {other:?}"
        ),
    }
    stream
        .set_read_timeout(Some(SERVER_READ_TIMEOUT))
        .expect("test stream should restore read timeout");

    stream
        .write_all(&frame(
            wire::KIND_CREDIT,
            &credit_payload(u32::try_from(wire::INITIAL_CREDIT).expect("credit fits in u32")),
        ))
        .expect("raw credit frame should be writable");

    let exit_code;
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("server should send frames after credit grant")
            .expect("server must send exit status after credited output");
        match kind {
            wire::KIND_STDOUT_DATA => received.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "expected normal exit status after output; actual: {status_kind}"
                );
                exit_code = value;
                break;
            }
            other => panic!("unexpected frame kind 0x{other:02x} after credit grant"),
        }
    }
    assert_eq!(
        exit_code, 0,
        "input: child producing credited output; expected exit code 0; actual: {exit_code}"
    );
    assert_eq!(
        received.len(),
        wire::OUTPUT_BYTES_OVER_WINDOW,
        "server must deliver all output once credit is granted; actual bytes: {}",
        received.len()
    );
    assert!(
        received.iter().all(|byte| *byte == 0),
        "input: {} credited stdout bytes; expected: all zero bytes; actual nonzero byte count: {}",
        received.len(),
        received.iter().filter(|byte| **byte != 0).count()
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "wire workflow checks initial window, blocking, replenishment, and exit"
)]
fn client_bounds_stdin_to_initial_credit_until_server_grants_more() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);

        let mut received = Vec::new();
        while received.len() < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read stdin frame")
                .expect("client must send stdin data up to its credit window");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data frame; actual kind: 0x{kind:02x}"
            );
            received.extend_from_slice(&payload);
        }
        assert_eq!(
            received.len(),
            wire::INITIAL_CREDIT,
            "client must send exactly the initial credit window before blocking; actual bytes: {}",
            received.len()
        );

        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("fake server stream should accept short read timeout");
        match read_test_frame(&mut stream) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Ok(Some((kind, payload))) => panic!(
                "client sent data beyond the granted stdin credit: kind 0x{kind:02x}, {} bytes",
                payload.len()
            ),
            other => {
                panic!("expected client to block on stdin credit; actual read result: {other:?}")
            }
        }
        stream
            .set_read_timeout(Some(SERVER_READ_TIMEOUT))
            .expect("fake server stream should restore read timeout");

        stream
            .write_all(&frame(wire::KIND_CREDIT, &credit_payload(64 * 1024)))
            .expect("fake server should grant replacement stdin credit");
        let mut resumed = 0_usize;
        while resumed < 64 * 1024 {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read resumed stdin frame")
                .expect("client must send stdin data after receiving replacement credit");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data after credit grant; actual kind: 0x{kind:02x}"
            );
            resumed += payload.len();
        }
        assert_eq!(
            resumed,
            64 * 1024,
            "client must send only the newly granted credit; actual bytes: {resumed}"
        );

        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(5)))
            .expect("fake server should send exit status");
    });

    let mut child = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let mut stdin = child.stdin.take().expect("client stdin should be piped");
    let input_writer = thread::spawn(move || {
        let chunk = vec![b'a'; 16 * 1024];
        for _ in 0..256 {
            if stdin.write_all(&chunk).is_err() {
                break;
            }
        }
    });

    let output = child
        .wait_with_output()
        .expect("moat client should exit after fake server exit frame");
    input_writer
        .join()
        .expect("test stdin writer thread should finish");
    fake.join().expect("fake credit server should finish");

    assert_exit_code(
        &output,
        5,
        "input: server grants partial stdin credit then exits 5",
    );
    assert!(
        output.stderr.is_empty(),
        "expected no client diagnostic; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_answers_probe_while_output_blocked_and_ignores_frames_after_exit() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let output_payload: Vec<u8> = (0..wire::INITIAL_CREDIT)
        .map(|index| u8::try_from((index * 17 + 3) % 251).expect("pattern byte fits u8"))
        .collect();
    let expected_output = output_payload.clone();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        for chunk in output_payload.chunks(16 * 1024) {
            stream
                .write_all(&frame(wire::KIND_STDOUT_DATA, chunk))
                .expect("fake server should send blocked stdout data");
        }
        stream
            .write_all(&frame(wire::KIND_PROBE, &[]))
            .expect("fake server should send probe while client output is blocked");
        loop {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read client frame while waiting for pong")
                .expect("client must keep responding while output is blocked");
            match kind {
                wire::KIND_PONG => {
                    assert!(
                        payload.is_empty(),
                        "input: probe response; expected: empty pong payload; actual: {payload:?}"
                    );
                    break;
                }
                wire::KIND_CREDIT => {
                    let credit = decode_credit_payload(&payload);
                    assert!(
                        credit > 0,
                        "input: client credit frame; expected: nonzero credit; actual: {credit}"
                    );
                }
                wire::KIND_STDIN_DATA | wire::KIND_STDIN_EOF => {}
                other => {
                    panic!("unexpected client frame kind 0x{other:02x} while waiting for pong")
                }
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(9)))
            .expect("fake server should send exit status");
        let _ = stream.write_all(&frame(wire::KIND_STDOUT_DATA, b"after-exit"));
        let _ = stream.write_all(&frame(0x7f, b"unexpected-after-exit"));
    });

    let mut child = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    fake.join()
        .expect("fake probe server should finish while client output is blocked");

    let mut stdout = child.stdout.take().expect("client stdout should be piped");
    let mut actual_output = Vec::new();
    stdout
        .read_to_end(&mut actual_output)
        .expect("test should read blocked client stdout after probe handling");
    let output = child
        .wait_with_output()
        .expect("moat client should exit after stdout drains");

    assert_exit_code(
        &output,
        9,
        "input: probe while output blocked then exit 9 and post-exit frames",
    );
    assert_eq!(
        actual_output,
        expected_output,
        "input: 256 KiB blocked stdout; expected: complete ordered bytes; actual length: {}",
        actual_output.len()
    );
    assert!(
        output.stderr.is_empty(),
        "post-exit frames must be ignored without diagnostics; actual stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn slow_stdin_producer_backpressures_and_preserves_byte_order() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "wait-then-record-stdin",
        "while [ ! -e \"$1\" ]; do sleep 0.01; done\ncat > \"$2\"",
    );
    let marker = root.join("stdin-reader-ready");
    let recorded = root.join("recorded-stdin.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 4 + 777))
        .map(|index| u8::try_from((index * 37 + 11) % 251).expect("pattern byte fits u8"))
        .collect();
    let _server = Server::start(&root);

    let mut child = client(&root)
        .current_dir(&root)
        .arg(&script)
        .arg(&marker)
        .arg(&recorded)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let mut stdin = child.stdin.take().expect("client stdin should be piped");
    let writer_payload = payload.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let input_writer = thread::spawn(move || {
        let result = stdin.write_all(&writer_payload);
        let _ = done_tx.send(result.is_ok());
    });

    match done_rx.recv_timeout(Duration::from_millis(300)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Ok(result) => panic!(
            "stdin writer completed ({result}) before child read input; expected flow-control backpressure"
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("stdin writer disappeared before reporting completion");
        }
    }

    fs::write(&marker, b"").expect("test should create stdin reader marker");
    let completed = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("stdin writer should complete after child starts reading");
    assert!(
        completed,
        "input: {} byte payload; expected: stdin writer succeeds; actual: write failed",
        payload.len()
    );
    input_writer
        .join()
        .expect("test stdin writer thread should finish");

    let output = child
        .wait_with_output()
        .expect("moat client should finish after stdin EOF");
    assert_success(
        &output,
        "input: large patterned stdin after reader becomes ready",
    );
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = fs::read(&recorded).expect("child should record forwarded stdin bytes");
    assert_eq!(
        actual,
        payload,
        "input: {} patterned stdin bytes; expected identical forwarded order",
        payload.len()
    );
}

#[test]
fn slow_stdout_consumer_backpressures_without_losing_bytes() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let source = root.join("source-output.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 4 + 999))
        .map(|index| u8::try_from((index * 29 + 7) % 251).expect("pattern byte fits u8"))
        .collect();
    fs::write(&source, &payload).expect("test should write source output file");
    let script = write_script(
        &root,
        "wait-output-backpressure",
        ": > \"$1\"\ncat \"$3\"\n: > \"$2\"",
    );
    let started = root.join("output-started");
    let done = root.join("output-done");
    let _server = Server::start(&root);

    let mut child = client(&root)
        .current_dir(&root)
        .arg(&script)
        .arg(&started)
        .arg(&done)
        .arg(&source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    wait_for_path(&started, "child should start writing output");
    let observation_started = Instant::now();
    let observation_deadline = observation_started + Duration::from_millis(300);
    loop {
        let done_exists = done.exists();
        assert!(
            !done_exists,
            "input: {} byte child output with unconsumed stdout pipe; expected: done marker {done:?} absent while blocked; actual: marker exists after {:?}",
            payload.len(),
            observation_started.elapsed()
        );
        let client_status = child.try_wait().expect("client status should be readable");
        assert!(
            client_status.is_none(),
            "input: {} byte child output with unconsumed stdout pipe; expected: client still running; actual status: {client_status:?} after {:?}",
            payload.len(),
            observation_started.elapsed()
        );
        if Instant::now() >= observation_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut stdout = child.stdout.take().expect("client stdout should be piped");
    let mut actual = Vec::new();
    stdout
        .read_to_end(&mut actual)
        .expect("test should drain blocked client stdout");
    let output = child
        .wait_with_output()
        .expect("moat client should finish after stdout is consumed");

    assert_success(
        &output,
        "input: large patterned stdout after consumer drains",
    );
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        actual,
        payload,
        "input: {} patterned stdout bytes; expected identical forwarded order; actual length: {}",
        payload.len(),
        actual.len()
    );
    let done_exists = done.exists();
    assert!(
        done_exists,
        "input: drained {} byte stdout; expected done marker {done:?} after child resumes; actual exists: {done_exists}",
        payload.len()
    );
}

#[test]
fn client_rejects_unexpected_server_frame_with_structured_error() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        stream
            .write_all(&frame(wire::KIND_STDIN_DATA, b"unexpected"))
            .expect("fake server should send unexpected frame");
    });

    let output = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("moat client should run");
    fake.join()
        .expect("fake unexpected-frame server should finish");

    let context = "input: server sends client-only stdin frame to client";
    assert_exit_code(&output, 1, context);
    assert_contains(
        &output.stderr,
        "moat: cannot interpret frame from moat server:",
        &format!("{context}; expected structured protocol diagnostic"),
    );
}

#[test]
fn server_closes_connection_after_exit_frame_when_client_keeps_write_open() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "exit-and-close", "printf 'bye\\n'");
    let follow_up = write_script(&root, "after-close", "printf 'followed\\n'");
    let _server = Server::start(&root);
    let context = "input: raw client keeps its write side open after command exit";

    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "{context}; expected server hello payload {:?}; actual: {hello_payload:?}",
        server_hello_payload(wire::VERSION)
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");

    let mut saw_stdout = Vec::new();
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after command exit")
            .expect("server must send output and exit status before closing");
        match kind {
            wire::KIND_STDOUT_DATA => saw_stdout.extend_from_slice(&payload),
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "{context}; expected exit status (0, 0); actual payload: {payload:?}"
                );
                break;
            }
            other => panic!(
                "{context}; expected stdout or exit status frame; actual kind: 0x{other:02x}"
            ),
        }
    }
    assert_eq!(
        saw_stdout,
        b"bye\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"bye\n"),
        String::from_utf8_lossy(&saw_stdout)
    );

    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("raw stream should accept close-read timeout");
    let mut byte = [0_u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => {}
        Ok(bytes_read) => panic!(
            "{context}; expected server to close connection after exit frame; actual: read {bytes_read} byte(s): {byte:?}"
        ),
        Err(error) => panic!(
            "{context}; expected server to close connection after exit frame; actual read error: {error}"
        ),
    }

    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after server closed exited connection");
    assert_success(
        &output,
        "input: follow-up command after exited connection closed; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"followed\n",
        "input: follow-up command after exited connection closed; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"followed\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_runs_command_in_own_process_group_and_reaps_background_members() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "inspect-process-group",
        r#"read -r self_pid self_comm self_state self_ppid self_pgrp self_rest < /proc/self/stat
printf 'self %s %s\n' "$self_pid" "$self_pgrp"
sleep 30 >/dev/null 2>&1 &
bg=$!
read -r bg_pid bg_comm bg_state bg_ppid bg_pgrp bg_rest < "/proc/$bg/stat"
printf 'bg %s %s\n' "$bg_pid" "$bg_pgrp"
printf '%s\n' "$bg" > bg.pid"#,
    );
    let server = Server::start(&root);
    let context = "input: command prints its own and background process group ids";

    let output = run_client_with_timeout(
        client(&root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );

    assert_success(&output, context);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "{context}; expected two process identity lines; actual stdout: {stdout:?}"
    );
    let (self_pid, self_pgrp) = parse_process_pair_line(lines[0], "self", context);
    let (_background_pid, background_pgrp) = parse_process_pair_line(lines[1], "bg", context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);

    assert_eq!(
        self_pgrp, self_pid,
        "{context}; expected forwarded command pid {self_pid} to lead its own process group; actual pgid: {self_pgrp}"
    );
    assert_eq!(
        background_pgrp, self_pgrp,
        "{context}; expected background pid {background_pid} to share the forwarded command process group {self_pgrp}; actual pgid: {background_pgrp}"
    );
    assert_process_gone(
        background_pid,
        &format!(
            "{context}; background group member must be terminated and reaped before client exits"
        ),
    );
    assert_process_gone(
        self_pid,
        &format!("{context}; direct child must be reaped before client exits"),
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
}

#[test]
fn server_drains_background_output_and_completes_cleanup_before_exit_frame() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "ordered-background-cleanup",
        r#"sh -c 'cleanup() { sleep 0.2; printf "late-background\n"; exit 0; }; trap cleanup TERM; : > bg.ready; i=0; while [ "$i" -lt 40 ]; do sleep 0.05; i=$((i+1)); done' &
echo $! > bg.pid
while [ ! -e bg.ready ]; do sleep 0.01; done
printf 'parent-done\n'"#,
    );
    let server = Server::start(&root);
    let context = "input: background group member writes output on SIGTERM before exiting";

    let output = run_client_with_timeout(
        client(&root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );

    assert_success(&output, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);
    assert_eq!(
        output.stdout, b"parent-done\nlate-background\n",
        "{context}; expected background output to be drained before the exit frame reaches the client; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_process_gone(
        background_pid,
        &format!("{context}; background group member must be cleaned up before exit frame is sent"),
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
}

#[test]
fn server_escalates_process_group_cleanup_to_sigkill_after_grace_period() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "ignore-sigterm-background",
        r#"sh -c 'trap "" TERM; : > bg.ready; while :; do sleep 1; done' >/dev/null 2>&1 &
echo $! > bg.pid
while [ ! -e bg.ready ]; do sleep 0.01; done"#,
    );
    let server = Server::start(&root);
    let context = "input: background group member ignores SIGTERM";

    let started = Instant::now();
    let output = run_client_with_timeout(
        client(&root).current_dir(&root).arg(&script),
        Duration::from_secs(8),
        context,
    );
    let elapsed = started.elapsed();

    assert_success(&output, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _guard = ProcessGuard::new(background_pid);
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "{context}; expected cleanup to wait about 2s after SIGTERM before SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "{context}; expected cleanup to finish promptly after SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert_process_gone(
        background_pid,
        &format!(
            "{context}; background group member must be SIGKILLed and reaped before client exits"
        ),
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
    wait_for_stderr_contains(
        &server,
        "did not exit after SIGTERM; sent SIGKILL",
        &format!("{context}; expected SIGKILL escalation cleanup log"),
    );
    let stderr = server.stderr_text();
    assert!(
        stderr.contains("WARNING moat-server: command 0: process group"),
        "{context}; expected command-scoped escalation warning; actual stderr: {stderr:?}"
    );
    assert_log_lines_timestamp_order(&stderr);
}

#[test]
fn server_is_subreaper_and_escaped_setsid_daemon_does_not_block_output_drain() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "escaped-setsid-daemon",
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 10' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
printf 'parent-done\n'"#,
    );
    let server = Server::start(&root);
    let context = "input: setsid daemon inherits forwarded command output pipes";

    let output = run_client_with_timeout(
        client(&root).current_dir(&root).arg(&script),
        Duration::from_secs(4),
        context,
    );

    assert_success(&output, context);
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _guard = ProcessGuard::new(daemon_pid);
    assert_eq!(
        output.stdout, b"parent-done\n",
        "{context}; expected command exit without waiting for escaped daemon output pipe; actual: {:?}",
        output.stdout
    );
    assert!(
        process_exists(daemon_pid),
        "{context}; expected escaped setsid daemon {daemon_pid} alive; actual process_exists: {process_exists_daemon}",
        process_exists_daemon = process_exists(daemon_pid)
    );
    let stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped daemon")
    });
    assert_eq!(
        stat.ppid,
        server.child.id(),
        "{context}; expected escaped daemon to be reparented to subreaper server pid {}; actual ppid: {}",
        server.child.id(),
        stat.ppid
    );
    assert_eq!(
        stat.pgrp, daemon_pid,
        "{context}; expected setsid daemon {daemon_pid} to leave the command process group and lead its own group; actual pgid: {}",
        stat.pgrp
    );

    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(5),
        &format!("{context}; server must reap escaped reparented descendant after it exits"),
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
}

#[test]
fn server_completes_and_shuts_down_when_escaped_daemon_holds_full_stdin_pipe() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "escaped-setsid-stdin-holder",
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
: > child-ready
while [ ! -e exit-child ]; do
  sleep 0.01
done
sleep 0.2
printf 'done\n'"#,
    );
    let mut server = Server::start(&root);
    let context =
        "input: escaped setsid daemon holds full child stdin pipe while client sends 256 KiB stdin";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("daemon.pid"), context);
    wait_for_path(&root.join("child-ready"), context);

    let input = vec![b'i'; wire::INITIAL_CREDIT];
    for chunk in input.chunks(wire::MAX_PAYLOAD) {
        stream
            .write_all(&frame(wire::KIND_STDIN_DATA, chunk))
            .expect("stdin data frames should be writable up to initial credit");
    }
    fs::write(root.join("exit-child"), b"go\n").expect("test should release direct child exit");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("command completion stream should accept timeout");
    let mut stdout = Vec::new();
    loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames while command completes")
            .expect("server must send exit status instead of hanging on blocked stdin");
        match kind {
            wire::KIND_STDOUT_DATA => stdout.extend_from_slice(&payload),
            wire::KIND_CREDIT => {}
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "{context}; expected exit status (0, 0); actual payload: {payload:?}"
                );
                break;
            }
            other => panic!(
                "{context}; expected stdout, credit, or exit status frame; actual kind: 0x{other:02x}"
            ),
        }
    }
    assert_eq!(
        stdout,
        b"done\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"done\n"),
        String::from_utf8_lossy(&stdout)
    );
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    assert!(
        process_exists(daemon_pid),
        "{context}; expected escaped daemon {daemon_pid} alive until server shutdown; actual /proc/{daemon_pid}/stat: {:?}",
        fs::read_to_string(format!("/proc/{daemon_pid}/stat")).ok()
    );

    signal_test_process(server.child.id(), "TERM");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(6), context);
    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected server shutdown exit 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(5),
        &format!("{context}; server shutdown must clean up escaped stdin holder"),
    );
}

#[test]
fn server_rejects_non_empty_pong_during_command_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release-pong");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "pong-command",
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release-pong ]; do
  sleep 0.02
done"#,
    );
    let follow_up = write_script(&root, "after-pong", "printf 'after-pong\\n'");
    let server = Server::start(&root);
    let context = "input: client sends non-empty pong payload during command";

    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "{context}; expected server hello kind 0x{:02x}; actual: 0x{hello_kind:02x}",
        wire::KIND_SERVER_HELLO
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("started"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    stream
        .write_all(&frame(wire::KIND_PONG, b"unexpected"))
        .expect("non-empty pong frame should be writable");

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        &format!("{context}; malformed pong must terminate child group"),
    );
    wait_for_stderr_contains(
        &server,
        "malformed frame: pong payload is not empty",
        &format!("{context}; server must log rejected non-empty pong"),
    );
    drop(stream);

    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after malformed pong");
    assert_success(
        &output,
        "input: follow-up command after malformed pong; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"after-pong\n",
        "input: follow-up command after malformed pong; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"after-pong\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts two long-lived commands and verifies complete server shutdown"
)]
fn server_shuts_down_on_sigterm_relaying_signal_cleaning_up_and_removing_socket() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let first_script = write_script(
        &root,
        "sigterm-first",
        r#"trap 'printf "term-cleanup-first\n"; : > first.received; exit 0' TERM
printf '%s\n' "$$" > first.pid
: > first.started
while :; do sleep 0.05; done"#,
    );
    let second_script = write_script(
        &root,
        "sigterm-second",
        r#"trap 'printf "term-cleanup-second\n"; : > second.received; exit 0' TERM
printf '%s\n' "$$" > second.pid
: > second.started
while :; do sleep 0.05; done"#,
    );
    let mut server = Server::start(&root);

    // Workflow: start two long-lived commands, then ask the server to shut down.
    let mut first_command = client(&root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first SIGTERM command");
    let mut second_command = client(&root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second SIGTERM command");
    wait_for_path(&root.join("first.started"), "input: first SIGTERM started");
    wait_for_path(
        &root.join("second.started"),
        "input: second SIGTERM started",
    );
    let first_pid = read_pid_file(&root.join("first.pid"), "input: first SIGTERM pid");
    let second_pid = read_pid_file(&root.join("second.pid"), "input: second SIGTERM pid");
    let _first_guard = ProcessGuard::new(first_pid);
    let _second_guard = ProcessGuard::new(second_pid);

    signal_test_process(server.child.id(), "TERM");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(5),
        "input: SIGTERM server shutdown",
    );
    let context = "input: SIGTERM server shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let first_result = first.wait(Instant::now() + Duration::from_secs(5), context);
    let second_result = second.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(&first_result, &format!("{context}; first command client"));
    assert_success(&second_result, &format!("{context}; second command client"));
    assert_eq!(
        first_result.stdout, b"term-cleanup-first\n",
        "{context}; first command trap output must be drained before server exit; actual: {:?}",
        first_result.stdout
    );
    assert_eq!(
        second_result.stdout, b"term-cleanup-second\n",
        "{context}; second command trap output must be drained before server exit; actual: {:?}",
        second_result.stdout
    );
    assert_eq!(
        fs::read(root.join("first.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; first command must receive SIGTERM; actual: {:?}",
        fs::read(root.join("first.received")).ok().as_deref()
    );
    assert_eq!(
        fs::read(root.join("second.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; second command must receive SIGTERM; actual: {:?}",
        fs::read(root.join("second.received")).ok().as_deref()
    );
    assert_process_gone(first_pid, &format!("{context}; first command process"));
    assert_process_gone(second_pid, &format!("{context}; second command process"));
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let server_stderr = server.stderr_text();
    assert_contains(
        server_stderr.as_bytes(),
        "shutting down on signal 15",
        &format!("{context}; server must log shutdown signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 15",
        &format!("{context}; server must record shutdown termination in command outcomes"),
    );
    assert!(
        !server_stderr.contains("shutdown complete"),
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    assert_log_lines_timestamp_order(&server_stderr);
    let follow_up = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("follow-up client should run and fail to connect");
    assert_exit_code(
        &follow_up,
        1,
        &format!("{context}; connection after server exit must not be served"),
    );
    assert_contains(
        &follow_up.stderr,
        "cannot connect to socket",
        &format!("{context}; connection after server exit must be refused"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts two long-lived commands and verifies complete server shutdown"
)]
fn server_shuts_down_on_sigint_relaying_signal_cleaning_up_and_removing_socket() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let first_script = write_script(
        &root,
        "sigint-first",
        r#"trap 'printf "int-cleanup-first\n"; : > first.received; exit 0' INT
printf '%s\n' "$$" > first.pid
: > first.started
while :; do sleep 0.05; done"#,
    );
    let second_script = write_script(
        &root,
        "sigint-second",
        r#"trap 'printf "int-cleanup-second\n"; : > second.received; exit 0' INT
printf '%s\n' "$$" > second.pid
: > second.started
while :; do sleep 0.05; done"#,
    );
    let mut server = Server::start(&root);

    // Workflow: start two long-lived commands, then ask the server to shut down.
    let mut first_command = client(&root);
    first_command.current_dir(&root).arg(&first_script);
    let first = RunningClient::spawn(first_command, "input: first SIGINT command");
    let mut second_command = client(&root);
    second_command.current_dir(&root).arg(&second_script);
    let second = RunningClient::spawn(second_command, "input: second SIGINT command");
    wait_for_path(&root.join("first.started"), "input: first SIGINT started");
    wait_for_path(&root.join("second.started"), "input: second SIGINT started");
    let first_pid = read_pid_file(&root.join("first.pid"), "input: first SIGINT pid");
    let second_pid = read_pid_file(&root.join("second.pid"), "input: second SIGINT pid");
    let _first_guard = ProcessGuard::new(first_pid);
    let _second_guard = ProcessGuard::new(second_pid);

    signal_test_process(server.child.id(), "INT");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(5),
        "input: SIGINT server shutdown",
    );
    let context = "input: SIGINT server shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let first_result = first.wait(Instant::now() + Duration::from_secs(5), context);
    let second_result = second.wait(Instant::now() + Duration::from_secs(5), context);
    assert_success(&first_result, &format!("{context}; first command client"));
    assert_success(&second_result, &format!("{context}; second command client"));
    assert_eq!(
        first_result.stdout, b"int-cleanup-first\n",
        "{context}; first command trap output must be drained before server exit; actual: {:?}",
        first_result.stdout
    );
    assert_eq!(
        second_result.stdout, b"int-cleanup-second\n",
        "{context}; second command trap output must be drained before server exit; actual: {:?}",
        second_result.stdout
    );
    assert_eq!(
        fs::read(root.join("first.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; first command must receive SIGINT; actual: {:?}",
        fs::read(root.join("first.received")).ok().as_deref()
    );
    assert_eq!(
        fs::read(root.join("second.received")).ok().as_deref(),
        Some(b"".as_slice()),
        "{context}; second command must receive SIGINT; actual: {:?}",
        fs::read(root.join("second.received")).ok().as_deref()
    );
    assert_process_gone(first_pid, &format!("{context}; first command process"));
    assert_process_gone(second_pid, &format!("{context}; second command process"));
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let server_stderr = server.stderr_text();
    assert_contains(
        server_stderr.as_bytes(),
        "shutting down on signal 2",
        &format!("{context}; server must log shutdown signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 2",
        &format!("{context}; server must record shutdown termination in command outcomes"),
    );
    assert!(
        !server_stderr.contains("shutdown complete"),
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    let follow_up = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .output()
        .expect("follow-up client should run and fail to connect");
    assert_exit_code(
        &follow_up,
        1,
        &format!("{context}; connection after server exit must not be served"),
    );
    assert_contains(
        &follow_up.stderr,
        "cannot connect to socket",
        &format!("{context}; connection after server exit must be refused"),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow verifies shutdown signal escalation, cleanup logs, and process reaping"
)]
fn server_shutdown_escalates_remaining_process_group_to_sigkill() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "shutdown-ignore-term",
        r#"trap "" TERM
: > started
printf '%s\n' "$$" > command.pid
sh -c 'trap "" TERM; echo $$ > background.pid; while :; do sleep 1; done' >/dev/null 2>&1 &
while :; do sleep 1; done"#,
    );
    let mut server = Server::start(&root);
    let mut command = client(&root);
    command.current_dir(&root).arg(&script);
    let running = RunningClient::spawn(command, "input: command ignoring SIGTERM");
    wait_for_path(
        &root.join("started"),
        "input: command ignoring SIGTERM started",
    );
    wait_for_path(
        &root.join("command.pid"),
        "input: command ignoring SIGTERM pid",
    );
    wait_for_path(
        &root.join("background.pid"),
        "input: command ignoring SIGTERM background pid",
    );
    let command_pid = read_pid_file(&root.join("command.pid"), "input: ignoring SIGTERM pid");
    let background_pid = read_pid_file(
        &root.join("background.pid"),
        "input: ignoring SIGTERM background pid",
    );
    let _command_guard = ProcessGuard::new(command_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    let started = Instant::now();
    signal_test_process(server.child.id(), "TERM");
    signal_test_process(server.child.id(), "INT");
    let status = wait_for_server_exit(
        &mut server,
        Duration::from_secs(8),
        "input: SIGTERM escalation shutdown",
    );
    let elapsed = started.elapsed();
    let context = "input: SIGTERM escalation shutdown";

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    let server_stderr = server.stderr_text();
    assert_eq!(
        count_occurrences(server_stderr.as_bytes(), b"shutting down on signal 15"),
        1,
        "{context}; repeated signal must not trigger duplicate shutdown; actual stderr: {server_stderr:?}"
    );
    assert_eq!(
        count_occurrences(server_stderr.as_bytes(), b"shutdown complete"),
        0,
        "{context}; successful cleanup must not be logged; actual stderr: {server_stderr:?}"
    );
    assert_not_contains(
        server_stderr.as_bytes(),
        b"shutting down on signal 2",
        &format!("{context}; later signal must not replace the first recorded signal"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "did not exit after SIGTERM; sent SIGKILL",
        &format!("{context}; expected SIGKILL escalation cleanup log"),
    );
    assert_contains(
        server_stderr.as_bytes(),
        "during shutdown signal 15",
        &format!("{context}; expected shutdown termination in command outcome"),
    );
    assert!(
        elapsed >= Duration::from_millis(1_500),
        "{context}; expected shutdown cleanup to wait about 2s after SIGTERM before SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "{context}; expected shutdown cleanup to finish promptly after SIGKILL; actual elapsed: {elapsed:?}"
    );
    assert_process_gone(
        command_pid,
        &format!("{context}; command process ignoring SIGTERM must be killed and reaped"),
    );
    assert_process_gone(
        background_pid,
        &format!("{context}; background group member ignoring SIGTERM must be killed and reaped"),
    );
    let _ = running.wait(Instant::now() + Duration::from_secs(5), context);
    assert!(
        zombie_children_of(server.child.id()).is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {:?}; stderr: {:?}",
        server.child.id(),
        zombie_children_of(server.child.id()),
        server.stderr_text()
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
}

#[test]
fn server_shutdown_cleans_up_escaped_reparented_descendants() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "shutdown-escaped-daemon",
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
i=0
while [ ! -s daemon.pid ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
printf 'parent-done\n'"#,
    );
    let mut server = Server::start(&root);
    let context = "input: escaped setsid daemon during server shutdown";

    let output = run_client_with_timeout(
        client(&root).current_dir(&root).arg(&script),
        Duration::from_secs(5),
        context,
    );
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"parent-done\n",
        "{context}; expected parent command output before shutdown; actual: {:?}",
        output.stdout
    );
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), context);
    let _guard = ProcessGuard::new(daemon_pid);
    let stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("{context}; expected /proc/{daemon_pid}/stat for escaped daemon")
    });
    assert_eq!(
        stat.ppid,
        server.child.id(),
        "{context}; expected escaped daemon to be reparented to server pid {}; actual ppid: {}",
        server.child.id(),
        stat.ppid
    );

    signal_test_process(server.child.id(), "TERM");
    let status = wait_for_server_exit(&mut server, Duration::from_secs(8), context);

    assert_eq!(
        status.code(),
        Some(0),
        "{context}; expected exit status 0; actual status: {status:?}; stderr: {:?}",
        server.stderr_text()
    );
    assert_process_gone(
        daemon_pid,
        &format!("{context}; escaped descendant must be cleaned up during server shutdown"),
    );
    assert!(
        zombie_children_of(server.child.id()).is_empty(),
        "{context}; expected no zombie children of server pid {}; actual zombies: {:?}; stderr: {:?}",
        server.child.id(),
        zombie_children_of(server.child.id()),
        server.stderr_text()
    );
    assert!(
        !server.socket.exists(),
        "{context}; expected command socket {:?} removed; actual exists: {}",
        server.socket,
        server.socket.exists()
    );
    let stderr = server.stderr_text();
    assert_contains(
        stderr.as_bytes(),
        "escaped descendant processes required server cleanup:",
        &format!("{context}; expected escaped-descendant cleanup intervention log"),
    );
    assert_log_lines_timestamp_order(&stderr);
}

#[test]
fn server_disconnect_during_credit_blocked_output_terminates_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "credit-blocked-output",
        &format!(
            r#"printf '%s\n' "$$" > child.pid
: > started
head -c {} /dev/zero
while [ ! -e release ]; do sleep 0.05; done"#,
            wire::OUTPUT_BYTES_OVER_WINDOW
        ),
    );
    let server = Server::start(&root);
    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: credit-blocked output disconnect; expected server hello frame; actual: {hello_kind:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("credit-blocked output test should write command");
    wait_for_path(
        &root.join("started"),
        "input: credit-blocked output command before disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let mut received = 0_usize;
    while received < wire::INITIAL_CREDIT {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("credit-blocked output test should read initial stdout")
            .expect("server must send stdout up to the initial credit window");
        assert_eq!(
            kind,
            wire::KIND_STDOUT_DATA,
            "input: credit-blocked output; expected stdout data frame; actual kind: 0x{kind:02x}"
        );
        received += payload.len();
    }

    drop(stream);
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect while output is credit-blocked; expected child group to be terminated and reaped promptly",
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        "input: client disconnect while output is credit-blocked; expected cleanup not to hang on credit backpressure",
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: credit-blocked output disconnect; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );

    let follow_up = write_script(&root, "after-credit-blocked", "printf 'after-credit\\n'");
    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after credit-blocked disconnect");
    assert_success(
        &output,
        "input: follow-up command after credit-blocked disconnect",
    );
    assert_eq!(
        output.stdout, b"after-credit\n",
        "input: follow-up command after credit-blocked disconnect; expected stdout; actual: {:?}",
        output.stdout
    );
}

#[test]
fn server_disconnect_terminates_process_group_promptly_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "wait-for-disconnect",
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&root);
    let mut client_command = client(&root);
    client_command.current_dir(&root).arg(&script);
    let running_client = RunningClient::spawn(
        client_command,
        "input: long-running command before disconnect",
    );

    wait_for_path(
        &root.join("started"),
        "input: command before client disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let background_pid = read_pid_file(&root.join("bg.pid"), "input: background process pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    let child_stat = process_stat(child_pid).unwrap_or_else(|| {
        panic!("input: command before disconnect; expected /proc/{child_pid}/stat to exist")
    });
    assert_eq!(
        child_stat.pgrp, child_pid,
        "input: command process {child_pid}; expected it to lead its own process group; actual pgid: {}",
        child_stat.pgrp
    );
    let background_stat = process_stat(background_pid).unwrap_or_else(|| {
        panic!(
            "input: background process {background_pid}; expected /proc/{background_pid}/stat to exist"
        )
    });
    assert_eq!(
        background_stat.pgrp, child_pid,
        "input: background process {background_pid}; expected it to share command process group {child_pid}; actual pgid: {}",
        background_stat.pgrp
    );

    let disconnect_started = Instant::now();
    running_client.kill();
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect; command process must be terminated and reaped promptly",
    );
    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        "input: client disconnect; background process must be terminated and reaped promptly",
    );
    assert!(
        disconnect_started.elapsed() < Duration::from_secs(4),
        "input: client disconnect; expected cleanup to finish well before probe timeout; actual elapsed: {:?}",
        disconnect_started.elapsed()
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: client disconnect; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
    let stderr = server.stderr_text();
    assert!(
        !stderr.contains("rejected") && !stderr.contains("failed") && !stderr.contains("error"),
        "input: clean client disconnect; expected no spurious error logs; actual stderr: {stderr:?}"
    );

    let follow_up = write_script(&root, "after-disconnect", "printf 'still-serving\\n'");
    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after disconnect");
    assert_success(
        &output,
        "input: follow-up command after client disconnect; expected server still serving",
    );
    assert_eq!(
        output.stdout,
        b"still-serving\n",
        "input: follow-up command after client disconnect; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"still-serving\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn server_disconnect_cleanup_does_not_hang_on_escaped_pipe_holder() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "disconnect-with-pipe-holder",
        r#"setsid sh -c 'echo $$ > daemon.pid; exec sleep 30' &
printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&root);
    let mut client_command = client(&root);
    client_command.current_dir(&root).arg(&script);
    let running_client =
        RunningClient::spawn(client_command, "input: command with escaped pipe holder");
    wait_for_path(
        &root.join("started"),
        "input: command with escaped pipe holder before disconnect",
    );
    wait_for_path(
        &root.join("daemon.pid"),
        "input: escaped daemon before client disconnect",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let daemon_pid = read_pid_file(&root.join("daemon.pid"), "input: escaped daemon pid");
    let _child_guard = ProcessGuard::new(child_pid);
    let _daemon_guard = ProcessGuard::new(daemon_pid);
    let daemon_stat = process_stat(daemon_pid).unwrap_or_else(|| {
        panic!("input: escaped daemon {daemon_pid}; expected /proc/{daemon_pid}/stat to exist")
    });
    assert_eq!(
        daemon_stat.pgrp, daemon_pid,
        "input: escaped daemon {daemon_pid}; expected it to lead its own process group; actual pgid: {}",
        daemon_stat.pgrp
    );

    running_client.kill();
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: client disconnect with escaped pipe holder; command group must be terminated promptly",
    );
    assert!(
        process_exists(daemon_pid),
        "input: escaped setsid daemon {daemon_pid}; expected: alive after disconnect; actual process_exists: {}",
        process_exists(daemon_pid)
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        "input: disconnect cleanup with escaped pipe holder; expected connection cleanup to finish without hanging on inherited output pipes",
    );

    let follow_up = write_script(&root, "after-pipe-holder", "printf 'served\\n'");
    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after disconnected pipe holder");
    assert_success(
        &output,
        "input: follow-up command after disconnect with escaped pipe holder",
    );
    assert_eq!(
        output.stdout, b"served\n",
        "input: follow-up command after disconnect with escaped pipe holder; expected stdout; actual: {:?}",
        output.stdout
    );

    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: disconnect cleanup with escaped pipe holder; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
    signal_test_process(daemon_pid, "TERM");
    wait_until_process_gone(
        daemon_pid,
        Duration::from_secs(4),
        "input: escaped daemon after test; expected server to reap reparented descendant",
    );
}

#[test]
fn server_truncated_frame_during_command_terminates_group_and_keeps_serving() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let release = root.join("release");
    let _release_guard = PanicRelease::new(release);
    let script = write_script(
        &root,
        "truncated-frame-command",
        r#"printf '%s\n' "$$" > child.pid
: > started
while [ ! -e release ]; do
  sleep 0.05
done"#,
    );
    let server = Server::start(&root);
    let (mut stream, (hello_kind, _hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: truncated command frame; expected server hello frame; actual: {hello_kind:?}"
    );
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("truncated command frame test should write command");
    wait_for_path(
        &root.join("started"),
        "input: command running before truncated frame",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "input: child process pid");
    let _child_guard = ProcessGuard::new(child_pid);

    stream
        .write_all(&frame_header(wire::KIND_STDIN_DATA, 10))
        .expect("truncated frame header should be writable");
    stream
        .write_all(b"ab")
        .expect("partial frame payload should be writable");
    drop(stream);

    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "input: truncated frame during command; expected child group to be terminated and reaped promptly",
    );
    wait_for_stderr_contains(
        &server,
        "rejected frame during command: truncated frame",
        "input: truncated frame during command; expected protocol rejection log",
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: truncated frame during command; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );

    let follow_up = write_script(
        &root,
        "after-truncated-frame",
        "printf 'after-truncated\\n'",
    );
    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after truncated command frame");
    assert_success(
        &output,
        "input: follow-up command after truncated frame during command",
    );
    assert_eq!(
        output.stdout, b"after-truncated\n",
        "input: follow-up command after truncated frame during command; expected stdout; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_copies_set_host_env_and_leaves_unset_variables_untouched() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "show-copied-env",
        concat!(
            "printf 'kept=%s\\n' \"${MOAT_109_KEEP-unset}\"\n",
            "printf 'copied=%s\\n' \"${MOAT_109_COPY-unset}\"\n",
            "if [ -n \"${MOAT_109_ABSENT+x}\" ]; then\n",
            "  printf 'absent=set:%s\\n' \"$MOAT_109_ABSENT\"\n",
            "else\n",
            "  printf 'absent=unset\\n'\n",
            "fi",
        ),
    );
    let server = Server::start_with(&root, &[("MOAT_109_KEEP", "server-kept")], Stdio::null());

    let output = client(&root)
        .current_dir(&root)
        .env_remove("MOAT_109_KEEP")
        .env_remove("MOAT_109_ABSENT")
        .env("MOAT_109_COPY", "host-copied")
        .arg("--env")
        .arg("MOAT_109_KEEP")
        .arg("--env")
        .arg("MOAT_109_COPY")
        .arg("--env")
        .arg("MOAT_109_ABSENT")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: --env KEY for unset, server-inherited, and host-set keys";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"kept=server-kept\ncopied=host-copied\nabsent=unset\n",
        "{context}; expected unset host copy to add nothing while set host copy overrides server; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"host-copied",
        "{context}; forbidden value host-copied must not appear in server logs",
    );
    assert_not_contains(
        &server_stderr,
        b"server-kept",
        "{context}; forbidden inherited value server-kept must not appear in server logs",
    );
}

#[test]
fn client_prefix_env_copies_only_matching_host_variables() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "show-prefix-env",
        concat!(
            "printf '%s|%s|%s|%s\\n' ",
            "\"${MOAT_109_PREFIX_ONE-unset}\" ",
            "\"${MOAT_109_PREFIX_TWO-unset}\" ",
            "\"${MOAT_109_OUTSIDE-unset}\" ",
            "\"${MOAT_109_PREFIX_MISSING-unset}\"",
        ),
    );
    let _server = Server::start_with(
        &root,
        &[
            ("MOAT_109_OUTSIDE", "server-outside"),
            ("MOAT_109_PREFIX_MISSING", "server-missing"),
        ],
        Stdio::null(),
    );

    let output = client(&root)
        .current_dir(&root)
        .env("MOAT_109_PREFIX_ONE", "host-one")
        .env("MOAT_109_PREFIX_TWO", "host-two")
        .env("MOAT_109_OUTSIDE", "host-outside")
        .arg("--env")
        .arg("MOAT_109_PREFIX_*")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: --env MOAT_109_PREFIX_* with matching and non-matching host vars";
    assert_success(&output, context);
    assert_eq!(
        output.stdout,
        b"host-one|host-two|server-outside|server-missing\n",
        "{context}; expected stdout {:?}; actual stdout: {:?}",
        String::from_utf8_lossy(b"host-one|host-two|server-outside|server-missing\n"),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn client_bare_star_env_copies_all_host_variables() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "show-all-env",
        "printf '%s|%s\\n' \"${MOAT_109_BARE-unset}\" \"${MOAT_109_HOST_ONLY-unset}\"",
    );
    let _server = Server::start_with(&root, &[("MOAT_109_BARE", "server-bare")], Stdio::null());

    let output = client(&root)
        .current_dir(&root)
        .env("MOAT_109_BARE", "host-bare")
        .env("MOAT_109_HOST_ONLY", "host-only")
        .arg("--env")
        .arg("*")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: --env * with host variables";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"host-bare|host-only\n",
        "{context}; expected bare '*' to copy all host variables; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_applies_repeated_env_entries_in_command_line_order() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "show-env-order",
        concat!(
            "printf '%s|%s|%s\\n' ",
            "\"${MOAT_109_REPEAT-unset}\" ",
            "\"${MOAT_109_ORDER_ONE-unset}\" ",
            "\"${MOAT_109_REVERSE-unset}\"",
        ),
    );
    let _server = Server::start(&root);

    let output = client(&root)
        .current_dir(&root)
        .env("MOAT_109_ORDER_ONE", "host-order")
        .env("MOAT_109_REVERSE", "host-reverse")
        .arg("-e")
        .arg("MOAT_109_REPEAT=first")
        .arg("--env")
        .arg("MOAT_109_REPEAT=second")
        .arg("-e")
        .arg("MOAT_109_REPEAT=third")
        .arg("--env")
        .arg("MOAT_109_ORDER_ONE=literal-order")
        .arg("--env")
        .arg("MOAT_109_ORDER_*")
        .arg("-e")
        .arg("MOAT_109_REVERSE*")
        .arg("--env")
        .arg("MOAT_109_REVERSE=literal-reverse")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: repeated -e/--env with wildcard and literal overrides";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"third|host-order|literal-reverse\n",
        "{context}; expected later entries to override earlier entries in command-line order; actual: {:?}",
        output.stdout
    );
}

#[test]
fn client_preserves_raw_non_utf8_env_names_and_values() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "dump-raw-env", "exec env");
    let server = Server::start(&root);

    let literal_key = b"MOAT_109_RAW_LITERAL_\xff\xfe";
    let literal_value = b"literal-\xfd=tail";
    let mut literal_arg = literal_key.to_vec();
    literal_arg.push(b'=');
    literal_arg.extend_from_slice(literal_value);

    let copy_key = b"MOAT_109_RAW_COPY_\xfc";
    let copy_value = b"host-\xfb";

    let prefix_key = b"MOAT_109_RAW_PREFIX_\xfa";
    let prefix_value = b"prefix-\xf9";
    let prefix_arg = b"MOAT_109_RAW_PREFIX_\xfa*".to_vec();

    let output = client(&root)
        .current_dir(&root)
        .env(OsStr::from_bytes(copy_key), OsStr::from_bytes(copy_value))
        .env(
            OsStr::from_bytes(prefix_key),
            OsStr::from_bytes(prefix_value),
        )
        .arg("--env")
        .arg(OsString::from_vec(literal_arg))
        .arg("-e")
        .arg(OsStr::from_bytes(copy_key))
        .arg("--env")
        .arg(OsString::from_vec(prefix_arg))
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: non-UTF-8 env literal, copy, and prefix";
    assert_success(&output, context);
    for (label, key, value) in [
        ("literal", &literal_key[..], &literal_value[..]),
        ("copy", &copy_key[..], &copy_value[..]),
        ("prefix", &prefix_key[..], &prefix_value[..]),
    ] {
        let mut expected = key.to_vec();
        expected.push(b'=');
        expected.extend_from_slice(value);
        assert!(
            find_subslice(&output.stdout, &expected).is_some(),
            "{context}; expected raw {label} pair {expected:?} in child env; actual stdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_not_contains(
            &server.stderr_bytes(),
            value,
            &format!("{context}; server logs must not contain raw {label} env value"),
        );
    }
}

#[test]
fn client_forwards_catchable_signal_to_child_process_group_and_subprocesses() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "forward-signal-group",
        r#"trap 'printf "shell-usr1\n" >> signals.log' USR1
trap 'printf "shell-term\n" >> signals.log; exit 0' TERM
sh -c 'trap "printf \"sub-usr1\\n\" >> signals.log; exit 0" USR1
printf "%s\n" "$$" > sub.pid
: > sub.ready
while :; do sleep 0.05; done' &
i=0
while [ ! -e sub.ready ] && [ "$i" -lt 500 ]; do
  sleep 0.01
  i=$((i+1))
done
: > ready
while :; do sleep 0.05; done"#,
    );
    let _server = Server::start(&root);
    let context = "input: SIGUSR1 then SIGTERM sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let signals_log = root.join("signals.log");

    signal_test_process(running.pid(), "USR1");
    wait_for_file_contains(&signals_log, "shell-usr1", context);
    let contents = wait_for_file_contains(&signals_log, "sub-usr1", context);
    assert!(
        contents.contains("shell-usr1"),
        "{context}; expected forwarded SIGUSR1 to reach both child shell and subprocess; actual log: {contents:?}"
    );

    signal_test_process(running.pid(), "TERM");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let final_log = wait_for_file_contains(&signals_log, "shell-term", context);
    assert!(
        final_log.contains("shell-usr1") && final_log.contains("sub-usr1"),
        "{context}; previous signal records must remain; actual log: {final_log:?}"
    );
}

#[test]
fn client_forwards_job_control_signals_before_stopping_and_forwards_cont_on_resume() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "job-control-signals",
        r#"trap 'printf "tstp\n" >> job.log' TSTP
trap 'printf "ttin\n" >> job.log' TTIN
trap 'printf "ttou\n" >> job.log' TTOU
trap 'printf "cont\n" >> job.log' CONT
trap 'printf "term\n" >> job.log; exit 0' TERM
: > ready
while [ ! -e stop ]; do :; done"#,
    );
    let _server = Server::start_ignoring_job_control_signals(&root);
    let context = "input: SIGTSTP/SIGTTIN/SIGTTOU then SIGCONT sent to moat client";
    let _stop_guard = PanicRelease::new(root.join("stop"));

    let running = RunningClient::spawn(
        {
            let mut command = client(&root);
            command.current_dir(&root).arg(&script);
            ignore_job_control_signals(&mut command);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let client_pid = running.pid();
    let job_log = root.join("job.log");

    for (round, (signal, label)) in [("TSTP", "tstp"), ("TTIN", "ttin"), ("TTOU", "ttou")]
        .into_iter()
        .enumerate()
    {
        let round_context = format!("{context}; round {}", round + 1);
        signal_test_process(client_pid, signal);
        wait_for_process_state(
            client_pid,
            "stopped (T)",
            |state| state == "T",
            &format!("{round_context} after {signal}"),
        );
        wait_for_file_contains(
            &job_log,
            label,
            &format!("{round_context}; forwarded {signal} must reach child"),
        );
        let still_stopped = process_stat(client_pid)
            .expect("stopped client must have readable /proc stat")
            .state;
        assert_eq!(
            still_stopped, "T",
            "{round_context}; client must remain stopped after forwarding {signal} until SIGCONT; actual: {still_stopped:?}"
        );

        signal_test_process(client_pid, "CONT");
        wait_for_process_state(
            client_pid,
            "running or sleeping after SIGCONT",
            |state| state != "T",
            &format!("{round_context} after SIGCONT"),
        );
        wait_for_file_occurrences(
            &job_log,
            "cont",
            round + 1,
            &format!("{round_context}; forwarded SIGCONT must reach child after resume"),
        );
    }

    fs::write(root.join("stop"), b"").expect("test should create stop marker");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let final_log = fs::read_to_string(&job_log).expect("job log should remain readable");
    assert!(
        final_log.contains("tstp")
            && final_log.contains("ttin")
            && final_log.contains("ttou")
            && final_log.matches("cont").count() >= 3,
        "{context}; final child log must record each job-control signal and CONT; actual log: {final_log:?}"
    );
}

#[test]
fn client_does_not_forward_client_internal_sigchld_or_sigpipe() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "excluded-signals",
        r#"trap 'printf "chld\n" >> excluded.log' CHLD
trap 'printf "pipe\n" >> excluded.log' PIPE
trap 'printf "usr1\n" >> excluded.log; exit 0' USR1
: > ready
while :; do :; done"#,
    );
    let _server = Server::start(&root);
    let context = "input: SIGCHLD and SIGPIPE then SIGUSR1 sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    let excluded_log = root.join("excluded.log");

    signal_test_process(running.pid(), "CHLD");
    signal_test_process(running.pid(), "PIPE");
    signal_test_process(running.pid(), "USR1");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let log = wait_for_file_contains(&excluded_log, "usr1", context);
    assert_eq!(
        log, "usr1\n",
        "{context}; expected child log {:?}; actual child log: {log:?}",
        "usr1\n"
    );
}

#[test]
fn client_signal_forwarding_is_isolated_per_connection() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "signal-isolation",
        r#"trap 'printf "usr1\n" >> "$1"' USR1
trap 'printf "term\n" >> "$1"; exit 0' TERM
: > "$2"
while [ ! -e "$3" ]; do sleep 0.05; done"#,
    );
    let _server = Server::start(&root);
    let context = "input: two concurrent clients with long-running children";
    let first_log = root.join("first.log");
    let second_log = root.join("second.log");
    let first_ready = root.join("first.ready");
    let second_ready = root.join("second.ready");
    let first_client = RunningClient::spawn(
        {
            let mut command = client(&root);
            command
                .current_dir(&root)
                .arg(&script)
                .arg(&first_log)
                .arg(&first_ready)
                .arg(root.join("never-first"));
            command
        },
        context,
    );
    let second_client = RunningClient::spawn(
        {
            let mut command = client(&root);
            command
                .current_dir(&root)
                .arg(&script)
                .arg(&second_log)
                .arg(&second_ready)
                .arg(root.join("never-second"));
            command
        },
        context,
    );
    wait_for_path(&first_ready, context);
    wait_for_path(&second_ready, context);

    signal_test_process(first_client.pid(), "USR1");
    wait_for_file_contains(&first_log, "usr1", context);

    signal_test_process(first_client.pid(), "TERM");
    signal_test_process(second_client.pid(), "TERM");
    let first_output = first_client.wait(Instant::now() + Duration::from_secs(10), context);
    let second_output = second_client.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&first_output, context);
    assert_success(&second_output, context);

    let first_contents = fs::read_to_string(&first_log).expect("first connection log should exist");
    assert!(
        first_contents.contains("usr1"),
        "{context}; expected first client's child to receive SIGUSR1; actual first log: {first_contents:?}"
    );
    let second_contents = fs::read_to_string(&second_log).unwrap_or_default();
    assert!(
        !second_contents.contains("usr1"),
        "{context}; SIGUSR1 from first client must not reach second client's child group; actual second log: {second_contents:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one workflow starts fake server, streams blocked stdin, signals mid-stream, and verifies exact bytes"
)]
fn client_interleaves_signal_frames_between_stdin_chunks_preserving_stdin_order() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT + 64 * 1024 + 1234))
        .map(|index| u8::try_from((index * 41 + 13) % 251).expect("pattern byte fits u8"))
        .collect();
    let expected_payload = payload.clone();
    let (pid_tx, pid_rx) = mpsc::channel::<u32>();
    let fake = bind_fake_server(&root, move |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        let mut received_stdin = Vec::new();
        let mut signals = Vec::new();
        let mut signal_sent = false;
        let mut bytes_before_signal = None;
        let mut saw_stdin_after_signal = false;
        loop {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read client frame")
                .expect("client must send frames until stdin EOF");
            match kind {
                wire::KIND_STDIN_DATA => {
                    if bytes_before_signal.is_some() {
                        saw_stdin_after_signal = true;
                    }
                    received_stdin.extend_from_slice(&payload);
                    if !signal_sent {
                        let pid = pid_rx
                            .recv_timeout(Duration::from_secs(10))
                            .expect("test should send client pid before stdin arrives");
                        signal_test_process(pid, "USR1");
                        signal_sent = true;
                    }
                }
                wire::KIND_SIGNAL => {
                    let bytes: [u8; 4] = payload.as_slice().try_into().unwrap_or_else(|_| {
                        panic!("expected 4-byte signal payload; actual: {payload:?}")
                    });
                    let signal = i32::from_le_bytes(bytes);
                    signals.push(signal);
                    if signal == libc::SIGUSR1 {
                        bytes_before_signal = Some(received_stdin.len());
                        stream
                            .write_all(&frame(wire::KIND_CREDIT, &credit_payload(128 * 1024)))
                            .expect("fake server should grant stdin credit after signal frame");
                    }
                }
                wire::KIND_STDIN_EOF => break,
                wire::KIND_PONG => {}
                other => panic!("unexpected client frame kind 0x{other:02x}"),
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(0)))
            .expect("fake server should send exit status after stdin EOF");
        assert_eq!(
            received_stdin,
            expected_payload,
            "input: {} byte patterned stdin with interleaved signal; expected exact stdin order",
            expected_payload.len()
        );
        assert!(
            signals.contains(&libc::SIGUSR1),
            "input: SIGUSR1 sent while stdin streaming; expected signal frame; actual signals: {signals:?}"
        );
        let signal_offset =
            bytes_before_signal.expect("fake server must observe SIGUSR1 frame before stdin EOF");
        assert!(
            signal_offset > 0 && signal_offset < expected_payload.len(),
            "input: SIGUSR1 during stdin; expected signal frame between stdin chunks; actual offset: {signal_offset}, payload length: {}",
            expected_payload.len()
        );
        assert!(
            saw_stdin_after_signal,
            "input: SIGUSR1 during stdin; expected: stdin data frames after signal frame (true); actual saw_stdin_after_signal: {saw_stdin_after_signal}"
        );
    });

    let mut child = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    pid_tx
        .send(child.id())
        .expect("test should publish client pid to fake server");
    let mut stdin = child.stdin.take().expect("client stdin should be piped");
    let writer_payload = payload;
    let input_writer = thread::spawn(move || {
        let _ = stdin.write_all(&writer_payload);
    });
    let mut stderr = child.stderr.take().expect("client stderr should be piped");
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    fake.join().expect("fake interleaving server should finish");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("client status should be readable") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("input: signal interleaving during stdin; expected client to exit within 10s");
        }
        thread::sleep(Duration::from_millis(5));
    };
    input_writer
        .join()
        .expect("test stdin writer thread should finish");
    let stderr_bytes = stderr_reader
        .join()
        .expect("test stderr reader thread should finish");
    assert!(
        status.success(),
        "input: signal interleaving during stdin; expected exit 0; actual status: {status:?}, stderr: {:?}",
        String::from_utf8_lossy(&stderr_bytes)
    );
    assert!(
        stderr_bytes.is_empty(),
        "input: signal interleaving during stdin; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&stderr_bytes)
    );
}

#[test]
fn client_exits_sigpipe_and_server_terminates_group_when_stdout_pipe_breaks() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "broken-stdout",
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > ready
while [ ! -e go ]; do sleep 0.01; done
while :; do printf 'flood\n'; done"#,
    );
    let server = Server::start(&root);
    let context = "input: client stdout pipe read end closed while command floods stdout";

    let mut running = {
        let mut command = client(&root);
        command.current_dir(&root).arg(&script);
        command
    };
    // Spawn manually so the closed stdout pipe is established before the
    // command is released to write.
    let mut child = running
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let stdout = child.stdout.take().expect("client stdout should be piped");
    let stderr = child.stderr.take().expect("client stderr should be piped");
    drop(stdout);
    let stderr_reader = thread::spawn(move || read_pipe_to_end(stderr));
    wait_for_path(&root.join("ready"), context);
    let child_pid = read_pid_file(&root.join("child.pid"), context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    fs::write(root.join("go"), b"").expect("test should release command output");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("client status should be readable") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{context}; expected client to exit after broken stdout within 10s");
        }
        thread::sleep(Duration::from_millis(5));
    };
    let stderr = stderr_reader
        .join()
        .expect("client stderr reader thread should finish");
    assert_eq!(
        status.signal(),
        Some(libc::SIGPIPE),
        "{context}; expected client terminated by SIGPIPE; actual status: {status:?}, stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        stderr.is_empty(),
        "{context}; expected no structured diagnostic on broken stdout; actual stderr: {:?}",
        String::from_utf8_lossy(&stderr)
    );
    wait_until_process_gone(child_pid, Duration::from_secs(4), context);
    wait_until_process_gone(background_pid, Duration::from_secs(4), context);
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!("{context}; expected server to terminate child group on disconnect"),
    );

    let follow_up = write_script(&root, "after-broken-stdout", "printf 'served\\n'");
    let after = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after broken stdout disconnect");
    assert_success(&after, context);
    assert_eq!(
        after.stdout, b"served\n",
        "{context}; server must keep serving after broken stdout cleanup; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_exits_sigpipe_and_server_terminates_group_when_stderr_pipe_breaks() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "broken-stderr",
        r#"printf '%s\n' "$$" > child.pid
sh -c 'exec sleep 30' &
printf '%s\n' "$!" > bg.pid
: > ready
while [ ! -e go ]; do sleep 0.01; done
while :; do printf 'flood\n' >&2; done"#,
    );
    let server = Server::start(&root);
    let context = "input: client stderr pipe read end closed while command floods stderr";

    let mut command = client(&root);
    command.current_dir(&root).arg(&script);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let stdout = child.stdout.take().expect("client stdout should be piped");
    let stderr = child.stderr.take().expect("client stderr should be piped");
    let stdout_reader = thread::spawn(move || read_pipe_to_end(stdout));
    drop(stderr);
    let child_pid_marker = root.join("child.pid");
    let ready = root.join("ready");
    wait_for_path(&ready, context);
    let child_pid = read_pid_file(&child_pid_marker, context);
    let background_pid = read_pid_file(&root.join("bg.pid"), context);
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);
    fs::write(root.join("go"), b"").expect("test should release command output");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("client status should be readable") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{context}; expected client to exit after broken stderr within 10s");
        }
        thread::sleep(Duration::from_millis(5));
    };
    let stdout = stdout_reader
        .join()
        .expect("client stdout reader thread should finish");
    assert_eq!(
        status.signal(),
        Some(libc::SIGPIPE),
        "{context}; expected client terminated by SIGPIPE; actual status: {status:?}, stdout: {:?}",
        String::from_utf8_lossy(&stdout)
    );
    wait_until_process_gone(child_pid, Duration::from_secs(4), context);
    wait_until_process_gone(background_pid, Duration::from_secs(4), context);
    wait_for_stderr_contains(
        &server,
        "client disconnected; terminated process group",
        &format!("{context}; expected server to terminate child group on disconnect"),
    );

    let follow_up = write_script(&root, "after-broken-stderr", "printf 'served\\n'");
    let after = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after broken stderr disconnect");
    assert_success(&after, context);
    assert_eq!(
        after.stdout, b"served\n",
        "{context}; server must keep serving after broken stderr cleanup; actual: {:?}",
        after.stdout
    );
}

#[test]
fn client_forwards_catchable_synchronous_fatal_signal() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "forward-segv",
        r#"trap 'printf "shell-segv\n" >> segv.log; exit 0' SEGV
: > ready
while :; do :; done"#,
    );
    let _server = Server::start(&root);
    let context = "input: SIGSEGV sent to moat client";

    let running = RunningClient::spawn(
        {
            let mut command = client(&root);
            command.current_dir(&root).arg(&script);
            command
        },
        context,
    );
    wait_for_path(&root.join("ready"), context);
    signal_test_process(running.pid(), "SEGV");
    let output = running.wait(Instant::now() + Duration::from_secs(10), context);
    assert_success(&output, context);
    let log = wait_for_file_contains(&root.join("segv.log"), "shell-segv", context);
    assert!(
        log.contains("shell-segv"),
        "{context}; expected client to forward SIGSEGV to child and remain alive; actual child log: {log:?}"
    );
}

#[test]
fn client_rejects_malformed_env_entries_with_clap_usage_error_before_running_command() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let marker = root.join("malformed-env-marker");
    let marker_value = marker.to_string_lossy().into_owned();
    let script = write_script(
        &root,
        "must-not-run-malformed-env",
        &format!(": > '{}'", marker_value.replace('\'', "'\\''")),
    );
    let cases: [(&str, &[&str]); 4] = [
        ("empty --env value", &["--env", ""]),
        ("empty --env key", &["--env", "=value"]),
        ("empty -e value", &["-e", ""]),
        ("empty -e key", &["-e", "=value"]),
    ];

    for (label, args) in cases {
        let output = client(&root)
            .current_dir(&root)
            .args(args)
            .arg(&script)
            .output()
            .expect("moat client should run");
        let context = format!("input: {label} before command");
        assert_exit_code(&output, 2, &context);
        assert_empty_stdout(&output, &context);
        assert_contains(
            &output.stderr,
            "error: invalid value",
            &format!("{context}; expected clap invalid-value prefix"),
        );
        assert_contains(
            &output.stderr,
            "for '--env <ENV>': environment key is empty",
            &format!("{context}; expected clap value validation for --env"),
        );
        assert_contains(
            &output.stderr,
            "Usage: moat",
            &format!("{context}; expected clap usage line"),
        );
        assert_contains(
            &output.stderr,
            "For more information, try '--help'.",
            &format!("{context}; expected clap help hint"),
        );
        assert_not_contains(
            &output.stderr,
            b"moat: ",
            &format!("{context}; expected no structured runtime diagnostic"),
        );
        let marker_exists = marker.exists();
        assert!(
            !marker_exists,
            "{context}; expected marker {marker:?} absent before running command; actual marker_exists: {marker_exists}"
        );
    }

    let quoted_output = client(&root)
        .current_dir(&root)
        .arg("--env")
        .arg("='quoted")
        .arg(&script)
        .output()
        .expect("moat client should run");
    let quoted_context = "input: malformed --env value containing a single quote";
    assert_exit_code(&quoted_output, 2, quoted_context);
    assert_empty_stdout(&quoted_output, quoted_context);
    assert_contains(
        &quoted_output.stderr,
        "error: invalid value \"='quoted\" for '--env <ENV>': environment key is empty",
        &format!("{quoted_context}; expected double-quoted invalid value with clap usage error"),
    );
    assert!(
        !marker.exists(),
        "{quoted_context}; expected marker {marker:?} absent before running command; actual marker exists: {}",
        marker.exists()
    );
}

#[test]
fn client_rejects_env_overrides_over_command_frame_limit_before_connecting() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();

    let mut command = client(&root);
    command.current_dir(&root);
    for index in 0..11 {
        command
            .arg("--env")
            .arg(format!("MOAT_109_BIG_{index}={}", "x".repeat(100_000)));
    }
    let output = command
        .arg("must-not-run-oversized-env")
        .output()
        .expect("moat client should run and reject oversized env");

    let context = "input: env overrides exceed 1 MiB command frame cap";
    assert_exit_code(&output, 1, context);
    assert_empty_stdout(&output, context);
    assert_contains(
        &output.stderr,
        "moat: cannot encode command frame: oversized frame",
        &format!("{context}; expected structured command frame limit diagnostic"),
    );
}

#[test]
fn server_rejects_invalid_probe_timeout_at_startup_with_operational_log() {
    for value in [
        "abc",
        "-1",
        "",
        "1.5",
        "999999999999999999999999999999999999999",
    ] {
        let workspace = TempWorkspace::new();
        let root = workspace.project_root();
        let mut server =
            Server::spawn_with(&root, &[("NIX_MOAT_PROBE_TIMEOUT", value)], Stdio::null());
        let context = format!("input: NIX_MOAT_PROBE_TIMEOUT={value:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = server
                .child
                .try_wait()
                .unwrap_or_else(|error| panic!("{context}; status read error: {error}"))
            {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "{context}; expected server to fail startup within 5s; actual still running; stderr: {:?}",
                server.stderr_text()
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert!(
            !status.success(),
            "{context}; expected nonzero exit status; actual: {status:?}, stderr: {:?}",
            server.stderr_text()
        );
        let stderr = server.stderr_text();
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "{context}; expected one startup failure line; actual stderr: {stderr:?}"
        );
        assert_log_line_format(lines[0]);
        assert!(
            lines[0].contains("ERROR moat-server: failed to start moat server:")
                && lines[0].contains("invalid probe timeout"),
            "{context}; expected operational startup failure log; actual stderr: {stderr:?}"
        );
        assert!(
            !stderr.contains("NIX_MOAT_PROBE_TIMEOUT")
                && (value.is_empty()
                    || (!stderr.contains(&format!(" {value}"))
                        && !stderr.contains(&format!("'{value}'"))
                        && !stderr.contains(&format!("\"{value}\"")))),
            "{context}; startup log must not include environment names or values; actual stderr: {stderr:?}"
        );
        assert!(
            !server.socket.exists(),
            "{context}; expected socket {:?} absent after invalid probe timeout; actual socket exists: {}",
            server.socket,
            server.socket.exists()
        );
    }
}

#[test]
fn server_sends_probe_after_connection_is_idle_for_probe_timeout() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(&root, "idle-cat", "exec cat");
    let _server = Server::start_with(&root, &[("NIX_MOAT_PROBE_TIMEOUT", "1")], Stdio::null());
    let (mut stream, (hello_kind, hello_payload)) = raw_handshake(&root, wire::VERSION);
    assert_eq!(
        hello_kind,
        wire::KIND_SERVER_HELLO,
        "input: raw handshake; expected server hello kind; actual: {hello_kind:?}"
    );
    assert_eq!(
        hello_payload,
        server_hello_payload(wire::VERSION),
        "input: raw handshake; expected matching server hello payload; actual: {hello_payload:?}"
    );
    let started = Instant::now();
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("raw stream should accept read timeout");

    let (probe_kind, probe_payload) = read_test_frame(&mut stream)
        .expect("raw client should read idle probe")
        .expect("idle server must send a probe frame");
    let elapsed = started.elapsed();
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "input: idle session with probe timeout 1s; expected probe frame; actual kind: 0x{probe_kind:02x}"
    );
    assert!(
        probe_payload.is_empty(),
        "input: idle probe; expected empty payload; actual: {probe_payload:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "input: probe timeout 1s; expected probe not before ~1s; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "input: probe timeout 1s; expected probe within 5s; actual elapsed: {elapsed:?}"
    );

    stream
        .write_all(&frame(wire::KIND_STDIN_EOF, &[]))
        .expect("raw stdin EOF frame should be writable");
    let exit_code = loop {
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("raw client should read frames after probe")
            .expect("server must send exit status after stdin EOF");
        match kind {
            wire::KIND_PROBE => {
                stream
                    .write_all(&frame(wire::KIND_PONG, &[]))
                    .expect("raw client should answer probe");
            }
            wire::KIND_EXIT_STATUS => {
                let (status_kind, value) = decode_exit_status_payload(&payload);
                assert_eq!(
                    status_kind, 0,
                    "input: idle cat before stdin EOF; expected normal exit status kind; actual: {status_kind}"
                );
                break value;
            }
            other => {
                panic!("input: idle cat after probe; unexpected server frame kind 0x{other:02x}")
            }
        }
    };
    assert_eq!(
        exit_code, 0,
        "input: idle cat terminated by stdin EOF; expected exit code 0; actual: {exit_code:?}"
    );
}

#[test]
fn server_terminates_process_group_when_client_misses_probe() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "liveness-pgroup",
        "echo $$ > child.pid\nsleep 30 >/dev/null 2>&1 &\necho $! > bg.pid\nwait",
    );
    let server = Server::start_with(&root, &[("NIX_MOAT_PROBE_TIMEOUT", "1")], Stdio::null());
    let (mut stream, _) = raw_handshake(&root, wire::VERSION);
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("child.pid"), "liveness command should start");
    wait_for_path(
        &root.join("bg.pid"),
        "liveness background command should start",
    );
    let child_pid = read_pid_file(&root.join("child.pid"), "liveness direct child");
    let background_pid = read_pid_file(&root.join("bg.pid"), "liveness background child");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("raw stream should accept read timeout");
    let (probe_kind, _) = read_test_frame(&mut stream)
        .expect("raw client should read liveness probe")
        .expect("liveness probe must arrive");
    assert_eq!(
        probe_kind,
        wire::KIND_PROBE,
        "input: idle command with timeout 1s; expected first frame to be probe; actual kind: 0x{probe_kind:02x}"
    );

    let after_probe = Instant::now();
    let closed = match read_test_frame(&mut stream) {
        Ok(None) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            true
        }
        other => panic!(
            "input: missing pong after probe; expected server to close connection; actual: {other:?}"
        ),
    };
    let elapsed = after_probe.elapsed();
    assert!(
        closed,
        "input: missing pong after probe; expected: closed connection (true); actual closed: {closed}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "input: missing pong after probe timeout 1s; expected another full timeout before closing; actual elapsed: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "input: missing pong after probe timeout 1s; expected close within 4s; actual elapsed: {elapsed:?}"
    );

    wait_until_process_gone(
        background_pid,
        Duration::from_secs(5),
        "missing pong must terminate background process group member",
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(5),
        "missing pong must terminate direct child",
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: missing pong cleanup; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
    wait_for_stderr_contains(
        &server,
        "liveness timeout",
        "server must log liveness timeout cleanup",
    );
}

#[test]
fn server_cleans_up_command_immediately_on_client_socket_eof() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "eof-pgroup",
        "echo $$ > child.pid\nsleep 30 >/dev/null 2>&1 &\necho $! > bg.pid\nwait",
    );
    let follow_up = write_script(&root, "after-eof-cleanup", "printf 'served\\n'");
    let server = Server::start_with(&root, &[("NIX_MOAT_PROBE_TIMEOUT", "30")], Stdio::null());
    let (mut stream, _) = raw_handshake(&root, wire::VERSION);
    stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[script.as_os_str().as_bytes()],
                root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("raw command frame should be writable");
    wait_for_path(&root.join("child.pid"), "eof command should start");
    wait_for_path(&root.join("bg.pid"), "eof background command should start");
    let child_pid = read_pid_file(&root.join("child.pid"), "eof direct child");
    let background_pid = read_pid_file(&root.join("bg.pid"), "eof background child");
    let _child_guard = ProcessGuard::new(child_pid);
    let _background_guard = ProcessGuard::new(background_pid);

    drop(stream);

    wait_until_process_gone(
        background_pid,
        Duration::from_secs(4),
        "clean client socket EOF must immediately terminate background process group member without waiting for 30s probe timeout",
    );
    wait_until_process_gone(
        child_pid,
        Duration::from_secs(4),
        "clean client socket EOF must immediately terminate direct child without waiting for 30s probe timeout",
    );
    let zombies = zombie_children_of(server.child.id());
    assert!(
        zombies.is_empty(),
        "input: clean EOF cleanup; expected no zombie children of server pid {}; actual zombies: {zombies:?}",
        server.child.id()
    );
    wait_for_stderr_contains(
        &server,
        "client disconnected",
        "server must log clean client disconnect cleanup",
    );

    let output = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run after EOF cleanup");
    assert_success(&output, "server must keep serving after client EOF cleanup");
    assert_eq!(
        output.stdout, b"served\n",
        "follow-up command must run after client EOF cleanup; actual: {:?}",
        output.stdout
    );
}

#[test]
fn live_client_answers_probes_while_stdout_blocked_and_survives() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let source = root.join("blocked-liveness-output.bin");
    let payload: Vec<u8> = (0..(wire::INITIAL_CREDIT * 2 + 1234))
        .map(|index| u8::try_from((index * 19 + 5) % 251).expect("pattern byte fits u8"))
        .collect();
    fs::write(&source, &payload).expect("test should write blocked output source");
    let script = write_script(
        &root,
        "stdout-blocked-liveness",
        concat!(
            ": > output.started\n",
            "(sleep 2.5; : > liveness-survived) &\n",
            "cat \"$1\"\n",
            "wait\n"
        ),
    );
    let _server = Server::start_with(&root, &[("NIX_MOAT_PROBE_TIMEOUT", "1")], Stdio::null());

    let mut child = client(&root)
        .current_dir(&root)
        .arg(&script)
        .arg(&source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    wait_for_path(
        &root.join("output.started"),
        "blocked-output liveness command should start",
    );
    wait_for_path_within(
        &root.join("liveness-survived"),
        Duration::from_secs(6),
        "client must answer probes while stdout is blocked so command survives past 2 probe intervals",
    );

    let mut stdout = child.stdout.take().expect("client stdout should be piped");
    let mut actual = Vec::new();
    stdout
        .read_to_end(&mut actual)
        .expect("test should drain blocked client stdout");
    let output = child
        .wait_with_output()
        .expect("moat client should finish after stdout drains");
    assert_success(
        &output,
        "input: client survived probes with blocked stdout then drained",
    );
    assert_eq!(
        actual,
        payload,
        "input: {} blocked stdout bytes; expected complete ordered payload; actual length: {}",
        payload.len(),
        actual.len()
    );
    assert!(
        output.stderr.is_empty(),
        "input: blocked stdout liveness; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn client_answers_probe_while_stdin_credit_blocked() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let fake = bind_fake_server(&root, |mut stream| {
        server_handshake_on_stream(&mut stream);
        read_command_on_stream(&mut stream);
        let mut received = 0_usize;
        while received < wire::INITIAL_CREDIT {
            let (kind, payload) = read_test_frame(&mut stream)
                .expect("fake server should read stdin frame")
                .expect("client must send stdin data up to initial credit");
            assert_eq!(
                kind,
                wire::KIND_STDIN_DATA,
                "expected client stdin data frame; actual kind: 0x{kind:02x}"
            );
            received += payload.len();
        }
        assert_eq!(
            received,
            wire::INITIAL_CREDIT,
            "client must stop stdin data at initial credit before probe; actual: {received:?}"
        );
        stream
            .write_all(&frame(wire::KIND_PROBE, &[]))
            .expect("fake server should probe while stdin is credit-blocked");
        let (kind, payload) = read_test_frame(&mut stream)
            .expect("fake server should read client pong")
            .expect("client must answer probe while stdin is credit-blocked");
        match kind {
            wire::KIND_PONG => assert!(
                payload.is_empty(),
                "input: stdin-blocked probe response; expected empty pong; actual: {payload:?}"
            ),
            wire::KIND_STDIN_DATA => panic!(
                "client sent stdin data beyond granted credit: {} bytes",
                payload.len()
            ),
            other => {
                panic!("unexpected client frame kind 0x{other:02x} while waiting for pong")
            }
        }
        stream
            .write_all(&frame(wire::KIND_EXIT_STATUS, &exit_status_payload(6)))
            .expect("fake server should send exit status after pong");
    });

    let mut child = client(&root)
        .current_dir(&root)
        .arg("/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("moat client should spawn");
    let mut stdin = child.stdin.take().expect("client stdin should be piped");
    let input_writer = thread::spawn(move || {
        let chunk = vec![b'b'; 16 * 1024];
        for _ in 0..256 {
            if stdin.write_all(&chunk).is_err() {
                break;
            }
        }
    });

    let output = child
        .wait_with_output()
        .expect("moat client should exit after fake server exit frame");
    input_writer
        .join()
        .expect("test stdin writer thread should finish");
    fake.join()
        .expect("fake stdin-blocked probe server should finish");
    assert_exit_code(
        &output,
        6,
        "input: probe while stdin credit-blocked then exit 6",
    );
    assert!(
        output.stderr.is_empty(),
        "input: stdin-blocked probe; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one concurrent workflow checks fixed handshake and command timeouts for enabled and disabled probing"
)]
fn handshake_and_command_read_timeouts_are_fixed_ten_seconds_independent_of_probe_config() {
    let disabled_workspace = TempWorkspace::new();
    let disabled_root = disabled_workspace.project_root();
    let disabled_server = Server::start_with(
        &disabled_root,
        &[("NIX_MOAT_PROBE_TIMEOUT", "0")],
        Stdio::null(),
    );
    let enabled_workspace = TempWorkspace::new();
    let enabled_root = enabled_workspace.project_root();
    let enabled_server = Server::start_with(
        &enabled_root,
        &[("NIX_MOAT_PROBE_TIMEOUT", "1")],
        Stdio::null(),
    );

    for (root, label) in [
        (&disabled_root, "probe disabled"),
        (&enabled_root, "probe timeout 1s"),
    ] {
        let mut clean = connect_with_timeout(root);
        clean
            .shutdown(Shutdown::Write)
            .expect("clean EOF test connection should half-close");
        let mut response = Vec::new();
        clean
            .read_to_end(&mut response)
            .expect("clean EOF test connection should close");
        assert!(
            response.is_empty(),
            "input: {label} clean EOF before any byte; expected empty response; actual: {response:?}"
        );
    }

    let disabled_handshake =
        spawn_stalled_handshake_close(&disabled_root, "input: probe disabled incomplete handshake");
    let disabled_command = spawn_stalled_command_close(
        &disabled_root,
        "input: probe disabled incomplete command frame",
    );
    let enabled_handshake = spawn_stalled_handshake_close(
        &enabled_root,
        "input: probe timeout 1s incomplete handshake",
    );
    let enabled_command = spawn_stalled_command_close(
        &enabled_root,
        "input: probe timeout 1s incomplete command frame",
    );
    let slow_drip_workspace = TempWorkspace::new();
    let slow_drip_root = slow_drip_workspace.project_root();
    let slow_drip_server = Server::start_with(
        &slow_drip_root,
        &[("NIX_MOAT_PROBE_TIMEOUT", "0")],
        Stdio::null(),
    );
    let slow_drip = spawn_slow_drip_request_close(
        &slow_drip_root,
        "input: probe disabled slow-drip handshake and command frame",
    );

    let idle_script = write_script(&disabled_root, "no-probe-cat", "exec cat");
    let (mut idle_stream, _) = raw_handshake(&disabled_root, wire::VERSION);
    idle_stream
        .write_all(&frame(
            wire::KIND_COMMAND,
            &command_payload(
                &[idle_script.as_os_str().as_bytes()],
                disabled_root.as_os_str().as_bytes(),
                &[],
            ),
        ))
        .expect("idle command frame should be writable");
    idle_stream
        .set_read_timeout(Some(Duration::from_millis(10_600)))
        .expect("idle stream should accept long read timeout");
    let idle_started = Instant::now();
    match read_test_frame(&mut idle_stream) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) => {}
        Ok(Some((kind, payload))) => panic!(
            "input: NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected no probe; actual frame kind 0x{kind:02x} with {} bytes",
            payload.len()
        ),
        Ok(None) => panic!(
            "input: NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected connection open; actual closed"
        ),
        Err(error) => panic!(
            "input: NIX_MOAT_PROBE_TIMEOUT=0 idle session for 10.6s; expected no probe; actual error: {error}"
        ),
    }
    let idle_elapsed = idle_started.elapsed();
    assert!(
        idle_elapsed >= Duration::from_millis(10_300),
        "input: NIX_MOAT_PROBE_TIMEOUT=0; expected no probe through 10s default interval; actual wait: {idle_elapsed:?}"
    );
    idle_stream
        .write_all(&frame(wire::KIND_STDIN_EOF, &[]))
        .expect("idle stdin EOF frame should be writable");
    idle_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("idle stream should restore read timeout");
    loop {
        let (kind, payload) = read_test_frame(&mut idle_stream)
            .expect("idle stream should read exit status")
            .expect("idle cat should exit after stdin EOF");
        match kind {
            wire::KIND_EXIT_STATUS => {
                assert_eq!(
                    decode_exit_status_payload(&payload),
                    (0, 0),
                    "input: idle cat with probing disabled; expected exit status 0; actual: {:?}",
                    decode_exit_status_payload(&payload)
                );
                break;
            }
            wire::KIND_PROBE => {
                idle_stream
                    .write_all(&frame(wire::KIND_PONG, &[]))
                    .expect("idle stream should answer unexpected post-wait probe");
            }
            other => {
                panic!("input: idle cat with probing disabled; unexpected frame kind 0x{other:02x}")
            }
        }
    }

    for (handle, label) in [
        (disabled_handshake, "probe disabled incomplete handshake"),
        (disabled_command, "probe disabled incomplete command frame"),
        (enabled_handshake, "probe timeout 1s incomplete handshake"),
        (enabled_command, "probe timeout 1s incomplete command frame"),
        (
            slow_drip,
            "probe disabled slow-drip handshake and command frame",
        ),
    ] {
        let elapsed = handle
            .join()
            .unwrap_or_else(|_| panic!("input: {label}; stalled-connection watcher panicked"));
        assert!(
            elapsed >= Duration::from_secs(8),
            "input: {label}; expected fixed 10s total deadline not shortened by probe config; actual elapsed: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(14),
            "input: {label}; expected fixed 10s total deadline to close connection promptly; actual elapsed: {elapsed:?}"
        );
    }
    wait_for_stderr_contains(
        &slow_drip_server,
        "read timed out waiting for command frame",
        "input: probe disabled slow-drip handshake and command frame; expected deadline timeout log",
    );

    for (server, label) in [
        (&disabled_server, "probe disabled server"),
        (&enabled_server, "probe timeout 1s server"),
    ] {
        wait_for_stderr_occurrences(
            server,
            b"read timed out waiting for",
            2,
            &format!("input: {label}; expected both handshake and command read timeouts logged"),
        );
        let stderr = server.stderr_text();
        let rejected: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("rejected connection:"))
            .collect();
        assert_eq!(
            rejected.len(),
            2,
            "input: {label}; expected exactly the two timeout rejections and silent clean EOF; actual stderr: {stderr:?}"
        );
        assert!(
            rejected
                .iter()
                .all(|line| { line.contains("rejected connection: read timed out waiting for") }),
            "input: {label}; expected timeout rejections only; actual stderr: {stderr:?}"
        );
    }
}

#[test]
fn client_forwards_literal_env_override_and_short_alias() {
    let workspace = TempWorkspace::new();
    let root = workspace.project_root();
    let script = write_script(
        &root,
        "show-literal-env",
        "printf '%s|%s\\n' \"$MOAT_LITERAL\" \"$MOAT_PAIR\"",
    );
    let server = Server::start_with(
        &root,
        &[
            ("MOAT_LITERAL", "server-literal"),
            ("MOAT_PAIR", "server-pair"),
        ],
        Stdio::null(),
    );

    let output = client(&root)
        .current_dir(&root)
        .arg("--env")
        .arg("MOAT_LITERAL=client-literal")
        .arg("-e")
        .arg("MOAT_PAIR=a=b=c")
        .arg(&script)
        .output()
        .expect("moat client should run");

    let context = "input: --env literal and -e value containing '='";
    assert_success(&output, context);
    assert_eq!(
        output.stdout, b"client-literal|a=b=c\n",
        "{context}; expected later --env and -e overrides applied and split only at first '='; actual: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "{context}; expected empty stderr; actual: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server_stderr = server.stderr_bytes();
    assert_not_contains(
        &server_stderr,
        b"client-literal",
        "{context}; server logs must never contain env override values",
    );
    assert_not_contains(
        &server_stderr,
        b"a=b=c",
        "{context}; server logs must never contain env override values with '='",
    );

    let follow_up = write_script(
        &root,
        "show-server-env-after-override",
        "printf '%s|%s\\n' \"$MOAT_LITERAL\" \"$MOAT_PAIR\"",
    );
    let after = client(&root)
        .current_dir(&root)
        .arg(&follow_up)
        .output()
        .expect("moat client should run");
    assert_success(
        &after,
        "follow-up command without env overrides should succeed",
    );
    assert_eq!(
        after.stdout, b"server-literal|server-pair\n",
        "env overrides must apply only to the forwarded command they were passed to; actual: {:?}",
        after.stdout
    );
}
