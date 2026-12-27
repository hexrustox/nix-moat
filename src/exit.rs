//! Exit-status and signal mirroring helpers shared by the CLI binaries.

use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitCode, ExitStatus};

/// Maps a raw process exit code to a CLI exit code.
///
/// Codes that do not fit in the 8-bit exit status range map to 1.
pub fn exit_code_from_code(code: u32) -> ExitCode {
    u8::try_from(code).map_or(ExitCode::from(1), ExitCode::from)
}

/// Converts a child process exit status into this process's exit code.
///
/// Normal exits preserve the status code when it fits in the 8-bit exit status
/// range. Signal termination is mirrored by restoring the signal's default
/// disposition and re-raising it.
pub fn exit_code_from_status(status: ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        return u32::try_from(code).map_or(ExitCode::from(1), exit_code_from_code);
    }
    if let Some(signal) = status.signal() {
        mirror_signal(signal);
    }
    ExitCode::from(1)
}

/// Flushes standard streams and terminates the process with the signal's
/// default disposition.
pub fn mirror_signal(signal: i32) {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    raise_default_signal(signal);
}

/// Restores a signal's default disposition and raises it in the current
/// process.
pub fn raise_default_signal(signal: i32) {
    if signal <= 0 {
        return;
    }
    // SAFETY: `signal` is a valid positive signal number that is restored to
    // its default disposition before raising.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
    }
    // SAFETY: `signal` is the same valid positive signal number raised in the
    // current process to mirror termination.
    unsafe {
        libc::raise(signal);
    }
}
