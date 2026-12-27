//! Test-owned PTY harness for driving the compiled moat client from a pseudo-terminal.
//!
//! The harness opens a PTY pair with libc, hands duplicated slave descriptors to
//! the spawned client through standard streams, and exposes master reads and
//! writes, terminal attributes, and window-size changes without importing
//! production code.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::support::polling::wait_until;
use crate::support::process::{ChildIo, OutputTarget, RunningChild, StdinInput};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const PTY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const PTY_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// One test-owned pseudo-terminal pair.
pub(crate) struct Pty {
    master: File,
    slave: File,
}

impl Pty {
    /// Opens a new PTY pair with a nonblocking master and blocking slave.
    ///
    /// # Panics
    ///
    /// Panics with `context` when the system cannot allocate the PTY pair.
    pub(crate) fn open(context: &str) -> Self {
        // SAFETY: `posix_openpt` takes only flags and returns a new descriptor
        // or `-1`; `O_CLOEXEC` keeps the master out of spawned clients.
        let master_raw =
            unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        assert!(
            master_raw >= 0,
            "{context}; expected PTY master allocation success; actual error: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `posix_openpt` succeeded and returned a fresh descriptor.
        let master = unsafe { File::from_raw_fd(master_raw) };
        // SAFETY: `master` is an open PTY master; `grantpt` only updates slave
        // ownership and permissions.
        let grant_result = unsafe { libc::grantpt(master.as_raw_fd()) };
        assert_eq!(
            grant_result,
            0,
            "{context}; expected PTY grantpt success; actual result: {grant_result}, error: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `master` is an open PTY master; `unlockpt` only unlocks the slave.
        let unlock_result = unsafe { libc::unlockpt(master.as_raw_fd()) };
        assert_eq!(
            unlock_result,
            0,
            "{context}; expected PTY unlockpt success; actual result: {unlock_result}, error: {}",
            io::Error::last_os_error()
        );
        let slave_path = pty_slave_path(master.as_raw_fd(), context);
        // SAFETY: `slave_path` is a valid NUL-terminated path and `open` only
        // reads it; `O_CLOEXEC` keeps the harness slave out of spawned clients.
        let slave_raw = unsafe {
            libc::open(
                slave_path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        assert!(
            slave_raw >= 0,
            "{context}; expected PTY slave open success at {slave_path:?}; actual error: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `open` succeeded and returned a fresh descriptor.
        let slave = unsafe { File::from_raw_fd(slave_raw) };
        set_nonblocking(master.as_raw_fd(), context);
        Self { master, slave }
    }

    /// Returns a `Stdio` connected to a fresh duplicate of the PTY slave.
    ///
    /// # Panics
    ///
    /// Panics with `context` when the slave descriptor cannot be duplicated.
    pub(crate) fn slave_stdio(&self, context: &str) -> Stdio {
        // SAFETY: `self.slave` is an open descriptor and `F_DUPFD_CLOEXEC`
        // returns a fresh close-on-exec duplicate.
        let duplicate = unsafe { libc::fcntl(self.slave.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        assert!(
            duplicate >= 0,
            "{context}; expected PTY slave duplicate success; actual error: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `fcntl` succeeded and returned a fresh descriptor whose
        // ownership transfers to `Stdio`.
        unsafe { Stdio::from_raw_fd(duplicate) }
    }

    /// Writes all bytes to the PTY master, waiting for writability as needed.
    ///
    /// # Panics
    ///
    /// Panics with `context` when writing fails before all bytes are sent.
    pub(crate) fn write_all(&self, bytes: &[u8], context: &str) {
        let deadline = Instant::now() + PTY_WRITE_TIMEOUT;
        let mut offset = 0_usize;
        while offset < bytes.len() {
            let remaining = &bytes[offset..];
            // SAFETY: `self.master` is open and `remaining` is a valid slice
            // for the supplied length.
            let result = unsafe {
                libc::write(
                    self.master.as_raw_fd(),
                    remaining.as_ptr().cast(),
                    remaining.len(),
                )
            };
            if result > 0 {
                offset += usize::try_from(result).expect("written byte count should fit in usize");
                continue;
            }
            assert!(
                result != 0,
                "{context}; expected PTY master write progress; actual wrote 0 bytes"
            );
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => {
                    let mut revents = poll_fd(self.master.as_raw_fd(), libc::POLLOUT, context);
                    while revents == 0 {
                        assert!(
                            Instant::now() < deadline,
                            "{context}; expected PTY master writability at offset {offset} of {} bytes within {PTY_WRITE_TIMEOUT:?}",
                            bytes.len()
                        );
                        revents = poll_fd(self.master.as_raw_fd(), libc::POLLOUT, context);
                    }
                    assert!(
                        revents & libc::POLLNVAL == 0,
                        "{context}; expected valid PTY master while waiting for writability; actual revents: {revents}"
                    );
                }
                _ => panic!(
                    "{context}; expected PTY master write success at offset {offset}; actual error: {error}"
                ),
            }
        }
    }

    /// Appends all currently readable master bytes to `output`.
    ///
    /// # Panics
    ///
    /// Panics with `context` when reading fails for a reason other than
    /// temporary unavailability or slave hangup.
    pub(crate) fn read_available(&mut self, output: &mut Vec<u8>, context: &str) {
        let mut buffer = [0_u8; 4096];
        loop {
            // SAFETY: `self.master` is open and `buffer` is a valid writable
            // slice for the supplied length.
            let result = unsafe {
                libc::read(
                    self.master.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if result > 0 {
                let length = usize::try_from(result).expect("read byte count should fit in usize");
                output.extend_from_slice(&buffer[..length]);
                continue;
            }
            if result == 0 {
                return;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => return,
                _ if error.raw_os_error() == Some(libc::EIO) => return,
                _ => panic!(
                    "{context}; expected PTY master read success; actual error: {error}; bytes so far: {output:?}"
                ),
            }
        }
    }

    /// Reads master output until it contains `needle` or the timeout expires.
    ///
    /// # Panics
    ///
    /// Panics with `context` when the output never contains `needle`.
    pub(crate) fn read_until_contains(
        &mut self,
        output: &mut Vec<u8>,
        needle: &[u8],
        context: &str,
    ) {
        let wait_context = format!(
            "{context}; expected PTY output to contain {needle:?} within {PTY_READ_TIMEOUT:?}"
        );
        wait_until(PTY_READ_TIMEOUT, POLL_INTERVAL, &wait_context, || {
            self.read_available(output, context);
            if output.windows(needle.len()).any(|window| window == needle) {
                Ok(())
            } else {
                Err(format!(
                    "actual PTY output: {:?}",
                    String::from_utf8_lossy(output)
                ))
            }
        });
    }

    /// Sets the PTY window size on the slave.
    ///
    /// # Panics
    ///
    /// Panics with `context` when `TIOCSWINSZ` fails.
    pub(crate) fn set_window_size(&self, rows: u16, cols: u16, context: &str) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `self.slave` is an open terminal descriptor and `size` is a
        // valid `winsize` for `TIOCSWINSZ` to read.
        let result =
            unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
        assert_eq!(
            result,
            0,
            "{context}; expected PTY window-size update to {rows}x{cols}; actual result: {result}, error: {}",
            io::Error::last_os_error()
        );
    }

    /// Returns the current slave terminal attributes.
    ///
    /// # Panics
    ///
    /// Panics with `context` when `tcgetattr` fails.
    pub(crate) fn termios(&self, context: &str) -> libc::termios {
        // SAFETY: an all-zero `termios` is a valid destination for `tcgetattr`.
        let mut current: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `self.slave` is an open terminal descriptor and `current` is
        // a valid writable `termios` structure.
        let result = unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &raw mut current) };
        assert_eq!(
            result,
            0,
            "{context}; expected tcgetattr success; actual result: {result}, error: {}",
            io::Error::last_os_error()
        );
        current
    }

    /// Restores `saved` terminal attributes on the slave.
    ///
    /// # Panics
    ///
    /// Panics with `context` when `tcsetattr` fails.
    pub(crate) fn restore_termios(&self, saved: &libc::termios, context: &str) {
        // SAFETY: `self.slave` is an open terminal descriptor and `saved` is a
        // valid initialized `termios` structure; `TCSANOW` applies immediately.
        let result = unsafe {
            libc::tcsetattr(
                self.slave.as_raw_fd(),
                libc::TCSANOW,
                std::ptr::from_ref(saved),
            )
        };
        assert_eq!(
            result,
            0,
            "{context}; expected tcsetattr restore success; actual result: {result}, error: {}",
            io::Error::last_os_error()
        );
    }

    /// Puts the slave terminal into raw mode so input is not echoed or edited locally.
    ///
    /// # Panics
    ///
    /// Panics with `context` when the terminal attributes cannot be read or written.
    pub(crate) fn set_raw(&self, context: &str) {
        let mut raw = self.termios(context);
        // SAFETY: `raw` is an initialized `termios` structure and
        // `cfmakeraw` only mutates that structure in place.
        unsafe { libc::cfmakeraw(&raw mut raw) };
        // SAFETY: `self.slave` is an open terminal descriptor and `raw` is a
        // valid initialized `termios` structure.
        let result =
            unsafe { libc::tcsetattr(self.slave.as_raw_fd(), libc::TCSANOW, &raw const raw) };
        assert_eq!(
            result,
            0,
            "{context}; expected raw-mode tcsetattr success; actual result: {result}, error: {}",
            io::Error::last_os_error()
        );
    }
}

/// Spawns `command` with its standard input and output attached to `pty`.
///
/// # Panics
///
/// Panics with `context` when the client cannot be spawned or the PTY slave
/// descriptors cannot be duplicated.
pub(crate) fn spawn_with_pty(mut command: Command, pty: &Pty, context: &str) -> RunningChild {
    let stdin = pty.slave_stdio(context);
    let stdout = pty.slave_stdio(context);
    RunningChild::spawn_with_io(
        &mut command,
        ChildIo {
            stdin: StdinInput::Stdio(stdin),
            stdout: OutputTarget::Stdio(stdout),
            stderr: OutputTarget::Capture,
        },
        context,
    )
}

fn pty_slave_path(master_fd: RawFd, context: &str) -> CString {
    let mut buffer = [0; 128];
    // SAFETY: `master_fd` is an open PTY master and `buffer` is a valid
    // writable buffer for `ptsname_r` to fill.
    let result = unsafe { libc::ptsname_r(master_fd, buffer.as_mut_ptr(), buffer.len()) };
    assert_eq!(
        result,
        0,
        "{context}; expected ptsname_r success; actual result: {result}, error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: on success `ptsname_r` wrote a NUL-terminated path into `buffer`.
    let path = unsafe { CStr::from_ptr(buffer.as_ptr()) };
    path.to_owned()
}

fn set_nonblocking(fd: RawFd, context: &str) {
    // SAFETY: `fd` is an open descriptor and `F_GETFL` reads its status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "{context}; expected F_GETFL success; actual error: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `fd` is open and `flags` came from `F_GETFL`; `F_SETFL` updates
    // the status flags with `O_NONBLOCK`.
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(
        result,
        0,
        "{context}; expected nonblocking PTY master setup success; actual error: {}",
        io::Error::last_os_error()
    );
}

fn poll_fd(fd: RawFd, events: libc::c_short, context: &str) -> libc::c_short {
    let mut entry = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: `entry` is a valid single-entry pollfd array and the timeout is
    // a positive constant.
    let result = unsafe { libc::poll(&raw mut entry, 1, 100) };
    assert!(
        result >= 0,
        "{context}; expected poll success; actual result: {result}, error: {}",
        io::Error::last_os_error()
    );
    if result == 0 { 0 } else { entry.revents }
}
