//! Per-sandbox ephemeral ECDSA P-256 Root CA and on-demand leaf X.509 v3
//! certificate minting (`#![forbid(unsafe_code)]`).
//!
//! Uses `ring::signature::EcdsaKeyPair` (`ECDSA_P256_SHA256_ASN1_SIGNING`),
//! RFC 5280 DER encoding, and `rustls` with the explicit `ring` provider.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rvisor_common::{base64, hex};

use crate::crypto::sha256;

use super::types::EgressProxyError;

// ASN.1 DER tags
const TAG_BOOLEAN: u8 = 0x01;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_UTF8_STRING: u8 = 0x0c;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
const TAG_CONTEXT_EXPLICIT_0: u8 = 0xa0;
const TAG_CONTEXT_EXPLICIT_3: u8 = 0xa3;
const TAG_AKI_KEY_ID: u8 = 0x80; // [0] IMPLICIT OCTET STRING
const TAG_SAN_DNS: u8 = 0x82; // [2] IMPLICIT IA5String
const TAG_SAN_IP: u8 = 0x87; // [7] IMPLICIT OCTET STRING

// OID value bytes (without tag/length)
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]; // 1.2.840.10045.2.1
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]; // 1.2.840.10045.3.1.7
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]; // 1.2.840.10045.4.3.2
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03]; // 2.5.4.3
const OID_SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1d, 0x0e]; // 2.5.29.14
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f]; // 2.5.29.15
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11]; // 2.5.29.17
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13]; // 2.5.29.19
const OID_AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1d, 0x23]; // 2.5.29.35
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25]; // 2.5.29.37
const OID_EKU_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]; // 1.3.6.1.5.5.7.3.1

/// Clock-skew backdate applied to `notBefore` on generated CA and leaf certificates (5 minutes).
const CLOCK_SKEW_SECS: i64 = 300;

/// Validity window for a per-sandbox ephemeral CA certificate (365 days).
const CA_VALIDITY_SECS: i64 = 365 * 86_400;

/// Validity window for a minted MITM leaf certificate (7 days).
const LEAF_VALIDITY_SECS: i64 = 7 * 86_400;

/// A minted leaf certificate and its PKCS#8 private key.
///
/// [`fmt::Debug`] always redacts [`Self::private_key_pkcs8_der`].
#[derive(Clone)]
pub struct MintedLeafCert {
    cert_der: Vec<u8>,
    private_key_pkcs8_der: Vec<u8>,
    not_after_unix_secs: i64,
}

impl fmt::Debug for MintedLeafCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedLeafCert")
            .field("cert_der_len", &self.cert_der.len())
            .field("private_key_pkcs8_der", &"[REDACTED]")
            .field("not_after_unix_secs", &self.not_after_unix_secs)
            .finish()
    }
}

impl MintedLeafCert {
    /// DER-encoded leaf X.509 v3 certificate.
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// DER-encoded PKCS#8 ECDSA P-256 private key for this leaf certificate.
    pub fn private_key_pkcs8_der(&self) -> &[u8] {
        &self.private_key_pkcs8_der
    }

    /// Certificate `notAfter` timestamp as UTC Unix seconds.
    pub fn not_after_unix_secs(&self) -> i64 {
        self.not_after_unix_secs
    }
}

/// Per-sandbox ephemeral ECDSA P-256 Root CA used to mint leaf certificates for
/// allowlisted MITM destinations.
///
/// [`fmt::Debug`] never prints private key material.
pub struct EphemeralCa {
    ca_cn: String,
    ca_cert_der: Vec<u8>,
    ca_cert_pem: String,
    ca_ski: [u8; 20],
    ca_key: EcdsaKeyPair,
    rng: SystemRandom,
}

impl fmt::Debug for EphemeralCa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralCa")
            .field("ca_cn", &self.ca_cn)
            .field("ca_cert_der_len", &self.ca_cert_der.len())
            .field("ca_key", &"[REDACTED]")
            .finish()
    }
}

impl EphemeralCa {
    /// Generate a fresh per-sandbox ECDSA P-256 Root CA with a unique Common Name.
    pub fn generate() -> Result<Self, EgressProxyError> {
        let rng = SystemRandom::new();
        let mut cn_suffix = [0u8; 8];
        rng.fill(&mut cn_suffix)
            .map_err(|_| EgressProxyError::Crypto("system CSPRNG failure".into()))?;
        let ca_cn = format!("rvisor-egress-ca-{}", hex::encode_lower(&cn_suffix));

        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).map_err(|_| {
                EgressProxyError::Crypto("failed to generate CA ECDSA P-256 key".into())
            })?;
        let ca_key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                .map_err(|_| {
                    EgressProxyError::Crypto("failed to parse generated CA ECDSA P-256 key".into())
                })?;

