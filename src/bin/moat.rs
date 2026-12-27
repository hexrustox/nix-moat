//! `moat` forwards a command to the project's moat server and streams its session.

#[path = "moat/local_terminal.rs"]
mod local_terminal;

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use local_terminal::LocalTerminal;

use clap::{CommandFactory, Parser};
use nix_moat::exit::{exit_code_from_code, mirror_signal, raise_default_signal};
use nix_moat::forwarding::{self, ByteQueue, ByteQueueItem, CreditAllowance, CreditWindow};
use nix_moat::protocol::{
    self, ClientFrame, ClientFrameWriter, CommandFrame, EnvOverride, ErrorFrame, ExitStatusFrame,
    ForwardErrorKind, FrameKind, FrameReadError, ProtocolError, ServerFrame,
};
use nix_moat::{Detail, Failure, SOCKET_PATH, quote};
use signal_hook::iterator::{Handle as SignalHandle, Signals};

const RAW_SIGNAL_POLL_TIMEOUT_MS: libc::c_int = 25;

static RAW_SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[derive(Debug, Parser)]
#[command(
    name = "moat",
    version,
    about = "Forward commands to the project's moat server"
)]
struct Cli {
    /// Set or copy environment variables for the forwarded command
    #[arg(
        short = 'e',
        long = "env",
        value_name = "ENV",
        action = clap::ArgAction::Append
    )]
    env: Vec<OsString>,

    /// Working directory for the forwarded command (defaults to the current directory)
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,

    /// Command and arguments to forward verbatim
    #[arg(
        value_name = "COMMAND",
        required = true,
        num_args = 1..,
        trailing_var_arg = true
    )]
    command: Vec<OsString>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvSpec {
    Assignment { key: Vec<u8>, value: Vec<u8> },
    Copy { key: Vec<u8> },
    Prefix { prefix: Vec<u8> },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env_specs = parse_env_specs(&cli.env);
    let env_specs = match env_specs {
        Ok(specs) => specs,
        Err(message) => {
            let mut command = Cli::command();
            command
                .error(clap::error::ErrorKind::ValueValidation, message)
                .exit();
        }
    };
    let env = resolve_env(&env_specs);
    match forward(&cli.command, cli.cwd.as_deref(), env) {
        Ok(ClientOutcome::Status(status)) => finish_with_status(status),
        Ok(ClientOutcome::BrokenPipe) => finish_with_broken_pipe(),
        Err(failure) => {
            let _ = io::stderr()
                .lock()
                .write_all(&failure.render_cli_line(env!("CARGO_BIN_NAME")));
            ExitCode::from(failure.exit_code())
        }
    }
}

enum ClientOutcome {
    Status(ExitStatusFrame),
    BrokenPipe,
}

fn parse_env_specs(values: &[OsString]) -> Result<Vec<EnvSpec>, String> {
    values.iter().map(parse_env_spec).collect()
}

fn parse_env_spec(value: &OsString) -> Result<EnvSpec, String> {
    let bytes = value.as_bytes();
    let invalid = |reason: &str| {
        format!(
            "invalid value {} for '--env <ENV>': {reason}",
            quote(String::from_utf8_lossy(bytes))
        )
    };
    if bytes.is_empty() {
        return Err(invalid("environment key is empty"));
    }
    if let Some(equal) = bytes.iter().position(|byte| *byte == b'=') {
        let key = &bytes[..equal];
        if key.is_empty() {
            return Err(invalid("environment key is empty"));
        }
        let env_value = &bytes[equal + 1..];
        if key.contains(&0) || env_value.contains(&0) {
            return Err(invalid("environment entry contains NUL byte"));
        }
        return Ok(EnvSpec::Assignment {
            key: key.to_vec(),
            value: env_value.to_vec(),
        });
    }
    if bytes.contains(&0) {
        return Err(invalid("environment entry contains NUL byte"));
    }
    if bytes == b"*" {
        return Ok(EnvSpec::Prefix { prefix: Vec::new() });
    }
    if let Some(prefix) = bytes.strip_suffix(b"*") {
        return Ok(EnvSpec::Prefix {
            prefix: prefix.to_vec(),
        });
    }
    Ok(EnvSpec::Copy {
        key: bytes.to_vec(),
    })
}

