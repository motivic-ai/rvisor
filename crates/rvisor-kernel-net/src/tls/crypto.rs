//! Minimal `ring`-backed cryptographic primitives for TLS 1.3 (RFC 8446).
//!
//! All AEAD, HKDF, HMAC, SHA-256/384, X25519 ECDHE, and CSPRNG operations are
//! routed through `ring = "0.17"` behind a thin internal wrapper so the crate
//! stays strictly `#![forbid(unsafe_code)]` while achieving hardware-accelerated
//! AES-NI / ARMv8 Crypto Extensions performance.

use core::fmt;
use core::hint::black_box;
use core::sync::atomic::{Ordering, compiler_fence};

use ring::aead::{self, AES_128_GCM, AES_256_GCM, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::digest;
use ring::hkdf::{self, HKDF_SHA256, HKDF_SHA384};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

/// Best-effort secret wipe compatible with `#![forbid(unsafe_code)]`.
///
/// Overwrites every byte with zero, passes the buffer through `black_box`, and
/// emits a compiler fence so dead-store elimination cannot trivially elide the
/// wipe before deallocation or stack return.
#[inline(never)]
pub(crate) fn wipe_bytes(buf: &mut [u8]) {
    buf.fill(0);
    let _ = black_box(buf);
    compiler_fence(Ordering::SeqCst);
}

/// TLS 1.3 cipher suites supported by rvisor Package T9 (RFC 8446 §B.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Tls13CipherSuite {
    /// `TLS_AES_128_GCM_SHA256` (`0x1301`)
    Aes128GcmSha256 = 0x1301,
    /// `TLS_AES_256_GCM_SHA384` (`0x1302`)
    Aes256GcmSha384 = 0x1302,
    /// `TLS_CHACHA20_POLY1305_SHA256` (`0x1303`)
    ChaCha20Poly1305Sha256 = 0x1303,
}

impl Tls13CipherSuite {
    /// RFC 8446 wire identifier (`0x1301`, `0x1302`, `0x1303`).
    pub const fn wire_id(self) -> u16 {
        self as u16
    }

    /// Parses a wire cipher-suite ID into a supported TLS 1.3 suite.
    pub const fn from_wire_id(id: u16) -> Option<Self> {
        match id {
            0x1301 => Some(Self::Aes128GcmSha256),
            0x1302 => Some(Self::Aes256GcmSha384),
            0x1303 => Some(Self::ChaCha20Poly1305Sha256),
            _ => None,
        }
    }

    /// AEAD key length in bytes (`16` for AES-128-GCM, `32` for AES-256-GCM / ChaCha20-Poly1305).
    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 => 16,
            Self::Aes256GcmSha384 | Self::ChaCha20Poly1305Sha256 => 32,
        }
    }

    /// Transcript hash and traffic secret length in bytes (`32` for SHA-256, `48` for SHA-384).
    pub const fn hash_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => 32,
            Self::Aes256GcmSha384 => 48,
        }
    }

    /// AEAD nonce / IV length in bytes (`12` for all TLS 1.3 suites).
    pub const fn iv_len(self) -> usize {
        12
    }

    /// AEAD authentication tag length in bytes (`16` for all TLS 1.3 suites).
    pub const fn tag_len(self) -> usize {
        16
    }

    /// Per-key record limit before proactive `KeyUpdate` (RFC 8446 §5.5 / NIST SP 800-38D).
    pub const fn confidentiality_limit(self) -> u64 {
        match self {
            Self::Aes128GcmSha256 | Self::Aes256GcmSha384 => 1 << 23,
            Self::ChaCha20Poly1305Sha256 => u64::MAX,
        }
    }

    /// Canonical IANA cipher suite name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Aes128GcmSha256 => "TLS_AES_128_GCM_SHA256",
            Self::Aes256GcmSha384 => "TLS_AES_256_GCM_SHA384",
            Self::ChaCha20Poly1305Sha256 => "TLS_CHACHA20_POLY1305_SHA256",
        }
    }

    fn aead_algorithm(self) -> &'static aead::Algorithm {
        match self {
            Self::Aes128GcmSha256 => &AES_128_GCM,
            Self::Aes256GcmSha384 => &AES_256_GCM,
            Self::ChaCha20Poly1305Sha256 => &CHACHA20_POLY1305,
        }
    }

    fn hkdf_algorithm(self) -> hkdf::Algorithm {
        match self {
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => HKDF_SHA256,
            Self::Aes256GcmSha384 => HKDF_SHA384,
        }
    }

    fn hmac_algorithm(self) -> hmac::Algorithm {
        match self {
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => hmac::HMAC_SHA256,
            Self::Aes256GcmSha384 => hmac::HMAC_SHA384,
        }
    }

    fn digest_algorithm(self) -> &'static digest::Algorithm {
        match self {
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => &digest::SHA256,
            Self::Aes256GcmSha384 => &digest::SHA384,
        }
    }
}

