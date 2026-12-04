//! AWS Instance Identity Document (IID) attestor and BER/DER CMS/PKCS#7 verifier.

use std::collections::HashSet;
use std::sync::Arc;

use ring::signature::{ED25519, Ed25519KeyPair, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use rvisor_common::json::{as_object, parse_str as parse_json_str, req_str};

use crate::identity::{SvidId, SvidRole, validate_segment, validate_trust_domain};
use crate::x509::parse_rfc3339_utc;

use super::{AttestationError, ClockFn, NodeAttestor, system_clock};

const AWS_IID_ENVELOPE_VERSION: u8 = 1;
const MAX_AWS_IID_DOC_LEN: usize = 16 * 1024;
pub(super) const MAX_AWS_IID_SIG_LEN: usize = 4096;

/// Configured public key verifying AWS Instance Identity Document signatures.
#[derive(Debug, Clone)]
pub enum AwsIidTrustKey {
    /// 32-byte raw Ed25519 public key (convenient for deterministic unit/integration tests).
    Ed25519([u8; 32]),
    /// DER-encoded RSAPublicKey (PKCS#1) verified with RSA-PKCS1-SHA256.
    RsaPkcs1Sha256(Vec<u8>),
}

/// Wire envelope carrying an AWS Instance Identity Document JSON payload and its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsIidEvidence {
    /// Raw UTF-8 JSON bytes of the AWS Instance Identity Document.
    pub document_json: Vec<u8>,
    /// Raw cryptographic signature over `document_json`.
    pub signature: Vec<u8>,
}

impl AwsIidEvidence {
    /// Signs an AWS IID JSON document with an Ed25519 keypair (for deterministic testing).
    pub fn sign_ed25519(document_json: impl Into<Vec<u8>>, key: &Ed25519KeyPair) -> Self {
        let document_json = document_json.into();
        let sig = key.sign(&document_json);
        Self {
            document_json,
            signature: sig.as_ref().to_vec(),
        }
    }