fn resolve_env(specs: &[EnvSpec]) -> Vec<EnvOverride> {
    let mut overrides: Vec<EnvOverride> = Vec::new();
    for spec in specs {
        match spec {
            EnvSpec::Assignment { key, value } => {
                set_env_override(&mut overrides, key.clone(), value.clone());
            }
            EnvSpec::Copy { key } => {
                if let Some(value) = env::var_os(OsStr::from_bytes(key)) {
                    set_env_override(&mut overrides, key.clone(), value.as_bytes().to_vec());
                }
            }
            EnvSpec::Prefix { prefix } => {
                let mut matches: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
                    .filter_map(|(name, value)| {
                        let name = name.as_bytes();
                        if prefix.is_empty() || name.starts_with(prefix) {
                            Some((name.to_vec(), value.as_bytes().to_vec()))
                        } else {
                            None
                        }
                    })
                    .collect();
                matches.sort_by(|left, right| left.0.cmp(&right.0));
                for (key, value) in matches {
                    set_env_override(&mut overrides, key, value);
                }
            }
        }
    }
    overrides
}

fn set_env_override(overrides: &mut Vec<EnvOverride>, key: Vec<u8>, value: Vec<u8>) {
    if let Some(existing) = overrides.iter_mut().find(|entry| entry.key == key) {
        existing.value = value;
    } else {
        overrides.push(EnvOverride { key, value });
    }
}

fn forward(
    command: &[OsString],
    requested_cwd: Option<&Path>,
    env: Vec<EnvOverride>,
) -> Result<ClientOutcome, Failure> {
    let host_cwd = env::current_dir()
        .map_err(|error| Failure::cannot("read", "current working directory").cause(error))?;
    let command_cwd = resolve_command_cwd(&host_cwd, requested_cwd);
    let root = project_root()?;
    env::set_current_dir(&root).map_err(|error| {
        Failure::cannot("change working directory to", quote(root.display())).cause(error)
    })?;

    let command_frame = CommandFrame {
        argv: command
            .iter()
            .map(|argument| argument.as_bytes().to_vec())
            .collect(),
        cwd: command_cwd.as_os_str().as_bytes().to_vec(),
        env,
    };
    let command = ClientFrame::Command(command_frame.clone());
    command
        .validate()
        .map_err(|error| Failure::cannot("encode", "command frame").cause(error))?;

    let mut stream = UnixStream::connect(SOCKET_PATH).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the host devshell to launch the moat server")
    })?;
    let write_stream = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "moat server connection").cause(error))?;
    let writer = Arc::new(ClientFrameWriter::new(write_stream));

    writer
        .send(&ClientFrame::Hello {
            version: protocol::PROTOCOL_VERSION,
        })
        .map_err(|error| protocol_failure("send", "moat client hello", error))?;
    perform_handshake(&mut stream, protocol::PROTOCOL_VERSION)?;

    let signal_watchers = install_signal_watchers()?;
    if let Err(error) = writer.send(&command) {
        signal_watchers.deactivate();
        return Err(protocol_failure("send", "command frame", error));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let local_terminal = Arc::new(LocalTerminal::new());
    let mut signal_forwarding = spawn_signal_forwarding(
        signal_watchers,
        Arc::clone(&writer),
        Arc::clone(&stop),
        local_terminal,
    )?;
    let session = SessionState {
        writer,
        input_credits: Arc::new(CreditWindow::new(protocol::INITIAL_CREDIT_BYTES)),
        output_allowance: Arc::new(CreditAllowance::new(protocol::INITIAL_CREDIT_BYTES)),
        stdout_queue: Arc::new(ByteQueue::new()),
        stderr_queue: Arc::new(ByteQueue::new()),
        stop,
        broken_pipe: Arc::new(AtomicBool::new(false)),
        stdin_failure: Arc::new(Mutex::new(None)),
    };
    let stdout_shutdown = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "'stdout' forwarding").cause(error))?;
    let stderr_shutdown = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "'stderr' forwarding").cause(error))?;
    let stdin_shutdown = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "'stdin' forwarding").cause(error))?;
    let stdout_thread = spawn_output_writer(
        "stdout",
        io::stdout,
        session.output_writer_context(Arc::clone(&session.stdout_queue)),
        stdout_shutdown,
    )?;
    let stderr_thread = spawn_output_writer(
        "stderr",
        io::stderr,
        session.output_writer_context(Arc::clone(&session.stderr_queue)),
        stderr_shutdown,
    )?;
    spawn_stdin_forwarder(
        Arc::clone(&session.writer),
        Arc::clone(&session.input_credits),
        Arc::clone(&session.stop),
        Arc::clone(&session.stdin_failure),
        stdin_shutdown,
    )?;

    let result = read_session(&mut stream, &session, &command_frame.argv, &command_cwd);
    finish_session(
        &session,
        &mut signal_forwarding,
        stdout_thread,
        stderr_thread,
        result,
    )
}

