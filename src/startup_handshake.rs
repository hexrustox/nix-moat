//! Server-start handshake between `moat-server` and a waiting `moat-ctl`.
//!
//! The waiting `moat-ctl` listens on a project-local Unix socket, and the server
//! sends a versioned token once its command socket is ready.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Project-relative path of the startup handshake socket owned by `moat-ctl`.
pub const STARTUP_SOCKET_PATH: &str = ".nix-moat/startup.sock";

/// Container label key advertising support for the server-start handshake.
pub const STARTUP_HANDSHAKE_LABEL: &str = "nix-moat.startup-handshake";

/// Label value and protocol version for the server-start handshake.
pub const STARTUP_HANDSHAKE_VERSION: &str = "v1";

/// Exact message sent by `moat-server` after binding its command socket.
pub const SERVER_READY_TOKEN: &[u8] = b"nix-moat:server-ready:v1\n";

/// Maximum handshake message size accepted by a waiting `moat-ctl`.
pub const MAX_HANDSHAKE_BYTES: usize = SERVER_READY_TOKEN.len();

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
