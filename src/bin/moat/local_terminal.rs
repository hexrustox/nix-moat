//! Local-terminal lifecycle for the moat client.
//!
//! This module owns local terminal detection, the initial window-size source,
//! and saved-termios and raw-mode handling. It is also the single owner of the
//! ordering around job-control self-stop and resume.

use std::io;
use std::os::unix::io::RawFd;
use std::sync::{Arc, Mutex, PoisonError};

use nix_moat::protocol::WindowSize;

/// Owns the moat client's local-terminal lifecycle across self-stop and resume.
#[derive(Debug)]
pub(crate) struct LocalTerminal {
    state: Mutex<TerminalState>,
}

#[derive(Debug, Default)]
struct TerminalState {
    saved: Option<libc::termios>,
    mode: TerminalMode,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TerminalMode {
    #[default]
    Inactive,
    Raw,
    Suspended,
}

/// Restores the local terminal when the moat client leaves its session scope.
#[derive(Debug)]
pub(crate) struct LocalTerminalGuard {
    terminal: Arc<LocalTerminal>,
}

impl LocalTerminal {
    /// Creates an unprepared local-terminal lifecycle.
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(TerminalState::default()),
        }
    }

    /// Saves the local terminal state and enters raw mode when stdin is a
    /// terminal.
    ///
    /// Does nothing when stdin is not a terminal.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when the local terminal attributes
    /// cannot be read or put into raw mode.
    pub(crate) fn enter_raw(&self) -> io::Result<()> {
        if !is_terminal(libc::STDIN_FILENO) {
            return Ok(());
        }
        let saved = read_termios(libc::STDIN_FILENO)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.mode != TerminalMode::Inactive {
            return Ok(());
        }
        let raw = make_raw(&saved);
        write_termios(libc::STDIN_FILENO, &raw)?;
        state.saved = Some(saved);
        state.mode = TerminalMode::Raw;
        Ok(())
    }

    /// Restores any saved local terminal state, idempotently.
    pub(crate) fn restore(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(saved) = state.saved.take()
            && state.mode != TerminalMode::Inactive
        {
            let _ = write_termios(libc::STDIN_FILENO, &saved);
        }
        state.mode = TerminalMode::Inactive;
    }

    /// Runs after the job-control signal is forwarded and before self-stop.
    ///
    /// Restores the local terminal before `SIGSTOP` so a stopped client does
    /// not leave its shell with raw terminal attributes.
    pub(crate) fn before_self_stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.mode != TerminalMode::Raw {
            return;
        }
        if let Some(saved) = state.saved.as_ref() {
            let _ = write_termios(libc::STDIN_FILENO, saved);
        }
        state.mode = TerminalMode::Suspended;
    }

    /// Runs after the self-stopped client resumes following `SIGCONT`.
    ///
    /// Re-enters raw mode when raw mode was active before the self-stop.
    pub(crate) fn after_resume(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.mode != TerminalMode::Suspended {
            return;
        }
        let Some(saved) = state.saved.as_ref() else {
            state.mode = TerminalMode::Inactive;
            return;
        };
        let raw = make_raw(saved);
        if write_termios(libc::STDIN_FILENO, &raw).is_ok() {
            state.mode = TerminalMode::Raw;
        }
    }

    /// Returns whether both client stdin and stdout are terminals.
    pub(crate) fn interactive() -> bool {
        is_terminal(libc::STDIN_FILENO) && is_terminal(libc::STDOUT_FILENO)
    }

    /// Reads the current local terminal dimensions when available.
    pub(crate) fn window_size() -> Option<WindowSize> {
        terminal_window_size(libc::STDIN_FILENO)
            .or_else(|| terminal_window_size(libc::STDOUT_FILENO))
    }
}

impl LocalTerminalGuard {
    /// Guards a local terminal and restores it when dropped, after any session
    /// output writers have been joined and before the caller writes diagnostics
    /// or re-raises a signal.
    pub(crate) fn new(terminal: Arc<LocalTerminal>) -> Self {
        Self { terminal }
    }
}

impl Drop for LocalTerminalGuard {
    fn drop(&mut self) {
        self.terminal.restore();
    }
}

fn read_termios(fd: RawFd) -> io::Result<libc::termios> {
    // SAFETY: an all-zero `termios` is a valid destination for `tcgetattr`.
    let mut current: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open terminal descriptor and `current` is a valid
    // writable `termios` structure.
    let result = unsafe { libc::tcgetattr(fd, &raw mut current) };
    if result == 0 {
        Ok(current)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn write_termios(fd: RawFd, termios: &libc::termios) -> io::Result<()> {
    // SAFETY: `fd` is an open terminal descriptor and `termios` is a valid
    // initialized `termios` structure; `TCSANOW` applies it immediately.
    let result = unsafe { libc::tcsetattr(fd, libc::TCSANOW, std::ptr::from_ref(termios)) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn make_raw(saved: &libc::termios) -> libc::termios {
    let mut raw = *saved;
    // SAFETY: `raw` is an initialized `termios` structure and `cfmakeraw` only
    // mutates that structure in place.
    unsafe { libc::cfmakeraw(&raw mut raw) };
    raw
}

fn is_terminal(fd: RawFd) -> bool {
    // SAFETY: `isatty` only inspects the file descriptor status and takes no
    // pointers.
    unsafe { libc::isatty(fd) == 1 }
}

fn terminal_window_size(fd: RawFd) -> Option<WindowSize> {
    // SAFETY: an all-zero `winsize` is valid for `TIOCGWINSZ` to fill in.
    let mut terminal_size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open standard-stream descriptor and `terminal_size`
    // is a valid writable `winsize` for `TIOCGWINSZ`; failures are reported as
    // `None`.
    let result = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut terminal_size) };
    (result == 0).then_some(WindowSize {
        rows: terminal_size.ws_row,
        cols: terminal_size.ws_col,
    })
}
