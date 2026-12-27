//! Shared assertions and helpers for the `moat-ctl` integration tests.

use super::*;

pub(crate) fn assert_no_podman_wait_call(workspace: &Workspace, context: &str) {
    let calls = workspace.podman_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.first().map(String::as_str) != Some("wait")),
        "{context}: expected no podman wait call; actual calls: {calls:?}"
    );
}
