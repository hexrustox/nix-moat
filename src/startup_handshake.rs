//! Server-start handshake between `moat-server` and a waiting `moat-ctl`.
//!
//! The waiting `moat-ctl` listens on a project-local Unix socket, and the server
//! sends a versioned token once its command socket is ready.

use std::fmt::{self, Display, Formatter};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::quote;

/// Project-relative path of the startup handshake socket owned by `moat-ctl`.
pub const STARTUP_SOCKET_PATH: &str = ".nix-moat/startup.sock";

/// Container label key advertising support for the server-start handshake.
pub const STARTUP_HANDSHAKE_LABEL: &str = "nix-moat.startup-handshake";

/// Label value and protocol version for the server-start handshake.
pub const STARTUP_HANDSHAKE_VERSION: &str = "v1";

/// Exact message sent by `moat-server` after binding its command socket.
const SERVER_READY_TOKEN: &[u8] = b"nix-moat:server-ready:v1\n";

/// How long a connection may wait for handshake bytes before it is abandoned.
const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_millis(250);

/// Semantic outcome of reading one connection from the startup handshake socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeOutcome {
    /// The connection ended or timed out before sending any handshake bytes.
    Ignored,
    /// The connection delivered the server-ready handshake.
    Ready,
    /// The connection delivered malformed or unexpected handshake bytes.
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

/// Reads one accepted startup handshake connection and classifies its message.
///
/// An empty connection or a read timeout before any bytes arrive is ignored as
/// a probe. Once bytes arrive, truncation, a timeout, or unexpected content is
/// invalid.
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
    let mut message = Vec::new();
    let mut buffer = [0_u8; 64];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) if message.is_empty() => return Ok(HandshakeOutcome::Ignored),
            Ok(0) => return Ok(invalid_message(&message)),
            Ok(bytes_read) => {
                message.extend_from_slice(&buffer[..bytes_read]);
                if message == SERVER_READY_TOKEN {
                    return Ok(HandshakeOutcome::Ready);
                }
                if !SERVER_READY_TOKEN.starts_with(&message) {
                    return Ok(invalid_message(&message));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if message.is_empty() {
                    return Ok(HandshakeOutcome::Ignored);
                }
                return Ok(invalid_message(&message));
            }
            Err(error) => return Err(ReceiveError::Read(error)),
        }
    }
}

/// Notifies a waiting `moat-ctl` that this server is listening.
///
/// The notification is best-effort so that starting the container outside a
/// **host devshell** still runs the server when no listener exists.
pub fn notify_server_ready() {
    let Ok(mut stream) = UnixStream::connect(STARTUP_SOCKET_PATH) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(SERVER_READY_TOKEN);
    let _ = stream.flush();
}

fn invalid_message(message: &[u8]) -> HandshakeOutcome {
    let mut printable = String::new();
    for character in String::from_utf8_lossy(message).chars() {
        if character.is_control() {
            printable.extend(character.escape_default());
        } else {
            printable.push(character);
        }
    }
    HandshakeOutcome::Invalid {
        reason: format!("unexpected message {}", quote(printable)),
    }
}
