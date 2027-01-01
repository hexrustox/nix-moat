//! Versioned bidirectional forwarding protocol between `moat` and `moat-server`.
//!
//! Every frame is a one-byte kind, a little-endian 32-bit payload length, and
//! the payload bytes. Data and control frame payloads are capped at 64 KiB;
//! command frames are capped at 1 MiB in total including the frame header.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::sync::{Mutex, PoisonError};

use thiserror::Error;

use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;

/// Current forwarding protocol version exchanged in the handshake.
pub const PROTOCOL_VERSION: u32 = 3;

/// Magic bytes identifying a client speaking the forwarding protocol.
pub const PROTOCOL_MAGIC: &[u8; 8] = b"nix-moat";

/// Fixed frame header length: one kind byte plus a little-endian `u32` length.
const FRAME_HEADER_BYTES: usize = 5;

/// Maximum payload size for data and control request frames.
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum payload size for control responses, which carry captured
/// external-command stderr bytes.
pub const MAX_CONTROL_RESPONSE_PAYLOAD_BYTES: usize = 1024 * 1024;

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
    /// Forwarded command.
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
    /// Terminal window-size update.
    WindowSize,
    /// Control request carrying the desired moat devshell fingerprint.
    ControlRequest,
    /// Control response carrying the reconcile outcome.
    ControlResponse,
    /// A wire kind byte that is not part of this protocol version.
    Unknown(u8),
}

impl FrameKind {
    fn from_wire(kind: u8) -> Self {
        WIRE_TABLE
            .iter()
            .find(|entry| entry.kind == kind)
            .map_or(Self::Unknown(kind), |entry| entry.frame_kind)
    }

    /// Returns the wire kind byte for this frame kind.
    #[must_use]
    pub fn wire_kind(self) -> u8 {
        match self {
            Self::Unknown(kind) => kind,
            known => WIRE_TABLE
                .iter()
                .find(|entry| entry.frame_kind == known)
                .map_or(0, |entry| entry.kind),
        }
    }
}

/// Outcome reported by a server control response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOutcome {
    /// The server already loaded the requested moat devshell fingerprint.
    Current,
    /// The server prepared the requested environment and accepted a refresh.
    RefreshAccepted,
    /// The server could not prepare the requested environment.
    Failed(ControlFailure),
}

/// Structured failure reported by a server control response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFailure {
    /// A plain cause without captured external-command output.
    Detail {
        /// Human-readable cause of the failed preparation.
        message: String,
    },
    /// An external command invoked by the server ended unsuccessfully.
    Command {
        /// Invoked program name or path.
        program: String,
        /// How the program ended.
        status: ControlCommandStatus,
        /// Raw captured stderr bytes from the program.
        stderr: Vec<u8>,
    },
}

/// How an external command invoked by the server ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCommandStatus {
    /// The command exited with this status code.
    Exited(i32),
    /// The command was terminated by this signal number.
    Signaled(i32),
}

/// A client request to reconcile the server's loaded moat devshell fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRequestFrame {
    /// Moat devshell fingerprint requested by the caller.
    pub desired_fingerprint: MoatDevShellFingerprint,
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

impl ProtocolError {
    fn is_frame_kind_rejection(&self) -> bool {
        matches!(
            self,
            Self::Malformed(reason)
                if reason == INVALID_DIRECTION_REASON || reason == UNKNOWN_FRAME_KIND_REASON
        )
    }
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

    /// Returns whether this read failed because the frame kind is unknown or
    /// not valid in the reading direction rather than because of its payload.
    #[must_use]
    pub fn is_frame_kind_rejection(&self) -> bool {
        matches!(
            self,
            Self::InvalidFrame { error, .. } if error.is_frame_kind_rejection()
        )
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

    fn send_payload(
        &self,
        frame_kind: FrameKind,
        direction: Direction,
        payload: &[u8],
    ) -> Result<(), ProtocolError> {
        let entry = wire_entry_for_frame(frame_kind, direction)?;
        entry.validate(payload)?;
        self.send(entry.kind, payload)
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

/// Terminal window dimensions in rows and columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowSize {
    /// Terminal rows.
    pub rows: u16,
    /// Terminal columns.
    pub cols: u16,
}

impl WindowSize {
    fn encode(self) -> [u8; 4] {
        let rows = self.rows.to_le_bytes();
        let cols = self.cols.to_le_bytes();
        [rows[0], rows[1], cols[0], cols[1]]
    }

    fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        let [row_low, row_high, col_low, col_high] = payload else {
            return Err(ProtocolError::Malformed(format!(
                "window size payload length {} is invalid",
                payload.len()
            )));
        };
        Ok(Self {
            rows: u16::from_le_bytes([*row_low, *row_high]),
            cols: u16::from_le_bytes([*col_low, *col_high]),
        })
    }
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
    /// Whether the server should run the command in a PTY in TTY mode.
    pub tty: bool,
    /// Initial terminal dimensions applied before the child executes.
    pub initial_size: WindowSize,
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
        let tty = cursor.read_u8("terminal mode")?;
        let tty = match tty {
            0 => false,
            1 => true,
            _ => {
                return Err(ProtocolError::Malformed(
                    "command frame terminal mode flag is invalid".to_owned(),
                ));
            }
        };
        let rows = cursor.read_u16("terminal rows")?;
        let cols = cursor.read_u16("terminal columns")?;
        if !cursor.is_finished() {
            return Err(ProtocolError::Malformed(
                "command frame has trailing bytes".to_owned(),
            ));
        }
        Ok(Self {
            argv,
            cwd,
            env,
            tty,
            initial_size: WindowSize { rows, cols },
        })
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
        payload.push(u8::from(self.tty));
        payload.extend_from_slice(&self.initial_size.rows.to_le_bytes());
        payload.extend_from_slice(&self.initial_size.cols.to_le_bytes());
        if payload.len() > MAX_COMMAND_PAYLOAD_BYTES {
            return Err(command_oversized_error());
        }
        Ok(payload)
    }
}

