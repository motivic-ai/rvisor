//! Deterministic class-prefixed hex key formatting and parsing for [`BlobId`].

use rvisor_protocol::{BlobClass, BlobId, BlobTag, Digest, HashAlgorithm};

use crate::error::BlobError;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Encode an arbitrary byte slice as lowercase hexadecimal ASCII.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0F) as usize] as char);
    }
    out
}

/// Decode a strict 64-character lowercase hexadecimal string into a 32-byte [`Digest`].
pub fn hex_decode_32(hex: &str) -> Result<Digest, BlobError> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(BlobError::InvalidHex(format!(
            "expected 64 lowercase hex characters, got {} bytes",
            bytes.len()
        )));
    }

    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (i, &[hi_b, lo_b]) in pairs.iter().enumerate() {
        let hi = decode_lower_nibble(hi_b)?;
        let lo = decode_lower_nibble(lo_b)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

#[inline]
fn decode_lower_nibble(b: u8) -> Result<u8, BlobError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(BlobError::InvalidHex(format!(
            "unexpected byte {b:#04x} (expected lowercase hex '0'-'9' or 'a'-'f')"
        ))),
    }
}

/// Format a [`BlobId`] into its deterministic class-prefixed object key:
/// `"d/<64-lowercase-hex>"` for [`BlobClass::Data`] or `"i/<64-lowercase-hex>"`
/// for [`BlobClass::Index`].
///
/// Validates [`BlobTag::algorithm`] before formatting.
pub fn format_key(id: &BlobId) -> Result<String, BlobError> {
    let _alg = id.tag.algorithm()?;
    let prefix = id.tag.class().key_prefix();
    let mut out = String::with_capacity(prefix.len() + 1 + 64);
    out.push_str(prefix);
    out.push('/');
    for &b in &id.digest {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0F) as usize] as char);
    }
    Ok(out)
}

/// Parse a class-prefixed object key (`"d/<64-hex>"` or `"i/<64-hex>"`) into a [`BlobId`]
/// tagged with [`HashAlgorithm::Sha256Leaf`].
pub fn parse_key(key: &str) -> Result<BlobId, BlobError> {
    let (class, hex) = if let Some(rest) = key.strip_prefix("d/") {
        (BlobClass::Data, rest)
    } else if let Some(rest) = key.strip_prefix("i/") {
        (BlobClass::Index, rest)
    } else {
        return Err(BlobError::InvalidKey(format!(
            "expected 'd/' or 'i/' class prefix, got {key:?}"
        )));
    };

    let digest = hex_decode_32(hex)?;
    Ok(BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, class),
        digest,
    ))
}

/// Format a [`BlobId`] as its canonical 66-character lowercase hexadecimal wire string
/// (`<2-hex tag><64-hex digest>`), matching [`BlobId::to_bytes`].
pub fn format_blob_id_hex(id: &BlobId) -> String {
    hex_encode(&id.to_bytes())
}

/// Parse a canonical 66-character hexadecimal string (`<2-hex tag><64-hex digest>`,
/// case-insensitive) into a [`BlobId`].
///
/// Validates [`BlobTag::algorithm`] so unsupported hash algorithms are rejected at parse time.
pub fn parse_blob_id_hex(hex: &str) -> Result<BlobId, BlobError> {
    let bytes = hex.as_bytes();
    if bytes.len() != BlobId::WIRE_LEN * 2 {
        return Err(BlobError::InvalidHex(format!(
            "expected {} hex characters for BlobId, got {} bytes",
            BlobId::WIRE_LEN * 2,
            bytes.len()
        )));
    }

    let mut raw = [0u8; BlobId::WIRE_LEN];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (i, &[hi_b, lo_b]) in pairs.iter().enumerate() {
        let hi = decode_ascii_hex_nibble(hi_b)?;
        let lo = decode_ascii_hex_nibble(lo_b)?;
        raw[i] = (hi << 4) | lo;
    }

    let id = BlobId::from_bytes(raw);
    let _alg = id.tag.algorithm()?;
    Ok(id)
}

#[inline]
fn decode_ascii_hex_nibble(b: u8) -> Result<u8, BlobError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(BlobError::InvalidHex(format!(
            "unexpected byte {b:#04x} (expected ASCII hex)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_id_hex_roundtrip_and_validation() {
        let mut digest = [0u8; 32];
        for (i, b) in digest.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(1);
        }
        let id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            digest,
        );
        let hex = format_blob_id_hex(&id);
        assert_eq!(hex.len(), 66);
        assert_eq!(parse_blob_id_hex(&hex).unwrap(), id);
        assert_eq!(parse_blob_id_hex(&hex.to_uppercase()).unwrap(), id);

        // Reject wrong length, non-hex, leading signs, and unknown algorithm tags.
        assert!(parse_blob_id_hex("").is_err());
        assert!(parse_blob_id_hex(&hex[..64]).is_err());
        assert!(parse_blob_id_hex(&format!("+{}", &hex[1..])).is_err());
        let bad_alg = format!("00{}", &hex[2..]);
        assert!(parse_blob_id_hex(&bad_alg).is_err());
    }
}
