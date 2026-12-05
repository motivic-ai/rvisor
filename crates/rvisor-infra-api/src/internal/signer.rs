use std::fmt;

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
};
use rvisor_protocol::ProjectId;

use crate::directory::CertificateMaterial;

use super::codec::base64_decode;
use super::{
    TLS13_CERT_VERIFY_SPACES, TLS13_SERVER_CERT_VERIFY_CONTEXT,
    TLS13_SERVER_CERT_VERIFY_PREFIX_LEN, TLS13_SERVER_CERT_VERIFY_SHA256_LEN,
    TLS13_SERVER_CERT_VERIFY_SHA384_LEN,
};

/// Supported TLS 1.3 `CertificateVerify` signature schemes on `POST /v1/internal/ingress/sign`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum IngressSignScheme {
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    Ed25519,
}

impl IngressSignScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EcdsaP256Sha256 => "ecdsa_p256_sha256",
            Self::EcdsaP384Sha384 => "ecdsa_p384_sha384",
            Self::Ed25519 => "ed25519",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "ecdsa_p256_sha256" => Ok(Self::EcdsaP256Sha256),
            "ecdsa_p384_sha384" => Ok(Self::EcdsaP384Sha384),
            "ed25519" => Ok(Self::Ed25519),
            other => Err(format!(
                "unsupported signature scheme `{other}`: expected `ecdsa_p256_sha256`, `ecdsa_p384_sha384` or `ed25519`"
            )),
        }
    }
}

/// Validated RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressSignRequest {
    pub hostname: String,
    pub tenant_id: ProjectId,
    pub cert_id: u64,
    pub scheme: IngressSignScheme,
    /// Full RFC 8446 §4.4.3 signing input: 98-byte server context prefix + 32/48-byte hash.
    pub payload: Vec<u8>,
}

/// Error returned by [`IngressRemoteSigner::sign`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IngressSignError {
    /// Signer backend is unconfigured or temporarily unavailable (`503`).
    Unavailable(String),
    /// Signer key cannot sign using the requested signature scheme (`400`).
    UnsupportedScheme(String),
    /// Signer backend failed to produce a signature (`502`).
    BackendFailed(String),
}

impl fmt::Display for IngressSignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => f.write_str(msg),
            Self::UnsupportedScheme(msg) => f.write_str(msg),
            Self::BackendFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for IngressSignError {}

/// Pluggable remote TLS 1.3 `CertificateVerify` signer backing `POST /v1/internal/ingress/sign`.
///
/// The API server enforces authentication, RFC 8446 §4.4.3 prefix validation, fail-closed
/// custom-domain ownership & tenant isolation, and per-tenant token-bucket rate limiting
/// BEFORE invoking [`Self::sign`].
pub trait IngressRemoteSigner: Send + Sync {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError>;
}

/// In-process signer over `ring`. The stored key is PKCS#8: a `PRIVATE KEY` PEM block, base64
/// DER text (what the edge stores), or raw DER. ECDSA signatures are ASN.1 DER as TLS 1.3 sends
/// them. The key is parsed per call; nothing is cached.
pub struct RingIngressRemoteSigner {
    rng: SystemRandom,
}

impl Default for RingIngressRemoteSigner {
    fn default() -> Self {
        Self::new()
    }
}

impl RingIngressRemoteSigner {
    pub fn new() -> Self {
        Self {
            rng: SystemRandom::new(),
        }
    }
}

