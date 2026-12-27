//! Versioned bidirectional forwarding protocol between `moat` and `moat-server`.
//!
//! Every frame is a one-byte kind, a little-endian 32-bit payload length, and
//! the payload bytes. Data and control frame payloads are capped at 64 KiB;
//! command frames are capped at 1 MiB in total including the frame header.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::sync::{Mutex, PoisonError};

use thiserror::Error;

/// Current forwarding protocol version exchanged in the handshake.
pub const PROTOCOL_VERSION: u32 = 1;

/// Magic bytes identifying a client speaking the forwarding protocol.
pub const PROTOCOL_MAGIC: &[u8; 8] = b"nix-moat";

/// Fixed frame header length: one kind byte plus a little-endian `u32` length.
const FRAME_HEADER_BYTES: usize = 5;

/// Maximum payload size for data and control frames.
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum total size of a command frame, including its header.
const MAX_COMMAND_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum payload size for a command frame.
const MAX_COMMAND_PAYLOAD_BYTES: usize = MAX_COMMAND_FRAME_BYTES - FRAME_HEADER_BYTES;

/// Implicit credit window available in each data direction at session start.
pub const INITIAL_CREDIT_BYTES: u32 = 256 * 1024;

/// Consumed bytes a receiver accumulates before granting replacement credit.
pub const CREDIT_REPLENISH_BYTES: u32 = 64 * 1024;

/// One decoded wire frame.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawFrame {
    kind: u8,
    payload: Vec<u8>,
}

/// Semantic identity of a frame kind on the protocol wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// Client-to-server handshake hello.
    ClientHello,
    /// Server-to-client handshake hello.
    ServerHello,
    /// Forwarded command request.
    Command,
    /// Client-to-server stdin data.
    StdinData,
    /// Client-to-server stdin end-of-file marker.
    StdinEof,
    /// Server-to-client stdout data.
    StdoutData,
    /// Server-to-client stderr data.
    StderrData,
    /// Signal to relay to the forwarded command.
    Signal,
    /// Forwarded command exit status.
    ExitStatus,
    /// Structured forwarding error.
    Error,
    /// Server liveness probe.
    Probe,
    /// Client liveness probe response.
    Pong,
    /// Flow-control credit grant.
    Credit,
    /// A wire kind byte that is not part of protocol v1.
    Unknown(u8),
}

impl FrameKind {
    fn from_wire(kind: u8) -> Self {
        match kind {
            0x01 => Self::ClientHello,
            0x02 => Self::ServerHello,
            0x03 => Self::Command,
            0x04 => Self::StdinData,
            0x05 => Self::StdinEof,
            0x06 => Self::StdoutData,
            0x07 => Self::StderrData,
            0x08 => Self::Signal,
            0x09 => Self::ExitStatus,
            0x0a => Self::Error,
            0x0b => Self::Probe,
            0x0c => Self::Pong,
            0x0d => Self::Credit,
            other => Self::Unknown(other),
        }
    }

    /// Returns the protocol v1 wire kind byte for this frame kind.
    #[must_use]
    pub fn wire_kind(self) -> u8 {
        match self {
            Self::ClientHello => 0x01,
            Self::ServerHello => 0x02,
            Self::Command => 0x03,
            Self::StdinData => 0x04,
            Self::StdinEof => 0x05,
            Self::StdoutData => 0x06,
            Self::StderrData => 0x07,
            Self::Signal => 0x08,
            Self::ExitStatus => 0x09,
            Self::Error => 0x0a,
            Self::Probe => 0x0b,
            Self::Pong => 0x0c,
            Self::Credit => 0x0d,
            Self::Unknown(kind) => kind,
        }
    }
}

/// A framing, validation, or frame I/O error.
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// An underlying stream I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// The frame payload was structurally invalid.
    #[error("malformed frame: {0}")]
    Malformed(String),
    /// The stream ended before a complete frame arrived.
    #[error("truncated frame")]
    Truncated,
    /// The frame exceeded the limit for its kind.
    #[error("oversized frame kind 0x{kind:02x} (payload limit {limit} bytes)")]
    Oversized {
        /// Frame kind of the oversized frame.
        kind: u8,
        /// Maximum permitted payload length for the kind.
        limit: usize,
    },
}

/// A typed frame read failure with frame-kind context when framing completed.
#[derive(Debug, Error)]
pub enum FrameReadError {
    /// A transport or framing error occurred before a complete frame was available.
    #[error(transparent)]
    Framing(ProtocolError),
    /// A complete frame was rejected during direction or payload validation.
    #[error("{error}")]
    InvalidFrame {
        /// Kind of the rejected frame.
        kind: FrameKind,
        /// Underlying protocol validation error.
        error: ProtocolError,
    },
}

impl FrameReadError {
    fn into_protocol_error(self) -> ProtocolError {
        match self {
            Self::Framing(error) | Self::InvalidFrame { error, .. } => error,
        }
    }
}

/// Serializes frame writes for one connection inside the protocol module.
///
/// Each [`FrameWriter::send`] holds the lock while writing and flushing one
/// complete frame so concurrent writers never interleave bytes mid-frame.
#[derive(Debug)]
struct FrameWriter<W> {
    writer: Mutex<W>,
}

impl<W: Write> FrameWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            writer: Mutex::new(writer),
        }
    }

    fn send(&self, kind: u8, payload: &[u8]) -> Result<(), ProtocolError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        write_frame(&mut *writer, kind, payload)
    }
}

fn max_payload_for(kind: u8) -> usize {
    wire_entry_for_kind(kind).map_or(MAX_FRAME_PAYLOAD_BYTES, |entry| entry.max_payload)
}

fn read_frame<R: Read>(reader: &mut R) -> Result<Option<RawFrame>, ProtocolError> {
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
    Ok(Some(RawFrame { kind, payload }))
}

