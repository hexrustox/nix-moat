//! Session-I/O seam for the moat client session pump.
//!
//! The seam supplies the session's local input source, output sinks, stdin EOF
//! behavior, and resize behavior. Pipes are the first adapter and preserve the
//! current standard-stream behavior.

use std::io::{self, Read, Write};

/// One of the moat client's local output streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputStream {
    /// Local standard output.
    Stdout,
    /// Local standard error.
    Stderr,
}

impl OutputStream {
    /// Returns the user-facing name used in diagnostics and thread names.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// Local input end-of-file behavior requested by a session-I/O adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputEof {
    /// Forward a protocol stdin EOF frame to the moat server.
    SendStdinEof,
}

/// Terminal window size reserved for a future TTY resize adapter.
#[expect(
    dead_code,
    reason = "window size is reserved for the future TTY resize adapter"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSize {
    pub(crate) rows: u16,
    pub(crate) cols: u16,
}

/// Supplies the session pump with local input, output, EOF, and resize behavior.
pub(crate) trait SessionIo: Send + Sync {
    /// Reads bytes from the local input source.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when reading fails.
    fn read_input(&self, buffer: &mut [u8]) -> io::Result<usize>;

    /// Writes bytes to one local output stream without flushing it.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when writing fails.
    fn write_output(&self, stream: OutputStream, bytes: &[u8]) -> io::Result<()>;

    /// Flushes one local output stream after writing queued bytes.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when flushing fails.
    fn flush_output(&self, stream: OutputStream) -> io::Result<()>;

    /// Returns the EOF behavior for the local input source.
    fn input_eof(&self) -> InputEof;

    /// Requests a local terminal resize; a no-op for pipes.
    #[expect(
        dead_code,
        reason = "resize is a no-op seam hook until TTY mode adds window-size frames"
    )]
    fn resize(&self, size: WindowSize);
}

/// Pipe-backed session I/O using the process standard streams.
#[derive(Debug, Default)]
pub(crate) struct PipeSessionIo;

impl PipeSessionIo {
    /// Creates the pipe-backed session-I/O adapter.
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl SessionIo for PipeSessionIo {
    fn read_input(&self, buffer: &mut [u8]) -> io::Result<usize> {
        io::stdin().read(buffer)
    }

    fn write_output(&self, stream: OutputStream, bytes: &[u8]) -> io::Result<()> {
        match stream {
            OutputStream::Stdout => io::stdout().write_all(bytes),
            OutputStream::Stderr => io::stderr().write_all(bytes),
        }
    }

    fn flush_output(&self, stream: OutputStream) -> io::Result<()> {
        match stream {
            OutputStream::Stdout => io::stdout().flush(),
            OutputStream::Stderr => io::stderr().flush(),
        }
    }

    fn input_eof(&self) -> InputEof {
        InputEof::SendStdinEof
    }

    fn resize(&self, _size: WindowSize) {}
}
