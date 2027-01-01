//! The moat devshell fingerprint and its empty state.

use std::fmt::{Formatter, Result as FmtResult};

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::failure::{Detail, Failure, quote};

/// Fingerprint of a project's configured moat devshell inputs.
///
/// `Active` holds a non-empty single-line fingerprint value. `Empty` means no
/// watch files are configured, so no fingerprint is present and the moat
/// devshell cache and the loaded **moat devshell environment** of a running
/// **moat server** are always stale. The moat container is governed separately
/// by its **container fingerprint**.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "fingerprint", rename_all = "lowercase")]
pub enum MoatDevShellFingerprint {
    /// A present fingerprint value.
    Active(String),
    /// No fingerprint is present because no watch files are configured.
    Empty,
}

impl MoatDevShellFingerprint {
    /// Creates an active fingerprint from a non-empty single-line value.
    ///
    /// # Errors
    ///
    /// Returns an error when `value` is empty or contains a CR or LF.
    pub fn active(value: String) -> Result<Self, Failure> {
        let fingerprint = Self::Active(value);
        fingerprint
            .validate()
            .map_err(|detail| Failure::invalid("moat devshell fingerprint").cause(detail))?;
        Ok(fingerprint)
    }

    pub(crate) fn validate(&self) -> Result<(), Detail> {
        if let Self::Active(value) = self {
            validate_active_value(value)?;
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for MoatDevShellFingerprint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FingerprintVisitor;

        impl<'de> Visitor<'de> for FingerprintVisitor {
            type Value = MoatDevShellFingerprint;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> FmtResult {
                formatter.write_str(
                    "a moat devshell fingerprint object with a 'state' field and optional 'fingerprint' field",
                )
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["state", "fingerprint"];

                let mut state: Option<String> = None;
                let mut fingerprint: Option<String> = None;
                while let Some(key) = map
                    .next_key::<String>()
                    .map_err(|_| de::Error::custom("object field name must be a string"))?
                {
                    match key.as_str() {
                        "state" => {
                            if state.is_some() {
                                return Err(de::Error::custom(format!(
                                    "duplicate field {}",
                                    quote("state")
                                )));
                            }
                            state = Some(map.next_value::<String>().map_err(|_| {
                                de::Error::custom(format!(
                                    "field {} must be a string",
                                    quote("state")
                                ))
                            })?);
                        }
                        "fingerprint" => {
                            if fingerprint.is_some() {
                                return Err(de::Error::custom(format!(
                                    "duplicate field {}",
                                    quote("fingerprint")
                                )));
                            }
                            fingerprint = Some(map.next_value::<String>().map_err(|_| {
                                de::Error::custom(format!(
                                    "field {} must be a string",
                                    quote("fingerprint")
                                ))
                            })?);
                        }
                        _ => {
                            let expected = FIELDS.iter().map(quote).collect::<Vec<_>>().join(", ");
                            return Err(de::Error::custom(format!(
                                "unknown field {}, expected one of {expected}",
                                quote(&key)
                            )));
                        }
                    }
                }

                let state = state.ok_or_else(|| {
                    de::Error::custom(format!("missing field {}", quote("state")))
                })?;
                match state.as_str() {
                    "active" => {
                        let value = fingerprint.ok_or_else(|| {
                            de::Error::custom(format!("missing field {}", quote("fingerprint")))
                        })?;
                        validate_active_value(&value).map_err(|detail| {
                            de::Error::custom(format!("moat devshell fingerprint {detail}"))
                        })?;
                        Ok(MoatDevShellFingerprint::Active(value))
                    }
                    "empty" => {
                        if fingerprint.is_some() {
                            return Err(de::Error::custom(format!(
                                "field {} is not allowed when state is {}",
                                quote("fingerprint"),
                                quote("empty")
                            )));
                        }
                        Ok(MoatDevShellFingerprint::Empty)
                    }
                    other => Err(de::Error::custom(format!(
                        "unknown variant {}, expected 'active' or 'empty'",
                        quote(other)
                    ))),
                }
            }
        }

        deserializer.deserialize_map(FingerprintVisitor)
    }
}

fn validate_active_value(value: &str) -> Result<(), Detail> {
    if value.is_empty() || value.contains(['\r', '\n']) {
        return Err(Detail::new(
            "must be a non-empty single-line string without CR or LF",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::MoatDevShellFingerprint;

    #[test]
    fn active_fingerprint_preserves_a_valid_single_line_value() {
        let fingerprint = MoatDevShellFingerprint::active("fingerprint".to_owned())
            .expect("a non-empty single-line fingerprint should be valid");

        assert_eq!(
            fingerprint,
            MoatDevShellFingerprint::Active("fingerprint".to_owned()),
            "active construction must preserve the fingerprint value"
        );
    }

    #[test]
    fn active_fingerprint_rejects_empty_and_multiline_values() {
        for value in ["", "line\rbreak", "line\nbreak"] {
            let error = MoatDevShellFingerprint::active(value.to_owned())
                .expect_err("empty or multiline fingerprints must be rejected");

            assert_eq!(
                error.to_string(),
                "invalid moat devshell fingerprint: must be a non-empty single-line string without CR or LF",
                "rejected value {value:?} must expose the fingerprint validation rule"
            );
            assert!(
                error.source().is_some(),
                "rejected value {value:?} must expose the validation cause"
            );
        }
    }

    #[test]
    fn active_fingerprint_serializes_as_a_tagged_json_object() {
        let fingerprint = MoatDevShellFingerprint::Active("fingerprint".to_owned());
        let json = serde_json::to_string(&fingerprint)
            .expect("active fingerprint should serialize to JSON");

        assert_eq!(
            json, r#"{"state":"active","fingerprint":"fingerprint"}"#,
            "active fingerprint must serialize with explicit state and fingerprint fields"
        );
    }

    #[test]
    fn empty_fingerprint_serializes_as_a_tagged_json_object_without_content() {
        let json = serde_json::to_string(&MoatDevShellFingerprint::Empty)
            .expect("empty fingerprint should serialize to JSON");

        assert_eq!(
            json, r#"{"state":"empty"}"#,
            "empty fingerprint must serialize with only its state field"
        );
    }

    #[test]
    fn fingerprint_round_trips_through_tagged_json() {
        for fingerprint in [
            MoatDevShellFingerprint::Active("fingerprint".to_owned()),
            MoatDevShellFingerprint::Empty,
        ] {
            let json =
                serde_json::to_string(&fingerprint).expect("fingerprint should serialize to JSON");
            let parsed: MoatDevShellFingerprint = serde_json::from_str(&json)
                .unwrap_or_else(|error| panic!("serialized {json} should parse: {error}"));

            assert_eq!(
                parsed, fingerprint,
                "tagged JSON round trip must preserve fingerprint state and value"
            );
        }
    }

    #[test]
    fn fingerprint_deserialization_rejects_legacy_and_malformed_shapes() {
        let invalid = [
            ("null", "null"),
            ("array", "[]"),
            ("legacy active string", r#""fingerprint""#),
            ("old empty state", r#"{"state":"empty","fingerprint":null}"#),
            (
                "empty with content",
                r#"{"state":"empty","fingerprint":"unexpected"}"#,
            ),
            ("active missing value", r#"{"state":"active"}"#),
            ("wrong state type", r#"{"state":1}"#),
            (
                "wrong active value type",
                r#"{"state":"active","fingerprint":1}"#,
            ),
            (
                "active empty value",
                r#"{"state":"active","fingerprint":""}"#,
            ),
            (
                "active CR value",
                r#"{"state":"active","fingerprint":"line\rbreak"}"#,
            ),
            (
                "active LF value",
                r#"{"state":"active","fingerprint":"line\nbreak"}"#,
            ),
            ("unknown state", r#"{"state":"unknown"}"#),
            ("missing state", r#"{"fingerprint":"fingerprint"}"#),
            (
                "empty with extra field",
                r#"{"state":"empty","extra":true}"#,
            ),
            (
                "active with extra field",
                r#"{"state":"active","fingerprint":"fingerprint","extra":true}"#,
            ),
            ("duplicate state", r#"{"state":"empty","state":"empty"}"#),
            (
                "duplicate content",
                r#"{"state":"active","fingerprint":"a","fingerprint":"b"}"#,
            ),
        ];

        for (label, json) in invalid {
            let error = serde_json::from_str::<MoatDevShellFingerprint>(json)
                .expect_err(&format!("{label} must be rejected: {json}"));
            let message = error.to_string();

            assert!(
                !message.contains('`'),
                "{label} error must use repo quoting rather than backticks; actual: {message:?}"
            );
        }
    }
}
