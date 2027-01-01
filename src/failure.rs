//! Structured user-facing failures, quoting, and CLI-boundary rendering.

use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};

use thiserror::Error;

/// Formats a literal value for use in a user-facing message.
///
/// Values use single quotes by default and double quotes when they contain a
/// single quote. Contents are not escaped.
#[must_use]
pub fn quote(value: impl Display) -> String {
    let value = value.to_string();
    if value.contains('\'') {
        format!("\"{value}\"")
    } else {
        format!("'{value}'")
    }
}

/// Approved user-facing failure summary shape.
///
/// The summary is either `cannot <action> <object>` or `invalid <object>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary(String);

impl Summary {
    /// Creates a `cannot <action> <object>` summary.
    ///
    /// # Panics
    ///
    /// Debug builds panic when `action` is empty or does not start with a
    /// lowercase letter, or when either field is empty or ends with a trailing
    /// period.
    #[must_use]
    pub fn cannot(action: impl Into<String>, object: impl Into<String>) -> Self {
        let action = action.into();
        let object = object.into();
        validate_action(&action);
        validate_object(&object);
        Self(format!("cannot {action} {object}"))
    }

    /// Creates an `invalid <object>` summary.
    ///
    /// # Panics
    ///
    /// Debug builds panic when `object` is empty or ends with a trailing
    /// period.
    #[must_use]
    pub fn invalid(object: impl Into<String>) -> Self {
        let object = object.into();
        validate_object(&object);
        Self(format!("invalid {object}"))
    }
}

fn validate_action(action: &str) {
    debug_assert!(!action.is_empty(), "summary action must not be empty");
    debug_assert!(
        action.chars().next().is_some_and(char::is_lowercase),
        "summary action must start with a lowercase letter: {action:?}"
    );
    debug_assert!(
        !action.ends_with('.'),
        "summary action must not end with a period: {action:?}"
    );
}

fn validate_object(object: &str) {
    debug_assert!(!object.is_empty(), "summary object must not be empty");
    debug_assert!(
        !object.ends_with('.'),
        "summary object must not end with a period: {object:?}"
    );
}

impl Display for Summary {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Creates a failure for a program that cannot be spawned.
#[must_use]
pub fn spawn_failure(program: &str, error: io::Error) -> Failure {
    Failure::cannot("run", quote(program)).cause(error)
}

/// Owned remedy text attached to a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint(String);

impl Hint {
    /// Creates a hint from owned or borrowed text.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

impl Display for Hint {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Plain-text cause for failures that are not an I/O or external-command error.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct Detail(String);

impl Detail {
    /// Creates a plain-text cause.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Cause for an external command that exited unsuccessfully or was terminated.
#[derive(Debug, Error)]
#[error("{}", describe_command_failure(.program, .status))]
pub struct CommandFailure {
    program: String,
    status: ExitStatus,
}

impl CommandFailure {
    /// Creates a command failure for the invoked `program` and its `status`.
    #[must_use]
    pub fn new(program: impl Into<String>, status: ExitStatus) -> Self {
        Self {
            program: program.into(),
            status,
        }
    }

    /// Creates a command failure for a program reported to have exited with `code`.
    #[must_use]
    pub fn exited(program: impl Into<String>, code: i32) -> Self {
        Self::new(program, ExitStatus::from_raw(code << 8))
    }

    /// Creates a command failure for a program reported terminated by `signal`.
    #[must_use]
    pub fn signaled(program: impl Into<String>, signal: i32) -> Self {
        Self::new(program, ExitStatus::from_raw(signal))
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "thiserror formats borrowed fields"
)]
fn describe_command_failure(program: &str, status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("{} exited with status {code}", quote(program))
    } else if let Some(signal) = status.signal() {
        format!("{} terminated by signal {signal}", quote(program))
    } else {
        format!("{} ended with unexpected status {status}", quote(program))
    }
}

/// Process exit kind for a user-facing failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExitKind {
    /// A runtime failure exits with status 1.
    #[default]
    Runtime,
    /// A usage failure exits with status 2.
    Usage,
}

impl ExitKind {
    /// Returns the process exit status for this kind.
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Runtime => 1,
            Self::Usage => 2,
        }
    }
}

