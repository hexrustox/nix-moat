//! Lossless environment snapshots for process handoff.

use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::Command;

use thiserror::Error;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Failure to encode an environment snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EncodeError {
    /// An entry or the entry count exceeds the snapshot length prefix.
    #[error("environment snapshot entry is too large")]
    TooLarge,
}

/// Failure to decode an encoded environment snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DecodeError {
    /// The encoded snapshot value was empty.
    #[error("environment snapshot is empty")]
    Empty,
    /// The value was not valid padded base64.
    #[error("environment snapshot is not valid base64")]
    Base64,
    /// The snapshot payload ended before its declared fields.
    #[error("environment snapshot is truncated")]
    Truncated,
    /// The snapshot payload had bytes after its last entry.
    #[error("environment snapshot has trailing bytes")]
    TrailingBytes,
    /// The entry count could not fit in the remaining payload.
    #[error("environment snapshot entry count is invalid")]
    InvalidCount,
    /// An entry key was empty or contained an invalid byte.
    #[error("environment snapshot key is invalid")]
    InvalidKey,
    /// An entry value contained a NUL byte.
    #[error("environment snapshot value is invalid")]
    InvalidValue,
}

/// Lossless snapshot of a process environment.
///
/// Entries preserve raw bytes, including non-UTF-8 bytes, and are encoded as
/// padded base64 of a little-endian length-prefixed binary representation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvironmentSnapshot {
    entries: Vec<(OsString, OsString)>,
}

impl EnvironmentSnapshot {
    /// Captures the current process environment.
    #[must_use]
    pub fn capture() -> Self {
        Self {
            entries: env::vars_os().collect(),
        }
    }

    /// Captures process environment entries accepted by `keep`.
    #[must_use]
    pub fn capture_filtered(mut keep: impl FnMut(&OsStr) -> bool) -> Self {
        Self {
            entries: env::vars_os()
                .filter(|(key, _)| keep(key.as_os_str()))
                .collect(),
        }
    }

    /// Creates a snapshot from raw name/value byte pairs.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::TooLarge`] when the entry count or a field
    /// exceeds a 32-bit length prefix.
    pub fn from_raw_entries(
        entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, EncodeError> {
        let mut snapshot = Self::default();
        for (key, value) in entries {
            snapshot
                .entries
                .push((OsString::from_vec(key), OsString::from_vec(value)));
        }
        let _ = u32::try_from(snapshot.entries.len()).map_err(|_| EncodeError::TooLarge)?;
        for (key, value) in &snapshot.entries {
            let _ = u32::try_from(key.as_bytes().len()).map_err(|_| EncodeError::TooLarge)?;
            let _ = u32::try_from(value.as_bytes().len()).map_err(|_| EncodeError::TooLarge)?;
        }
        Ok(snapshot)
    }

    /// Returns the snapshot entries in captured order.
    pub fn entries(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
    }

    /// Encodes the snapshot as an ASCII base64 environment value.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::TooLarge`] when the entry count or a field
    /// exceeds a 32-bit length prefix.
    pub fn encode(&self) -> Result<String, EncodeError> {
        let count = u32::try_from(self.entries.len()).map_err(|_| EncodeError::TooLarge)?;
        let mut payload = Vec::new();
        payload.extend_from_slice(&count.to_le_bytes());
        for (key, value) in &self.entries {
            let key = key.as_bytes();
            let value = value.as_bytes();
            let key_length = u32::try_from(key.len()).map_err(|_| EncodeError::TooLarge)?;
            let value_length = u32::try_from(value.len()).map_err(|_| EncodeError::TooLarge)?;
            payload.extend_from_slice(&key_length.to_le_bytes());
            payload.extend_from_slice(key);
            payload.extend_from_slice(&value_length.to_le_bytes());
            payload.extend_from_slice(value);
        }
        Ok(base64_encode(&payload))
    }

    /// Decodes an encoded snapshot value.
    ///
    /// # Errors
    ///
    /// Returns a [`DecodeError`] when the value is not valid padded base64,
    /// is truncated or has trailing bytes, has an invalid count, or contains
    /// an invalid key or value.
    pub fn decode(encoded: &OsStr) -> Result<Self, DecodeError> {
        let encoded = encoded.as_bytes();
        if encoded.is_empty() {
            return Err(DecodeError::Empty);
        }
        let payload = base64_decode(encoded)?;
        let mut cursor = Cursor::new(&payload);
        let count = cursor.read_u32()?;
        let count = usize::try_from(count).map_err(|_| DecodeError::InvalidCount)?;
        if count > cursor.remaining() / 8 {
            return Err(DecodeError::InvalidCount);
        }
        let mut entries = Vec::new();
        for _ in 0..count {
            let key = cursor.read_bytes()?;
            let value = cursor.read_bytes()?;
            if key.is_empty() || key.contains(&b'=') || key.contains(&0) {
                return Err(DecodeError::InvalidKey);
            }
            if value.contains(&0) {
                return Err(DecodeError::InvalidValue);
            }
            entries.push((
                OsString::from_vec(key.to_vec()),
                OsString::from_vec(value.to_vec()),
            ));
        }
        if !cursor.is_finished() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self { entries })
    }