/// Cryptographic primitive error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// AEAD key slice length did not match the cipher suite.
    InvalidKeyLength,
    /// AEAD seal operation failed.
    EncryptFailed,
    /// AEAD open / authentication failed.
    DecryptFailed,
    /// Host CSPRNG failed.
    RandomFailed,
    /// X25519 ephemeral key exchange failed or produced a non-contributory shared secret.
    KeyExchangeFailed,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeyLength => write!(f, "invalid AEAD key length"),
            Self::EncryptFailed => write!(f, "AEAD encryption failed"),
            Self::DecryptFailed => write!(f, "AEAD decryption/authentication failed"),
            Self::RandomFailed => write!(f, "system CSPRNG failure"),
            Self::KeyExchangeFailed => write!(f, "X25519 key agreement failed"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// Pre-expanded AEAD cipher instance kept exclusively in the non-snapshotted side table.
pub(crate) struct AeadCipher {
    key: Box<LessSafeKey>,
}

impl fmt::Debug for AeadCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AeadCipher([REDACTED])")
    }
}

impl AeadCipher {
    pub(crate) fn new(suite: Tls13CipherSuite, key: &[u8]) -> Result<Self, CryptoError> {
        if key.len() != suite.key_len() {
            return Err(CryptoError::InvalidKeyLength);
        }
        let unbound = aead::UnboundKey::new(suite.aead_algorithm(), key)
            .map_err(|_| CryptoError::InvalidKeyLength)?;
        Ok(Self {
            key: Box::new(LessSafeKey::new(unbound)),
        })
    }

    /// Encrypts `in_out` in place and returns the 16-byte authentication tag.
    pub(crate) fn seal_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        in_out: &mut [u8],
    ) -> Result<[u8; 16], CryptoError> {
        let n = Nonce::assume_unique_for_key(*nonce);
        let tag = self
            .key
            .seal_in_place_separate_tag(n, Aad::from(aad), in_out)
            .map_err(|_| CryptoError::EncryptFailed)?;
        let mut out = [0u8; 16];
        out.copy_from_slice(tag.as_ref());
        Ok(out)
    }

    /// Authenticates and decrypts a contiguous `ciphertext || tag` buffer in place,
    /// returning the plaintext length (`ct_and_tag.len() - 16`).
    pub(crate) fn open_in_place_combined(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        ct_and_tag: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if ct_and_tag.len() < 16 {
            return Err(CryptoError::DecryptFailed);
        }
        let pt_len = ct_and_tag.len() - 16;
        let n = Nonce::assume_unique_for_key(*nonce);
        self.key
            .open_in_place(n, Aad::from(aad), ct_and_tag)
            .map_err(|_| CryptoError::DecryptFailed)?;
        Ok(pt_len)
    }
}

/// Fixed-capacity secret buffer (32 bytes for SHA-256 suites, 48 bytes for SHA-384 suites).
///
/// Explicitly wiped on drop without `unsafe`.
#[derive(Clone)]
pub struct SecretBuf {
    pub(crate) bytes: [u8; 48],
    pub(crate) len: u8,
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        wipe_bytes(&mut self.bytes);
        self.len = 0;
    }
}

impl fmt::Debug for SecretBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretBuf([REDACTED; {}])", self.len)
    }
}

impl SecretBuf {
    /// Returns an empty zeroed secret buffer.
    pub const fn empty() -> Self {
        Self {
            bytes: [0u8; 48],
            len: 0,
        }
    }

