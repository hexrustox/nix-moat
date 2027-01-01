//! Session pump, workers, and teardown for the moat client.
//!
//! The session owns frame dispatch, input and output credit accounting, the
//! stop flag, output queues, broken-pipe detection, worker draining, and
//! session teardown. Local input, output, and EOF behavior come from the
//! session-I/O seam, and the session composes the shared local-terminal
//! lifecycle used by signal forwarding.

use std::io::{self, Read};
use std::net::Shutdown;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use nix_moat::forwarding::{self, ByteQueue, ByteQueueItem, CreditAllowance, CreditWindow};
use nix_moat::protocol::{
    self, ClientFrame, ClientFrameWriter, ErrorFrame, ExitStatusFrame, ForwardErrorKind, FrameKind,
    FrameReadError, ProtocolError, ServerFrame,
};
use nix_moat::{Detail, Failure, quote};
use signal_hook::iterator::{Handle as SignalHandle, Signals};

use super::ClientOutcome;
use super::local_terminal::LocalTerminal;
use super::session_io::{InputEof, OutputStream, SessionIo};

const RAW_SIGNAL_POLL_TIMEOUT_MS: libc::c_int = 25;

static RAW_SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Whether a session forwards separate streams or a merged PTY stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// Non-TTY byte-stream mode with separate stdout and stderr.
    Stream,
    /// TTY mode with merged terminal output delivered on stdout.
    Tty,
}

/// Owns one moat client session from worker startup through teardown.
pub(crate) struct Session {
    stream: UnixStream,
    writer: Arc<ClientFrameWriter<UnixStream>>,
    mode: SessionMode,
    input_credits: Arc<CreditWindow>,
    output_allowance: Arc<CreditAllowance>,
    stdout_queue: Arc<ByteQueue>,
    stderr_queue: Arc<ByteQueue>,
    stop: Arc<AtomicBool>,
    broken_pipe: Arc<AtomicBool>,
    stdin_failure: Arc<Mutex<Option<io::Error>>>,
    io: Arc<dyn SessionIo>,
    local_terminal: Arc<LocalTerminal>,
    signal_forwarding: Option<SignalForwarding>,
    stdout_thread: Option<JoinHandle<io::Result<()>>>,
    stderr_thread: Option<JoinHandle<io::Result<()>>>,
}

impl Session {
    /// Starts signal forwarding and the session's stdin and output workers.
    ///
    /// # Errors
    ///
    /// Returns a failure when signal forwarding or any forwarding worker cannot
    /// be started or when the connection cannot be cloned for worker shutdown.
    pub(crate) fn start(
        stream: UnixStream,
        writer: Arc<ClientFrameWriter<UnixStream>>,
        signal_watchers: SignalWatchers,
        io: Arc<dyn SessionIo>,
        mode: SessionMode,
        local_terminal: Arc<LocalTerminal>,
    ) -> Result<Self, Failure> {
        let mut session = Self {
            stream,
            writer,
            mode,
            input_credits: Arc::new(CreditWindow::new(protocol::INITIAL_CREDIT_BYTES)),
            output_allowance: Arc::new(CreditAllowance::new(protocol::INITIAL_CREDIT_BYTES)),
            stdout_queue: Arc::new(ByteQueue::new()),
            stderr_queue: Arc::new(ByteQueue::new()),
            stop: Arc::new(AtomicBool::new(false)),
            broken_pipe: Arc::new(AtomicBool::new(false)),
            stdin_failure: Arc::new(Mutex::new(None)),
            io,
            local_terminal,
            signal_forwarding: None,
            stdout_thread: None,
            stderr_thread: None,
        };
        session.start_workers(signal_watchers)?;
        Ok(session)
    }

