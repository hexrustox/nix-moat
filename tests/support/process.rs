//! Shared black-box test support for executing child processes.
//!
//! [`RunningChild`] owns one spawned direct child, drains its raw `stdout` and
//! `stderr` bytes concurrently by default, and guarantees cleanup on explicit
//! kill, timeout, and drop. [`ChildIo`] can redirect streams to preconfigured
//! `Stdio` handles for live file or device observation. The one-shot helpers
//! [`run_command`], [`run_command_with_timeout`], [`run_command_with_stdin`],
//! and [`run_command_with_stdin_timeout`] are thin wrappers over the same
//! handle so interactive and one-shot execution share pipe draining, deadlines,
//! and kill/reap behavior.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default relative deadline for bounded process waits.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const PIPE_POLL_INTERVAL_MILLIS: i32 = 5;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Raw standard input configuration for a spawned child.
#[derive(Debug)]
pub(crate) enum StdinInput {
    /// Connect the child's standard input to the null device.
    Null,
    /// Pipe these raw bytes to the child, then close its standard input.
    Bytes(Vec<u8>),
    /// Attach a preconfigured `Stdio` such as an opened file descriptor or the
    /// null device. Piped `Stdio` values are not fed by this handle.
    Stdio(Stdio),
}

/// Destination for a spawned child's standard output or standard error.
#[derive(Debug)]
pub(crate) enum OutputTarget {
    /// Pipe the stream and drain its raw bytes concurrently for waits.
    Capture,
    /// Attach a preconfigured `Stdio` such as a log file or the null device.
    /// Waits return empty bytes for redirected streams; tests observe the
    /// target directly while the child runs.
    Stdio(Stdio),
}

/// Input and output wiring for a spawned child.
#[derive(Debug)]
pub(crate) struct ChildIo {
    pub(crate) stdin: StdinInput,
    pub(crate) stdout: OutputTarget,
    pub(crate) stderr: OutputTarget,
}

impl ChildIo {
    /// Wires `stdin` while capturing raw `stdout` and `stderr` concurrently.
    pub(crate) fn captured(stdin: StdinInput) -> Self {
        Self {
            stdin,
            stdout: OutputTarget::Capture,
            stderr: OutputTarget::Capture,
        }
    }
}

struct CapturedPipe {
    bytes: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct StdinWriter {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<io::Result<()>>,
}

/// One spawned direct child with concurrently drained raw output pipes.
pub(crate) struct RunningChild {
    child: Option<Child>,
    pid: u32,
    command: String,
    stdout: Option<CapturedPipe>,
    stderr: Option<CapturedPipe>,
    stdin: Option<StdinWriter>,
}

impl fmt::Debug for RunningChild {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunningChild")
            .field("pid", &self.pid)
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

impl RunningChild {
    /// Spawns `command` with null stdin and piped raw `stdout` and `stderr`.
    ///
    /// # Panics
    ///
    /// Panics with `context`, the command argv, and the spawn error when the
    /// child cannot be spawned.
    pub(crate) fn spawn(command: &mut Command, context: &str) -> Self {
        Self::spawn_with_stdin(command, StdinInput::Null, context)
    }

    /// Spawns `command` with configurable stdin and piped raw `stdout` and `stderr`.
    ///
    /// # Panics
    ///
    /// Panics with `context`, the command argv, and the spawn error when the
    /// child cannot be spawned.
    pub(crate) fn spawn_with_stdin(
        command: &mut Command,
        stdin: StdinInput,
        context: &str,
    ) -> Self {
        Self::spawn_with_io(command, ChildIo::captured(stdin), context)
    }