fn write_frame<W: Write>(writer: &mut W, kind: u8, payload: &[u8]) -> Result<(), ProtocolError> {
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
    fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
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

    fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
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
                kind: PayloadRule::Command.kind(),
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
    fn encode(self) -> Vec<u8> {
        let (kind, value) = match self {
            Self::Code(code) => (0_u8, code),
            Self::Signal(signal) => (1_u8, signal),
        };
        let mut payload = Vec::with_capacity(5);
        payload.push(kind);
        payload.extend_from_slice(&value.to_le_bytes());
        payload
    }

    fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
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

    fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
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

/// Structured forwarding error frame payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFrame {
    /// Error classification used by the client to choose a summary and status.
    pub kind: ForwardErrorKind,
    /// Human-readable cause text without the CLI prefix or summary.
    pub message: String,
}

impl ErrorFrame {
    fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(1 + self.message.len());
        payload.push(self.kind.as_byte());
        payload.extend_from_slice(self.message.as_bytes());
        payload
    }

    fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        let Some((&kind_byte, message_bytes)) = payload.split_first() else {
            return Err(ProtocolError::Malformed(
                "error frame payload is empty".to_owned(),
            ));
        };
        let kind = ForwardErrorKind::from_byte(kind_byte)?;
        let message = std::str::from_utf8(message_bytes)
            .map_err(|_| ProtocolError::Malformed("error frame message is not UTF-8".to_owned()))?
            .to_owned();
        Ok(Self { kind, message })
    }
}

/// A frame sent from the moat client to the moat server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame {
    /// Client protocol magic and version handshake.
    Hello {
        /// Protocol version advertised by the client.
        version: u32,
    },
    /// Forwarded command to run on the server.
    Command(CommandFrame),
    /// Raw stdin bytes for the forwarded command.
    StdinData(Vec<u8>),
    /// End-of-file marker for forwarded stdin.
    StdinEof,
    /// Signal number to relay to the forwarded command.
    Signal(i32),
    /// Response to a server liveness probe.
    Pong,
    /// Additional flow-control credit for server-to-client output.
    Credit(u32),
}

/// A frame sent from the moat server to the moat client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerFrame {
    /// Server protocol version handshake.
    Hello {
        /// Protocol version advertised by the server.
        version: u32,
    },
    /// Raw child stdout bytes.
    StdoutData(Vec<u8>),
    /// Raw child stderr bytes.
    StderrData(Vec<u8>),
    /// Child exit outcome.
    ExitStatus(ExitStatusFrame),
    /// Structured forwarding failure.
    Error(ErrorFrame),
    /// Liveness probe requiring a client pong.
    Probe,
    /// Additional flow-control credit for client-to-server stdin.
    Credit(u32),
}

impl ClientFrame {
    /// Validates this frame's payload and size against the wire table without
    /// writing any bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when the frame payload is invalid
    /// or [`ProtocolError::Oversized`] when the payload exceeds the limit for
    /// its kind.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        self.encode_validated().map(|_| ())
    }

    /// Returns the semantic frame kind for this frame.
    #[must_use]
    pub fn kind(&self) -> FrameKind {
        match self {
            Self::Hello { .. } => FrameKind::ClientHello,
            Self::Command(_) => FrameKind::Command,
            Self::StdinData(_) => FrameKind::StdinData,
            Self::StdinEof => FrameKind::StdinEof,
            Self::Signal(_) => FrameKind::Signal,
            Self::Pong => FrameKind::Pong,
            Self::Credit(_) => FrameKind::Credit,
        }
    }

    fn encode_validated(&self) -> Result<(u8, Cow<'_, [u8]>), ProtocolError> {
        let (kind, payload) = self.encode_wire_payload()?;
        let entry = wire_entry_for_direction(kind, Direction::ClientToServer)?;
        entry.validate(&payload)?;
        Ok((kind, payload))
    }

    fn encode_wire_payload(&self) -> Result<(u8, Cow<'_, [u8]>), ProtocolError> {
        Ok(match self {
            Self::Hello { version } => {
                let mut payload = Vec::with_capacity(PROTOCOL_MAGIC.len() + 4);
                payload.extend_from_slice(PROTOCOL_MAGIC);
                payload.extend_from_slice(&version.to_le_bytes());
                (PayloadRule::ClientHello.kind(), Cow::Owned(payload))
            }
            Self::Command(command) => (PayloadRule::Command.kind(), Cow::Owned(command.encode()?)),
            Self::StdinData(bytes) => (
                PayloadRule::StdinData.kind(),
                Cow::Borrowed(bytes.as_slice()),
            ),
            Self::StdinEof => (PayloadRule::StdinEof.kind(), Cow::Borrowed(&[])),
            Self::Signal(signal) => (
                PayloadRule::Signal.kind(),
                Cow::Owned(signal.to_le_bytes().to_vec()),
            ),
            Self::Pong => (PayloadRule::Pong.kind(), Cow::Borrowed(&[])),
            Self::Credit(bytes) => (
                PayloadRule::Credit.kind(),
                Cow::Owned(bytes.to_le_bytes().to_vec()),
            ),
        })
    }
}

impl ServerFrame {
    /// Returns the semantic frame kind for this frame.
    #[must_use]
    pub fn kind(&self) -> FrameKind {
        match self {
            Self::Hello { .. } => FrameKind::ServerHello,
            Self::StdoutData(_) => FrameKind::StdoutData,
            Self::StderrData(_) => FrameKind::StderrData,
            Self::ExitStatus(_) => FrameKind::ExitStatus,
            Self::Error(_) => FrameKind::Error,
            Self::Probe => FrameKind::Probe,
            Self::Credit(_) => FrameKind::Credit,
        }
    }