        let pub_bytes = ca_key.public_key().as_ref();
        let digest = sha256(pub_bytes);
        let mut ca_ski = [0u8; 20];
        ca_ski.copy_from_slice(&digest[..20]);

        let now = now_unix_secs();
        let serial = random_serial(&rng)?;
        let tbs = build_ca_tbs(
            &serial,
            &ca_cn,
            now - CLOCK_SKEW_SECS,
            now + CA_VALIDITY_SECS,
            pub_bytes,
            &ca_ski,
        )?;
        let sig = ca_key
            .sign(&rng, &tbs)
            .map_err(|_| EgressProxyError::Crypto("failed to self-sign CA certificate".into()))?;
        let ca_cert_der = assemble_signed_cert(&tbs, sig.as_ref());
        let ca_cert_pem = encode_pem_certificate(&ca_cert_der);

        Ok(Self {
            ca_cn,
            ca_cert_der,
            ca_cert_pem,
            ca_ski,
            ca_key,
            rng,
        })
    }

    /// DER-encoded self-signed CA certificate.
    pub fn ca_cert_der(&self) -> &[u8] {
        &self.ca_cert_der
    }

    /// PEM-encoded self-signed CA certificate.
    pub fn ca_cert_pem(&self) -> &str {
        &self.ca_cert_pem
    }

    /// Subject Common Name of this ephemeral CA.
    pub fn subject_cn(&self) -> &str {
        &self.ca_cn
    }

    /// Mint a fresh ECDSA P-256 leaf certificate for `host` (DNS hostname or IP literal),
    /// signed by this CA.
    pub fn issue_leaf(&self, host: &str) -> Result<MintedLeafCert, EgressProxyError> {
        if host.is_empty() || host.len() > 253 || !host.is_ascii() {
            return Err(EgressProxyError::Tls(
                "invalid host name for leaf certificate".into(),
            ));
        }

        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.rng)
            .map_err(|_| {
                EgressProxyError::Crypto("failed to generate leaf ECDSA P-256 key".into())
            })?;
        let leaf_key =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &self.rng)
                .map_err(|_| {
                    EgressProxyError::Crypto(
                        "failed to parse generated leaf ECDSA P-256 key".into(),
                    )
                })?;

        let now = now_unix_secs();
        let not_after = now + LEAF_VALIDITY_SECS;
        let serial = random_serial(&self.rng)?;
        let tbs = build_leaf_tbs(
            &serial,
            &self.ca_cn,
            host,
            now - CLOCK_SKEW_SECS,
            not_after,
            leaf_key.public_key().as_ref(),
            &self.ca_ski,
        )?;
        let sig = self
            .ca_key
            .sign(&self.rng, &tbs)
            .map_err(|_| EgressProxyError::Crypto("failed to sign leaf certificate".into()))?;
        let cert_der = assemble_signed_cert(&tbs, sig.as_ref());

        Ok(MintedLeafCert {
            cert_der,
            private_key_pkcs8_der: pkcs8.as_ref().to_vec(),
            not_after_unix_secs: not_after,
        })
    }

    /// Mint a leaf certificate for `host` and build a `rustls::ServerConfig` using
    /// `rustls::crypto::ring::default_provider()` explicitly.
    pub fn build_leaf_server_config(
        &self,
        host: &str,
    ) -> Result<(Arc<rustls::ServerConfig>, i64), EgressProxyError> {
        let leaf = self.issue_leaf(host)?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let chain = vec![
            CertificateDer::from(leaf.cert_der),
            CertificateDer::from(self.ca_cert_der.clone()),
        ];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.private_key_pkcs8_der));
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| EgressProxyError::Tls(format!("rustls protocol versions: {e}")))?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|e| EgressProxyError::Tls(format!("rustls server cert config: {e}")))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok((Arc::new(cfg), leaf.not_after_unix_secs))
    }
}