    /// Clears `command`'s environment and replaces it with this snapshot.
    pub fn apply_cleared(&self, command: &mut Command) {
        command.env_clear();
        for (key, value) in &self.entries {
            command.env(key, value);
        }
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    fn is_finished(&self) -> bool {
        self.position == self.bytes.len()
    }

    fn read_u32(&mut self) -> Result<u32, DecodeError> {
        if self.remaining() < 4 {
            return Err(DecodeError::Truncated);
        }
        let value = u32::from_le_bytes([
            self.bytes[self.position],
            self.bytes[self.position + 1],
            self.bytes[self.position + 2],
            self.bytes[self.position + 3],
        ]);
        self.position += 4;
        Ok(value)
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let length = self.read_u32()?;
        let length = usize::try_from(length).map_err(|_| DecodeError::Truncated)?;
        if length > self.remaining() {
            return Err(DecodeError::Truncated);
        }
        let end = self.position + length;
        let bytes = &self.bytes[self.position..end];
        self.position = end;
        Ok(bytes)
    }
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied();
        let third = chunk.get(2).copied();
        encoded.push(char::from(BASE64_ALPHABET[usize::from(first >> 2)]));
        let first_low = (first & 0x03) << 4;
        encoded.push(char::from(
            BASE64_ALPHABET[usize::from(match second {
                Some(second) => first_low | (second >> 4),
                None => first_low,
            })],
        ));
        if let Some(second) = second {
            let second_low = (second & 0x0f) << 2;
            encoded.push(char::from(
                BASE64_ALPHABET[usize::from(match third {
                    Some(third) => second_low | (third >> 6),
                    None => second_low,
                })],
            ));
            match third {
                Some(third) => {
                    encoded.push(char::from(BASE64_ALPHABET[usize::from(third & 0x3f)]));
                }
                None => encoded.push('='),
            }
        } else {
            encoded.push('=');
            encoded.push('=');
        }
    }
    encoded
}

