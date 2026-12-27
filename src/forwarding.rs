//! Shared I/O, signal, and queue helpers for the moat client and server.

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Condvar, Mutex, PoisonError};

use crate::protocol::{CREDIT_REPLENISH_BYTES, ProtocolError};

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

/// Sending-side flow-control credit window for one data direction.
#[derive(Debug)]
pub struct CreditWindow {
    state: Mutex<CreditWindowState>,
    changed: Condvar,
}

#[derive(Debug)]
struct CreditWindowState {
    available: usize,
    closed: bool,
}

impl CreditWindow {
    /// Creates a window with `initial_bytes` of immediately available credit.
    #[must_use]
    pub fn new(initial_bytes: u32) -> Self {
        Self {
            state: Mutex::new(CreditWindowState {
                available: usize::try_from(initial_bytes).unwrap_or(usize::MAX),
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Waits until credit is available and reserves up to `max_bytes`.
    ///
    /// Returns the reserved nonzero byte count, or `None` once the window is
    /// closed.
    ///
    /// # Panics
    ///
    /// Debug builds panic when `max_bytes` is zero.
    pub fn acquire(&self, max_bytes: usize) -> Option<usize> {
        debug_assert!(max_bytes > 0, "credit request must be nonzero");
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.closed {
                return None;
            }
            if state.available > 0 {
                let granted = state.available.min(max_bytes);
                state.available -= granted;
                return Some(granted);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Adds credit granted by the peer and wakes waiting senders.
    pub fn grant(&self, bytes: u32) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        state.available = state.available.saturating_add(bytes);
        self.changed.notify_all();
    }

    /// Permanently closes the window, waking all waiting senders with `None`.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.changed.notify_all();
    }
}

/// Receiving-side flow-control accounting for one data direction.
///
/// Tracks the credit granted to the peer and accumulates consumed bytes until
/// replacement credit should be sent back.
#[derive(Debug)]
pub struct CreditAllowance {
    state: Mutex<CreditAllowanceState>,
}

#[derive(Debug)]
struct CreditAllowanceState {
    available: usize,
    consumed_since_grant: u32,
}

impl CreditAllowance {
    /// Creates an allowance with `initial_bytes` of implicit peer credit.
    #[must_use]
    pub fn new(initial_bytes: u32) -> Self {
        Self {
            state: Mutex::new(CreditAllowanceState {
                available: usize::try_from(initial_bytes).unwrap_or(usize::MAX),
                consumed_since_grant: 0,
            }),
        }
    }

    /// Accounts for received data bytes, rejecting an overrun of peer credit.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when `bytes` exceeds the credit
    /// currently granted to the peer.
    pub fn receive(&self, bytes: usize) -> Result<(), ProtocolError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if bytes > state.available {
            return Err(ProtocolError::Malformed(format!(
                "peer sent {bytes} data bytes with only {} credit bytes available",
                state.available
            )));
        }
        state.available -= bytes;
        Ok(())
    }

    /// Records bytes delivered to the destination and returns replacement
    /// credit to grant once the replenishment threshold is reached.
    ///
    /// Credit becomes available to the peer again only when this method
    /// returns a grant for the caller to send.
    pub fn consume(&self, bytes: usize) -> Option<u32> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let consumed = u32::try_from(bytes).unwrap_or(u32::MAX);
        state.consumed_since_grant = state.consumed_since_grant.saturating_add(consumed);
        if state.consumed_since_grant >= CREDIT_REPLENISH_BYTES {
            let grant = state.consumed_since_grant;
            state.consumed_since_grant = 0;
            state.available = state
                .available
                .saturating_add(usize::try_from(grant).unwrap_or(usize::MAX));
            Some(grant)
        } else {
            None
        }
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
    install_signal_action(signals, signal_handler(handler), flags)
}

/// Resets every signal in `signals` to its default disposition.
///
/// # Errors
///
/// Returns an operating-system error when initializing the signal mask or
/// installing an action fails.
pub fn reset_signal_actions(signals: &[libc::c_int]) -> io::Result<()> {
    install_signal_action(signals, libc::SIG_DFL, 0)
}

fn install_signal_action(
    signals: &[libc::c_int],
    handler: libc::sighandler_t,
    flags: libc::c_int,
) -> io::Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid starting point whose fields
    // are filled in before `sigaction` is called.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handler;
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

#[cfg(test)]
mod tests {
    use super::CreditAllowance;
    use crate::protocol::CREDIT_REPLENISH_BYTES;

    #[test]
    fn credit_allowance_rejects_overrun_before_replacement_credit_is_granted() {
        let allowance = CreditAllowance::new(CREDIT_REPLENISH_BYTES);
        allowance
            .receive(usize::try_from(CREDIT_REPLENISH_BYTES).expect("credit fits in usize"))
            .expect("initial credit should cover one full window");

        let first_consumed =
            usize::try_from(CREDIT_REPLENISH_BYTES / 2).expect("half credit fits in usize");
        let grant = allowance.consume(first_consumed);
        assert_eq!(
            grant, None,
            "input: consumed {first_consumed} of {CREDIT_REPLENISH_BYTES} credit bytes; expected: no replacement grant yet; actual: {grant:?}"
        );
        let overrun = allowance.receive(1);
        assert!(
            overrun.is_err(),
            "input: 1 data byte after consuming only half the replenishment threshold; expected: malformed overrun error; actual: {overrun:?}"
        );

        let grant = allowance.consume(first_consumed);
        let expected_grant = CREDIT_REPLENISH_BYTES;
        assert_eq!(
            grant,
            Some(expected_grant),
            "input: consumed {CREDIT_REPLENISH_BYTES} credit bytes; expected: replacement grant {expected_grant}; actual: {grant:?}"
        );
        allowance
            .receive(usize::try_from(expected_grant).expect("grant fits in usize"))
            .expect("replacement credit should allow another full window");
        let overrun = allowance.receive(1);
        assert!(
            overrun.is_err(),
            "input: 1 data byte beyond granted replacement credit; expected: malformed overrun error; actual: {overrun:?}"
        );
    }
}
