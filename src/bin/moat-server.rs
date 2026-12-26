//! `moat-server` owns the socket under `.nix-moat/` in the project root and runs forwarded commands.

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const GROUP_TERM_GRACE: Duration = Duration::from_secs(2);
const GROUP_KILL_WAIT: Duration = Duration::from_secs(5);
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const OUTPUT_POLL_TIMEOUT: libc::c_int = 25;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const PROBE_TIMEOUT_ENV: &str = "NIX_MOAT_PROBE_TIMEOUT";
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

use nix_moat::protocol::{
    self, CommandFrame, CreditAllowance, CreditWindow, ErrorFrame, ExitStatusFrame,
    ForwardErrorKind, FrameWriter, ProtocolError,
};
use nix_moat::{
    MOAT_DIR, SOCKET_PATH, ensure_gitignore, ensure_moat_dir, quote,
    startup_handshake::notify_server_ready,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(format_args!("{error}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let probe_timeout = probe_timeout_from_env()?;
    become_child_subreaper()?;
    let reaper = Arc::new(ProcessReaper::start()?);

    let moat_dir = Path::new(MOAT_DIR);
    ensure_moat_dir(moat_dir)?;
    ensure_gitignore(&moat_dir.join(".gitignore"))?;

    let socket_path = Path::new(SOCKET_PATH);
    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, Permissions::from_mode(0o600))?;
    notify_server_ready();
    serve(&listener, &reaper, probe_timeout)
}

fn probe_timeout_from_env() -> io::Result<Option<Duration>> {
    let Some(value) = env::var_os(PROBE_TIMEOUT_ENV) else {
        return Ok(Some(DEFAULT_PROBE_TIMEOUT));
    };
    let bytes = value.as_bytes();
    let parse_error = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid {PROBE_TIMEOUT_ENV} value {}: expected a non-negative integer number of seconds",
                quote(String::from_utf8_lossy(bytes))
            ),
        )
    };
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(parse_error());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| parse_error())?;
    let seconds = text.parse::<u64>().map_err(|_| parse_error())?;
    if seconds == 0 {
        Ok(None)
    } else {
        Ok(Some(Duration::from_secs(seconds)))
    }
}