    /// Spawns `command` with explicit standard stream wiring.
    ///
    /// Captured streams are drained concurrently; redirected streams write
    /// directly to their configured targets and waits return empty bytes for
    /// them.
    ///
    /// # Panics
    ///
    /// Panics with `context`, the command argv, and the spawn error when the
    /// child cannot be spawned.
    pub(crate) fn spawn_with_io(command: &mut Command, io: ChildIo, context: &str) -> Self {
        let description = command_description(command);
        let stdin_bytes = match io.stdin {
            StdinInput::Null => {
                command.stdin(Stdio::null());
                None
            }
            StdinInput::Bytes(bytes) => {
                command.stdin(Stdio::piped());
                Some(bytes)
            }
            StdinInput::Stdio(stdio) => {
                command.stdin(stdio);
                None
            }
        };
        let capture_stdout = match io.stdout {
            OutputTarget::Capture => {
                command.stdout(Stdio::piped());
                true
            }
            OutputTarget::Stdio(stdio) => {
                command.stdout(stdio);
                false
            }
        };
        let capture_stderr = match io.stderr {
            OutputTarget::Capture => {
                command.stderr(Stdio::piped());
                true
            }
            OutputTarget::Stdio(stdio) => {
                command.stderr(stdio);
                false
            }
        };
        let mut child = command.spawn().unwrap_or_else(|error| {
            panic!("{context}: failed to spawn command {description}: {error}")
        });
        let pid = child.id();
        let stdout = capture_stdout.then(|| {
            let pipe = child.stdout.take().unwrap_or_else(|| {
                panic!("{context}: spawned command {description} did not provide piped stdout")
            });
            spawn_pipe_reader(pipe)
        });
        let stderr = capture_stderr.then(|| {
            let pipe = child.stderr.take().unwrap_or_else(|| {
                panic!("{context}: spawned command {description} did not provide piped stderr")
            });
            spawn_pipe_reader(pipe)
        });
        let stdin = stdin_bytes.map(|bytes| {
            let child_stdin = child.stdin.take().unwrap_or_else(|| {
                panic!("{context}: spawned command {description} did not provide piped stdin")
            });
            spawn_stdin_writer(child_stdin, bytes)
        });
        Self {
            child: Some(child),
            pid,
            command: description,
            stdout,
            stderr,
            stdin,
        }
    }

