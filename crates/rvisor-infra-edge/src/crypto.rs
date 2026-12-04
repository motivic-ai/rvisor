//! RFC 8439 ChaCha20-Poly1305 AEAD, FIPS 180-4 SHA-256, RFC 2104 HMAC-SHA256,
//! and RFC 5869 HKDF-SHA256 backed by `ring`.
//!
//! Used for L10 cross-region hairpin tunnel confidentiality/integrity, intra-region
//! `RVTN` authentication, bearer-token hashing/comparison, and T7c control-stream
//! session authentication. Zero `unsafe` code in this crate.

use core::fmt;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest;
use ring::hkdf;
use ring::hmac;

/// Cryptographic verification or input error.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CryptoError {
    /// Authentication tag did not match (tampered header, payload, nonce, or wrong key).
    AuthenticationFailed,
    /// Input buffer was shorter than required.
    BufferTooShort,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthenticationFailed => write!(f, "cryptographic authentication failed"),
            Self::BufferTooShort => write!(f, "cryptographic input buffer too short"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Constant-time equality comparison for fixed-size or equal-length byte slices.
#[inline]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= core::hint::black_box(x ^ y);
    }
    core::hint::black_box(diff) == 0
}

// ---------------------------------------------------------------------------
// SHA-256 (FIPS 180-4) & HMAC-SHA256 (RFC 2104 / RFC 4231)
// ---------------------------------------------------------------------------

/// One-shot SHA-256 digest backed by `ring::digest::SHA256`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes")
}

/// Compute HMAC-SHA256(key, data) per RFC 2104.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    hmac_sha256_parts(key, &[data])
}

/// Compute HMAC-SHA256(key, parts[0] || parts[1] || ...) per RFC 2104 without copying.
///
/// Backed by `ring::hmac` (SHA-NI / ARMv8 SHA2 when the CPU has them).
pub fn hmac_sha256_parts(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut ctx = hmac::Context::with_key(&key);
    for part in parts {
        ctx.update(part);
    }
    ctx.sign()
        .as_ref()
        .try_into()
        .expect("HMAC-SHA256 tag is 32 bytes")
}

/// Verify an HMAC-SHA256 tag in constant time.
pub fn verify_hmac_sha256(key: &[u8], data: &[u8], expected_tag: &[u8; 32]) -> bool {
    let computed = hmac_sha256(key, data);
    ct_eq(&computed, expected_tag)
}

/// Verify an HMAC-SHA256 tag over multiple message slices in constant time.
pub fn verify_hmac_sha256_parts(key: &[u8], parts: &[&[u8]], expected_tag: &[u8; 32]) -> bool {
    let computed = hmac_sha256_parts(key, parts);
    ct_eq(&computed, expected_tag)
}

// ---------------------------------------------------------------------------
// AEAD_CHACHA20_POLY1305 (RFC 8439 §2.8) & Relay Subkeys
// ---------------------------------------------------------------------------

/// The ChaCha20-Poly1305 key for one edge relay sender and direction.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct RelaySubkey(pub(crate) [u8; 32]);

/// Derive the sender key from the regional key for the source-to-destination direction.
pub fn derive_relay_subkey(
    regional_key: &[u8; 32],
    src_region_id: u16,
    dst_region_id: u16,
    key_id: u16,
    sender: &[u8; 16],
) -> RelaySubkey {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"rvisor edge relay v1");
    let prk = salt.extract(regional_key);
    let mut key = [0; 32];
    prk.expand(
        &[
            b"sender subkey",
            &src_region_id.to_le_bytes(),
            &dst_region_id.to_le_bytes(),
            &key_id.to_le_bytes(),
            sender,
        ],
        hkdf::HKDF_SHA256,
    )
    .expect("one HKDF-SHA256 block")
    .fill(&mut key)
    .expect("32-byte subkey");
    RelaySubkey(key)
}

#[inline]
fn chacha_key(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&aead::CHACHA20_POLY1305, key).expect("32-byte ChaCha20 key"))
}

/// Encrypt `buf` in-place with RFC 8439 `AEAD_CHACHA20_POLY1305` and return the 16-byte tag.
pub fn aead_seal_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    let k = chacha_key(key);
    let tag = k
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(*nonce), Aad::from(aad), buf)
        .expect("ChaCha20-Poly1305 seal");
    tag.as_ref().try_into().expect("Poly1305 tag is 16 bytes")
}

/// Verify the 16-byte tag and decrypt `buf` in-place with RFC 8439 `AEAD_CHACHA20_POLY1305`.
///
/// Authenticates before modifying `buf` so unauthenticated bytes are never exposed on error.
pub fn aead_open_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> Result<(), CryptoError> {
    let mut combined = Vec::with_capacity(buf.len() + tag.len());
    combined.extend_from_slice(buf);
    combined.extend_from_slice(tag);
    let plaintext_len = aead_open_in_place_appended(key, nonce, aad, &mut combined)?;
    buf.copy_from_slice(&combined[..plaintext_len]);
    Ok(())
}

/// Verify and decrypt `ciphertext || tag` in-place using `ring::aead::LessSafeKey::open_in_place`,
/// returning the plaintext length (`in_out_with_tag.len() - 16`) on success.
pub(crate) fn aead_open_in_place_appended(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    in_out_with_tag: &mut [u8],
) -> Result<usize, CryptoError> {
    if in_out_with_tag.len() < aead::CHACHA20_POLY1305.tag_len() {
        return Err(CryptoError::BufferTooShort);
    }
    let k = chacha_key(key);
    let plaintext = k
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            in_out_with_tag,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    Ok(plaintext.len())
}

/// Sliding anti-replay window (128 packets) for UDP AEAD tunnels (RFC 6479 style).
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ReplayWindow {
    highest_seq: u64,
    bitmap: u128,
    initialized: bool,
}

impl ReplayWindow {
    /// Create a fresh replay window.
    pub const fn new() -> Self {
        Self {
            highest_seq: 0,
            bitmap: 0,
            initialized: false,
        }
    }

    /// Check whether `seq` is acceptable without advancing state (used before AEAD open).
    pub const fn check(&self, seq: u64) -> bool {
        if !self.initialized {
            return true;
        }
        if seq > self.highest_seq {
            return true;
        }
        let delta = self.highest_seq - seq;
        if delta >= 128 {
            return false;
        }
        (self.bitmap & (1u128 << delta)) == 0
    }

    /// Record `seq` after AEAD verification succeeds. Returns `false` if replayed or too old.
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.bitmap = 1;
            return true;
        }
        if seq > self.highest_seq {
            let shift = seq - self.highest_seq;
            if shift >= 128 {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.highest_seq = seq;
            true
        } else {
            let delta = self.highest_seq - seq;
            if delta >= 128 {
                return false;
            }
            let mask = 1u128 << delta;
            if (self.bitmap & mask) != 0 {
                return false;
            }
            self.bitmap |= mask;
            true
        }
    }
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "crypto_test.rs"]
mod tests;
