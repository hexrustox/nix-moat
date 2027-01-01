//! Cross-cutting process, wait, assertion, and frame helpers shared by the
//! forwarding integration tests.

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::support::polling::wait_until;
use crate::support::process::{ChildIo, OutputTarget, RunningChild, StdinInput};
use crate::support::workspace::{Workspace, find_program_on_path};
use crate::wire;

pub(crate) const CLIENT_BIN: &str = env!("CARGO_BIN_EXE_moat");

pub(crate) const SERVER_BIN: &str = env!("CARGO_BIN_EXE_moat-server");

pub(crate) const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct Server {
    pub(crate) child: RunningChild,
    pub(crate) socket: PathBuf,
    pub(crate) stdout_log: PathBuf,
    pub(crate) stderr_log: PathBuf,
}

impl Server {
    pub(crate) fn start(workspace: &Workspace, root: &Path) -> Self {
        Self::start_with(workspace, root, &[], Stdio::null())
    }

    pub(crate) fn start_with(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
    ) -> Self {
        Self::start_configured(workspace, root, envs, stdin, |_| {})
    }

    pub(crate) fn start_ignoring_job_control_signals(workspace: &Workspace, root: &Path) -> Self {
        Self::start_configured(
            workspace,
            root,
            &[],
            Stdio::null(),
            ignore_job_control_signals,
        )
    }

    pub(crate) fn start_configured(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut server = Self::spawn_configured(workspace, root, envs, stdin, configure);
        server.wait_until_ready();
        server
    }

    pub(crate) fn start_program_with(
        workspace: &Workspace,
        root: &Path,
        program: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
    ) -> Self {
        let mut server = Self::spawn_program_with(workspace, root, program, envs, stdin);
        server.wait_until_ready();
        server
    }

    pub(crate) fn spawn_program_with(
        workspace: &Workspace,
        root: &Path,
        program: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
    ) -> Self {
        Self::spawn_program_configured_with_stderr(
            workspace,
            root,
            program,
            envs,
            stdin,
            None,
            |_| {},
        )
    }

    pub(crate) fn spawn_with(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
    ) -> Self {
        Self::spawn_configured(workspace, root, envs, stdin, |_| {})
    }

    pub(crate) fn spawn_configured(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        Self::spawn_configured_with_stderr(workspace, root, envs, stdin, None, configure)
    }

    pub(crate) fn spawn_with_stderr(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        stderr: Stdio,
    ) -> Self {
        Self::spawn_configured_with_stderr(workspace, root, envs, stdin, Some(stderr), |_| {})
    }

    fn spawn_configured_with_stderr(
        workspace: &Workspace,
        root: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        stderr: Option<Stdio>,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        Self::spawn_program_configured_with_stderr(
            workspace,
            root,
            Path::new(SERVER_BIN),
            envs,
            stdin,
            stderr,
            configure,
        )
    }

    fn spawn_program_configured_with_stderr(
        workspace: &Workspace,
        root: &Path,
        program: &Path,
        envs: &[(&str, &str)],
        stdin: Stdio,
        stderr: Option<Stdio>,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        static NEXT_SERVER: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT_SERVER.fetch_add(1, Ordering::Relaxed);
        let log_dir = root.parent().expect("project root should have a parent");
        let stdout_log = log_dir.join(format!("server-{serial}.stdout"));
        let stderr_log = log_dir.join(format!("server-{serial}.stderr"));

        let stdout_file = File::create(&stdout_log).expect("server stdout log should be creatable");
        let stderr_file = File::create(&stderr_log).expect("server stderr log should be creatable");
        let stderr = stderr.unwrap_or_else(|| Stdio::from(stderr_file));
        let mut prepared = workspace.prepare_command(program, root);
        prepared = prepared
            .env(
                "__NIX_MOAT_LOADED_DEVSHELL_FINGERPRINT",
                r#"{"state":"empty"}"#,
            )
            .env("__NIX_MOAT_BASE_ENVIRONMENT", "AAAAAA==");
        for (key, value) in envs {
            prepared = prepared.env(key, value);
        }
        let mut command = prepared.build();
        configure(&mut command);
        let child = RunningChild::spawn_with_io(
            &mut command,
            ChildIo {
                stdin: StdinInput::Stdio(stdin),
                stdout: OutputTarget::Stdio(Stdio::from(stdout_file)),
                stderr: OutputTarget::Stdio(stderr),
            },
            "moat-server should spawn",
        );

        Self {
            child,
            socket: root.join(".nix-moat/server.sock"),
            stdout_log,
            stderr_log,
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.pid()
    }

    pub(crate) fn wait_until_ready(&mut self) {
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

    pub(crate) fn stdout_bytes(&self) -> Vec<u8> {
        fs::read(&self.stdout_log).unwrap_or_else(|error| {
            panic!(
                "failed to read server stdout log {:?}: {error}",
                self.stdout_log
            )
        })
    }

    pub(crate) fn stderr_bytes(&self) -> Vec<u8> {
        fs::read(&self.stderr_log).unwrap_or_else(|error| {
            panic!(
                "failed to read server stderr log {:?}: {error}",
                self.stderr_log
            )
        })
    }

    pub(crate) fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_bytes()).into_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        signal_test_process(self.child.pid(), "TERM");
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
        let _ = self.child.kill_and_reap();
    }
}

