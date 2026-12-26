//! `moat-server` owns the socket under `.nix-moat/` in the project root and runs forwarded commands.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const GROUP_TERM_GRACE: Duration = Duration::from_secs(2);
const GROUP_KILL_WAIT: Duration = Duration::from_secs(5);
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const FORWARDED_SIGNAL_GRACE: Duration = Duration::from_millis(500);
const OUTPUT_POLL_TIMEOUT: libc::c_int = 25;
const STDIN_WRITE_POLL_TIMEOUT: libc::c_int = 25;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const PROBE_TIMEOUT_ENV: &str = "NIX_MOAT_PROBE_TIMEOUT";
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

use nix_moat::forwarding::{self, ByteQueue, ByteQueueItem};
use nix_moat::protocol::{
    self, CommandFrame, CreditAllowance, CreditWindow, ErrorFrame, ExitStatusFrame,
    ForwardErrorKind, FrameWriter, ProtocolError,
};
use nix_moat::{
    MOAT_DIR, SOCKET_PATH, ensure_gitignore, ensure_moat_dir, quote,
    startup_handshake::notify_server_ready,
};

static SHUTDOWN_SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static RECEIVED_SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);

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
    let mut signals = ShutdownSignals::install()?;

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
    listener.set_nonblocking(true)?;
    fs::set_permissions(socket_path, Permissions::from_mode(0o600))?;
    notify_server_ready();
    let registry = Arc::new(CommandRegistry::new());
    let signal = serve(&listener, &reaper, &registry, &mut signals, probe_timeout)?;
    log(format_args!("shutting down on signal {signal}"));
    drop(listener);
    remove_command_socket(socket_path);
    shutdown_commands(&registry, signal);
    log(format_args!("shutdown complete"));
    Ok(())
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

extern "C" fn handle_shutdown_signal(signal: libc::c_int) {
    let _ =
        RECEIVED_SHUTDOWN_SIGNAL.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    let fd = SHUTDOWN_SIGNAL_WAKE_FD.load(Ordering::SeqCst);
    forwarding::notify_signal_pipe(fd, 1);
}

struct ShutdownSignals {
    read_end: UnixStream,
    _write_end: UnixStream,
}

impl ShutdownSignals {
    fn install() -> io::Result<Self> {
        let (read_end, write_end) = forwarding::signal_pipe_pair()?;
        SHUTDOWN_SIGNAL_WAKE_FD.store(write_end.as_raw_fd(), Ordering::SeqCst);
        forwarding::install_signal_actions(
            &[libc::SIGINT, libc::SIGTERM],
            handle_shutdown_signal,
            0,
        )?;
        Ok(Self {
            read_end,
            _write_end: write_end,
        })
    }

    fn poll_fd(&self) -> libc::c_int {
        self.read_end.as_raw_fd()
    }

