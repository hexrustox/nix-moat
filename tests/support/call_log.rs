//! Shared call-log record format and parser for logged fake tools.
//!
//! Each invocation records a `CALL` marker line followed by one argument per
//! line. The format is shared across black-box suites so fake-tool scripts and
//! call assertions cannot drift apart. Recorded lines are decoded as lossy
//! UTF-8 to match the suites' argument comparisons.

const CALL_MARKER: &str = "CALL";

/// Builds the shell snippet prepended to logged tool bodies to record each call.
///
/// The snippet appends a `CALL` marker line followed by one line per argument
/// to the file named by `env_var`, matching [`parse_calls`].
pub(crate) fn recording_preamble(env_var: &str) -> String {
    format!(
        "printf '%s\\n' '{CALL_MARKER}' >> \"${{{env_var}:?}}\"\nfor arg in \"$@\"; do\n  printf '%s\\n' \"$arg\" >> \"${{{env_var}:?}}\"\ndone"
    )
}

/// Parses recorded call-log bytes into ordered calls and their arguments.
///
/// A call begins with a `CALL` marker line; every following line until the
/// next marker is one argument. Lines are decoded as lossy UTF-8 so non-UTF-8
/// argument bytes remain comparable as replacement characters.
///
/// # Panics
///
/// Panics with `context`, the 1-based line number, and the offending content
/// when a line appears before any `CALL` marker.
pub(crate) fn parse_calls(bytes: &[u8], context: &str) -> Vec<Vec<String>> {
    let text = String::from_utf8_lossy(bytes);
    let mut calls: Vec<Vec<String>> = Vec::new();
    for (index, line) in text.split_terminator('\n').enumerate() {
        let line_number = index + 1;
        if line == CALL_MARKER {
            calls.push(Vec::new());
        } else if let Some(call) = calls.last_mut() {
            call.push(line.to_owned());
        } else {
            panic!("{context}: call log line {line_number} outside a call: {line:?}");
        }
    }
    calls
}
