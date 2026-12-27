//! Mode-specific child standard-I/O setup for `moat-server`.
//!
//! Preparation configures a command before the registry spawns it; attachment
//! takes the spawned child's endpoints and exposes input, output, EOF, resize,
//! and close behavior to the forwarded-command session.

use std::io::{self, Read};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use nix_moat::forwarding;

const STDIN_WRITE_POLL_TIMEOUT: libc::c_int = 25;

/// Terminal window size requested through the child-I/O seam.
#[expect(
    dead_code,
    reason = "window size is reserved for the future TTY resize seam"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSize {
    pub(crate) rows: u16,
    pub(crate) cols: u16,
}

/// Output stream produced by an attached child endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildOutputKind {
    /// The child's standard output stream.
    Stdout,
    /// The child's standard error stream.
    Stderr,
}

/// Outcome of writing queued input bytes to an attached child input endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputWrite {
    /// All requested bytes were written.
    Written,
    /// The child input endpoint is no longer writable.
    Closed,
    /// Forwarding stopped before all bytes were written.
    Stopped,
}

/// Child-I/O configuration prepared before the child is spawned.
pub(crate) struct PreparedChildIo {
    mode: ChildIoMode,
}

enum ChildIoMode {
    Pipes,
}

/// Attached child endpoints and their session controls.
pub(crate) struct ChildIo {
    input: Box<dyn ChildInput>,
    outputs: Vec<Box<dyn ChildOutput>>,
    control: Box<dyn ChildIoControl>,
}

/// Attached child endpoints split for the session's forwarding workers.
pub(crate) struct ChildIoParts {
    pub(crate) input: Box<dyn ChildInput>,
    pub(crate) outputs: Vec<Box<dyn ChildOutput>>,
    pub(crate) control: Box<dyn ChildIoControl>,
}

/// Input endpoint for a spawned child's standard input.
pub(crate) trait ChildInput: Send {
    /// Applies adapter-specific setup before writes begin.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when the input endpoint cannot be
    /// configured.
    fn configure(&mut self) -> io::Result<()>;

    /// Writes all of `bytes`, observing `stop` between partial writes.
    fn write(&mut self, bytes: &[u8], stop: &AtomicBool) -> InputWrite;

    /// Signals EOF to the child input endpoint.
    fn finish(&mut self);

    /// Closes the child input endpoint during teardown.
    fn close(&mut self);
}

/// Output endpoint for one child output stream.
pub(crate) trait ChildOutput: Send {
    /// Returns which child stream this endpoint carries.
    fn kind(&self) -> ChildOutputKind;

    /// Waits up to `timeout_ms` for bytes or EOF to become readable.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when polling fails.
    fn wait_readable(&mut self, timeout_ms: libc::c_int) -> io::Result<bool>;

    /// Reads bytes from the child output stream.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when reading fails.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>;

    /// Closes the child output endpoint.
    fn close(&mut self);
}

/// Controls that apply to the attached child I/O as a whole.
pub(crate) trait ChildIoControl: Send + Sync {
    /// Requests a child terminal resize; a no-op for pipes.
    #[expect(
        dead_code,
        reason = "resize is a no-op seam hook until TTY mode adds window-size frames"
    )]
    fn resize(&self, size: WindowSize);

    /// Closes adapter-wide child I/O resources during teardown.
    fn close(&self);
}

impl PreparedChildIo {
    /// Attaches the spawned child's endpoints to the prepared I/O adapter.
    ///
    /// # Errors
    ///
    /// Returns an error when the spawned child does not expose the endpoints
    /// expected by the prepared adapter.
    pub(crate) fn attach(self, child: &mut Child) -> io::Result<ChildIo> {
        match self.mode {
            ChildIoMode::Pipes => attach_pipes(child),
        }
    }
}

impl ChildIo {
    /// Splits the attached endpoints for the forwarding session.
    pub(crate) fn parts(self) -> ChildIoParts {
        ChildIoParts {
            input: self.input,
            outputs: self.outputs,
            control: self.control,
        }
    }
}

