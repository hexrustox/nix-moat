//! Configurable minimum **Log level** threshold for **Log messages**.

use std::fmt;

/// Configured minimum **Log level** for **moat server** **Log messages**.
///
/// Levels are ordered `ERROR` > `WARNING` > `INFO`; a configured level is the
/// minimum line level that may be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// Emit `INFO`, `WARNING`, and `ERROR` lines.
    Info,
    /// Emit `WARNING` and `ERROR` lines.
    Warning,
    /// Emit only `ERROR` lines.
    Error,
}

impl LogLevel {
    /// Accepted lowercase configuration spellings listed in diagnostics.
    pub const ACCEPTED_VALUES: &str = "'error', 'warning', or 'info'";

    /// Parses an exact lowercase **Log level** value.
    #[must_use]
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"error" => Some(Self::Error),
            b"warning" => Some(Self::Warning),
            b"info" => Some(Self::Info),
            _ => None,
        }
    }

    /// Returns the canonical lowercase spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    /// Returns the uppercase level label used in **Log message** lines.
    #[must_use]
    pub const fn message_label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
        }
    }

    /// Returns whether a line at this level meets `minimum`.
    #[must_use]
    pub fn is_at_least(self, minimum: Self) -> bool {
        self >= minimum
    }

    /// Returns the diagnostic cause for a configured value that is not accepted.
    #[must_use]
    pub fn invalid_configuration_message() -> String {
        format!("logLevel must be one of {}", Self::ACCEPTED_VALUES)
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::LogLevel;

    #[test]
    fn parse_accepts_only_exact_lowercase_values() {
        for (value, expected) in [
            (&b"error"[..], LogLevel::Error),
            (b"warning", LogLevel::Warning),
            (b"info", LogLevel::Info),
        ] {
            assert_eq!(
                LogLevel::parse(value),
                Some(expected),
                "input: {value:?}; expected: canonical log level {expected:?}"
            );
        }

        for value in [
            &b""[..],
            b"INFO",
            b"Warning",
            b"debug",
            b" info",
            b"info ",
            b"warning\n",
        ] {
            assert_eq!(
                LogLevel::parse(value),
                None,
                "input: {value:?}; expected: strict lowercase parsing rejection"
            );
        }
    }

    #[test]
    fn renders_canonical_lowercase_and_orders_error_above_warning_above_info() {
        assert_eq!(LogLevel::Error.to_string(), "error");
        assert_eq!(LogLevel::Warning.to_string(), "warning");
        assert_eq!(LogLevel::Info.to_string(), "info");
        assert!(LogLevel::Error > LogLevel::Warning);
        assert!(LogLevel::Warning > LogLevel::Info);
        assert!(LogLevel::Error.is_at_least(LogLevel::Info));
        assert!(LogLevel::Warning.is_at_least(LogLevel::Warning));
        assert!(LogLevel::Info.is_at_least(LogLevel::Info));
        assert!(!LogLevel::Warning.is_at_least(LogLevel::Error));
        assert!(!LogLevel::Info.is_at_least(LogLevel::Warning));
    }
}