pub(crate) fn ignore_job_control_signals_in_child() -> io::Result<()> {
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

pub(crate) fn ignore_job_control_signals(command: &mut Command) {
    // SAFETY: the closure runs after fork before exec and only calls
    // async-signal-safe libc signal-state functions without allocating.
    unsafe {
        command.pre_exec(ignore_job_control_signals_in_child);
    }
}

pub(crate) fn client(workspace: &Workspace, root: &Path) -> Command {
    let working_directory = env::current_dir().expect("test current directory should be readable");
    workspace
        .prepare_command(CLIENT_BIN, working_directory)
        .env("__NIX_MOAT_PROJECT_ROOT", root)
        .env("__NIX_MOAT_CLIENT_CONFIG", r#"{"forwardEnv":[]}"#)
        .build()
}

pub(crate) struct RunningClient {
    pub(crate) child: RunningChild,
}

impl RunningClient {
    pub(crate) fn spawn(mut command: Command, context: &str) -> Self {
        Self {
            child: RunningChild::spawn(&mut command, context),
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.pid()
    }

    pub(crate) fn kill(self) {
        self.child.kill();
    }

    pub(crate) fn wait(self, deadline: Instant, context: &str) -> Output {
        let timeout = deadline.saturating_duration_since(Instant::now());
        self.child.wait_for(timeout, context)
    }
}

pub(crate) struct PanicRelease {
    pub(crate) path: PathBuf,
}

impl PanicRelease {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for PanicRelease {
    fn drop(&mut self) {
        let _ = fs::write(&self.path, b"release\n");
    }
}

pub(crate) fn wait_for_path(path: &Path, context: &str) {
    wait_for_path_within(path, WAIT_TIMEOUT, context);
}

pub(crate) fn wait_for_path_within(path: &Path, timeout: Duration, context: &str) {
    let wait_context =
        format!("{context}; input: path {path:?}; expected: exists within {timeout:?}");
    wait_until(timeout, POLL_INTERVAL, &wait_context, || {
        if path.exists() {
            Ok(())
        } else {
            Err(format!("path {path:?} does not exist"))
        }
    });
}

pub(crate) fn host_shell() -> PathBuf {
    find_program_on_path("sh").unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

pub(crate) struct ProcessStat {
    pub(crate) state: String,
    pub(crate) ppid: u32,
    pub(crate) pgrp: u32,
}

pub(crate) fn process_stat(pid: u32) -> Option<ProcessStat> {
    let contents = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = contents.get(contents.rfind(')')? + 1..)?;
    let mut fields = after_name.split_whitespace();
    Some(ProcessStat {
        state: fields.next()?.to_owned(),
        ppid: fields.next()?.parse().ok()?,
        pgrp: fields.next()?.parse().ok()?,
    })
}

pub(crate) fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

pub(crate) fn zombie_children_of(parent_pid: u32) -> Vec<u32> {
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

pub(crate) fn read_pid_file(path: &Path, context: &str) -> u32 {
    let contents = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("{context}; expected pid file {path:?}; actual error: {error}")
    });
    contents.trim().parse::<u32>().unwrap_or_else(|error| {
        panic!("{context}; expected numeric pid in {path:?}; actual contents: {contents:?}; error: {error}")
    })
}

pub(crate) struct ControlledPipe {
    pub(crate) reader: File,
    pub(crate) writer: File,
}

pub(crate) fn controlled_pipe(context: &str) -> ControlledPipe {
    let mut fds = [-1_i32; 2];
    // SAFETY: `fds` points to two valid integer slots for `pipe2` to write;
    // `O_CLOEXEC` keeps unrelated child processes from inheriting the pipe.
    let result = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(
        result,
        0,
        "{context}; expected pipe creation result 0; actual: {result}, error: {:?}",
        io::Error::last_os_error()
    );
    // SAFETY: `pipe` succeeded and `fds[0]` is a fresh open read descriptor
    // owned by this helper.
    let reader = unsafe { File::from_raw_fd(fds[0]) };
    // SAFETY: `pipe` succeeded and `fds[1]` is a fresh open write descriptor
    // owned by this helper.
    let writer = unsafe { File::from_raw_fd(fds[1]) };
    ControlledPipe { reader, writer }
}

pub(crate) fn signal_test_process(pid: u32, signal: &str) {
    let _ = Command::new(host_shell())
        .arg("-c")
        .arg(format!("kill -{signal} -- {pid} >/dev/null 2>&1"))
        .status();
}

pub(crate) struct ProcessGuard {
    pub(crate) pid: u32,
}

impl ProcessGuard {
    pub(crate) fn new(pid: u32) -> Self {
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

pub(crate) fn wait_until_process_gone(pid: u32, timeout: Duration, context: &str) {
    let wait_context =
        format!("{context}; input: process {pid}; expected: gone within {timeout:?}");
    wait_until(timeout, POLL_INTERVAL, &wait_context, || {
        if process_exists(pid) {
            Err(format!("/proc/{pid} still exists"))
        } else {
            Ok(())
        }
    });
}

pub(crate) fn assert_process_gone(pid: u32, context: &str) {
    if process_exists(pid) {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        panic!("{context}; expected process {pid} to be gone; actual /proc/{pid}/stat: {stat:?}");
    }
}

pub(crate) fn wait_for_server_exit(
    server: &mut Server,
    timeout: Duration,
    context: &str,
) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        match server.child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let status = server.child.kill_and_reap();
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

pub(crate) fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}; expected: exit status 0; actual: status {:?}, stdout: {:?}, stderr: {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn assert_exit_code(output: &Output, expected: i32, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{context}; expected: exit status {expected}; actual: {:?}, stdout: {:?}, stderr: {:?}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn assert_empty_stdout(output: &Output, context: &str) {
    assert!(
        output.stdout.is_empty(),
        "{context}; expected: empty stdout; actual: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

pub(crate) fn assert_contains(haystack: &[u8], needle: &str, context: &str) {
    let needle = needle.as_bytes();
    assert!(
        haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "{context}; expected to contain {needle:?}; actual bytes: {:?}",
        String::from_utf8_lossy(haystack)
    );
}

pub(crate) fn assert_not_contains(haystack: &[u8], needle: &[u8], context: &str) {
    assert!(
        !haystack
            .windows(needle.len())
            .any(|window| window == needle),
        "{context}; expected not to contain {needle:?}; actual bytes: {:?}",
        String::from_utf8_lossy(haystack)
    );
}

pub(crate) fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

pub(crate) fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("test frame payload length should fit in u32");
    let mut bytes = Vec::with_capacity(wire::HEADER_BYTES + payload.len());
    bytes.push(kind);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

pub(crate) fn frame_header(kind: u8, payload_length: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(wire::HEADER_BYTES);
    bytes.push(kind);
    bytes.extend_from_slice(&payload_length.to_le_bytes());
    bytes
}

pub(crate) fn error_payload(kind: u8, message: &str) -> Vec<u8> {
    let mut payload = vec![kind];
    payload.extend_from_slice(message.as_bytes());
    payload
}

pub(crate) fn client_hello_payload(version: u32) -> Vec<u8> {
    let mut payload = wire::MAGIC.to_vec();
    payload.extend_from_slice(&version.to_le_bytes());
    payload
}

pub(crate) fn server_hello_payload(version: u32) -> Vec<u8> {
    version.to_le_bytes().to_vec()
}

pub(crate) fn command_payload(argv: &[&[u8]], cwd: &[u8], env: &[(&[u8], &[u8])]) -> Vec<u8> {
    command_payload_with_terminal(argv, cwd, env, 0, 0, 0)
}

pub(crate) fn tty_command_payload(
    argv: &[&[u8]],
    cwd: &[u8],
    env: &[(&[u8], &[u8])],
    rows: u16,
    cols: u16,
) -> Vec<u8> {
    command_payload_with_terminal(argv, cwd, env, 1, rows, cols)
}

fn command_payload_with_terminal(
    argv: &[&[u8]],
    cwd: &[u8],
    env: &[(&[u8], &[u8])],
    tty: u8,
    rows: u16,
    cols: u16,
) -> Vec<u8> {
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
    payload.push(tty);
    payload.extend_from_slice(&rows.to_le_bytes());
    payload.extend_from_slice(&cols.to_le_bytes());
    payload
}

pub(crate) fn window_size_payload(rows: u16, cols: u16) -> Vec<u8> {
    let mut payload = rows.to_le_bytes().to_vec();
    payload.extend_from_slice(&cols.to_le_bytes());
    payload
}

pub(crate) fn credit_payload(bytes: u32) -> Vec<u8> {
    bytes.to_le_bytes().to_vec()
}

pub(crate) fn exit_status_payload(code: u32) -> Vec<u8> {
    let mut payload = vec![0_u8];
    payload.extend_from_slice(&code.to_le_bytes());
    payload
}

pub(crate) fn decode_exit_status_payload(payload: &[u8]) -> (u8, u32) {
    assert_eq!(
        payload.len(),
        5,
        "expected 5-byte exit status payload; actual: {payload:?}"
    );
    let value = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    (payload[0], value)
}

pub(crate) fn read_test_frame(stream: &mut UnixStream) -> io::Result<Option<(u8, Vec<u8>)>> {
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

pub(crate) fn connect_with_timeout(root: &Path) -> UnixStream {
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

pub(crate) fn raw_exchange(root: &Path, bytes: &[u8]) -> Vec<u8> {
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

pub(crate) fn raw_handshake(root: &Path, version: u32) -> (UnixStream, (u8, Vec<u8>)) {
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

pub(crate) fn raw_session(root: &Path, frames: &[Vec<u8>]) -> Vec<(u8, Vec<u8>)> {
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

pub(crate) fn collect_data(frames: &[(u8, Vec<u8>)], kind: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for (frame_kind, payload) in frames {
        if *frame_kind == kind {
            data.extend_from_slice(payload);
        }
    }
    data
}

pub(crate) fn find_frame(frames: &[(u8, Vec<u8>)], kind: u8) -> Option<&[u8]> {
    frames
        .iter()
        .find(|(frame_kind, _)| *frame_kind == kind)
        .map(|(_, payload)| payload.as_slice())
}

pub(crate) fn raw_exit_code(frames: &[(u8, Vec<u8>)]) -> Option<u32> {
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

pub(crate) fn bind_fake_server(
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

pub(crate) fn server_handshake_on_stream(stream: &mut UnixStream) {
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

pub(crate) fn read_command_on_stream(stream: &mut UnixStream) {
    let (kind, _) = read_test_frame(stream)
        .expect("fake server should read command")
        .expect("command frame must arrive");
    assert_eq!(
        kind,
        wire::KIND_COMMAND,
        "fake server expected command frame kind; actual: {kind:?}"
    );
}

pub(crate) fn assert_log_line_format(line: &str) {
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
        matches!(level, "ERROR" | "WARNING" | "INFO"),
        "log level must be ERROR, WARNING, or INFO; actual line: {line:?}"
    );
}

pub(crate) fn assert_log_lines_timestamp_order(stderr: &str) {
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

pub(crate) fn wait_for_stderr_contains(server: &Server, needle: &str, context: &str) {
    let wait_context = format!(
        "{context}; input: server stderr {:?}; expected: contains {needle:?} within {WAIT_TIMEOUT:?}",
        server.stderr_log
    );
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let stderr = server.stderr_text();
        if stderr.contains(needle) {
            Ok(())
        } else {
            Err(format!("actual server stderr: {stderr:?}"))
        }
    });
}

pub(crate) fn wait_for_stderr_occurrences(
    server: &Server,
    needle: &[u8],
    minimum: usize,
    context: &str,
) {
    let needle_text = String::from_utf8_lossy(needle);
    let wait_context = format!(
        "{context}; input: server stderr {:?}, needle {needle_text:?}; expected: at least {minimum} occurrences within {WAIT_TIMEOUT:?}",
        server.stderr_log
    );
    wait_until(WAIT_TIMEOUT, POLL_INTERVAL, &wait_context, || {
        let stderr = server.stderr_bytes();
        let count = count_occurrences(&stderr, needle);
        if count >= minimum {
            Ok(())
        } else {
            Err(format!(
                "actual occurrences: {count}; actual server stderr: {:?}",
                String::from_utf8_lossy(&stderr)
            ))
        }
    });
}
