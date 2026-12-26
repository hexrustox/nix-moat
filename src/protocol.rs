//! Versioned bidirectional forwarding protocol between `moat` and `moat-server`.
//!
//! Every frame is a one-byte kind, a little-endian 32-bit payload length, and
//! the payload bytes. Data and control frame payloads are capped at 64 KiB;
//! command frames are capped at 1 MiB in total including the frame header.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Condvar, Mutex, PoisonError};

/// Current forwarding protocol version exchanged in the handshake.
pub const PROTOCOL_VERSION: u32 = 1;

/// Magic bytes identifying a client speaking the forwarding protocol.
pub const PROTOCOL_MAGIC: &[u8; 8] = b"nix-moat";

/// Fixed frame header length: one kind byte plus a little-endian `u32` length.
pub const FRAME_HEADER_BYTES: usize = 5;

/// Maximum payload size for data and control frames.
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum total size of a command frame, including its header.
pub const MAX_COMMAND_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum payload size for a command frame.
pub const MAX_COMMAND_PAYLOAD_BYTES: usize = MAX_COMMAND_FRAME_BYTES - FRAME_HEADER_BYTES;

/// Client magic and protocol version frame: [`PROTOCOL_MAGIC`] plus a
/// little-endian `u32` version.
pub const KIND_CLIENT_HELLO: u8 = 0x01;
/// Server protocol version and hello frame: a little-endian `u32` version.
pub const KIND_SERVER_HELLO: u8 = 0x02;
/// Command frame carrying argv, cwd, and raw-byte environment overrides.
pub const KIND_COMMAND: u8 = 0x03;
/// Client-to-server stdin bytes.
pub const KIND_STDIN_DATA: u8 = 0x04;
/// Client-to-server stdin end-of-file marker with an empty payload.
pub const KIND_STDIN_EOF: u8 = 0x05;
/// Server-to-client stdout bytes.
pub const KIND_STDOUT_DATA: u8 = 0x06;
/// Server-to-client stderr bytes.
pub const KIND_STDERR_DATA: u8 = 0x07;
/// Signal number frame: a little-endian `i32` signal number.
pub const KIND_SIGNAL: u8 = 0x08;
/// Child exit status frame: a one-byte kind followed by a little-endian `u32`.
pub const KIND_EXIT_STATUS: u8 = 0x09;
/// Structured forwarding failure frame: a one-byte error kind followed by
/// UTF-8 cause text.
pub const KIND_ERROR: u8 = 0x0a;
/// Server liveness probe frame with an empty payload.
pub const KIND_PROBE: u8 = 0x0b;
/// Client probe response frame with an empty payload.
pub const KIND_PONG: u8 = 0x0c;
/// Flow-control credit frame carrying a little-endian `u32` byte count.
pub const KIND_CREDIT: u8 = 0x0d;

/// Implicit credit window available in each data direction at session start.
pub const INITIAL_CREDIT_BYTES: u32 = 256 * 1024;

/// Consumed bytes a receiver accumulates before granting replacement credit.
pub const CREDIT_REPLENISH_BYTES: u32 = 64 * 1024;

/// One decoded wire frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame kind byte.
    pub kind: u8,
    /// Raw frame payload.
    pub payload: Vec<u8>,
}