    /// Encodes the IID document + signature envelope into a compact binary wire blob.
    pub fn encode(&self) -> Result<Vec<u8>, AttestationError> {
        if self.document_json.is_empty() || self.document_json.len() > MAX_AWS_IID_DOC_LEN {
            return Err(AttestationError::InvalidEvidence(
                "AWS IID document length out of bounds".into(),
            ));
        }
        if self.signature.is_empty() || self.signature.len() > MAX_AWS_IID_SIG_LEN {
            return Err(AttestationError::InvalidEvidence(
                "AWS IID signature length out of bounds".into(),
            ));
        }
        let mut out =
            Vec::with_capacity(1 + 4 + self.document_json.len() + 2 + self.signature.len());
        out.push(AWS_IID_ENVELOPE_VERSION);
        out.extend_from_slice(&(self.document_json.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.document_json);
        out.extend_from_slice(&(self.signature.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.signature);
        Ok(out)
    }

    /// Decodes a binary AWS IID evidence envelope.
    pub fn decode(bytes: &[u8]) -> Result<Self, AttestationError> {
        if bytes.len() < 1 + 4 + 2 {
            return Err(AttestationError::InvalidEvidence(
                "AWS IID envelope truncated".into(),
            ));
        }
        if bytes[0] != AWS_IID_ENVELOPE_VERSION {
            return Err(AttestationError::InvalidEvidence(format!(
                "unsupported AWS IID envelope version {}",
                bytes[0]
            )));
        }
        let doc_len = u32::from_le_bytes(bytes[1..5].try_into().expect("len checked")) as usize;
        if doc_len == 0 || doc_len > MAX_AWS_IID_DOC_LEN || 5 + doc_len + 2 > bytes.len() {
            return Err(AttestationError::InvalidEvidence(
                "AWS IID document length invalid".into(),
            ));
        }
        let doc_end = 5 + doc_len;
        let sig_len =
            u16::from_le_bytes(bytes[doc_end..doc_end + 2].try_into().expect("len checked"))
                as usize;
        if sig_len == 0 || sig_len > MAX_AWS_IID_SIG_LEN || doc_end + 2 + sig_len != bytes.len() {
            return Err(AttestationError::InvalidEvidence(
                "AWS IID signature length invalid".into(),
            ));
        }
        Ok(Self {
            document_json: bytes[5..doc_end].to_vec(),
            signature: bytes[doc_end + 2..].to_vec(),
        })
    }
}

/// Configuration for [`AwsIidAttestor`].
#[derive(Debug, Clone)]
pub struct AwsIidConfig {
    /// Target SPIFFE trust domain for attested AWS workers.
    pub trust_domain: String,
    /// Public key used to verify the IID signature.
    pub trust_key: AwsIidTrustKey,
    /// Allowed AWS regions (for example, `["us-west-2"]`).
    pub allowed_regions: HashSet<String>,
    /// Allowed 12-digit AWS account IDs.
    pub allowed_account_ids: HashSet<String>,
    /// Maximum allowed age of `pendingTime` relative to current time (seconds).
    pub max_document_age_secs: i64,
    /// Allowed future clock skew for `pendingTime` (seconds).
    pub max_future_skew_secs: i64,
}

/// AWS Instance Identity Document (IID) node attestor.
///
/// Verifies the cryptographic signature over the IID JSON document and enforces
/// region, account ID allowlist, valid instance ID, and `pendingTime` freshness,
/// returning `spiffe://<trust_domain>/region/<region>/worker/<instance_id>`.
pub struct AwsIidAttestor {
    config: AwsIidConfig,
    clock: ClockFn,
}

impl AwsIidAttestor {
    /// Creates a new [`AwsIidAttestor`] validating configuration invariants.
    pub fn new(config: AwsIidConfig) -> Result<Self, AttestationError> {
        validate_trust_domain(&config.trust_domain)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;
        if config.allowed_regions.is_empty() || config.allowed_account_ids.is_empty() {
            return Err(AttestationError::Unconfigured);
        }
        Ok(Self {
            config,
            clock: system_clock(),
        })
    }

    /// Overrides the clock used for `pendingTime` freshness checks (for deterministic tests).
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn verify_signature(&self, document: &[u8], signature: &[u8]) -> Result<(), AttestationError> {
        match &self.config.trust_key {
            AwsIidTrustKey::Ed25519(pk) => UnparsedPublicKey::new(&ED25519, pk)
                .verify(document, signature)
                .map_err(|_| {
                    AttestationError::InvalidEvidence("AWS IID Ed25519 signature invalid".into())
                }),
            AwsIidTrustKey::RsaPkcs1Sha256(pk_der) => {
                if signature.first() == Some(&0x30) {
                    match cms::verify_cms_signed_data_rsa_sha256(pk_der, document, signature) {
                        Ok(()) => Ok(()),
                        Err(cms_err) => {
                            // Fall back to direct raw RSA-SHA256 verification in case a raw
                            // PKCS#1 signature happens to begin with 0x30 (1/256 probability).
                            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pk_der)
                                .verify(document, signature)
                                .map_err(|_| cms_err)
                        }
                    }
                } else {
                    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pk_der)
                        .verify(document, signature)
                        .map_err(|_| {
                            AttestationError::InvalidEvidence(
                                "AWS IID RSA-SHA256 signature invalid".into(),
                            )
                        })
                }
            }
        }
    }
}

impl NodeAttestor for AwsIidAttestor {
    fn provider(&self) -> &str {
        "aws"
    }

    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        let envelope = AwsIidEvidence::decode(evidence)?;
        self.verify_signature(&envelope.document_json, &envelope.signature)?;

        let json_str = std::str::from_utf8(&envelope.document_json).map_err(|_| {
            AttestationError::InvalidEvidence("AWS IID document is not UTF-8".into())
        })?;
        let doc_val = parse_json_str(json_str, MAX_AWS_IID_DOC_LEN)
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID document: {e}")))?;
        crate::gcp_attest::reject_duplicate_json_keys(json_str)
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID document: {e}")))?;
        let doc = as_object(&doc_val).map_err(|_| {
            AttestationError::InvalidEvidence("AWS IID document must be a JSON object".into())
        })?;

        let region = req_str(doc, "region")
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID {e}")))?;
        let account_id = req_str(doc, "accountId")
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID {e}")))?;
        let instance_id = req_str(doc, "instanceId")
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID {e}")))?;
        let pending_time = req_str(doc, "pendingTime")
            .map_err(|e| AttestationError::InvalidEvidence(format!("AWS IID {e}")))?;

