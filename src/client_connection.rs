//! Shared client-side command socket connection and protocol handshake.

use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::SOCKET_PATH;
use crate::failure::{Failure, quote};
use crate::protocol::{
    self, ClientFrame, ClientFrameWriter, FrameKind, FrameReadError, ProtocolError, ServerFrame,
};

/// Connected command-socket stream and paired frame writer after a successful
/// protocol hello exchange.
#[derive(Debug)]
pub struct ClientConnection {
    /// Read side of the connection.
    pub stream: UnixStream,
    /// Serialized writer for client-to-server frames.
    pub writer: ClientFrameWriter<UnixStream>,
}

/// Connects to `socket_path` and completes the forwarding protocol hello
/// exchange.
///
/// Shared connection and transport failures produce standard client failures.
/// Incompatible server failures are passed to `incompatible`, which supplies
/// the caller's summary and hint.
///
/// # Errors
///
/// Returns a [`Failure`] when connecting, preparing the connection, sending the
/// client hello, reading the server hello, or checking the protocol version
/// fails.
pub fn connect_and_handshake(
    socket_path: &Path,
    client_name: &str,
    incompatible: impl FnOnce(String) -> Failure,
) -> Result<ClientConnection, Failure> {
    let mut stream = UnixStream::connect(socket_path).map_err(|error| {
        Failure::cannot("connect to socket", quote(SOCKET_PATH))
            .cause(error)
            .hint("start the host devshell to launch the moat server")
    })?;
    let write_stream = stream
        .try_clone()
        .map_err(|error| Failure::cannot("prepare", "moat server connection").cause(error))?;
    let writer = ClientFrameWriter::new(write_stream);
    writer
        .send(&ClientFrame::Hello {
            version: protocol::PROTOCOL_VERSION,
        })
        .map_err(|error| protocol_failure("send", format!("{client_name} hello"), error))?;
    perform_server_hello(&mut stream, client_name, incompatible)?;
    Ok(ClientConnection { stream, writer })
}

fn perform_server_hello(
    stream: &mut UnixStream,
    client_name: &str,
    incompatible: impl FnOnce(String) -> Failure,
) -> Result<(), Failure> {
    match protocol::read_server_frame_with_context(stream) {
        Ok(Some(ServerFrame::Hello { version })) => {
            if version == protocol::PROTOCOL_VERSION {
                Ok(())
            } else {
                Err(incompatible(format!(
                    "moat server protocol version {version} does not match {client_name} version {}",
                    protocol::PROTOCOL_VERSION
                )))
            }
        }
        Ok(Some(ServerFrame::Error(error))) => Err(incompatible(format!(
            "moat server rejected handshake: {}",
            error.message
        ))),
        Ok(Some(frame)) => Err(incompatible(format!(
            "unexpected frame kind 0x{:02x} during handshake",
            frame.kind().wire_kind()
        ))),
        Ok(None) => Err(incompatible(
            "moat server closed without a valid protocol hello".to_owned(),
        )),
        Err(FrameReadError::Framing(ProtocolError::Io(error))) => {
            Err(Failure::cannot("receive", "moat server hello").cause(error))
        }
        Err(FrameReadError::Framing(error)) => Err(incompatible(format!(
            "moat server protocol hello is invalid: {error}"
        ))),
        Err(FrameReadError::InvalidFrame { kind, error }) => {
            let cause = match kind {
                FrameKind::ServerHello => {
                    format!("moat server protocol hello is invalid: {error}")
                }
                FrameKind::Error => format!("moat server handshake error is invalid: {error}"),
                kind => format!(
                    "unexpected frame kind 0x{:02x} during handshake: {error}",
                    kind.wire_kind()
                ),
            };
            Err(incompatible(cause))
        }
    }
}

/// Builds a failure for a protocol send or receive error.
#[must_use]
pub fn protocol_failure(action: &str, object: impl Into<String>, error: ProtocolError) -> Failure {
    Failure::cannot(action, object).cause(error)
}
