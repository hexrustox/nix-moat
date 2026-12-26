//! `moat-server` owns the socket under `.nix-moat/` in the project root and runs forwarded commands.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const GROUP_TERM_GRACE: Duration = Duration::from_secs(2);
const GROUP_KILL_WAIT: Duration = Duration::from_secs(5);
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const OUTPUT_POLL_TIMEOUT: libc::c_int = 25;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

use nix_moat::protocol::{
    self, CommandFrame, CreditAllowance, CreditWindow, ErrorFrame, ExitStatusFrame,
    ForwardErrorKind, FrameWriter,
};
use nix_moat::{
    MOAT_DIR, SOCKET_PATH, ensure_gitignore, ensure_moat_dir,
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
    serve(&listener, &reaper)
}

fn serve(listener: &UnixListener, reaper: &Arc<ProcessReaper>) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _address)) => {
                if let Err(error) = spawn_connection(stream, Arc::clone(reaper)) {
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

fn spawn_connection(stream: UnixStream, reaper: Arc<ProcessReaper>) -> io::Result<()> {
    thread::Builder::new()
        .name("moat-connection".to_owned())
        .spawn(move || handle_connection(stream, &reaper))
        .map(|_handle| ())
}

fn handle_connection(mut stream: UnixStream, reaper: &ProcessReaper) {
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
            log(format_args!("rejected request: {error}"));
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
    execute_forwarded_command(stream, &writer, &command, reaper);
}

fn perform_handshake(stream: &mut UnixStream, writer: &FrameWriter<UnixStream>) -> bool {
    let frame = match protocol::read_frame(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => return false,
        Err(error) => {
            log(format_args!("rejected request: {error}"));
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

fn execute_forwarded_command(
    stream: UnixStream,
    writer: &Arc<FrameWriter<UnixStream>>,
    command: &CommandFrame,
    reaper: &ProcessReaper,
) {
    log_command(&command.argv);
    let program = OsStr::from_bytes(&command.argv[0]);
    let cwd = Path::new(OsStr::from_bytes(&command.cwd));
    if let Err(error) = check_cwd(cwd) {
        log(format_args!(
            "failed to change directory to '{}': {error}",
            cwd.display()
        ));
        send_forward_error(writer, ForwardErrorKind::Chdir, error.to_string());
        return;
    }

    let mut child_command = Command::new(program);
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
    let disconnected = Arc::new(AtomicBool::new(false));
    let output_credits = Arc::new(CreditWindow::new(protocol::INITIAL_CREDIT_BYTES));
    let input_allowance = Arc::new(CreditAllowance::new(protocol::INITIAL_CREDIT_BYTES));
    let stdout_thread = child.stdout.take().and_then(|stdout| {
        spawn_pipe_forwarder(
            stdout,
            protocol::KIND_STDOUT_DATA,
            Arc::clone(writer),
            Arc::clone(&output_credits),
            Arc::clone(&stop),
        )
    });
    let stderr_thread = child.stderr.take().and_then(|stderr| {
        spawn_pipe_forwarder(
            stderr,
            protocol::KIND_STDERR_DATA,
            Arc::clone(writer),
            Arc::clone(&output_credits),
            Arc::clone(&stop),
        )
    });
    let input = spawn_input_forwarding(
        stream,
        child.stdin.take(),
        InputForwardingContext {
            writer: Arc::clone(writer),
            stop: Arc::clone(&stop),
            input_allowance,
            output_credits: Arc::clone(&output_credits),
            disconnected: Arc::clone(&disconnected),
            child_pid,
        },
    );
    drop(child);

    let outcome = wait_for_command_outcome(&status_receiver, &disconnected);
    terminate_process_group(child_pid);
    stop.store(true, Ordering::Release);
    if !matches!(&outcome, CommandOutcome::Exited(_)) {
        output_credits.close();
    }
    if let Some(handle) = stdout_thread {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }
    output_credits.close();
    input.close();

    report_command_outcome(writer, child_pid, &outcome);
}

enum CommandOutcome {
    Exited(ExitStatus),
    Disconnected,
    ReaperStopped,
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

fn wait_for_command_outcome(
    status_receiver: &Receiver<ExitStatus>,
    disconnected: &AtomicBool,
) -> CommandOutcome {
    loop {
        if disconnected.load(Ordering::Acquire) {
            return CommandOutcome::Disconnected;
        }
        match status_receiver.recv_timeout(GROUP_POLL_INTERVAL) {
            Ok(status) => return CommandOutcome::Exited(status),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return CommandOutcome::ReaperStopped,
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
                    if writer.send(kind, chunk).is_err() {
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

struct InputForwardingContext {
    writer: Arc<FrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
    input_allowance: Arc<CreditAllowance>,
    output_credits: Arc<CreditWindow>,
    disconnected: Arc<AtomicBool>,
    child_pid: u32,
}

fn spawn_input_forwarding(
    stream: UnixStream,
    stdin: Option<ChildStdin>,
    context: InputForwardingContext,
) -> InputForwarding {
    let InputForwardingContext {
        writer,
        stop,
        input_allowance,
        output_credits,
        disconnected,
        child_pid,
    } = context;
    let queue = Arc::new(StdinQueue::new());

    let writer_handle = {
        let queue = Arc::clone(&queue);
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let input_allowance = Arc::clone(&input_allowance);
        thread::Builder::new()
            .name("moat-command-stdin-writer".to_owned())
            .spawn(move || run_stdin_writer(stdin, &queue, &input_allowance, &writer, &stop))
            .map_err(|error| {
                log(format_args!("failed to start stdin writer: {error}"));
            })
            .ok()
    };

    let reader_disconnected = Arc::clone(&disconnected);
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
                    &stop,
                    &reader_disconnected,
                    child_pid,
                );
            })
    };
    if let Err(error) = reader_result {
        log(format_args!("failed to start stdin reader: {error}"));
        disconnected.store(true, Ordering::Release);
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
                    let _ = writer.send(protocol::KIND_CREDIT, &protocol::encode_credit(grant));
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
    stop: &AtomicBool,
    disconnected: &AtomicBool,
    child_pid: u32,
) {
    let mut stdin_eof = false;
    loop {
        let frame = match protocol::read_frame(stream) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if peer_closed_socket(stream) {
                    disconnected.store(true, Ordering::Release);
                    output_credits.close();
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
                disconnected.store(true, Ordering::Release);
                output_credits.close();
                return;
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    log(format_args!("rejected frame during command: {error}"));
                }
                disconnected.store(true, Ordering::Release);
                output_credits.close();
                return;
            }
        };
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
                    disconnected.store(true, Ordering::Release);
                    output_credits.close();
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
                    disconnected.store(true, Ordering::Release);
                    output_credits.close();
                    return;
                }
            }
            protocol::KIND_SIGNAL => {
                if !relay_signal_frame(&frame.payload, child_pid, output_credits, disconnected) {
                    return;
                }
            }
            protocol::KIND_PONG => {}
            protocol::KIND_CREDIT => match protocol::decode_credit(&frame.payload) {
                Ok(credit) => output_credits.grant(credit),
                Err(error) => {
                    log(format_args!("rejected frame during command: {error}"));
                    disconnected.store(true, Ordering::Release);
                    output_credits.close();
                    return;
                }
            },
            kind => {
                log(format_args!(
                    "rejected frame during command: malformed frame: unexpected frame kind 0x{kind:02x}"
                ));
                disconnected.store(true, Ordering::Release);
                output_credits.close();
                return;
            }
        }
    }
}

fn relay_signal_frame(
    payload: &[u8],
    child_pid: u32,
    output_credits: &CreditWindow,
    disconnected: &AtomicBool,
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
            disconnected.store(true, Ordering::Release);
            output_credits.close();
            false
        }
    }
}

fn peer_closed_socket(stream: &UnixStream) -> bool {
    // EOF on a half-closed write side is a normal end of client frames while
    // the client is still reading output. A full close sets POLLHUP, which
    // means the connection has ended and its command must be cleaned up.
    let mut poll_fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `poll` reads and writes the single valid `pollfd` entry
        // `poll_fd` for the duration of the call.
        let result = unsafe { libc::poll(&raw mut poll_fd, 1, 0) };
        if result >= 0 {
            return poll_fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return true;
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