    /// Copies up to 48 bytes into a wiped-on-drop secret buffer.
    ///
    /// # Panics
    /// Panics if `slice.len() > 48`.
    pub fn from_slice(slice: &[u8]) -> Self {
        assert!(slice.len() <= 48, "SecretBuf holds at most 48 bytes");
        let mut bytes = [0u8; 48];
        bytes[..slice.len()].copy_from_slice(slice);
        Self {
            bytes,
            len: slice.len() as u8,
        }
    }

    /// Returns the active secret slice (`32` or `48` bytes).
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    /// Returns `true` if no secret bytes are stored.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Fills `out` with cryptographically secure random bytes from `ring::rand::SystemRandom`.
pub(crate) fn random_bytes(out: &mut [u8]) -> Result<(), CryptoError> {
    let rng = SystemRandom::new();
    rng.fill(out).map_err(|_| CryptoError::RandomFailed)
}

/// Generates an ephemeral X25519 keypair and computes the ECDHE shared secret with `peer_pub`.
pub(crate) fn x25519_ephemeral_ecdhe(
    peer_pub: &[u8; 32],
) -> Result<([u8; 32], SecretBuf), CryptoError> {
    let rng = SystemRandom::new();
    let priv_key =
        EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| CryptoError::KeyExchangeFailed)?;
    let pub_key = priv_key
        .compute_public_key()
        .map_err(|_| CryptoError::KeyExchangeFailed)?;
    let mut pub_arr = [0u8; 32];
    pub_arr.copy_from_slice(pub_key.as_ref());

    let peer = UnparsedPublicKey::new(&X25519, peer_pub);
    let shared = agreement::agree_ephemeral(priv_key, &peer, |key_material| {
        SecretBuf::from_slice(key_material)
    })
    .map_err(|_| CryptoError::KeyExchangeFailed)?;

    if shared.as_slice().len() != 32 || shared.as_slice().iter().all(|&b| b == 0) {
        return Err(CryptoError::KeyExchangeFailed);
    }
    Ok((pub_arr, shared))
}

/// Helper `KeyType` allowing arbitrary output lengths for `HKDF-Expand-Label`.
struct SliceLen(usize);

impl hkdf::KeyType for SliceLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// RFC 8446 §7.1 / RFC 5869 §2.2 `HKDF-Extract(salt, ikm) = HMAC-Hash(salt, ikm)`.
pub(crate) fn hkdf_extract(suite: Tls13CipherSuite, salt: Option<&[u8]>, ikm: &[u8]) -> SecretBuf {
    let zeros = [0u8; 48];
    let salt_bytes = salt.unwrap_or(&zeros[..suite.hash_len()]);
    let key = hmac::Key::new(suite.hmac_algorithm(), salt_bytes);
    let tag = hmac::sign(&key, ikm);
    SecretBuf::from_slice(tag.as_ref())
}

/// RFC 8446 §7.1 `HKDF-Expand-Label(Secret, Label, Context, Length)`.
pub(crate) fn hkdf_expand_label(
    suite: Tls13CipherSuite,
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    out: &mut [u8],
) {
    let full_label_len = 6 + label.len();
    assert!(full_label_len <= 255);
    assert!(context.len() <= 255);
    assert!(out.len() <= u16::MAX as usize);

    // HkdfLabel = uint16 length || opaque label<7..255> = "tls13 " + label || opaque context<0..255>
    let mut info = [0u8; 2 + 1 + 6 + 64 + 1 + 64];
    let mut pos = 0;
    info[pos..pos + 2].copy_from_slice(&(out.len() as u16).to_be_bytes());
    pos += 2;
    info[pos] = full_label_len as u8;
    pos += 1;
    info[pos..pos + 6].copy_from_slice(b"tls13 ");
    pos += 6;
    info[pos..pos + label.len()].copy_from_slice(label);
    pos += label.len();
    info[pos] = context.len() as u8;
    pos += 1;
    info[pos..pos + context.len()].copy_from_slice(context);
    pos += context.len();

    let info_slice = &[&info[..pos]];
    let prk = hkdf::Prk::new_less_safe(suite.hkdf_algorithm(), secret);
    let okm = prk
        .expand(info_slice, SliceLen(out.len()))
        .expect("valid HKDF-Expand-Label output length");
    okm.fill(out).expect("valid HKDF output buffer");
}