fn command_oversized_error() -> ProtocolError {
    ProtocolError::Oversized {
        kind: FrameKind::Command.wire_kind(),
        limit: MAX_COMMAND_PAYLOAD_BYTES,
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
    /// Terminal window-size update for the command's PTY.
    WindowSize(WindowSize),
    /// Control request to reconcile the loaded moat devshell fingerprint.
    ControlRequest(ControlRequestFrame),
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
    /// Structured outcome of a control request.
    ControlResponse(ControlOutcome),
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
            Self::WindowSize(_) => FrameKind::WindowSize,
            Self::ControlRequest(_) => FrameKind::ControlRequest,
        }
    }

    fn encode_validated(&self) -> Result<(&'static WireEntry, Cow<'_, [u8]>), ProtocolError> {
        let (frame_kind, payload) = self.encode_wire_payload()?;
        let entry = wire_entry_for_frame(frame_kind, Direction::ClientToServer)?;
        entry.validate(&payload)?;
        Ok((entry, payload))
    }

    fn encode_wire_payload(&self) -> Result<(FrameKind, Cow<'_, [u8]>), ProtocolError> {
        Ok(match self {
            Self::Hello { version } => {
                let mut payload = Vec::with_capacity(PROTOCOL_MAGIC.len() + 4);
                payload.extend_from_slice(PROTOCOL_MAGIC);
                payload.extend_from_slice(&version.to_le_bytes());
                (FrameKind::ClientHello, Cow::Owned(payload))
            }
            Self::Command(command) => (FrameKind::Command, Cow::Owned(command.encode()?)),
            Self::StdinData(bytes) => (FrameKind::StdinData, Cow::Borrowed(bytes.as_slice())),
            Self::StdinEof => (FrameKind::StdinEof, Cow::Borrowed(&[])),
            Self::Signal(signal) => (FrameKind::Signal, Cow::Owned(signal.to_le_bytes().to_vec())),
            Self::Pong => (FrameKind::Pong, Cow::Borrowed(&[])),
            Self::Credit(bytes) => (FrameKind::Credit, Cow::Owned(bytes.to_le_bytes().to_vec())),
            Self::WindowSize(size) => (FrameKind::WindowSize, Cow::Owned(size.encode().to_vec())),
            Self::ControlRequest(request) => (
                FrameKind::ControlRequest,
                Cow::Owned(encode_control_request(request)?),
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
            Self::ControlResponse(_) => FrameKind::ControlResponse,
        }
    }

    fn encode_wire_payload(&self) -> Result<(FrameKind, Cow<'_, [u8]>), ProtocolError> {
        Ok(match self {
            Self::Hello { version } => (
                FrameKind::ServerHello,
                Cow::Owned(version.to_le_bytes().to_vec()),
            ),
            Self::StdoutData(bytes) => (FrameKind::StdoutData, Cow::Borrowed(bytes.as_slice())),
            Self::StderrData(bytes) => (FrameKind::StderrData, Cow::Borrowed(bytes.as_slice())),
            Self::ExitStatus(status) => (FrameKind::ExitStatus, Cow::Owned(status.encode())),
            Self::Error(error) => (FrameKind::Error, Cow::Owned(error.encode())),
            Self::Probe => (FrameKind::Probe, Cow::Borrowed(&[])),
            Self::Credit(bytes) => (FrameKind::Credit, Cow::Owned(bytes.to_le_bytes().to_vec())),
            Self::ControlResponse(outcome) => (
                FrameKind::ControlResponse,
                Cow::Owned(encode_control_response(outcome)?),
            ),
        })
    }

    fn encode_validated(&self) -> Result<(&'static WireEntry, Cow<'_, [u8]>), ProtocolError> {
        let (frame_kind, payload) = self.encode_wire_payload()?;
        let entry = wire_entry_for_frame(frame_kind, Direction::ServerToClient)?;
        entry.validate(&payload)?;
        Ok((entry, payload))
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
        let (entry, payload) = frame.encode_validated()?;
        self.writer.send(entry.kind, payload.as_ref())
    }

    /// Validates, writes, and flushes one client-to-server stdin data frame
    /// from borrowed bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Oversized`] when `bytes` exceeds the payload
    /// limit for a stdin data frame or [`ProtocolError::Io`] when writing or
    /// flushing fails.
    pub fn send_stdin_data(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.writer
            .send_payload(FrameKind::StdinData, Direction::ClientToServer, bytes)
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
        let (entry, payload) = frame.encode_validated()?;
        self.writer.send(entry.kind, payload.as_ref())
    }

    /// Validates, writes, and flushes one server-to-client stdout data frame
    /// from borrowed bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Oversized`] when `bytes` exceeds the payload
    /// limit for a stdout data frame or [`ProtocolError::Io`] when writing or
    /// flushing fails.
    pub fn send_stdout_data(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.writer
            .send_payload(FrameKind::StdoutData, Direction::ServerToClient, bytes)
    }

    /// Validates, writes, and flushes one server-to-client stderr data frame
    /// from borrowed bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Oversized`] when `bytes` exceeds the payload
    /// limit for a stderr data frame or [`ProtocolError::Io`] when writing or
    /// flushing fails.
    pub fn send_stderr_data(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.writer
            .send_payload(FrameKind::StderrData, Direction::ServerToClient, bytes)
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
    let Some(frame) = read_frame(reader).map_err(FrameReadError::Framing)? else {
        return Ok(None);
    };
    let kind = FrameKind::from_wire(frame.kind);
    let decode = client_frame_decoder(frame.kind)
        .map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    let decoded =
        decode(frame.payload).map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    Ok(Some(decoded))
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
    let Some(frame) = read_frame(reader).map_err(FrameReadError::Framing)? else {
        return Ok(None);
    };
    let kind = FrameKind::from_wire(frame.kind);
    let decode = server_frame_decoder(frame.kind)
        .map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    let decoded =
        decode(frame.payload).map_err(|error| FrameReadError::InvalidFrame { kind, error })?;
    Ok(Some(decoded))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    ClientToServer,
    ServerToClient,
}

const INVALID_DIRECTION_REASON: &str = "frame kind is not valid in this direction";
const UNKNOWN_FRAME_KIND_REASON: &str = "unknown frame kind";

type ValidatePayload = fn(&[u8]) -> Result<(), ProtocolError>;
type DecodeClientFrame = fn(Vec<u8>) -> Result<ClientFrame, ProtocolError>;
type DecodeServerFrame = fn(Vec<u8>) -> Result<ServerFrame, ProtocolError>;

#[derive(Debug, Clone, Copy)]
enum PayloadCodec {
    Client {
        validate: Option<ValidatePayload>,
        decode: DecodeClientFrame,
    },
    Server {
        validate: Option<ValidatePayload>,
        decode: DecodeServerFrame,
    },
    Both {
        validate: Option<ValidatePayload>,
        decode_client: DecodeClientFrame,
        decode_server: DecodeServerFrame,
    },
}

impl PayloadCodec {
    fn validator(self) -> Option<ValidatePayload> {
        match self {
            Self::Client { validate, .. }
            | Self::Server { validate, .. }
            | Self::Both { validate, .. } => validate,
        }
    }

    fn allows(self, direction: Direction) -> bool {
        matches!(
            (self, direction),
            (Self::Client { .. }, Direction::ClientToServer)
                | (Self::Server { .. }, Direction::ServerToClient)
                | (Self::Both { .. }, _)
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct WireEntry {
    kind: u8,
    frame_kind: FrameKind,
    max_payload: usize,
    codec: PayloadCodec,
}

impl WireEntry {
    fn validate(&self, payload: &[u8]) -> Result<(), ProtocolError> {
        if payload.len() > self.max_payload {
            return Err(ProtocolError::Oversized {
                kind: self.kind,
                limit: self.max_payload,
            });
        }
        if let Some(validate) = self.codec.validator() {
            validate(payload)?;
        }
        Ok(())
    }
}

static WIRE_TABLE: &[WireEntry] = &[
    WireEntry {
        kind: 0x01,
        frame_kind: FrameKind::ClientHello,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_client_hello),
            decode: decode_client_hello_frame,
        },
    },
    WireEntry {
        kind: 0x02,
        frame_kind: FrameKind::ServerHello,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: Some(validate_server_hello),
            decode: decode_server_hello_frame,
        },
    },
    WireEntry {
        kind: 0x03,
        frame_kind: FrameKind::Command,
        max_payload: MAX_COMMAND_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_command),
            decode: decode_client_command_frame,
        },
    },
    WireEntry {
        kind: 0x04,
        frame_kind: FrameKind::StdinData,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: None,
            decode: decode_client_stdin_data,
        },
    },
    WireEntry {
        kind: 0x05,
        frame_kind: FrameKind::StdinEof,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_stdin_eof),
            decode: decode_client_stdin_eof,
        },
    },
    WireEntry {
        kind: 0x06,
        frame_kind: FrameKind::StdoutData,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: None,
            decode: decode_server_stdout_data,
        },
    },
    WireEntry {
        kind: 0x07,
        frame_kind: FrameKind::StderrData,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: None,
            decode: decode_server_stderr_data,
        },
    },
    WireEntry {
        kind: 0x08,
        frame_kind: FrameKind::Signal,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_signal),
            decode: decode_client_signal,
        },
    },
    WireEntry {
        kind: 0x09,
        frame_kind: FrameKind::ExitStatus,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: Some(validate_exit_status),
            decode: decode_server_exit_status,
        },
    },
    WireEntry {
        kind: 0x0a,
        frame_kind: FrameKind::Error,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: Some(validate_error),
            decode: decode_server_error,
        },
    },
    WireEntry {
        kind: 0x0b,
        frame_kind: FrameKind::Probe,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: Some(validate_probe),
            decode: decode_server_probe,
        },
    },
    WireEntry {
        kind: 0x0c,
        frame_kind: FrameKind::Pong,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_pong),
            decode: decode_client_pong,
        },
    },
    WireEntry {
        kind: 0x0d,
        frame_kind: FrameKind::Credit,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Both {
            validate: Some(validate_credit),
            decode_client: decode_client_credit,
            decode_server: decode_server_credit,
        },
    },
    WireEntry {
        kind: 0x0e,
        frame_kind: FrameKind::WindowSize,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_window_size),
            decode: decode_client_window_size,
        },
    },
    WireEntry {
        kind: 0x0f,
        frame_kind: FrameKind::ControlRequest,
        max_payload: MAX_FRAME_PAYLOAD_BYTES,
        codec: PayloadCodec::Client {
            validate: Some(validate_control_request),
            decode: decode_client_control_request,
        },
    },
    WireEntry {
        kind: 0x10,
        frame_kind: FrameKind::ControlResponse,
        max_payload: MAX_CONTROL_RESPONSE_PAYLOAD_BYTES,
        codec: PayloadCodec::Server {
            validate: Some(validate_control_response),
            decode: decode_server_control_response,
        },
    },
];

