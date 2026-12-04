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
mod tests {
    use super::*;

    #[test]
    fn intra_region_mac_key_fixed_vector() {
        let tunnel_key = std::array::from_fn(|i| i as u8);
        assert_eq!(
            intra_region_mac_key(&tunnel_key),
            [
                0xbe, 0x8c, 0x3c, 0xbf, 0x86, 0x30, 0x33, 0xdb, 0x51, 0x64, 0x9b, 0x1f, 0xc8, 0x91,
                0xa1, 0x36, 0x4b, 0x13, 0x57, 0x52, 0x27, 0x81, 0xd5, 0xf1, 0x67, 0xfb, 0x63, 0xf1,
                0x9f, 0x45, 0xac, 0xfb
            ]
        );
    }

    fn hex_decode(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(clean.len() % 2, 0);
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fips_180_4_sha256_vectors() {
        assert_eq!(
            sha256(b"").as_slice(),
            hex_decode("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
                .as_slice()
        );
        assert_eq!(
            sha256(b"abc").as_slice(),
            hex_decode("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .as_slice()
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let expected =
            hex_decode("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(sha256(msg).as_slice(), expected.as_slice());

        // Streaming Sha256 matches one-shot sha256.
        let mut h = Sha256::new();
        h.update(&msg[..17]);
        h.update(&msg[17..]);
        assert_eq!(h.finalize().as_slice(), expected.as_slice());
    }

    #[test]
    fn rfc_4231_hmac_sha256_vectors() {
        // Test Case 1
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            mac1.as_slice(),
            hex_decode("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
                .as_slice()
        );

        // Test Case 2
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac2.as_slice(),
            hex_decode("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
                .as_slice()
        );

        // Test Case 6 (key longer than block size: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac6.as_slice(),
            hex_decode("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
                .as_slice()
        );
    }

    #[test]
    fn rfc_8439_aead_vectors() {
        // RFC 8439 Section 2.8.2 AEAD vector
        let key: [u8; 32] =
            hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = hex_decode("070000004041424344454647").try_into().unwrap();
        let aad = hex_decode("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_ct = hex_decode(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b6116",
        );
        let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691");

        let (ct, tag) = aead_seal(&key, &nonce, &aad, plaintext);
        assert_eq!(ct, expected_ct);
        assert_eq!(tag.as_slice(), expected_tag.as_slice());

        let opened = aead_open(&key, &nonce, &aad, &ct, &tag).unwrap();
        assert_eq!(opened, plaintext);

        // Tamper detection leaves in-place buffer untouched.
        let mut bad_ct = ct.clone();
        bad_ct[0] ^= 0x01;
        let snapshot = bad_ct.clone();
        assert_eq!(
            aead_open_in_place(&key, &nonce, &aad, &mut bad_ct, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
        assert_eq!(bad_ct, snapshot);

        assert_eq!(
            aead_open(&key, &nonce, &aad, &bad_ct, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
    }

    #[test]
    fn ct_eq_checks_length_and_contents() {
        assert!(ct_eq(b"hello", b"hello"));
        assert!(!ct_eq(b"hello", b"hellO"));
        assert!(!ct_eq(b"hello", b"hell"));
        assert!(ct_eq(b"", b""));
    }
}
