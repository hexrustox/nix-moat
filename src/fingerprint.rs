//! Shared length-prefixed SHA-256 fingerprint encoding.

use std::io::{self, Write};

use digest_io::HashWriter;
use sha2::Sha256;

use crate::failure::{Detail, Failure, quote};
use crate::hex_encode;

/// Incrementally encodes a length-prefixed SHA-256 fingerprint.
#[derive(Debug)]
pub struct Fingerprint(HashWriter<Sha256, io::Sink>);

impl Fingerprint {
    /// Starts an empty fingerprint.
    #[must_use]
    pub fn new() -> Self {
        Self(HashWriter::new(io::sink()))
    }

    /// Writes raw bytes to the fingerprint.
    ///
    /// # Errors
    ///
    /// Returns an error when updating the fingerprint digest fails.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.write_all(bytes)
            .map_err(|error| Failure::cannot("update", "fingerprint").cause(error))
    }

    /// Writes a little-endian `u32` length prefix followed by the bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the entry is too large to length-prefix or when
    /// updating the fingerprint digest fails.
    pub fn write_length_prefixed(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        let length = u32::try_from(bytes.len()).map_err(|_| {
            Failure::invalid(format!("fingerprint entry length {}", quote(bytes.len())))
                .cause(Detail::new("exceeds the 32-bit length prefix"))
        })?;
        self.write_bytes(&length.to_le_bytes())?;
        self.write_bytes(bytes)
    }

    /// Finishes the fingerprint and returns its lowercase hexadecimal digest.
    #[must_use]
    pub fn finish(self) -> String {
        hex_encode(&self.0.finalize())
    }
}

impl Default for Fingerprint {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Fingerprint {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
