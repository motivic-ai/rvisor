//! Strict RFC 4648 URL-safe base64 (no padding) codec.
//!
//! Delegates encoding and decoding to [`rvisor_common::base64`] while preserving
//! the crate's [`Base64UrlError`] and bounded-decoding API.

use std::fmt;

use rvisor_common::base64::{Base64Error, decode_url_nopad, encode_url_nopad};

/// Errors returned by strict RFC 4648 URL-safe base64 decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base64UrlError {
    /// Input length is congruent to 1 modulo 4.
    InvalidLength,
    /// Decoded payload would exceed the caller's byte limit.
    TooLarge,
    /// Input contains a byte outside the unpadded URL-safe alphabet.
    InvalidByte(u8),
    /// Unused trailing bits in the final 2- or 3-character quantum are non-zero.
    NonCanonicalTrailingBits,
}

impl fmt::Display for Base64UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength => f.write_str("invalid base64url length (mod 4 == 1)"),
            Self::TooLarge => f.write_str("base64url payload exceeds maximum allowed size"),
            Self::InvalidByte(b) => write!(f, "invalid base64url byte 0x{b:02x}"),
            Self::NonCanonicalTrailingBits => f.write_str("non-canonical base64url trailing bits"),
        }
    }
}

impl std::error::Error for Base64UrlError {}

/// Exact encoded length in ASCII bytes for `decoded_len` raw bytes without padding.
pub const fn encoded_len(decoded_len: usize) -> usize {
    (decoded_len / 3) * 4
        + match decoded_len % 3 {
            0 => 0,
            1 => 2,
            2 => 3,
            _ => unreachable!(),
        }
}

/// Encode bytes as unpadded RFC 4648 URL-safe base64.
pub fn encode(input: &[u8]) -> String {
    encode_url_nopad(input)
}

/// Strictly decode unpadded RFC 4648 URL-safe base64.
pub fn decode(input: &str) -> Result<Vec<u8>, Base64UrlError> {
    decode_bounded(input, usize::MAX)
}

/// Strictly decode unpadded RFC 4648 URL-safe base64, rejecting inputs whose decoded
/// length exceeds `max_decoded_bytes` before allocating the output buffer.
pub fn decode_bounded(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, Base64UrlError> {
    let bytes = input.as_bytes();
    let rem = bytes.len() % 4;
    if rem == 1 {
        return Err(Base64UrlError::InvalidLength);
    }
    let decoded_len = (bytes.len() / 4) * 3
        + match rem {
            0 => 0,
            2 => 1,
            3 => 2,
            _ => unreachable!(),
        };
    if decoded_len > max_decoded_bytes {
        return Err(Base64UrlError::TooLarge);
    }
    decode_url_nopad(input).map_err(|err| match err {
        Base64Error::InvalidLength(_) => Base64UrlError::InvalidLength,
        Base64Error::InvalidChar { ch, .. } => Base64UrlError::InvalidByte(ch as u8),
        Base64Error::InvalidPadding => Base64UrlError::InvalidByte(b'='),
        Base64Error::NonCanonicalTrailingBits => Base64UrlError::NonCanonicalTrailingBits,
    })
}

#[cfg(test)]
#[path = "base64url_test.rs"]
mod tests;