    fn start_workers(&mut self, signal_watchers: SignalWatchers) -> Result<(), Failure> {
        self.signal_forwarding = Some(spawn_signal_forwarding(
            signal_watchers,
            Arc::clone(&self.writer),
            Arc::clone(&self.stop),
            Arc::clone(&self.local_terminal),
            self.mode,
        )?);
        let stdout_queue = Arc::clone(&self.stdout_queue);
        self.stdout_thread = Some(self.spawn_output_stream(OutputStream::Stdout, stdout_queue)?);
        let stderr_queue = Arc::clone(&self.stderr_queue);
        self.stderr_thread = Some(self.spawn_output_stream(OutputStream::Stderr, stderr_queue)?);
        let stdin_shutdown = self
            .stream
            .try_clone()
            .map_err(|error| Failure::cannot("prepare", "'stdin' forwarding").cause(error))?;
        spawn_stdin_forwarder(
            Arc::clone(&self.writer),
            Arc::clone(&self.input_credits),
            Arc::clone(&self.stop),
            Arc::clone(&self.stdin_failure),
            stdin_shutdown,
            Arc::clone(&self.io),
        )?;
        Ok(())
    }

    fn spawn_output_stream(
        &self,
        stream: OutputStream,
        queue: Arc<ByteQueue>,
    ) -> Result<JoinHandle<io::Result<()>>, Failure> {
        let shutdown = self.stream.try_clone().map_err(|error| {
            Failure::cannot("prepare", format!("'{}' forwarding", stream.as_str())).cause(error)
        })?;
        spawn_output_writer(
            OutputWriterContext {
                stream,
                queue,
                allowance: Arc::clone(&self.output_allowance),
                writer: Arc::clone(&self.writer),
                stop: Arc::clone(&self.stop),
                broken_pipe: Arc::clone(&self.broken_pipe),
                io: Arc::clone(&self.io),
            },
            shutdown,
        )
    }

    /// Pumps server frames until a session result is available, then tears down.
    pub(crate) fn run(
        mut self,
        program: &[u8],
        requested_cwd: &Path,
    ) -> Result<ClientOutcome, Failure> {
        let result = self.read_response(program, requested_cwd);
        self.finish(result)
    }

    fn read_response(
        &mut self,
        program: &[u8],
        requested_cwd: &Path,
    ) -> Result<ExitStatusFrame, Failure> {
        loop {
            let frame = match protocol::read_server_frame_with_context(&mut self.stream) {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    self.stop.store(true, Ordering::Release);
                    if let Some(failure) = self.take_stdin_failure() {
                        return Err(failure);
                    }
                    return Err(Failure::cannot("receive", "exit status from moat server")
                        .cause(Detail::new("connection closed before exit status")));
                }
                Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
                    self.stop.store(true, Ordering::Release);
                    if let Some(failure) = self.take_stdin_failure() {
                        return Err(failure);
                    }
                    return Err(
                        Failure::cannot("receive", "response from moat server").cause(error)
                    );
                }
                Err(FrameReadError::Framing(error)) => {
                    self.stop.store(true, Ordering::Release);
                    return Err(Failure::cannot("interpret", "moat server response").cause(error));
                }
                Err(FrameReadError::InvalidFrame { kind, error }) => {
                    self.stop.store(true, Ordering::Release);
                    return Err(invalid_server_frame_failure(kind, error));
                }
            };