/// Encode a DER X.509 certificate as standard 64-column PEM.
pub fn encode_pem_certificate(der: &[u8]) -> String {
    let b64 = base64::encode_std(der);
    let mut out = String::with_capacity(b64.len() + b64.len() / 64 + 64);
    out.push_str("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 output is valid ASCII"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn random_serial(rng: &SystemRandom) -> Result<[u8; 16], EgressProxyError> {
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|_| EgressProxyError::Crypto("system CSPRNG failure".into()))?;
    // Strictly positive, non-zero RFC 5280 serial number (MSB cleared, LSB of first byte set).
    serial[0] = (serial[0] & 0x7f) | 0x01;
    Ok(serial)
}

fn assemble_signed_cert(tbs: &[u8], signature_der: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(tbs.len() + signature_der.len() + 32);
    body.extend_from_slice(tbs);
    encode_ecdsa_sha256_alg_id(&mut body);
    encode_bit_string(&mut body, 0, signature_der);
    let mut out = Vec::with_capacity(body.len() + 8);
    encode_tlv(&mut out, TAG_SEQUENCE, &body);
    out
}

fn build_ca_tbs(
    serial: &[u8; 16],
    ca_cn: &str,
    not_before_unix_secs: i64,
    not_after_unix_secs: i64,
    subject_pub_key: &[u8],
    ski: &[u8; 20],
) -> Result<Vec<u8>, EgressProxyError> {
    let mut tbs_body = Vec::with_capacity(384);

    // [0] EXPLICIT Version (v3 = 2)
    encode_v3_version(&mut tbs_body);
    // serialNumber
    encode_tlv(&mut tbs_body, TAG_INTEGER, serial);
    // signature AlgorithmIdentifier (ecdsa-with-SHA256, no NULL params per RFC 5758 §3.2)
    encode_ecdsa_sha256_alg_id(&mut tbs_body);
    // issuer Name
    encode_cn_name(&mut tbs_body, ca_cn);
    // validity
    encode_validity(&mut tbs_body, not_before_unix_secs, not_after_unix_secs)?;
    // subject Name (identical to issuer)
    encode_cn_name(&mut tbs_body, ca_cn);
    // subjectPublicKeyInfo (P-256)
    encode_p256_spki(&mut tbs_body, subject_pub_key);

    // [3] EXPLICIT Extensions
    let mut exts = Vec::with_capacity(128);

    // 1. BasicConstraints (critical = true): cA = TRUE, pathLenConstraint = 0
    let mut bc_body = Vec::with_capacity(8);
    encode_tlv(&mut bc_body, TAG_BOOLEAN, &[0xff]);
    encode_tlv(&mut bc_body, TAG_INTEGER, &[0x00]);
    let mut bc_seq = Vec::with_capacity(12);
    encode_tlv(&mut bc_seq, TAG_SEQUENCE, &bc_body);
    encode_extension(&mut exts, OID_BASIC_CONSTRAINTS, true, &bc_seq);

    // 2. KeyUsage (critical = true): keyCertSign (bit 5 = 0x04) | cRLSign (bit 6 = 0x02) = 0x06, 1 unused bit
    let mut ku_val = Vec::with_capacity(8);
    encode_bit_string(&mut ku_val, 1, &[0x06]);
    encode_extension(&mut exts, OID_KEY_USAGE, true, &ku_val);

    // 3. SubjectKeyIdentifier (critical = false): OCTET STRING (20-byte hash)
    let mut ski_val = Vec::with_capacity(24);
    encode_tlv(&mut ski_val, TAG_OCTET_STRING, ski);
    encode_extension(&mut exts, OID_SUBJECT_KEY_ID, false, &ski_val);

    let mut exts_seq = Vec::with_capacity(exts.len() + 8);
    encode_tlv(&mut exts_seq, TAG_SEQUENCE, &exts);
    encode_tlv(&mut tbs_body, TAG_CONTEXT_EXPLICIT_3, &exts_seq);

    let mut tbs = Vec::with_capacity(tbs_body.len() + 8);
    encode_tlv(&mut tbs, TAG_SEQUENCE, &tbs_body);
    Ok(tbs)
}

fn build_leaf_tbs(
    serial: &[u8; 16],
    issuer_cn: &str,
    host: &str,
    not_before_unix_secs: i64,
    not_after_unix_secs: i64,
    subject_pub_key: &[u8],
    issuer_ski: &[u8; 20],
) -> Result<Vec<u8>, EgressProxyError> {
    let mut tbs_body = Vec::with_capacity(448);

    // [0] EXPLICIT Version (v3 = 2)
    encode_v3_version(&mut tbs_body);
    // serialNumber
    encode_tlv(&mut tbs_body, TAG_INTEGER, serial);
    // signature AlgorithmIdentifier (ecdsa-with-SHA256)
    encode_ecdsa_sha256_alg_id(&mut tbs_body);
    // issuer Name (byte-for-byte identical to CA's Subject)
    encode_cn_name(&mut tbs_body, issuer_cn);
    // validity
    encode_validity(&mut tbs_body, not_before_unix_secs, not_after_unix_secs)?;
    // subject Name (RFC 5280 ub-common-name <= 64 bytes; full hostname is in SAN)
    let cn = if host.len() > 64 { &host[..64] } else { host };
    encode_cn_name(&mut tbs_body, cn);
    // subjectPublicKeyInfo (P-256)
    encode_p256_spki(&mut tbs_body, subject_pub_key);

    // [3] EXPLICIT Extensions
    let mut exts = Vec::with_capacity(192);

    // 1. BasicConstraints (critical = true): cA = FALSE (empty SEQUENCE)
    let mut bc_seq = Vec::with_capacity(4);
    encode_tlv(&mut bc_seq, TAG_SEQUENCE, &[]);
    encode_extension(&mut exts, OID_BASIC_CONSTRAINTS, true, &bc_seq);

    // 2. KeyUsage (critical = true): digitalSignature (bit 0 = 0x80), 7 unused bits
    let mut ku_val = Vec::with_capacity(8);
    encode_bit_string(&mut ku_val, 7, &[0x80]);
    encode_extension(&mut exts, OID_KEY_USAGE, true, &ku_val);

    // 3. ExtendedKeyUsage (critical = false): id-kp-serverAuth
    let mut eku_body = Vec::with_capacity(16);
    encode_tlv(&mut eku_body, TAG_OID, OID_EKU_SERVER_AUTH);
    let mut eku_seq = Vec::with_capacity(20);
    encode_tlv(&mut eku_seq, TAG_SEQUENCE, &eku_body);
    encode_extension(&mut exts, OID_EXT_KEY_USAGE, false, &eku_seq);

    // 4. SubjectAlternativeName (critical = false): dNSName or iPAddress
    let mut san_body = Vec::with_capacity(host.len() + 8);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => encode_tlv(&mut san_body, TAG_SAN_IP, &v4.octets()),
        Ok(IpAddr::V6(v6)) => encode_tlv(&mut san_body, TAG_SAN_IP, &v6.octets()),
        Err(_) => encode_tlv(&mut san_body, TAG_SAN_DNS, host.as_bytes()),
    }
    let mut san_seq = Vec::with_capacity(san_body.len() + 4);
    encode_tlv(&mut san_seq, TAG_SEQUENCE, &san_body);
    encode_extension(&mut exts, OID_SUBJECT_ALT_NAME, false, &san_seq);

    // 5. AuthorityKeyIdentifier (critical = false): [0] IMPLICIT issuer SKI
    let mut aki_body = Vec::with_capacity(24);
    encode_tlv(&mut aki_body, TAG_AKI_KEY_ID, issuer_ski);
    let mut aki_seq = Vec::with_capacity(28);
    encode_tlv(&mut aki_seq, TAG_SEQUENCE, &aki_body);
    encode_extension(&mut exts, OID_AUTHORITY_KEY_ID, false, &aki_seq);

    let mut exts_seq = Vec::with_capacity(exts.len() + 8);
    encode_tlv(&mut exts_seq, TAG_SEQUENCE, &exts);
    encode_tlv(&mut tbs_body, TAG_CONTEXT_EXPLICIT_3, &exts_seq);

    let mut tbs = Vec::with_capacity(tbs_body.len() + 8);
    encode_tlv(&mut tbs, TAG_SEQUENCE, &tbs_body);
    Ok(tbs)
}

