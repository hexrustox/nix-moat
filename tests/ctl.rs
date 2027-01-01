//! Black-box integration tests for the compiled `moat-ctl` lifecycle binary.
//!
//! Each test runs `moat-ctl` in a temporary project root with fake `podman` and
//! `nix-store` executables first on `PATH`, recording every invocation in logs.
//! Startup handshake responses are armed explicitly per test through the
//! scripted responder in `ctl_support`.

#[expect(
    dead_code,
    reason = "tests/common is shared across integration test crates that each use a subset"
)]
mod common;
mod ctl_support;
#[expect(
    dead_code,
    reason = "tests/support is shared across integration test crates that each use a subset"
)]
mod support;

#[path = "ctl/cli.rs"]
mod cli;
#[path = "ctl/command_wrappers.rs"]
mod command_wrappers;
#[path = "ctl/config.rs"]
mod config;
#[path = "ctl/direnv_watch_files.rs"]
mod direnv_watch_files;
#[path = "ctl/errors.rs"]
mod errors;
#[path = "ctl/freshness.rs"]
mod freshness;
#[path = "ctl/harness.rs"]
mod harness;
#[path = "ctl/host_entry.rs"]
mod host_entry;
#[path = "ctl/host_path.rs"]
mod host_path;
#[path = "ctl/identity.rs"]
mod identity;
#[path = "ctl/log.rs"]
mod log;
#[path = "ctl/log_level.rs"]
mod log_level;
#[path = "ctl/nested_selectors.rs"]
mod nested_selectors;
#[path = "ctl/owned_environment.rs"]
mod owned_environment;
#[path = "ctl/podman_options.rs"]
mod podman_options;
#[path = "ctl/restart.rs"]
mod restart;
#[path = "ctl/root_selectors.rs"]
mod root_selectors;
#[path = "ctl/start.rs"]
mod start;
#[path = "ctl/startup_handshake.rs"]
mod startup_handshake;
#[path = "ctl/status.rs"]
mod status;
#[path = "ctl/stop.rs"]
mod stop;
#[path = "ctl/teardown.rs"]
mod teardown;
#[path = "ctl/watch_files.rs"]
mod watch_files;

use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use common::{
    LAUNCHER_STATE_KIND, MAX_HANDSHAKE_PAYLOAD, SERVER_READY_FRAME, SERVER_READY_KIND,
    STARTUP_HANDSHAKE_LABEL, STARTUP_HANDSHAKE_VERSION, STARTUP_SOCKET_PATH,
    expected_container_fingerprint, expected_moat_dev_shell_fingerprint, handshake_frame,
    launcher_config_json_with_devshell_name, launcher_state_frame,
};
use ctl_support::{
    CONTAINER_FINGERPRINT_LABEL, EMPTY_MOAT_DEV_SHELL_FINGERPRINT, ExpectedCreate,
    HandshakeReaction, IMAGE_DRV, IMAGE_PATH, IMAGE_REF, MOAT_CTL_BIN,
    MOAT_DEV_SHELL_FINGERPRINT_LABEL, REMOVED_WRAPPER_DIR_ENV, ServerReply, Workspace,
    assert_failure, assert_startup_socket_removed, assert_stdout_empty, assert_success,
    assert_success_with_states, assert_success_with_stderr, base_ctl_config_value,
    connect_startup_socket, container_fingerprint_for_options, ctl_config_json,
    default_container_fingerprint, expected_command_wrapper_dir, expected_container_name,
    expected_host_output_bytes, expected_stdout, invalid_ctl_config_cases, launcher_config_json,
    project_id, seed_devshell_cache, shell_quote, string_args, wait_for_process_exit,
    wait_for_startup_socket,
};
use support::polling::wait_until_default;
use support::process::{ChildIo, OutputTarget, RunningChild, StdinInput};
use support::workspace::{PathMode, PreparedCommand, find_program_on_path};