fn wire_entry_for_kind(kind: u8) -> Option<&'static WireEntry> {
    WIRE_TABLE.iter().find(|entry| entry.kind == kind)
}

fn wire_entry_for_frame_kind(frame_kind: FrameKind) -> Option<&'static WireEntry> {
    WIRE_TABLE
        .iter()
        .find(|entry| entry.frame_kind == frame_kind)
}

fn wire_entry_for_frame(
    frame_kind: FrameKind,
    direction: Direction,
) -> Result<&'static WireEntry, ProtocolError> {
    let Some(entry) = wire_entry_for_frame_kind(frame_kind) else {
        return Err(ProtocolError::Malformed(
            UNKNOWN_FRAME_KIND_REASON.to_owned(),
        ));
    };
    if !entry.codec.allows(direction) {
        return Err(ProtocolError::Malformed(
            INVALID_DIRECTION_REASON.to_owned(),
        ));
    }
    Ok(entry)
}

fn client_frame_decoder(kind: u8) -> Result<DecodeClientFrame, ProtocolError> {
    let Some(entry) = wire_entry_for_kind(kind) else {
        return Err(ProtocolError::Malformed(
            UNKNOWN_FRAME_KIND_REASON.to_owned(),
        ));
    };
    match entry.codec {
        PayloadCodec::Client { decode, .. } => Ok(decode),
        PayloadCodec::Both { decode_client, .. } => Ok(decode_client),
        PayloadCodec::Server { .. } => Err(ProtocolError::Malformed(
            INVALID_DIRECTION_REASON.to_owned(),
        )),
    }
}

fn server_frame_decoder(kind: u8) -> Result<DecodeServerFrame, ProtocolError> {
    let Some(entry) = wire_entry_for_kind(kind) else {
        return Err(ProtocolError::Malformed(
            UNKNOWN_FRAME_KIND_REASON.to_owned(),
        ));
    };
    match entry.codec {
        PayloadCodec::Server { decode, .. } => Ok(decode),
        PayloadCodec::Both { decode_server, .. } => Ok(decode_server),
        PayloadCodec::Client { .. } => Err(ProtocolError::Malformed(
            INVALID_DIRECTION_REASON.to_owned(),
        )),
    }
}