/// A framing, validation, or frame I/O error.
#[derive(Debug)]
pub enum ProtocolError {
    /// An underlying stream I/O error.
    Io(io::Error),
    /// The frame payload was structurally invalid.
    Malformed(String),
    /// The stream ended before a complete frame arrived.
    Truncated,
    /// The frame exceeded the limit for its kind.
    Oversized {
        /// Frame kind of the oversized frame.
        kind: u8,
        /// Maximum permitted payload length for the kind.
        limit: usize,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Malformed(reason) => write!(formatter, "malformed frame: {reason}"),
            Self::Truncated => formatter.write_str("truncated frame"),
            Self::Oversized { kind, limit } => {
                write!(
                    formatter,
                    "oversized frame kind 0x{kind:02x} (payload limit {limit} bytes)"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Malformed(_) | Self::Truncated | Self::Oversized { .. } => None,
        }
    }
}

impl From<io::Error> for ProtocolError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Serializes frame writes for one connection.
///
/// Each [`FrameWriter::send`] holds the lock while writing and flushing one
/// complete frame so concurrent writers never interleave bytes mid-frame.
#[derive(Debug)]
pub struct FrameWriter<W> {
    writer: Mutex<W>,
}

impl<W: Write> FrameWriter<W> {
    /// Wraps `writer` in a serialized frame writer.
    pub fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
        }
    }

    /// Writes and flushes one complete frame.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Oversized`] when `payload` exceeds the limit
    /// for `kind`, or [`ProtocolError::Io`] when writing or flushing fails.
    pub fn send(&self, kind: u8, payload: &[u8]) -> Result<(), ProtocolError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        write_frame(&mut *writer, kind, payload)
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

/// Returns the maximum payload length accepted for `kind`.
#[must_use]
pub fn max_payload_for(kind: u8) -> usize {
    if kind == KIND_COMMAND {
        MAX_COMMAND_PAYLOAD_BYTES
    } else {
        MAX_FRAME_PAYLOAD_BYTES
    }
}

/// Reads one frame from `reader`.
///
/// Returns `Ok(None)` when the stream ends cleanly before any frame header
/// byte arrives.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] for invalid framing, [`ProtocolError::Truncated`]
/// when the stream ends mid-frame, [`ProtocolError::Oversized`] when the frame
/// exceeds the limit for its kind, and [`ProtocolError::Io`] for other read
/// failures.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<Frame>, ProtocolError> {
    let Some(header) = read_header(reader)? else {
        return Ok(None);
    };
    let kind = header[0];
    let length = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let limit = max_payload_for(kind);
    let length = usize::try_from(length).map_err(|_| ProtocolError::Oversized { kind, limit })?;
    if length > limit {
        return Err(ProtocolError::Oversized { kind, limit });
    }

    let mut payload = vec![0_u8; length];
    read_exact_frame(reader, &mut payload)?;
    Ok(Some(Frame { kind, payload }))
}

/// Writes one complete frame to `writer` and flushes it.
///
/// # Errors
///
/// Returns [`ProtocolError::Oversized`] when the payload or total command
/// frame exceeds its limit, or [`ProtocolError::Io`] when writing or flushing
/// fails.
pub fn write_frame<W: Write>(
    writer: &mut W,
    kind: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    let limit = max_payload_for(kind);
    if payload.len() > limit {
        return Err(ProtocolError::Oversized { kind, limit });
    }
    let length =
        u32::try_from(payload.len()).map_err(|_| ProtocolError::Oversized { kind, limit })?;
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    header[0] = kind;
    header[1..].copy_from_slice(&length.to_le_bytes());
    writer.write_all(&header).map_err(ProtocolError::Io)?;
    writer.write_all(payload).map_err(ProtocolError::Io)?;
    writer.flush().map_err(ProtocolError::Io)?;
    Ok(())
}

fn read_header<R: Read>(reader: &mut R) -> Result<Option<[u8; FRAME_HEADER_BYTES]>, ProtocolError> {
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    if read_into(reader, &mut header, true)? {
        Ok(Some(header))
    } else {
        Ok(None)
    }
}

fn read_exact_frame<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), ProtocolError> {
    read_into(reader, buffer, false)?;
    Ok(())
}

fn read_into<R: Read>(
    reader: &mut R,
    buffer: &mut [u8],
    allow_clean_eof: bool,
) -> Result<bool, ProtocolError> {
    let mut filled = 0_usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 && allow_clean_eof => return Ok(false),
            Ok(0) => return Err(ProtocolError::Truncated),
            Ok(bytes_read) => filled += bytes_read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(ProtocolError::Io(error)),
        }
    }
    Ok(true)
}