        if !self.config.allowed_regions.contains(region) {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS region {region:?} is not allowed"
            )));
        }
        if !self.config.allowed_account_ids.contains(account_id) {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS accountId {account_id:?} is not in allowlist"
            )));
        }
        if !instance_id.starts_with("i-") || validate_segment(instance_id).is_err() {
            return Err(AttestationError::InvalidEvidence(format!(
                "invalid AWS instanceId {instance_id:?}"
            )));
        }

        let pending_unix = parse_rfc3339_utc(pending_time).map_err(|e| {
            AttestationError::InvalidEvidence(format!("invalid AWS pendingTime: {e}"))
        })?;
        let now = (self.clock)();
        let age = now.saturating_sub(pending_unix);
        if age > self.config.max_document_age_secs {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS IID document too old ({age}s > {}s)",
                self.config.max_document_age_secs
            )));
        }
        if age < -self.config.max_future_skew_secs {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS IID pendingTime is too far in the future ({}s)",
                age.saturating_neg()
            )));
        }

        let role = SvidRole::worker(region.to_owned(), instance_id.to_owned());
        SvidId::from_role(&self.config.trust_domain, &role)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))
    }
}

// ============================================================================
// Minimal ASN.1 BER/DER CMS/PKCS#7 SignedData Verifier (RFC 5652)
// ============================================================================

mod cms {
    use ring::digest::{SHA256, digest};
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    use super::{AttestationError, MAX_AWS_IID_SIG_LEN};

    fn ct_eq_32(a: &[u8], b: &[u8]) -> bool {
        if a.len() != 32 || b.len() != 32 {
            return false;
        }
        let mut diff = 0u8;
        for i in 0..32 {
            diff |= a[i] ^ b[i];
        }
        diff == 0
    }

    const MAX_BER_DEPTH: usize = 16;

    // ASN.1 BER/DER tags
    const TAG_INTEGER: u8 = 0x02;
    const TAG_OCTET_STRING: u8 = 0x04;
    const TAG_NULL: u8 = 0x05;
    const TAG_OID: u8 = 0x06;
    const TAG_OCTET_STRING_CONSTRUCTED: u8 = 0x24;
    const TAG_SEQUENCE: u8 = 0x30;
    const TAG_SET: u8 = 0x31;
    const TAG_CONTEXT_PRIMITIVE_0: u8 = 0x80;
    const TAG_CONTEXT_CONSTRUCTED_0: u8 = 0xa0;
    const TAG_CONTEXT_CONSTRUCTED_1: u8 = 0xa1;