            match frame {
                ServerFrame::StdoutData(payload) => {
                    receive_output(&payload, &self.output_allowance, &self.stdout_queue)?;
                }
                ServerFrame::StderrData(payload) => {
                    if self.mode == SessionMode::Tty {
                        self.stop.store(true, Ordering::Release);
                        return Err(unexpected_stderr_in_tty_failure());
                    }
                    receive_output(&payload, &self.output_allowance, &self.stderr_queue)?;
                }
                ServerFrame::Credit(credit) => {
                    self.input_credits.grant(credit);
                }
                ServerFrame::ExitStatus(status) => {
                    self.stop.store(true, Ordering::Release);
                    return Ok(status);
                }
                ServerFrame::Error(error) => {
                    self.stop.store(true, Ordering::Release);
                    return Err(failure_from_server(error, program, requested_cwd));
                }
                ServerFrame::Probe => {
                    let _ = self.writer.send(&ClientFrame::Pong);
                }
                ServerFrame::Hello { .. } => {
                    self.stop.store(true, Ordering::Release);
                    return Err(unexpected_server_frame_failure(FrameKind::ServerHello));
                }
                ServerFrame::ControlResponse(_) => {
                    self.stop.store(true, Ordering::Release);
                    return Err(unexpected_server_frame_failure(FrameKind::ControlResponse));
                }
            }
        }
    }

    fn take_stdin_failure(&self) -> Option<Failure> {
        let mut failure = self
            .stdin_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        failure
            .take()
            .map(|error| Failure::cannot("read", quote("stdin")).cause(error))
    }

    fn finish(
        mut self,
        result: Result<ExitStatusFrame, Failure>,
    ) -> Result<ClientOutcome, Failure> {
        self.stop.store(true, Ordering::Release);
        self.input_credits.close();
        self.stdout_queue.close();
        self.stderr_queue.close();
        if let Some(mut signal_forwarding) = self.signal_forwarding.take() {
            signal_forwarding.close();
        }

        // Drain both output writers before returning so queued terminal output
        // is written while the local terminal is still in raw mode. The
        // outer local-terminal guard restores the terminal after this returns.
        let mut output_results = Vec::with_capacity(2);
        for (stream, thread) in [
            (OutputStream::Stdout, self.stdout_thread.take()),
            (OutputStream::Stderr, self.stderr_thread.take()),
        ] {
            if let Some(handle) = thread {
                output_results.push(join_output_writer(handle.join(), stream.as_str()));
            }
        }
        if self.broken_pipe.load(Ordering::Acquire) {
            return Ok(ClientOutcome::BrokenPipe);
        }
        for output_result in output_results {
            output_result?;
        }
        result.map(ClientOutcome::Status)
    }
}

struct OutputWriterContext {
    stream: OutputStream,
    queue: Arc<ByteQueue>,
    allowance: Arc<CreditAllowance>,
    writer: Arc<ClientFrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
    broken_pipe: Arc<AtomicBool>,
    io: Arc<dyn SessionIo>,
}

/// Tracks signal forwarding and raw fatal-signal forwarding for one session.
pub(crate) struct SignalForwarding {
    handle: SignalHandle,
    thread: Option<JoinHandle<()>>,
    raw_thread: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    raw_read_shutdown: UnixStream,
    _raw_write: UnixStream,
}