/// Encodes the client magic/version hello payload.
#[must_use]
pub fn encode_client_hello(version: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(PROTOCOL_MAGIC.len() + 4);
    payload.extend_from_slice(PROTOCOL_MAGIC);
    payload.extend_from_slice(&version.to_le_bytes());
    payload
}

/// Decodes a client magic/version hello payload and returns its version.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the payload length, magic, or
/// version field is invalid.
pub fn decode_client_hello(payload: &[u8]) -> Result<u32, ProtocolError> {
    let expected_length = PROTOCOL_MAGIC.len() + 4;
    if payload.len() != expected_length {
        return Err(ProtocolError::Malformed(format!(
            "client hello payload length {} is invalid",
            payload.len()
        )));
    }
    if &payload[..PROTOCOL_MAGIC.len()] != PROTOCOL_MAGIC {
        return Err(ProtocolError::Malformed(
            "client hello magic does not match".to_owned(),
        ));
    }
    decode_u32_payload(&payload[PROTOCOL_MAGIC.len()..], "client hello version")
}

/// Encodes the server version/hello payload.
#[must_use]
pub fn encode_server_hello(version: u32) -> Vec<u8> {
    version.to_le_bytes().to_vec()
}

/// Decodes a server version/hello payload and returns its version.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the payload is not exactly one
/// little-endian 32-bit version.
pub fn decode_server_hello(payload: &[u8]) -> Result<u32, ProtocolError> {
    decode_u32_payload(payload, "server hello")
}

fn decode_four_bytes(payload: &[u8], name: &str) -> Result<[u8; 4], ProtocolError> {
    payload.try_into().map_err(|_| {
        ProtocolError::Malformed(format!(
            "{name} payload length {} is invalid",
            payload.len()
        ))
    })
}

fn decode_u32_payload(payload: &[u8], name: &str) -> Result<u32, ProtocolError> {
    Ok(u32::from_le_bytes(decode_four_bytes(payload, name)?))
}

/// One raw-byte environment override in a command frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvOverride {
    /// Raw environment variable name bytes.
    pub key: Vec<u8>,
    /// Raw environment variable value bytes.
    pub value: Vec<u8>,
}

/// Decoded command frame payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandFrame {
    /// Literal argument vector, including argv[0].
    pub argv: Vec<Vec<u8>>,
    /// Required absolute working directory bytes.
    pub cwd: Vec<u8>,
    /// Raw-byte environment overrides applied over the server environment.
    pub env: Vec<EnvOverride>,
}

impl CommandFrame {
    /// Decodes and validates a command frame payload.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] for truncated, trailing, or
    /// invalid fields, including an empty argv, a non-absolute cwd, invalid
    /// environment entries, or NUL bytes in arguments or paths.
    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut cursor = PayloadCursor::new(payload);
        let argument_count = cursor.read_length("argument count")?;
        if argument_count == 0 {
            return Err(ProtocolError::Malformed(
                "command argument vector is empty".to_owned(),
            ));
        }
        cursor.ensure_minimum_items(argument_count, 4, "argument count")?;
        let mut argv = Vec::with_capacity(argument_count);
        for _ in 0..argument_count {
            let argument = cursor.read_bytes("argument")?;
            if argument.contains(&0) {
                return Err(ProtocolError::Malformed(
                    "command argument contains NUL byte".to_owned(),
                ));
            }
            argv.push(argument);
        }

        let cwd = cursor.read_bytes("working directory")?;
        validate_cwd(&cwd)?;