    /// Returns the operating-system process ID of the direct child.
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Polls the child's exit status without blocking or panicking.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the operating system cannot report the child's
    /// status or when the direct child handle was already released by
    /// [`RunningChild::kill_and_reap`] or a completed wait.
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct child handle was already released",
            ));
        };
        child.try_wait()
    }

    /// Waits for the child with the default 30-second relative deadline.
    ///
    /// # Panics
    ///
    /// Panics with `context`, the command argv, status when available, and
    /// partial output when the child times out or cannot be polled.
    pub(crate) fn wait(self, context: &str) -> Output {
        self.wait_for(DEFAULT_TIMEOUT, context)
    }

    /// Waits for the child with a relative deadline and returns its final output.
    ///
    /// Output draining is bounded even if a descendant keeps captured pipes
    /// open; partial output collected before the drain grace expires is
    /// returned instead of waiting indefinitely for end-of-file.
    ///
    /// # Panics
    ///
    /// Panics with `context`, the command argv, status when available, and
    /// partial output when the child times out or cannot be polled. A timed-out
    /// direct child is killed and reaped before panicking.
    pub(crate) fn wait_for(mut self, timeout: Duration, context: &str) -> Output {
        let deadline = Instant::now() + timeout;
        let status = loop {
            match self.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    let status = self.kill_and_describe_status();
                    let stdout = join_captured_pipe(
                        self.stdout.take(),
                        context,
                        &self.command,
                        "stdout",
                        PIPE_DRAIN_GRACE,
                    );
                    let stderr = join_captured_pipe(
                        self.stderr.take(),
                        context,
                        &self.command,
                        "stderr",
                        PIPE_DRAIN_GRACE,
                    );
                    self.stop_stdin_writer();
                    let stdout = String::from_utf8_lossy(&stdout);
                    let stderr = String::from_utf8_lossy(&stderr);
                    panic!(
                        "{context}: failed to poll command {}: {error}; exit status after kill: {status}; partial stdout: {stdout:?}; partial stderr: {stderr:?}",
                        self.command
                    );
                }
            }
            if Instant::now() >= deadline {
                let status = self.kill_and_describe_status();
                let stdout = join_captured_pipe(
                    self.stdout.take(),
                    context,
                    &self.command,
                    "stdout",
                    PIPE_DRAIN_GRACE,
                );
                let stderr = join_captured_pipe(
                    self.stderr.take(),
                    context,
                    &self.command,
                    "stderr",
                    PIPE_DRAIN_GRACE,
                );
                self.stop_stdin_writer();
                let stdout = String::from_utf8_lossy(&stdout);
                let stderr = String::from_utf8_lossy(&stderr);
                panic!(
                    "{context}: command {} did not exit within {timeout:?}; exit status after kill: {status}; partial stdout: {stdout:?}; partial stderr: {stderr:?}",
                    self.command
                );
            }
            thread::sleep(POLL_INTERVAL);
        };
        self.child = None;
        let stdout = join_captured_pipe(
            self.stdout.take(),
            context,
            &self.command,
            "stdout",
            PIPE_DRAIN_GRACE,
        );
        let stderr = join_captured_pipe(
            self.stderr.take(),
            context,
            &self.command,
            "stderr",
            PIPE_DRAIN_GRACE,
        );
        self.finish_stdin_writer(context, PIPE_DRAIN_GRACE);
        Output {
            status,
            stdout,
            stderr,
        }
    }

    /// Kills the direct child, reaps it, and stops its pipe readers.
    pub(crate) fn kill(mut self) {
        self.cleanup();
    }

    /// Kills the direct child and reaps it, returning its wait status.
    ///
    /// Kill errors are ignored so the child can still be reaped. Output pipes
    /// remain owned by this handle until a wait or drop stops and joins them.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the direct child handle was already released
    /// or reaping the child fails.
    pub(crate) fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        let Some(mut child) = self.child.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct child handle was already released",
            ));
        };
        let _ = child.kill();
        child.wait()
    }

    fn kill_and_describe_status(&mut self) -> String {
        let Some(mut child) = self.child.take() else {
            return "unavailable: child handle already released".to_owned();
        };
        let kill_error = child.kill().err();
        let reap_result = child.wait();
        match (kill_error, reap_result) {
            (None, Ok(status)) => describe_exit_status(status),
            (Some(kill_error), Ok(status)) => {
                format!(
                    "{} (kill error: {kill_error})",
                    describe_exit_status(status)
                )
            }
            (None, Err(error)) => format!("unavailable: failed to reap child: {error}"),
            (Some(kill_error), Err(error)) => format!(
                "unavailable: failed to kill child: {kill_error}; failed to reap child: {error}"
            ),
        }
    }

    fn finish_stdin_writer(&mut self, context: &str, grace: Duration) {
        let Some(writer) = self.stdin.take() else {
            return;
        };
        wait_for_writer(&writer.handle, grace, || {
            writer.stop.store(true, Ordering::Relaxed);
        });
        let Ok(result) = writer.handle.join() else {
            panic!(
                "{context}: stdin writer for command {} panicked",
                self.command
            );
        };
        match result {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
            Err(error) => {
                panic!(
                    "{context}: failed to write stdin to command {}: {error}",
                    self.command
                );
            }
        }
    }

    fn stop_stdin_writer(&mut self) {
        let Some(writer) = self.stdin.take() else {
            return;
        };
        writer.stop.store(true, Ordering::Relaxed);
        let _ = writer.handle.join();
    }

    fn cleanup(&mut self) {
        let _ = self.kill_and_reap();
        for pipe in [self.stdout.take(), self.stderr.take()]
            .into_iter()
            .flatten()
        {
            let _ = finish_captured_pipe(pipe, Duration::ZERO);
        }
        self.stop_stdin_writer();
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Runs `command` to completion with null stdin and the default 30-second deadline.
///
/// # Panics
///
/// Panics with `context`, the command argv, status when available, and partial
/// output on spawn failure or timeout.
pub(crate) fn run_command(command: &mut Command, context: &str) -> Output {
    run_command_with_timeout(command, DEFAULT_TIMEOUT, context)
}

/// Runs `command` to completion with null stdin and a relative timeout override.
///
/// # Panics
///
/// Panics with `context`, the command argv, status when available, and partial
/// output on spawn failure or timeout.
pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    timeout: Duration,
    context: &str,
) -> Output {
    run_command_with_stdin_timeout(command, StdinInput::Null, timeout, context)
}

/// Runs `command` to completion with configurable stdin and the default
/// 30-second relative deadline.
///
/// # Panics
///
/// Panics with `context`, the command argv, status when available, and partial
/// output on spawn failure or timeout.
pub(crate) fn run_command_with_stdin(
    command: &mut Command,
    stdin: StdinInput,
    context: &str,
) -> Output {
    run_command_with_stdin_timeout(command, stdin, DEFAULT_TIMEOUT, context)
}