    fn drain(&mut self) {
        let mut buffer = [0_u8; 64];
        loop {
            match self.read_end.read(&mut buffer) {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }
}

fn received_shutdown_signal() -> Option<i32> {
    let signal = RECEIVED_SHUTDOWN_SIGNAL.load(Ordering::SeqCst);
    (signal != 0).then_some(signal)
}

fn serve(
    listener: &UnixListener,
    reaper: &Arc<ProcessReaper>,
    registry: &Arc<CommandRegistry>,
    signals: &mut ShutdownSignals,
    probe_timeout: Option<Duration>,
) -> io::Result<i32> {
    let listener_fd = listener.as_raw_fd();
    let signal_fd = signals.poll_fd();
    loop {
        if let Some(signal) = received_shutdown_signal() {
            return Ok(signal);
        }
        let mut poll_fds = [
            libc::pollfd {
                fd: listener_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signal_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        forwarding::poll_fds(&mut poll_fds, -1)?;
        if poll_fds[1].revents != 0 {
            signals.drain();
            if let Some(signal) = received_shutdown_signal() {
                return Ok(signal);
            }
        }
        if poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            loop {
                if let Some(signal) = received_shutdown_signal() {
                    return Ok(signal);
                }
                match listener.accept() {
                    Ok((stream, _address)) => {
                        if let Err(error) = spawn_connection(
                            stream,
                            Arc::clone(reaper),
                            Arc::clone(registry),
                            probe_timeout,
                        ) {
                            log(format_args!("failed to start connection handler: {error}"));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
}

fn remove_command_socket(socket_path: &Path) {
    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => log(format_args!(
            "failed to remove command socket '{}': {error}",
            socket_path.display()
        )),
    }
}

fn shutdown_commands(registry: &Arc<CommandRegistry>, signal: i32) {
    let commands = registry.begin_shutdown(signal);
    for command in &commands {
        if let Err(error) = signal_process_group(command.pgid, signal)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            log(format_args!(
                "failed to forward signal {signal} to process group {}: {error}",
                command.pgid
            ));
        }
    }
    let mut cleanup_handles = Vec::new();
    for command in &commands {
        let worker_command = Arc::clone(command);
        match thread::Builder::new()
            .name("moat-shutdown".to_owned())
            .spawn(move || worker_command.cleanup_after_shutdown(signal))
        {
            Ok(handle) => cleanup_handles.push(handle),
            Err(error) => {
                log(format_args!("failed to start shutdown cleanup: {error}"));
                command.cleanup_after_shutdown(signal);
            }
        }
    }
    registry.wait_until_empty();
    for handle in cleanup_handles {
        let _ = handle.join();
    }
    cleanup_escaped_descendants();
}

struct CommandRegistry {
    state: Mutex<RegistryState>,
    empty: Condvar,
}

struct RegistryState {
    next_id: u64,
    commands: HashMap<u64, Arc<ActiveCommand>>,
    shutting_down: Option<i32>,
}

struct ActiveCommand {
    id: u64,
    pgid: u32,
    cleanup: Mutex<()>,
}

struct SpawnedCommand {
    child: Child,
    status_receiver: Receiver<ExitStatus>,
    active: Arc<ActiveCommand>,
}

impl CommandRegistry {
    fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                next_id: 0,
                commands: HashMap::new(),
                shutting_down: None,
            }),
            empty: Condvar::new(),
        }
    }

    fn spawn(
        &self,
        reaper: &ProcessReaper,
        command: &mut Command,
    ) -> io::Result<Option<SpawnedCommand>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shutting_down.is_some() {
            return Ok(None);
        }
        let (child, status_receiver) = reaper.spawn(command)?;
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let active = Arc::new(ActiveCommand {
            id,
            pgid: child.id(),
            cleanup: Mutex::new(()),
        });
        state.commands.insert(id, Arc::clone(&active));
        Ok(Some(SpawnedCommand {
            child,
            status_receiver,
            active,
        }))
    }

    fn finish(&self, command: &ActiveCommand) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.commands.remove(&command.id);
        if state.commands.is_empty() {
            self.empty.notify_all();
        }
    }

    fn begin_shutdown(&self, signal: i32) -> Vec<Arc<ActiveCommand>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.shutting_down.get_or_insert(signal);
        state.commands.values().map(Arc::clone).collect()
    }

    fn wait_until_empty(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.commands.is_empty() {
            state = self
                .empty
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl ActiveCommand {
    fn terminate(&self) {
        let _guard = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
        terminate_process_group(self.pgid);
    }

    fn cleanup_after_shutdown(&self, signal: i32) {
        let _guard = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
        if signal == libc::SIGTERM {
            escalate_process_group(self.pgid);
            return;
        }
        if wait_for_process_group_exit(self.pgid, FORWARDED_SIGNAL_GRACE) {
            return;
        }
        terminate_process_group(self.pgid);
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
    registry: Arc<CommandRegistry>,
    probe_timeout: Option<Duration>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("moat-connection".to_owned())
        .spawn(move || handle_connection(stream, &reaper, &registry, probe_timeout))
        .map(|_handle| ())
}

struct DeadlineReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl<'a> DeadlineReader<'a> {
    fn new(stream: &'a mut UnixStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(remaining) = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "initial handshake and command read deadline elapsed",
            ));
        };
        self.stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        match self.stream.read(buffer) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "initial handshake and command read deadline elapsed",
                ))
            }
            other => other,
        }
    }
}

