//! Hexadecimal encoding and decoding utilities.

use std::fmt;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Error returned when decoding hexadecimal strings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HexError {
    /// Input had an odd number of ASCII characters.
    OddLength(usize),
    /// Input length did not match the expected fixed byte count.
    InvalidLength { expected: usize, actual: usize },
    /// Input contained a non-hexadecimal character at `index`.
    InvalidChar { ch: char, index: usize },
}

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OddLength(len) => write!(f, "hex string has odd length ({len})"),
            Self::InvalidLength { expected, actual } => {
                write!(f, "hex decoded length {actual} != expected {expected}")
            }
            Self::InvalidChar { ch, index } => {
                write!(f, "invalid hex character {ch:?} at byte offset {index}")
            }
        }
    }
}

impl std::error::Error for HexError {}

/// Encode `bytes` as a lowercase hexadecimal string.
pub fn encode_lower(bytes: &[u8]) -> String {
    encode_with_table(bytes, HEX_LOWER)
}

/// Encode `bytes` as an uppercase hexadecimal string.
pub fn encode_upper(bytes: &[u8]) -> String {
    encode_with_table(bytes, HEX_UPPER)
}

fn encode_with_table(bytes: &[u8], table: &[u8; 16]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(table[(b >> 4) as usize] as char);
        out.push(table[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_nibble(b: u8, index: usize) -> Result<u8, HexError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(HexError::InvalidChar {
            ch: b as char,
            index,
        }),
    }
}

/// Decode a hexadecimal string (lowercase or uppercase) into bytes.
pub fn decode(input: &str) -> Result<Vec<u8>, HexError> {
    let raw = input.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return Err(HexError::OddLength(raw.len()));
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    for (i, chunk) in raw.as_chunks::<2>().0.iter().enumerate() {
        let hi = decode_nibble(chunk[0], i * 2)?;
        let lo = decode_nibble(chunk[1], i * 2 + 1)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// Decode a hexadecimal string into a fixed-size byte array `[u8; N]`.
pub fn decode_array<const N: usize>(input: &str) -> Result<[u8; N], HexError> {
    let raw = input.as_bytes();
    if !raw.len().is_multiple_of(2) {
        return Err(HexError::OddLength(raw.len()));
    }
    let actual = raw.len() / 2;
    if actual != N {
        return Err(HexError::InvalidLength {
            expected: N,
            actual,
        });
    }
    let mut out = [0u8; N];
    for (i, chunk) in raw.as_chunks::<2>().0.iter().enumerate() {
        let hi = decode_nibble(chunk[0], i * 2)?;
        let lo = decode_nibble(chunk[1], i * 2 + 1)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_lower_and_upper() {
        let data = [0x00, 0x0f, 0x10, 0xab, 0xcd, 0xef, 0xff];
        let lo = encode_lower(&data);
        let hi = encode_upper(&data);
        assert_eq!(lo, "000f10abcdefff");
        assert_eq!(hi, "000F10ABCDEFFF");
        assert_eq!(decode(&lo).unwrap(), data);
        assert_eq!(decode(&hi).unwrap(), data);
        assert_eq!(decode_array::<7>(&lo).unwrap(), data);
        assert_eq!(decode_array::<7>("000f10AbCdEfFf").unwrap(), data);
    }

    #[test]
    fn empty_roundtrip() {
        assert_eq!(encode_lower(&[]), "");
        assert_eq!(encode_upper(&[]), "");
        assert_eq!(decode("").unwrap(), Vec::<u8>::new());
        assert_eq!(decode_array::<0>("").unwrap(), [0u8; 0]);
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert_eq!(decode("abc"), Err(HexError::OddLength(3)));
        assert_eq!(decode_array::<2>("abc"), Err(HexError::OddLength(3)));
        assert_eq!(
            decode_array::<4>("abcd"),
            Err(HexError::InvalidLength {
                expected: 4,
                actual: 2
            })
        );
        assert_eq!(
            decode("0g"),
            Err(HexError::InvalidChar { ch: 'g', index: 1 })
        );
    }
}
