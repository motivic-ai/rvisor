//! RFC 4648 Base64 encoding and decoding (standard padded and URL-safe unpadded).

use std::fmt;

const STD_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Error returned when decoding Base64 strings.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Base64Error {
    /// Input length is invalid for the selected Base64 variant.
    InvalidLength(usize),
    /// Input contained a character outside the selected Base64 alphabet.
    InvalidChar { ch: char, index: usize },
    /// Padding (`=`) appeared in an invalid position or was malformed.
    InvalidPadding,
    /// Trailing unused bits in the final quantum were non-zero (non-canonical encoding).
    NonCanonicalTrailingBits,
}

impl fmt::Display for Base64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength(len) => write!(f, "invalid base64 length ({len})"),
            Self::InvalidChar { ch, index } => {
                write!(f, "invalid base64 character {ch:?} at byte offset {index}")
            }
            Self::InvalidPadding => write!(f, "invalid base64 padding"),
            Self::NonCanonicalTrailingBits => {
                write!(f, "non-zero trailing bits in final base64 quantum")
            }
        }
    }
}

impl std::error::Error for Base64Error {}

/// Encode `bytes` using standard RFC 4648 Base64 (`+`, `/`, `=` padding).
pub fn encode_std(bytes: &[u8]) -> String {
    encode_impl(bytes, STD_ALPHABET, true)
}

/// Encode `bytes` using URL-safe RFC 4648 Base64 (`-`, `_`, no padding).
pub fn encode_url_nopad(bytes: &[u8]) -> String {
    encode_impl(bytes, URL_ALPHABET, false)
}

fn encode_impl(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for c in chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(alphabet[((n >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3f) as usize] as char);
        out.push(alphabet[((n >> 6) & 0x3f) as usize] as char);
        out.push(alphabet[(n & 0x3f) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(alphabet[((n >> 18) & 0x3f) as usize] as char);
            out.push(alphabet[((n >> 12) & 0x3f) as usize] as char);
            if pad {
                out.push('=');
                out.push('=');
            }
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(alphabet[((n >> 18) & 0x3f) as usize] as char);
            out.push(alphabet[((n >> 12) & 0x3f) as usize] as char);
            out.push(alphabet[((n >> 6) & 0x3f) as usize] as char);
            if pad {
                out.push('=');
            }
        }
        _ => {}
    }
    out
}

fn decode_val_std(b: u8, index: usize) -> Result<u8, Base64Error> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(Base64Error::InvalidChar {
            ch: b as char,
            index,
        }),
    }
}

fn decode_val_url(b: u8, index: usize) -> Result<u8, Base64Error> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'-' => Ok(62),
        b'_' => Ok(63),
        _ => Err(Base64Error::InvalidChar {
            ch: b as char,
            index,
        }),
    }
}

/// Decode standard RFC 4648 Base64 (`+`, `/`, `=` padding required when length is not a multiple of 4).
pub fn decode_std(input: &str) -> Result<Vec<u8>, Base64Error> {
    let raw = input.as_bytes();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if !raw.len().is_multiple_of(4) {
        return Err(Base64Error::InvalidLength(raw.len()));
    }

    let mut out = Vec::with_capacity((raw.len() / 4) * 3);
    let num_chunks = raw.len() / 4;
    for (ci, chunk) in raw.as_chunks::<4>().0.iter().enumerate() {
        let base = ci * 4;
        let is_last = ci + 1 == num_chunks;
        if chunk[0] == b'=' || chunk[1] == b'=' {
            return Err(Base64Error::InvalidPadding);
        }
        let a = decode_val_std(chunk[0], base)?;
        let b = decode_val_std(chunk[1], base + 1)?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last {
                    return Err(Base64Error::InvalidPadding);
                }
                if (b & 0x0f) != 0 {
                    return Err(Base64Error::NonCanonicalTrailingBits);
                }
                out.push((a << 2) | (b >> 4));
            }
            (b'=', _) => return Err(Base64Error::InvalidPadding),
            (c_byte, b'=') => {
                if !is_last {
                    return Err(Base64Error::InvalidPadding);
                }
                let c = decode_val_std(c_byte, base + 2)?;
                if (c & 0x03) != 0 {
                    return Err(Base64Error::NonCanonicalTrailingBits);
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (c_byte, d_byte) => {
                let c = decode_val_std(c_byte, base + 2)?;
                let d = decode_val_std(d_byte, base + 3)?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

/// Decode URL-safe RFC 4648 Base64 without padding (`-`, `_`; rejects `=`).
pub fn decode_url_nopad(input: &str) -> Result<Vec<u8>, Base64Error> {
    let raw = input.as_bytes();
    if raw.len() % 4 == 1 {
        return Err(Base64Error::InvalidLength(raw.len()));
    }
    let mut out = Vec::with_capacity((raw.len() * 3) / 4);
    let (chunks, rem) = raw.as_chunks::<4>();
    let mut offset = 0usize;
    for chunk in chunks {
        let a = decode_val_url(chunk[0], offset)?;
        let b = decode_val_url(chunk[1], offset + 1)?;
        let c = decode_val_url(chunk[2], offset + 2)?;
        let d = decode_val_url(chunk[3], offset + 3)?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        offset += 4;
    }
    match rem.len() {
        0 => {}
        2 => {
            let a = decode_val_url(rem[0], offset)?;
            let b = decode_val_url(rem[1], offset + 1)?;
            if (b & 0x0f) != 0 {
                return Err(Base64Error::NonCanonicalTrailingBits);
            }
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = decode_val_url(rem[0], offset)?;
            let b = decode_val_url(rem[1], offset + 1)?;
            let c = decode_val_url(rem[2], offset + 2)?;
            if (c & 0x03) != 0 {
                return Err(Base64Error::NonCanonicalTrailingBits);
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => unreachable!(),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_std_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0xfe], "+//+" as &str),
        ];
        for &(raw, enc) in cases {
            assert_eq!(encode_std(raw), enc);
            assert_eq!(decode_std(enc).unwrap(), raw);
        }
    }

    #[test]
    fn rfc4648_url_nopad_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (b"fooba", "Zm9vYmE"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xfb, 0xff, 0xfe], "-__-"),
        ];
        for &(raw, enc) in cases {
            assert_eq!(encode_url_nopad(raw), enc);
            assert_eq!(decode_url_nopad(enc).unwrap(), raw);
        }
    }

    #[test]
    fn rejects_malformed_and_non_canonical() {
        assert_eq!(decode_std("Zg"), Err(Base64Error::InvalidLength(2)));
        assert_eq!(decode_std("===="), Err(Base64Error::InvalidPadding));
        assert_eq!(decode_std("Zg==Zg=="), Err(Base64Error::InvalidPadding));
        assert_eq!(
            decode_std("Zh=="),
            Err(Base64Error::NonCanonicalTrailingBits)
        );
        assert_eq!(decode_url_nopad("A"), Err(Base64Error::InvalidLength(1)));
        assert!(matches!(
            decode_url_nopad("Zg=="),
            Err(Base64Error::InvalidChar { ch: '=', .. })
        ));
        assert_eq!(
            decode_url_nopad("Zh"),
            Err(Base64Error::NonCanonicalTrailingBits)
        );
    }
}
