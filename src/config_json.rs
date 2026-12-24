//! Strict environment configuration JSON parsing shared by configuration modules.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

use crate::failure::{Detail, Failure};

pub(crate) fn parse<T>(environment_variable: &str, value: &[u8]) -> Result<T, Failure>
where
    T: DeserializeOwned,
{
    let text = std::str::from_utf8(value).map_err(|_| {
        invalid_environment_variable(
            environment_variable,
            Detail::new("value is not valid UTF-8"),
        )
    })?;
    serde_json::from_str(text).map_err(|error| {
        invalid_environment_variable(environment_variable, Detail::new(error.to_string()))
    })
}

/// Wrapper distinguishing an absent field from a present value, including `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequiredField<T>(Option<T>);

impl<T> Default for RequiredField<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T> Deserialize<'de> for RequiredField<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

impl<T> RequiredField<T> {
    /// Returns the present value, or a missing-field detail naming `field`.
    pub(crate) fn require(self, field: &str) -> Result<T, Detail> {
        self.0
            .ok_or_else(|| Detail::new(format!("missing field `{field}`")))
    }
}

fn invalid_environment_variable(environment_variable: &str, cause: Detail) -> Failure {
    Failure::invalid(format!("environment variable {environment_variable}")).cause(cause)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use serde::Deserialize;

    use super::{RequiredField, parse};

    const TEST_ENVIRONMENT_VARIABLE: &str = "NIX_MOAT_TEST_CONFIG";

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TestConfig {
        name: String,
    }

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RequiredFieldConfig {
        #[serde(default)]
        fingerprint: RequiredField<Option<String>>,
    }

    #[test]
    fn parse_distinguishes_missing_required_field_from_explicit_null() {
        let missing: RequiredFieldConfig = parse(TEST_ENVIRONMENT_VARIABLE, b"{}")
            .expect("missing required field must deserialize as an absent marker");
        let error = missing
            .fingerprint
            .require("fingerprint")
            .expect_err("absent required field must be rejected");

        assert_eq!(
            error.to_string(),
            "missing field `fingerprint`",
            "absent required field must name the field in its diagnostic"
        );

        let explicit_null: RequiredFieldConfig =
            parse(TEST_ENVIRONMENT_VARIABLE, br#"{"fingerprint":null}"#)
                .expect("explicit null must deserialize as a present value");
        assert_eq!(
            explicit_null
                .fingerprint
                .require("fingerprint")
                .expect("explicit null must satisfy the required field"),
            None,
            "explicit null must remain distinguishable from an absent field"
        );

        let present: RequiredFieldConfig =
            parse(TEST_ENVIRONMENT_VARIABLE, br#"{"fingerprint":"value"}"#)
                .expect("present value must deserialize");
        assert_eq!(
            present
                .fingerprint
                .require("fingerprint")
                .expect("present value must satisfy the required field"),
            Some("value".to_owned()),
            "present field must preserve its value"
        );
    }

    #[test]
    fn parse_deserializes_valid_configuration() {
        let config: TestConfig = parse(TEST_ENVIRONMENT_VARIABLE, br#"{"name":"moat"}"#)
            .expect("valid strict configuration must parse");

        assert_eq!(
            config,
            TestConfig {
                name: "moat".to_owned(),
            },
            "parsed value must preserve configuration fields"
        );
    }

    #[test]
    fn parse_enforces_strictness_matrix() {
        let invalid_cases: [(&str, &[u8], &str); 8] = [
            (
                "non-UTF-8 input",
                b"{\"name\":\"\xff\"}",
                "value is not valid UTF-8",
            ),
            ("malformed JSON", b"{", "EOF while parsing"),
            ("non-object JSON", b"null", "invalid type: null"),
            (
                "duplicate field",
                br#"{"name":"moat","name":"moat"}"#,
                "duplicate field `name`",
            ),
            (
                "unknown field",
                br#"{"name":"moat","extra":true}"#,
                "unknown field `extra`",
            ),
            ("missing required field", b"{}", "missing field `name`"),
            (
                "wrong type",
                br#"{"name":1}"#,
                "invalid type: integer `1`, expected a string",
            ),
            (
                "trailing data",
                br#"{"name":"moat"} {}"#,
                "trailing characters",
            ),
        ];
        let expected_summary = format!("invalid environment variable {TEST_ENVIRONMENT_VARIABLE}");

        for (label, value, expected_detail) in invalid_cases {
            let error = parse::<TestConfig>(TEST_ENVIRONMENT_VARIABLE, value)
                .expect_err(&format!("{label} must be rejected"));
            let message = error.to_string();
            let source = error
                .source()
                .unwrap_or_else(|| panic!("{label} must expose its cause as the failure source"));
            let cause = source.to_string();

            assert!(
                message.starts_with(&format!("{expected_summary}: ")),
                "{label} must render one environment-variable summary; actual: {message:?}"
            );
            assert_eq!(
                message,
                format!("{expected_summary}: {cause}"),
                "{label} must append the cause once after the environment-variable summary"
            );
            assert!(
                cause.contains(expected_detail),
                "{label} must expose serde detail {expected_detail:?}; actual cause: {cause:?}"
            );
        }
    }

    #[test]
    fn parse_wraps_failure_with_environment_variable_summary_and_source() {
        let error = parse::<TestConfig>(TEST_ENVIRONMENT_VARIABLE, b"{\"name\":\"\xff\"}")
            .expect_err("non-UTF-8 configuration must be rejected");

        assert_eq!(
            error.to_string(),
            "invalid environment variable NIX_MOAT_TEST_CONFIG: value is not valid UTF-8",
            "parse failure must render the environment-variable summary and cause"
        );
        assert_eq!(
            error
                .source()
                .expect("parse failure must expose its cause")
                .to_string(),
            "value is not valid UTF-8",
            "parse failure must expose the parse detail as its source"
        );
    }
}
