//! Mode-specific child standard-I/O setup for `moat-server`.
//!
//! Preparation configures a command before the registry spawns it; attachment
//! takes the spawned child's endpoints and exposes input, output, EOF, resize,
//! and close behavior to the forwarded-command session.

use std::ffi::{CStr, CString};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use nix_moat::forwarding;
use nix_moat::protocol::WindowSize;

const STDIN_WRITE_POLL_TIMEOUT: libc::c_int = 25;

/// Output stream produced by an attached child endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildOutputKind {
    /// The child's standard output stream.
    Stdout,
    /// The child's standard error stream.
    Stderr,
    /// The merged terminal stream of a PTY-backed child, sent as server stdout.
    Terminal,
}

impl ChildOutputKind {
    /// Returns the stream name used in output forwarding thread names.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Terminal => "terminal",
        }
    }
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
    Pty(PtyPrepared),
}

struct PtyPrepared {
    master: OwnedFd,
    slave: OwnedFd,
}

/// Attached child endpoints and their session controls.
pub(crate) struct ChildIo {
    input: Box<dyn ChildInput>,
    outputs: Vec<Box<dyn ChildOutput>>,
    control: Arc<dyn ChildIoControl>,
}

/// Attached child endpoints split for the session's forwarding workers.
pub(crate) struct ChildIoParts {
    pub(crate) input: Box<dyn ChildInput>,
    pub(crate) outputs: Vec<Box<dyn ChildOutput>>,
    pub(crate) control: Arc<dyn ChildIoControl>,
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

