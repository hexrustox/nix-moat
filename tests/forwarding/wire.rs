//! Test-owned forwarding protocol wire facts. Tests intentionally do not
//! import production protocol framing code so wire drift fails these tests.

#![expect(
    dead_code,
    reason = "complete test-owned wire fact table documents every frame kind"
)]

pub(super) const VERSION: u32 = 3;
pub(super) const MAGIC: &[u8; 8] = b"nix-moat";
pub(super) const HEADER_BYTES: usize = 5;
pub(super) const MAX_PAYLOAD: usize = 64 * 1024;
pub(super) const MAX_COMMAND_FRAME: usize = 1024 * 1024;
pub(super) const KIND_CLIENT_HELLO: u8 = 0x01;
pub(super) const KIND_SERVER_HELLO: u8 = 0x02;
pub(super) const KIND_COMMAND: u8 = 0x03;
pub(super) const KIND_STDIN_DATA: u8 = 0x04;
pub(super) const KIND_STDIN_EOF: u8 = 0x05;
pub(super) const KIND_STDOUT_DATA: u8 = 0x06;
pub(super) const KIND_STDERR_DATA: u8 = 0x07;
pub(super) const KIND_SIGNAL: u8 = 0x08;
pub(super) const KIND_EXIT_STATUS: u8 = 0x09;
pub(super) const KIND_ERROR: u8 = 0x0a;
pub(super) const KIND_PROBE: u8 = 0x0b;
pub(super) const KIND_PONG: u8 = 0x0c;
pub(super) const KIND_CREDIT: u8 = 0x0d;
pub(super) const KIND_WINDOW_SIZE: u8 = 0x0e;
pub(super) const KIND_CONTROL_REQUEST: u8 = 0x0f;
pub(super) const KIND_CONTROL_RESPONSE: u8 = 0x10;

pub(super) const INITIAL_CREDIT: usize = 256 * 1024;
pub(super) const OUTPUT_BYTES_OVER_WINDOW: usize = 512 * 1024;

pub(super) const ERROR_CHDIR: u8 = 1;
pub(super) const ERROR_SPAWN_NOT_FOUND: u8 = 2;
pub(super) const ERROR_SPAWN_OTHER: u8 = 3;