    fn encode_wire_payload(&self) -> (u8, Cow<'_, [u8]>) {
        match self {
            Self::Hello { version } => (
                PayloadRule::ServerHello.kind(),
                Cow::Owned(version.to_le_bytes().to_vec()),
            ),
            Self::StdoutData(bytes) => (
                PayloadRule::StdoutData.kind(),
                Cow::Borrowed(bytes.as_slice()),
            ),
            Self::StderrData(bytes) => (
                PayloadRule::StderrData.kind(),
                Cow::Borrowed(bytes.as_slice()),
            ),
            Self::ExitStatus(status) => {
                (PayloadRule::ExitStatus.kind(), Cow::Owned(status.encode()))
            }
            Self::Error(error) => (PayloadRule::Error.kind(), Cow::Owned(error.encode())),
            Self::Probe => (PayloadRule::Probe.kind(), Cow::Borrowed(&[])),
            Self::Credit(bytes) => (
                PayloadRule::Credit.kind(),
                Cow::Owned(bytes.to_le_bytes().to_vec()),
            ),
        }
    }

    fn encode_validated(&self) -> Result<(u8, Cow<'_, [u8]>), ProtocolError> {
        let (kind, payload) = self.encode_wire_payload();
        let entry = wire_entry_for_direction(kind, Direction::ServerToClient)?;
        entry.validate(&payload)?;
        Ok((kind, payload))
    }
}

/// Serializes typed writes of client-to-server frames on one connection.
///
/// Each [`ClientFrameWriter::send`] holds the lock while writing and flushing
/// one complete frame so concurrent writers never interleave bytes mid-frame.
#[derive(Debug)]
pub struct ClientFrameWriter<W> {
    writer: FrameWriter<W>,
}

impl<W: Write> ClientFrameWriter<W> {
    /// Wraps `writer` in a serialized client-to-server frame writer.
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self {
            writer: FrameWriter::new(writer),
        }
    }

    /// Validates, writes, and flushes one complete client-to-server frame.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when the frame payload is invalid,
    /// [`ProtocolError::Oversized`] when the payload exceeds the limit for its
    /// kind, or [`ProtocolError::Io`] when writing or flushing fails.
    pub fn send(&self, frame: &ClientFrame) -> Result<(), ProtocolError> {
        let (kind, payload) = frame.encode_validated()?;
        self.writer.send(kind, payload.as_ref())
    }
}

/// Serializes typed writes of server-to-client frames on one connection.
///
/// Each [`ServerFrameWriter::send`] holds the lock while writing and flushing
/// one complete frame so concurrent writers never interleave bytes mid-frame.
#[derive(Debug)]
pub struct ServerFrameWriter<W> {
    writer: FrameWriter<W>,
}

impl<W: Write> ServerFrameWriter<W> {
    /// Wraps `writer` in a serialized server-to-client frame writer.
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self {
            writer: FrameWriter::new(writer),
        }
    }

    /// Validates, writes, and flushes one complete server-to-client frame.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Malformed`] when the frame payload is invalid,
    /// [`ProtocolError::Oversized`] when the payload exceeds the limit for its
    /// kind, or [`ProtocolError::Io`] when writing or flushing fails.
    pub fn send(&self, frame: &ServerFrame) -> Result<(), ProtocolError> {
        let (kind, payload) = frame.encode_validated()?;
        self.writer.send(kind, payload.as_ref())
    }
}

/// Reads one typed client-to-server frame from `reader`.
///
/// Returns `Ok(None)` when the stream ends cleanly before any frame header
/// byte arrives. Validation is stateless and does not track per-connection
/// flow control, stdin EOF, or liveness state.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the frame kind is unknown or not a
/// client-to-server frame, or when its payload is invalid,
/// [`ProtocolError::Truncated`] when the stream ends mid-frame,
/// [`ProtocolError::Oversized`] when the frame exceeds the limit for its kind,
/// and [`ProtocolError::Io`] for other read failures.
pub fn read_client_frame<R: Read>(reader: &mut R) -> Result<Option<ClientFrame>, ProtocolError> {
    read_client_frame_with_context(reader).map_err(FrameReadError::into_protocol_error)
}

/// Reads one typed client-to-server frame with frame-kind context on rejection.
///
/// Returns `Ok(None)` when the stream ends cleanly before any frame header
/// byte arrives. Validation is stateless and does not track per-connection
/// flow control, stdin EOF, or liveness state.
///
/// # Errors
///
/// Returns [`FrameReadError::Framing`] for stream I/O, truncation, or oversized
/// frames, and [`FrameReadError::InvalidFrame`] when a complete frame has an
/// unknown or wrong-direction kind or an invalid payload.
pub fn read_client_frame_with_context<R: Read>(
    reader: &mut R,
) -> Result<Option<ClientFrame>, FrameReadError> {
    read_typed_frame(reader, Direction::ClientToServer, |payload| {
        client_frame_from_payload(payload)
    })
}

/// Reads one typed server-to-client frame from `reader`.
///
/// Returns `Ok(None)` when the stream ends cleanly before any frame header
/// byte arrives. Validation is stateless and does not track per-connection
/// flow control, stdin EOF, or liveness state.
///
/// # Errors
///
/// Returns [`ProtocolError::Malformed`] when the frame kind is unknown or not a
/// server-to-client frame, or when its payload is invalid,
/// [`ProtocolError::Truncated`] when the stream ends mid-frame,
/// [`ProtocolError::Oversized`] when the frame exceeds the limit for its kind,
/// and [`ProtocolError::Io`] for other read failures.
pub fn read_server_frame<R: Read>(reader: &mut R) -> Result<Option<ServerFrame>, ProtocolError> {
    read_server_frame_with_context(reader).map_err(FrameReadError::into_protocol_error)
}

