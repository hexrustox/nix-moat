//! Server-start handshake between `moat-launcher`, `moat-server`, and a waiting `moat-ctl`.
//!
//! The waiting `moat-ctl` listens on a project-local Unix socket, and a peer
//! sends one framed message per connection. A frame is a one-byte message kind,
//! a little-endian 32-bit payload length, and the payload bytes.

use std::fmt::{self, Display, Formatter};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::failure::{Failure, quote};

/// Project-relative path of the startup handshake socket owned by `moat-ctl`.
pub const STARTUP_SOCKET_PATH: &str = ".nix-moat/startup.sock";

/// Creates a failure for an operation on the **startup handshake socket**.
///
/// The summary names `action` and [`STARTUP_SOCKET_PATH`].
#[must_use]
pub fn startup_socket_failure(action: &str) -> Failure {
    Failure::cannot(
        action,
        format!("startup handshake socket {}", quote(STARTUP_SOCKET_PATH)),
    )
}

/// Container label key advertising support for the server-start handshake.
pub const STARTUP_HANDSHAKE_LABEL: &str = "nix-moat.startup-handshake";

/// Label value and protocol version for the server-start handshake.
pub const STARTUP_HANDSHAKE_VERSION: &str = "v2";

/// Message kind for a launcher state notification.
const LAUNCHER_STATE_KIND: u8 = 0x01;

/// Message kind for the server-ready notification.
const SERVER_READY_KIND: u8 = 0x02;

/// Maximum payload length in bytes for a startup handshake frame.
const MAX_HANDSHAKE_PAYLOAD: usize = 4096;

/// Length of the fixed handshake frame header: kind byte plus little-endian length.
const FRAME_HEADER_LENGTH: usize = 5;

/// How long a connection may wait for handshake bytes before it is abandoned.
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_millis(250);

const HANDSHAKE_TIMEOUT_REASON: &str = "timed out reading handshake frame";

/// Semantic outcome of reading one connection from the startup handshake socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeOutcome {
    /// The connection ended or timed out before sending any handshake bytes.
    Ignored,
    /// The connection delivered a validated launcher state message.
    State {
        /// Single-line phrase reported by the launcher.
        phrase: String,
    },
    /// The connection delivered the server-ready handshake.
    Ready,
    /// The connection delivered a malformed or unexpected handshake frame.
    Invalid {
        /// A safe printable description of why the handshake was rejected.
        reason: String,
    },
}

/// Failure to receive one startup handshake connection.
#[derive(Debug)]
pub enum ReceiveError {
    /// Configuring the connection's read timeout failed.
    ConfigureTimeout(io::Error),
    /// Reading handshake bytes from the connection failed.
    Read(io::Error),
}

impl Display for ReceiveError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigureTimeout(_) => {
                formatter.write_str("failed to configure startup handshake read timeout")
            }
            Self::Read(_) => formatter.write_str("failed to read startup handshake"),
        }
    }
}

impl std::error::Error for ReceiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigureTimeout(error) | Self::Read(error) => Some(error),
        }
    }
}

/// Encodes one framed launcher state notification.
///
/// Returns `None` when `phrase` is empty, exceeds [`MAX_HANDSHAKE_PAYLOAD`],
/// or contains a line break or other control character.
fn encode_launcher_state_frame(phrase: &str) -> Option<Vec<u8>> {
    let payload = phrase.as_bytes();
    if payload.is_empty()
        || payload.len() > MAX_HANDSHAKE_PAYLOAD
        || validate_launcher_state_text(phrase).is_err()
    {
        return None;
    }
    Some(encode_frame(LAUNCHER_STATE_KIND, payload))
}

