//! Strict RFC 4648 URL-safe base64 (no padding) codec.

use std::fmt;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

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
    let mut out = String::with_capacity(encoded_len(input.len()));
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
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
    let mut out = Vec::with_capacity(decoded_len);
    for chunk in bytes.chunks(4) {
        let mut vals = [0u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            vals[i] = decode_byte(b)?;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if chunk.len() == 2 {
            if vals[1] & 0x0f != 0 {
                return Err(Base64UrlError::NonCanonicalTrailingBits);
            }
        } else if chunk.len() == 3 {
            if vals[2] & 0x03 != 0 {
                return Err(Base64UrlError::NonCanonicalTrailingBits);
            }
            out.push((vals[1] << 4) | (vals[2] >> 2));
        } else {
            out.push((vals[1] << 4) | (vals[2] >> 2));
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Ok(out)
}

fn decode_byte(b: u8) -> Result<u8, Base64UrlError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'-' => Ok(62),
        b'_' => Ok(63),
        _ => Err(Base64UrlError::InvalidByte(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_lengths_and_url_safe_alphabet() {
        assert_eq!(encode(b""), "");
        assert_eq!(decode("").unwrap(), b"");
        // Bytes 0xfb, 0xff, 0xfe exercise `-` (62) and `_` (63) instead of `+`/`/`.
        let special = [0xfb, 0xff, 0xfe, 0xfb, 0xef];
        let enc = encode(&special);
        assert!(enc.contains('-'));
        assert!(enc.contains('_'));
        assert!(!enc.contains('+'));
        assert!(!enc.contains('/'));
        assert!(!enc.contains('='));
        assert_eq!(decode(&enc).unwrap(), special);

        for len in 0..=64 {
            let input: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37)).collect();
            let encoded = encode(&input);
            assert_eq!(encoded.len(), encoded_len(len));
            assert!(!encoded.contains('='));
            assert_eq!(decode(&encoded).unwrap(), input);
            assert_eq!(decode_bounded(&encoded, len).unwrap(), input);
        }

        let all_bytes: Vec<u8> = (0..=255u8).collect();
        let enc_all = encode(&all_bytes);
        assert_eq!(enc_all.len(), encoded_len(256));
        assert_eq!(decode(&enc_all).unwrap(), all_bytes);
    }

    #[test]
    fn strict_canonical_form_rejections() {
        // Length mod 4 == 1
        assert_eq!(decode("A"), Err(Base64UrlError::InvalidLength));
        assert_eq!(decode("AAAAA"), Err(Base64UrlError::InvalidLength));

        // Padding, standard alphabet `+`/`/`, whitespace
        let valid = encode(b"hello");
        assert_eq!(
            decode(&format!("{valid}=")),
            Err(Base64UrlError::InvalidByte(b'='))
        );
        assert_eq!(decode("AAAA+AAA"), Err(Base64UrlError::InvalidByte(b'+')));
        assert_eq!(decode("AAAA/AAA"), Err(Base64UrlError::InvalidByte(b'/')));
        assert_eq!(decode("AAAA AAA"), Err(Base64UrlError::InvalidByte(b' ')));

        // Non-zero trailing bits when rem == 2 (1 byte -> 2 chars, 4 unused low bits)
        let enc1 = encode(&[0x40]).into_bytes();
        let base_val = decode_byte(enc1[1]).unwrap();
        for bit in [0x01u8, 0x02, 0x04, 0x08] {
            let mut tampered = enc1.clone();
            tampered[1] = ALPHABET[(base_val | bit) as usize];
            assert_eq!(
                decode(std::str::from_utf8(&tampered).unwrap()),
                Err(Base64UrlError::NonCanonicalTrailingBits)
            );
        }

        // Non-zero trailing bits when rem == 3 (2 bytes -> 3 chars, 2 unused low bits)
        let enc2 = encode(&[0x40, 0x00]).into_bytes();
        let base_val = decode_byte(enc2[2]).unwrap();
        for bit in [0x01u8, 0x02] {
            let mut tampered = enc2.clone();
            tampered[2] = ALPHABET[(base_val | bit) as usize];
            assert_eq!(
                decode(std::str::from_utf8(&tampered).unwrap()),
                Err(Base64UrlError::NonCanonicalTrailingBits)
            );
        }
    }

    #[test]
    fn decode_bounded_enforces_limit_before_allocating() {
        let payload = [0xABu8; 16];
        let encoded = encode(&payload);
        assert_eq!(decode_bounded(&encoded, 16).unwrap(), payload);
        assert_eq!(decode_bounded(&encoded, 15), Err(Base64UrlError::TooLarge));
        assert_eq!(decode_bounded("A", 0), Err(Base64UrlError::InvalidLength));
    }
}
