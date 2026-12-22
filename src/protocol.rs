//! Wire protocol for `moat` requests.
//!
//! A request is little-endian: a 32-bit unsigned argument count, followed by that
//! many arguments, each encoded as a 32-bit unsigned byte length and raw bytes.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;

/// Maximum total request size, including the argument count and length prefixes.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Reads a framed request from `reader`.
///
/// Returns `Ok(None)` when the connection ends cleanly before any request bytes arrive.
///
/// # Errors
///
/// Returns [`RequestError::Malformed`] for invalid frames, [`RequestError::Truncated`]
/// when the stream ends mid-frame, [`RequestError::Oversized`] when the request exceeds
/// [`MAX_REQUEST_BYTES`], and [`RequestError::Io`] for other read failures.
pub fn read_request<R: Read>(reader: &mut R) -> Result<Option<Vec<Vec<u8>>>, RequestError> {
    let Some(count_bytes) = read_count(reader)? else {
        return Ok(None);
    };
    let count = u32::from_le_bytes(count_bytes);
    let count_usize = usize::try_from(count).map_err(|_| RequestError::Oversized)?;
    if count_usize == 0 {
        return Err(RequestError::Malformed("argument count is zero"));
    }

    let minimum = count_usize
        .checked_mul(4)
        .and_then(|lengths| lengths.checked_add(4))
        .ok_or(RequestError::Oversized)?;
    if minimum > MAX_REQUEST_BYTES {
        return Err(RequestError::Oversized);
    }

    let mut total = 4_usize;
    let mut args = Vec::new();
    for _ in 0..count_usize {
        let mut length_bytes = [0_u8; 4];
        read_exact_request(reader, &mut length_bytes)?;
        let length = usize::try_from(u32::from_le_bytes(length_bytes))
            .map_err(|_| RequestError::Oversized)?;
        total = total
            .checked_add(4)
            .and_then(|size| size.checked_add(length))
            .ok_or(RequestError::Oversized)?;
        if total > MAX_REQUEST_BYTES {
            return Err(RequestError::Oversized);
        }

        let mut argument = vec![0_u8; length];
        read_exact_request(reader, &mut argument)?;
        args.push(argument);
    }

    Ok(Some(args))
}

/// Writes a framed request to `writer`.
///
/// # Errors
///
/// Returns an error when the argument vector is empty, too large for the framing fields
/// or [`MAX_REQUEST_BYTES`], or when writing to `writer` fails.
pub fn write_request<W: Write>(writer: &mut W, args: &[OsString]) -> io::Result<()> {
    if args.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "argument vector must not be empty",
        ));
    }
    let count = u32::try_from(args.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many arguments"))?;

    let mut lengths = Vec::with_capacity(args.len());
    let mut total = 4_usize;
    for arg in args {
        let bytes = arg.as_bytes();
        let length = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argument is too long"))?;
        total = total
            .checked_add(4)
            .and_then(|size| size.checked_add(bytes.len()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("request exceeds {MAX_REQUEST_BYTES} byte limit"),
                )
            })?;
        if total > MAX_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("request exceeds {MAX_REQUEST_BYTES} byte limit"),
            ));
        }
        lengths.push(length);
    }

    writer.write_all(&count.to_le_bytes())?;
    for (arg, length) in args.iter().zip(lengths) {
        writer.write_all(&length.to_le_bytes())?;
        writer.write_all(arg.as_bytes())?;
    }
    writer.flush()
}

fn read_count<R: Read>(reader: &mut R) -> Result<Option<[u8; 4]>, RequestError> {
    let mut buffer = [0_u8; 4];
    let mut filled = 0_usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(RequestError::Truncated),
            Ok(bytes_read) => filled += bytes_read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(RequestError::Io(error)),
        }
    }
    Ok(Some(buffer))
}

fn read_exact_request<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), RequestError> {
    let mut filled = 0_usize;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => return Err(RequestError::Truncated),
            Ok(bytes_read) => filled += bytes_read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(RequestError::Io(error)),
        }
    }
    Ok(())
}

/// A request framing or I/O error.
#[derive(Debug)]
pub enum RequestError {
    /// An underlying I/O error.
    Io(io::Error),
    /// The request was structurally invalid.
    Malformed(&'static str),
    /// The stream ended before a complete request arrived.
    Truncated,
    /// The request exceeded [`MAX_REQUEST_BYTES`].
    Oversized,
}

impl fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Malformed(reason) => write!(formatter, "malformed request: {reason}"),
            Self::Truncated => formatter.write_str("truncated request"),
            Self::Oversized => {
                write!(
                    formatter,
                    "oversized request (limit {MAX_REQUEST_BYTES} bytes)"
                )
            }
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Malformed(_) | Self::Truncated | Self::Oversized => None,
        }
    }
}

impl From<io::Error> for RequestError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