        let env_count = cursor.read_length("environment override count")?;
        cursor.ensure_minimum_items(env_count, 8, "environment override count")?;
        let mut env = Vec::with_capacity(env_count);
        for _ in 0..env_count {
            let key = cursor.read_bytes("environment key")?;
            let value = cursor.read_bytes("environment value")?;
            validate_env_entry(&key, &value)?;
            env.push(EnvOverride { key, value });
        }
        if !cursor.is_finished() {
            return Err(ProtocolError::Malformed(
                "command frame has trailing bytes".to_owned(),
            ));
        }
        Ok(Self { argv, cwd, env })
    }

    /// Encodes and validates this command frame into a payload.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when fields are invalid or
    /// [`ProtocolError::Oversized`] when the frame exceeds its total limit.
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.argv.is_empty() {
            return Err(ProtocolError::Malformed(
                "command argument vector is empty".to_owned(),
            ));
        }
        validate_cwd(&self.cwd)?;
        for argument in &self.argv {
            if argument.contains(&0) {
                return Err(ProtocolError::Malformed(
                    "command argument contains NUL byte".to_owned(),
                ));
            }
        }
        for entry in &self.env {
            validate_env_entry(&entry.key, &entry.value)?;
        }

        let mut payload = Vec::new();
        encode_length(&mut payload, self.argv.len())?;
        for argument in &self.argv {
            encode_bytes(&mut payload, argument)?;
        }
        encode_bytes(&mut payload, &self.cwd)?;
        encode_length(&mut payload, self.env.len())?;
        for entry in &self.env {
            encode_bytes(&mut payload, &entry.key)?;
            encode_bytes(&mut payload, &entry.value)?;
        }
        if payload.len() > MAX_COMMAND_PAYLOAD_BYTES {
            return Err(ProtocolError::Oversized {
                kind: KIND_COMMAND,
                limit: MAX_COMMAND_PAYLOAD_BYTES,
            });
        }
        Ok(payload)
    }
}

/// Child exit outcome carried in an exit status frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatusFrame {
    /// Child exited normally with this status code.
    Code(u32),
    /// Child was terminated by this signal number.
    Signal(u32),
}

impl ExitStatusFrame {
    /// Encodes the exit status payload.
    #[must_use]
    pub fn encode(self) -> Vec<u8> {
        let (kind, value) = match self {
            Self::Code(code) => (0_u8, code),
            Self::Signal(signal) => (1_u8, signal),
        };
        let mut payload = Vec::with_capacity(5);
        payload.push(kind);
        payload.extend_from_slice(&value.to_le_bytes());
        payload
    }

    /// Decodes and validates an exit status payload.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when the payload length or kind is
    /// invalid.
    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        let [kind, value @ ..] = payload else {
            return Err(ProtocolError::Malformed(
                "exit status payload is empty".to_owned(),
            ));
        };
        let bytes: [u8; 4] = value.try_into().map_err(|_| {
            ProtocolError::Malformed(format!(
                "exit status payload length {} is invalid",
                payload.len()
            ))
        })?;
        let value = u32::from_le_bytes(bytes);
        match kind {
            0 => Ok(Self::Code(value)),
            1 => Ok(Self::Signal(value)),
            _ => Err(ProtocolError::Malformed(format!(
                "unknown exit status kind 0x{kind:02x}"
            ))),
        }
    }
}

/// Classification of a structured forwarding error frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ForwardErrorKind {
    /// General runtime failure mapped to client exit status 1.
    Runtime = 0,
    /// Server-side working directory change failure mapped to exit status 1.
    Chdir = 1,
    /// Executable was not found (`ENOENT`), mapped to exit status 127.
    SpawnNotFound = 2,
    /// Any other executable spawn failure, mapped to exit status 126.
    SpawnOther = 3,
}

impl ForwardErrorKind {
    fn as_byte(self) -> u8 {
        match self {
            Self::Runtime => 0,
            Self::Chdir => 1,
            Self::SpawnNotFound => 2,
            Self::SpawnOther => 3,
        }
    }
}

impl TryFrom<u8> for ForwardErrorKind {
    type Error = ProtocolError;

    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        match byte {
            0 => Ok(Self::Runtime),
            1 => Ok(Self::Chdir),
            2 => Ok(Self::SpawnNotFound),
            3 => Ok(Self::SpawnOther),
            _ => Err(ProtocolError::Malformed(format!(
                "unknown error frame kind 0x{byte:02x}"
            ))),
        }
    }
}