/// RFC 8446 §7.1 `Derive-Secret(Secret, Label, Messages)`.
pub(crate) fn derive_secret(
    suite: Tls13CipherSuite,
    secret: &[u8],
    label: &[u8],
    transcript_hash: &[u8],
) -> SecretBuf {
    let mut out = [0u8; 48];
    let hlen = suite.hash_len();
    hkdf_expand_label(suite, secret, label, transcript_hash, &mut out[..hlen]);
    let buf = SecretBuf::from_slice(&out[..hlen]);
    wipe_bytes(&mut out);
    buf
}

/// Derives `(aead_key, key_len, iv)` from a TLS 1.3 traffic secret (RFC 8446 §7.3).
pub(crate) fn derive_traffic_key_and_iv(
    suite: Tls13CipherSuite,
    traffic_secret: &[u8],
) -> ([u8; 32], u8, [u8; 12]) {
    let mut key = [0u8; 32];
    let klen = suite.key_len();
    hkdf_expand_label(suite, traffic_secret, b"key", &[], &mut key[..klen]);

    let mut iv = [0u8; 12];
    hkdf_expand_label(suite, traffic_secret, b"iv", &[], &mut iv);
    (key, klen as u8, iv)
}

/// RFC 8446 §7.2 `application_traffic_secret_{N+1} = HKDF-Expand-Label(secret_N, "traffic upd", "", Hash.length)`.
pub(crate) fn ratchet_traffic_secret(
    suite: Tls13CipherSuite,
    current_secret: &SecretBuf,
) -> SecretBuf {
    let mut next = [0u8; 48];
    let hlen = suite.hash_len();
    hkdf_expand_label(
        suite,
        current_secret.as_slice(),
        b"traffic upd",
        &[],
        &mut next[..hlen],
    );
    let buf = SecretBuf::from_slice(&next[..hlen]);
    wipe_bytes(&mut next);
    buf
}

/// Computes `Hash(data)` for the cipher suite's hash algorithm.
pub(crate) fn hash_bytes(suite: Tls13CipherSuite, data: &[u8]) -> SecretBuf {
    let d = digest::digest(suite.digest_algorithm(), data);
    SecretBuf::from_slice(d.as_ref())
}

/// Computes RFC 8446 §4.4.4 `Finished` verify_data: `HMAC(finished_key, transcript_hash)`.
pub(crate) fn compute_finished_verify_data(
    suite: Tls13CipherSuite,
    base_key: &[u8],
    transcript_hash: &[u8],
) -> SecretBuf {
    let hlen = suite.hash_len();
    let mut finished_key = [0u8; 48];
    hkdf_expand_label(suite, base_key, b"finished", &[], &mut finished_key[..hlen]);
    let hmac_key = hmac::Key::new(suite.hmac_algorithm(), &finished_key[..hlen]);
    let tag = hmac::sign(&hmac_key, transcript_hash);
    wipe_bytes(&mut finished_key);
    SecretBuf::from_slice(tag.as_ref())
}

/// Verifies RFC 8446 §4.4.4 `Finished` verify_data in constant time.
pub(crate) fn verify_finished_verify_data(
    suite: Tls13CipherSuite,
    base_key: &[u8],
    transcript_hash: &[u8],
    received_mac: &[u8],
) -> bool {
    let hlen = suite.hash_len();
    let mut finished_key = [0u8; 48];
    hkdf_expand_label(suite, base_key, b"finished", &[], &mut finished_key[..hlen]);
    let hmac_key = hmac::Key::new(suite.hmac_algorithm(), &finished_key[..hlen]);
    let ok = hmac::verify(&hmac_key, transcript_hash, received_mac).is_ok();
    wipe_bytes(&mut finished_key);
    ok
}

/// Incremental transcript hash supporting both SHA-256 and SHA-384 via `ring::digest::Context`.
#[derive(Clone)]
pub(crate) struct TranscriptHash {
    ctx: digest::Context,
}