fn finish_session(
    session: &SessionState,
    signal_forwarding: &mut SignalForwarding,
    stdout_thread: JoinHandle<io::Result<()>>,
    stderr_thread: JoinHandle<io::Result<()>>,
    result: Result<ExitStatusFrame, Failure>,
) -> Result<ClientOutcome, Failure> {
    session.stop.store(true, Ordering::Release);
    session.input_credits.close();
    session.stdout_queue.close();
    session.stderr_queue.close();
    signal_forwarding.close();
    if session.broken_pipe.load(Ordering::Acquire) {
        return Ok(ClientOutcome::BrokenPipe);
    }

    let stdout_result = join_output_writer(stdout_thread.join(), "stdout");
    if session.broken_pipe.load(Ordering::Acquire) {
        return Ok(ClientOutcome::BrokenPipe);
    }
    let stderr_result = join_output_writer(stderr_thread.join(), "stderr");
    if session.broken_pipe.load(Ordering::Acquire) {
        return Ok(ClientOutcome::BrokenPipe);
    }
    stdout_result?;
    stderr_result?;
    result.map(ClientOutcome::Status)
}

struct SessionState {
    writer: Arc<ClientFrameWriter<UnixStream>>,
    input_credits: Arc<CreditWindow>,
    output_allowance: Arc<CreditAllowance>,
    stdout_queue: Arc<ByteQueue>,
    stderr_queue: Arc<ByteQueue>,
    stop: Arc<AtomicBool>,
    broken_pipe: Arc<AtomicBool>,
    stdin_failure: Arc<Mutex<Option<io::Error>>>,
}