impl From<ForwardErrorKind> for u8 {
    fn from(kind: ForwardErrorKind) -> Self {
        kind.as_byte()
    }
}

/// Structured forwarding error frame payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFrame {
    /// Error classification used by the client to choose a summary and status.
    pub kind: ForwardErrorKind,
    /// Human-readable cause text without the CLI prefix or summary.
    pub message: String,
}

impl ErrorFrame {
    /// Encodes the error payload as a kind byte followed by UTF-8 message bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(1 + self.message.len());
        payload.push(u8::from(self.kind));
        payload.extend_from_slice(self.message.as_bytes());
        payload
    }

    /// Decodes and validates an error payload.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when the payload is empty, has an
    /// unknown kind byte, or contains invalid UTF-8.
    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        let Some((&kind_byte, message_bytes)) = payload.split_first() else {
            return Err(ProtocolError::Malformed(
                "error frame payload is empty".to_owned(),
            ));
        };
        let kind = ForwardErrorKind::try_from(kind_byte)?;
        let message = std::str::from_utf8(message_bytes)
            .map_err(|_| ProtocolError::Malformed("error frame message is not UTF-8".to_owned()))?
            .to_owned();
        Ok(Self { kind, message })
    }
}

/// Encodes a signal frame payload.
#[must_use]
pub fn encode_signal(signal: i32) -> Vec<u8> {
    signal.to_le_bytes().to_vec()
}

/// Decodes and validates a signal frame payload.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the payload length or signal
/// number is invalid.
pub fn decode_signal(payload: &[u8]) -> Result<i32, ProtocolError> {
    let signal = i32::from_le_bytes(decode_four_bytes(payload, "signal")?);
    if signal <= 0 {
        return Err(ProtocolError::Malformed(format!(
            "invalid signal number {signal}"
        )));
    }
    Ok(signal)
}

/// Encodes a flow-control credit frame payload.
#[must_use]
pub fn encode_credit(bytes: u32) -> Vec<u8> {
    bytes.to_le_bytes().to_vec()
}

/// Decodes and validates a flow-control credit frame payload.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the payload is not exactly one
/// little-endian 32-bit byte count.
pub fn decode_credit(payload: &[u8]) -> Result<u32, ProtocolError> {
    decode_u32_payload(payload, "credit")
}

fn validate_cwd(cwd: &[u8]) -> Result<(), ProtocolError> {
    if cwd.is_empty() {
        return Err(ProtocolError::Malformed(
            "command working directory is empty".to_owned(),
        ));
    }
    if cwd.contains(&0) {
        return Err(ProtocolError::Malformed(
            "command working directory contains NUL byte".to_owned(),
        ));
    }
    if cwd.first() != Some(&b'/') {
        return Err(ProtocolError::Malformed(
            "command working directory is not absolute".to_owned(),
        ));
    }
    Ok(())
}

fn validate_env_entry(key: &[u8], value: &[u8]) -> Result<(), ProtocolError> {
    if key.is_empty() {
        return Err(ProtocolError::Malformed(
            "environment key is empty".to_owned(),
        ));
    }
    if key.contains(&b'=') {
        return Err(ProtocolError::Malformed(
            "environment key contains '='".to_owned(),
        ));
    }
    if key.contains(&0) || value.contains(&0) {
        return Err(ProtocolError::Malformed(
            "environment entry contains NUL byte".to_owned(),
        ));
    }
    Ok(())
}

fn encode_length(payload: &mut Vec<u8>, length: usize) -> Result<(), ProtocolError> {
    let length = u32::try_from(length).map_err(|_| ProtocolError::Oversized {
        kind: KIND_COMMAND,
        limit: MAX_COMMAND_PAYLOAD_BYTES,
    })?;
    payload.extend_from_slice(&length.to_le_bytes());
    Ok(())
}

