//! Shared protocol and runtime constants for the `moat` client and `moat-server`.
//!
//! Both binaries use the standard library only and communicate with framed argv over a
//! project-local Unix domain socket.

/// Project-local directory owned by `moat-server`.
pub const MOAT_DIR: &str = ".nix-moat";

/// Path to the Unix domain socket, relative to the project root.
pub const SOCKET_PATH: &str = ".nix-moat/server.sock";

pub mod protocol;