/// Reads one typed server-to-client frame with frame-kind context on rejection.
///
/// Returns `Ok(None)` when the stream ends cleanly before any frame header
/// byte arrives. Validation is stateless and does not track per-connection
/// flow control, stdin EOF, or liveness state.
///
/// # Errors
///
/// Returns [`FrameReadError::Framing`] for stream I/O, truncation, or oversized
/// frames, and [`FrameReadError::InvalidFrame`] when a complete frame has an
/// unknown or wrong-direction kind or an invalid payload.
pub fn read_server_frame_with_context<R: Read>(
    reader: &mut R,
) -> Result<Option<ServerFrame>, FrameReadError> {
    read_typed_frame(reader, Direction::ServerToClient, |payload| {
        server_frame_from_payload(payload)
    })
}

fn read_typed_frame<R: Read, T>(
    reader: &mut R,
    direction: Direction,
    convert: impl FnOnce(DecodedPayload) -> Option<T>,
) -> Result<Option<T>, FrameReadError> {
    let Some(frame) = read_frame(reader).map_err(FrameReadError::Framing)? else {
        return Ok(None);
    };
    let kind = FrameKind::from_wire(frame.kind);
    let entry = wire_entry_for_direction(frame.kind, direction)
        .map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    let payload = entry
        .decode(frame.payload)
        .map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    convert(payload)
        .map(Some)
        .ok_or_else(|| FrameReadError::InvalidFrame {
            kind,
            error: ProtocolError::Malformed("frame kind is not valid in this direction".to_owned()),
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    ClientToServer,
    ServerToClient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadRule {
    ClientHello,
    ServerHello,
    Command,
    StdinData,
    StdinEof,
    StdoutData,
    StderrData,
    Signal,
    ExitStatus,
    Error,
    Probe,
    Pong,
    Credit,
}

#[derive(Debug, Clone, Copy)]
struct WireEntry {
    direction: Direction,
    max_payload: usize,
    payload: PayloadRule,
}

#[derive(Debug)]
enum DecodedPayload {
    ClientHello(u32),
    ServerHello(u32),
    Command(CommandFrame),
    StdinData(Vec<u8>),
    StdinEof,
    StdoutData(Vec<u8>),
    StderrData(Vec<u8>),
    Signal(i32),
    ExitStatus(ExitStatusFrame),
    Error(ErrorFrame),
    Probe,
    Pong,
    Credit(u32),
}

static WIRE_TABLE: &[WireEntry] = &[
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::ClientHello,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::ServerHello,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_COMMAND_PAYLOAD_BYTES,
        payload: PayloadRule::Command,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::StdinData,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::StdinEof,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::StdoutData,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::StderrData,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Signal,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::ExitStatus,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Error,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Probe,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Pong,
    },
    WireEntry {
        direction: Direction::ClientToServer,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Credit,
    },
    WireEntry {
        direction: Direction::ServerToClient,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        payload: PayloadRule::Credit,
    },
];

fn wire_entry_for_kind(kind: u8) -> Option<&'static WireEntry> {
    WIRE_TABLE.iter().find(|entry| entry.payload.kind() == kind)
}

fn wire_entry(kind: u8, direction: Direction) -> Option<&'static WireEntry> {
    WIRE_TABLE
        .iter()
        .find(|entry| entry.payload.kind() == kind && entry.direction == direction)
}

fn wire_entry_for_direction(
    kind: u8,
    direction: Direction,
) -> Result<&'static WireEntry, ProtocolError> {
    if let Some(entry) = wire_entry(kind, direction) {
        return Ok(entry);
    }
    if WIRE_TABLE.iter().any(|entry| entry.payload.kind() == kind) {
        Err(ProtocolError::Malformed(
            "frame kind is not valid in this direction".to_owned(),
        ))
    } else {
        Err(ProtocolError::Malformed("unknown frame kind".to_owned()))
    }
}

impl WireEntry {
    fn validate(&self, payload: &[u8]) -> Result<(), ProtocolError> {
        if payload.len() > self.max_payload {
            return Err(ProtocolError::Oversized {
                kind: self.payload.kind(),
                limit: self.max_payload,
            });
        }
        self.payload.validate(payload)
    }

    fn decode(&self, payload: Vec<u8>) -> Result<DecodedPayload, ProtocolError> {
        self.payload.decode(payload)
    }
}

impl PayloadRule {
    fn kind(self) -> u8 {
        match self {
            Self::ClientHello => 0x01,
            Self::ServerHello => 0x02,
            Self::Command => 0x03,
            Self::StdinData => 0x04,
            Self::StdinEof => 0x05,
            Self::StdoutData => 0x06,
            Self::StderrData => 0x07,
            Self::Signal => 0x08,
            Self::ExitStatus => 0x09,
            Self::Error => 0x0a,
            Self::Probe => 0x0b,
            Self::Pong => 0x0c,
            Self::Credit => 0x0d,
        }
    }

    fn validate(self, payload: &[u8]) -> Result<(), ProtocolError> {
        match self {
            Self::ClientHello => Self::decode_client_hello(payload).map(|_| ()),
            Self::ServerHello => Self::decode_server_hello(payload).map(|_| ()),
            Self::Command => CommandFrame::decode(payload).map(|_| ()),
            Self::StdinData | Self::StdoutData | Self::StderrData => Ok(()),
            Self::StdinEof => validate_empty_payload(payload, "stdin EOF payload is not empty"),
            Self::Signal => Self::decode_signal(payload).map(|_| ()),
            Self::ExitStatus => ExitStatusFrame::decode(payload).map(|_| ()),
            Self::Error => ErrorFrame::decode(payload).map(|_| ()),
            Self::Probe => validate_empty_payload(payload, "probe frame payload is not empty"),
            Self::Pong => validate_empty_payload(payload, "pong payload is not empty"),
            Self::Credit => Self::decode_credit(payload).map(|_| ()),
        }
    }

