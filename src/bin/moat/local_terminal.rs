//! Local-terminal lifecycle for the moat client.
//!
//! This module owns the ordering around job-control self-stop and resume. It
//! is the single owner for local terminal detection, the initial window-size
//! source, and later saved-termios and raw-mode handling.

use std::os::unix::io::RawFd;

use nix_moat::protocol::WindowSize;

/// Owns the moat client's local-terminal lifecycle across self-stop and resume.
#[derive(Debug, Default)]
pub(crate) struct LocalTerminal;

impl LocalTerminal {
    /// Creates an unprepared local-terminal lifecycle.
    pub(crate) const fn new() -> Self {
        Self
    }

    /// Runs after the job-control signal is forwarded and before self-stop.
    ///
    /// Future TTY mode restores the terminal here before `SIGSTOP`. The signal
    /// watcher calls this hook before stopping the client process.
    #[expect(
        clippy::unused_self,
        reason = "the hook will use local-terminal state when TTY mode adds raw mode"
    )]
    pub(crate) fn before_self_stop(&self) {}

    /// Runs after the self-stopped client resumes following `SIGCONT`.
    ///
    /// Future TTY mode re-enters raw mode here. The signal watcher calls this
    /// hook only after `SIGSTOP` succeeds and the process resumes.
    #[expect(
        clippy::unused_self,
        reason = "the hook will use local-terminal state when TTY mode adds raw mode"
    )]
    pub(crate) fn after_resume(&self) {}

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