/// Reads one accepted startup handshake connection and classifies its message.
///
/// An empty connection or a read timeout before any bytes arrive is ignored as
/// a probe. Once any frame byte arrives, truncation, a timeout, an unknown
/// kind, an oversized frame, or an invalid payload is rejected.
///
/// # Errors
///
/// Returns [`ReceiveError::ConfigureTimeout`] when configuring the read
/// timeout fails, or [`ReceiveError::Read`] when reading from the connection
/// fails.
pub fn receive(mut stream: UnixStream) -> Result<HandshakeOutcome, ReceiveError> {
    stream
        .set_read_timeout(Some(HANDSHAKE_READ_TIMEOUT))
        .map_err(ReceiveError::ConfigureTimeout)?;

    let Some(kind) = read_frame_start(&mut stream)? else {
        return Ok(HandshakeOutcome::Ignored);
    };
    if kind != LAUNCHER_STATE_KIND && kind != SERVER_READY_KIND {
        return Ok(invalid(format!("unknown frame kind 0x{kind:02x}")));
    }

    let mut length_bytes = [0_u8; 4];
    if let Some(reason) = read_frame_part(&mut stream, &mut length_bytes, "truncated frame header")?
    {
        return Ok(invalid(reason));
    }
    let payload_length = usize::try_from(u32::from_le_bytes(length_bytes)).unwrap_or(usize::MAX);
    if payload_length > MAX_HANDSHAKE_PAYLOAD {
        return Ok(invalid(format!(
            "frame payload length {payload_length} exceeds maximum {MAX_HANDSHAKE_PAYLOAD}"
        )));
    }

    if kind == SERVER_READY_KIND {
        if payload_length != 0 {
            return Ok(invalid("server ready frame has non-empty payload"));
        }
        return Ok(HandshakeOutcome::Ready);
    }
    if payload_length == 0 {
        return Ok(invalid("launcher state frame payload is empty"));
    }

    let mut payload = vec![0_u8; payload_length];
    if let Some(reason) = read_frame_part(&mut stream, &mut payload, "truncated frame payload")? {
        return Ok(invalid(reason));
    }

    decode_launcher_state_payload(&payload).map_or_else(
        |reason| Ok(invalid(reason)),
        |phrase| {
            Ok(HandshakeOutcome::State {
                phrase: phrase.to_owned(),
            })
        },
    )
}

/// Notifies a waiting `moat-ctl` of the phase the launcher is entering.
///
/// The notification is best-effort so that starting the container outside a
/// **host devshell** still runs the launcher when no listener exists or the
/// send fails. Invalid phrases are ignored.
pub fn notify_launcher_state(phrase: &str) {
    let Some(frame) = encode_launcher_state_frame(phrase) else {
        return;
    };
    notify(&frame);
}

/// Notifies a waiting `moat-ctl` that this server is listening.
///
/// The notification is best-effort so that starting the container outside a
/// **host devshell** still runs the server when no listener exists.
pub fn notify_server_ready() {
    notify(&encode_frame(SERVER_READY_KIND, &[]));
}

fn notify(frame: &[u8]) {
    let Ok(mut stream) = UnixStream::connect(STARTUP_SOCKET_PATH) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(frame);
    let _ = stream.flush();
}

fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(FRAME_HEADER_LENGTH.saturating_add(payload.len()));
    frame.push(kind);
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn read_frame_start(stream: &mut UnixStream) -> Result<Option<u8>, ReceiveError> {
    let mut byte = [0_u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(ReceiveError::Read(error)),
        }
    }
}

fn read_frame_part(
    stream: &mut UnixStream,
    buffer: &mut [u8],
    truncated_reason: &'static str,
) -> Result<Option<&'static str>, ReceiveError> {
    let mut filled = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(Some(truncated_reason)),
            Ok(bytes_read) => filled += bytes_read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(Some(HANDSHAKE_TIMEOUT_REASON));
            }
            Err(error) => return Err(ReceiveError::Read(error)),
        }
    }
    Ok(None)
}

fn decode_launcher_state_payload(payload: &[u8]) -> Result<&str, &'static str> {
    let Ok(phrase) = std::str::from_utf8(payload) else {
        return Err("launcher state frame payload is not valid UTF-8");
    };
    validate_launcher_state_text(phrase)?;
    Ok(phrase)
}

fn validate_launcher_state_text(phrase: &str) -> Result<(), &'static str> {
    if phrase.contains(['\n', '\r']) {
        return Err("launcher state frame payload contains a line break");
    }
    if phrase.chars().any(char::is_control) {
        return Err("launcher state frame payload contains control characters");
    }
    Ok(())
}

fn invalid(reason: impl Into<String>) -> HandshakeOutcome {
    HandshakeOutcome::Invalid {
        reason: reason.into(),
    }
}
