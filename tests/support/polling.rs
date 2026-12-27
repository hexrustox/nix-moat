//! Shared deadline polling for pure probes.
//!
//! [`wait_until`] polls a pure predicate at a fixed interval until it succeeds
//! or its relative deadline expires. Stateful and protocol-specific waits
//! (startup-handshake reactions, socket connection retries, and container
//! readiness) stay in their own modules.

use std::thread;
use std::time::{Duration, Instant};

pub(crate) use super::process::DEFAULT_TIMEOUT;

/// Polls `probe` until it returns `true`, using the shared 30-second default timeout.
///
/// # Panics
///
/// Panics with `context`, the timeout, interval, attempt count, and elapsed time
/// when `probe` still returns `false` at the deadline.
pub(crate) fn wait_until_default(interval: Duration, context: &str, probe: impl FnMut() -> bool) {
    wait_until(DEFAULT_TIMEOUT, interval, context, probe);
}

/// Polls `probe` until it returns `true` or `timeout` expires.
///
/// Polls immediately, then every `interval`, sleeping no longer than the
/// remaining time before the deadline.
///
/// # Panics
///
/// Panics with `context`, the timeout, interval, attempt count, and elapsed time
/// when `probe` still returns `false` at the deadline.
pub(crate) fn wait_until(
    timeout: Duration,
    interval: Duration,
    context: &str,
    mut probe: impl FnMut() -> bool,
) {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut attempts: u64 = 0;
    loop {
        attempts += 1;
        if probe() {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            let elapsed = now.saturating_duration_since(started);
            panic!(
                "{context}: probe returned false before deadline (timeout: {timeout:?}, interval: {interval:?}, attempts: {attempts}, elapsed: {elapsed:?})"
            );
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(interval.min(remaining));
    }
}