fn validate_client_hello(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_client_hello(payload).map(|_| ())
}

fn decode_client_hello_frame(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let version = decode_client_hello(&payload)?;
    drop(payload);
    Ok(ClientFrame::Hello { version })
}

fn validate_server_hello(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_server_hello(payload).map(|_| ())
}

fn decode_server_hello_frame(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    let version = decode_server_hello(&payload)?;
    drop(payload);
    Ok(ServerFrame::Hello { version })
}

fn validate_command(payload: &[u8]) -> Result<(), ProtocolError> {
    CommandFrame::decode(payload).map(|_| ())
}

fn decode_client_command_frame(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let command = CommandFrame::decode(&payload)?;
    drop(payload);
    Ok(ClientFrame::Command(command))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "all wire table decoders share one fallible function pointer signature"
)]
fn decode_client_stdin_data(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    Ok(ClientFrame::StdinData(payload))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "all wire table decoders share one fallible function pointer signature"
)]
fn decode_server_stdout_data(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    Ok(ServerFrame::StdoutData(payload))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "all wire table decoders share one fallible function pointer signature"
)]
fn decode_server_stderr_data(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    Ok(ServerFrame::StderrData(payload))
}

fn validate_stdin_eof(payload: &[u8]) -> Result<(), ProtocolError> {
    validate_empty_payload(payload, "stdin EOF payload is not empty")
}

fn decode_client_stdin_eof(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    validate_stdin_eof(&payload)?;
    drop(payload);
    Ok(ClientFrame::StdinEof)
}

fn validate_signal(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_signal(payload).map(|_| ())
}

fn decode_client_signal(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let signal = decode_signal(&payload)?;
    drop(payload);
    Ok(ClientFrame::Signal(signal))
}

fn validate_exit_status(payload: &[u8]) -> Result<(), ProtocolError> {
    ExitStatusFrame::decode(payload).map(|_| ())
}

fn decode_server_exit_status(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    let status = ExitStatusFrame::decode(&payload)?;
    drop(payload);
    Ok(ServerFrame::ExitStatus(status))
}

fn validate_error(payload: &[u8]) -> Result<(), ProtocolError> {
    ErrorFrame::decode(payload).map(|_| ())
}

fn decode_server_error(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    let error = ErrorFrame::decode(&payload)?;
    drop(payload);
    Ok(ServerFrame::Error(error))
}

fn validate_probe(payload: &[u8]) -> Result<(), ProtocolError> {
    validate_empty_payload(payload, "probe frame payload is not empty")
}

fn decode_server_probe(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    validate_probe(&payload)?;
    drop(payload);
    Ok(ServerFrame::Probe)
}

fn validate_pong(payload: &[u8]) -> Result<(), ProtocolError> {
    validate_empty_payload(payload, "pong payload is not empty")
}

fn decode_client_pong(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    validate_pong(&payload)?;
    drop(payload);
    Ok(ClientFrame::Pong)
}

fn validate_credit(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_credit(payload).map(|_| ())
}

fn decode_client_credit(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let credit = decode_credit(&payload)?;
    drop(payload);
    Ok(ClientFrame::Credit(credit))
}

fn decode_server_credit(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    let credit = decode_credit(&payload)?;
    drop(payload);
    Ok(ServerFrame::Credit(credit))
}

fn validate_window_size(payload: &[u8]) -> Result<(), ProtocolError> {
    WindowSize::decode(payload).map(|_| ())
}

fn decode_client_window_size(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let size = WindowSize::decode(&payload)?;
    drop(payload);
    Ok(ClientFrame::WindowSize(size))
}

fn control_frame_error(message: impl Into<String>) -> ProtocolError {
    ProtocolError::Malformed(message.into())
}

fn push_length_prefixed(
    payload: &mut Vec<u8>,
    bytes: &[u8],
    too_long: &'static str,
) -> Result<(), ProtocolError> {
    let length = u32::try_from(bytes.len()).map_err(|_| control_frame_error(too_long))?;
    payload.extend_from_slice(&length.to_le_bytes());
    payload.extend_from_slice(bytes);
    Ok(())
}

fn read_length_prefixed<'a>(
    bytes: &'a [u8],
    description: &str,
) -> Result<(&'a [u8], &'a [u8]), ProtocolError> {
    if bytes.len() < 4 {
        return Err(control_frame_error(format!(
            "{description} length is missing"
        )));
    }
    let length = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let length = usize::try_from(length)
        .map_err(|_| control_frame_error(format!("{description} is too large")))?;
    let content = &bytes[4..];
    if content.len() < length {
        return Err(control_frame_error(format!("{description} is truncated")));
    }
    let (value, rest) = content.split_at(length);
    Ok((value, rest))
}

fn read_control_string<'a>(
    bytes: &'a [u8],
    description: &str,
) -> Result<(&'a str, &'a [u8]), ProtocolError> {
    let (value, rest) = read_length_prefixed(bytes, description)?;
    let value = std::str::from_utf8(value)
        .map_err(|_| control_frame_error(format!("{description} is not UTF-8")))?;
    Ok((value, rest))
}

fn encode_control_request(request: &ControlRequestFrame) -> Result<Vec<u8>, ProtocolError> {
    match &request.desired_fingerprint {
        MoatDevShellFingerprint::Empty => Ok(vec![0]),
        MoatDevShellFingerprint::Active(fingerprint) => {
            if fingerprint.is_empty() || fingerprint.contains(['\r', '\n']) {
                return Err(control_frame_error(
                    "control request fingerprint is invalid",
                ));
            }
            let mut payload = Vec::with_capacity(5 + fingerprint.len());
            payload.push(1);
            push_length_prefixed(
                &mut payload,
                fingerprint.as_bytes(),
                "control request fingerprint is too long",
            )?;
            Ok(payload)
        }
    }
}