fn encode_bytes(payload: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ProtocolError> {
    encode_length(payload, bytes.len())?;
    payload.extend_from_slice(bytes);
    Ok(())
}

struct PayloadCursor<'a> {
    payload: &'a [u8],
    position: usize,
}

impl<'a> PayloadCursor<'a> {
    fn new(payload: &'a [u8]) -> Self {
        Self {
            payload,
            position: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.payload.len().saturating_sub(self.position)
    }

    fn is_finished(&self) -> bool {
        self.position == self.payload.len()
    }

    fn read_u32(&mut self, field: &str) -> Result<u32, ProtocolError> {
        if self.remaining() < 4 {
            return Err(ProtocolError::Malformed(format!(
                "command frame is missing {field}"
            )));
        }
        let bytes = [
            self.payload[self.position],
            self.payload[self.position + 1],
            self.payload[self.position + 2],
            self.payload[self.position + 3],
        ];
        self.position += 4;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_length(&mut self, field: &str) -> Result<usize, ProtocolError> {
        let value = self.read_u32(field)?;
        usize::try_from(value)
            .map_err(|_| ProtocolError::Malformed(format!("{field} is too large")))
    }

    fn ensure_minimum_items(
        &self,
        count: usize,
        item_bytes: usize,
        field: &str,
    ) -> Result<(), ProtocolError> {
        let minimum = count
            .checked_mul(item_bytes)
            .ok_or_else(|| ProtocolError::Malformed(format!("{field} is too large")))?;
        if minimum > self.remaining() {
            return Err(ProtocolError::Malformed(format!(
                "command frame is missing {field} entries"
            )));
        }
        Ok(())
    }

    fn read_bytes(&mut self, field: &str) -> Result<Vec<u8>, ProtocolError> {
        let length = self.read_length(field)?;
        if length > self.remaining() {
            return Err(ProtocolError::Malformed(format!(
                "command frame is missing {field} bytes"
            )));
        }
        let end = self.position + length;
        let bytes = self.payload[self.position..end].to_vec();
        self.position = end;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{
        CREDIT_REPLENISH_BYTES, CommandFrame, CreditAllowance, EnvOverride, ErrorFrame,
        ExitStatusFrame, ForwardErrorKind, Frame, KIND_STDIN_DATA, MAX_COMMAND_PAYLOAD_BYTES,
        MAX_FRAME_PAYLOAD_BYTES, ProtocolError, decode_client_hello, decode_credit,
        decode_server_hello, decode_signal, encode_client_hello, encode_credit,
        encode_server_hello, encode_signal, read_frame, write_frame,
    };

    #[test]
    fn frame_round_trips_through_stream() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, KIND_STDIN_DATA, b"raw\xffbytes").expect("frame write");

        let frame = read_frame(&mut Cursor::new(bytes))
            .expect("frame read")
            .expect("frame must be present");
        let expected = Frame {
            kind: KIND_STDIN_DATA,
            payload: b"raw\xffbytes".to_vec(),
        };

        assert_eq!(
            frame, expected,
            "input: raw stdin frame; expected: {expected:?}; actual: {frame:?}"
        );
    }

    #[test]
    fn non_command_payload_over_limit_is_rejected() {
        let payload = vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1];
        let mut bytes = Vec::new();
        let error = write_frame(&mut bytes, KIND_STDIN_DATA, &payload)
            .expect_err("oversized data frame must be rejected");

        assert!(
            matches!(error, ProtocolError::Oversized { .. }),
            "input: payload length {}; expected: oversized error; actual: {error}",
            payload.len()
        );
    }

    #[test]
    fn command_frame_round_trips_raw_argv_cwd_and_env() {
        let command = CommandFrame {
            argv: vec![b"/bin/tool".to_vec(), vec![0xff, b'a']],
            cwd: b"/tmp/project".to_vec(),
            env: vec![EnvOverride {
                key: b"RAW_KEY".to_vec(),
                value: vec![b'v', 0xfe],
            }],
        };

        let payload = command.encode().expect("command frame should encode");
        let decoded = CommandFrame::decode(&payload).expect("command frame should decode");

        assert_eq!(
            decoded, command,
            "input: raw argv, cwd, and env command frame; expected: {command:?}; actual: {decoded:?}"
        );
    }