/// Runs `command` to completion with configurable stdin and a relative timeout
/// override.
///
/// # Panics
///
/// Panics with `context`, the command argv, status when available, and partial
/// output on spawn failure or timeout.
pub(crate) fn run_command_with_stdin_timeout(
    command: &mut Command,
    stdin: StdinInput,
    timeout: Duration,
    context: &str,
) -> Output {
    RunningChild::spawn_with_stdin(command, stdin, context).wait_for(timeout, context)
}

fn command_description(command: &Command) -> String {
    format!(
        "{:?} {:?}",
        command.get_program(),
        command.get_args().collect::<Vec<_>>()
    )
}

fn spawn_pipe_reader(pipe: impl Read + AsRawFd + Send + 'static) -> CapturedPipe {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let thread_bytes = Arc::clone(&bytes);
    let thread_stop = Arc::clone(&stop);
    let handle = thread::spawn(move || read_pipe_until_stopped(pipe, &thread_bytes, &thread_stop));
    CapturedPipe {
        bytes,
        stop,
        handle,
    }
}

fn read_pipe_until_stopped(
    mut pipe: impl Read + AsRawFd,
    bytes: &Mutex<Vec<u8>>,
    stop: &AtomicBool,
) {
    let fd = pipe.as_raw_fd();
    let _ = set_nonblocking(fd);
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match poll_fd(fd, libc::POLLIN, PIPE_POLL_INTERVAL_MILLIS) {
            Ok(false) => {}
            Ok(true) => match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    let mut collected = bytes.lock().unwrap_or_else(PoisonError::into_inner);
                    collected.extend_from_slice(&chunk[..count]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            },
            Err(_) => break,
        }
    }
}

fn spawn_stdin_writer(stdin: ChildStdin, bytes: Vec<u8>) -> StdinWriter {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = thread::spawn(move || write_stdin_until_stopped(stdin, &bytes, &thread_stop));
    StdinWriter { stop, handle }
}

fn write_stdin_until_stopped(
    mut stdin: ChildStdin,
    bytes: &[u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    let fd = stdin.as_raw_fd();
    let _ = set_nonblocking(fd);
    let mut offset = 0_usize;
    while offset < bytes.len() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !poll_fd(fd, libc::POLLOUT, PIPE_POLL_INTERVAL_MILLIS)? {
            continue;
        }
        match stdin.write(&bytes[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write stdin bytes",
                ));
            }
            Ok(count) => offset += count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
    stdin.flush()
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is an open descriptor owned by the pipe handle and
    // `F_GETFL` reads its status flags without further arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is an open descriptor and `flags` was returned by
    // `F_GETFL`; `F_SETFL` updates its status flags with `O_NONBLOCK`.
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn poll_fd(fd: RawFd, events: libc::c_short, timeout_millis: i32) -> io::Result<bool> {
    let mut poll_fd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: `poll_fd` is a valid single-entry pollfd array and the timeout
    // is non-negative.
    let result = unsafe { libc::poll(&raw mut poll_fd, 1, timeout_millis) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(result > 0
        && poll_fd.revents & (events | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}

fn wait_for_writer(handle: &JoinHandle<io::Result<()>>, grace: Duration, stop: impl FnOnce()) {
    let deadline = Instant::now() + grace;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(POLL_INTERVAL);
    }
    if !handle.is_finished() {
        stop();
    }
}

fn finish_captured_pipe(pipe: CapturedPipe, grace: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + grace;
    while !pipe.handle.is_finished() && Instant::now() < deadline {
        thread::sleep(POLL_INTERVAL);
    }
    if !pipe.handle.is_finished() {
        pipe.stop.store(true, Ordering::Relaxed);
    }
    let joined = pipe.handle.join().is_ok();
    let mut collected = pipe.bytes.lock().unwrap_or_else(PoisonError::into_inner);
    let bytes = std::mem::take(&mut *collected);
    joined.then_some(bytes)
}

fn join_captured_pipe(
    pipe: Option<CapturedPipe>,
    context: &str,
    command: &str,
    stream: &str,
    grace: Duration,
) -> Vec<u8> {
    let Some(pipe) = pipe else {
        // A missing reader handle means the stream was redirected to a
        // preconfigured `Stdio` target instead of captured.
        return Vec::new();
    };
    finish_captured_pipe(pipe, grace)
        .unwrap_or_else(|| panic!("{context}: {stream} reader for command {command} panicked"))
}

fn describe_exit_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => match status.signal() {
            Some(signal) => format!("terminated by signal {signal}"),
            None => format!("{status:?}"),
        },
    }
}
