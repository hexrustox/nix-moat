//! `moat-server` owns the socket under `.nix-moat/` in the project root and runs forwarded commands.

#[path = "moat-server/child_io.rs"]
mod child_io;

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use child_io::{
    ChildInput, ChildIoControl, ChildIoParts, ChildOutput, ChildOutputKind, InputWrite,
};

const GROUP_TERM_GRACE: Duration = Duration::from_secs(2);
const GROUP_KILL_WAIT: Duration = Duration::from_secs(5);
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const FORWARDED_SIGNAL_GRACE: Duration = Duration::from_millis(500);
const OUTPUT_POLL_TIMEOUT: libc::c_int = 25;
const POST_STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_PROBE_TIMEOUT_SECONDS: &str = "10";

use nix_moat::environment_snapshot::EnvironmentSnapshot;
use nix_moat::forwarding::{self, ByteQueue, ByteQueueItem, CreditAllowance, CreditWindow};
use nix_moat::log_level::LogLevel;
use nix_moat::moat_dev_shell_fingerprint::MoatDevShellFingerprint;
use nix_moat::owned_environment::{OwnedEnvironment, OwnedVariable, Owner, PresenceFailure};
use nix_moat::protocol::{
    self, ClientFrame, CommandFrame, ControlCommandStatus, ControlFailure, ControlOutcome,
    ControlRequestFrame, ErrorFrame, ExitStatusFrame, ForwardErrorKind, FrameKind, FrameReadError,
    ProtocolError, ServerFrame, ServerFrameWriter,
};
use nix_moat::{
    MOAT_DIR, SOCKET_PATH, ensure_gitignore, ensure_moat_dir, quote,
    startup_handshake::notify_server_ready,
};

const CACHE_PREPARATION_ARG: &str = "--prepare-cache";

static SHUTDOWN_SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static RECEIVED_SHUTDOWN_SIGNAL: AtomicI32 = AtomicI32::new(0);
static REFRESH_ACCEPTED: AtomicBool = AtomicBool::new(false);
static REFRESH_DRAINING: AtomicBool = AtomicBool::new(false);

enum StartupCause {
    Io(io::Error),
    Presence(PresenceFailure),
}

impl fmt::Display for StartupCause {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Presence(failure) => failure.fmt(formatter),
        }
    }
}

struct StartupFailure {
    operation: &'static str,
    cause: StartupCause,
}

fn startup<T>(result: io::Result<T>, operation: &'static str) -> Result<T, StartupFailure> {
    result.map_err(|cause| StartupFailure {
        operation,
        cause: StartupCause::Io(cause),
    })
}

fn main() -> ExitCode {
    let environment = OwnedEnvironment::capture(Owner::MoatServer);
    match run(&environment) {
        Ok(code) => code,
        Err(error) => {
            log(
                LogLevel::Error,
                None,
                format_args!(
                    "failed to start moat server: {}: {}",
                    log_text(error.operation),
                    log_text(&error.cause.to_string())
                ),
            );
            ExitCode::FAILURE
        }
    }
}

fn run(environment: &OwnedEnvironment) -> Result<ExitCode, StartupFailure> {
    let log_level = log_level_from_configuration(environment)?;
    let _ = LOG_THRESHOLD.set(log_level);
    let probe_timeout = probe_timeout_from_configuration(environment)?;
    let loaded_fingerprint = loaded_fingerprint_from_configuration(environment)?;
    let base_environment = base_environment_from_configuration(environment)?;
    let project_root = startup(env::current_dir(), "read project root")?;
    startup(become_child_subreaper(), "become child subreaper")?;
    let reaper = Arc::new(startup(ProcessReaper::start(), "start child reaper")?);
    let mut signals = startup(
        ShutdownSignals::install(),
        "install shutdown signal handlers",
    )?;

    let moat_dir = Path::new(MOAT_DIR);
    startup(
        ensure_moat_dir(moat_dir),
        "create moat directory '.nix-moat'",
    )?;
    startup(
        ensure_gitignore(&moat_dir.join(".gitignore")),
        "write '.nix-moat/.gitignore'",
    )?;

    let socket_path = Path::new(SOCKET_PATH);
    match fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(cause) => {
            return Err(StartupFailure {
                operation: "remove stale command socket '.nix-moat/server.sock'",
                cause: StartupCause::Io(cause),
            });
        }
    }

    let listener = startup(
        UnixListener::bind(socket_path),
        "bind command socket '.nix-moat/server.sock'",
    )?;
    startup(listener.set_nonblocking(true), "configure command socket")?;
    startup(
        fs::set_permissions(socket_path, Permissions::from_mode(0o600)),
        "secure command socket '.nix-moat/server.sock'",
    )?;
    notify_server_ready();
    log(
        LogLevel::Info,
        None,
        format_args!("listening on {}", log_path(socket_path)),
    );
    let registry = Arc::new(CommandRegistry::new());
    let runtime = Arc::new(RefreshRuntime {
        loaded_fingerprint,
        base_environment,
        project_root,
        reaper: Arc::clone(&reaper),
        reconcile: Mutex::new(()),
    });
    let outcome = match serve(
        &listener,
        &reaper,
        &registry,
        &runtime,
        &mut signals,
        probe_timeout,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            log(
                LogLevel::Error,
                None,
                format_args!("moat server failed: {}", log_text(&error.to_string())),
            );
            return Ok(ExitCode::FAILURE);
        }
    };
    match outcome {
        ServeOutcome::Signal(signal) => {
            log(
                LogLevel::Info,
                None,
                format_args!("shutting down on signal {signal}"),
            );
            drop(listener);
            remove_command_socket(socket_path);
            shutdown_commands(&registry, signal);
            Ok(ExitCode::SUCCESS)
        }
        ServeOutcome::RefreshAccepted => {
            remove_command_socket(socket_path);
            drop(listener);
            shutdown_commands(&registry, libc::SIGTERM);
            exec_sibling_launcher(&runtime);
            Ok(ExitCode::FAILURE)
        }
    }
}

fn loaded_fingerprint_from_configuration(
    environment: &OwnedEnvironment,
) -> Result<MoatDevShellFingerprint, StartupFailure> {
    let operation = "read loaded moat devshell fingerprint configuration";
    let value = environment
        .required(OwnedVariable::LoadedMoatDevShellFingerprint)
        .map_err(|failure| StartupFailure {
            operation,
            cause: StartupCause::Presence(failure),
        })?;
    serde_json::from_slice(value.as_bytes()).map_err(|error| StartupFailure {
        operation,
        cause: StartupCause::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("loaded moat devshell fingerprint is invalid: {error}"),
        )),
    })
}

fn base_environment_from_configuration(
    environment: &OwnedEnvironment,
) -> Result<EnvironmentSnapshot, StartupFailure> {
    let operation = "read base environment configuration";
    let value = environment
        .required(OwnedVariable::BaseEnvironment)
        .map_err(|failure| StartupFailure {
            operation,
            cause: StartupCause::Presence(failure),
        })?;
    EnvironmentSnapshot::decode(value).map_err(|error| StartupFailure {
        operation,
        cause: StartupCause::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("base environment snapshot is invalid: {error}"),
        )),
    })
}

struct RefreshRuntime {
    loaded_fingerprint: MoatDevShellFingerprint,
    base_environment: EnvironmentSnapshot,
    project_root: PathBuf,
    reaper: Arc<ProcessReaper>,
    reconcile: Mutex<()>,
}

impl RefreshRuntime {
    fn fingerprint_is_current(&self, desired: &MoatDevShellFingerprint) -> bool {
        matches!(
            (&self.loaded_fingerprint, desired),
            (
                MoatDevShellFingerprint::Active(loaded),
                MoatDevShellFingerprint::Active(desired)
            ) if loaded == desired
        )
    }