    /// Signals EOF to the child input endpoint, observing `stop` while waiting
    /// for writability.
    fn finish(&mut self, stop: &AtomicBool);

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
            ChildIoMode::Pty(pty) => attach_pty(pty),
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

/// Configures piped standard streams and process-group isolation before exec.
///
/// # Errors
///
/// Pipe preparation currently does not fail; the result leaves room for the
/// fallible allocation of a PTY adapter with the same signature shape.
#[expect(
    clippy::unnecessary_wraps,
    reason = "preparation is fallible for the PTY adapter even though pipes cannot fail"
)]
pub(crate) fn prepare_pipe(command: &mut Command) -> Result<PreparedChildIo, io::Error> {
    command.process_group(0);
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

/// Allocates a PTY and configures its slave as the child's controlling terminal.
///
/// The initial window size is applied to the slave before the child is spawned
/// and the child starts a new session with the slave as standard input, output,
/// and error.
///
/// # Errors
///
/// Returns an operating-system error when the PTY cannot be allocated, its
/// initial window size cannot be applied, or its standard streams cannot be
/// prepared.
pub(crate) fn prepare_pty(
    command: &mut Command,
    initial_size: WindowSize,
) -> Result<PreparedChildIo, io::Error> {
    let master_raw = unsafe {
        // SAFETY: `posix_openpt` takes only flags and returns a new descriptor
        // or `-1`, with `O_CLOEXEC` keeping the master out of the child.
        libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC)
    };
    if master_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `posix_openpt` succeeded and returned a fresh owned descriptor.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    // SAFETY: `master` is an open pty master descriptor and `grantpt` only
    // updates its slave ownership/permissions.
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `master` is an open pty master descriptor and `unlockpt` only
    // unlocks its slave.
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let slave_path = pty_slave_path(master.as_raw_fd())?;
    // SAFETY: `slave_path` is a valid NUL-terminated path and `open` only
    // reads it; `O_CLOEXEC` keeps the parent slave descriptor out of the child
    // after exec.
    let slave_raw = unsafe {
        libc::open(
            slave_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `open` succeeded and returned a fresh owned descriptor.
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    if initial_size.rows != 0 || initial_size.cols != 0 {
        set_window_size(slave.as_raw_fd(), initial_size)?;
    }
    set_nonblocking(master.as_raw_fd())?;

    let stdin = duplicate_owned(slave.as_raw_fd())?;
    let stdout = duplicate_owned(slave.as_raw_fd())?;
    let stderr = duplicate_owned(slave.as_raw_fd())?;
    let slave_for_exec = slave.as_raw_fd();
    // SAFETY: the pre-exec closure runs between fork and exec, only calls
    // async-signal-safe libc process and terminal functions, and captures
    // only a raw descriptor number.
    unsafe {
        command.pre_exec(move || configure_pty_child(slave_for_exec));
    }
    // SAFETY: each duplicated descriptor is fresh and ownership transfers to
    // the corresponding `Stdio` value.
    command
        .stdin(unsafe { Stdio::from_raw_fd(stdin.into_raw_fd()) })
        // SAFETY: see above; `stdout` is a fresh owned descriptor.
        .stdout(unsafe { Stdio::from_raw_fd(stdout.into_raw_fd()) })
        // SAFETY: see above; `stderr` is a fresh owned descriptor.
        .stderr(unsafe { Stdio::from_raw_fd(stderr.into_raw_fd()) });
    Ok(PreparedChildIo {
        mode: ChildIoMode::Pty(PtyPrepared { master, slave }),
    })
}

fn pty_slave_path(master_fd: RawFd) -> io::Result<CString> {
    let mut buffer = [0; 128];
    // SAFETY: `master_fd` is an open pty master and `buffer` is a valid
    // writable buffer of the given length for `ptsname_r` to fill.
    let result = unsafe { libc::ptsname_r(master_fd, buffer.as_mut_ptr(), buffer.len()) };
    if result != 0 {
        let error = if result > 0 {
            io::Error::from_raw_os_error(result)
        } else {
            io::Error::last_os_error()
        };
        return Err(error);
    }
    // SAFETY: on success `ptsname_r` wrote a NUL-terminated path into `buffer`.
    let path = unsafe { CStr::from_ptr(buffer.as_ptr()) };
    Ok(path.to_owned())
}

fn duplicate_owned(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is an open descriptor and `F_DUPFD_CLOEXEC` returns a fresh
    // close-on-exec duplicate without mutating the original descriptor.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fcntl` succeeded and returned a fresh owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

fn set_window_size(fd: RawFd, size: WindowSize) -> io::Result<()> {
    let terminal_size = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `fd` is an open terminal descriptor and `terminal_size` is a
    // valid `winsize` for `TIOCSWINSZ` to read.
    let result = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &raw const terminal_size) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn configure_pty_child(slave_fd: RawFd) -> io::Result<()> {
    reset_job_control_signals()?;
    // SAFETY: `setsid` takes no arguments and creates a new session for the
    // forked child, making it the session leader and process-group leader.
    if unsafe { libc::setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `slave_fd` is the inherited pty slave descriptor and
    // `TIOCSCTTY` with argument zero makes it this new session's controlling
    // terminal.
    if unsafe { libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
        control: Arc::new(PipeControl),
    })
}

fn attach_pty(pty: PtyPrepared) -> io::Result<ChildIo> {
    let PtyPrepared { master, slave } = pty;
    drop(slave);
    let input_master = duplicate_owned(master.as_raw_fd())?;
    let output_master = duplicate_owned(master.as_raw_fd())?;
    Ok(ChildIo {
        input: Box::new(PtyInput {
            master: Some(input_master),
            eof_sent: false,
        }),
        outputs: vec![Box::new(PtyOutput {
            master: Some(output_master),
            kind: ChildOutputKind::Terminal,
        })],
        control: Arc::new(PtyControl {
            master: Mutex::new(Some(master)),
        }),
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

    fn finish(&mut self, _stop: &AtomicBool) {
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

struct PtyInput {
    master: Option<OwnedFd>,
    eof_sent: bool,
}

impl ChildInput for PtyInput {
    fn configure(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write(&mut self, bytes: &[u8], stop: &AtomicBool) -> InputWrite {
        let Some(master) = self.master.as_ref() else {
            return InputWrite::Closed;
        };
        write_stdin_all(master.as_raw_fd(), bytes, stop)
    }

    fn finish(&mut self, stop: &AtomicBool) {
        if self.eof_sent {
            return;
        }
        self.eof_sent = true;
        // The PTY master is shared with output forwarding and cannot be closed
        // here, so deliver the terminal's current EOF character once instead.
        let Some(master) = self.master.as_ref() else {
            return;
        };
        let veof = current_veof(master.as_raw_fd());
        let _ = write_stdin_all(master.as_raw_fd(), &[veof], stop);
    }

    fn close(&mut self) {
        self.master = None;
    }
}

const DEFAULT_VEOF: u8 = 0x04;

fn current_veof(fd: RawFd) -> u8 {
    // SAFETY: an all-zero `termios` is a valid destination for `tcgetattr`.
    let mut attributes: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open PTY master descriptor and `attributes` is a
    // valid writable `termios` structure.
    if unsafe { libc::tcgetattr(fd, &raw mut attributes) } == 0 {
        attributes.c_cc[libc::VEOF]
    } else {
        DEFAULT_VEOF
    }
}

struct PtyOutput {
    master: Option<OwnedFd>,
    kind: ChildOutputKind,
}

impl ChildOutput for PtyOutput {
    fn kind(&self) -> ChildOutputKind {
        self.kind
    }

    fn wait_readable(&mut self, timeout_ms: libc::c_int) -> io::Result<bool> {
        let Some(master) = self.master.as_ref() else {
            return Ok(false);
        };
        forwarding::poll_fd(master.as_raw_fd(), libc::POLLIN, timeout_ms)
            .map(|revents| revents != 0)
    }

    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(master) = self.master.as_ref() else {
            return Ok(0);
        };
        // SAFETY: the master descriptor is open and `buffer` is a valid
        // writable slice for the supplied length.
        let result =
            unsafe { libc::read(master.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if result >= 0 {
            return usize::try_from(result).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
        }
        Err(io::Error::last_os_error())
    }

    fn close(&mut self) {
        self.master = None;
    }
}

struct PtyControl {
    master: Mutex<Option<OwnedFd>>,
}

impl ChildIoControl for PtyControl {
    fn resize(&self, size: WindowSize) {
        let master = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(master) = master.as_ref() {
            let _ = set_window_size(master.as_raw_fd(), size);
        }
    }

    fn close(&self) {
        let mut master = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        master.take();
    }
}

const JOB_CONTROL_SIGNALS: [libc::c_int; 4] =
    [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCONT];

fn reset_job_control_signals() -> io::Result<()> {
    forwarding::reset_signal_actions(&JOB_CONTROL_SIGNALS)?;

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
        // SAFETY: `fd` is the open child input descriptor and `remaining`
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
