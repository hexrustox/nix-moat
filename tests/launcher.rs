//! Black-box integration tests for the compiled `moat-launcher` executable.
//!
//! Each test runs `moat-launcher` in a temporary project root with fake `nix`,
//! `nix-store`, and `moat-server` executables recording every invocation.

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

#[path = "launcher/cache_invalidation.rs"]
mod cache_invalidation;
#[path = "launcher/cache_metadata.rs"]
mod cache_metadata;
#[path = "launcher/cache_preparation.rs"]
mod cache_preparation;
#[path = "launcher/cache_restoration.rs"]
mod cache_restoration;
#[path = "launcher/config_validation.rs"]
mod config_validation;
#[path = "launcher/failure_diagnostics.rs"]
mod failure_diagnostics;
#[path = "launcher/first_start.rs"]
mod first_start;
#[path = "launcher/harness.rs"]
mod harness;
#[path = "launcher/nested_selectors.rs"]
mod nested_selectors;
#[path = "launcher/owned_environment.rs"]
mod owned_environment;
#[path = "launcher/root_selectors.rs"]
mod root_selectors;
#[path = "launcher/runtime_command_wrappers.rs"]
mod runtime_command_wrappers;
#[path = "launcher/snapshot_verification.rs"]
mod snapshot_verification;
#[path = "launcher/startup_handshake.rs"]
mod startup_handshake;
