#![forbid(unsafe_code)]

//! Unified AEAD, HKDF-Expand-Label, and Hash primitives across four crypto backends
//! so we can empirically compare hardware-accelerated C+asm (`aws-lc-rs`, `ring`),
//! RustCrypto (`aes-gcm`, `chacha20poly1305`), and zero-dep `#![forbid(unsafe_code)]` Rust.

use aes_gcm::{AeadInPlace, Aes128Gcm, Aes256Gcm, KeyInit};
use chacha20poly1305::ChaCha20Poly1305;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha384};
use zeroize::Zeroize;

use crate::pure_chacha20_poly1305::PureChaCha20Poly1305;

/// TLS 1.3 cipher suites supported by T9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum Tls13CipherSuite {
    /// `TLS_AES_128_GCM_SHA256` (0x1301)
    Aes128GcmSha256 = 0x1301,
    /// `TLS_AES_256_GCM_SHA384` (0x1302)
    Aes256GcmSha384 = 0x1302,
    /// `TLS_CHACHA20_POLY1305_SHA256` (0x1303)
    ChaCha20Poly1305Sha256 = 0x1303,
}

impl Tls13CipherSuite {
    pub const fn wire_id(self) -> u16 {
        self as u16
    }

    pub const fn from_wire_id(id: u16) -> Option<Self> {
        match id {
            0x1301 => Some(Self::Aes128GcmSha256),
            0x1302 => Some(Self::Aes256GcmSha384),
            0x1303 => Some(Self::ChaCha20Poly1305Sha256),
            _ => None,
        }
    }

    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 => 16,
            Self::Aes256GcmSha384 | Self::ChaCha20Poly1305Sha256 => 32,
        }
    }

    pub const fn hash_len(self) -> usize {
        match self {
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => 32,
            Self::Aes256GcmSha384 => 48,
        }
    }

    pub const fn iv_len(self) -> usize {
        12
    }

    pub const fn tag_len(self) -> usize {
        16
    }

    /// Per-key record limit before mandatory `KeyUpdate` (RFC 8446 §5.5 / NIST SP 800-38D).
    pub const fn confidentiality_limit(self) -> u64 {
        match self {
            Self::Aes128GcmSha256 | Self::Aes256GcmSha384 => 1 << 23,
            Self::ChaCha20Poly1305Sha256 => u64::MAX,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Aes128GcmSha256 => "TLS_AES_128_GCM_SHA256",
            Self::Aes256GcmSha384 => "TLS_AES_256_GCM_SHA384",
            Self::ChaCha20Poly1305Sha256 => "TLS_CHACHA20_POLY1305_SHA256",
        }
    }
}

/// Selectable AEAD implementation backend for benchmarking and comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AeadBackend {
    /// Hardware-accelerated `aws-lc-rs` (AES-NI / VAES / AVX2 / NEON assembly).
    AwsLcRs,
    /// Hardware-accelerated `ring` (AES-NI / AVX2 / NEON assembly).
    Ring,
    /// RustCrypto crates (`aes-gcm` / `chacha20poly1305`).
    RustCrypto,
    /// Zero-dependency `#![forbid(unsafe_code)]` RFC 8439 ChaCha20-Poly1305.
    PureRustZeroDep,
}