/// Structured user-facing failure shared by the binaries.
///
/// Plain [`Display`] renders only the summary and optional cause. The program
/// prefix, captured stderr, and hint are rendered only at the CLI boundary by
/// [`Failure::render_cli`].
#[derive(Debug)]
pub struct Failure {
    summary: Summary,
    cause: Option<Box<dyn Error + 'static>>,
    stderr: Option<Vec<u8>>,
    hint: Option<Hint>,
    kind: ExitKind,
    exit_code_override: Option<u8>,
}

impl Failure {
    fn new(summary: Summary) -> Self {
        Self {
            summary,
            cause: None,
            stderr: None,
            hint: None,
            kind: ExitKind::Runtime,
            exit_code_override: None,
        }
    }

    /// Creates a failure with a `cannot <action> <object>` summary.
    ///
    /// # Panics
    ///
    /// Debug builds panic under the same conditions as [`Summary::cannot`].
    #[must_use]
    pub fn cannot(action: impl Into<String>, object: impl Into<String>) -> Self {
        Self::new(Summary::cannot(action, object))
    }

    /// Creates a failure with an `invalid <object>` summary.
    ///
    /// # Panics
    ///
    /// Debug builds panic under the same conditions as [`Summary::invalid`].
    #[must_use]
    pub fn invalid(object: impl Into<String>) -> Self {
        Self::new(Summary::invalid(object))
    }

    /// Attaches an underlying cause.
    #[must_use]
    pub fn cause(mut self, cause: impl Error + 'static) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }

    /// Attaches an external-command cause and any captured stderr.
    ///
    /// The output's stderr bytes are retained unchanged without decoding. Empty
    /// stderr is omitted.
    #[must_use]
    pub fn command_failure(mut self, program: impl Into<String>, output: &Output) -> Self {
        self.cause = Some(Box::new(CommandFailure::new(program, output.status)));
        self.stderr = captured_stderr(&output.stderr);
        self
    }

    /// Attaches captured external-command stderr.
    ///
    /// The bytes are retained unchanged without decoding. Completely empty
    /// stderr is omitted.
    #[must_use]
    pub fn stderr(mut self, stderr: impl AsRef<[u8]>) -> Self {
        self.stderr = captured_stderr(stderr.as_ref());
        self
    }

    /// Attaches a concrete remedy hint.
    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(Hint::new(hint));
        self
    }

    /// Marks this failure as a usage failure.
    #[must_use]
    pub fn usage(mut self) -> Self {
        self.kind = ExitKind::Usage;
        self
    }

    /// Returns this failure's exit kind.
    #[must_use]
    pub fn kind(&self) -> ExitKind {
        self.kind
    }

    /// Overrides the process exit status for the **moat client**'s executable
    /// spawn failures (126 or 127).
    #[must_use]
    pub fn with_exit_code(mut self, exit_code: u8) -> Self {
        self.exit_code_override = Some(exit_code);
        self
    }