    fn prepare_cache(&self) -> Result<(), ControlFailure> {
        let launcher = sibling_launcher_path();
        let program = launcher.to_string_lossy().into_owned();
        let launcher_display = quote(&program);
        let mut command = Command::new(&launcher);
        command
            .arg(CACHE_PREPARATION_ARG)
            .arg(&self.project_root)
            .current_dir(&self.project_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        self.base_environment.apply_cleared(&mut command);
        let (mut child, status_receiver) =
            self.reaper
                .spawn(&mut command)
                .map_err(|error| ControlFailure::Detail {
                    message: format!("cannot run {launcher_display}: {error}"),
                })?;
        let stderr = child.stderr.take();
        drop(child);
        let reader = thread::Builder::new()
            .name("moat-refresh-launcher-stderr".to_owned())
            .spawn(move || read_launcher_stderr(stderr));
        let reader = reader.ok();
        let status = status_receiver.recv().map_err(|_| ControlFailure::Detail {
            message: format!("process reaper stopped before {launcher_display} exited"),
        })?;
        let stderr = reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        if status.success() {
            return Ok(());
        }
        let Some(status) = status
            .code()
            .map(ControlCommandStatus::Exited)
            .or_else(|| status.signal().map(ControlCommandStatus::Signaled))
        else {
            return Err(ControlFailure::Detail {
                message: format!("{launcher_display} ended unsuccessfully"),
            });
        };
        Err(ControlFailure::Command {
            program,
            status,
            stderr,
        })
    }
}

fn sibling_launcher_path() -> PathBuf {
    if let Some(argument_zero) = env::args_os().next() {
        let path = PathBuf::from(&argument_zero);
        if path.is_absolute()
            || path
                .parent()
                .is_some_and(|parent| !parent.as_os_str().is_empty())
        {
            return path.with_file_name("moat-launcher");
        }
    }
    env::current_exe().map_or_else(
        |_| PathBuf::from("/bin/moat-launcher"),
        |path| path.with_file_name("moat-launcher"),
    )
}

fn read_launcher_stderr(stderr: Option<std::process::ChildStderr>) -> Vec<u8> {
    let Some(mut stderr) = stderr else {
        return Vec::new();
    };
    let mut captured = Vec::new();
    let _ = stderr.read_to_end(&mut captured);
    captured
}

fn wake_refresh_accepted() {
    REFRESH_ACCEPTED.store(true, Ordering::SeqCst);
    forwarding::notify_signal_pipe(SHUTDOWN_SIGNAL_WAKE_FD.load(Ordering::SeqCst), 2);
}

fn refresh_accepted() -> bool {
    REFRESH_ACCEPTED.load(Ordering::SeqCst)
}

fn refresh_draining() -> bool {
    REFRESH_DRAINING.load(Ordering::SeqCst)
}

fn exec_sibling_launcher(runtime: &RefreshRuntime) {
    let launcher = sibling_launcher_path();
    let mut command = Command::new(&launcher);
    command.current_dir(&runtime.project_root);
    runtime.base_environment.apply_cleared(&mut command);
    let error = command.exec();
    log(
        LogLevel::Error,
        None,
        format_args!(
            "failed to exec sibling moat-launcher {}: {}",
            log_path(&launcher),
            log_text(&error.to_string())
        ),
    );
}

fn log_level_from_configuration(
    environment: &OwnedEnvironment,
) -> Result<LogLevel, StartupFailure> {
    let operation = "read log level configuration";
    let invalid = || StartupFailure {
        operation,
        cause: StartupCause::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            LogLevel::invalid_configuration_message(),
        )),
    };
    let value = environment
        .default_when_unset(OwnedVariable::LogLevel, OsStr::new(LogLevel::Info.as_str()))
        .map_err(|_| StartupFailure {
            operation,
            cause: StartupCause::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "logLevel is empty; expected one of {}",
                    LogLevel::ACCEPTED_VALUES
                ),
            )),
        })?;
    LogLevel::parse(value.as_os_str().as_bytes()).ok_or_else(invalid)
}

fn probe_timeout_from_configuration(
    environment: &OwnedEnvironment,
) -> Result<Option<Duration>, StartupFailure> {
    let operation = "read probe timeout configuration";
    let value = environment
        .default_when_unset(
            OwnedVariable::ProbeTimeout,
            OsStr::new(DEFAULT_PROBE_TIMEOUT_SECONDS),
        )
        .map_err(|failure| StartupFailure {
            operation,
            cause: StartupCause::Presence(failure),
        })?;
    parse_probe_timeout(value.as_os_str()).map_err(|cause| StartupFailure {
        operation,
        cause: StartupCause::Io(cause),
    })
}