    #[test]
    fn command_frame_rejects_relative_cwd() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&5_u32.to_le_bytes());
        payload.extend_from_slice(b"/bin/");
        payload.extend_from_slice(&8_u32.to_le_bytes());
        payload.extend_from_slice(b"relative");
        payload.extend_from_slice(&0_u32.to_le_bytes());

        let error = CommandFrame::decode(&payload)
            .expect_err("relative cwd command frame must be rejected");

        assert!(
            matches!(error, ProtocolError::Malformed(_)),
            "input: relative cwd payload; expected: malformed decode error; actual: {error}"
        );
        let relative = CommandFrame {
            argv: vec![b"/bin/true".to_vec()],
            cwd: b"relative".to_vec(),
            env: Vec::new(),
        };
        let encoded = relative.encode();
        assert!(
            matches!(encoded, Err(ProtocolError::Malformed(_))),
            "input: relative cwd command encode; expected: malformed encode error; actual: {encoded:?}"
        );
    }

    #[test]
    fn command_payload_over_one_mebibyte_frame_limit_is_rejected() {
        let command = CommandFrame {
            argv: vec![b"x".to_vec(), vec![b'a'; MAX_COMMAND_PAYLOAD_BYTES - 16]],
            cwd: b"/".to_vec(),
            env: Vec::new(),
        };

        let encoded = command.encode();

        assert!(
            encoded
                .as_ref()
                .is_err_and(|error| matches!(error, ProtocolError::Oversized { .. })),
            "input: command payload over 1 MiB cap; expected: oversized error; actual: {encoded:?}"
        );
    }

    #[test]
    fn handshake_payloads_round_trip_and_validate_magic() {
        let hello = encode_client_hello(7);
        let decoded_version = decode_client_hello(&hello).expect("client hello should decode");
        assert_eq!(
            decoded_version, 7,
            "input: encoded client hello version 7; expected: 7; actual: {decoded_version}"
        );
        let mut wrong_magic = hello;
        wrong_magic[0] ^= 0xff;
        let magic_result = decode_client_hello(&wrong_magic);
        assert!(
            matches!(magic_result, Err(ProtocolError::Malformed(_))),
            "input: client hello with corrupted magic; expected: malformed error; actual: {magic_result:?}"
        );
        let server = encode_server_hello(3);
        let server_version = decode_server_hello(&server).expect("server hello should decode");
        assert_eq!(
            server_version, 3,
            "input: encoded server hello version 3; expected: 3; actual: {server_version}"
        );
    }

    #[test]
    fn exit_error_signal_and_credit_frames_validate_payloads() {
        for status in [ExitStatusFrame::Code(42), ExitStatusFrame::Signal(9)] {
            let decoded =
                ExitStatusFrame::decode(&status.encode()).expect("exit status should decode");
            assert_eq!(
                decoded, status,
                "input: exit status frame {status:?}; expected: {status:?}; actual: {decoded:?}"
            );
        }
        let error = ErrorFrame {
            kind: ForwardErrorKind::SpawnNotFound,
            message: "No such file or directory".to_owned(),
        };
        let decoded_error = ErrorFrame::decode(&error.encode()).expect("error frame should decode");
        assert_eq!(
            decoded_error, error,
            "input: spawn-not-found error frame; expected: {error:?}; actual: {decoded_error:?}"
        );
        let signal = decode_signal(&encode_signal(15)).expect("signal should decode");
        assert_eq!(
            signal, 15,
            "input: encoded signal 15; expected: 15; actual: {signal}"
        );
        let credit = decode_credit(&encode_credit(1024)).expect("credit should decode");
        assert_eq!(
            credit, 1024,
            "input: encoded credit 1024; expected: 1024; actual: {credit}"
        );
    }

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