    fn decode(self, payload: Vec<u8>) -> Result<DecodedPayload, ProtocolError> {
        match self {
            Self::ClientHello => {
                Self::decode_client_hello(&payload).map(DecodedPayload::ClientHello)
            }
            Self::ServerHello => {
                Self::decode_server_hello(&payload).map(DecodedPayload::ServerHello)
            }
            Self::Command => CommandFrame::decode(&payload).map(DecodedPayload::Command),
            Self::StdinData => Ok(DecodedPayload::StdinData(payload)),
            Self::StdinEof => {
                validate_empty_payload(&payload, "stdin EOF payload is not empty")?;
                Ok(DecodedPayload::StdinEof)
            }
            Self::StdoutData => Ok(DecodedPayload::StdoutData(payload)),
            Self::StderrData => Ok(DecodedPayload::StderrData(payload)),
            Self::Signal => Self::decode_signal(&payload).map(DecodedPayload::Signal),
            Self::ExitStatus => ExitStatusFrame::decode(&payload).map(DecodedPayload::ExitStatus),
            Self::Error => ErrorFrame::decode(&payload).map(DecodedPayload::Error),
            Self::Probe => {
                validate_empty_payload(&payload, "probe frame payload is not empty")?;
                Ok(DecodedPayload::Probe)
            }
            Self::Pong => {
                validate_empty_payload(&payload, "pong payload is not empty")?;
                Ok(DecodedPayload::Pong)
            }
            Self::Credit => Self::decode_credit(&payload).map(DecodedPayload::Credit),
        }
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
        Ok(u32::from_le_bytes(Self::decode_four_bytes(payload, name)?))
    }

    fn decode_client_hello(payload: &[u8]) -> Result<u32, ProtocolError> {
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
        Self::decode_u32_payload(&payload[PROTOCOL_MAGIC.len()..], "client hello version")
    }

    fn decode_server_hello(payload: &[u8]) -> Result<u32, ProtocolError> {
        Self::decode_u32_payload(payload, "server hello")
    }

    fn decode_signal(payload: &[u8]) -> Result<i32, ProtocolError> {
        let signal = i32::from_le_bytes(Self::decode_four_bytes(payload, "signal")?);
        if signal <= 0 {
            return Err(ProtocolError::Malformed(format!(
                "invalid signal number {signal}"
            )));
        }
        Ok(signal)
    }

    fn decode_credit(payload: &[u8]) -> Result<u32, ProtocolError> {
        Self::decode_u32_payload(payload, "credit")
    }
}

fn validate_empty_payload(payload: &[u8], message: &'static str) -> Result<(), ProtocolError> {
    if payload.is_empty() {
        Ok(())
    } else {
        Err(ProtocolError::Malformed(message.to_owned()))
    }
}

fn client_frame_from_payload(payload: DecodedPayload) -> Option<ClientFrame> {
    match payload {
        DecodedPayload::ClientHello(version) => Some(ClientFrame::Hello { version }),
        DecodedPayload::Command(command) => Some(ClientFrame::Command(command)),
        DecodedPayload::StdinData(bytes) => Some(ClientFrame::StdinData(bytes)),
        DecodedPayload::StdinEof => Some(ClientFrame::StdinEof),
        DecodedPayload::Signal(signal) => Some(ClientFrame::Signal(signal)),
        DecodedPayload::Pong => Some(ClientFrame::Pong),
        DecodedPayload::Credit(bytes) => Some(ClientFrame::Credit(bytes)),
        DecodedPayload::ServerHello(_)
        | DecodedPayload::StdoutData(_)
        | DecodedPayload::StderrData(_)
        | DecodedPayload::ExitStatus(_)
        | DecodedPayload::Error(_)
        | DecodedPayload::Probe => None,
    }
}

