//! Shared I/O, signal, and queue helpers for the moat client and server.

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Condvar, Mutex, PoisonError};

/// One item taken from a [`ByteQueue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByteQueueItem {
    /// A non-empty batch of queued bytes.
    Data(Vec<u8>),
    /// The input side finished normally after all queued bytes drained.
    Eof,
}

/// A mutex and condition-variable byte queue shared by forwarding threads.
///
/// Producers push bytes until the input side finishes or closes, while a
/// single consumer takes queued bytes in order.
#[derive(Debug)]
pub struct ByteQueue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

#[derive(Debug)]
struct QueueState {
    pending: Vec<u8>,
    input_closed: bool,
    aborted: bool,
}

impl ByteQueue {
    /// Creates an empty open queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                pending: Vec::new(),
                input_closed: false,
                aborted: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Appends bytes unless the input side is already finished or aborted.
    pub fn push(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.aborted || state.input_closed {
            return;
        }
        state.pending.extend_from_slice(bytes);
        self.changed.notify_one();
    }

    /// Marks the input side finished, preserving pending bytes until drained.
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.aborted {
            state.input_closed = true;
            self.changed.notify_all();
        }
    }

    /// Closes the input side gracefully, preserving pending bytes until drained.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.input_closed = true;
        self.changed.notify_all();
    }

    /// Aborts the queue immediately, discarding pending bytes.
    pub fn abort(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.aborted = true;
        state.pending.clear();
        self.changed.notify_all();
    }

    /// Blocks until bytes or an end marker are available.
    pub fn take(&self) -> Option<ByteQueueItem> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.aborted {
                return None;
            }
            if !state.pending.is_empty() {
                return Some(ByteQueueItem::Data(std::mem::take(&mut state.pending)));
            }
            if state.input_closed {
                return Some(ByteQueueItem::Eof);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Default for ByteQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Creates a connected nonblocking Unix stream pair for self-pipe signaling.
///
/// # Errors
///
/// Returns an error when creating the pair or setting nonblocking mode fails.
pub fn signal_pipe_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (read_end, write_end) = UnixStream::pair()?;
    read_end.set_nonblocking(true)?;
    write_end.set_nonblocking(true)?;
    Ok((read_end, write_end))
}

/// Writes one byte to a signal self-pipe descriptor when it is valid.
pub fn notify_signal_pipe(fd: libc::c_int, byte: u8) {
    if fd < 0 {
        return;
    }
    let bytes = [byte];
    // SAFETY: `fd` is an open nonblocking self-pipe descriptor and `bytes` is
    // a valid one-byte buffer; `write` is async-signal-safe and its result is unused.
    let _ = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
}

#[expect(
    clippy::as_conversions,
    reason = "libc exposes signal handler addresses as the integer sighandler_t type"
)]
fn signal_handler(function: extern "C" fn(libc::c_int)) -> libc::sighandler_t {
    function as *const () as libc::sighandler_t
}

/// Installs `handler` for every signal in `signals` with the given `flags`.
///
/// # Errors
///
/// Returns an operating-system error when initializing the signal mask or
/// installing an action fails.
pub fn install_signal_actions(
    signals: &[libc::c_int],
    handler: extern "C" fn(libc::c_int),
    flags: libc::c_int,
) -> io::Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid starting point whose fields
    // are filled in before `sigaction` is called.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = signal_handler(handler);
    action.sa_flags = flags;
    // SAFETY: `sa_mask` is a valid `sigset_t` field and `sigemptyset` only
    // initializes that field.
    if unsafe { libc::sigemptyset(&raw mut action.sa_mask) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &signal in signals {
        // SAFETY: `action` is initialized and remains valid for the call;
        // passing a null old-action pointer is permitted.
        if unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Polls one file descriptor and returns its ready events, or zero on timeout.
///
/// # Errors
///
/// Returns an operating-system error when `poll` fails for a reason other
/// than interruption by a signal.
pub fn poll_fd(
    fd: libc::c_int,
    events: libc::c_short,
    timeout_ms: libc::c_int,
) -> io::Result<libc::c_short> {
    let mut entries = [libc::pollfd {
        fd,
        events,
        revents: 0,
    }];
    let ready = poll_fds(&mut entries, timeout_ms)?;
    if ready == 0 {
        Ok(0)
    } else {
        Ok(entries[0].revents)
    }
}

/// Polls a slice of file descriptors, retrying interrupted calls.
///
/// # Errors
///
/// Returns an operating-system error when `poll` fails for a reason other
/// than interruption by a signal.
pub fn poll_fds(poll_fds: &mut [libc::pollfd], timeout_ms: libc::c_int) -> io::Result<usize> {
    let Ok(count) = libc::nfds_t::try_from(poll_fds.len()) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    loop {
        // SAFETY: `poll_fds` is a valid mutable slice of initialized `pollfd`
        // entries for the duration of the call and is not retained.
        let result = unsafe { libc::poll(poll_fds.as_mut_ptr(), count, timeout_ms) };
        if result >= 0 {
            return usize::try_from(result).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