fn decode_control_request_value(payload: &[u8]) -> Result<MoatDevShellFingerprint, ProtocolError> {
    let Some((&state, rest)) = payload.split_first() else {
        return Err(control_frame_error("control request payload is empty"));
    };
    match state {
        0 => {
            if !rest.is_empty() {
                return Err(control_frame_error(
                    "control request empty fingerprint has trailing bytes",
                ));
            }
            Ok(MoatDevShellFingerprint::Empty)
        }
        1 => {
            let (fingerprint, rest) = read_control_string(rest, "control request fingerprint")?;
            if !rest.is_empty() {
                return Err(control_frame_error(
                    "control request fingerprint has trailing bytes",
                ));
            }
            if fingerprint.is_empty() || fingerprint.contains(['\r', '\n']) {
                return Err(control_frame_error(
                    "control request fingerprint is invalid",
                ));
            }
            Ok(MoatDevShellFingerprint::Active(fingerprint.to_owned()))
        }
        _ => Err(control_frame_error(
            "unknown control request fingerprint state",
        )),
    }
}

fn validate_control_request(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_control_request_value(payload).map(|_| ())
}

fn decode_client_control_request(payload: Vec<u8>) -> Result<ClientFrame, ProtocolError> {
    let desired_fingerprint = decode_control_request_value(&payload)?;
    drop(payload);
    Ok(ClientFrame::ControlRequest(ControlRequestFrame {
        desired_fingerprint,
    }))
}

fn encode_control_response(outcome: &ControlOutcome) -> Result<Vec<u8>, ProtocolError> {
    match outcome {
        ControlOutcome::Current => Ok(vec![0]),
        ControlOutcome::RefreshAccepted => Ok(vec![1]),
        ControlOutcome::Failed(failure) => {
            let mut payload = vec![2];
            match failure {
                ControlFailure::Detail { message } => {
                    if message.is_empty() {
                        return Err(control_frame_error(
                            "control response failure message is empty",
                        ));
                    }
                    payload.push(0);
                    push_length_prefixed(
                        &mut payload,
                        message.as_bytes(),
                        "control response failure message is too long",
                    )?;
                }
                ControlFailure::Command {
                    program,
                    status,
                    stderr,
                } => {
                    if program.is_empty() {
                        return Err(control_frame_error(
                            "control response failure program is empty",
                        ));
                    }
                    let (kind, value) = match status {
                        ControlCommandStatus::Exited(code) => {
                            if !(0..=255).contains(code) {
                                return Err(control_frame_error(
                                    "control response failure exit code is invalid",
                                ));
                            }
                            (1_u8, *code)
                        }
                        ControlCommandStatus::Signaled(signal) => {
                            if !(1..=127).contains(signal) {
                                return Err(control_frame_error(
                                    "control response failure signal is invalid",
                                ));
                            }
                            (2_u8, *signal)
                        }
                    };
                    payload.push(kind);
                    push_length_prefixed(
                        &mut payload,
                        program.as_bytes(),
                        "control response failure program is too long",
                    )?;
                    payload.extend_from_slice(&value.to_le_bytes());
                    push_length_prefixed(
                        &mut payload,
                        stderr,
                        "control response failure stderr is too long",
                    )?;
                }
            }
            Ok(payload)
        }
    }
}

fn decode_control_response_value(payload: &[u8]) -> Result<ControlOutcome, ProtocolError> {
    let Some((&state, rest)) = payload.split_first() else {
        return Err(control_frame_error("control response payload is empty"));
    };
    match state {
        0 => {
            if !rest.is_empty() {
                return Err(control_frame_error(
                    "control response current outcome has trailing bytes",
                ));
            }
            Ok(ControlOutcome::Current)
        }
        1 => {
            if !rest.is_empty() {
                return Err(control_frame_error(
                    "control response refresh outcome has trailing bytes",
                ));
            }
            Ok(ControlOutcome::RefreshAccepted)
        }
        2 => {
            let Some((&kind, rest)) = rest.split_first() else {
                return Err(control_frame_error(
                    "control response failure cause is missing",
                ));
            };
            match kind {
                0 => {
                    let (message, rest) =
                        read_control_string(rest, "control response failure message")?;
                    if !rest.is_empty() {
                        return Err(control_frame_error(
                            "control response failure has trailing bytes",
                        ));
                    }
                    if message.is_empty() {
                        return Err(control_frame_error(
                            "control response failure message is empty",
                        ));
                    }
                    Ok(ControlOutcome::Failed(ControlFailure::Detail {
                        message: message.to_owned(),
                    }))
                }
                1 | 2 => {
                    let (program, rest) =
                        read_control_string(rest, "control response failure program")?;
                    if program.is_empty() {
                        return Err(control_frame_error(
                            "control response failure program is empty",
                        ));
                    }
                    if rest.len() < 4 {
                        return Err(control_frame_error(
                            "control response failure status is missing",
                        ));
                    }
                    let value = i32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
                    let rest = &rest[4..];
                    let status = if kind == 1 {
                        if !(0..=255).contains(&value) {
                            return Err(control_frame_error(
                                "control response failure exit code is invalid",
                            ));
                        }
                        ControlCommandStatus::Exited(value)
                    } else {
                        if !(1..=127).contains(&value) {
                            return Err(control_frame_error(
                                "control response failure signal is invalid",
                            ));
                        }
                        ControlCommandStatus::Signaled(value)
                    };
                    let (stderr, rest) =
                        read_length_prefixed(rest, "control response failure stderr")?;
                    if !rest.is_empty() {
                        return Err(control_frame_error(
                            "control response failure has trailing bytes",
                        ));
                    }
                    Ok(ControlOutcome::Failed(ControlFailure::Command {
                        program: program.to_owned(),
                        status,
                        stderr: stderr.to_vec(),
                    }))
                }
                _ => Err(control_frame_error(
                    "unknown control response failure cause",
                )),
            }
        }
        _ => Err(control_frame_error("unknown control response outcome")),
    }
}

fn validate_control_response(payload: &[u8]) -> Result<(), ProtocolError> {
    decode_control_response_value(payload).map(|_| ())
}

fn decode_server_control_response(payload: Vec<u8>) -> Result<ServerFrame, ProtocolError> {
    let outcome = decode_control_response_value(&payload)?;
    drop(payload);
    Ok(ServerFrame::ControlResponse(outcome))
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
    decode_u32_payload(&payload[PROTOCOL_MAGIC.len()..], "client hello version")
}

fn decode_server_hello(payload: &[u8]) -> Result<u32, ProtocolError> {
    decode_u32_payload(payload, "server hello")
}

fn decode_signal(payload: &[u8]) -> Result<i32, ProtocolError> {
    let signal = i32::from_le_bytes(decode_four_bytes(payload, "signal")?);
    if signal <= 0 {
        return Err(ProtocolError::Malformed(format!(
            "invalid signal number {signal}"
        )));
    }
    Ok(signal)
}