fn serve(
    listener: &UnixListener,
    reaper: &Arc<ProcessReaper>,
    probe_timeout: Option<Duration>,
) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _address)) => {
                if let Err(error) = spawn_connection(stream, Arc::clone(reaper), probe_timeout) {
                    log(format_args!("failed to start connection handler: {error}"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
fn become_child_subreaper() -> io::Result<()> {
    // SAFETY: `prctl` with `PR_SET_CHILD_SUBREAPER` takes one integer option
    // value and does not dereference pointers or access process memory.
    let result = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn become_child_subreaper() -> io::Result<()> {
    Ok(())
}

struct ProcessReaper {
    state: Arc<ReaperState>,
}

struct ReaperState {
    children: Mutex<HashMap<i32, Sender<ExitStatus>>>,
    child_added: Condvar,
}

impl ProcessReaper {
    fn start() -> io::Result<Self> {
        let state = Arc::new(ReaperState {
            children: Mutex::new(HashMap::new()),
            child_added: Condvar::new(),
        });
        let worker_state = Arc::clone(&state);
        thread::Builder::new()
            .name("moat-reaper".to_owned())
            .spawn(move || reap_children(&worker_state))?;
        Ok(Self { state })
    }

    fn spawn(&self, command: &mut Command) -> io::Result<(Child, Receiver<ExitStatus>)> {
        let mut children = self
            .state
            .children
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let child = command.spawn()?;
        let pid = i32::try_from(child.id()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "child process id does not fit in pid_t",
            )
        })?;
        let (sender, receiver) = mpsc::channel();
        children.insert(pid, sender);
        drop(children);
        self.state.child_added.notify_all();
        Ok((child, receiver))
    }
}

fn reap_children(state: &ReaperState) {
    loop {
        let mut raw_status: libc::c_int = 0;
        // SAFETY: `waitpid` with `-1` waits for any child of this process and
        // writes the raw status into the valid stack slot `raw_status`.
        let pid = unsafe { libc::waitpid(-1, &raw mut raw_status, 0) };
        if pid > 0 {
            let status = ExitStatus::from_raw(raw_status);
            let sender = state
                .children
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&pid);
            if let Some(sender) = sender {
                let _ = sender.send(status);
            }
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.raw_os_error() == Some(libc::ECHILD) {
            let mut children = state
                .children
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while children.is_empty() {
                children = state
                    .child_added
                    .wait(children)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            continue;
        }
        log(format_args!("failed to reap child process: {error}"));
        return;
    }
}

fn spawn_connection(
    stream: UnixStream,
    reaper: Arc<ProcessReaper>,
    probe_timeout: Option<Duration>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("moat-connection".to_owned())
        .spawn(move || handle_connection(stream, &reaper, probe_timeout))
        .map(|_handle| ())
}

fn handle_connection(
    mut stream: UnixStream,
    reaper: &ProcessReaper,
    probe_timeout: Option<Duration>,
) {
    if let Err(error) = stream.set_read_timeout(Some(HANDSHAKE_READ_TIMEOUT)) {
        log(format_args!(
            "failed to configure connection read timeout: {error}"
        ));
        return;
    }
    let write_stream = match stream.try_clone() {
        Ok(write_stream) => write_stream,
        Err(error) => {
            log(format_args!("failed to prepare connection: {error}"));
            return;
        }
    };
    let writer = Arc::new(FrameWriter::new(write_stream));
    if !perform_handshake(&mut stream, &writer) {
        return;
    }

    let frame = match protocol::read_frame(&mut stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => return,
        Err(error) => {
            if is_read_timeout(&error) {
                log(format_args!(
                    "rejected request: read timed out waiting for command frame"
                ));
            } else {
                log(format_args!("rejected request: {error}"));
            }
            return;
        }
    };
    if frame.kind != protocol::KIND_COMMAND {
        log(format_args!(
            "rejected request: malformed frame: expected command frame, received kind 0x{:02x}",
            frame.kind
        ));
        return;
    }
    let command = match CommandFrame::decode(&frame.payload) {
        Ok(command) => command,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return;
        }
    };
    if let Err(error) = stream.set_read_timeout(None) {
        log(format_args!(
            "failed to clear connection read timeout: {error}"
        ));
        return;
    }
    execute_forwarded_command(stream, &writer, &command, reaper, probe_timeout);
}

fn is_read_timeout(error: &ProtocolError) -> bool {
    matches!(
        error,
        ProtocolError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
    )
}

fn perform_handshake(stream: &mut UnixStream, writer: &FrameWriter<UnixStream>) -> bool {
    let frame = match protocol::read_frame(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => return false,
        Err(error) => {
            if is_read_timeout(&error) {
                log(format_args!(
                    "rejected request: read timed out waiting for client handshake"
                ));
            } else {
                log(format_args!("rejected request: {error}"));
            }
            return false;
        }
    };
    if frame.kind != protocol::KIND_CLIENT_HELLO {
        log(format_args!(
            "rejected request: malformed frame: expected client magic/version frame, received kind 0x{:02x}",
            frame.kind
        ));
        return false;
    }
    let client_version = match protocol::decode_client_hello(&frame.payload) {
        Ok(version) => version,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
            return false;
        }
    };
    if client_version != protocol::PROTOCOL_VERSION {
        let _ = writer.send(
            protocol::KIND_SERVER_HELLO,
            &protocol::encode_server_hello(protocol::PROTOCOL_VERSION),
        );
        log(format_args!(
            "rejected request: client protocol version {client_version} does not match server version {}",
            protocol::PROTOCOL_VERSION
        ));
        return false;
    }
    if let Err(error) = writer.send(
        protocol::KIND_SERVER_HELLO,
        &protocol::encode_server_hello(protocol::PROTOCOL_VERSION),
    ) {
        log(format_args!("failed to send server hello: {error}"));
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeAction {
    Wait,
    SendProbe,
    Vanish,
}

struct ConnectionState {
    activity: Mutex<ActivityState>,
    disconnected: AtomicBool,
}

struct ActivityState {
    last_activity: Instant,
    probe_outstanding: bool,
}

impl ConnectionState {
    fn new() -> Self {
        Self {
            activity: Mutex::new(ActivityState {
                last_activity: Instant::now(),
                probe_outstanding: false,
            }),
            disconnected: AtomicBool::new(false),
        }
    }

    fn record_frame(&self) {
        let mut state = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        state.last_activity = Instant::now();
        state.probe_outstanding = false;
    }

    fn mark_disconnected(&self) {
        self.disconnected.store(true, Ordering::Release);
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    fn probe_action(&self, timeout: Duration, now: Instant) -> ProbeAction {
        let mut state = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if now.saturating_duration_since(state.last_activity) < timeout {
            return ProbeAction::Wait;
        }
        if state.probe_outstanding {
            return ProbeAction::Vanish;
        }
        state.probe_outstanding = true;
        state.last_activity = now;
        ProbeAction::SendProbe
    }
}

enum SessionEnd {
    Exited(Result<ExitStatus, mpsc::RecvError>),
    ClientDisconnected,
    LivenessTimeout,
}

fn wait_for_session_end(
    status_receiver: &Receiver<ExitStatus>,
    writer: &FrameWriter<UnixStream>,
    connection: &ConnectionState,
    probe_timeout: Option<Duration>,
) -> SessionEnd {
    loop {
        if connection.is_disconnected() {
            return SessionEnd::ClientDisconnected;
        }
        if let Some(timeout) = probe_timeout {
            match connection.probe_action(timeout, Instant::now()) {
                ProbeAction::Wait => {}
                ProbeAction::SendProbe => {
                    if let Err(error) = writer.send(protocol::KIND_PROBE, &[]) {
                        log(format_args!("failed to send liveness probe: {error}"));
                        return SessionEnd::LivenessTimeout;
                    }
                }
                ProbeAction::Vanish => return SessionEnd::LivenessTimeout,
            }
        }
        match status_receiver.try_recv() {
            Ok(status) => return SessionEnd::Exited(Ok(status)),
            Err(mpsc::TryRecvError::Disconnected) => {
                return SessionEnd::Exited(status_receiver.recv());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        match status_receiver.recv_timeout(SESSION_POLL_INTERVAL) {
            Ok(status) => return SessionEnd::Exited(Ok(status)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return SessionEnd::Exited(status_receiver.recv());
            }
        }
    }
}

fn send_tracked(
    writer: &FrameWriter<UnixStream>,
    connection: &ConnectionState,
    kind: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    let result = writer.send(kind, payload);
    if result.is_ok() {
        connection.record_frame();
    }
    result
}

struct SessionResources {
    child_pid: u32,
    stop: Arc<AtomicBool>,
    output_credits: Arc<CreditWindow>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    input: InputForwarding,
}

impl SessionResources {
    fn close_output(mut self) {
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        self.output_credits.close();
        self.input.close();
    }

    fn abandon(self, shutdown_stream: &UnixStream) {
        self.stop.store(true, Ordering::Release);
        terminate_process_group(self.child_pid);
        let _ = shutdown_stream.shutdown(Shutdown::Both);
        self.close_output();
    }
}

fn report_child_status(
    writer: &FrameWriter<UnixStream>,
    status: Result<ExitStatus, mpsc::RecvError>,
) {
    match status {
        Ok(status) => {
            log(format_args!("child exited: {status}"));
            let exit_frame = exit_status_frame(status);
            if let Err(error) = writer.send(protocol::KIND_EXIT_STATUS, &exit_frame.encode()) {
                log(format_args!("failed to send exit status: {error}"));
            }
        }
        Err(error) => {
            log(format_args!("failed to wait for child: {error}"));
            send_forward_error(writer, ForwardErrorKind::Runtime, error.to_string());
        }
    }
}

fn build_child_command(command: &CommandFrame, cwd: &Path) -> Command {
    let mut child_command = Command::new(OsStr::from_bytes(&command.argv[0]));
    for argument in &command.argv[1..] {
        child_command.arg(OsStr::from_bytes(argument));
    }
    child_command.current_dir(cwd);
    for entry in &command.env {
        child_command.env(
            OsStr::from_bytes(&entry.key),
            OsStr::from_bytes(&entry.value),
        );
    }
    child_command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    child_command
}

fn execute_forwarded_command(
    stream: UnixStream,
    writer: &Arc<FrameWriter<UnixStream>>,
    command: &CommandFrame,
    reaper: &ProcessReaper,
    probe_timeout: Option<Duration>,
) {
    let shutdown_stream = match stream.try_clone() {
        Ok(shutdown_stream) => shutdown_stream,
        Err(error) => {
            log(format_args!(
                "failed to prepare connection shutdown: {error}"
            ));
            return;
        }
    };
    log_command(&command.argv);
    let cwd = Path::new(OsStr::from_bytes(&command.cwd));
    if let Err(error) = check_cwd(cwd) {
        log(format_args!(
            "failed to change directory to '{}': {error}",
            cwd.display()
        ));
        send_forward_error(writer, ForwardErrorKind::Chdir, error.to_string());
        return;
    }

    let mut child_command = build_child_command(command, cwd);
    let (mut child, status_receiver) = match reaper.spawn(&mut child_command) {
        Ok(spawned) => spawned,
        Err(error) => {
            let kind = if error.kind() == io::ErrorKind::NotFound {
                ForwardErrorKind::SpawnNotFound
            } else {
                ForwardErrorKind::SpawnOther
            };
            log(format_args!("failed to spawn command: {error}"));
            send_forward_error(writer, kind, error.to_string());
            return;
        }
    };
    let child_pid = child.id();

    let stop = Arc::new(AtomicBool::new(false));
    let connection = Arc::new(ConnectionState::new());
    let output_credits = Arc::new(CreditWindow::new(protocol::INITIAL_CREDIT_BYTES));
    let input_allowance = Arc::new(CreditAllowance::new(protocol::INITIAL_CREDIT_BYTES));
    let stdout_thread = child.stdout.take().and_then(|stdout| {
        spawn_pipe_forwarder(
            stdout,
            protocol::KIND_STDOUT_DATA,
            Arc::clone(writer),
            Arc::clone(&connection),
            Arc::clone(&output_credits),
            Arc::clone(&stop),
        )
    });
    let stderr_thread = child.stderr.take().and_then(|stderr| {
        spawn_pipe_forwarder(
            stderr,
            protocol::KIND_STDERR_DATA,
            Arc::clone(writer),
            Arc::clone(&connection),
            Arc::clone(&output_credits),
            Arc::clone(&stop),
        )
    });
    let input = spawn_input_forwarding(
        stream,
        child.stdin.take(),
        writer,
        Arc::clone(&connection),
        Arc::clone(&stop),
        input_allowance,
        Arc::clone(&output_credits),
    );
    drop(child);
    let resources = SessionResources {
        child_pid,
        stop,
        output_credits,
        stdout_thread,
        stderr_thread,
        input,
    };

    let outcome = wait_for_session_end(&status_receiver, writer, &connection, probe_timeout);
    match outcome {
        SessionEnd::Exited(status) => {
            terminate_process_group(resources.child_pid);
            resources.stop.store(true, Ordering::Release);
            resources.close_output();
            report_child_status(writer, status);
        }
        SessionEnd::ClientDisconnected => {
            log(format_args!(
                "client disconnected: terminating process group {child_pid}"
            ));
            resources.abandon(&shutdown_stream);
            let _ = status_receiver.recv();
        }
        SessionEnd::LivenessTimeout => {
            log(format_args!(
                "liveness timeout: client did not answer probe; terminating process group {child_pid}"
            ));
            resources.abandon(&shutdown_stream);
            let _ = status_receiver.recv();
        }
    }
}

fn wait_for_process_group_exit(pgid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !process_group_exists(pgid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(GROUP_POLL_INTERVAL);
    }
}

fn process_group_exists(pgid: u32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    if pgid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only probes whether the process group exists, and the
    // negated positive `pgid` targets exactly that child process group.
    let result = unsafe { libc::kill(-pgid, 0) };
    if result == 0 {
        return true;
    }
    let error = io::Error::last_os_error();
    error.raw_os_error() != Some(libc::ESRCH)
}

fn signal_process_group(pgid: u32, signal: i32) -> io::Result<()> {
    let Ok(pgid) = i32::try_from(pgid) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    if pgid <= 1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: the negated positive `pgid` targets only the child process group.
    let result = unsafe { libc::kill(-pgid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn terminate_process_group(pgid: u32) {
    match signal_process_group(pgid, libc::SIGTERM) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return,
        Err(error) => {
            log(format_args!(
                "failed to signal process group {pgid}: {error}"
            ));
        }
    }
    if wait_for_process_group_exit(pgid, GROUP_TERM_GRACE) {
        return;
    }
    log(format_args!(
        "process group {pgid} did not exit after SIGTERM; sending SIGKILL"
    ));
    match signal_process_group(pgid, libc::SIGKILL) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return,
        Err(error) => {
            log(format_args!("failed to kill process group {pgid}: {error}"));
            return;
        }
    }
    if !wait_for_process_group_exit(pgid, GROUP_KILL_WAIT) {
        log(format_args!(
            "process group {pgid} did not exit after SIGKILL"
        ));
    }
}

fn check_cwd(path: &Path) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `c_path` is a valid NUL-terminated path and `access` only reads it.
    let accessible = unsafe { libc::access(c_path.as_ptr(), libc::X_OK) };
    if accessible == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn send_forward_error(writer: &FrameWriter<UnixStream>, kind: ForwardErrorKind, message: String) {
    let frame = ErrorFrame { kind, message };
    if let Err(error) = writer.send(protocol::KIND_ERROR, &frame.encode()) {
        log(format_args!("failed to send error frame: {error}"));
    }
}

fn exit_status_frame(status: ExitStatus) -> ExitStatusFrame {
    if let Some(code) = status.code() {
        ExitStatusFrame::Code(u32::try_from(code).unwrap_or_default())
    } else if let Some(signal) = status.signal() {
        ExitStatusFrame::Signal(u32::try_from(signal).unwrap_or_default())
    } else {
        ExitStatusFrame::Code(1)
    }
}

fn spawn_pipe_forwarder<R: AsRawFd + Read + Send + 'static>(
    mut pipe: R,
    kind: u8,
    writer: Arc<FrameWriter<UnixStream>>,
    connection: Arc<ConnectionState>,
    credits: Arc<CreditWindow>,
    stop: Arc<AtomicBool>,
) -> Option<JoinHandle<()>> {
    let result = thread::Builder::new()
        .name(format!("moat-output-{kind:02x}"))
        .spawn(move || {
            let mut buffer = vec![0_u8; protocol::MAX_FRAME_PAYLOAD_BYTES];
            let mut connected = true;
            let mut stop_deadline: Option<Instant> = None;
            loop {
                let stop_requested = stop.load(Ordering::Acquire);
                if stop_requested && stop_deadline.is_none() {
                    stop_deadline = Some(Instant::now() + POST_STOP_DRAIN_TIMEOUT);
                }
                if stop_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return;
                }
                let timeout = if stop_requested {
                    0
                } else {
                    OUTPUT_POLL_TIMEOUT
                };
                let bytes_read = match wait_for_pipe_readable(&pipe, timeout) {
                    Ok(true) => match pipe.read(&mut buffer) {
                        Ok(0) => return,
                        Ok(bytes_read) => bytes_read,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    },
                    Ok(false) => {
                        if stop_requested {
                            return;
                        }
                        continue;
                    }
                    Err(_) => return,
                };
                if !connected {
                    continue;
                }
                let forwarding_started = Instant::now();
                let mut remaining = &buffer[..bytes_read];
                while !remaining.is_empty() {
                    let Some(credit) = credits.acquire(remaining.len()) else {
                        connected = false;
                        break;
                    };
                    let (chunk, rest) = remaining.split_at(credit);
                    if send_tracked(&writer, &connection, kind, chunk).is_err() {
                        credits.close();
                        connected = false;
                        break;
                    }
                    remaining = rest;
                }
                if let Some(deadline) = stop_deadline.as_mut() {
                    *deadline += forwarding_started.elapsed();
                }
            }
        });
    match result {
        Ok(handle) => Some(handle),
        Err(error) => {
            log(format_args!("failed to start output forwarding: {error}"));
            None
        }
    }
}

enum StdinChunk {
    Data(Vec<u8>),
    Eof,
}

struct StdinQueue {
    state: Mutex<StdinState>,
    changed: Condvar,
}

struct StdinState {
    pending: Vec<u8>,
    eof: bool,
    closed: bool,
}

impl StdinQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(StdinState {
                pending: Vec::new(),
                eof: false,
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn push(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed || state.eof {
            return;
        }
        state.pending.extend_from_slice(bytes);
        self.changed.notify_one();
    }

    fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.closed {
            state.eof = true;
            self.changed.notify_all();
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        state.pending.clear();
        self.changed.notify_all();
    }

    fn pop(&self) -> Option<StdinChunk> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.closed {
                return None;
            }
            if !state.pending.is_empty() {
                return Some(StdinChunk::Data(std::mem::take(&mut state.pending)));
            }
            if state.eof {
                return Some(StdinChunk::Eof);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct InputForwarding {
    queue: Arc<StdinQueue>,
    writer: Option<JoinHandle<()>>,
}

impl InputForwarding {
    fn close(self) {
        self.queue.close();
        if let Some(handle) = self.writer {
            let _ = handle.join();
        }
    }
}

fn spawn_input_forwarding(
    stream: UnixStream,
    stdin: Option<ChildStdin>,
    writer: &Arc<FrameWriter<UnixStream>>,
    connection: Arc<ConnectionState>,
    stop: Arc<AtomicBool>,
    input_allowance: Arc<CreditAllowance>,
    output_credits: Arc<CreditWindow>,
) -> InputForwarding {
    let queue = Arc::new(StdinQueue::new());

    let writer_handle = {
        let queue = Arc::clone(&queue);
        let writer = Arc::clone(writer);
        let connection = Arc::clone(&connection);
        let stop = Arc::clone(&stop);
        let input_allowance = Arc::clone(&input_allowance);
        thread::Builder::new()
            .name("moat-command-stdin-writer".to_owned())
            .spawn(move || {
                run_stdin_writer(stdin, &queue, &input_allowance, &writer, &connection, &stop);
            })
            .map_err(|error| {
                log(format_args!("failed to start stdin writer: {error}"));
            })
            .ok()
    };

    let reader_result = {
        let queue = Arc::clone(&queue);
        thread::Builder::new()
            .name("moat-command-stdin".to_owned())
            .spawn(move || {
                let mut stream = stream;
                run_input_reader(
                    &mut stream,
                    &queue,
                    &input_allowance,
                    &output_credits,
                    &connection,
                    &stop,
                );
            })
    };
    if let Err(error) = reader_result {
        log(format_args!("failed to start stdin reader: {error}"));
    }

    InputForwarding {
        queue,
        writer: writer_handle,
    }
}

fn run_stdin_writer(
    mut child_stdin: Option<ChildStdin>,
    queue: &StdinQueue,
    allowance: &CreditAllowance,
    writer: &FrameWriter<UnixStream>,
    connection: &ConnectionState,
    stop: &AtomicBool,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match queue.pop() {
            None => return,
            Some(StdinChunk::Eof) => {
                drop(child_stdin);
                return;
            }
            Some(StdinChunk::Data(bytes)) => {
                let length = bytes.len();
                if let Some(pipe) = child_stdin.as_mut()
                    && pipe.write_all(&bytes).and_then(|()| pipe.flush()).is_err()
                {
                    child_stdin = None;
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(grant) = allowance.consume(length) {
                    let _ = send_tracked(
                        writer,
                        connection,
                        protocol::KIND_CREDIT,
                        &protocol::encode_credit(grant),
                    );
                }
            }
        }
    }
}

fn wait_for_pipe_readable<R: AsRawFd>(pipe: &R, timeout: libc::c_int) -> io::Result<bool> {
    let mut poll_fd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `poll` reads and writes the single valid `pollfd` entry
        // `poll_fd` for the duration of the call.
        let result = unsafe { libc::poll(&raw mut poll_fd, 1, timeout) };
        if result >= 0 {
            return Ok(result > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn run_input_reader(
    stream: &mut UnixStream,
    queue: &StdinQueue,
    input_allowance: &CreditAllowance,
    output_credits: &CreditWindow,
    connection: &ConnectionState,
    stop: &AtomicBool,
) {
    let mut stdin_eof = false;
    loop {
        let frame = match protocol::read_frame(stream) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if !stop.load(Ordering::Acquire) {
                    connection.mark_disconnected();
                }
                return;
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    log(format_args!("rejected frame during command: {error}"));
                    connection.mark_disconnected();
                }
                return;
            }
        };
        if !stop.load(Ordering::Acquire) {
            connection.record_frame();
        }
        if stop.load(Ordering::Acquire) {
            if frame.kind == protocol::KIND_CREDIT
                && let Ok(credit) = protocol::decode_credit(&frame.payload)
            {
                output_credits.grant(credit);
            }
            continue;
        }
        match frame.kind {
            protocol::KIND_STDIN_DATA => {
                if stdin_eof {
                    continue;
                }
                if let Err(error) = input_allowance.receive(frame.payload.len()) {
                    log(format_args!("rejected frame during command: {error}"));
                    return;
                }
                queue.push(&frame.payload);
            }
            protocol::KIND_STDIN_EOF => {
                if frame.payload.is_empty() {
                    stdin_eof = true;
                    queue.finish();
                } else {
                    log(format_args!(
                        "rejected frame during command: malformed frame: stdin EOF payload is not empty"
                    ));
                    return;
                }
            }
            protocol::KIND_SIGNAL => {
                if let Err(error) = protocol::decode_signal(&frame.payload) {
                    log(format_args!("rejected frame during command: {error}"));
                    return;
                }
            }
            protocol::KIND_PONG => {}
            protocol::KIND_CREDIT => match protocol::decode_credit(&frame.payload) {
                Ok(credit) => output_credits.grant(credit),
                Err(error) => {
                    log(format_args!("rejected frame during command: {error}"));
                    return;
                }
            },
            kind => {
                log(format_args!(
                    "rejected frame during command: malformed frame: unexpected frame kind 0x{kind:02x}"
                ));
                return;
            }
        }
    }
}

fn log_command(argv: &[Vec<u8>]) {
    let mut line = String::new();
    for (index, argument) in argv.iter().enumerate() {
        if index > 0 {
            line.push(' ');
        }
        line.push_str(&String::from_utf8_lossy(argument));
    }
    log(format_args!("command: {line}"));
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log(arguments: fmt::Arguments<'_>) {
    let line = format!("{arguments}\n");
    let _guard = LOG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(line.as_bytes());
}