impl AeadBackend {
    pub const fn name(self) -> &'static str {
        match self {
            Self::AwsLcRs => "aws-lc-rs",
            Self::Ring => "ring",
            Self::RustCrypto => "rustcrypto",
            Self::PureRustZeroDep => "pure-rust-zero-dep",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    InvalidKeyLength,
    UnsupportedCombination,
    EncryptFailed,
    DecryptFailed,
}

/// Pre-expanded AEAD cipher instance (rebuilt from serialized traffic keys/secrets after restore).
pub enum AeadCipher {
    AwsLc(aws_lc_rs::aead::LessSafeKey),
    Ring(Box<ring::aead::LessSafeKey>),
    RustCryptoAes128(Box<Aes128Gcm>),
    RustCryptoAes256(Box<Aes256Gcm>),
    RustCryptoChaCha20(Box<ChaCha20Poly1305>),
    PureZeroDepChaCha20(PureChaCha20Poly1305),
}

impl AeadCipher {
    pub fn new(
        backend: AeadBackend,
        suite: Tls13CipherSuite,
        key: &[u8],
    ) -> Result<Self, CryptoError> {
        if key.len() != suite.key_len() {
            return Err(CryptoError::InvalidKeyLength);
        }
        match backend {
            AeadBackend::AwsLcRs => {
                let alg = match suite {
                    Tls13CipherSuite::Aes128GcmSha256 => &aws_lc_rs::aead::AES_128_GCM,
                    Tls13CipherSuite::Aes256GcmSha384 => &aws_lc_rs::aead::AES_256_GCM,
                    Tls13CipherSuite::ChaCha20Poly1305Sha256 => &aws_lc_rs::aead::CHACHA20_POLY1305,
                };
                let ubk = aws_lc_rs::aead::UnboundKey::new(alg, key)
                    .map_err(|_| CryptoError::InvalidKeyLength)?;
                Ok(Self::AwsLc(aws_lc_rs::aead::LessSafeKey::new(ubk)))
            }
            AeadBackend::Ring => {
                let alg = match suite {
                    Tls13CipherSuite::Aes128GcmSha256 => &ring::aead::AES_128_GCM,
                    Tls13CipherSuite::Aes256GcmSha384 => &ring::aead::AES_256_GCM,
                    Tls13CipherSuite::ChaCha20Poly1305Sha256 => &ring::aead::CHACHA20_POLY1305,
                };
                let ubk = ring::aead::UnboundKey::new(alg, key)
                    .map_err(|_| CryptoError::InvalidKeyLength)?;
                Ok(Self::Ring(Box::new(ring::aead::LessSafeKey::new(ubk))))
            }
            AeadBackend::RustCrypto => match suite {
                Tls13CipherSuite::Aes128GcmSha256 => {
                    let c = Aes128Gcm::new_from_slice(key)
                        .map_err(|_| CryptoError::InvalidKeyLength)?;
                    Ok(Self::RustCryptoAes128(Box::new(c)))
                }
                Tls13CipherSuite::Aes256GcmSha384 => {
                    let c = Aes256Gcm::new_from_slice(key)
                        .map_err(|_| CryptoError::InvalidKeyLength)?;
                    Ok(Self::RustCryptoAes256(Box::new(c)))
                }
                Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
                    let c = ChaCha20Poly1305::new_from_slice(key)
                        .map_err(|_| CryptoError::InvalidKeyLength)?;
                    Ok(Self::RustCryptoChaCha20(Box::new(c)))
                }
            },
            AeadBackend::PureRustZeroDep => match suite {
                Tls13CipherSuite::ChaCha20Poly1305Sha256 => {
                    let key_arr: [u8; 32] =
                        key.try_into().map_err(|_| CryptoError::InvalidKeyLength)?;
                    Ok(Self::PureZeroDepChaCha20(PureChaCha20Poly1305::new(
                        &key_arr,
                    )))
                }
                _ => Err(CryptoError::UnsupportedCombination),
            },
        }
    }

