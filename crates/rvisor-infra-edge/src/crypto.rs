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
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let filtered: String = s
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':')
            .collect();
        assert_eq!(filtered.len() % 2, 0);
        (0..filtered.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&filtered[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn relay_hkdf_rfc5869_case_1() {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &hex("000102030405060708090a0b0c"));
        let mut out = [0; 32];
        salt.extract(&[0x0b; 22])
            .expand(&[&hex("f0f1f2f3f4f5f6f7f8f9")], hkdf::HKDF_SHA256)
            .unwrap()
            .fill(&mut out)
            .unwrap();
        assert_eq!(
            out.as_slice(),
            hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf")
        );
    }

    #[test]
    fn relay_subkey_fixed_vector() {
        let sender = std::array::from_fn(|i| i as u8);
        let prk = hmac_sha256_parts(b"rvisor edge relay v1", &[&[0x42; 32]]);
        let block = hmac_sha256_parts(
            &prk,
            &[
                b"sender subkey",
                &[0x34, 0x12, 0x78, 0x56, 0xbc, 0x9a],
                &sender,
                &[1],
            ],
        );
        assert_eq!(
            block.as_slice(),
            hex("27cb8a46b990a11cf420edad905bdb0e406ee6fc388db274f7dcbd99d6967a70")
        );
        assert_eq!(
            derive_relay_subkey(&[0x42; 32], 0x1234, 0x5678, 0x9abc, &sender).0,
            block
        );
    }

    #[test]
    fn relay_subkey_binds_every_input() {
        let derive = derive_relay_subkey;
        let base = derive(&[1; 32], 2, 3, 4, &[5; 16]);
        for other in [
            derive(&[0; 32], 2, 3, 4, &[5; 16]),
            derive(&[1; 32], 3, 3, 4, &[5; 16]),
            derive(&[1; 32], 2, 2, 4, &[5; 16]),
            derive(&[1; 32], 2, 3, 5, &[5; 16]),
            derive(&[1; 32], 2, 3, 4, &[4; 16]),
        ] {
            assert!(other != base);
        }
    }

    #[test]
    fn sha256_fips_180_4_vectors() {
        assert_eq!(
            sha256(b"").as_slice(),
            hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").as_slice()
        );
        assert_eq!(
            sha256(b"abc").as_slice(),
            hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").as_slice()
        );
        assert_eq!(
            sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").as_slice(),
            hex("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1").as_slice()
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        // RFC 4231 Test Case 1
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            mac1.as_slice(),
            hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
        );

        // RFC 4231 Test Case 2
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac2.as_slice(),
            hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
        );

        // RFC 4231 Test Case 3
        let key3 = [0xaau8; 20];
        let data3 = [0xddu8; 50];
        let mac3 = hmac_sha256(&key3, &data3);
        assert_eq!(
            mac3.as_slice(),
            hex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
        );

        // RFC 4231 Test Case 6 (key longer than block size 64: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            mac6.as_slice(),
            hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
        );
    }

    #[test]
    fn aead_chacha20_poly1305_rfc8439_section_2_8_2_vector() {
        let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = hex("070000004041424344454647").try_into().unwrap();
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let mut buf = plaintext.to_vec();
        let tag = aead_seal_in_place(&key, &nonce, &aad, &mut buf);

        let expected_ct = hex("d31a8d34648e60db7b86afbc53ef7ec2\
             a4aded51296e08fea9e2b5a736ee62d6\
             3dbea45e8ca9671282fafb69da92728b\
             1a71de0a9e060b2905d6a5b67ecd3b36\
             92ddbd7f2d778b8c9803aee328091b58\
             fab324e4fad675945585808b4831d7bc\
             3ff4def08e4b7a9de576d26586cec64b\
             6116");
        let expected_tag = hex("1ae10b594f09e26a7e902ecbd0600691");
        assert_eq!(buf, expected_ct);
        assert_eq!(tag.as_slice(), expected_tag.as_slice());

        // Valid open recovers plaintext.
        aead_open_in_place(&key, &nonce, &aad, &mut buf, &tag).unwrap();
        assert_eq!(buf.as_slice(), plaintext.as_slice());

        // Tampering with ciphertext, AAD, or tag fails authentication and leaves buf untouched.
        let mut tampered = expected_ct.clone();
        tampered[5] ^= 0x01;
        let orig = tampered.clone();
        assert_eq!(
            aead_open_in_place(&key, &nonce, &aad, &mut tampered, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
        assert_eq!(tampered, orig);

        let mut bad_aad = aad.clone();
        bad_aad[0] ^= 0x80;
        let mut ct_copy = expected_ct.clone();
        assert_eq!(
            aead_open_in_place(&key, &nonce, &bad_aad, &mut ct_copy, &tag),
            Err(CryptoError::AuthenticationFailed)
        );
    }

    #[test]
    fn replay_window_handles_reordering_and_rejects_duplicates() {
        let mut w = ReplayWindow::new();
        assert!(w.accept(10));
        assert!(!w.accept(10)); // duplicate
        assert!(w.accept(5)); // out-of-order within window
        assert!(!w.accept(5)); // duplicate
        assert!(w.accept(200)); // jump forward
        assert!(!w.accept(72)); // 200 - 72 == 128 -> outside window
        assert!(w.accept(73)); // 200 - 73 == 127 -> inside window
        assert!(!w.accept(73));
    }

    #[test]
    fn ct_eq_checks_length_and_contents() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret!"));
        assert!(ct_eq(b"", b""));
    }
}
