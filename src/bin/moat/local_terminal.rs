//! Local-terminal lifecycle for the moat client.
//!
//! This module owns the ordering around job-control self-stop and resume. It
//! is the single future owner for local terminal detection, saved termios,
//! raw-mode entry and restoration, suspend and resume, and the window-size
//! source.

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
}