    /// Returns the process exit status for this failure.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        self.exit_code_override.unwrap_or(self.kind.exit_code())
    }

    /// Renders this failure for a CLI boundary as a complete diagnostic byte
    /// block.
    ///
    /// This matches [`Failure::render_cli`] and appends a trailing newline
    /// unless the diagnostic ends with unterminated captured stderr and no
    /// hint follows.
    #[must_use]
    pub fn render_cli_line(&self, program: &str) -> Vec<u8> {
        let mut rendered = self.render_cli(program);
        let preserves_unterminated_stderr = self.hint.is_none()
            && self
                .stderr
                .as_ref()
                .is_some_and(|stderr| !stderr.ends_with(b"\n"));
        if !preserves_unterminated_stderr && !rendered.ends_with(b"\n") {
            rendered.push(b'\n');
        }
        rendered
    }

    /// Renders this failure for a CLI boundary invoked as `program`.
    ///
    /// The result contains the prefixed plain failure, then the verbatim
    /// captured stderr block when present, then the prefixed `hint:` line when
    /// present, as raw bytes because captured stderr may not be UTF-8. A
    /// newline is inserted before the hint when the preceding output does not
    /// already end with one. Captured stderr bytes are appended unchanged.
    #[must_use]
    pub fn render_cli(&self, program: &str) -> Vec<u8> {
        let mut rendered = format!("{program}: {self}").into_bytes();
        if let Some(stderr) = &self.stderr {
            rendered.push(b'\n');
            rendered.extend_from_slice(stderr);
        }
        if let Some(hint) = &self.hint {
            if !rendered.ends_with(b"\n") {
                rendered.push(b'\n');
            }
            rendered.extend_from_slice(program.as_bytes());
            rendered.extend_from_slice(b": hint: ");
            rendered.extend_from_slice(hint.0.as_bytes());
        }
        rendered
    }
}

fn captured_stderr(stderr: &[u8]) -> Option<Vec<u8>> {
    if stderr.is_empty() {
        None
    } else {
        Some(stderr.to_vec())
    }
}

impl Display for Failure {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.summary)?;
        if let Some(cause) = &self.cause {
            write!(f, ": {cause}")?;
        }
        Ok(())
    }
}

impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    use super::{CommandFailure, Detail, ExitKind, Failure, Hint, Summary, quote, spawn_failure};

    fn output(status: ExitStatus, stderr: &[u8]) -> Output {
        Output {
            status,
            stdout: Vec::new(),
            stderr: stderr.to_vec(),
        }
    }

    #[test]
    fn quote_uses_single_quotes_by_default() {
        let quoted = quote("src/foo.rs");

        assert_eq!(
            quoted, "'src/foo.rs'",
            "input: src/foo.rs; expected: 'src/foo.rs'; actual: {quoted:?}"
        );
    }

    #[test]
    fn quote_uses_double_quotes_when_value_contains_single_quote() {
        let quoted = quote("it's here");

        assert_eq!(
            quoted, "\"it's here\"",
            "input: it's here; expected: \"it's here\"; actual: {quoted:?}"
        );
    }

    #[test]
    fn quote_does_not_escape_contents() {
        let quoted = quote("a'\"b");

        assert_eq!(
            quoted, "\"a'\"b\"",
            "input: a'\"b; expected: \"a'\"b\"; actual: {quoted:?}"
        );
    }

    #[test]
    fn cannot_summary_renders_action_and_object() {
        let summary = Summary::cannot("read", quote("src/foo.rs"));

        assert_eq!(
            summary.to_string(),
            "cannot read 'src/foo.rs'",
            "cannot summary must render action and object; actual: {summary}"
        );
    }

    #[test]
    fn invalid_summary_renders_object() {
        let summary = Summary::invalid(format!("watch file {}", quote("it's here")));

        assert_eq!(
            summary.to_string(),
            "invalid watch file \"it's here\"",
            "invalid summary must render object; actual: {summary}"
        );
    }

    #[test]
    #[should_panic(expected = "summary action must not be empty")]
    fn cannot_summary_rejects_empty_action() {
        let _ = Summary::cannot("", "'file'");
    }

    #[test]
    #[should_panic(expected = "summary object must not be empty")]
    fn cannot_summary_rejects_empty_object() {
        let _ = Summary::cannot("read", "");
    }

    #[test]
    #[should_panic(expected = "summary object must not be empty")]
    fn invalid_summary_rejects_empty_object() {
        let _ = Summary::invalid("");
    }

    #[test]
    #[should_panic(expected = "summary action must start with a lowercase letter")]
    fn cannot_summary_rejects_non_lowercase_action_start() {
        let _ = Summary::cannot("Read", "'file'");
    }

    #[test]
    #[should_panic(expected = "summary action must not end with a period")]
    fn cannot_summary_rejects_trailing_period_in_action() {
        let _ = Summary::cannot("read.", "'file'");
    }

    #[test]
    #[should_panic(expected = "summary object must not end with a period")]
    fn cannot_summary_rejects_trailing_period_in_object() {
        let _ = Summary::cannot("read", "'file'.");
    }

    #[test]
    #[should_panic(expected = "summary object must not end with a period")]
    fn invalid_summary_rejects_trailing_period_in_object() {
        let _ = Summary::invalid("watch file.");
    }

    #[test]
    fn plain_display_renders_summary_without_cause() {
        let failure = Failure::cannot("read", quote("src/foo.rs"));

        assert_eq!(
            failure.to_string(),
            "cannot read 'src/foo.rs'",
            "plain display without cause must render only the summary; actual: {failure}"
        );
    }

    #[test]
    fn plain_display_renders_summary_and_single_cause() {
        let failure =
            Failure::cannot("read", quote("src/foo.rs")).cause(Detail::new("Permission denied"));

        assert_eq!(
            failure.to_string(),
            "cannot read 'src/foo.rs': Permission denied",
            "plain display must append the cause once; actual: {failure}"
        );
    }

    #[test]
    fn plain_display_excludes_prefix_stderr_and_hint() {
        let failure = Failure::cannot("start moat container", quote("app"))
            .cause(Detail::new("image missing"))
            .stderr(b"raw podman output\n")
            .hint(format!("restore {}/image", quote("cache")));

        assert_eq!(
            failure.to_string(),
            "cannot start moat container 'app': image missing",
            "plain display must omit prefix, stderr, and hint; actual: {failure}"
        );
    }

    #[test]
    fn source_returns_underlying_cause() {
        let failure =
            Failure::cannot("read", quote("src/foo.rs")).cause(Detail::new("Permission denied"));

        let source = failure
            .source()
            .expect("a failure with a cause must expose it as its source");

        assert_eq!(
            source.to_string(),
            "Permission denied",
            "source must render the underlying cause; actual: {source}"
        );
    }

    #[test]
    fn source_is_none_without_cause() {
        let failure = Failure::invalid("configuration");

        assert!(
            failure.source().is_none(),
            "a failure without a cause must have no source"
        );
    }

    #[test]
    fn render_cli_orders_prefix_stderr_then_hint() {
        let failure = Failure::cannot("start moat container", quote("app"))
            .cause(CommandFailure::new(
                "podman",
                ExitStatus::from_raw(125 << 8),
            ))
            .stderr(b"raw podman line\n")
            .hint("start the host devshell");

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            concat!(
                "moat: cannot start moat container 'app': 'podman' exited with status 125\n",
                "raw podman line\n",
                "moat: hint: start the host devshell",
            )
            .as_bytes(),
            "CLI rendering must order prefix, stderr, then hint"
        );
    }

    #[test]
    fn render_cli_inserts_newline_before_hint_when_stderr_lacks_trailing_newline() {
        let failure = Failure::invalid("watch file 'src/foo.rs'")
            .stderr(b"raw output")
            .hint("fix the file");

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            concat!(
                "moat: invalid watch file 'src/foo.rs'\n",
                "raw output\n",
                "moat: hint: fix the file",
            )
            .as_bytes(),
            "CLI rendering must insert a newline before a hint after unterminated stderr"
        );
    }

    #[test]
    fn render_cli_preserves_unterminated_stderr_without_hint() {
        let failure = Failure::invalid("watch file 'src/foo.rs'").stderr(b"raw output");

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            b"moat: invalid watch file 'src/foo.rs'\nraw output",
            "CLI rendering must preserve raw stderr without appending a newline when no hint follows"
        );
    }

    #[test]
    fn render_cli_preserves_raw_stderr_whitespace_and_surrounding_newlines() {
        let failure = Failure::invalid("watch file 'src/foo.rs'")
            .stderr(b"\n  indented line\n\n\ttrailing tab\n")
            .hint("fix the file");

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            concat!(
                "moat: invalid watch file 'src/foo.rs'\n",
                "\n  indented line\n\n\ttrailing tab\n",
                "moat: hint: fix the file",
            )
            .as_bytes(),
            "CLI rendering must preserve raw stderr bytes without trimming or reindenting"
        );
    }

    #[test]
    fn render_cli_omits_completely_empty_stderr_block() {
        let failure = Failure::invalid("configuration")
            .stderr(b"")
            .hint("check __NIX_MOAT_CONFIG");

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            concat!(
                "moat: invalid configuration\n",
                "moat: hint: check __NIX_MOAT_CONFIG",
            )
            .as_bytes(),
            "empty captured stderr must not produce a blank block"
        );
    }

    #[test]
    fn render_cli_line_terminates_plain_diagnostic() {
        let failure = Failure::invalid("configuration");

        assert_eq!(
            failure.render_cli_line("moat").as_slice(),
            b"moat: invalid configuration\n",
            "complete diagnostic rendering must terminate plain diagnostics with a newline"
        );
    }

    #[test]
    fn render_cli_line_preserves_unterminated_stderr_without_hint() {
        let failure = Failure::invalid("watch file 'src/foo.rs'").stderr(b"raw output");

        assert_eq!(
            failure.render_cli_line("moat").as_slice(),
            b"moat: invalid watch file 'src/foo.rs'\nraw output",
            "complete diagnostic rendering must not append bytes after unterminated stderr without a hint"
        );
    }

    #[test]
    fn render_cli_line_terminates_after_hint_or_terminated_stderr() {
        let with_hint = Failure::invalid("watch file 'src/foo.rs'")
            .stderr(b"raw output")
            .hint("fix the file");
        assert_eq!(
            with_hint.render_cli_line("moat").as_slice(),
            concat!(
                "moat: invalid watch file 'src/foo.rs'\n",
                "raw output\n",
                "moat: hint: fix the file\n",
            )
            .as_bytes(),
            "complete diagnostic rendering must terminate the hint line"
        );

        let terminated = Failure::invalid("watch file 'src/foo.rs'").stderr(b"raw output\n");
        assert_eq!(
            terminated.render_cli_line("moat").as_slice(),
            b"moat: invalid watch file 'src/foo.rs'\nraw output\n",
            "complete diagnostic rendering must not append an extra newline after terminated stderr"
        );
    }

    #[test]
    fn render_cli_omits_hint_when_absent() {
        let failure =
            Failure::cannot("read", quote("src/foo.rs")).cause(Detail::new("Permission denied"));

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            b"moat: cannot read 'src/foo.rs': Permission denied",
            "CLI rendering must omit the hint line when no hint is attached"
        );
    }

    #[test]
    fn render_cli_preserves_non_utf8_stderr_bytes() {
        let failure = Failure::invalid("configuration").stderr([b'o', b'k', 0xff]);
        let expected = b"moat: invalid configuration\nok\xff";
        let rendered = failure.render_cli("moat");

        assert_eq!(
            rendered.as_slice(),
            expected.as_slice(),
            "input: stderr [b'o', b'k', 0xff]; expected: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn render_cli_line_preserves_non_utf8_stderr_bytes() {
        let failure = Failure::invalid("configuration").stderr([b'o', b'k', 0xff]);
        let expected = b"moat: invalid configuration\nok\xff";
        let rendered = failure.render_cli_line("moat");

        assert_eq!(
            rendered.as_slice(),
            expected.as_slice(),
            "input: stderr [b'o', b'k', 0xff]; expected: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn command_failure_preserves_non_utf8_stderr_bytes() {
        let failure = Failure::cannot("start moat container", quote("app")).command_failure(
            "podman",
            &output(ExitStatus::from_raw(1 << 8), b"bad \xff\n"),
        );
        let expected =
            b"moat: cannot start moat container 'app': 'podman' exited with status 1\nbad \xff\n";
        let rendered = failure.render_cli("moat");

        assert_eq!(
            rendered.as_slice(),
            expected.as_slice(),
            "input: podman status 1 stderr [b'b', b'a', b'd', b' ', 0xff, b'\\n']; expected: {expected:?}; actual: {rendered:?}"
        );
    }

    #[test]
    fn hint_accepts_owned_runtime_text_and_renders_as_separate_line() {
        let server = String::from("moat-server");
        let failure =
            Failure::cannot("start", quote(&server)).hint(format!("run {}", quote(&server)));

        let hint = Hint::new(format!("run {}", quote(&server)));

        assert_eq!(
            failure.render_cli("moat").as_slice(),
            b"moat: cannot start 'moat-server'\nmoat: hint: run 'moat-server'",
            "hint must accept owned text with runtime values and render separately"
        );
        assert_eq!(
            hint.to_string(),
            "run 'moat-server'",
            "hint must display its owned text; actual: {hint}"
        );
    }

    #[test]
    fn runtime_failure_maps_to_exit_status_one() {
        let failure = Failure::cannot("read", "'src/foo.rs'");

        assert_eq!(
            failure.exit_code(),
            1,
            "runtime failures must exit with status 1; actual kind: {:?}",
            failure.kind()
        );
        assert_eq!(
            ExitKind::Runtime.exit_code(),
            1,
            "runtime exit kind must map to status 1"
        );
    }

    #[test]
    fn usage_failure_maps_to_exit_status_two() {
        let failure = Failure::invalid("invocation").usage();

        assert_eq!(
            failure.kind(),
            ExitKind::Usage,
            "usage builder must set the usage exit kind"
        );
        assert_eq!(
            failure.exit_code(),
            2,
            "usage failures must exit with status 2"
        );
        assert_eq!(
            ExitKind::Usage.exit_code(),
            2,
            "usage exit kind must map to status 2"
        );
    }

    #[test]
    fn command_failure_renders_exited_status() {
        let failure = Failure::cannot("start moat container", quote("app")).command_failure(
            "podman",
            &output(ExitStatus::from_raw(125 << 8), b"stderr detail\n"),
        );

        assert_eq!(
            failure.to_string(),
            "cannot start moat container 'app': 'podman' exited with status 125",
            "exited command failure must render program and exit code; actual: {failure}"
        );
        assert_eq!(
            failure.render_cli("moat").as_slice(),
            concat!(
                "moat: cannot start moat container 'app': 'podman' exited with status 125\n",
                "stderr detail\n",
            )
            .as_bytes(),
            "command failure builder must attach captured stderr to the boundary"
        );
    }

    #[test]
    fn command_failure_renders_terminating_signal() {
        let failure = Failure::cannot("start moat container", quote("app"))
            .command_failure("podman", &output(ExitStatus::from_raw(9), b""));

        assert_eq!(
            failure.to_string(),
            "cannot start moat container 'app': 'podman' terminated by signal 9",
            "signaled command failure must render program and signal; actual: {failure}"
        );
        assert_eq!(
            failure.render_cli("moat").as_slice(),
            b"moat: cannot start moat container 'app': 'podman' terminated by signal 9",
            "empty command stderr must be omitted from CLI rendering"
        );
    }

    #[test]
    fn command_failure_quotes_program_with_single_quote_using_double_quotes() {
        let cause = CommandFailure::new("it's-tool", ExitStatus::from_raw(2 << 8));

        assert_eq!(
            cause.to_string(),
            "\"it's-tool\" exited with status 2",
            "command program must use the quoting helper; actual: {cause}"
        );
    }

    #[test]
    fn spawn_failure_uses_operation_summary_and_io_error_cause() {
        let failure = spawn_failure(
            "nix",
            io::Error::new(io::ErrorKind::NotFound, "No such file or directory"),
        );

        assert_eq!(
            failure.to_string(),
            "cannot run 'nix': No such file or directory",
            "spawn failure must use the operation summary and OS error cause; actual: {failure}"
        );
    }

    #[test]
    fn detail_displays_plain_text() {
        let detail = Detail::new("cache metadata is missing");

        assert_eq!(
            detail.to_string(),
            "cache metadata is missing",
            "detail must display its plain text; actual: {detail}"
        );
    }
}