fn base64_decode(encoded: &[u8]) -> Result<Vec<u8>, DecodeError> {
    if !encoded.len().is_multiple_of(4) {
        return Err(DecodeError::Base64);
    }
    let mut decoded = Vec::with_capacity(encoded.len() / 4 * 3);
    let chunk_count = encoded.len() / 4;
    let (chunks, _remainder) = encoded.as_chunks::<4>();
    for (index, chunk) in chunks.iter().enumerate() {
        let last = index + 1 == chunk_count;
        let first = base64_value(chunk[0]).ok_or(DecodeError::Base64)?;
        let second = base64_value(chunk[1]).ok_or(DecodeError::Base64)?;
        let third = if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return Err(DecodeError::Base64);
            }
            None
        } else {
            Some(base64_value(chunk[2]).ok_or(DecodeError::Base64)?)
        };
        let fourth = if chunk[3] == b'=' {
            if !last {
                return Err(DecodeError::Base64);
            }
            None
        } else {
            Some(base64_value(chunk[3]).ok_or(DecodeError::Base64)?)
        };
        if third.is_none() && fourth.is_some() {
            return Err(DecodeError::Base64);
        }
        decoded.push((first << 2) | (second >> 4));
        if let Some(third) = third {
            decoded.push((second << 4) | (third >> 2));
            if let Some(fourth) = fourth {
                decoded.push((third << 6) | fourth);
            }
        }
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use super::{DecodeError, EnvironmentSnapshot};

    #[test]
    fn snapshot_round_trips_arbitrary_non_utf8_bytes() {
        let entries = vec![
            (b"PLAIN".to_vec(), b"value".to_vec()),
            (b"RAW".to_vec(), vec![0xff, b'a', 0xfe, b'\'', b'\\']),
            (b"EMPTY".to_vec(), Vec::new()),
        ];
        let snapshot = EnvironmentSnapshot::from_raw_entries(entries.clone())
            .expect("raw entries should fit length prefixes");
        let encoded = snapshot.encode().expect("snapshot should encode");

        let decoded = EnvironmentSnapshot::decode(OsStr::new(&encoded))
            .unwrap_or_else(|error| panic!("encoded snapshot should decode: {error}"));

        let actual: Vec<(Vec<u8>, Vec<u8>)> = decoded
            .entries()
            .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect();
        assert_eq!(
            actual, entries,
            "input: raw entries including non-UTF-8 value; expected: exact byte round trip; actual: {actual:?}"
        );
    }

    #[test]
    fn empty_snapshot_round_trips() {
        let snapshot = EnvironmentSnapshot::default();
        let encoded = snapshot.encode().expect("empty snapshot should encode");
        assert_eq!(
            encoded, "AAAAAA==",
            "input: empty snapshot; expected: base64 of zero entry count; actual: {encoded:?}"
        );
        let decoded = EnvironmentSnapshot::decode(OsStr::new(&encoded))
            .expect("empty snapshot should decode");
        assert_eq!(
            decoded, snapshot,
            "input: encoded empty snapshot; expected: empty snapshot; actual: {decoded:?}"
        );
    }

    #[test]
    fn snapshot_rejects_malformed_encodings() {
        let cases: [(&str, &[u8], DecodeError); 5] = [
            ("empty", b"", DecodeError::Empty),
            ("bad base64 character", b"!!!!", DecodeError::Base64),
            ("bad base64 length", b"AAA", DecodeError::Base64),
            ("truncated count", b"AAAA", DecodeError::Truncated),
            (
                "count exceeds payload",
                b"BAAAAA==",
                DecodeError::InvalidCount,
            ),
        ];
        for (label, encoded, expected) in cases {
            let error = EnvironmentSnapshot::decode(OsStr::from_bytes(encoded)).expect_err(label);
            assert_eq!(
                error, expected,
                "input: {label} ({encoded:?}); expected: {expected:?}; actual: {error:?}"
            );
        }

        let truncated_entry = {
            let mut payload = 1_u32.to_le_bytes().to_vec();
            payload.extend_from_slice(&8_u32.to_le_bytes());
            payload.extend_from_slice(b"KEY");
            payload.extend_from_slice(&0_u32.to_le_bytes());
            super::base64_encode(&payload)
        };
        let error = EnvironmentSnapshot::decode(OsStr::new(&truncated_entry))
            .expect_err("truncated entry must fail");
        assert_eq!(
            error,
            DecodeError::Truncated,
            "input: key length longer than remaining payload; expected: Truncated; actual: {error:?}"
        );

        let invalid_key = {
            let mut payload = 1_u32.to_le_bytes().to_vec();
            payload.extend_from_slice(&1_u32.to_le_bytes());
            payload.push(b'=');
            payload.extend_from_slice(&0_u32.to_le_bytes());
            super::base64_encode(&payload)
        };
        let error = EnvironmentSnapshot::decode(OsStr::new(&invalid_key))
            .expect_err("key containing '=' must fail");
        assert_eq!(
            error,
            DecodeError::InvalidKey,
            "input: environment key '='; expected: InvalidKey; actual: {error:?}"
        );

        let trailing = {
            let mut payload = 0_u32.to_le_bytes().to_vec();
            payload.push(0);
            super::base64_encode(&payload)
        };
        let error = EnvironmentSnapshot::decode(OsStr::new(&trailing))
            .expect_err("trailing bytes must fail");
        assert_eq!(
            error,
            DecodeError::TrailingBytes,
            "input: payload with extra byte; expected: TrailingBytes; actual: {error:?}"
        );
    }

    #[test]
    fn raw_entry_preserves_os_strings_without_utf8_assumption() {
        let snapshot =
            EnvironmentSnapshot::from_raw_entries(vec![(b"K".to_vec(), vec![0x80, 0xff])])
                .expect("raw entry should be accepted");
        let encoded = snapshot.encode().expect("snapshot should encode");
        let decoded = EnvironmentSnapshot::decode(OsStr::from_bytes(encoded.as_bytes()))
            .expect("snapshot should decode");
        let value = decoded
            .entries()
            .next()
            .map(|(_, value)| value.to_os_string())
            .expect("one entry should be present");
        assert_eq!(
            value,
            OsString::from_vec(vec![0x80, 0xff]),
            "input: non-UTF-8 value bytes; expected: raw bytes preserved; actual: {value:?}"
        );
    }
}
