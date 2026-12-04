//! Canonical `RVSE` v1 AES-256-GCM binary envelope format for at-rest secret encryption.

use ring::aead::{Aad, Nonce};
use ring::rand::{SecureRandom, SystemRandom};

use super::keyring::KeyRing;
use super::zeroize_bytes;
use crate::error::DataError;

/// Magic header for `rvisor` sealed envelopes (`RVSE`).
pub const ENVELOPE_MAGIC: [u8; 4] = *b"RVSE";

/// Current canonical sealed envelope format version.
pub const ENVELOPE_VERSION: u16 = 1;

/// AES-256-GCM nonce length in bytes (96-bit).
pub const ENVELOPE_NONCE_LEN: usize = 12;

/// Fixed envelope header size: `magic(4) + version(2) + key_id(4) + nonce(12) = 22` bytes.
pub const ENVELOPE_HEADER_LEN: usize = 22;

/// AES-256-GCM authentication tag length in bytes (128-bit).
pub const ENVELOPE_TAG_LEN: usize = 16;

/// Total byte overhead added by [`seal`] over plaintext (`22 + 16 = 38` bytes).
pub const ENVELOPE_OVERHEAD: usize = ENVELOPE_HEADER_LEN + ENVELOPE_TAG_LEN;

/// Encrypt `plaintext` under `ring`'s active primary key with AES-256-GCM, a fresh 96-bit CSPRNG
/// nonce, and authenticated `aad`, returning a canonical `RVSE` v1 binary envelope.
pub fn seal(ring: &KeyRing, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, DataError> {
    let mut nonce = [0u8; ENVELOPE_NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| DataError::InternalError("CSPRNG failed generating envelope nonce".into()))?;

    let (key_id, aead_key) = ring.primary_aead();
    let total_len = ENVELOPE_HEADER_LEN
        .checked_add(plaintext.len())
        .and_then(|n| n.checked_add(ENVELOPE_TAG_LEN))
        .ok_or_else(|| DataError::InvalidArgument("sealed envelope length overflow".into()))?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    out.extend_from_slice(&key_id.to_le_bytes());
    out.extend_from_slice(&nonce);

    let ct_start = out.len();
    out.extend_from_slice(plaintext);

    let tag = aead_key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut out[ct_start..],
        )
        .map_err(|_| DataError::InternalError("AES-256-GCM seal failed".into()))?;
    out.extend_from_slice(tag.as_ref());
    Ok(out)
}

/// Validate the fixed header of an `RVSE` v1 envelope and return its non-zero `key_id`.
///
/// Fails closed on truncated input, invalid magic, unsupported version, or `key_id == 0`.
pub fn envelope_key_id(envelope: &[u8]) -> Result<u32, DataError> {
    if envelope.len() < ENVELOPE_OVERHEAD {
        return Err(DataError::InvalidFrame(format!(
            "sealed envelope truncated: {} bytes < minimum {}",
            envelope.len(),
            ENVELOPE_OVERHEAD
        )));
    }
    if envelope[0..4] != ENVELOPE_MAGIC {
        return Err(DataError::InvalidFrame(
            "sealed envelope has invalid magic header".into(),
        ));
    }
    let version = u16::from_le_bytes([envelope[4], envelope[5]]);
    if version != ENVELOPE_VERSION {
        return Err(DataError::InvalidFrame(format!(
            "unsupported sealed envelope version {version} (expected {ENVELOPE_VERSION})"
        )));
    }
    let key_id = u32::from_le_bytes([envelope[6], envelope[7], envelope[8], envelope[9]]);
    if key_id == 0 {
        return Err(DataError::InvalidFrame(
            "sealed envelope has invalid zero key_id".into(),
        ));
    }
    Ok(key_id)
}

/// Verify and decrypt an `RVSE` v1 envelope using `ring` and `aad`.
///
/// Fails closed on bad magic, unsupported version, unknown `key_id`, truncated input, or
/// AES-256-GCM authentication failure.
pub fn unseal(ring: &KeyRing, aad: &[u8], envelope: &[u8]) -> Result<Vec<u8>, DataError> {
    let key_id = envelope_key_id(envelope)?;
    let aead_key = ring
        .aead_for(key_id)
        .ok_or_else(|| DataError::InvalidArgument(format!("unknown encryption key_id {key_id}")))?;

    let nonce: [u8; ENVELOPE_NONCE_LEN] = envelope[10..ENVELOPE_HEADER_LEN]
        .try_into()
        .expect("12-byte nonce slice");

    let mut buf = envelope[ENVELOPE_HEADER_LEN..].to_vec();
    let res = aead_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut buf,
        )
        .map(|pt| pt.len());
    let plaintext_len = match res {
        Ok(len) => len,
        Err(_) => {
            zeroize_bytes(&mut buf);
            return Err(DataError::InvalidFrame(
                "sealed envelope authentication failed".into(),
            ));
        }
    };
    buf.truncate(plaintext_len);
    Ok(buf)
}

/// Re-encrypt `envelope` under `ring`'s current primary key if it was sealed with an older key.
///
/// Always authenticates `envelope` against `aad` first. If already sealed under
/// `ring.primary_key_id()`, returns `(envelope.to_vec(), false)`. Otherwise unseals and re-seals
/// under `ring.primary_key_id()` with a fresh nonce and returns `(new_envelope, true)`.
pub fn rewrap(ring: &KeyRing, aad: &[u8], envelope: &[u8]) -> Result<(Vec<u8>, bool), DataError> {
    let key_id = envelope_key_id(envelope)?;
    let mut plaintext = unseal(ring, aad, envelope)?;
    if key_id == ring.primary_key_id() {
        zeroize_bytes(&mut plaintext);
        return Ok((envelope.to_vec(), false));
    }
    let rewrapped = seal(ring, aad, &plaintext);
    zeroize_bytes(&mut plaintext);
    Ok((rewrapped?, true))
}