    /// Encrypts `in_out` in place and returns the 16-byte AEAD tag.
    pub fn seal_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        in_out: &mut [u8],
    ) -> Result<[u8; 16], CryptoError> {
        match self {
            Self::AwsLc(k) => {
                let n = aws_lc_rs::aead::Nonce::assume_unique_for_key(*nonce);
                let tag = k
                    .seal_in_place_separate_tag(n, aws_lc_rs::aead::Aad::from(aad), in_out)
                    .map_err(|_| CryptoError::EncryptFailed)?;
                let mut out = [0u8; 16];
                out.copy_from_slice(tag.as_ref());
                Ok(out)
            }
            Self::Ring(k) => {
                let n = ring::aead::Nonce::assume_unique_for_key(*nonce);
                let tag = k
                    .seal_in_place_separate_tag(n, ring::aead::Aad::from(aad), in_out)
                    .map_err(|_| CryptoError::EncryptFailed)?;
                let mut out = [0u8; 16];
                out.copy_from_slice(tag.as_ref());
                Ok(out)
            }
            Self::RustCryptoAes128(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, in_out)
                    .map_err(|_| CryptoError::EncryptFailed)?;
                Ok(tag.into())
            }
            Self::RustCryptoAes256(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, in_out)
                    .map_err(|_| CryptoError::EncryptFailed)?;
                Ok(tag.into())
            }
            Self::RustCryptoChaCha20(c) => {
                let tag = c
                    .encrypt_in_place_detached(nonce.into(), aad, in_out)
                    .map_err(|_| CryptoError::EncryptFailed)?;
                Ok(tag.into())
            }
            Self::PureZeroDepChaCha20(c) => Ok(c.encrypt_in_place_detached(nonce, aad, in_out)),
        }
    }

    /// Authenticates `tag` and decrypts `in_out` in place.
    pub fn open_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        in_out: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<(), CryptoError> {
        match self {
            Self::AwsLc(k) => {
                let n = aws_lc_rs::aead::Nonce::assume_unique_for_key(*nonce);
                // aws-lc-rs open_in_place_separate_tag is available; use open_in_place if needed.
                k.open_in_place_separate_tag(
                    n,
                    aws_lc_rs::aead::Aad::from(aad),
                    tag.as_slice(),
                    in_out,
                )
                .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(())
            }
            Self::Ring(k) => {
                // ring's LessSafeKey::open_in_place expects ciphertext || tag in one contiguous slice.
                let mut combined = Vec::with_capacity(in_out.len() + 16);
                combined.extend_from_slice(in_out);
                combined.extend_from_slice(tag);
                let n = ring::aead::Nonce::assume_unique_for_key(*nonce);
                let pt = k
                    .open_in_place(n, ring::aead::Aad::from(aad), &mut combined)
                    .map_err(|_| CryptoError::DecryptFailed)?;
                in_out.copy_from_slice(pt);
                Ok(())
            }
            Self::RustCryptoAes128(c) => c
                .decrypt_in_place_detached(nonce.into(), aad, in_out, tag.into())
                .map_err(|_| CryptoError::DecryptFailed),
            Self::RustCryptoAes256(c) => c
                .decrypt_in_place_detached(nonce.into(), aad, in_out, tag.into())
                .map_err(|_| CryptoError::DecryptFailed),
            Self::RustCryptoChaCha20(c) => c
                .decrypt_in_place_detached(nonce.into(), aad, in_out, tag.into())
                .map_err(|_| CryptoError::DecryptFailed),
            Self::PureZeroDepChaCha20(c) => c
                .decrypt_in_place_detached(nonce, aad, in_out, tag)
                .map_err(|_| CryptoError::DecryptFailed),
        }
    }

    /// Decrypts a contiguous `ciphertext || tag` buffer in place, returning the plaintext length.
    /// Zero-copy for all backends (including `ring`!).
    pub fn open_in_place_combined(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        ct_and_tag: &mut [u8],
    ) -> Result<usize, CryptoError> {
        if ct_and_tag.len() < 16 {
            return Err(CryptoError::DecryptFailed);
        }
        let pt_len = ct_and_tag.len() - 16;
        match self {
            Self::AwsLc(k) => {
                let n = aws_lc_rs::aead::Nonce::assume_unique_for_key(*nonce);
                k.open_in_place(n, aws_lc_rs::aead::Aad::from(aad), ct_and_tag)
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
            Self::Ring(k) => {
                let n = ring::aead::Nonce::assume_unique_for_key(*nonce);
                k.open_in_place(n, ring::aead::Aad::from(aad), ct_and_tag)
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
            Self::RustCryptoAes128(c) => {
                let (ct, tag_slice) = ct_and_tag.split_at_mut(pt_len);
                let tag: [u8; 16] = (&*tag_slice).try_into().unwrap();
                c.decrypt_in_place_detached(nonce.into(), aad, ct, (&tag).into())
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
            Self::RustCryptoAes256(c) => {
                let (ct, tag_slice) = ct_and_tag.split_at_mut(pt_len);
                let tag: [u8; 16] = (&*tag_slice).try_into().unwrap();
                c.decrypt_in_place_detached(nonce.into(), aad, ct, (&tag).into())
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
            Self::RustCryptoChaCha20(c) => {
                let (ct, tag_slice) = ct_and_tag.split_at_mut(pt_len);
                let tag: [u8; 16] = (&*tag_slice).try_into().unwrap();
                c.decrypt_in_place_detached(nonce.into(), aad, ct, (&tag).into())
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
            Self::PureZeroDepChaCha20(c) => {
                let (ct, tag_slice) = ct_and_tag.split_at_mut(pt_len);
                let tag: [u8; 16] = (&*tag_slice).try_into().unwrap();
                c.decrypt_in_place_detached(nonce, aad, ct, &tag)
                    .map_err(|_| CryptoError::DecryptFailed)?;
                Ok(pt_len)
            }
        }
    }
}

/// Fixed-capacity secret buffer (32 bytes for SHA-256 suites, 48 bytes for SHA-384 suites).
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct SecretBuf {
    pub bytes: [u8; 48],
    pub len: u8,
}

impl core::fmt::Debug for SecretBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SecretBuf([REDACTED; {}])", self.len)
    }
}

impl SecretBuf {
    pub const fn empty() -> Self {
        Self {
            bytes: [0u8; 48],
            len: 0,
        }
    }

    pub fn from_slice(s: &[u8]) -> Self {
        assert!(s.len() <= 48);
        let mut bytes = [0u8; 48];
        bytes[..s.len()].copy_from_slice(s);
        Self {
            bytes,
            len: s.len() as u8,
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// RFC 8446 §7.1 `HKDF-Extract(salt, ikm)` parameterized by cipher suite hash.
pub fn hkdf_extract(suite: Tls13CipherSuite, salt: Option<&[u8]>, ikm: &[u8]) -> SecretBuf {
    match suite.hash_len() {
        32 => {
            let (prk, _) = Hkdf::<Sha256>::extract(salt, ikm);
            SecretBuf::from_slice(&prk)
        }
        48 => {
            let (prk, _) = Hkdf::<Sha384>::extract(salt, ikm);
            SecretBuf::from_slice(&prk)
        }
        _ => unreachable!(),
    }
}

/// RFC 8446 §7.1 `HKDF-Expand-Label(Secret, Label, Context, Length)`.
pub fn hkdf_expand_label(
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
    let len_bytes = (out.len() as u16).to_be_bytes();
    info[pos..pos + 2].copy_from_slice(&len_bytes);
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

    let info_slice = &info[..pos];
    match suite.hash_len() {
        32 => {
            let hk = Hkdf::<Sha256>::from_prk(secret).expect("valid SHA-256 PRK");
            hk.expand(info_slice, out).expect("valid HKDF output len");
        }
        48 => {
            let hk = Hkdf::<Sha384>::from_prk(secret).expect("valid SHA-384 PRK");
            hk.expand(info_slice, out).expect("valid HKDF output len");
        }
        _ => unreachable!(),
    }
}

/// RFC 8446 §7.1 `Derive-Secret(Secret, Label, Messages) = HKDF-Expand-Label(Secret, Label, Transcript-Hash(Messages), Hash.length)`.
pub fn derive_secret(
    suite: Tls13CipherSuite,
    secret: &[u8],
    label: &[u8],
    transcript_hash: &[u8],
) -> SecretBuf {
    let mut out = [0u8; 48];
    let hlen = suite.hash_len();
    hkdf_expand_label(suite, secret, label, transcript_hash, &mut out[..hlen]);
    SecretBuf::from_slice(&out[..hlen])
}

/// Derives `(aead_key, iv)` from a TLS 1.3 traffic secret (RFC 8446 §7.3).
pub fn derive_traffic_key_and_iv(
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

/// RFC 8446 §7.2 `application_traffic_secret_{N+1} = HKDF-Expand-Label(application_traffic_secret_N, "traffic upd", "", Hash.length)`.
pub fn ratchet_traffic_secret(suite: Tls13CipherSuite, current_secret: &SecretBuf) -> SecretBuf {
    let mut next = [0u8; 48];
    let hlen = suite.hash_len();
    hkdf_expand_label(
        suite,
        current_secret.as_slice(),
        b"traffic upd",
        &[],
        &mut next[..hlen],
    );
    SecretBuf::from_slice(&next[..hlen])
}

/// Computes `Hash(data)` for the cipher suite's hash algorithm.
pub fn hash_bytes(suite: Tls13CipherSuite, data: &[u8]) -> SecretBuf {
    match suite.hash_len() {
        32 => {
            let d = Sha256::digest(data);
            SecretBuf::from_slice(&d)
        }
        48 => {
            let d = Sha384::digest(data);
            SecretBuf::from_slice(&d)
        }
        _ => unreachable!(),
    }
}

/// Computes RFC 8446 §4.4.4 `Finished` verify_data: `HMAC(finished_key, transcript_hash)`.
pub fn compute_finished_verify_data(
    suite: Tls13CipherSuite,
    base_key: &[u8],
    transcript_hash: &[u8],
) -> SecretBuf {
    let hlen = suite.hash_len();
    let mut finished_key = [0u8; 48];
    hkdf_expand_label(suite, base_key, b"finished", &[], &mut finished_key[..hlen]);

    let out = match hlen {
        32 => {
            let mut mac =
                <Hmac<Sha256> as Mac>::new_from_slice(&finished_key[..32]).expect("valid HMAC key");
            mac.update(transcript_hash);
            SecretBuf::from_slice(&mac.finalize().into_bytes())
        }
        48 => {
            let mut mac =
                <Hmac<Sha384> as Mac>::new_from_slice(&finished_key[..48]).expect("valid HMAC key");
            mac.update(transcript_hash);
            SecretBuf::from_slice(&mac.finalize().into_bytes())
        }
        _ => unreachable!(),
    };
    finished_key.zeroize();
    out
}

/// Incremental transcript hash supporting both SHA-256 and SHA-384.
#[derive(Clone)]
pub enum TranscriptHash {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl TranscriptHash {
    pub fn new(suite: Tls13CipherSuite) -> Self {
        match suite.hash_len() {
            32 => Self::Sha256(Sha256::new()),
            48 => Self::Sha384(Sha384::new()),
            _ => unreachable!(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(data),
            Self::Sha384(h) => h.update(data),
        }
    }

    pub fn current_hash(&self) -> SecretBuf {
        match self {
            Self::Sha256(h) => SecretBuf::from_slice(&h.clone().finalize()),
            Self::Sha384(h) => SecretBuf::from_slice(&h.clone().finalize()),
        }
    }
}