impl IngressRemoteSigner for RingIngressRemoteSigner {
    fn sign(
        &self,
        request: &IngressSignRequest,
        material: &CertificateMaterial,
    ) -> Result<Vec<u8>, IngressSignError> {
        let der = pkcs8_der(material.private_key.as_bytes())?;
        let mismatch = |e: ring::error::KeyRejected| {
            IngressSignError::UnsupportedScheme(format!(
                "certificate key is not a {} PKCS#8 key: {e}",
                request.scheme.as_str()
            ))
        };
        let ecdsa = |alg| {
            EcdsaKeyPair::from_pkcs8(alg, &der, &self.rng)
                .map_err(mismatch)?
                .sign(&self.rng, &request.payload)
                .map(|s| s.as_ref().to_vec())
                .map_err(|_| IngressSignError::BackendFailed("ECDSA signing failed".to_owned()))
        };
        match request.scheme {
            IngressSignScheme::EcdsaP256Sha256 => ecdsa(&ECDSA_P256_SHA256_ASN1_SIGNING),
            IngressSignScheme::EcdsaP384Sha384 => ecdsa(&ECDSA_P384_SHA384_ASN1_SIGNING),
            IngressSignScheme::Ed25519 => Ok(Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
                .map_err(mismatch)?
                .sign(&request.payload)
                .as_ref()
                .to_vec()),
        }
    }
}

fn pkcs8_der(key: &[u8]) -> Result<Vec<u8>, IngressSignError> {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    let unsupported = |msg: &str| IngressSignError::UnsupportedScheme(msg.to_owned());
    let Ok(text) = std::str::from_utf8(key) else {
        return Ok(key.to_vec());
    };
    let text = text.trim();
    if !text.starts_with("-----BEGIN") {
        return Ok(base64_decode(text).unwrap_or_else(|_| key.to_vec()));
    }
    let body = text
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.split_once(END))
        .map(|(b, _)| b)
        .ok_or_else(|| unsupported("certificate key must be a PKCS#8 `PRIVATE KEY` PEM block"))?;
    let b64: String = body.split_ascii_whitespace().collect();
    base64_decode(&b64).map_err(|e| unsupported(&format!("invalid PEM base64: {e}")))
}

/// Strictly validate that `payload` is a compliant RFC 8446 §4.4.3 TLS 1.3 server
/// `CertificateVerify` signing input:
/// - Total length MUST be `130` (SHA-256 transcript hash) or `146` (SHA-384 transcript hash),
/// - Bytes `0..64` MUST all be `0x20`,
/// - Bytes `64..98` MUST equal `b"TLS 1.3, server CertificateVerify\0"`.
pub fn validate_tls13_server_cert_verify_payload(payload: &[u8]) -> Result<(), String> {
    if payload.len() != TLS13_SERVER_CERT_VERIFY_SHA256_LEN
        && payload.len() != TLS13_SERVER_CERT_VERIFY_SHA384_LEN
    {
        return Err(format!(
            "invalid RFC 8446 server CertificateVerify payload length: expected 130 (SHA-256) or 146 (SHA-384), got {}",
            payload.len()
        ));
    }
    if payload[..64] != TLS13_CERT_VERIFY_SPACES
        || &payload[64..TLS13_SERVER_CERT_VERIFY_PREFIX_LEN] != TLS13_SERVER_CERT_VERIFY_CONTEXT
    {
        return Err(
            "payload missing RFC 8446 §4.4.3 98-byte server CertificateVerify context prefix"
                .to_owned(),
        );
    }
    Ok(())
}

/// Construct a compliant RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing payload
/// from a 32-byte (SHA-256) or 48-byte (SHA-384) handshake transcript hash.
pub fn build_tls13_server_cert_verify_payload(transcript_hash: &[u8]) -> Result<Vec<u8>, String> {
    if transcript_hash.len() != 32 && transcript_hash.len() != 48 {
        return Err(format!(
            "transcript hash must be 32 or 48 bytes, got {}",
            transcript_hash.len()
        ));
    }
    let mut out = Vec::with_capacity(TLS13_SERVER_CERT_VERIFY_PREFIX_LEN + transcript_hash.len());
    out.extend_from_slice(&TLS13_CERT_VERIFY_SPACES);
    out.extend_from_slice(TLS13_SERVER_CERT_VERIFY_CONTEXT);
    out.extend_from_slice(transcript_hash);
    Ok(out)
}

// ============================================================================
// 3. HTTP Route Dispatchers & Handlers
// ============================================================================
