//! Shared deadline polling for pure probes.
//!
//! [`wait_until`] polls a probe at a fixed interval until it returns a ready
//! value or its relative deadline expires, carrying the probe's latest pending
//! actual-state description into timeout diagnostics. Stateful and
//! protocol-specific waits (startup-handshake reactions, socket connection
//! retries with identity checks, and container readiness) stay in their own
//! modules.

use std::thread;
use std::time::{Duration, Instant};

pub(crate) use super::process::DEFAULT_TIMEOUT;

/// Polls `probe` until it returns `Ok(value)`, using the shared 30-second
/// default timeout.
///
/// # Panics
///
/// Panics with `context`, the timeout, interval, attempt count, elapsed time,
/// and the probe's latest pending actual-state description when `probe` still
/// returns `Err` at the deadline.
pub(crate) fn wait_until_default<T>(
    interval: Duration,
    context: &str,
    probe: impl FnMut() -> Result<T, String>,
) -> T {
    wait_until(DEFAULT_TIMEOUT, interval, context, probe)
}

/// Polls `probe` until it returns `Ok(value)` or `timeout` expires.
///
/// The probe returns `Ok(value)` when the condition is met, or `Err(actual)`
/// describing the latest observed state while pending. Polls immediately, then
/// every `interval`, sleeping no longer than the remaining time before the
/// deadline.
///
/// # Panics
///
/// Panics with `context`, the timeout, interval, attempt count, elapsed time,
/// and the probe's latest pending actual-state description when `probe` still
/// returns `Err` at the deadline.
pub(crate) fn wait_until<T>(
    timeout: Duration,
    interval: Duration,
    context: &str,
    mut probe: impl FnMut() -> Result<T, String>,
) -> T {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut attempts: u64 = 0;
    let mut latest_actual;
    loop {
        attempts += 1;
        match probe() {
            Ok(value) => return value,
            Err(actual) => latest_actual = actual,
        }
        let now = Instant::now();
        if now >= deadline {
            let elapsed = now.saturating_duration_since(started);
            panic!(
                "{context}: probe returned false before deadline (timeout: {timeout:?}, interval: {interval:?}, attempts: {attempts}, elapsed: {elapsed:?}); actual: {latest_actual}"
            );
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(interval.min(remaining));
    }
}