/// Configures piped standard streams and job-control signal reset before exec.
///
/// # Errors
///
/// Pipe preparation currently does not fail; the result leaves room for the
/// fallible allocation of a future terminal-backed adapter.
#[expect(
    clippy::unnecessary_wraps,
    reason = "preparation is fallible for a future PTY adapter even though pipes cannot fail"
)]
pub(crate) fn prepare_pipe(command: &mut Command) -> Result<PreparedChildIo, io::Error> {
    // SAFETY: the pre-exec closure runs between fork and exec and only calls
    // async-signal-safe libc signal-state functions without allocating.
    unsafe {
        command.pre_exec(reset_job_control_signals);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(PreparedChildIo {
        mode: ChildIoMode::Pipes,
    })
}

fn attach_pipes(child: &mut Child) -> io::Result<ChildIo> {
    let stdin = child.stdin.take().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "child stdin pipe is missing")
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "child stdout pipe is missing")
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "child stderr pipe is missing")
    })?;

    Ok(ChildIo {
        input: Box::new(PipeInput { stdin: Some(stdin) }),
        outputs: vec![
            Box::new(PipeOutput {
                pipe: Some(stdout),
                kind: ChildOutputKind::Stdout,
            }),
            Box::new(PipeOutput {
                pipe: Some(stderr),
                kind: ChildOutputKind::Stderr,
            }),
        ],
        control: Box::new(PipeControl),
    })
}

struct PipeInput {
    stdin: Option<ChildStdin>,
}

impl ChildInput for PipeInput {
    fn configure(&mut self) -> io::Result<()> {
        let Some(stdin) = self.stdin.as_ref() else {
            return Ok(());
        };
        set_nonblocking(stdin.as_raw_fd())
    }

    fn write(&mut self, bytes: &[u8], stop: &AtomicBool) -> InputWrite {
        let Some(stdin) = self.stdin.as_ref() else {
            return InputWrite::Closed;
        };
        write_stdin_all(stdin.as_raw_fd(), bytes, stop)
    }

    fn finish(&mut self) {
        self.stdin = None;
    }

    fn close(&mut self) {
        self.stdin = None;
    }
}

struct PipeOutput<R> {
    pipe: Option<R>,
    kind: ChildOutputKind,
}

impl<R: AsRawFd + Read + Send> ChildOutput for PipeOutput<R> {
    fn kind(&self) -> ChildOutputKind {
        self.kind
    }

    fn wait_readable(&mut self, timeout_ms: libc::c_int) -> io::Result<bool> {
        let Some(pipe) = self.pipe.as_ref() else {
            return Ok(false);
        };
        forwarding::poll_fd(pipe.as_raw_fd(), libc::POLLIN, timeout_ms).map(|revents| revents != 0)
    }

    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(pipe) = self.pipe.as_mut() else {
            return Ok(0);
        };
        pipe.read(buffer)
    }

    fn close(&mut self) {
        self.pipe = None;
    }
}

struct PipeControl;

impl ChildIoControl for PipeControl {
    fn resize(&self, _size: WindowSize) {}

    fn close(&self) {}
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

fn write_stdin_all(fd: RawFd, bytes: &[u8], stop: &AtomicBool) -> InputWrite {
    let mut offset = 0_usize;
    while offset < bytes.len() {
        if stop.load(Ordering::Acquire) {
            return InputWrite::Stopped;
        }
        let remaining = &bytes[offset..];
        // SAFETY: `fd` is the open child stdin pipe descriptor and `remaining`
        // is a valid byte slice for the length passed.
        let result = unsafe { libc::write(fd, remaining.as_ptr().cast(), remaining.len()) };
        if result > 0 {
            let Ok(written) = usize::try_from(result) else {
                return InputWrite::Closed;
            };
            offset += written;
            continue;
        }
        if result == 0 {
            return InputWrite::Closed;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                if forwarding::poll_fd(fd, libc::POLLOUT, STDIN_WRITE_POLL_TIMEOUT).is_err() {
                    return InputWrite::Closed;
                }
            }
            _ => return InputWrite::Closed,
        }
    }
    InputWrite::Written
}