fn decode_credit(payload: &[u8]) -> Result<u32, ProtocolError> {
    decode_u32_payload(payload, "credit")
}

fn validate_empty_payload(payload: &[u8], message: &'static str) -> Result<(), ProtocolError> {
    if payload.is_empty() {
        Ok(())
    } else {
        Err(ProtocolError::Malformed(message.to_owned()))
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
    let length = u32::try_from(length).map_err(|_| command_oversized_error())?;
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

    fn read_u8(&mut self, field: &str) -> Result<u8, ProtocolError> {
        if self.remaining() < 1 {
            return Err(ProtocolError::Malformed(format!(
                "command frame is missing {field}"
            )));
        }
        let value = self.payload[self.position];
        self.position += 1;
        Ok(value)
    }

    fn read_u16(&mut self, field: &str) -> Result<u16, ProtocolError> {
        if self.remaining() < 2 {
            return Err(ProtocolError::Malformed(format!(
                "command frame is missing {field}"
            )));
        }
        let bytes = [self.payload[self.position], self.payload[self.position + 1]];
        self.position += 2;
        Ok(u16::from_le_bytes(bytes))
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
        ClientFrame, ClientFrameWriter, CommandFrame, ControlCommandStatus, ControlFailure,
        ControlOutcome, ControlRequestFrame, EnvOverride, ErrorFrame, ExitStatusFrame,
        FRAME_HEADER_BYTES, ForwardErrorKind, FrameKind, FrameReadError, MAX_COMMAND_PAYLOAD_BYTES,
        MAX_FRAME_PAYLOAD_BYTES, PROTOCOL_MAGIC, ProtocolError, ServerFrame, ServerFrameWriter,
        WindowSize, read_client_frame, read_client_frame_with_context, read_server_frame,
        read_server_frame_with_context, write_frame,
    };
    use crate::moat_dev_shell_fingerprint::MoatDevShellFingerprint;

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
            tty: true,
            initial_size: WindowSize { rows: 37, cols: 91 },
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
            tty: false,
            initial_size: WindowSize::default(),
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
            tty: false,
            initial_size: WindowSize::default(),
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

    #[test]
    fn handshake_payloads_round_trip_non_default_versions_and_validate_magic() {
        let client = ClientFrame::Hello { version: 7 };
        assert!(
            client.validate().is_ok(),
            "input: client hello version 7; expected: valid handshake frame; actual: {:?}",
            client.validate()
        );
        let mut client_bytes = Vec::new();
        ClientFrameWriter::new(&mut client_bytes)
            .send(&client)
            .expect("client hello version 7 should encode");
        assert_eq!(
            client_bytes.len(),
            FRAME_HEADER_BYTES + PROTOCOL_MAGIC.len() + 4,
            "input: client hello version 7; expected: 12-byte handshake payload; actual: {client_bytes:?}"
        );
        let decoded_client = read_client_frame(&mut Cursor::new(client_bytes.clone()))
            .expect("client hello version 7 should read")
            .expect("client hello frame must be present");
        assert_eq!(
            decoded_client, client,
            "input: client hello version 7; expected: {client:?}; actual: {decoded_client:?}"
        );

        let mut wrong_magic = client_bytes;
        wrong_magic[FRAME_HEADER_BYTES] ^= 0xff;
        let magic_result = read_client_frame(&mut Cursor::new(wrong_magic));
        assert!(
            matches!(
                magic_result,
                Err(ProtocolError::Malformed(ref reason))
                    if reason == "client hello magic does not match"
            ),
            "input: valid 12-byte client hello with flipped magic byte; expected: magic mismatch error; actual: {magic_result:?}"
        );

        let server = ServerFrame::Hello { version: 3 };
        let mut server_bytes = Vec::new();
        ServerFrameWriter::new(&mut server_bytes)
            .send(&server)
            .expect("server hello version 3 should encode");
        let decoded_server = read_server_frame(&mut Cursor::new(server_bytes))
            .expect("server hello version 3 should read")
            .expect("server hello frame must be present");
        assert_eq!(
            decoded_server, server,
            "input: server hello version 3; expected: {server:?}; actual: {decoded_server:?}"
        );
    }

    #[test]
    fn borrowed_data_send_paths_validate_and_preserve_wire_bytes() {
        let mut client_bytes = Vec::new();
        ClientFrameWriter::new(&mut client_bytes)
            .send_stdin_data(b"in\xff")
            .expect("borrowed stdin data should send");
        assert_eq!(
            client_bytes.as_slice(),
            b"\x04\x03\x00\x00\x00in\xff".as_slice(),
            "input: borrowed stdin data; expected: v2 wire bytes; actual: {client_bytes:?}"
        );

        let mut server_bytes = Vec::new();
        {
            let writer = ServerFrameWriter::new(&mut server_bytes);
            writer
                .send_stdout_data(b"out")
                .expect("borrowed stdout data should send");
            writer
                .send_stderr_data(b"err")
                .expect("borrowed stderr data should send");
        }
        assert_eq!(
            server_bytes.as_slice(),
            b"\x06\x03\x00\x00\x00out\x07\x03\x00\x00\x00err".as_slice(),
            "input: borrowed stdout/stderr data; expected: v2 wire bytes; actual: {server_bytes:?}"
        );

        let oversized = vec![0_u8; MAX_FRAME_PAYLOAD_BYTES + 1];
        let mut bytes = Vec::new();
        let result = ClientFrameWriter::new(&mut bytes).send_stdin_data(&oversized);
        assert!(
            matches!(
                result,
                Err(ProtocolError::Oversized {
                    kind: 0x04,
                    limit: MAX_FRAME_PAYLOAD_BYTES,
                })
            ),
            "input: oversized borrowed stdin data; expected: oversized stdin error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: oversized borrowed stdin data; expected: no wire bytes written; actual: {bytes:?}"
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
                tty: true,
                initial_size: WindowSize { rows: 24, cols: 80 },
            }),
            ClientFrame::StdinData(b"raw\xffinput".to_vec()),
            ClientFrame::StdinEof,
            ClientFrame::Signal(15),
            ClientFrame::Pong,
            ClientFrame::Credit(4096),
            ClientFrame::WindowSize(WindowSize {
                rows: 40,
                cols: 120,
            }),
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
    fn typed_client_frames_preserve_v2_wire_bytes() {
        let command = CommandFrame {
            argv: vec![b"/bin/true".to_vec()],
            cwd: b"/".to_vec(),
            env: vec![EnvOverride {
                key: b"K".to_vec(),
                value: b"V".to_vec(),
            }],
            tty: false,
            initial_size: WindowSize { rows: 24, cols: 80 },
        };
        let cases = [
            (
                ClientFrame::Hello { version: 1 },
                b"\x01\x0c\x00\x00\x00nix-moat\x01\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::Command(command),
                b"\x03\x29\x00\x00\x00\x01\x00\x00\x00\x09\x00\x00\x00/bin/true\x01\x00\x00\x00/\x01\x00\x00\x00\x01\x00\x00\x00K\x01\x00\x00\x00V\x00\x18\x00\x50\x00".as_slice(),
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
            (
                ClientFrame::WindowSize(WindowSize {
                    rows: 24,
                    cols: 80,
                }),
                b"\x0e\x04\x00\x00\x00\x18\x00\x50\x00".as_slice(),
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
                "input: {frame:?}; expected: v2 wire bytes {expected:?}; actual: {bytes:?}"
            );
            let decoded = read_client_frame(&mut Cursor::new(expected))
                .expect("client frame should decode from v2 wire bytes")
                .expect("client frame must be present");
            assert_eq!(
                decoded, frame,
                "input: v1 client wire bytes {expected:?}; expected: {frame:?}; actual: {decoded:?}"
            );
        }
    }

    #[test]
    fn typed_server_frames_preserve_v2_wire_bytes() {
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
                "input: {frame:?}; expected: v2 wire bytes {expected:?}; actual: {bytes:?}"
            );
            let decoded = read_server_frame(&mut Cursor::new(expected))
                .expect("server frame should decode from v2 wire bytes")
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
            tty: false,
            initial_size: WindowSize::default(),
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

    #[test]
    fn command_frame_rejects_invalid_and_missing_terminal_fields() {
        let base = CommandFrame {
            argv: vec![b"/bin/true".to_vec()],
            cwd: b"/".to_vec(),
            env: Vec::new(),
            tty: true,
            initial_size: WindowSize { rows: 24, cols: 80 },
        };
        let mut payload = base.encode().expect("valid command should encode");
        let flag_index = payload.len() - 5;
        payload[flag_index] = 2;
        let invalid_flag = read_client_frame(&mut Cursor::new(raw_frame_bytes(0x03, &payload)));
        assert!(
            matches!(
                invalid_flag,
                Err(ProtocolError::Malformed(ref reason))
                    if reason == "command frame terminal mode flag is invalid"
            ),
            "input: command tty flag 2; expected: invalid terminal mode error; actual: {invalid_flag:?}"
        );

        let mut legacy_payload = base.encode().expect("valid command should encode");
        legacy_payload.truncate(legacy_payload.len() - 5);
        let missing_fields =
            read_client_frame(&mut Cursor::new(raw_frame_bytes(0x03, &legacy_payload)));
        assert!(
            matches!(missing_fields, Err(ProtocolError::Malformed(_))),
            "input: command frame without terminal fields; expected: malformed error; actual: {missing_fields:?}"
        );
    }

    #[test]
    fn window_size_frame_rejects_invalid_length_and_wrong_direction() {
        for payload in [&b"abc"[..], &b"abcde"[..]] {
            let result = read_client_frame(&mut Cursor::new(raw_frame_bytes(0x0e, payload)));
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: window size payload {payload:?}; expected: malformed error; actual: {result:?}"
            );
        }
        let valid = raw_frame_bytes(0x0e, &WindowSize { rows: 1, cols: 2 }.encode());
        let wrong_direction = read_server_frame(&mut Cursor::new(valid));
        assert!(
            matches!(wrong_direction, Err(ProtocolError::Malformed(_))),
            "input: client window size frame read as server frame; expected: malformed error; actual: {wrong_direction:?}"
        );
    }

    #[test]
    fn contextual_reader_classifies_malformed_window_size_with_wire_kind() {
        let result =
            read_client_frame_with_context(&mut Cursor::new(raw_frame_bytes(0x0e, &[0, 0])));
        assert!(
            matches!(
                result,
                Err(FrameReadError::InvalidFrame {
                    kind: FrameKind::WindowSize,
                    error: ProtocolError::Malformed(ref reason),
                }) if reason == "window size payload length 2 is invalid"
            ),
            "input: short window size frame; expected: window-size payload error; actual: {result:?}"
        );
    }

    #[test]
    fn control_frames_round_trip_and_preserve_wire_bytes() {
        let client_cases = [
            (
                ClientFrame::ControlRequest(ControlRequestFrame {
                    desired_fingerprint: MoatDevShellFingerprint::Empty,
                }),
                b"\x0f\x01\x00\x00\x00\x00".as_slice(),
            ),
            (
                ClientFrame::ControlRequest(ControlRequestFrame {
                    desired_fingerprint: MoatDevShellFingerprint::Active("abc123".to_owned()),
                }),
                b"\x0f\x0b\x00\x00\x00\x01\x06\x00\x00\x00abc123".as_slice(),
            ),
        ];
        for (frame, expected) in client_cases {
            let mut bytes = Vec::new();
            ClientFrameWriter::new(&mut bytes)
                .send(&frame)
                .expect("control request should encode");
            assert_eq!(
                bytes.as_slice(),
                expected,
                "input: {frame:?}; expected wire bytes {expected:?}; actual {bytes:?}"
            );
            let decoded = read_client_frame(&mut Cursor::new(expected))
                .expect("control request should decode")
                .expect("control request frame should be present");
            assert_eq!(
                decoded, frame,
                "input: control request wire bytes; expected {frame:?}; actual {decoded:?}"
            );
        }

        let server_cases = [
            (
                ServerFrame::ControlResponse(ControlOutcome::Current),
                b"\x10\x01\x00\x00\x00\x00".as_slice(),
            ),
            (
                ServerFrame::ControlResponse(ControlOutcome::RefreshAccepted),
                b"\x10\x01\x00\x00\x00\x01".as_slice(),
            ),
            (
                ServerFrame::ControlResponse(ControlOutcome::Failed(ControlFailure::Detail {
                    message: "refused".to_owned(),
                })),
                b"\x10\x0d\x00\x00\x00\x02\x00\x07\x00\x00\x00refused".as_slice(),
            ),
            (
                ServerFrame::ControlResponse(ControlOutcome::Failed(ControlFailure::Command {
                    program: "/bin/tool".to_owned(),
                    status: ControlCommandStatus::Exited(1),
                    stderr: b"raw\xff\n".to_vec(),
                })),
                b"\x10\x1c\x00\x00\x00\x02\x01\x09\x00\x00\x00/bin/tool\x01\x00\x00\x00\x05\x00\x00\x00raw\xff\n".as_slice(),
            ),
            (
                ServerFrame::ControlResponse(ControlOutcome::Failed(ControlFailure::Command {
                    program: "/bin/tool".to_owned(),
                    status: ControlCommandStatus::Signaled(9),
                    stderr: Vec::new(),
                })),
                b"\x10\x17\x00\x00\x00\x02\x02\x09\x00\x00\x00/bin/tool\x09\x00\x00\x00\x00\x00\x00\x00".as_slice(),
            ),
        ];
        for (frame, expected) in server_cases {
            let mut bytes = Vec::new();
            ServerFrameWriter::new(&mut bytes)
                .send(&frame)
                .expect("control response should encode");
            assert_eq!(
                bytes.as_slice(),
                expected,
                "input: {frame:?}; expected wire bytes {expected:?}; actual {bytes:?}"
            );
            let decoded = read_server_frame(&mut Cursor::new(expected))
                .expect("control response should decode")
                .expect("control response frame should be present");
            assert_eq!(
                decoded, frame,
                "input: control response wire bytes; expected {frame:?}; actual {decoded:?}"
            );
        }
    }

    #[test]
    fn control_frames_reject_malformed_payloads_and_wrong_direction() {
        let malformed_requests: &[(&str, &[u8])] = &[
            ("empty payload", b""),
            ("unknown state", b"\x02"),
            ("empty fingerprint trailing bytes", b"\x00\x00"),
            ("active missing length", b"\x01\x00"),
            ("active truncated fingerprint", b"\x01\x03\x00\x00\x00ab"),
            ("active trailing bytes", b"\x01\x02\x00\x00\x00abc"),
            ("active empty fingerprint", b"\x01\x00\x00\x00\x00"),
            ("active CR fingerprint", b"\x01\x02\x00\x00\x00a\r"),
            ("active non-UTF-8 fingerprint", b"\x01\x01\x00\x00\x00\xff"),
        ];
        for (label, payload) in malformed_requests {
            let result = read_client_frame(&mut Cursor::new(raw_frame_bytes(0x0f, payload)));
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: malformed control request ({label}); expected: malformed error; actual: {result:?}"
            );
        }

        let malformed_responses: &[(&str, &[u8])] = &[
            ("empty payload", b""),
            ("unknown outcome", b"\x03"),
            ("current trailing bytes", b"\x00\x00"),
            ("refresh trailing bytes", b"\x01\x00"),
            ("failure missing cause", b"\x02"),
            ("unknown failure cause", b"\x02\x03"),
            ("detail missing length", b"\x02\x00\x00"),
            ("detail truncated message", b"\x02\x00\x03\x00\x00\x00ab"),
            ("detail trailing bytes", b"\x02\x00\x02\x00\x00\x00abc"),
            ("detail empty message", b"\x02\x00\x00\x00\x00\x00"),
            ("detail non-UTF-8 message", b"\x02\x00\x01\x00\x00\x00\xff"),
            ("command missing program length", b"\x02\x01\x00"),
            ("command truncated program", b"\x02\x01\x03\x00\x00\x00ab"),
            ("command missing status", b"\x02\x01\x01\x00\x00\x00a"),
            (
                "command invalid exit code",
                b"\x02\x01\x01\x00\x00\x00a\x00\x01\x00\x00",
            ),
            (
                "command invalid signal",
                b"\x02\x02\x01\x00\x00\x00a\x00\x00\x00\x00",
            ),
            (
                "command missing stderr length",
                b"\x02\x01\x01\x00\x00\x00a\x09\x00\x00\x00",
            ),
            (
                "command trailing bytes after stderr",
                b"\x02\x01\x01\x00\x00\x00a\x09\x00\x00\x00\x00\x00\x00\x00\x00",
            ),
        ];
        for (label, payload) in malformed_responses {
            let result = read_server_frame(&mut Cursor::new(raw_frame_bytes(0x10, payload)));
            assert!(
                matches!(result, Err(ProtocolError::Malformed(_))),
                "input: malformed control response ({label}); expected: malformed error; actual: {result:?}"
            );
        }

        let request = raw_frame_bytes(0x0f, b"\x00");
        let wrong_direction = read_server_frame(&mut Cursor::new(request));
        assert!(
            matches!(wrong_direction, Err(ProtocolError::Malformed(_))),
            "input: control request read as server frame; expected: malformed error; actual: {wrong_direction:?}"
        );
        let response = raw_frame_bytes(0x10, b"\x00");
        let wrong_direction = read_client_frame(&mut Cursor::new(response));
        assert!(
            matches!(wrong_direction, Err(ProtocolError::Malformed(_))),
            "input: control response read as client frame; expected: malformed error; actual: {wrong_direction:?}"
        );
    }

    #[test]
    fn control_frame_encoders_reject_invalid_values_without_writing() {
        let mut bytes = Vec::new();
        let invalid_request = ClientFrame::ControlRequest(ControlRequestFrame {
            desired_fingerprint: MoatDevShellFingerprint::Active("bad\nfingerprint".to_owned()),
        });
        let result = ClientFrameWriter::new(&mut bytes).send(&invalid_request);
        assert!(
            matches!(result, Err(ProtocolError::Malformed(_))),
            "input: active fingerprint with LF; expected: malformed error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: invalid control request; expected: no wire bytes; actual: {bytes:?}"
        );

        let invalid_response =
            ServerFrame::ControlResponse(ControlOutcome::Failed(ControlFailure::Detail {
                message: String::new(),
            }));
        let result = ServerFrameWriter::new(&mut bytes).send(&invalid_response);
        assert!(
            matches!(result, Err(ProtocolError::Malformed(_))),
            "input: empty failure message; expected: malformed error; actual: {result:?}"
        );
        assert!(
            bytes.is_empty(),
            "input: invalid control response; expected: no wire bytes; actual: {bytes:?}"
        );
    }
}