    // OID value bytes (without tag/length)
    // 1.2.840.113549.1.7.1 (pkcs7-data)
    const OID_PKCS7_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
    // 1.2.840.113549.1.7.2 (pkcs7-signedData)
    const OID_PKCS7_SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
    // 2.16.840.1.101.3.4.2.1 (sha256)
    const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    // 1.2.840.113549.1.9.3 (contentType)
    const OID_ATTR_CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
    // 1.2.840.113549.1.9.4 (messageDigest)
    const OID_ATTR_MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
    // 1.2.840.113549.1.1.1 (rsaEncryption)
    const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    // 1.2.840.113549.1.1.11 (sha256WithRSAEncryption)
    const OID_SHA256_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];

    fn cms_err(msg: impl Into<String>) -> AttestationError {
        AttestationError::InvalidEvidence(format!("AWS IID CMS SignedData: {}", msg.into()))
    }

    struct BerTlv<'a> {
        tag: u8,
        value: &'a [u8],
    }

    struct BerReader<'a> {
        input: &'a [u8],
        pos: usize,
        depth: usize,
    }

    impl<'a> BerReader<'a> {
        fn new(input: &'a [u8], depth: usize) -> Result<Self, AttestationError> {
            if depth > MAX_BER_DEPTH {
                return Err(cms_err("ASN.1 nesting depth exceeded"));
            }
            Ok(Self {
                input,
                pos: 0,
                depth,
            })
        }

        fn is_empty(&self) -> bool {
            self.pos >= self.input.len()
        }

        fn peek_tag(&self) -> Option<u8> {
            self.input.get(self.pos).copied()
        }

        fn read_any(&mut self) -> Result<BerTlv<'a>, AttestationError> {
            read_tlv(self.input, &mut self.pos, self.depth)
        }

        fn read_expected(&mut self, expected_tag: u8) -> Result<BerTlv<'a>, AttestationError> {
            let tlv = self.read_any()?;
            if tlv.tag != expected_tag {
                return Err(cms_err(format!(
                    "expected ASN.1 tag 0x{expected_tag:02x}, got 0x{:02x}",
                    tlv.tag
                )));
            }
            Ok(tlv)
        }

        fn child(&self, slice: &'a [u8]) -> Result<BerReader<'a>, AttestationError> {
            BerReader::new(slice, self.depth + 1)
        }
    }

    /// Reads one BER/DER TLV from `input` starting at `*pos`, supporting both definite
    /// and indefinite (`0x80 ... 0x00 0x00`) constructed encodings.
    fn read_tlv<'a>(
        input: &'a [u8],
        pos: &mut usize,
        depth: usize,
    ) -> Result<BerTlv<'a>, AttestationError> {
        if depth > MAX_BER_DEPTH {
            return Err(cms_err("ASN.1 nesting depth exceeded"));
        }
        let first_tag = *input
            .get(*pos)
            .ok_or_else(|| cms_err("unexpected EOF reading ASN.1 tag"))?;
        if first_tag == 0x00 {
            return Err(cms_err("unexpected EOC tag 0x00"));
        }
        *pos += 1;

        // Handle high-tag-number form (multi-byte tag) cleanly so unknown optional
        // elements (e.g., certificates/CRLs/unsignedAttrs) can be skipped without failing.
        if (first_tag & 0x1f) == 0x1f {
            let mut extra = 0usize;
            loop {
                let b = *input
                    .get(*pos)
                    .ok_or_else(|| cms_err("unexpected EOF in multi-byte ASN.1 tag"))?;
                *pos += 1;
                extra += 1;
                if extra > 4 {
                    return Err(cms_err("multi-byte ASN.1 tag too long"));
                }
                if (b & 0x80) == 0 {
                    break;
                }
            }
        }

        let len_byte = *input
            .get(*pos)
            .ok_or_else(|| cms_err("unexpected EOF reading ASN.1 length"))?;
        *pos += 1;

        if len_byte == 0x80 {
            // Indefinite length: only permitted for constructed encodings (bit 5 set).
            if (first_tag & 0x20) == 0 {
                return Err(cms_err(
                    "indefinite length not allowed on primitive ASN.1 type",
                ));
            }
            let val_start = *pos;
            loop {
                if *pos + 2 > input.len() {
                    return Err(cms_err("unterminated indefinite-length ASN.1 container"));
                }
                if input[*pos] == 0x00 && input[*pos + 1] == 0x00 {
                    let value = &input[val_start..*pos];
                    *pos += 2;
                    return Ok(BerTlv {
                        tag: first_tag,
                        value,
                    });
                }
                let _ = read_tlv(input, pos, depth + 1)?;
            }
        } else if len_byte < 0x80 {
            let len = len_byte as usize;
            let end = pos
                .checked_add(len)
                .ok_or_else(|| cms_err("ASN.1 length overflow"))?;
            if end > input.len() {
                return Err(cms_err("truncated ASN.1 value"));
            }
            let value = &input[*pos..end];
            *pos = end;
            Ok(BerTlv {
                tag: first_tag,
                value,
            })
        } else {
            let num_bytes = (len_byte & 0x7f) as usize;
            if num_bytes == 0 || num_bytes > 4 {
                return Err(cms_err("invalid ASN.1 long-form length"));
            }
            if *pos + num_bytes > input.len() {
                return Err(cms_err("truncated ASN.1 long-form length"));
            }
            let mut len = 0usize;
            for &b in &input[*pos..*pos + num_bytes] {
                len = (len << 8) | (b as usize);
            }
            *pos += num_bytes;
            let end = pos
                .checked_add(len)
                .ok_or_else(|| cms_err("ASN.1 length overflow"))?;
            if end > input.len() {
                return Err(cms_err("truncated ASN.1 value"));
            }
            let value = &input[*pos..end];
            *pos = end;
            Ok(BerTlv {
                tag: first_tag,
                value,
            })
        }
    }

    /// Reconstructs an ASN.1 `OCTET STRING` from either a primitive `0x04` or a
    /// constructed `0x24` (definite or indefinite) concatenation of chunks.
    fn collect_octet_string(
        tlv: &BerTlv<'_>,
        depth: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), AttestationError> {
        if depth > MAX_BER_DEPTH {
            return Err(cms_err("OCTET STRING nesting depth exceeded"));
        }
        match tlv.tag {
            TAG_OCTET_STRING => {
                if out.len().saturating_add(tlv.value.len()) > MAX_AWS_IID_SIG_LEN {
                    return Err(cms_err("reconstructed OCTET STRING exceeds size limit"));
                }
                out.extend_from_slice(tlv.value);
                Ok(())
            }
            TAG_OCTET_STRING_CONSTRUCTED => {
                let mut reader = BerReader::new(tlv.value, depth + 1)?;
                while !reader.is_empty() {
                    let chunk = reader.read_any()?;
                    collect_octet_string(&chunk, depth + 1, out)?;
                }
                Ok(())
            }
            other => Err(cms_err(format!(
                "expected OCTET STRING (0x04 or 0x24), got 0x{other:02x}"
            ))),
        }
    }

    fn read_algorithm_oid(alg_bytes: &[u8], depth: usize) -> Result<&[u8], AttestationError> {
        let mut alg = BerReader::new(alg_bytes, depth)?;
        let oid = alg.read_expected(TAG_OID)?.value;
        if !alg.is_empty() {
            let param = alg.read_expected(TAG_NULL)?;
            if !param.value.is_empty() || !alg.is_empty() {
                return Err(cms_err("unexpected AlgorithmIdentifier parameters"));
            }
        }
        Ok(oid)
    }

    fn push_der_length(len: usize, out: &mut Vec<u8>) {
        if len < 0x80 {
            out.push(len as u8);
        } else if len <= 0xff {
            out.push(0x81);
            out.push(len as u8);
        } else if len <= 0xffff {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        } else if len <= 0x00ff_ffff {
            out.push(0x83);
            out.push((len >> 16) as u8);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        } else {
            out.push(0x84);
            out.push((len >> 24) as u8);
            out.push((len >> 16) as u8);
            out.push((len >> 8) as u8);
            out.push(len as u8);
        }
    }

    /// Verifies an AWS EC2 BER/DER CMS/PKCS#7 `SignedData` signature over `document`
    /// using the DER-encoded PKCS#1 `RSAPublicKey` in `pk_der`.
    pub(super) fn verify_cms_signed_data_rsa_sha256(
        pk_der: &[u8],
        document: &[u8],
        cms_bytes: &[u8],
    ) -> Result<(), AttestationError> {
        let mut outer = BerReader::new(cms_bytes, 0)?;
        let ci_tlv = outer.read_expected(TAG_SEQUENCE)?;
        if !outer.is_empty() {
            return Err(cms_err("trailing bytes after ContentInfo"));
        }

        // ContentInfo ::= SEQUENCE { contentType OID, content [0] EXPLICIT ANY }
        let mut ci = outer.child(ci_tlv.value)?;
        let content_type = ci.read_expected(TAG_OID)?.value;
        if content_type != OID_PKCS7_SIGNED_DATA {
            return Err(cms_err("ContentInfo contentType is not pkcs7-signedData"));
        }
        let content_wrap = ci.read_expected(TAG_CONTEXT_CONSTRUCTED_0)?;
        if !ci.is_empty() {
            return Err(cms_err("trailing bytes in ContentInfo"));
        }

        // [0] EXPLICIT SignedData
        let mut cw = ci.child(content_wrap.value)?;
        let sd_tlv = cw.read_expected(TAG_SEQUENCE)?;
        if !cw.is_empty() {
            return Err(cms_err("trailing bytes in ContentInfo.content"));
        }

        // SignedData ::= SEQUENCE {
        //   version CMSVersion,
        //   digestAlgorithms DigestAlgorithmIdentifiers,
        //   encapContentInfo EncapsulatedContentInfo,
        //   certificates [0] IMPLICIT CertificateSet OPTIONAL,
        //   crls [1] IMPLICIT RevocationInfoChoices OPTIONAL,
        //   signerInfos SignerInfos
        // }
        let mut sd = cw.child(sd_tlv.value)?;
        let version = sd.read_expected(TAG_INTEGER)?;
        if version.value.is_empty() {
            return Err(cms_err("empty SignedData version"));
        }

        // digestAlgorithms: SET OF AlgorithmIdentifier
        let digest_algs_tlv = sd.read_expected(TAG_SET)?;
        let mut digest_algs = sd.child(digest_algs_tlv.value)?;
        while !digest_algs.is_empty() {
            let _ = digest_algs.read_expected(TAG_SEQUENCE)?;
        }

        // encapContentInfo: SEQUENCE { eContentType OID, eContent [0] EXPLICIT OCTET STRING OPTIONAL }
        let eci_tlv = sd.read_expected(TAG_SEQUENCE)?;
        let mut eci = sd.child(eci_tlv.value)?;
        let e_content_type = eci.read_expected(TAG_OID)?.value;
        if e_content_type != OID_PKCS7_DATA {
            return Err(cms_err("encapContentInfo eContentType is not pkcs7-data"));
        }
        if !eci.is_empty() {
            let econtent_wrap = eci.read_expected(TAG_CONTEXT_CONSTRUCTED_0)?;
            if !eci.is_empty() {
                return Err(cms_err("trailing bytes in encapContentInfo"));
            }
            let mut ecw = eci.child(econtent_wrap.value)?;
            let econtent_tlv = ecw.read_any()?;
            if !ecw.is_empty() {
                return Err(cms_err("trailing bytes in encapContentInfo.eContent"));
            }
            let mut attached_doc = Vec::new();
            collect_octet_string(&econtent_tlv, ecw.depth, &mut attached_doc)?;
            if attached_doc.as_slice() != document {
                return Err(cms_err(
                    "attached eContent does not match AWS IID document_json",
                ));
            }
        }

        // Optional certificates [0] IMPLICIT
        if sd.peek_tag() == Some(TAG_CONTEXT_CONSTRUCTED_0) {
            let _ = sd.read_expected(TAG_CONTEXT_CONSTRUCTED_0)?;
        }
        // Optional crls [1] IMPLICIT
        if sd.peek_tag() == Some(TAG_CONTEXT_CONSTRUCTED_1) {
            let _ = sd.read_expected(TAG_CONTEXT_CONSTRUCTED_1)?;
        }

        // signerInfos: SET OF SignerInfo
        let signer_infos_tlv = sd.read_expected(TAG_SET)?;
        if !sd.is_empty() {
            return Err(cms_err("trailing bytes in SignedData"));
        }

        let mut signer_infos = sd.child(signer_infos_tlv.value)?;
        if signer_infos.is_empty() {
            return Err(cms_err("SignedData contains no SignerInfo entries"));
        }

        let doc_hash = digest(&SHA256, document);
        let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pk_der);
        let mut last_err: Option<AttestationError> = None;

        while !signer_infos.is_empty() {
            let si_tlv = signer_infos.read_expected(TAG_SEQUENCE)?;
            match verify_signer_info(
                &verifier,
                document,
                doc_hash.as_ref(),
                si_tlv.value,
                signer_infos.depth + 1,
            ) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = Some(err),
            }
        }

        Err(last_err.unwrap_or_else(|| cms_err("no valid SignerInfo verified")))
    }

    fn verify_signer_info(
        verifier: &UnparsedPublicKey<&[u8]>,
        document: &[u8],
        doc_sha256: &[u8],
        si_bytes: &[u8],
        depth: usize,
    ) -> Result<(), AttestationError> {
        let mut si = BerReader::new(si_bytes, depth)?;

        // version: INTEGER
        let version = si.read_expected(TAG_INTEGER)?;
        if version.value.is_empty() {
            return Err(cms_err("empty SignerInfo version"));
        }

        // sid: IssuerAndSerialNumber (SEQUENCE) or subjectKeyIdentifier ([0] IMPLICIT OCTET STRING)
        let sid = si.read_any()?;
        if sid.tag != TAG_SEQUENCE && sid.tag != TAG_CONTEXT_PRIMITIVE_0 {
            return Err(cms_err("invalid SignerIdentifier tag"));
        }

        // digestAlgorithm: AlgorithmIdentifier (must be sha256)
        let digest_alg_tlv = si.read_expected(TAG_SEQUENCE)?;
        let digest_oid = read_algorithm_oid(digest_alg_tlv.value, si.depth + 1)?;
        if digest_oid != OID_SHA256 {
            return Err(cms_err(
                "unsupported SignerInfo digestAlgorithm (expected sha256)",
            ));
        }

        // Optional signedAttrs: [0] IMPLICIT SET OF Attribute
        let signed_attrs_input: Option<Vec<u8>> = if si.peek_tag()
            == Some(TAG_CONTEXT_CONSTRUCTED_0)
        {
            let sa_tlv = si.read_expected(TAG_CONTEXT_CONSTRUCTED_0)?;
            let mut attrs = si.child(sa_tlv.value)?;
            let mut found_content_type: Option<&[u8]> = None;
            let mut found_message_digest: Option<&[u8]> = None;

            while !attrs.is_empty() {
                let attr_tlv = attrs.read_expected(TAG_SEQUENCE)?;
                let mut attr = attrs.child(attr_tlv.value)?;
                let attr_type = attr.read_expected(TAG_OID)?.value;
                let values_tlv = attr.read_expected(TAG_SET)?;
                if !attr.is_empty() {
                    return Err(cms_err("trailing bytes in signedAttrs Attribute"));
                }

                if attr_type == OID_ATTR_CONTENT_TYPE {
                    if found_content_type.is_some() {
                        return Err(cms_err("duplicate contentType signed attribute"));
                    }
                    let mut vals = attr.child(values_tlv.value)?;
                    let oid = vals.read_expected(TAG_OID)?.value;
                    if !vals.is_empty() {
                        return Err(cms_err("contentType attribute must have exactly one value"));
                    }
                    found_content_type = Some(oid);
                } else if attr_type == OID_ATTR_MESSAGE_DIGEST {
                    if found_message_digest.is_some() {
                        return Err(cms_err("duplicate messageDigest signed attribute"));
                    }
                    let mut vals = attr.child(values_tlv.value)?;
                    let md = vals.read_expected(TAG_OCTET_STRING)?.value;
                    if !vals.is_empty() {
                        return Err(cms_err(
                            "messageDigest attribute must have exactly one value",
                        ));
                    }
                    found_message_digest = Some(md);
                }
            }

            if found_content_type != Some(OID_PKCS7_DATA) {
                return Err(cms_err(
                    "signedAttrs missing or invalid contentType (expected pkcs7-data)",
                ));
            }
            let Some(md) = found_message_digest else {
                return Err(cms_err("signedAttrs missing messageDigest attribute"));
            };
            if !ct_eq_32(md, doc_sha256) {
                return Err(cms_err(
                    "signedAttrs messageDigest does not match SHA-256(document_json)",
                ));
            }

            // RFC 5652 §5.4: replace outer [0] IMPLICIT (0xA0) with EXPLICIT SET OF (0x31)
            // and definite DER length over the signedAttrs content bytes.
            let mut der_set = Vec::with_capacity(1 + 4 + sa_tlv.value.len());
            der_set.push(TAG_SET);
            push_der_length(sa_tlv.value.len(), &mut der_set);
            der_set.extend_from_slice(sa_tlv.value);
            Some(der_set)
        } else {
            None
        };

        // signatureAlgorithm: AlgorithmIdentifier (sha256WithRSAEncryption or rsaEncryption)
        let sig_alg_tlv = si.read_expected(TAG_SEQUENCE)?;
        let sig_oid = read_algorithm_oid(sig_alg_tlv.value, si.depth + 1)?;
        if sig_oid != OID_SHA256_WITH_RSA && sig_oid != OID_RSA_ENCRYPTION {
            return Err(cms_err(
                "unsupported SignerInfo signatureAlgorithm (expected RSA-SHA256)",
            ));
        }

        // signature: OCTET STRING (encryptedDigest)
        let sig_tlv = si.read_any()?;
        let mut sig_bytes = Vec::new();
        collect_octet_string(&sig_tlv, si.depth, &mut sig_bytes)?;

        // Optional unsignedAttrs: [1] IMPLICIT
        if si.peek_tag() == Some(TAG_CONTEXT_CONSTRUCTED_1) {
            let _ = si.read_expected(TAG_CONTEXT_CONSTRUCTED_1)?;
        }
        if !si.is_empty() {
            return Err(cms_err("trailing bytes in SignerInfo"));
        }

        let message = signed_attrs_input.as_deref().unwrap_or(document);
        verifier
            .verify(message, &sig_bytes)
            .map_err(|_| cms_err("RSA-SHA256 signature verification failed"))
    }
}