fn handle_connection(
    mut stream: UnixStream,
    reaper: &ProcessReaper,
    registry: &CommandRegistry,
    probe_timeout: Option<Duration>,
) {
    let request_deadline = Instant::now() + HANDSHAKE_READ_TIMEOUT;
    let write_stream = match stream.try_clone() {
        Ok(write_stream) => write_stream,
        Err(error) => {
            log(format_args!("failed to prepare connection: {error}"));
            return;
        }
    };
    let writer = Arc::new(FrameWriter::new(write_stream));
    if !perform_handshake(&mut stream, &writer, request_deadline) {
        return;
    }

    let read_result = {
        let mut request_reader = DeadlineReader::new(&mut stream, request_deadline);
        protocol::read_frame(&mut request_reader)
    };
    let frame = match read_result {
        Ok(Some(frame)) => frame,
        Ok(None) => return,
        Err(error) => {
            if is_read_timeout(&error) {
                log(format_args!(
                    "rejected connection: read timed out waiting for command frame"
                ));
            } else {
                log(format_args!("rejected connection: {error}"));
            }
            return;
        }
    };
    if frame.kind != protocol::KIND_COMMAND {
        log(format_args!(
            "rejected connection: malformed frame: expected command frame, received kind 0x{:02x}",
            frame.kind
        ));
        return;
    }
    let command = match CommandFrame::decode(&frame.payload) {
        Ok(command) => command,
        Err(error) => {
            log(format_args!("rejected connection: {error}"));
            return;
        }
    };
    if let Err(error) = stream.set_read_timeout(None) {
        log(format_args!(
            "failed to clear connection read timeout: {error}"
        ));
        return;
    }
    execute_forwarded_command(stream, &writer, &command, reaper, registry, probe_timeout);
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

fn perform_handshake(
    stream: &mut UnixStream,
    writer: &FrameWriter<UnixStream>,
    deadline: Instant,
) -> bool {
    let read_result = {
        let mut reader = DeadlineReader::new(stream, deadline);
        protocol::read_frame(&mut reader)
    };
    let frame = match read_result {
        Ok(Some(frame)) => frame,
        Ok(None) => return false,
        Err(error) => {
            if is_read_timeout(&error) {
                log(format_args!(
                    "rejected connection: read timed out waiting for client handshake"
                ));
            } else {
                log(format_args!("rejected connection: {error}"));
            }
            return false;
        }
    };
    if frame.kind != protocol::KIND_CLIENT_HELLO {
        log(format_args!(
            "rejected connection: malformed frame: expected client magic/version frame, received kind 0x{:02x}",
            frame.kind
        ));
        return false;
    }
    let client_version = match protocol::decode_client_hello(&frame.payload) {
        Ok(version) => version,
        Err(error) => {
            log(format_args!("rejected connection: {error}"));
            return false;
        }
    };
    if client_version != protocol::PROTOCOL_VERSION {
        let _ = writer.send(
            protocol::KIND_SERVER_HELLO,
            &protocol::encode_server_hello(protocol::PROTOCOL_VERSION),
        );
        log(format_args!(
            "rejected connection: client protocol version {client_version} does not match server version {}",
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

enum CommandOutcome {
    Exited(ExitStatus),
    Disconnected,
    LivenessTimeout,
    ReaperStopped,
}

fn wait_for_session_end(
    status_receiver: &Receiver<ExitStatus>,
    writer: &FrameWriter<UnixStream>,
    connection: &ConnectionState,
    probe_timeout: Option<Duration>,
) -> CommandOutcome {
    loop {
        if connection.is_disconnected() {
            return CommandOutcome::Disconnected;
        }
        if let Some(timeout) = probe_timeout {
            match connection.probe_action(timeout, Instant::now()) {
                ProbeAction::Wait => {}
                ProbeAction::SendProbe => {
                    if let Err(error) = writer.send(protocol::KIND_PROBE, &[]) {
                        log(format_args!("failed to send liveness probe: {error}"));
                        return CommandOutcome::LivenessTimeout;
                    }
                }
                ProbeAction::Vanish => return CommandOutcome::LivenessTimeout,
            }
        }
        match status_receiver.recv_timeout(SESSION_POLL_INTERVAL) {
            Ok(status) => return CommandOutcome::Exited(status),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return CommandOutcome::ReaperStopped,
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

const JOB_CONTROL_SIGNALS: [libc::c_int; 4] =
    [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCONT];

fn reset_job_control_signals() -> io::Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid starting point whose fields
    // are filled in before `sigaction` is called.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_DFL;
    action.sa_flags = 0;
    // SAFETY: `action.sa_mask` is a valid `sigset_t` field and `sigemptyset`
    // only initializes that field.
    if unsafe { libc::sigemptyset(&raw mut action.sa_mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for signal in JOB_CONTROL_SIGNALS {
        // SAFETY: `action` is initialized and remains valid for the call;
        // passing a null old-action pointer is permitted.
        if unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    // SAFETY: an all-zero `sigset_t` is a valid starting point whose fields
    // are filled in before `sigprocmask` is called.
    let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `blocked` is a valid `sigset_t` and `sigemptyset` only
    // initializes it.
    if unsafe { libc::sigemptyset(&raw mut blocked) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for signal in JOB_CONTROL_SIGNALS {
        // SAFETY: `blocked` is a valid `sigset_t` and `signal` is a valid
        // signal number.
        if unsafe { libc::sigaddset(&raw mut blocked, signal) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: `blocked` is an initialized signal set and `sigprocmask` only
    // updates the calling thread's signal mask.
    if unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &raw const blocked, std::ptr::null_mut()) }
        != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
    // SAFETY: the pre-exec closure runs between fork and exec and only calls
    // async-signal-safe libc signal-state functions without allocating.
    unsafe {
        child_command.pre_exec(reset_job_control_signals);
    }
    child_command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    child_command
}

#[expect(
    clippy::too_many_lines,
    reason = "command execution validates cwd, spawns, forwards streams, probes liveness, cleans up, and reports outcome"
)]
fn execute_forwarded_command(
    stream: UnixStream,
    writer: &Arc<FrameWriter<UnixStream>>,
    command: &CommandFrame,
    reaper: &ProcessReaper,
    registry: &CommandRegistry,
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
    let SpawnedCommand {
        mut child,
        status_receiver,
        active,
    } = match registry.spawn(reaper, &mut child_command) {
        Ok(Some(spawned)) => spawned,
        Ok(None) => {
            log(format_args!("rejected connection: server is shutting down"));
            send_forward_error(
                writer,
                ForwardErrorKind::Runtime,
                "server is shutting down".to_owned(),
            );
            return;
        }
        Err(error) => {
            let (kind, message) = classify_spawn_failure(cwd, &error);
            if kind == ForwardErrorKind::Chdir {
                log(format_args!(
                    "failed to change directory to '{}': {message}",
                    cwd.display()
                ));
            } else {
                log(format_args!("failed to spawn command: {error}"));
            }
            send_forward_error(writer, kind, message);
            return;
        }
    };

    let child_pid = active.pgid;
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
    let mut input = spawn_input_forwarding(
        stream,
        child.stdin.take(),
        InputForwardingContext {
            writer: Arc::clone(writer),
            connection: Arc::clone(&connection),
            stop: Arc::clone(&stop),
            input_allowance,
            output_credits: Arc::clone(&output_credits),
            child_pid,
        },
    );
    drop(child);

    let outcome = wait_for_session_end(&status_receiver, writer, &connection, probe_timeout);
    active.terminate();
    stop.store(true, Ordering::Release);
    if !matches!(&outcome, CommandOutcome::Exited(_)) {
        output_credits.close();
    }
    if matches!(
        &outcome,
        CommandOutcome::Disconnected | CommandOutcome::LivenessTimeout
    ) {
        let _ = shutdown_stream.shutdown(Shutdown::Both);
    }
    if let Some(handle) = stdout_thread {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }
    output_credits.close();
    input.close_writer();
    if matches!(
        &outcome,
        CommandOutcome::Disconnected | CommandOutcome::LivenessTimeout
    ) {
        let _ = status_receiver.recv();
    }

    report_command_outcome(writer, child_pid, &outcome);
    input.close_reader(&shutdown_stream);
    registry.finish(&active);
}

fn classify_spawn_failure(cwd: &Path, spawn_error: &io::Error) -> (ForwardErrorKind, String) {
    if let Err(cwd_error) = check_cwd(cwd) {
        return (ForwardErrorKind::Chdir, cwd_error.to_string());
    }
    let kind = if spawn_error.kind() == io::ErrorKind::NotFound {
        ForwardErrorKind::SpawnNotFound
    } else {
        ForwardErrorKind::SpawnOther
    };
    (kind, spawn_error.to_string())
}

fn report_command_outcome(
    writer: &FrameWriter<UnixStream>,
    child_pid: u32,
    outcome: &CommandOutcome,
) {
    match outcome {
        CommandOutcome::Exited(status) => {
            log(format_args!("child exited: {status}"));
            let exit_frame = exit_status_frame(*status);
            if let Err(error) = writer.send(protocol::KIND_EXIT_STATUS, &exit_frame.encode()) {
                log(format_args!("failed to send exit status: {error}"));
            }
        }
        CommandOutcome::Disconnected => {
            log(format_args!(
                "client disconnected; terminated process group {child_pid}"
            ));
        }
        CommandOutcome::LivenessTimeout => {
            log(format_args!(
                "liveness timeout: client did not answer probe; terminated process group {child_pid}"
            ));
        }
        CommandOutcome::ReaperStopped => {
            log(format_args!(
                "failed to wait for child: process reaper stopped"
            ));
            send_forward_error(
                writer,
                ForwardErrorKind::Runtime,
                "process reaper stopped".to_owned(),
            );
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
    escalate_process_group(pgid);
}

fn escalate_process_group(pgid: u32) {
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

fn signal_process(pid: u32, signal: i32) -> io::Result<()> {
    let Ok(pid) = i32::try_from(pid) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    if pid <= 1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: `pid` is a positive process id discovered as a child of this
    // server process, and the signal is a valid signal number.
    let result = unsafe { libc::kill(pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn cleanup_escaped_descendants() {
    let server_pid = std::process::id();
    let mut term_signaled = HashSet::new();
    let term_deadline = Instant::now() + GROUP_TERM_GRACE;
    loop {
        let children = direct_child_processes(server_pid);
        if children.is_empty() {
            return;
        }
        for pid in &children {
            if term_signaled.insert(*pid)
                && let Err(error) = signal_process(*pid, libc::SIGTERM)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                log(format_args!(
                    "failed to signal escaped descendant process {pid}: {error}"
                ));
            }
        }
        if Instant::now() >= term_deadline {
            break;
        }
        thread::sleep(GROUP_POLL_INTERVAL);
    }
    log(format_args!(
        "escaped descendant processes did not exit after SIGTERM; sending SIGKILL"
    ));
    let kill_deadline = Instant::now() + GROUP_KILL_WAIT;
    loop {
        let children = direct_child_processes(server_pid);
        if children.is_empty() {
            return;
        }
        for pid in &children {
            if let Err(error) = signal_process(*pid, libc::SIGKILL)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                log(format_args!(
                    "failed to kill escaped descendant process {pid}: {error}"
                ));
            }
        }
        if Instant::now() >= kill_deadline {
            log(format_args!(
                "escaped descendant processes did not exit after SIGKILL"
            ));
            return;
        }
        thread::sleep(GROUP_POLL_INTERVAL);
    }
}

#[cfg(target_os = "linux")]
fn direct_child_processes(parent_pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return children;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(contents) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(after_name) = contents
            .rfind(')')
            .and_then(|index| contents.get(index + 1..))
        else {
            continue;
        };
        let mut fields = after_name.split_whitespace();
        if fields.next().is_none() {
            continue;
        }
        let Some(parent_process_id) = fields.next().and_then(|field| field.parse::<u32>().ok())
        else {
            continue;
        };
        if parent_process_id == parent_pid {
            children.push(pid);
        }
    }
    children.sort_unstable();
    children
}

#[cfg(not(target_os = "linux"))]
fn direct_child_processes(_parent_pid: u32) -> Vec<u32> {
    Vec::new()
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

struct InputForwarding {
    queue: Arc<ByteQueue>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
}

impl InputForwarding {
    fn close_writer(&mut self) {
        self.queue.abort();
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
    }

    fn close_reader(&mut self, shutdown: &UnixStream) {
        let _ = shutdown.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

struct InputForwardingContext {
    writer: Arc<FrameWriter<UnixStream>>,
    connection: Arc<ConnectionState>,
    stop: Arc<AtomicBool>,
    input_allowance: Arc<CreditAllowance>,
    output_credits: Arc<CreditWindow>,
    child_pid: u32,
}

fn spawn_input_forwarding(
    stream: UnixStream,
    stdin: Option<ChildStdin>,
    context: InputForwardingContext,
) -> InputForwarding {
    let InputForwardingContext {
        writer,
        connection,
        stop,
        input_allowance,
        output_credits,
        child_pid,
    } = context;
    let queue = Arc::new(ByteQueue::new());

    let writer_handle = {
        let queue = Arc::clone(&queue);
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

    let reader_connection = Arc::clone(&connection);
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
                    &reader_connection,
                    &stop,
                    child_pid,
                );
            })
    };
    let reader = match reader_result {
        Ok(handle) => Some(handle),
        Err(error) => {
            log(format_args!("failed to start stdin reader: {error}"));
            connection.mark_disconnected();
            None
        }
    };

    InputForwarding {
        queue,
        writer: writer_handle,
        reader,
    }
}

enum StdinWrite {
    Written,
    Closed,
    Stopped,
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl` with `F_GETFL` reads the open descriptor's status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is open and `flags` came from `F_GETFL`; `F_SETFL` updates
    // the descriptor status flags.
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn write_stdin_all(fd: RawFd, bytes: &[u8], stop: &AtomicBool) -> StdinWrite {
    let mut offset = 0_usize;
    while offset < bytes.len() {
        if stop.load(Ordering::Acquire) {
            return StdinWrite::Stopped;
        }
        let remaining = &bytes[offset..];
        // SAFETY: `fd` is the open child stdin pipe descriptor and `remaining`
        // is a valid byte slice for the length passed.
        let result = unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
        if result > 0 {
            let Ok(written) = usize::try_from(result) else {
                return StdinWrite::Closed;
            };
            offset += written;
            continue;
        }
        if result == 0 {
            return StdinWrite::Closed;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                if forwarding::poll_fd(fd, libc::POLLOUT, STDIN_WRITE_POLL_TIMEOUT).is_err() {
                    return StdinWrite::Closed;
                }
            }
            _ => return StdinWrite::Closed,
        }
    }
    StdinWrite::Written
}

fn run_stdin_writer(
    mut child_stdin: Option<ChildStdin>,
    queue: &ByteQueue,
    allowance: &CreditAllowance,
    writer: &FrameWriter<UnixStream>,
    connection: &ConnectionState,
    stop: &AtomicBool,
) {
    if let Some(pipe) = child_stdin.as_ref()
        && let Err(error) = set_nonblocking(pipe.as_raw_fd())
    {
        log(format_args!("failed to configure child stdin: {error}"));
        child_stdin = None;
    }
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match queue.take() {
            None => return,
            Some(ByteQueueItem::Eof) => {
                drop(child_stdin);
                return;
            }
            Some(ByteQueueItem::Data(bytes)) => {
                let length = bytes.len();
                let outcome = child_stdin.as_ref().map_or(StdinWrite::Closed, |pipe| {
                    write_stdin_all(pipe.as_raw_fd(), &bytes, stop)
                });
                match outcome {
                    StdinWrite::Written => {}
                    StdinWrite::Closed => child_stdin = None,
                    StdinWrite::Stopped => return,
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
    forwarding::poll_fd(pipe.as_raw_fd(), libc::POLLIN, timeout).map(|revents| revents != 0)
}

fn disconnect_connection(connection: &ConnectionState, output_credits: &CreditWindow) {
    connection.mark_disconnected();
    output_credits.close();
}

fn run_input_reader(
    stream: &mut UnixStream,
    queue: &ByteQueue,
    input_allowance: &CreditAllowance,
    output_credits: &CreditWindow,
    connection: &ConnectionState,
    stop: &AtomicBool,
    child_pid: u32,
) {
    let mut stdin_eof = false;
    loop {
        let frame = match protocol::read_frame(stream) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if peer_closed_socket(stream) {
                    disconnect_connection(connection, output_credits);
                } else if !stop.load(Ordering::Acquire) {
                    queue.finish();
                }
                return;
            }
            Err(protocol::ProtocolError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                disconnect_connection(connection, output_credits);
                return;
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    log(format_args!("rejected frame during command: {error}"));
                }
                disconnect_connection(connection, output_credits);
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
                    disconnect_connection(connection, output_credits);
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
                    disconnect_connection(connection, output_credits);
                    return;
                }
            }
            protocol::KIND_SIGNAL => {
                if !relay_signal_frame(&frame.payload, child_pid, output_credits, connection) {
                    return;
                }
            }
            protocol::KIND_PONG => {
                if !frame.payload.is_empty() {
                    log(format_args!(
                        "rejected frame during command: malformed frame: pong payload is not empty"
                    ));
                    disconnect_connection(connection, output_credits);
                    return;
                }
            }
            protocol::KIND_CREDIT => match protocol::decode_credit(&frame.payload) {
                Ok(credit) => output_credits.grant(credit),
                Err(error) => {
                    log(format_args!("rejected frame during command: {error}"));
                    disconnect_connection(connection, output_credits);
                    return;
                }
            },
            kind => {
                log(format_args!(
                    "rejected frame during command: malformed frame: unexpected frame kind 0x{kind:02x}"
                ));
                disconnect_connection(connection, output_credits);
                return;
            }
        }
    }
}

fn relay_signal_frame(
    payload: &[u8],
    child_pid: u32,
    output_credits: &CreditWindow,
    connection: &ConnectionState,
) -> bool {
    match protocol::decode_signal(payload) {
        Ok(signal) => {
            match signal_process_group(child_pid, signal) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => {
                    log(format_args!(
                        "failed to signal process group {child_pid} with {signal}: {error}"
                    ));
                }
            }
            true
        }
        Err(error) => {
            log(format_args!("rejected frame during command: {error}"));
            disconnect_connection(connection, output_credits);
            false
        }
    }
}

fn peer_closed_socket(stream: &UnixStream) -> bool {
    // EOF on a half-closed write side is a normal end of client frames while
    // the client is still reading output. A full close sets POLLHUP, which
    // means the connection has ended and its command must be cleaned up.
    match forwarding::poll_fd(stream.as_raw_fd(), libc::POLLIN, 0) {
        Ok(revents) => revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0,
        Err(_) => true,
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

#[cfg(test)]
mod tests {
    use std::io;

    use nix_moat::protocol::ForwardErrorKind;

    use super::classify_spawn_failure;

    #[test]
    fn spawn_failure_rechecks_cwd_before_classifying_executable_error() {
        let base =
            std::env::temp_dir().join(format!("nix-moat-classify-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).expect("test directory should be creatable");
        let file = base.join("not-a-directory");
        std::fs::write(&file, b"file").expect("test file should be writable");
        let missing = base.join("vanished-cwd");
        let enoent = io::Error::from_raw_os_error(libc::ENOENT);

        let (kind, message) = classify_spawn_failure(&missing, &enoent);
        assert_eq!(
            kind,
            ForwardErrorKind::Chdir,
            "input: missing cwd {} with ENOENT spawn error; expected: Chdir classification; actual kind: {kind:?}, message: {message:?}",
            missing.display()
        );
        assert!(
            message.contains("No such file or directory"),
            "input: missing cwd {}; expected: OS cause containing No such file or directory; actual message: {message:?}",
            missing.display()
        );

        let (kind, message) = classify_spawn_failure(&base, &enoent);
        assert_eq!(
            kind,
            ForwardErrorKind::SpawnNotFound,
            "input: existing cwd {} with executable ENOENT spawn error; expected: SpawnNotFound classification; actual kind: {kind:?}, message: {message:?}",
            base.display()
        );
        assert!(
            message.contains("No such file or directory"),
            "input: existing cwd with executable ENOENT; expected: OS cause; actual message: {message:?}"
        );

        let (kind, message) = classify_spawn_failure(&file, &enoent);
        assert_eq!(
            kind,
            ForwardErrorKind::Chdir,
            "input: non-directory cwd {} with ENOENT spawn error; expected: Chdir classification; actual kind: {kind:?}, message: {message:?}",
            file.display()
        );
        assert!(
            message.contains("Not a directory"),
            "input: non-directory cwd {}; expected: Not a directory cause; actual message: {message:?}",
            file.display()
        );

        let permission_denied = io::Error::from_raw_os_error(libc::EACCES);
        let (kind, message) = classify_spawn_failure(&base, &permission_denied);
        assert_eq!(
            kind,
            ForwardErrorKind::SpawnOther,
            "input: existing cwd {} with EACCES spawn error; expected: SpawnOther classification; actual kind: {kind:?}, message: {message:?}",
            base.display()
        );

        std::fs::remove_dir_all(&base).expect("test directory should be removable");
    }
}
