//! Cryptographic primitives (`#![forbid(unsafe_code)]`) for inter-region tunnel
//! encryption, intra-region tunnel authentication, and HMAC-authenticated switch
//! policy state tokens.
//!
//! Standards (backed by workspace `ring`):
//! - FIPS 180-4 SHA-256 (`ring::digest::SHA256`)
//! - RFC 2104 HMAC-SHA256 (`ring::hmac::HMAC_SHA256`)
//! - RFC 8439 ChaCha20-Poly1305 AEAD (`ring::aead::CHACHA20_POLY1305`)

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::digest;

/// Size of a SHA-256 / HMAC-SHA256 digest in bytes.
pub const SHA256_LEN: usize = 32;

/// Size of a ChaCha20-Poly1305 key in bytes.
pub const AEAD_KEY_LEN: usize = 32;

/// Size of a ChaCha20-Poly1305 nonce in bytes.
pub const AEAD_NONCE_LEN: usize = 12;

/// Size of a ChaCha20-Poly1305 authentication tag in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// Error returned when authenticated decryption or MAC verification fails.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CryptoError {
    /// Authentication tag mismatch (tampered or wrong key/nonce/AAD).
    AuthenticationFailed,
    /// Ciphertext buffer was too short to contain an authentication tag.
    CiphertextTooShort,
}

impl core::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AuthenticationFailed => write!(f, "cryptographic authentication failed"),
            Self::CiphertextTooShort => write!(f, "ciphertext shorter than authentication tag"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Constant-time equality comparison for equal-length byte slices.
#[inline]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// FIPS 180-4 SHA-256 (`ring::digest::SHA256`)
// ============================================================================

/// Streaming FIPS 180-4 SHA-256 hasher backed by `ring::digest::SHA256`.
#[derive(Clone)]
pub struct Sha256 {
    ctx: digest::Context,
}

impl core::fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Sha256").finish_non_exhaustive()
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Create a fresh SHA-256 hasher.
    pub fn new() -> Self {
        Self {
            ctx: digest::Context::new(&digest::SHA256),
        }
    }

    /// Absorb `data` into the hasher state.
    pub fn update(&mut self, data: &[u8]) {
        self.ctx.update(data);
    }

    /// Finalize and return the 32-byte SHA-256 digest.
    pub fn finalize(self) -> [u8; SHA256_LEN] {
        self.ctx.finish().as_ref().try_into().unwrap()
    }
}

/// One-shot FIPS 180-4 SHA-256 hash.
pub fn sha256(data: &[u8]) -> [u8; SHA256_LEN] {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .try_into()
        .unwrap()
}

// ============================================================================
// RFC 2104 HMAC-SHA256 (`ring::hmac::HMAC_SHA256`)
// ============================================================================

/// Compute RFC 2104 HMAC-SHA256 over `data` using `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; SHA256_LEN] {
    hmac_sha256_parts(key, &[data])
}

/// Compute RFC 2104 HMAC-SHA256 over multiple concatenated message slices.
///
/// Backed by `ring::hmac` (SHA-NI / ARMv8 SHA2 when the CPU has them); see
/// `benches/tunnel_mac_bench.rs` and `BENCHMARKS.md` for why.
pub fn hmac_sha256_parts(key: &[u8], parts: &[&[u8]]) -> [u8; SHA256_LEN] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in parts {
        ctx.update(part);
    }
    ctx.sign().as_ref().try_into().unwrap()
}

/// Verify an HMAC-SHA256 tag in constant time.
pub fn verify_hmac_sha256(key: &[u8], data: &[u8], tag: &[u8; SHA256_LEN]) -> bool {
    let expected = hmac_sha256(key, data);
    ct_eq(&expected, tag)
}

/// Verify an HMAC-SHA256 tag over multiple message slices in constant time.
pub fn verify_hmac_sha256_parts(key: &[u8], parts: &[&[u8]], tag: &[u8; SHA256_LEN]) -> bool {
    let expected = hmac_sha256_parts(key, parts);
    ct_eq(&expected, tag)
}

/// Derive a domain-separated 32-byte subkey using HMAC-SHA256.
pub fn derive_subkey(master_key: &[u8; 32], domain_label: &[u8]) -> [u8; 32] {
    hmac_sha256(master_key, domain_label)
}

/// Domain label for the same-region tunnel MAC key.
pub const INTRA_REGION_MAC_LABEL: &[u8] = b"rvisor intra-region tunnel mac";

/// Derive the HMAC-SHA256 key for authenticating same-region tunnel frames.
pub fn intra_region_mac_key(tunnel_key: &[u8; 32]) -> [u8; 32] {
    derive_subkey(tunnel_key, INTRA_REGION_MAC_LABEL)
}

// ============================================================================
// RFC 8439 ChaCha20-Poly1305 AEAD (`ring::aead::CHACHA20_POLY1305`)
// ============================================================================

/// Seal `plaintext` in-place with RFC 8439 ChaCha20-Poly1305 and return the 16-byte tag.
pub fn aead_seal_in_place(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; AEAD_TAG_LEN] {
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, key).expect("CHACHA20_POLY1305 key length is 32 bytes");
    let key = LessSafeKey::new(unbound);
    let tag = key
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(*nonce), Aad::from(aad), buf)
        .expect("ChaCha20-Poly1305 seal failed");
    tag.as_ref().try_into().unwrap()
}

/// Encrypt `plaintext` with RFC 8439 ChaCha20-Poly1305, returning `(ciphertext, tag)`.
pub fn aead_seal(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; AEAD_TAG_LEN]) {
    let mut ct = plaintext.to_vec();
    let tag = aead_seal_in_place(key, nonce, aad, &mut ct);
    (ct, tag)
}

/// Verify tag and decrypt `buf` in-place with RFC 8439 ChaCha20-Poly1305.
///
/// On tag mismatch, `buf` is left untouched (un-decrypted) and
/// [`CryptoError::AuthenticationFailed`] is returned.
pub fn aead_open_in_place(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; AEAD_TAG_LEN],
) -> Result<(), CryptoError> {
    let mut in_out = Vec::with_capacity(buf.len() + AEAD_TAG_LEN);
    in_out.extend_from_slice(buf);
    in_out.extend_from_slice(tag);
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, key).expect("CHACHA20_POLY1305 key length is 32 bytes");
    let key = LessSafeKey::new(unbound);
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut in_out,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    buf.copy_from_slice(plaintext);
    Ok(())
}

/// Verify tag and decrypt `ciphertext` with RFC 8439 ChaCha20-Poly1305.
pub fn aead_open(
    key: &[u8; AEAD_KEY_LEN],
    nonce: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
    tag: &[u8; AEAD_TAG_LEN],
) -> Result<Vec<u8>, CryptoError> {
    let mut in_out = Vec::with_capacity(ciphertext.len() + AEAD_TAG_LEN);
    in_out.extend_from_slice(ciphertext);
    in_out.extend_from_slice(tag);
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, key).expect("CHACHA20_POLY1305 key length is 32 bytes");
    let key = LessSafeKey::new(unbound);
    let pt_len = key
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut in_out,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?
        .len();
    in_out.truncate(pt_len);
    Ok(in_out)
}

#[cfg(test)]
#[path = "crypto_test.rs"]
mod tests;
