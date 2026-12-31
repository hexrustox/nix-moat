//! Shared black-box test support seams.
//!
//! These modules run real child processes and observe real filesystem state
//! without importing production code or test-owned protocol constants. Ordinary
//! integration suites include only the helper modules they use; self-tests live
//! in the dedicated `support_selftest` integration-test crate so shared modules
//! never register duplicate tests.

pub(crate) mod call_log;
pub(crate) mod logged_tool;
pub(crate) mod nix;
pub(crate) mod polling;
pub(crate) mod process;
pub(crate) mod release;
pub(crate) mod temp;
pub(crate) mod workspace;
