//! Shared black-box test support for executing child processes.
//!
//! [`RunningChild`] owns one spawned direct child, drains its raw `stdout` and
//! `stderr` bytes concurrently, and guarantees cleanup on explicit kill, timeout,
//! and drop. The one-shot helpers [`run_command`], [`run_command_with_timeout`],
//! and [`run_command_with_stdin`] are thin wrappers over the same handle so
//! interactive and one-shot execution share pipe draining, deadlines, and
//! kill/reap behavior.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default relative deadline for bounded process waits.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Raw standard input configuration for a spawned child.
#[derive(Debug)]
pub(crate) enum StdinInput {
    /// Connect the child's standard input to the null device.
    Null,
    /// Pipe these raw bytes to the child, then close its standard input.
    Bytes(Vec<u8>),
}

/// One spawned direct child with concurrently drained raw output pipes.
pub(crate) struct RunningChild {
    child: Option<Child>,
    pid: u32,
    command: String,
    stdout: Option<JoinHandle<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    stdin: Option<JoinHandle<io::Result<()>>>,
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
        let description = command_description(command);
        let piped_stdin = matches!(stdin, StdinInput::Bytes(_));
        command
            .stdin(if piped_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap_or_else(|error| {
            panic!("{context}: failed to spawn command {description}: {error}")
        });
        let pid = child.id();
        let stdout = child.stdout.take().unwrap_or_else(|| {
            panic!("{context}: spawned command {description} did not provide piped stdout")
        });
        let stderr = child.stderr.take().unwrap_or_else(|| {
            panic!("{context}: spawned command {description} did not provide piped stderr")
        });
        let stdout = thread::spawn(move || read_pipe_to_end(stdout));
        let stderr = thread::spawn(move || read_pipe_to_end(stderr));
        let stdin = match stdin {
            StdinInput::Null => None,
            StdinInput::Bytes(bytes) => {
                let mut child_stdin = child.stdin.take().unwrap_or_else(|| {
                    panic!("{context}: spawned command {description} did not provide piped stdin")
                });
                Some(thread::spawn(move || -> io::Result<()> {
                    child_stdin.write_all(&bytes)?;
                    child_stdin.flush()
                }))
            }
        };
        Self {
            child: Some(child),
            pid,
            command: description,
            stdout: Some(stdout),
            stderr: Some(stderr),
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
    /// status.
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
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
                    panic!(
                        "{context}: failed to poll command {}: {error}",
                        self.command
                    );
                }
            }
            if Instant::now() >= deadline {
                let status = self.kill_and_describe_status();
                let stdout = join_pipe_reader(self.stdout.take(), context, &self.command, "stdout");
                let stderr = join_pipe_reader(self.stderr.take(), context, &self.command, "stderr");
                self.abandon_stdin_writer();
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
        let stdout = join_pipe_reader(self.stdout.take(), context, &self.command, "stdout");
        let stderr = join_pipe_reader(self.stderr.take(), context, &self.command, "stderr");
        self.finish_stdin_writer(context);
        Output {
            status,
            stdout,
            stderr,
        }
    }

    /// Kills the direct child, reaps it, and joins its pipe readers.
    pub(crate) fn kill(mut self) {
        self.cleanup();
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

    fn finish_stdin_writer(&mut self, context: &str) {
        let Some(handle) = self.stdin.take() else {
            return;
        };
        let Ok(result) = handle.join() else {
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

    fn abandon_stdin_writer(&mut self) {
        if let Some(handle) = self.stdin.take() {
            let _ = handle.join();
        }
    }

    fn cleanup(&mut self) {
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
        self.abandon_stdin_writer();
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
    run_command_with_stdin(command, StdinInput::Null, DEFAULT_TIMEOUT, context)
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
    run_command_with_stdin(command, StdinInput::Null, timeout, context)
}

/// Runs `command` to completion with configurable stdin and a relative timeout.
///
/// # Panics
///
/// Panics with `context`, the command argv, status when available, and partial
/// output on spawn failure or timeout.
pub(crate) fn run_command_with_stdin(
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

fn read_pipe_to_end(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = pipe.read_to_end(&mut bytes);
    bytes
}

fn join_pipe_reader(
    handle: Option<JoinHandle<Vec<u8>>>,
    context: &str,
    command: &str,
    stream: &str,
) -> Vec<u8> {
    let Some(handle) = handle else {
        panic!("{context}: running command {command} is missing its {stream} reader");
    };
    let Ok(bytes) = handle.join() else {
        panic!("{context}: {stream} reader for command {command} panicked");
    };
    bytes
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
