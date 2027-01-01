//! Integration tests for the compiled `moat` client and `moat-server` over Unix sockets.

#[expect(
    dead_code,
    reason = "tests/common is shared across integration test crates that each use a subset"
)]
mod common;
#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

#[path = "forwarding/client_cli.rs"]
mod client_cli;
#[path = "forwarding/client_errors.rs"]
mod client_errors;
#[path = "forwarding/client_forwarding.rs"]
mod client_forwarding;
#[path = "forwarding/cwd.rs"]
mod cwd;
#[path = "forwarding/environment.rs"]
mod environment;
#[path = "forwarding/flow_control.rs"]
mod flow_control;
#[path = "forwarding/harness.rs"]
mod harness;
#[path = "forwarding/probes.rs"]
mod probes;
#[path = "forwarding/pty_harness.rs"]
mod pty_harness;
#[path = "forwarding/server_environment_refresh.rs"]
mod server_environment_refresh;
#[path = "forwarding/server_forwarding.rs"]
mod server_forwarding;
#[path = "forwarding/server_log_level.rs"]
mod server_log_level;
#[path = "forwarding/server_process_cleanup.rs"]
mod server_process_cleanup;
#[path = "forwarding/server_protocol.rs"]
mod server_protocol;
#[path = "forwarding/server_shutdown.rs"]
mod server_shutdown;
#[path = "forwarding/server_startup.rs"]
mod server_startup;
#[path = "forwarding/signals.rs"]
mod signals;
#[path = "forwarding/tty.rs"]
mod tty;
#[path = "forwarding/tty_pressure.rs"]
mod tty_pressure;
#[path = "forwarding/wire.rs"]
mod wire;