fn parse_probe_timeout(value: &OsStr) -> io::Result<Option<Duration>> {
    let bytes = value.as_bytes();
    let parse_error = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid probe timeout: expected a non-negative integer number of seconds",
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

enum ServeOutcome {
    Signal(i32),
    RefreshAccepted,
}

fn serve(
    listener: &UnixListener,
    reaper: &Arc<ProcessReaper>,
    registry: &Arc<CommandRegistry>,
    runtime: &Arc<RefreshRuntime>,
    signals: &mut ShutdownSignals,
    probe_timeout: Option<Duration>,
) -> io::Result<ServeOutcome> {
    let listener_fd = listener.as_raw_fd();
    let signal_fd = signals.poll_fd();
    loop {
        if let Some(signal) = received_shutdown_signal() {
            return Ok(ServeOutcome::Signal(signal));
        }
        if refresh_accepted() {
            return Ok(ServeOutcome::RefreshAccepted);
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
                return Ok(ServeOutcome::Signal(signal));
            }
            if refresh_accepted() {
                return Ok(ServeOutcome::RefreshAccepted);
            }
        }
        if poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            loop {
                if let Some(signal) = received_shutdown_signal() {
                    return Ok(ServeOutcome::Signal(signal));
                }
                if refresh_accepted() {
                    return Ok(ServeOutcome::RefreshAccepted);
                }
                match listener.accept() {
                    Ok((stream, _address)) => {
                        if refresh_accepted() {
                            drop(stream);
                            return Ok(ServeOutcome::RefreshAccepted);
                        }
                        if refresh_draining() {
                            drop(stream);
                            continue;
                        }
                        if let Err(error) = spawn_connection(
                            stream,
                            Arc::clone(reaper),
                            Arc::clone(registry),
                            Arc::clone(runtime),
                            probe_timeout,
                        ) {
                            log(
                                LogLevel::Error,
                                None,
                                format_args!(
                                    "failed to start connection handler: {}",
                                    log_text(&error.to_string())
                                ),
                            );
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
        Err(error) => log(
            LogLevel::Error,
            None,
            format_args!(
                "failed to remove command socket {}: {}",
                log_path(socket_path),
                log_text(&error.to_string())
            ),
        ),
    }
}

fn shutdown_commands(registry: &Arc<CommandRegistry>, signal: i32) {
    let commands = registry.begin_shutdown(signal);
    for command in &commands {
        match signal_process_group(command.pgid, signal) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => {
                command.mark_shutdown_signal_failed(error.to_string());
            }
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
                log(
                    LogLevel::Error,
                    Some(command.id),
                    format_args!(
                        "failed to start shutdown cleanup: {}",
                        log_text(&error.to_string())
                    ),
                );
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
    commands: HashMap<CommandId, Arc<ActiveCommand>>,
    reporting_outcomes: HashSet<CommandId>,
    shutting_down: Option<i32>,
}

struct ActiveCommand {
    id: CommandId,
    pgid: u32,
    cleanup: Mutex<()>,
    shutdown_signal: AtomicI32,
    shutdown_signal_failure: Mutex<Option<String>>,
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
                reporting_outcomes: HashSet::new(),
                shutting_down: None,
            }),
            empty: Condvar::new(),
        }
    }

    fn stop_accepting(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.shutting_down.get_or_insert(libc::SIGTERM);
    }

    fn accept_command(&self) -> Option<CommandId> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shutting_down.is_some() {
            return None;
        }
        let id = CommandId(state.next_id);
        state.next_id = state.next_id.wrapping_add(1);
        Some(id)
    }

    fn spawn(
        &self,
        id: CommandId,
        reaper: &ProcessReaper,
        command: &mut Command,
    ) -> io::Result<Option<SpawnedCommand>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.shutting_down.is_some() {
            return Ok(None);
        }
        let (child, status_receiver) = reaper.spawn(command)?;
        let active = Arc::new(ActiveCommand {
            id,
            pgid: child.id(),
            cleanup: Mutex::new(()),
            shutdown_signal: AtomicI32::new(0),
            shutdown_signal_failure: Mutex::new(None),
        });
        state.commands.insert(id, Arc::clone(&active));
        Ok(Some(SpawnedCommand {
            child,
            status_receiver,
            active,
        }))
    }

    fn finish_cleanup(&self, command: &ActiveCommand) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.commands.remove(&command.id).is_some() {
            state.reporting_outcomes.insert(command.id);
        }
    }

    fn finish_reporting(&self, command: &ActiveCommand) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reporting_outcomes.remove(&command.id);
        if state.commands.is_empty() && state.reporting_outcomes.is_empty() {
            self.empty.notify_all();
        }
    }

    fn begin_shutdown(&self, signal: i32) -> Vec<Arc<ActiveCommand>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.shutting_down.get_or_insert(signal);
        let commands: Vec<Arc<ActiveCommand>> = state.commands.values().map(Arc::clone).collect();
        for command in &commands {
            let _ = command.shutdown_signal.compare_exchange(
                0,
                signal,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        commands
    }

    fn wait_until_empty(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.commands.is_empty() || !state.reporting_outcomes.is_empty() {
            state = self
                .empty
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl ActiveCommand {
    fn mark_shutdown_signal_failed(&self, cause: String) {
        let mut failure = self
            .shutdown_signal_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if failure.is_none() {
            *failure = Some(cause);
        }
    }

    fn take_shutdown_signal_failure(&self) -> Option<String> {
        self.shutdown_signal_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn shutdown_signal(&self) -> Option<i32> {
        let signal = self.shutdown_signal.load(Ordering::Acquire);
        (signal != 0).then_some(signal)
    }

    fn terminate(&self) {
        let mut events = Vec::new();
        {
            let _guard = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
            terminate_process_group(self.pgid, self.id, &mut events);
        }
        emit_log_entries(events);
    }

    fn cleanup_after_shutdown(&self, signal: i32) {
        let mut events = Vec::new();
        let failure = self.take_shutdown_signal_failure();
        {
            let _guard = self.cleanup.lock().unwrap_or_else(PoisonError::into_inner);
            if signal == libc::SIGTERM {
                if let Some(cause) = failure {
                    escalate_after_failed_shutdown_signal(
                        self.pgid,
                        self.id,
                        signal,
                        &cause,
                        &mut events,
                    );
                } else {
                    escalate_process_group(self.pgid, self.id, &mut events);
                }
            } else if let Some(cause) = failure {
                if wait_for_process_group_exit(self.pgid, FORWARDED_SIGNAL_GRACE) {
                    events.push(LogEntry::new(
                        LogLevel::Error,
                        Some(self.id),
                        format!(
                            "failed to forward signal {signal} to process group {}: {}; process group exited",
                            self.pgid,
                            log_text(&cause)
                        ),
                    ));
                } else {
                    events.push(LogEntry::new(
                        LogLevel::Error,
                        Some(self.id),
                        format!(
                            "failed to forward signal {signal} to process group {}: {}",
                            self.pgid,
                            log_text(&cause)
                        ),
                    ));
                    terminate_process_group(self.pgid, self.id, &mut events);
                }
            } else if !wait_for_process_group_exit(self.pgid, FORWARDED_SIGNAL_GRACE) {
                terminate_process_group(self.pgid, self.id, &mut events);
            }
        }
        emit_log_entries(events);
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
        log(
            LogLevel::Error,
            None,
            format_args!(
                "child reaper stopped after failing to reap child process: {}",
                log_text(&error.to_string())
            ),
        );
        return;
    }
}

fn spawn_connection(
    stream: UnixStream,
    reaper: Arc<ProcessReaper>,
    registry: Arc<CommandRegistry>,
    runtime: Arc<RefreshRuntime>,
    probe_timeout: Option<Duration>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("moat-connection".to_owned())
        .spawn(move || handle_connection(stream, &reaper, &registry, &runtime, probe_timeout))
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
    runtime: &RefreshRuntime,
    probe_timeout: Option<Duration>,
) {
    let request_deadline = Instant::now() + HANDSHAKE_READ_TIMEOUT;
    let write_stream = match stream.try_clone() {
        Ok(write_stream) => write_stream,
        Err(error) => {
            log(
                LogLevel::Warning,
                None,
                format_args!(
                    "rejected connection: failed to prepare connection: {}",
                    log_text(&error.to_string())
                ),
            );
            return;
        }
    };
    let writer = Arc::new(ServerFrameWriter::new(write_stream));
    if !perform_handshake(&mut stream, &writer, request_deadline) {
        return;
    }

    let read_result = {
        let mut request_reader = DeadlineReader::new(&mut stream, request_deadline);
        protocol::read_client_frame_with_context(&mut request_reader)
    };
    let frame = match read_result {
        Ok(Some(frame)) => frame,
        Ok(None) => return,
        Err(FrameReadError::Framing(error)) => {
            if is_read_timeout(&error) {
                log(
                    LogLevel::Warning,
                    None,
                    format_args!(
                        "rejected connection: read timed out waiting for command or control request frame"
                    ),
                );
            } else {
                log_rejected_protocol_error(&error);
            }
            return;
        }
        Err(FrameReadError::InvalidFrame { kind, error }) => {
            if matches!(kind, FrameKind::Command | FrameKind::ControlRequest) {
                log_rejected_protocol_error(&error);
            } else {
                log(
                    LogLevel::Warning,
                    None,
                    format_args!(
                        "rejected connection: malformed frame: expected command or control request frame"
                    ),
                );
            }
            return;
        }
    };
    match frame {
        ClientFrame::Command(command) => {
            if let Err(error) = stream.set_read_timeout(None) {
                log(
                    LogLevel::Warning,
                    None,
                    format_args!(
                        "rejected connection: failed to clear connection read timeout: {}",
                        log_text(&error.to_string())
                    ),
                );
                return;
            }
            execute_forwarded_command(stream, &writer, &command, reaper, registry, probe_timeout);
        }
        ClientFrame::ControlRequest(request) => {
            handle_control_request(&writer, &request, runtime, registry);
        }
        _ => {
            log(
                LogLevel::Warning,
                None,
                format_args!(
                    "rejected connection: malformed frame: expected command or control request frame"
                ),
            );
        }
    }
}

fn handle_control_request(
    writer: &ServerFrameWriter<UnixStream>,
    request: &ControlRequestFrame,
    runtime: &RefreshRuntime,
    registry: &CommandRegistry,
) {
    let _guard = runtime
        .reconcile
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if refresh_accepted() {
        send_control_failure(
            writer,
            ControlFailure::Detail {
                message: "moat devshell environment refresh is already accepted".to_owned(),
            },
        );
        return;
    }
    if runtime.fingerprint_is_current(&request.desired_fingerprint) {
        let _ = writer.send(&ServerFrame::ControlResponse(ControlOutcome::Current));
        return;
    }
    match runtime.prepare_cache() {
        Ok(()) => {
            log(
                LogLevel::Info,
                None,
                format_args!("accepted moat devshell environment refresh"),
            );
            registry.stop_accepting();
            REFRESH_DRAINING.store(true, Ordering::SeqCst);
            let _ = writer.send(&ServerFrame::ControlResponse(
                ControlOutcome::RefreshAccepted,
            ));
            wake_refresh_accepted();
        }
        Err(failure) => {
            log(
                LogLevel::Error,
                None,
                format_args!(
                    "failed to refresh moat devshell environment: {}",
                    log_control_failure(&failure)
                ),
            );
            send_control_failure(writer, failure);
        }
    }
}

fn log_control_failure(failure: &ControlFailure) -> String {
    match failure {
        ControlFailure::Detail { message } => log_text(message),
        ControlFailure::Command {
            program,
            status,
            stderr: _,
        } => {
            let outcome = match status {
                ControlCommandStatus::Exited(code) => format!("exited with status {code}"),
                ControlCommandStatus::Signaled(signal) => {
                    format!("terminated by signal {signal}")
                }
            };
            format!("{} {outcome}", log_quoted(program.as_bytes()))
        }
    }
}

fn send_control_failure(writer: &ServerFrameWriter<UnixStream>, failure: ControlFailure) {
    let _ = writer.send(&ServerFrame::ControlResponse(ControlOutcome::Failed(
        failure,
    )));
}

fn log_rejected_protocol_error(error: &ProtocolError) {
    log(
        LogLevel::Warning,
        None,
        format_args!(
            "rejected connection: {}",
            log_text(&safe_protocol_error(error))
        ),
    );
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
    writer: &ServerFrameWriter<UnixStream>,
    deadline: Instant,
) -> bool {
    let read_result = {
        let mut reader = DeadlineReader::new(stream, deadline);
        protocol::read_client_frame_with_context(&mut reader)
    };
    let frame = match read_result {
        Ok(Some(frame)) => frame,
        Ok(None) => return false,
        Err(FrameReadError::Framing(error)) => {
            if is_read_timeout(&error) {
                log(
                    LogLevel::Warning,
                    None,
                    format_args!(
                        "rejected connection: read timed out waiting for client handshake"
                    ),
                );
            } else {
                log_rejected_protocol_error(&error);
            }
            return false;
        }
        Err(FrameReadError::InvalidFrame { kind, error }) => {
            if kind == FrameKind::ClientHello {
                log_rejected_protocol_error(&error);
            } else {
                log(
                    LogLevel::Warning,
                    None,
                    format_args!(
                        "rejected connection: malformed frame: expected client magic/version frame"
                    ),
                );
            }
            return false;
        }
    };
    let ClientFrame::Hello {
        version: client_version,
    } = frame
    else {
        log(
            LogLevel::Warning,
            None,
            format_args!(
                "rejected connection: malformed frame: expected client magic/version frame"
            ),
        );
        return false;
    };
    if client_version != protocol::PROTOCOL_VERSION {
        let _ = writer.send(&ServerFrame::Hello {
            version: protocol::PROTOCOL_VERSION,
        });
        log(
            LogLevel::Warning,
            None,
            format_args!(
                "rejected connection: client protocol version {client_version} does not match server version {}",
                protocol::PROTOCOL_VERSION
            ),
        );
        return false;
    }
    if let Err(error) = writer.send(&ServerFrame::Hello {
        version: protocol::PROTOCOL_VERSION,
    }) {
        log(
            LogLevel::Warning,
            None,
            format_args!(
                "rejected connection: failed to send server hello: {}",
                log_text(&error.to_string())
            ),
        );
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeAction {
    Wait,
    SendProbe,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Termination {
    Disconnected { detail: Option<String> },
    InvalidClientTraffic(String),
    InternalFailure(String),
}

struct ConnectionState {
    activity: Mutex<ActivityState>,
    termination: Mutex<Option<Termination>>,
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
            termination: Mutex::new(None),
        }
    }

    fn record_frame(&self) {
        let mut state = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        state.last_activity = Instant::now();
        state.probe_outstanding = false;
    }

    fn set_termination(&self, termination: Termination) {
        let mut state = self
            .termination
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.is_none() {
            *state = Some(termination);
        }
    }

    fn termination(&self) -> Option<Termination> {
        self.termination
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn mark_disconnected(&self) {
        self.set_termination(Termination::Disconnected { detail: None });
    }

    fn probe_action(&self, timeout: Duration, now: Instant) -> ProbeAction {
        let mut state = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if now.saturating_duration_since(state.last_activity) < timeout {
            return ProbeAction::Wait;
        }
        if state.probe_outstanding {
            return ProbeAction::TimedOut;
        }
        state.probe_outstanding = true;
        state.last_activity = now;
        ProbeAction::SendProbe
    }
}

#[derive(Debug, Clone)]
enum CommandOutcome {
    Exited(ExitStatus),
    Disconnected { detail: Option<String> },
    InvalidClientTraffic(String),
    LivenessTimeout,
    InternalFailure(String),
    ReaperStopped,
}

impl CommandOutcome {
    fn from_termination(termination: Termination) -> Self {
        match termination {
            Termination::Disconnected { detail } => Self::Disconnected { detail },
            Termination::InvalidClientTraffic(reason) => Self::InvalidClientTraffic(reason),
            Termination::InternalFailure(detail) => Self::InternalFailure(detail),
        }
    }

    fn is_connection_broken(&self) -> bool {
        matches!(
            self,
            Self::Disconnected { .. }
                | Self::InvalidClientTraffic(_)
                | Self::LivenessTimeout
                | Self::InternalFailure(_)
        )
    }

    fn waits_for_reap(&self) -> bool {
        !matches!(self, Self::Exited(_) | Self::ReaperStopped)
    }
}

fn wait_for_session_end(
    status_receiver: &Receiver<ExitStatus>,
    writer: &ServerFrameWriter<UnixStream>,
    connection: &ConnectionState,
    probe_timeout: Option<Duration>,
) -> CommandOutcome {
    loop {
        if let Some(termination) = connection.termination() {
            return CommandOutcome::from_termination(termination);
        }
        if let Some(timeout) = probe_timeout {
            match connection.probe_action(timeout, Instant::now()) {
                ProbeAction::Wait => {}
                ProbeAction::SendProbe => {
                    if let Err(error) = writer.send(&ServerFrame::Probe) {
                        return CommandOutcome::Disconnected {
                            detail: Some(format!(
                                "failed to send liveness probe: {}",
                                safe_protocol_error(&error)
                            )),
                        };
                    }
                }
                ProbeAction::TimedOut => return CommandOutcome::LivenessTimeout,
            }
        }
        match status_receiver.recv_timeout(SESSION_POLL_INTERVAL) {
            Ok(status) => return CommandOutcome::Exited(status),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return CommandOutcome::ReaperStopped,
        }
    }
}

fn send_and_record_activity(
    writer: &ServerFrameWriter<UnixStream>,
    connection: &ConnectionState,
    send: impl FnOnce(&ServerFrameWriter<UnixStream>) -> Result<(), ProtocolError>,
) -> Result<(), ProtocolError> {
    let result = send(writer);
    if result.is_ok() {
        connection.record_frame();
    }
    result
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
}

fn log_accepted_command(command: &CommandFrame, command_id: CommandId) {
    let mut event = String::from("accepted");
    for argument in &command.argv {
        event.push(' ');
        event.push_str(&log_quoted(argument));
    }
    event.push_str(" in ");
    event.push_str(&log_quoted(&command.cwd));
    log(LogLevel::Info, Some(command_id), format_args!("{event}"));
}

fn log_start_failure(
    command_id: CommandId,
    mut level: LogLevel,
    detail: &str,
    reply_error: Option<&ProtocolError>,
) {
    let mut event = format!("failed to start: {detail}");
    if let Some(error) = reply_error {
        let _ = write!(
            event,
            "; failed to send error frame: {}",
            log_text(&safe_protocol_error(error))
        );
        if level == LogLevel::Info {
            level = LogLevel::Warning;
        }
    }
    log(level, Some(command_id), format_args!("{event}"));
}

fn send_child_io_start_failure(
    writer: &ServerFrameWriter<UnixStream>,
    operation: &str,
    error: &io::Error,
) -> (String, Option<ProtocolError>) {
    let message = error.to_string();
    let detail = format!("{operation}: {}", log_text(&message));
    let reply_error = send_forward_error(writer, ForwardErrorKind::Runtime, message);
    (detail, reply_error)
}

#[expect(
    clippy::too_many_lines,
    reason = "command execution validates cwd, spawns, forwards streams, probes liveness, cleans up, and reports outcome"
)]
fn execute_forwarded_command(
    stream: UnixStream,
    writer: &Arc<ServerFrameWriter<UnixStream>>,
    command: &CommandFrame,
    reaper: &ProcessReaper,
    registry: &CommandRegistry,
    probe_timeout: Option<Duration>,
) {
    let shutdown_stream = match stream.try_clone() {
        Ok(shutdown_stream) => shutdown_stream,
        Err(error) => {
            log(
                LogLevel::Warning,
                None,
                format_args!(
                    "rejected connection: failed to prepare connection shutdown: {}",
                    log_text(&error.to_string())
                ),
            );
            return;
        }
    };
    let Some(command_id) = registry.accept_command() else {
        log(
            LogLevel::Warning,
            None,
            format_args!("rejected connection: server is shutting down"),
        );
        let _ = send_forward_error(
            writer,
            ForwardErrorKind::Runtime,
            "server is shutting down".to_owned(),
        );
        return;
    };
    log_accepted_command(command, command_id);
    let cwd = Path::new(OsStr::from_bytes(&command.cwd));
    if let Err(error) = check_cwd(cwd) {
        let detail = format!(
            "cannot change directory to {}: {}",
            log_path(cwd),
            log_text(&error.to_string())
        );
        let reply_error = send_forward_error(writer, ForwardErrorKind::Chdir, error.to_string());
        log_start_failure(command_id, LogLevel::Info, &detail, reply_error.as_ref());
        return;
    }

    let mut child_command = build_child_command(command, cwd);
    let prepared = match if command.tty {
        child_io::prepare_pty(&mut child_command, command.initial_size)
    } else {
        child_io::prepare_pipe(&mut child_command)
    } {
        Ok(prepared) => prepared,
        Err(error) => {
            let message = error.to_string();
            let detail = if command.tty {
                format!("cannot prepare PTY: {}", log_text(&message))
            } else {
                format!("cannot prepare child I/O: {}", log_text(&message))
            };
            let reply_error = send_forward_error(writer, ForwardErrorKind::Runtime, message);
            log_start_failure(command_id, LogLevel::Error, &detail, reply_error.as_ref());
            return;
        }
    };
    let SpawnedCommand {
        mut child,
        status_receiver,
        active,
    } = match registry.spawn(command_id, reaper, &mut child_command) {
        Ok(Some(spawned)) => spawned,
        Ok(None) => {
            drop(child_command);
            let reply_error = send_forward_error(
                writer,
                ForwardErrorKind::Runtime,
                "server is shutting down".to_owned(),
            );
            log_start_failure(
                command_id,
                LogLevel::Warning,
                "server is shutting down",
                reply_error.as_ref(),
            );
            return;
        }
        Err(error) => {
            drop(child_command);
            let (kind, message) = classify_spawn_failure(cwd, &error);
            let detail = if kind == ForwardErrorKind::Chdir {
                format!(
                    "cannot change directory to {}: {}",
                    log_path(cwd),
                    log_text(&message)
                )
            } else {
                format!(
                    "cannot run {}: {}",
                    log_quoted(&command.argv[0]),
                    log_text(&message)
                )
            };
            let reply_error = send_forward_error(writer, kind, message);
            log_start_failure(command_id, LogLevel::Info, &detail, reply_error.as_ref());
            return;
        }
    };
    drop(child_command);

    let child_io = match prepared.attach(&mut child) {
        Ok(child_io) => child_io,
        Err(error) => {
            drop(child);
            active.terminate();
            let _ = status_receiver.recv();
            let (detail, reply_error) =
                send_child_io_start_failure(writer, "cannot attach child I/O", &error);
            registry.finish_cleanup(&active);
            log_start_failure(command_id, LogLevel::Error, &detail, reply_error.as_ref());
            registry.finish_reporting(&active);
            return;
        }
    };
    let ChildIoParts {
        input,
        outputs,
        control,
    } = child_io.parts();
    let child_pid = active.pgid;
    let stop = Arc::new(AtomicBool::new(false));
    let connection = Arc::new(ConnectionState::new());
    let output_credits = Arc::new(CreditWindow::new(protocol::INITIAL_CREDIT_BYTES));
    let input_allowance = Arc::new(CreditAllowance::new(protocol::INITIAL_CREDIT_BYTES));
    let mut output_threads = Vec::new();
    for output in outputs {
        if let Some(handle) = spawn_output_forwarder(
            output,
            Arc::clone(writer),
            Arc::clone(&connection),
            Arc::clone(&output_credits),
            Arc::clone(&stop),
            command_id,
        ) {
            output_threads.push(handle);
        }
    }
    let mut input = spawn_input_forwarding(
        stream,
        input,
        InputForwardingContext {
            writer: Arc::clone(writer),
            connection: Arc::clone(&connection),
            stop: Arc::clone(&stop),
            input_allowance,
            output_credits: Arc::clone(&output_credits),
            child_pid,
            command_id,
            tty: command.tty,
            control: Arc::clone(&control),
        },
    );
    drop(child);

    let outcome = wait_for_session_end(&status_receiver, writer, &connection, probe_timeout);
    active.terminate();
    stop.store(true, Ordering::Release);
    let connection_broken = outcome.is_connection_broken();
    let shutdown = active.shutdown_signal().is_some();
    if connection_broken {
        output_credits.close();
        let _ = shutdown_stream.shutdown(Shutdown::Both);
    }
    let credit_close_timer = if shutdown && !connection_broken {
        CloseOutputCreditsAtDrainDeadline::start(Arc::clone(&output_credits), command_id)
    } else {
        None
    };
    for handle in output_threads {
        let _ = handle.join();
    }
    if let Some(timer) = credit_close_timer {
        timer.finish();
    }
    output_credits.close();
    input.close_writer();
    control.close();
    if outcome.waits_for_reap() {
        let _ = status_receiver.recv();
    }

    let reply_error = send_command_result(writer, &outcome);
    input.close_reader(&shutdown_stream);
    let shutdown_signal = active.shutdown_signal();
    registry.finish_cleanup(&active);
    log_command_outcome(
        command_id,
        child_pid,
        &outcome,
        reply_error.as_ref(),
        shutdown_signal,
    );
    registry.finish_reporting(&active);
}

struct CloseOutputCreditsAtDrainDeadline {
    cancel: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl CloseOutputCreditsAtDrainDeadline {
    fn start(credits: Arc<CreditWindow>, command_id: CommandId) -> Option<Self> {
        let (cancel, receiver) = mpsc::channel();
        let fallback_credits = Arc::clone(&credits);
        let worker = thread::Builder::new()
            .name("moat-output-credit-close".to_owned())
            .spawn(move || {
                if matches!(
                    receiver.recv_timeout(POST_STOP_DRAIN_TIMEOUT),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    credits.close();
                }
            })
            .map_err(move |error| {
                log(
                    LogLevel::Error,
                    Some(command_id),
                    format_args!(
                        "failed to start output credit close timer: {}",
                        log_text(&error.to_string())
                    ),
                );
                fallback_credits.close();
            })
            .ok()?;
        Some(Self {
            cancel: Some(cancel),
            worker: Some(worker),
        })
    }

    fn finish(mut self) {
        drop(self.cancel.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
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

fn send_command_result(
    writer: &ServerFrameWriter<UnixStream>,
    outcome: &CommandOutcome,
) -> Option<ProtocolError> {
    match outcome {
        CommandOutcome::Exited(status) => {
            let exit_frame = exit_status_frame(*status);
            writer.send(&ServerFrame::ExitStatus(exit_frame)).err()
        }
        CommandOutcome::ReaperStopped => send_forward_error(
            writer,
            ForwardErrorKind::Runtime,
            "process reaper stopped".to_owned(),
        ),
        CommandOutcome::Disconnected { .. }
        | CommandOutcome::InvalidClientTraffic(_)
        | CommandOutcome::LivenessTimeout
        | CommandOutcome::InternalFailure(_) => None,
    }
}

fn log_command_outcome(
    command_id: CommandId,
    child_pid: u32,
    outcome: &CommandOutcome,
    reply_error: Option<&ProtocolError>,
    shutdown_signal: Option<i32>,
) {
    let (mut level, mut event) = match outcome {
        CommandOutcome::Exited(status) => {
            let event = match exit_status_frame(*status) {
                ExitStatusFrame::Code(code) => format!("exited with status {code}"),
                ExitStatusFrame::Signal(signal) => format!("terminated by signal {signal}"),
            };
            let event = match shutdown_signal {
                Some(signal) => format!("{event} during shutdown signal {signal}"),
                None => event,
            };
            (LogLevel::Info, event)
        }
        CommandOutcome::Disconnected { detail } => {
            let event = match detail {
                Some(detail) => format!(
                    "client disconnected; terminated process group {child_pid}: {}",
                    log_text(detail)
                ),
                None => format!("client disconnected; terminated process group {child_pid}"),
            };
            (LogLevel::Warning, event)
        }
        CommandOutcome::InvalidClientTraffic(reason) => (
            LogLevel::Warning,
            format!("{}; terminated process group {child_pid}", log_text(reason)),
        ),
        CommandOutcome::LivenessTimeout => (
            LogLevel::Warning,
            format!(
                "terminated after liveness timeout; client did not answer probe; terminated process group {child_pid}"
            ),
        ),
        CommandOutcome::InternalFailure(detail) => (
            LogLevel::Error,
            format!(
                "terminated after internal failure: {}; terminated process group {child_pid}",
                log_text(detail)
            ),
        ),
        CommandOutcome::ReaperStopped => (
            LogLevel::Error,
            "ended without exit status: child reaper stopped".to_owned(),
        ),
    };
    if let Some(error) = reply_error {
        let operation = match outcome {
            CommandOutcome::Exited(_) => "failed to send exit status",
            CommandOutcome::ReaperStopped => "failed to send error frame",
            _ => "failed to send result",
        };
        let _ = write!(
            event,
            "; {operation}: {}",
            log_text(&safe_protocol_error(error))
        );
        if level == LogLevel::Info {
            level = LogLevel::Warning;
        }
    }
    log(level, Some(command_id), format_args!("{event}"));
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

fn terminate_process_group(pgid: u32, command_id: CommandId, events: &mut Vec<LogEntry>) {
    match signal_process_group(pgid, libc::SIGTERM) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return,
        Err(error) => {
            let prefix = format!(
                "failed to signal process group {pgid} with SIGTERM: {}",
                log_text(&error.to_string())
            );
            kill_process_group_after_failed_term(pgid, command_id, &prefix, events);
            return;
        }
    }
    escalate_process_group(pgid, command_id, events);
}

fn escalate_process_group(pgid: u32, command_id: CommandId, events: &mut Vec<LogEntry>) {
    if wait_for_process_group_exit(pgid, GROUP_TERM_GRACE) {
        return;
    }
    match signal_process_group(pgid, libc::SIGKILL) {
        Ok(()) => {
            events.push(LogEntry::new(
                LogLevel::Warning,
                Some(command_id),
                format!("process group {pgid} did not exit after SIGTERM; sent SIGKILL"),
            ));
        }
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return,
        Err(error) => {
            events.push(LogEntry::new(
                LogLevel::Error,
                Some(command_id),
                format!(
                    "failed to signal process group {pgid} with SIGKILL: {}",
                    log_text(&error.to_string())
                ),
            ));
            return;
        }
    }
    wait_for_killed_process_group(pgid, command_id, events);
}

fn escalate_after_failed_shutdown_signal(
    pgid: u32,
    command_id: CommandId,
    signal: i32,
    cause: &str,
    events: &mut Vec<LogEntry>,
) {
    let prefix = format!(
        "failed to forward signal {signal} to process group {pgid}: {}",
        log_text(cause)
    );
    kill_process_group_after_failed_term(pgid, command_id, &prefix, events);
}

fn kill_process_group_after_failed_term(
    pgid: u32,
    command_id: CommandId,
    prefix: &str,
    events: &mut Vec<LogEntry>,
) {
    if wait_for_process_group_exit(pgid, GROUP_TERM_GRACE) {
        events.push(LogEntry::new(
            LogLevel::Error,
            Some(command_id),
            format!("{prefix}; process group exited"),
        ));
        return;
    }
    match signal_process_group(pgid, libc::SIGKILL) {
        Ok(()) => {
            events.push(LogEntry::new(
                LogLevel::Error,
                Some(command_id),
                format!("{prefix}; sent SIGKILL"),
            ));
        }
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
            events.push(LogEntry::new(
                LogLevel::Error,
                Some(command_id),
                format!("{prefix}; process group exited"),
            ));
            return;
        }
        Err(error) => {
            events.push(LogEntry::new(
                LogLevel::Error,
                Some(command_id),
                format!(
                    "{prefix}; failed to signal with SIGKILL: {}",
                    log_text(&error.to_string())
                ),
            ));
            return;
        }
    }
    wait_for_killed_process_group(pgid, command_id, events);
}

fn wait_for_killed_process_group(pgid: u32, command_id: CommandId, events: &mut Vec<LogEntry>) {
    if !wait_for_process_group_exit(pgid, GROUP_KILL_WAIT) {
        events.push(LogEntry::new(
            LogLevel::Error,
            Some(command_id),
            format!("process group {pgid} remained after SIGKILL"),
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
    let mut cleanup_logged = false;
    loop {
        let children = direct_child_processes(server_pid);
        if children.is_empty() {
            return;
        }
        if !cleanup_logged {
            let pids = children
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            log(
                LogLevel::Warning,
                None,
                format_args!("escaped descendant processes required server cleanup: {pids}"),
            );
            cleanup_logged = true;
        }
        for pid in &children {
            if term_signaled.insert(*pid)
                && let Err(error) = signal_process(*pid, libc::SIGTERM)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                log(
                    LogLevel::Error,
                    None,
                    format_args!(
                        "failed to signal escaped descendant process {pid} with SIGTERM: {}",
                        log_text(&error.to_string())
                    ),
                );
            }
        }
        if Instant::now() >= term_deadline {
            break;
        }
        thread::sleep(GROUP_POLL_INTERVAL);
    }
    let children = direct_child_processes(server_pid);
    if children.is_empty() {
        return;
    }
    let kill_deadline = Instant::now() + GROUP_KILL_WAIT;
    let mut kill_error_logged = HashSet::new();
    let mut escalation_logged = false;
    loop {
        let children = direct_child_processes(server_pid);
        if children.is_empty() {
            return;
        }
        for pid in &children {
            match signal_process(*pid, libc::SIGKILL) {
                Ok(()) => {
                    if !escalation_logged {
                        log(
                            LogLevel::Warning,
                            None,
                            format_args!(
                                "escaped descendant processes did not exit after SIGTERM; sent SIGKILL"
                            ),
                        );
                        escalation_logged = true;
                    }
                }
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => {
                    if kill_error_logged.insert(*pid) {
                        log(
                            LogLevel::Error,
                            None,
                            format_args!(
                                "failed to signal escaped descendant process {pid} with SIGKILL: {}",
                                log_text(&error.to_string())
                            ),
                        );
                    }
                }
            }
        }
        if Instant::now() >= kill_deadline {
            log(
                LogLevel::Error,
                None,
                format_args!("escaped descendant processes remained after SIGKILL"),
            );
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

fn send_forward_error(
    writer: &ServerFrameWriter<UnixStream>,
    kind: ForwardErrorKind,
    message: String,
) -> Option<ProtocolError> {
    let frame = ErrorFrame { kind, message };
    writer.send(&ServerFrame::Error(frame)).err()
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

fn send_output_data(
    writer: &ServerFrameWriter<UnixStream>,
    channel: ChildOutputKind,
    bytes: &[u8],
) -> Result<(), ProtocolError> {
    match channel {
        ChildOutputKind::Stdout | ChildOutputKind::Terminal => writer.send_stdout_data(bytes),
        ChildOutputKind::Stderr => writer.send_stderr_data(bytes),
    }
}

fn spawn_output_forwarder(
    mut output: Box<dyn ChildOutput>,
    writer: Arc<ServerFrameWriter<UnixStream>>,
    connection: Arc<ConnectionState>,
    credits: Arc<CreditWindow>,
    stop: Arc<AtomicBool>,
    command_id: CommandId,
) -> Option<JoinHandle<()>> {
    let channel = output.kind();
    let result = thread::Builder::new()
        .name(format!("moat-output-{}", channel.as_str()))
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
                    break;
                }
                let timeout = if stop_requested {
                    0
                } else {
                    OUTPUT_POLL_TIMEOUT
                };
                let bytes_read = match output.wait_readable(timeout) {
                    Ok(true) => match output.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(bytes_read) => bytes_read,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    },
                    Ok(false) => {
                        if stop_requested {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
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
                    if let Err(error) = send_and_record_activity(&writer, &connection, |writer| {
                        send_output_data(writer, channel, chunk)
                    }) {
                        credits.close();
                        connection.set_termination(Termination::Disconnected {
                            detail: Some(format!(
                                "failed to send output to client: {}",
                                safe_protocol_error(&error)
                            )),
                        });
                        connected = false;
                        break;
                    }
                    remaining = rest;
                }
                if let Some(deadline) = stop_deadline.as_mut() {
                    *deadline += forwarding_started.elapsed();
                }
            }
            output.close();
        });
    match result {
        Ok(handle) => Some(handle),
        Err(error) => {
            log(
                LogLevel::Error,
                Some(command_id),
                format_args!(
                    "failed to start output forwarding: {}",
                    log_text(&error.to_string())
                ),
            );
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
    writer: Arc<ServerFrameWriter<UnixStream>>,
    connection: Arc<ConnectionState>,
    stop: Arc<AtomicBool>,
    input_allowance: Arc<CreditAllowance>,
    output_credits: Arc<CreditWindow>,
    child_pid: u32,
    command_id: CommandId,
    tty: bool,
    control: Arc<dyn ChildIoControl>,
}

fn spawn_input_forwarding(
    stream: UnixStream,
    input: Box<dyn ChildInput>,
    context: InputForwardingContext,
) -> InputForwarding {
    let InputForwardingContext {
        writer,
        connection,
        stop,
        input_allowance,
        output_credits,
        child_pid,
        command_id,
        tty,
        control,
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
                run_stdin_writer(
                    input,
                    &queue,
                    &input_allowance,
                    &writer,
                    &connection,
                    &stop,
                    command_id,
                );
            })
            .map_err(|error| {
                log(
                    LogLevel::Error,
                    Some(command_id),
                    format_args!(
                        "failed to start stdin writer: {}",
                        log_text(&error.to_string())
                    ),
                );
            })
            .ok()
    };

    let reader_connection = Arc::clone(&connection);
    let reader_result = {
        let queue = Arc::clone(&queue);
        let reader_control = control;
        thread::Builder::new()
            .name("moat-command-stdin".to_owned())
            .spawn(move || {
                let mut stream = stream;
                run_input_reader(
                    &mut stream,
                    InputReaderContext {
                        queue: &queue,
                        input_allowance: &input_allowance,
                        output_credits: &output_credits,
                        connection: &reader_connection,
                        stop: &stop,
                        child_pid,
                        command_id,
                        tty,
                        control: &*reader_control,
                    },
                );
            })
    };
    let reader = match reader_result {
        Ok(handle) => Some(handle),
        Err(error) => {
            connection.set_termination(Termination::InternalFailure(format!(
                "failed to start stdin reader: {error}"
            )));
            None
        }
    };

    InputForwarding {
        queue,
        writer: writer_handle,
        reader,
    }
}

fn run_stdin_writer(
    mut input: Box<dyn ChildInput>,
    queue: &ByteQueue,
    allowance: &CreditAllowance,
    writer: &ServerFrameWriter<UnixStream>,
    connection: &ConnectionState,
    stop: &AtomicBool,
    command_id: CommandId,
) {
    if let Err(error) = input.configure() {
        log(
            LogLevel::Error,
            Some(command_id),
            format_args!(
                "failed to configure child stdin: {}",
                log_text(&error.to_string())
            ),
        );
        input.close();
    }
    loop {
        if stop.load(Ordering::Acquire) {
            input.close();
            return;
        }
        match queue.take() {
            None => {
                input.close();
                return;
            }
            Some(ByteQueueItem::Eof) => {
                if stop.load(Ordering::Acquire) {
                    input.close();
                } else {
                    input.finish(stop);
                }
                return;
            }
            Some(ByteQueueItem::Data(bytes)) => {
                let length = bytes.len();
                match input.write(&bytes, stop) {
                    InputWrite::Written => {}
                    InputWrite::Closed => input.close(),
                    InputWrite::Stopped => {
                        input.close();
                        return;
                    }
                }
                if stop.load(Ordering::Acquire) {
                    input.close();
                    return;
                }
                if let Some(grant) = allowance.consume(length) {
                    let _ = send_and_record_activity(writer, connection, |writer| {
                        writer.send(&ServerFrame::Credit(grant))
                    });
                }
            }
        }
    }
}

fn disconnect_connection(connection: &ConnectionState, output_credits: &CreditWindow) {
    connection.mark_disconnected();
    output_credits.close();
}

fn reject_client_frame(
    reason: String,
    connection: &ConnectionState,
    output_credits: &CreditWindow,
) {
    connection.set_termination(Termination::InvalidClientTraffic(reason));
    output_credits.close();
}

fn reject_protocol_frame(
    error: &ProtocolError,
    connection: &ConnectionState,
    output_credits: &CreditWindow,
) {
    reject_client_frame(
        format!(
            "rejected frame during command: {}",
            safe_protocol_error(error)
        ),
        connection,
        output_credits,
    );
}

#[derive(Clone, Copy)]
struct InputReaderContext<'a> {
    queue: &'a ByteQueue,
    input_allowance: &'a CreditAllowance,
    output_credits: &'a CreditWindow,
    connection: &'a ConnectionState,
    stop: &'a AtomicBool,
    child_pid: u32,
    command_id: CommandId,
    tty: bool,
    control: &'a dyn ChildIoControl,
}

fn run_input_reader(stream: &mut UnixStream, context: InputReaderContext<'_>) {
    let mut stdin_eof = false;
    loop {
        let read_result = protocol::read_client_frame_with_context(stream);
        let kind_rejection = read_result
            .as_ref()
            .err()
            .is_some_and(FrameReadError::is_frame_kind_rejection);
        let frame = match read_result {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if peer_closed_socket(stream) {
                    disconnect_connection(context.connection, context.output_credits);
                } else if !context.stop.load(Ordering::Acquire) {
                    context.queue.finish();
                }
                return;
            }
            Err(FrameReadError::Framing(ProtocolError::Io(error)))
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                disconnect_connection(context.connection, context.output_credits);
                return;
            }
            Err(FrameReadError::Framing(error)) => {
                if !context.stop.load(Ordering::Acquire) {
                    reject_protocol_frame(&error, context.connection, context.output_credits);
                }
                return;
            }
            Err(FrameReadError::InvalidFrame { kind, error }) => {
                if context.stop.load(Ordering::Acquire) {
                    continue;
                }
                context.connection.record_frame();
                if kind_rejection || matches!(kind, FrameKind::ClientHello | FrameKind::Command) {
                    reject_client_frame(
                        "rejected frame during command: malformed frame: unexpected frame kind"
                            .to_owned(),
                        context.connection,
                        context.output_credits,
                    );
                } else {
                    reject_protocol_frame(&error, context.connection, context.output_credits);
                }
                return;
            }
        };
        if !context.stop.load(Ordering::Acquire) {
            context.connection.record_frame();
        }
        if context.stop.load(Ordering::Acquire) {
            if let ClientFrame::Credit(credit) = frame {
                context.output_credits.grant(credit);
            }
            continue;
        }
        if !process_input_frame(frame, context, &mut stdin_eof) {
            return;
        }
    }
}

fn process_input_frame(
    frame: ClientFrame,
    context: InputReaderContext<'_>,
    stdin_eof: &mut bool,
) -> bool {
    match frame {
        ClientFrame::StdinData(bytes) => {
            if *stdin_eof {
                return true;
            }
            if let Err(error) = context.input_allowance.receive(bytes.len()) {
                reject_protocol_frame(&error, context.connection, context.output_credits);
                return false;
            }
            context.queue.push(&bytes);
        }
        ClientFrame::StdinEof => {
            *stdin_eof = true;
            context.queue.finish();
        }
        ClientFrame::Signal(signal) => {
            if context.tty && signal == libc::SIGWINCH {
                reject_client_frame(
                    "rejected frame during command: malformed frame: SIGWINCH signal frame is not valid in TTY mode"
                        .to_owned(),
                    context.connection,
                    context.output_credits,
                );
                return false;
            }
            relay_signal(signal, context.child_pid, context.command_id);
        }
        ClientFrame::WindowSize(size) => {
            if !context.tty {
                reject_client_frame(
                    "rejected frame during command: malformed frame: window size frame is not valid in byte-stream mode"
                        .to_owned(),
                    context.connection,
                    context.output_credits,
                );
                return false;
            }
            context.control.resize(size);
        }
        ClientFrame::Pong => {}
        ClientFrame::Credit(credit) => context.output_credits.grant(credit),
        ClientFrame::Hello { .. } | ClientFrame::Command(_) | ClientFrame::ControlRequest(_) => {
            reject_client_frame(
                "rejected frame during command: malformed frame: unexpected frame kind".to_owned(),
                context.connection,
                context.output_credits,
            );
            return false;
        }
    }
    true
}

fn relay_signal(signal: i32, child_pid: u32, command_id: CommandId) {
    match signal_process_group(child_pid, signal) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
        Err(error) => {
            log(
                LogLevel::Error,
                Some(command_id),
                format_args!(
                    "failed to signal process group {child_pid}: {}",
                    log_text(&error.to_string())
                ),
            );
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

const MAX_LOG_LINE_BYTES: usize = 4096;
const TRUNCATION_MARKER: &str = " ... [truncated]";

static LOG_THRESHOLD: OnceLock<LogLevel> = OnceLock::new();

fn configured_log_level() -> LogLevel {
    LOG_THRESHOLD.get().copied().unwrap_or(LogLevel::Info)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CommandId(u64);

impl fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

struct LogEntry {
    level: LogLevel,
    command_id: Option<CommandId>,
    event: String,
}

impl LogEntry {
    fn new(level: LogLevel, command_id: Option<CommandId>, event: String) -> Self {
        Self {
            level,
            command_id,
            event,
        }
    }
}

fn emit_log_entries(entries: Vec<LogEntry>) {
    for entry in entries {
        log(
            entry.level,
            entry.command_id,
            format_args!("{}", entry.event),
        );
    }
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log(level: LogLevel, command_id: Option<CommandId>, arguments: fmt::Arguments<'_>) {
    if !level.is_at_least(configured_log_level()) {
        return;
    }
    let event = format!("{arguments}");
    let _guard = LOG_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let timestamp = format_timestamp(SystemTime::now());
    let line = format_log_line(&timestamp, level, command_id, &event);
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(line.as_bytes());
}

fn format_log_line(
    timestamp: &str,
    level: LogLevel,
    command_id: Option<CommandId>,
    event: &str,
) -> String {
    let mut line = format!("{timestamp} {} moat-server:", level.message_label());
    if let Some(command_id) = command_id {
        let _ = write!(line, " command {command_id}:");
    }
    line.push(' ');
    let available = MAX_LOG_LINE_BYTES
        .saturating_sub(line.len())
        .saturating_sub(1);
    let event = truncate_log_event(event, available);
    line.push_str(&event);
    line.push('\n');
    line
}

fn truncate_log_event(event: &str, max_bytes: usize) -> String {
    if event.len() <= max_bytes {
        return event.to_owned();
    }
    let marker = TRUNCATION_MARKER;
    if max_bytes <= marker.len() {
        let mut end = max_bytes;
        while end > 0 && !event.is_char_boundary(end) {
            end -= 1;
        }
        return event[..end].to_owned();
    }
    let budget = max_bytes - marker.len();
    let mut end = budget;
    while end > 0 && !event.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::with_capacity(end + marker.len());
    truncated.push_str(&event[..end]);
    truncated.push_str(marker);
    truncated
}

fn format_timestamp(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let seconds_of_day = seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = year + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

fn log_path(path: &Path) -> String {
    log_quoted(path.as_os_str().as_bytes())
}

fn log_quoted(value: &[u8]) -> String {
    let quote = if value.contains(&b'\'') { '"' } else { '\'' };
    format!("{quote}{}{quote}", escape_log_bytes(value))
}

fn log_text(value: &str) -> String {
    escape_log_bytes(value.as_bytes())
}

fn escape_log_bytes(bytes: &[u8]) -> String {
    let mut escaped = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                for character in text.chars() {
                    push_escaped_char(&mut escaped, character);
                }
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if let Ok(text) = std::str::from_utf8(&rest[..valid]) {
                    for character in text.chars() {
                        push_escaped_char(&mut escaped, character);
                    }
                }
                let invalid_length = error.error_len().unwrap_or(rest.len() - valid);
                for byte in &rest[valid..valid + invalid_length] {
                    let _ = write!(escaped, "\\x{byte:02x}");
                }
                rest = &rest[valid + invalid_length..];
            }
        }
    }
    escaped
}

fn push_escaped_char(escaped: &mut String, character: char) {
    match character {
        '\\' => escaped.push_str("\\\\"),
        '\n' => escaped.push_str("\\n"),
        '\r' => escaped.push_str("\\r"),
        '\t' => escaped.push_str("\\t"),
        control if control.is_control() => {
            let _ = write!(escaped, "\\u{{{:x}}}", u32::from(control));
        }
        character => escaped.push(character),
    }
}

fn safe_protocol_error(error: &ProtocolError) -> String {
    match error {
        ProtocolError::Io(io_error) => format!("I/O error: {io_error}"),
        ProtocolError::Truncated => "truncated frame".to_owned(),
        ProtocolError::Oversized { limit, .. } => {
            format!("oversized frame (payload limit {limit} bytes)")
        }
        ProtocolError::Malformed(reason) => {
            format!("malformed frame: {}", safe_malformed_reason(reason))
        }
    }
}

fn safe_malformed_reason(reason: &str) -> String {
    if reason.starts_with("peer sent ") {
        return "peer exceeded granted stdin credit".to_owned();
    }
    if reason.starts_with("invalid signal number ") {
        return "invalid signal number".to_owned();
    }
    if reason.starts_with("unknown exit status kind ") {
        return "unknown exit status kind".to_owned();
    }
    if reason.starts_with("unknown error frame kind ") {
        return "unknown error frame kind".to_owned();
    }
    if let Some(field) = reason.strip_suffix(" is invalid")
        && let Some((field_name, _)) = field.split_once(" payload length ")
    {
        return format!("{field_name} payload length is invalid");
    }
    reason.to_owned()
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::{Duration, UNIX_EPOCH};

    use nix_moat::protocol::{ForwardErrorKind, ProtocolError};

    use super::{
        CommandId, LogLevel, MAX_LOG_LINE_BYTES, classify_spawn_failure, format_log_line,
        format_timestamp, log_quoted, log_text, safe_protocol_error,
    };

    #[test]
    fn timestamp_uses_utc_rfc3339_with_millisecond_precision() {
        let epoch = format_timestamp(UNIX_EPOCH);
        assert_eq!(
            epoch, "1970-01-01T00:00:00.000Z",
            "input: Unix epoch; expected UTC RFC 3339 timestamp; actual: {epoch:?}"
        );

        let time = UNIX_EPOCH + Duration::from_millis(1_767_323_045_123);
        let timestamp = format_timestamp(time);
        assert_eq!(
            timestamp, "2026-01-02T03:04:05.123Z",
            "input: 1767323045.123s since epoch; expected UTC RFC 3339 timestamp; actual: {timestamp:?}"
        );
    }

    #[test]
    fn log_line_uses_fixed_fields_and_command_id() {
        let line = format_log_line(
            "2026-01-02T03:04:05.123Z",
            LogLevel::Info,
            Some(CommandId(7)),
            "accepted 'tool' 'check' in '/project'",
        );
        assert_eq!(
            line,
            "2026-01-02T03:04:05.123Z INFO moat-server: command 7: accepted 'tool' 'check' in '/project'\n",
            "input: command line fields; expected fixed log line format; actual: {line:?}"
        );

        let server_line = format_log_line(
            "2026-01-02T03:04:05.123Z",
            LogLevel::Warning,
            None,
            "rejected connection: malformed frame",
        );
        assert_eq!(
            server_line,
            "2026-01-02T03:04:05.123Z WARNING moat-server: rejected connection: malformed frame\n",
            "input: server line fields; expected fixed log line format without command field; actual: {server_line:?}"
        );
    }

    #[test]
    fn log_values_quote_and_escape_untrusted_bytes() {
        let plain = log_quoted(b"two words");
        assert_eq!(
            plain, "'two words'",
            "input: value with spaces; expected single-quoted value; actual: {plain:?}"
        );

        let apostrophe = log_quoted(b"name's");
        assert_eq!(
            apostrophe, "\"name's\"",
            "input: value containing single quote; expected double-quoted value; actual: {apostrophe:?}"
        );

        let escaped = log_quoted(b"line\n\\\x1b\xff's");
        assert_eq!(
            escaped, r#""line\n\\\u{1b}\xff's""#,
            "input: control, escape, non-UTF-8 bytes and single quote; expected quoted escaped value; actual: {escaped:?}"
        );
        let text = log_text("bad\r\n\x07");
        assert_eq!(
            text, "bad\\r\\n\\u{7}",
            "input: error text with control characters; expected escaped single-line text; actual: {text:?}"
        );
    }

    #[test]
    fn log_line_truncates_detail_at_character_boundary_and_keeps_prefix() {
        let event = format!("opened {}", "é".repeat(3_000));
        let line = format_log_line(
            "2026-01-02T03:04:05.123Z",
            LogLevel::Warning,
            Some(CommandId(9)),
            &event,
        );
        assert!(
            line.len() <= MAX_LOG_LINE_BYTES,
            "input: oversized event; expected at most {MAX_LOG_LINE_BYTES} bytes; actual length: {}",
            line.len()
        );
        assert!(
            line.starts_with("2026-01-02T03:04:05.123Z WARNING moat-server: command 9: opened "),
            "input: oversized event; expected intact fixed fields and operation; actual: {line:?}"
        );
        assert!(
            line.ends_with(" ... [truncated]\n"),
            "input: oversized event; expected truncation marker; actual tail: {:?}",
            &line[line.len().saturating_sub(40)..]
        );
        assert!(
            std::str::from_utf8(line.as_bytes()).is_ok(),
            "input: multibyte oversized event; expected valid UTF-8 at character boundary; actual: {line:?}"
        );
    }

    #[test]
    fn protocol_error_descriptions_do_not_echo_wire_values() {
        let malformed = ProtocolError::Malformed("invalid signal number -5".to_owned());
        assert_eq!(
            safe_protocol_error(&malformed),
            "malformed frame: invalid signal number",
            "input: signal decode error containing wire value; expected sanitized reason"
        );

        let oversized = ProtocolError::Oversized {
            kind: 0x04,
            limit: 65_536,
        };
        let oversized_text = safe_protocol_error(&oversized);
        assert!(
            oversized_text.contains("oversized frame") && !oversized_text.contains("0x04"),
            "input: oversized frame kind from wire; expected frame kind omitted; actual: {oversized_text:?}"
        );

        let length =
            ProtocolError::Malformed("client hello version payload length 7 is invalid".to_owned());
        let length_text = safe_protocol_error(&length);
        assert_eq!(
            length_text, "malformed frame: client hello version payload length is invalid",
            "input: invalid payload length from wire; expected length omitted"
        );
    }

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