impl SignalForwarding {
    fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        RAW_SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
        let _ = self.raw_read_shutdown.shutdown(Shutdown::Both);
        if let Some(thread) = self.raw_thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SignalForwarding {
    fn drop(&mut self) {
        self.close();
    }
}

/// Signal watchers installed before a session starts forwarding.
pub(crate) struct SignalWatchers {
    signals: Signals,
    raw_read: UnixStream,
    raw_read_shutdown: UnixStream,
    raw_write: UnixStream,
}

impl SignalWatchers {
    /// Removes fatal-signal forwarding when sending the command frame fails.
    pub(crate) fn deactivate(&self) {
        RAW_SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
        let _ = self.raw_read_shutdown.shutdown(Shutdown::Both);
    }
}

extern "C" fn handle_raw_signal(signal: libc::c_int) {
    let Ok(byte) = u8::try_from(signal) else {
        return;
    };
    let fd = RAW_SIGNAL_WAKE_FD.load(Ordering::SeqCst);
    forwarding::notify_signal_pipe(fd, byte);
}

/// Installs catchable and raw fatal-signal watchers for a new session.
///
/// # Errors
///
/// Returns a failure when the signal watcher, self-pipe, or fatal-signal
/// handlers cannot be initialized.
pub(crate) fn install_signal_watchers() -> Result<SignalWatchers, Failure> {
    let signals = create_signal_watcher()?;
    let (raw_read, raw_write) = forwarding::signal_pipe_pair()
        .map_err(|error| Failure::cannot("start", "signal forwarding").cause(error))?;
    let raw_read_shutdown = raw_read
        .try_clone()
        .map_err(|error| Failure::cannot("start", "signal forwarding").cause(error))?;
    RAW_SIGNAL_WAKE_FD.store(raw_write.as_raw_fd(), Ordering::SeqCst);
    if let Err(error) = forwarding::install_signal_actions(
        &[libc::SIGILL, libc::SIGFPE, libc::SIGSEGV],
        handle_raw_signal,
        libc::SA_RESTART,
    ) {
        RAW_SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
        return Err(Failure::cannot("start", "signal forwarding").cause(error));
    }
    Ok(SignalWatchers {
        signals,
        raw_read,
        raw_read_shutdown,
        raw_write,
    })
}

fn create_signal_watcher() -> Result<Signals, Failure> {
    let excluded = [
        libc::SIGKILL,
        libc::SIGSTOP,
        libc::SIGCHLD,
        libc::SIGPIPE,
        // Installed directly through libc below because signal-hook refuses
        // these synchronous fatal signals.
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGSEGV,
        // Reserved by the Linux NPTL implementation.
        32,
        33,
    ];
    let catchable: Vec<i32> = (1..=64)
        .filter(|signal| !excluded.contains(signal))
        .collect();
    Signals::new(catchable)
        .map_err(|error| Failure::cannot("start", "signal forwarding").cause(error))
}

fn spawn_signal_forwarding(
    watchers: SignalWatchers,
    writer: Arc<ClientFrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
    local_terminal: Arc<LocalTerminal>,
    mode: SessionMode,
) -> Result<SignalForwarding, Failure> {
    let SignalWatchers {
        mut signals,
        raw_read,
        raw_read_shutdown,
        raw_write,
    } = watchers;
    let handle = signals.handle();
    let signal_writer = Arc::clone(&writer);
    let signal_stop = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("moat-signals".to_owned())
        .spawn(move || {
            run_signal_forwarding(
                &mut signals,
                &signal_writer,
                &signal_stop,
                &local_terminal,
                mode,
            );
        })
        .map_err(|error| {
            RAW_SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
            Failure::cannot("start", "signal forwarding").cause(error)
        })?;
    let raw_stop = Arc::clone(&stop);
    let raw_thread = match thread::Builder::new()
        .name("moat-fatal-signals".to_owned())
        .spawn(move || {
            let mut raw_read = raw_read;
            run_raw_signal_forwarding(&mut raw_read, &writer, &raw_stop);
        }) {
        Ok(handle) => handle,
        Err(error) => {
            handle.close();
            let _ = thread.join();
            RAW_SIGNAL_WAKE_FD.store(-1, Ordering::SeqCst);
            return Err(Failure::cannot("start", "signal forwarding").cause(error));
        }
    };
    Ok(SignalForwarding {
        handle,
        thread: Some(thread),
        raw_thread: Some(raw_thread),
        stop,
        raw_read_shutdown,
        _raw_write: raw_write,
    })
}

fn run_raw_signal_forwarding(
    read: &mut UnixStream,
    writer: &ClientFrameWriter<UnixStream>,
    stop: &AtomicBool,
) {
    let mut buffer = [0_u8; 64];
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match read.read(&mut buffer) {
            Ok(0) => return,
            Ok(bytes_read) => {
                for &byte in &buffer[..bytes_read] {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let signal = i32::from(byte);
                    if writer.send(&ClientFrame::Signal(signal)).is_err() {
                        return;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if forwarding::poll_fd(read.as_raw_fd(), libc::POLLIN, RAW_SIGNAL_POLL_TIMEOUT_MS)
                    .is_err()
                {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn run_signal_forwarding(
    signals: &mut Signals,
    writer: &ClientFrameWriter<UnixStream>,
    stop: &AtomicBool,
    local_terminal: &LocalTerminal,
    mode: SessionMode,
) {
    for signal in signals.forever() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if mode == SessionMode::Tty && signal == libc::SIGWINCH {
            if let Some(size) = LocalTerminal::window_size()
                && writer.send(&ClientFrame::WindowSize(size)).is_err()
            {
                break;
            }
            continue;
        }
        if writer.send(&ClientFrame::Signal(signal)).is_err() {
            break;
        }
        if matches!(signal, libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU) {
            if stop.load(Ordering::Acquire) {
                break;
            }
            local_terminal.before_self_stop();
            // SAFETY: `raise(SIGSTOP)` delivers `SIGSTOP` to the calling
            // thread and stops the process before it returns, after the
            // job-control signal frame has been written and flushed and the
            // local-terminal lifecycle has restored the terminal.
            let result = unsafe { libc::raise(libc::SIGSTOP) };
            if result != 0 {
                break;
            }
            local_terminal.after_resume();
        }
    }
}

fn spawn_output_writer(
    context: OutputWriterContext,
    shutdown: UnixStream,
) -> Result<JoinHandle<io::Result<()>>, Failure> {
    let name = context.stream.as_str();
    thread::Builder::new()
        .name(format!("moat-{name}"))
        .spawn(move || {
            let OutputWriterContext {
                stream,
                queue,
                allowance,
                writer,
                stop,
                broken_pipe,
                io,
            } = context;
            let result = run_output_writer(stream, &*io, &queue, &allowance, &writer, &stop);
            if let Err(error) = &result {
                if is_broken_pipe(error) {
                    broken_pipe.store(true, Ordering::Release);
                }
                stop.store(true, Ordering::Release);
                let _ = shutdown.shutdown(Shutdown::Both);
            }
            result
        })
        .map_err(|error| Failure::cannot("start", "output forwarding").cause(error))
}

fn is_broken_pipe(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::BrokenPipe || error.raw_os_error() == Some(libc::EPIPE)
}

fn run_output_writer(
    stream: OutputStream,
    io: &dyn SessionIo,
    queue: &ByteQueue,
    allowance: &CreditAllowance,
    writer: &ClientFrameWriter<UnixStream>,
    stop: &AtomicBool,
) -> io::Result<()> {
    loop {
        let chunk = match queue.take() {
            Some(ByteQueueItem::Data(chunk)) => chunk,
            Some(ByteQueueItem::Eof) | None => return Ok(()),
        };
        io.write_output(stream, &chunk)?;
        io.flush_output(stream)?;
        if stop.load(Ordering::Acquire) {
            continue;
        }
        if let Some(grant) = allowance.consume(chunk.len()) {
            let _ = writer.send(&ClientFrame::Credit(grant));
        }
    }
}

fn join_output_writer(result: thread::Result<io::Result<()>>, name: &str) -> Result<(), Failure> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(Failure::cannot("write", quote(name)).cause(error)),
        Err(_) => Err(Failure::cannot("write", quote(name))
            .cause(Detail::new("output writer stopped unexpectedly"))),
    }
}

fn spawn_stdin_forwarder(
    writer: Arc<ClientFrameWriter<UnixStream>>,
    credits: Arc<CreditWindow>,
    stop: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<io::Error>>>,
    shutdown: UnixStream,
    io: Arc<dyn SessionIo>,
) -> Result<(), Failure> {
    thread::Builder::new()
        .name("moat-stdin".to_owned())
        .spawn(move || {
            let mut buffer = vec![0_u8; protocol::MAX_FRAME_PAYLOAD_BYTES];
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match io.read_input(&mut buffer) {
                    Ok(0) => {
                        if !stop.load(Ordering::Acquire) {
                            match io.input_eof() {
                                InputEof::SendStdinEof => {
                                    let _ = writer.send(&ClientFrame::StdinEof);
                                }
                            }
                        }
                        return;
                    }
                    Ok(bytes_read) => {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let mut remaining = &buffer[..bytes_read];
                        while !remaining.is_empty() {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            let Some(credit) = credits.acquire(remaining.len()) else {
                                return;
                            };
                            let (chunk, rest) = remaining.split_at(credit);
                            if writer.send_stdin_data(chunk).is_err() {
                                return;
                            }
                            remaining = rest;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        let _ = writer.send(&ClientFrame::StdinEof);
                        let mut slot = failure.lock().unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        drop(slot);
                        let _ = shutdown.shutdown(Shutdown::Both);
                        return;
                    }
                }
            }
        })
        .map(|_| ())
        .map_err(|error| Failure::cannot("start", "stdin forwarding").cause(error))
}

fn receive_output(
    payload: &[u8],
    allowance: &CreditAllowance,
    queue: &ByteQueue,
) -> Result<(), Failure> {
    if payload.is_empty() {
        return Ok(());
    }
    allowance
        .receive(payload.len())
        .map_err(|error| Failure::cannot("interpret", "moat server response").cause(error))?;
    queue.push(payload);
    Ok(())
}

fn invalid_server_frame_failure(kind: FrameKind, error: ProtocolError) -> Failure {
    match kind {
        FrameKind::Credit => {
            Failure::cannot("interpret", "credit frame from moat server").cause(error)
        }
        FrameKind::ExitStatus => {
            Failure::cannot("interpret", "exit status from moat server").cause(error)
        }
        FrameKind::Error => {
            Failure::cannot("interpret", "error response from moat server").cause(error)
        }
        FrameKind::Probe => match error {
            ProtocolError::Malformed(reason) => {
                Failure::cannot("interpret", "probe from moat server").cause(Detail::new(reason))
            }
            error => Failure::cannot("interpret", "probe from moat server").cause(error),
        },
        FrameKind::StdoutData | FrameKind::StderrData => {
            Failure::cannot("interpret", "moat server response").cause(error)
        }
        kind => unexpected_server_frame_failure(kind),
    }
}

fn unexpected_server_frame_failure(kind: FrameKind) -> Failure {
    Failure::cannot("interpret", "frame from moat server").cause(Detail::new(format!(
        "unexpected frame kind 0x{:02x}",
        kind.wire_kind()
    )))
}

fn unexpected_stderr_in_tty_failure() -> Failure {
    Failure::cannot("interpret", "stderr frame from moat server")
        .cause(Detail::new("stderr frames are not valid in TTY mode"))
}

fn failure_from_server(error: ErrorFrame, program: &[u8], requested_cwd: &Path) -> Failure {
    let program = String::from_utf8_lossy(program).into_owned();
    match error.kind {
        ForwardErrorKind::Runtime => {
            attach_remote_cause(Failure::cannot("run", quote(program)), error.message)
        }
        ForwardErrorKind::Chdir => attach_remote_cause(
            Failure::cannot(
                "change working directory to",
                quote(requested_cwd.display()),
            ),
            error.message,
        ),
        ForwardErrorKind::SpawnNotFound => {
            attach_remote_cause(Failure::cannot("run", quote(program)), error.message)
                .with_exit_code(127)
        }
        ForwardErrorKind::SpawnOther => {
            attach_remote_cause(Failure::cannot("run", quote(program)), error.message)
                .with_exit_code(126)
        }
    }
}

fn attach_remote_cause(failure: Failure, message: String) -> Failure {
    if let Some(errno) = parse_os_error_number(&message) {
        failure.cause(io::Error::from_raw_os_error(errno))
    } else {
        failure.cause(Detail::new(message))
    }
}

fn parse_os_error_number(message: &str) -> Option<i32> {
    let without_paren = message.strip_suffix(')')?;
    let (_, number) = without_paren.rsplit_once("(os error ")?;
    let errno = number.parse::<i32>().ok()?;
    (errno > 0).then_some(errno)
}