impl SessionState {
    fn output_writer_context(&self, queue: Arc<ByteQueue>) -> OutputWriterContext {
        OutputWriterContext {
            queue,
            allowance: Arc::clone(&self.output_allowance),
            writer: Arc::clone(&self.writer),
            stop: Arc::clone(&self.stop),
            broken_pipe: Arc::clone(&self.broken_pipe),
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
}

struct OutputWriterContext {
    queue: Arc<ByteQueue>,
    allowance: Arc<CreditAllowance>,
    writer: Arc<ClientFrameWriter<UnixStream>>,
    stop: Arc<AtomicBool>,
    broken_pipe: Arc<AtomicBool>,
}

struct SignalForwarding {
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

struct SignalWatchers {
    signals: Signals,
    raw_read: UnixStream,
    raw_read_shutdown: UnixStream,
    raw_write: UnixStream,
}

impl SignalWatchers {
    fn deactivate(&self) {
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

fn install_signal_watchers() -> Result<SignalWatchers, Failure> {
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
            run_signal_forwarding(&mut signals, &signal_writer, &signal_stop, &local_terminal);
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
) {
    for signal in signals.forever() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if writer.send(&ClientFrame::Signal(signal)).is_err() {
            break;
        }
        if matches!(signal, libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU) {
            if stop.load(Ordering::Acquire) {
                break;
            }
            local_terminal.before_self_stop();
            // SAFETY: `getpid` takes no arguments and returns the current pid.
            let pid = unsafe { libc::getpid() };
            // SAFETY: `pid` is this process and `SIGSTOP` stops it after the
            // job-control signal frame has been written and flushed and the
            // local-terminal lifecycle has prepared for suspension.
            let result = unsafe { libc::kill(pid, libc::SIGSTOP) };
            if result != 0 {
                break;
            }
            local_terminal.after_resume();
        }
    }
}

fn spawn_output_writer<W, F>(
    name: &'static str,
    make_stream: F,
    context: OutputWriterContext,
    shutdown: UnixStream,
) -> Result<JoinHandle<io::Result<()>>, Failure>
where
    W: Write,
    F: FnOnce() -> W + Send + 'static,
{
    thread::Builder::new()
        .name(format!("moat-{name}"))
        .spawn(move || {
            let OutputWriterContext {
                queue,
                allowance,
                writer,
                stop,
                broken_pipe,
            } = context;
            let mut stream = make_stream();
            let result = run_output_writer(&mut stream, &queue, &allowance, &writer, &stop);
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

fn run_output_writer<W: Write>(
    stream: &mut W,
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
        stream.write_all(&chunk)?;
        stream.flush()?;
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

fn resolve_command_cwd(host_cwd: &Path, requested: Option<&Path>) -> PathBuf {
    let Some(requested) = requested else {
        return host_cwd.to_path_buf();
    };
    if requested.is_absolute() {
        return requested.to_path_buf();
    }
    let mut resolved = PathBuf::new();
    for component in host_cwd.components().chain(requested.components()) {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => resolved.push(part),
        }
    }
    resolved
}

fn perform_handshake(stream: &mut UnixStream, client_version: u32) -> Result<(), Failure> {
    let frame = match protocol::read_server_frame_with_context(stream) {
        Ok(Some(frame)) => frame,
        Ok(None) => {
            return Err(incompatible_server(
                "moat server closed without a valid protocol hello".to_owned(),
            ));
        }
        Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
            return Err(Failure::cannot("receive", "moat server hello").cause(error));
        }
        Err(FrameReadError::Framing(error)) => {
            return Err(incompatible_server(format!(
                "moat server protocol hello is invalid: {error}"
            )));
        }
        Err(FrameReadError::InvalidFrame { kind, error }) => {
            let cause = match kind {
                FrameKind::ServerHello => {
                    format!("moat server protocol hello is invalid: {error}")
                }
                FrameKind::Error => format!("moat server handshake error is invalid: {error}"),
                kind => format!(
                    "unexpected frame kind 0x{:02x} during handshake",
                    kind.wire_kind()
                ),
            };
            return Err(incompatible_server(cause));
        }
    };
    match frame {
        ServerFrame::Hello {
            version: server_version,
        } => {
            if server_version != client_version {
                return Err(incompatible_server(format!(
                    "moat server protocol version {server_version} does not match moat client version {client_version}"
                )));
            }
            Ok(())
        }
        ServerFrame::Error(error) => Err(incompatible_server(format!(
            "moat server rejected handshake: {}",
            error.message
        ))),
        frame => Err(incompatible_server(format!(
            "unexpected frame kind 0x{:02x} during handshake",
            frame.kind().wire_kind()
        ))),
    }
}

fn incompatible_server(cause: String) -> Failure {
    Failure::cannot(
        "start",
        format!(
            "session with incompatible moat server {}",
            quote(SOCKET_PATH)
        ),
    )
    .cause(Detail::new(cause))
    .hint("perform manual teardown to update the moat server")
}

fn protocol_failure(action: &str, object: impl Into<String>, error: ProtocolError) -> Failure {
    let failure = Failure::cannot(action, object);
    match error {
        ProtocolError::Io(error) => failure.cause(error),
        error => failure.cause(error),
    }
}

fn spawn_stdin_forwarder(
    writer: Arc<ClientFrameWriter<UnixStream>>,
    credits: Arc<CreditWindow>,
    stop: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<io::Error>>>,
    shutdown: UnixStream,
) -> Result<(), Failure> {
    thread::Builder::new()
        .name("moat-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut stdin = stdin.lock();
            let mut buffer = vec![0_u8; protocol::MAX_FRAME_PAYLOAD_BYTES];
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match stdin.read(&mut buffer) {
                    Ok(0) => {
                        if !stop.load(Ordering::Acquire) {
                            let _ = writer.send(&ClientFrame::StdinEof);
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
                            if writer
                                .send(&ClientFrame::StdinData(chunk.to_vec()))
                                .is_err()
                            {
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

fn read_session(
    stream: &mut UnixStream,
    session: &SessionState,
    argv: &[Vec<u8>],
    requested_cwd: &Path,
) -> Result<ExitStatusFrame, Failure> {
    loop {
        let frame = match protocol::read_server_frame_with_context(stream) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                session.stop.store(true, Ordering::Release);
                if let Some(failure) = session.take_stdin_failure() {
                    return Err(failure);
                }
                return Err(Failure::cannot("receive", "exit status from moat server")
                    .cause(Detail::new("connection closed before exit status")));
            }
            Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
                session.stop.store(true, Ordering::Release);
                if let Some(failure) = session.take_stdin_failure() {
                    return Err(failure);
                }
                return Err(Failure::cannot("receive", "response from moat server").cause(error));
            }
            Err(FrameReadError::Framing(error)) => {
                session.stop.store(true, Ordering::Release);
                return Err(Failure::cannot("interpret", "moat server response").cause(error));
            }
            Err(FrameReadError::InvalidFrame { kind, error }) => {
                session.stop.store(true, Ordering::Release);
                return Err(invalid_server_frame_failure(kind, error));
            }
        };

        match frame {
            ServerFrame::StdoutData(payload) => {
                receive_output(&payload, &session.output_allowance, &session.stdout_queue)?;
            }
            ServerFrame::StderrData(payload) => {
                receive_output(&payload, &session.output_allowance, &session.stderr_queue)?;
            }
            ServerFrame::Credit(credit) => {
                session.input_credits.grant(credit);
            }
            ServerFrame::ExitStatus(status) => {
                session.stop.store(true, Ordering::Release);
                return Ok(status);
            }
            ServerFrame::Error(error) => {
                session.stop.store(true, Ordering::Release);
                return Err(failure_from_server(error, argv, requested_cwd));
            }
            ServerFrame::Probe => {
                let _ = session.writer.send(&ClientFrame::Pong);
            }
            ServerFrame::Hello { .. } => {
                session.stop.store(true, Ordering::Release);
                return Err(unexpected_server_frame_failure(FrameKind::ServerHello));
            }
        }
    }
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
        FrameKind::Probe => {
            let detail = match error {
                ProtocolError::Malformed(reason) => reason,
                error => error.to_string(),
            };
            Failure::cannot("interpret", "probe from moat server").cause(Detail::new(detail))
        }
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

fn failure_from_server(error: ErrorFrame, argv: &[Vec<u8>], requested_cwd: &Path) -> Failure {
    let program = argv.first().map_or_else(String::new, |argument| {
        String::from_utf8_lossy(argument).into_owned()
    });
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

fn finish_with_status(status: ExitStatusFrame) -> ExitCode {
    match status {
        ExitStatusFrame::Code(code) => exit_code_from_code(code),
        ExitStatusFrame::Signal(signal) => {
            if let Ok(signal) = i32::try_from(signal) {
                mirror_signal(signal);
            }
            ExitCode::from(1)
        }
    }
}

fn finish_with_broken_pipe() -> ExitCode {
    raise_default_signal(libc::SIGPIPE);
    ExitCode::from(1)
}

fn project_root() -> Result<PathBuf, Failure> {
    let cause = match env::var_os("NIX_MOAT_PROJECT_ROOT") {
        Some(root) if !root.is_empty() => return Ok(PathBuf::from(root)),
        Some(_) => "value is empty",
        None => "value is not set",
    };
    Err(
        Failure::invalid("environment variable NIX_MOAT_PROJECT_ROOT")
            .cause(Detail::new(cause))
            .hint("enter the host devshell"),
    )
}
