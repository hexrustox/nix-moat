//! Strict environment configuration JSON parsing shared by configuration modules.

use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Visitor};

use crate::failure::{Detail, Failure, quote};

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
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = T::deserialize(ObjectDeserializer {
        inner: &mut deserializer,
    });
    let parsed = value.and_then(|value| {
        deserializer.end()?;
        Ok(value)
    });
    parsed.map_err(|error| {
        invalid_environment_variable(environment_variable, Detail::new(error.to_string()))
    })
}

/// Enforces a top-level JSON object while preserving the target type's own
/// deserializer and diagnostics.
struct ObjectDeserializer<D> {
    inner: D,
}

macro_rules! forward_deserialize {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.inner.$method(visitor)
            }
        )*
    };
}

impl<'de, D> Deserializer<'de> for ObjectDeserializer<D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_map(visitor)
    }

    forward_deserialize!(
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_option,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_newtype_struct(name, visitor)
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_tuple_struct(name, len, visitor)
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_enum(name, variants, visitor)
    }
}

/// Provides the JSON field name used in required-field diagnostics.
pub(crate) trait FieldName {
    const NAME: &'static str;
}

/// Wrapper distinguishing an absent field from a present value, including `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequiredField<F, T>(Option<T>, PhantomData<F>);

impl<F, T> Default for RequiredField<F, T> {
    fn default() -> Self {
        Self(None, PhantomData)
    }
}

impl<'de, F, T> Deserialize<'de> for RequiredField<F, T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        T::deserialize(deserializer).map(|value| Self(Some(value), PhantomData))
    }
}

impl<F, T> RequiredField<F, T>
where
    F: FieldName,
{
    /// Returns the present value, or a missing-field detail naming `F`.
    pub(crate) fn require(self) -> Result<T, Detail> {
        self.0
            .ok_or_else(|| Detail::new(format!("missing field {}", quote(F::NAME))))
    }
}

fn invalid_environment_variable(environment_variable: &str, cause: Detail) -> Failure {
    Failure::invalid(format!("environment variable {environment_variable}")).cause(cause)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use serde::Deserialize;

    use super::{FieldName, RequiredField, parse};

    const TEST_ENVIRONMENT_VARIABLE: &str = "NIX_MOAT_TEST_CONFIG";

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TestConfig {
        name: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FingerprintField;

    impl FieldName for FingerprintField {
        const NAME: &'static str = "fingerprint";
    }

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RequiredFieldConfig {
        #[serde(default)]
        fingerprint: RequiredField<FingerprintField, Option<String>>,
    }

    type RequiredFieldCase = (&'static str, &'static [u8], Result<Option<String>, String>);

    #[test]
    fn parse_distinguishes_missing_required_field_from_explicit_null() {
        let cases: [RequiredFieldCase; 3] = [
            (
                "absent required field",
                b"{}",
                Err("missing field 'fingerprint'".to_owned()),
            ),
            ("explicit null", br#"{"fingerprint":null}"#, Ok(None)),
            (
                "present value",
                br#"{"fingerprint":"value"}"#,
                Ok(Some("value".to_owned())),
            ),
        ];

        for (label, input, expected) in cases {
            let config: RequiredFieldConfig = parse(TEST_ENVIRONMENT_VARIABLE, input)
                .unwrap_or_else(|error| panic!("{label} must deserialize: {error}"));
            let actual = config
                .fingerprint
                .require()
                .map_err(|detail| detail.to_string());

            assert_eq!(
                actual,
                expected,
                "{label} must preserve missing-versus-null behavior; input: {:?}; expected: {expected:?}; actual: {actual:?}",
                String::from_utf8_lossy(input)
            );
        }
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
        let invalid_cases: [(&str, &[u8], &str); 10] = [
            (
                "non-UTF-8 input",
                b"{\"name\":\"\xff\"}",
                "value is not valid UTF-8",
            ),
            ("malformed JSON", b"{", "EOF while parsing"),
            (
                "non-object null JSON",
                b"null",
                "invalid type: null, expected struct TestConfig",
            ),
            (
                "non-object array JSON",
                b"[]",
                "invalid type: sequence, expected struct TestConfig",
            ),
            (
                "non-object string JSON",
                br#""moat""#,
                "invalid type: string \"moat\", expected struct TestConfig",
            ),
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
}