fn encode_v3_version(out: &mut Vec<u8>) {
    let mut ver_int = Vec::with_capacity(4);
    encode_tlv(&mut ver_int, TAG_INTEGER, &[2]);
    encode_tlv(out, TAG_CONTEXT_EXPLICIT_0, &ver_int);
}

fn encode_ecdsa_sha256_alg_id(out: &mut Vec<u8>) {
    let mut oid = Vec::with_capacity(12);
    encode_tlv(&mut oid, TAG_OID, OID_ECDSA_WITH_SHA256);
    encode_tlv(out, TAG_SEQUENCE, &oid);
}

fn encode_p256_spki(out: &mut Vec<u8>, pub_key_bytes: &[u8]) {
    let mut alg_body = Vec::with_capacity(24);
    encode_tlv(&mut alg_body, TAG_OID, OID_EC_PUBLIC_KEY);
    encode_tlv(&mut alg_body, TAG_OID, OID_PRIME256V1);
    let mut spki_body = Vec::with_capacity(pub_key_bytes.len() + 32);
    encode_tlv(&mut spki_body, TAG_SEQUENCE, &alg_body);
    encode_bit_string(&mut spki_body, 0, pub_key_bytes);
    encode_tlv(out, TAG_SEQUENCE, &spki_body);
}