impl TranscriptHash {
    pub(crate) fn new(suite: Tls13CipherSuite) -> Self {
        Self {
            ctx: digest::Context::new(suite.digest_algorithm()),
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.ctx.update(data);
    }

    pub(crate) fn current_hash(&self) -> SecretBuf {
        let d = self.ctx.clone().finish();
        SecretBuf::from_slice(d.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(clean.len().is_multiple_of(2));
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc8448_sha256_key_schedule_vectors() {
        // RFC 8448 §3 Simple 1-RTT Handshake test vectors (TLS_AES_128_GCM_SHA256).
        let suite = Tls13CipherSuite::Aes128GcmSha256;
        let zeros = [0u8; 32];
        let early = hkdf_extract(suite, None, &zeros);
        assert_eq!(
            early.as_slice(),
            hex_to_bytes("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a")
        );

        let empty_hash = hash_bytes(suite, &[]);
        let derived = derive_secret(suite, early.as_slice(), b"derived", empty_hash.as_slice());
        assert_eq!(
            derived.as_slice(),
            hex_to_bytes("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba")
        );

        let shared_secret =
            hex_to_bytes("8bd4054fb55b9d63fdfbacf9f04b9f0d35e6d63f537563efd46272900f89492d");
        let hs_secret = hkdf_extract(suite, Some(derived.as_slice()), &shared_secret);
        assert_eq!(
            hs_secret.as_slice(),
            hex_to_bytes("1dc826e93606aa6fdc0aadc12f741b01046aa6b99f691ed221a9f0ca043fbeac")
        );

        // RFC 8448 §3 client_handshake_traffic_secret -> key & iv derivation.
        let ch_sh_hash =
            hex_to_bytes("860c06edc07858ee8e78f0e7428c58edd6b43f2ca3e6e95f02ed063cf0e1cad8");
        let c_hs = derive_secret(suite, hs_secret.as_slice(), b"c hs traffic", &ch_sh_hash);
        assert_eq!(
            c_hs.as_slice(),
            hex_to_bytes("b3eddb126e067f35a780b3abf45e2d8f3b1a950738f52e9600746a0e27a55a21")
        );
        let (key, klen, iv) = derive_traffic_key_and_iv(suite, c_hs.as_slice());
        assert_eq!(klen, 16);
        assert_eq!(&key[..16], hex_to_bytes("dbfaa693d1762c5b666af5d950258d01"));
        assert_eq!(iv.as_slice(), hex_to_bytes("5bd3c71b836e0b76bb73265f"));
    }

    #[test]
    fn aead_round_trip_all_three_suites() {
        for suite in [
            Tls13CipherSuite::Aes128GcmSha256,
            Tls13CipherSuite::Aes256GcmSha384,
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
        ] {
            let key = [0x42u8; 32];
            let nonce = [0x11u8; 12];
            let aad = [23u8, 3, 3, 0, 29];
            let cipher = AeadCipher::new(suite, &key[..suite.key_len()]).unwrap();

            let mut buf = b"hello rvisor".to_vec();
            buf.push(23); // inner content type
            let tag = cipher
                .seal_in_place_detached(&nonce, &aad, &mut buf)
                .unwrap();
            buf.extend_from_slice(&tag);

            let pt_len = cipher
                .open_in_place_combined(&nonce, &aad, &mut buf)
                .unwrap();
            assert_eq!(&buf[..pt_len], b"hello rvisor\x17");

            // Flipping a bit in tag/ciphertext must fail authentication.
            buf[0] ^= 0x01;
            assert_eq!(
                cipher.open_in_place_combined(&nonce, &aad, &mut buf),
                Err(CryptoError::DecryptFailed)
            );
        }
    }

    #[test]
    fn finished_mac_round_trip_and_tamper_detection() {
        for suite in [
            Tls13CipherSuite::Aes128GcmSha256,
            Tls13CipherSuite::Aes256GcmSha384,
            Tls13CipherSuite::ChaCha20Poly1305Sha256,
        ] {
            let base = [0x7au8; 48];
            let hash = [0x33u8; 48];
            let hlen = suite.hash_len();
            let mac = compute_finished_verify_data(suite, &base[..hlen], &hash[..hlen]);
            assert!(verify_finished_verify_data(
                suite,
                &base[..hlen],
                &hash[..hlen],
                mac.as_slice()
            ));
            let mut bad = mac.as_slice().to_vec();
            bad[0] ^= 0xff;
            assert!(!verify_finished_verify_data(
                suite,
                &base[..hlen],
                &hash[..hlen],
                &bad
            ));
        }
    }
}