fn server_frame_from_payload(payload: DecodedPayload) -> Option<ServerFrame> {
    match payload {
        DecodedPayload::ServerHello(version) => Some(ServerFrame::Hello { version }),
        DecodedPayload::StdoutData(bytes) => Some(ServerFrame::StdoutData(bytes)),
        DecodedPayload::StderrData(bytes) => Some(ServerFrame::StderrData(bytes)),
        DecodedPayload::ExitStatus(status) => Some(ServerFrame::ExitStatus(status)),
        DecodedPayload::Error(error) => Some(ServerFrame::Error(error)),
        DecodedPayload::Probe => Some(ServerFrame::Probe),
        DecodedPayload::Credit(bytes) => Some(ServerFrame::Credit(bytes)),
        DecodedPayload::ClientHello(_)
        | DecodedPayload::Command(_)
        | DecodedPayload::StdinData(_)
        | DecodedPayload::StdinEof
        | DecodedPayload::Signal(_)
        | DecodedPayload::Pong => None,
    }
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
        kind: PayloadRule::Command.kind(),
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
        ClientFrame, ClientFrameWriter, CommandFrame, EnvOverride, ErrorFrame, ExitStatusFrame,
        ForwardErrorKind, FrameKind, FrameReadError, MAX_COMMAND_PAYLOAD_BYTES,
        MAX_FRAME_PAYLOAD_BYTES, ProtocolError, ServerFrame, ServerFrameWriter, read_client_frame,
        read_client_frame_with_context, read_server_frame, read_server_frame_with_context,
        write_frame,
    };

    #[test]
    fn non_command_payload_over_limit_is_rejected() {
        let payload = vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1];
        let mut bytes = Vec::new();
        let error = ClientFrameWriter::new(&mut bytes)
            .send(&ClientFrame::StdinData(payload.clone()))
            .expect_err("oversized data frame must be rejected");

        assert!(
            matches!(
                error,
                ProtocolError::Oversized {
                    kind: 0x04,
                    limit: MAX_FRAME_PAYLOAD_BYTES,
                }
            ),
            "input: payload length {}; expected: oversized error; actual: {error}",
            payload.len()
        );
        assert!(
            bytes.is_empty(),
            "input: payload length {}; expected: no wire bytes written; actual: {bytes:?}",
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
        let frame = ClientFrame::Command(command);
        let mut bytes = Vec::new();
        ClientFrameWriter::new(&mut bytes)
            .send(&frame)
            .expect("command frame should send");

        let decoded = read_client_frame(&mut Cursor::new(bytes))
            .expect("command frame should read")
            .expect("command frame must be present");

        assert_eq!(
            decoded, frame,
            "input: raw argv, cwd, and env command frame; expected: {frame:?}; actual: {decoded:?}"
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

        let error = read_client_frame(&mut Cursor::new(raw_frame_bytes(0x03, &payload)))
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
        let mut bytes = Vec::new();
        let encoded = ClientFrameWriter::new(&mut bytes).send(&ClientFrame::Command(relative));
        assert!(
            matches!(encoded, Err(ProtocolError::Malformed(_))),
            "input: relative cwd command encode; expected: malformed encode error; actual: {encoded:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: relative cwd command encode; expected: no wire bytes written; actual: {bytes:?}"
        );
    }

    #[test]
    fn command_payload_over_one_mebibyte_frame_limit_is_rejected() {
        let command = CommandFrame {
            argv: vec![b"x".to_vec(), vec![b'a'; MAX_COMMAND_PAYLOAD_BYTES - 16]],
            cwd: b"/".to_vec(),
            env: Vec::new(),
        };

        let mut bytes = Vec::new();
        let encoded = ClientFrameWriter::new(&mut bytes).send(&ClientFrame::Command(command));

        assert!(
            encoded
                .as_ref()
                .is_err_and(|error| matches!(error, ProtocolError::Oversized { .. })),
            "input: command payload over 1 MiB cap; expected: oversized error; actual: {encoded:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: command payload over 1 MiB cap; expected: no wire bytes written; actual: {bytes:?}"
        );
    }

    #[test]
    fn handshake_frames_validate_magic_and_length() {
        let wrong_magic = raw_frame_bytes(0x01, b"bad");
        let magic_result = read_client_frame(&mut Cursor::new(wrong_magic));
        assert!(
            matches!(magic_result, Err(ProtocolError::Malformed(_))),
            "input: client hello with bad payload; expected: malformed error; actual: {magic_result:?}"
        );

        let bad_server_hello = raw_frame_bytes(0x02, b"\x01\x00");
        let server_result = read_server_frame(&mut Cursor::new(bad_server_hello));
        assert!(
            matches!(server_result, Err(ProtocolError::Malformed(_))),
            "input: server hello with short payload; expected: malformed error; actual: {server_result:?}"
        );
    }

    fn raw_frame_bytes(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, kind, payload).expect("raw frame should encode");
        bytes
    }

    #[test]
    fn typed_client_frames_round_trip_through_writer_and_reader() {
        let frames = [
            ClientFrame::Hello { version: 1 },
            ClientFrame::Command(CommandFrame {
                argv: vec![b"/bin/tool".to_vec(), vec![0xff, b'a']],
                cwd: b"/tmp/project".to_vec(),
                env: vec![EnvOverride {
                    key: b"RAW_KEY".to_vec(),
                    value: vec![b'v', 0xfe],
                }],
            }),
            ClientFrame::StdinData(b"raw\xffinput".to_vec()),
            ClientFrame::StdinEof,
            ClientFrame::Signal(15),
            ClientFrame::Pong,
            ClientFrame::Credit(4096),
        ];
        let mut bytes = Vec::new();
        {
            let writer = ClientFrameWriter::new(&mut bytes);
            for frame in &frames {
                writer
                    .send(frame)
                    .expect("client frame should send through typed writer");
            }
        }

        let mut cursor = Cursor::new(bytes);
        for expected in &frames {
            let actual = read_client_frame(&mut cursor)
                .expect("typed client frame should read")
                .expect("client frame must be present");
            assert_eq!(
                &actual, expected,
                "input: typed client frame round-trip; expected: {expected:?}; actual: {actual:?}"
            );
        }
        let end = read_client_frame(&mut cursor).expect("clean stream end should read");
        assert!(
            end.is_none(),
            "input: stream ending after client frames; expected: no frame; actual: {end:?}"
        );
    }

    #[test]
    fn typed_server_frames_round_trip_through_writer_and_reader() {
        let frames = [
            ServerFrame::Hello { version: 1 },
            ServerFrame::StdoutData(b"raw\xffstdout".to_vec()),
            ServerFrame::StderrData(b"stderr".to_vec()),
            ServerFrame::ExitStatus(ExitStatusFrame::Code(42)),
            ServerFrame::ExitStatus(ExitStatusFrame::Signal(9)),
            ServerFrame::Error(ErrorFrame {
                kind: ForwardErrorKind::SpawnNotFound,
                message: "No such file or directory".to_owned(),
            }),
            ServerFrame::Probe,
            ServerFrame::Credit(2048),
        ];
        let mut bytes = Vec::new();
        {
            let writer = ServerFrameWriter::new(&mut bytes);
            for frame in &frames {
                writer
                    .send(frame)
                    .expect("server frame should send through typed writer");
            }
        }

        let mut cursor = Cursor::new(bytes);
        for expected in &frames {
            let actual = read_server_frame(&mut cursor)
                .expect("typed server frame should read")
                .expect("server frame must be present");
            assert_eq!(
                &actual, expected,
                "input: typed server frame round-trip; expected: {expected:?}; actual: {actual:?}"
            );
        }
        let end = read_server_frame(&mut cursor).expect("clean stream end should read");
        assert!(
            end.is_none(),
            "input: stream ending after server frames; expected: no frame; actual: {end:?}"
        );
    }

    #[test]
    fn typed_client_frames_preserve_v1_wire_bytes() {
        let command = CommandFrame {
            argv: vec![b"/bin/true".to_vec()],
            cwd: b"/".to_vec(),
            env: vec![EnvOverride {
                key: b"K".to_vec(),
                value: b"V".to_vec(),
            }],
        };
        let cases = [
            (
                ClientFrame::Hello { version: 1 },
                b"\x01\x0c\x00\x00\x00nix-moat\x01\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::Command(command),
                b"\x03\x24\x00\x00\x00\x01\x00\x00\x00\x09\x00\x00\x00/bin/true\x01\x00\x00\x00/\x01\x00\x00\x00\x01\x00\x00\x00K\x01\x00\x00\x00V".as_slice(),
            ),
            (
                ClientFrame::StdinData(b"in\xff".to_vec()),
                b"\x04\x03\x00\x00\x00in\xff".as_slice(),
            ),
            (
                ClientFrame::StdinEof,
                b"\x05\x00\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::Signal(15),
                b"\x08\x04\x00\x00\x00\x0f\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::Pong,
                b"\x0c\x00\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::Credit(4096),
                b"\x0d\x04\x00\x00\x00\x00\x10\x00\x00".as_slice(),
            ),
        ];
        for (frame, expected) in cases {
            let mut bytes = Vec::new();
            ClientFrameWriter::new(&mut bytes)
                .send(&frame)
                .expect("client frame should encode to wire bytes");
            assert_eq!(
                bytes.as_slice(),
                expected,
                "input: {frame:?}; expected: v1 wire bytes {expected:?}; actual: {bytes:?}"
            );
            let decoded = read_client_frame(&mut Cursor::new(expected))
                .expect("client frame should decode from v1 wire bytes")
                .expect("client frame must be present");
            assert_eq!(
                decoded, frame,
                "input: v1 client wire bytes {expected:?}; expected: {frame:?}; actual: {decoded:?}"
            );
        }
    }

    #[test]
    fn typed_server_frames_preserve_v1_wire_bytes() {
        let cases = [
            (
                ServerFrame::Hello { version: 1 },
                b"\x02\x04\x00\x00\x00\x01\x00\x00\x00".as_slice(),
            ),
            (
                ServerFrame::StdoutData(b"out".to_vec()),
                b"\x06\x03\x00\x00\x00out".as_slice(),
            ),
            (
                ServerFrame::StderrData(b"err".to_vec()),
                b"\x07\x03\x00\x00\x00err".as_slice(),
            ),
            (
                ServerFrame::ExitStatus(ExitStatusFrame::Code(42)),
                b"\x09\x05\x00\x00\x00\x00\x2a\x00\x00\x00".as_slice(),
            ),
            (
                ServerFrame::ExitStatus(ExitStatusFrame::Signal(9)),
                b"\x09\x05\x00\x00\x00\x01\x09\x00\x00\x00".as_slice(),
            ),
            (
                ServerFrame::Error(ErrorFrame {
                    kind: ForwardErrorKind::Runtime,
                    message: "boom".to_owned(),
                }),
                b"\x0a\x05\x00\x00\x00\x00boom".as_slice(),
            ),
            (ServerFrame::Probe, b"\x0b\x00\x00\x00\x00".as_slice()),
            (
                ServerFrame::Credit(2048),
                b"\x0d\x04\x00\x00\x00\x00\x08\x00\x00".as_slice(),
            ),
        ];
        for (frame, expected) in cases {
            let mut bytes = Vec::new();
            ServerFrameWriter::new(&mut bytes)
                .send(&frame)
                .expect("server frame should encode to wire bytes");
            assert_eq!(
                bytes.as_slice(),
                expected,
                "input: {frame:?}; expected: v1 wire bytes {expected:?}; actual: {bytes:?}"
            );
            let decoded = read_server_frame(&mut Cursor::new(expected))
                .expect("server frame should decode from v1 wire bytes")
                .expect("server frame must be present");
            assert_eq!(
                decoded, frame,
                "input: v1 server wire bytes {expected:?}; expected: {frame:?}; actual: {decoded:?}"
            );
        }
    }

    #[test]
    fn typed_readers_reject_wrong_direction_and_unknown_kinds() {
        let mut server_bytes = Vec::new();
        ServerFrameWriter::new(&mut server_bytes)
            .send(&ServerFrame::Hello { version: 1 })
            .expect("server hello should encode");
        let wrong_client = read_client_frame(&mut Cursor::new(server_bytes));
        assert!(
            matches!(wrong_client, Err(ProtocolError::Malformed(_))),
            "input: server hello read by client frame reader; expected: malformed error; actual: {wrong_client:?}"
        );

        let mut client_bytes = Vec::new();
        ClientFrameWriter::new(&mut client_bytes)
            .send(&ClientFrame::Hello { version: 1 })
            .expect("client hello should encode");
        let wrong_server = read_server_frame(&mut Cursor::new(client_bytes));
        assert!(
            matches!(wrong_server, Err(ProtocolError::Malformed(_))),
            "input: client hello read by server frame reader; expected: malformed error; actual: {wrong_server:?}"
        );

        let unknown = raw_frame_bytes(0x7f, &[]);
        let client_unknown = read_client_frame(&mut Cursor::new(unknown.clone()));
        let server_unknown = read_server_frame(&mut Cursor::new(unknown));
        assert!(
            matches!(client_unknown, Err(ProtocolError::Malformed(_))),
            "input: unknown kind read by client frame reader; expected: malformed error; actual: {client_unknown:?}"
        );
        assert!(
            matches!(server_unknown, Err(ProtocolError::Malformed(_))),
            "input: unknown kind read by server frame reader; expected: malformed error; actual: {server_unknown:?}"
        );
    }

    #[test]
    fn typed_writers_validate_payloads_without_writing() {
        let invalid_signal = ClientFrame::Signal(0);
        let mut bytes = Vec::new();
        {
            let writer = ClientFrameWriter::new(&mut bytes);
            let result = writer.send(&invalid_signal);
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: {invalid_signal:?}; expected: malformed error; actual: {result:?}"
            );
        }
        assert!(
            bytes.is_empty(),
            "input: {invalid_signal:?}; expected: no wire bytes written; actual: {bytes:?}"
        );

        let oversized = ClientFrame::StdinData(vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1]);
        let result = ClientFrameWriter::new(&mut bytes).send(&oversized);
        assert!(
            matches!(
                result,
                Err(ProtocolError::Oversized {
                    kind: 0x04,
                    limit: MAX_FRAME_PAYLOAD_BYTES,
                })
            ),
            "input: oversized stdin data; expected: oversized stdin error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: oversized stdin data; expected: no wire bytes written; actual: {bytes:?}"
        );

        let invalid_command = ClientFrame::Command(CommandFrame {
            argv: Vec::new(),
            cwd: b"/".to_vec(),
            env: Vec::new(),
        });
        let result = ClientFrameWriter::new(&mut bytes).send(&invalid_command);
        assert!(
            matches!(result, Err(ProtocolError::Malformed(_))),
            "input: command with empty argv; expected: malformed error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: command with empty argv; expected: no wire bytes written; actual: {bytes:?}"
        );

        let oversized_stdout = ServerFrame::StdoutData(vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1]);
        let result = ServerFrameWriter::new(&mut bytes).send(&oversized_stdout);
        assert!(
            matches!(
                result,
                Err(ProtocolError::Oversized {
                    kind: 0x06,
                    limit: MAX_FRAME_PAYLOAD_BYTES,
                })
            ),
            "input: oversized stdout data; expected: oversized stdout error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: oversized stdout data; expected: no wire bytes written; actual: {bytes:?}"
        );
    }

    #[test]
    fn client_frame_validation_uses_wire_table_without_writing() {
        let valid = ClientFrame::Hello { version: 1 }.validate();
        assert!(
            valid.is_ok(),
            "input: client hello version 1; expected: valid frame; actual: {valid:?}"
        );

        let invalid_signal = ClientFrame::Signal(0).validate();
        assert!(
            matches!(invalid_signal, Err(ProtocolError::Malformed(_))),
            "input: client signal 0; expected: malformed error; actual: {invalid_signal:?}"
        );

        let oversized = ClientFrame::StdinData(vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1]).validate();
        assert!(
            matches!(
                oversized,
                Err(ProtocolError::Oversized {
                    kind: 0x04,
                    limit: MAX_FRAME_PAYLOAD_BYTES,
                })
            ),
            "input: oversized stdin data; expected: oversized stdin error; actual: {oversized:?}"
        );
    }

    #[test]
    fn typed_readers_validate_payloads_through_wire_table() {
        let bad_signal = (-1_i32).to_le_bytes();
        let short_credit = [0_u8; 3];
        let client_cases: [(&str, u8, &[u8]); 5] = [
            ("client hello bad payload", 0x01, b"bad"),
            ("stdin EOF non-empty", 0x05, b"x"),
            ("pong non-empty", 0x0c, b"x"),
            ("signal non-positive", 0x08, &bad_signal),
            ("credit short payload", 0x0d, &short_credit),
        ];
        for (label, kind, payload) in client_cases {
            let result = read_client_frame(&mut Cursor::new(raw_frame_bytes(kind, payload)));
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: {label}; expected: malformed error; actual: {result:?}"
            );
        }

        let bad_error = [0_u8, 0xff];
        let bad_exit = [2_u8, 0, 0, 0, 0];
        let server_cases: [(&str, u8, &[u8]); 5] = [
            ("server hello bad length", 0x02, b"\x01\x00"),
            ("probe non-empty", 0x0b, b"x"),
            ("error invalid UTF-8", 0x0a, &bad_error),
            ("exit status unknown kind", 0x09, &bad_exit),
            ("credit short payload", 0x0d, &short_credit),
        ];
        for (label, kind, payload) in server_cases {
            let result = read_server_frame(&mut Cursor::new(raw_frame_bytes(kind, payload)));
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: {label}; expected: malformed error; actual: {result:?}"
            );
        }
    }

    #[test]
    fn contextual_readers_classify_invalid_frames_with_wire_kind() {
        let wrong_direction = raw_frame_bytes(0x02, &1_u32.to_le_bytes());
        let result = read_client_frame_with_context(&mut Cursor::new(wrong_direction));
        assert!(
            matches!(
                result,
                Err(FrameReadError::InvalidFrame {
                    kind: FrameKind::ServerHello,
                    error: ProtocolError::Malformed(_),
                })
            ),
            "input: server hello read by client frame reader; expected: wrong-direction metadata; actual: {result:?}"
        );

        let malformed_pong = raw_frame_bytes(0x0c, b"x");
        let result = read_client_frame_with_context(&mut Cursor::new(malformed_pong));
        assert!(
            matches!(
                result,
                Err(FrameReadError::InvalidFrame {
                    kind: FrameKind::Pong,
                    error: ProtocolError::Malformed(_),
                })
            ),
            "input: non-empty pong; expected: payload error with pong kind; actual: {result:?}"
        );

        let unknown = raw_frame_bytes(0x7f, &[]);
        let result = read_server_frame_with_context(&mut Cursor::new(unknown));
        assert!(
            matches!(
                result,
                Err(FrameReadError::InvalidFrame {
                    kind: FrameKind::Unknown(0x7f),
                    error: ProtocolError::Malformed(_),
                })
            ),
            "input: unknown server frame kind; expected: unknown kind metadata; actual: {result:?}"
        );

        let mut truncated = raw_frame_bytes(0x0c, &[]);
        truncated.truncate(truncated.len() - 1);
        let result = read_client_frame_with_context(&mut Cursor::new(truncated));
        assert!(
            matches!(
                result,
                Err(FrameReadError::Framing(ProtocolError::Truncated))
            ),
            "input: truncated pong frame; expected: framing truncation error; actual: {result:?}"
        );
    }
}