fn encode_cn_name(out: &mut Vec<u8>, cn: &str) {
    let mut atv_body = Vec::with_capacity(cn.len() + 10);
    encode_tlv(&mut atv_body, TAG_OID, OID_COMMON_NAME);
    encode_tlv(&mut atv_body, TAG_UTF8_STRING, cn.as_bytes());

    let mut atv = Vec::with_capacity(atv_body.len() + 4);
    encode_tlv(&mut atv, TAG_SEQUENCE, &atv_body);

    let mut rdn = Vec::with_capacity(atv.len() + 4);
    encode_tlv(&mut rdn, TAG_SET, &atv);

    encode_tlv(out, TAG_SEQUENCE, &rdn);
}

fn encode_validity(
    out: &mut Vec<u8>,
    not_before_unix_secs: i64,
    not_after_unix_secs: i64,
) -> Result<(), EgressProxyError> {
    let mut validity = Vec::with_capacity(40);
    encode_der_time(&mut validity, not_before_unix_secs)?;
    encode_der_time(&mut validity, not_after_unix_secs)?;
    encode_tlv(out, TAG_SEQUENCE, &validity);
    Ok(())
}

fn encode_extension(out: &mut Vec<u8>, oid: &[u8], critical: bool, value: &[u8]) {
    let mut body = Vec::with_capacity(oid.len() + value.len() + 16);
    encode_tlv(&mut body, TAG_OID, oid);
    if critical {
        encode_tlv(&mut body, TAG_BOOLEAN, &[0xff]);
    }
    encode_tlv(&mut body, TAG_OCTET_STRING, value);
    encode_tlv(out, TAG_SEQUENCE, &body);
}

fn encode_bit_string(out: &mut Vec<u8>, unused_bits: u8, bytes: &[u8]) {
    let mut buf = Vec::with_capacity(bytes.len() + 1);
    buf.push(unused_bits);
    buf.extend_from_slice(bytes);
    encode_tlv(out, TAG_BIT_STRING, &buf);
}

fn encode_tlv(out: &mut Vec<u8>, tag: u8, value: &[u8]) {
    out.push(tag);
    encode_der_length(out, value.len());
    out.extend_from_slice(value);
}

fn encode_der_length(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= 0xff_ffff {
        out.push(0x83);
        let b = (len as u32).to_be_bytes();
        out.extend_from_slice(&b[1..]);
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

fn encode_der_time(out: &mut Vec<u8>, unix_secs: i64) -> Result<(), EgressProxyError> {
    let (year, month, day, hour, min, sec) = unix_secs_to_utc(unix_secs);
    if (2000..=2049).contains(&year) {
        let s = format!(
            "{:02}{:02}{:02}{:02}{:02}{:02}Z",
            year % 100,
            month,
            day,
            hour,
            min,
            sec
        );
        encode_tlv(out, TAG_UTC_TIME, s.as_bytes());
        Ok(())
    } else if (0..=9999).contains(&year) {
        let s = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}Z",
            year, month, day, hour, min, sec
        );
        encode_tlv(out, TAG_GENERALIZED_TIME, s.as_bytes());
        Ok(())
    } else {
        Err(EgressProxyError::Crypto(format!(
            "certificate timestamp year out of range: {year}"
        )))
    }
}

/// Converts Unix seconds to `(year, month 1..=12, day 1..=31, hour, min, sec)` in UTC.
/// Uses Howard Hinnant's civil-from-days algorithm.
pub(crate) fn unix_secs_to_utc(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, min, sec)
}

#[cfg(test)]
#[path = "cert_test.rs"]
mod tests;
