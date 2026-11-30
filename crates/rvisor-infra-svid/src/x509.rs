//! Minimal, zero-`unsafe` RFC 5280 X.509 v3 DER encoder and parser for Ed25519
//! SPIFFE X.509-SVID certificates.

use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};

use crate::identity::{SvidError, SvidId};

// DER tags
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
const TAG_SAN_URI: u8 = 0x86; // [6] IMPLICIT IA5String (uniformResourceIdentifier)

// OID value bytes (without tag/length)
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70]; // 1.3.101.112
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03]; // 2.5.4.3
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f]; // 2.5.29.15
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11]; // 2.5.29.17
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13]; // 2.5.29.19
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25]; // 2.5.29.37
const OID_EKU_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]; // 1.3.6.1.5.5.7.3.1
const OID_EKU_CLIENT_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]; // 1.3.6.1.5.5.7.3.2

/// Parameters for issuing an Ed25519 X.509 v3 certificate.
pub(crate) struct CertParams<'a> {
    pub serial: &'a [u8],
    pub issuer_cn: &'a str,
    pub subject_cn: &'a str,
    pub not_before_unix_secs: i64,
    pub not_after_unix_secs: i64,
    pub subject_public_key: &'a [u8; 32],
    pub is_ca: bool,
    pub path_len_constraint: Option<u32>,
    pub spiffe_uri: Option<&'a str>,
}

/// Parsed fields of an Ed25519 X.509 v3 certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCert {
    /// Complete DER-encoded certificate bytes.
    pub raw_der: Vec<u8>,
    /// Raw DER-encoded `TBSCertificate` bytes covered by the signature.
    pub tbs_der: Vec<u8>,
    /// Positive certificate serial number bytes (normalized).
    pub serial: Vec<u8>,
    /// Raw DER-encoded issuer `Name`.
    pub issuer_der: Vec<u8>,
    /// Raw DER-encoded subject `Name`.
    pub subject_der: Vec<u8>,
    /// Validity `notBefore` timestamp as UTC Unix seconds.
    pub not_before_unix_secs: i64,
    /// Validity `notAfter` timestamp as UTC Unix seconds.
    pub not_after_unix_secs: i64,
    /// 32-byte raw Ed25519 subject public key.
    pub public_key: [u8; 32],
    /// 64-byte raw Ed25519 signature over `tbs_der`.
    pub signature: [u8; 64],
    /// Whether `BasicConstraints.cA` is true.
    pub is_ca: bool,
    /// Optional `BasicConstraints.pathLenConstraint`.
    pub path_len_constraint: Option<u32>,
    /// All URI Subject Alternative Name entries.
    pub uri_sans: Vec<String>,
}

impl ParsedCert {
    /// Parses a DER-encoded Ed25519 X.509 v3 certificate.
    pub fn from_der(der: &[u8]) -> Result<Self, SvidError> {
        let mut outer = DerReader::new(der);
        let mut cert_seq = outer.read_tlv(TAG_SEQUENCE)?;
        if !outer.is_empty() {
            return Err(SvidError::X509(
                "trailing bytes after Certificate SEQUENCE".into(),
            ));
        }

        // 1. tbsCertificate (capture raw DER including tag + length + value)
        let tbs_start = cert_seq.pos;
        let mut tbs = cert_seq.read_tlv(TAG_SEQUENCE)?;
        let tbs_der = cert_seq.slice[tbs_start..cert_seq.pos].to_vec();

        // 2. signatureAlgorithm (must be Ed25519)
        let mut sig_alg = cert_seq.read_tlv(TAG_SEQUENCE)?;
        let sig_alg_oid = sig_alg.read_tlv_bytes(TAG_OID)?;
        if sig_alg_oid != OID_ED25519 || !sig_alg.is_empty() {
            return Err(SvidError::X509(
                "unsupported certificate signatureAlgorithm (expected Ed25519)".into(),
            ));
        }

        // 3. signatureValue (BIT STRING, 0 unused bits, 64 bytes)
        let sig_bits = cert_seq.read_bit_string()?;
        if sig_bits.len() != 64 {
            return Err(SvidError::X509(format!(
                "invalid Ed25519 signature length: {}",
                sig_bits.len()
            )));
        }
        let mut signature = [0u8; 64];
        signature.copy_from_slice(sig_bits);

        if !cert_seq.is_empty() {
            return Err(SvidError::X509(
                "trailing bytes inside Certificate SEQUENCE".into(),
            ));
        }

        // Parse TBSCertificate:
        // [0] EXPLICIT Version (v3 = 2)
        let mut ver_wrap = tbs.read_tlv(TAG_CONTEXT_EXPLICIT_0)?;
        let ver_bytes = ver_wrap.read_tlv_bytes(TAG_INTEGER)?;
        if ver_bytes != [2] || !ver_wrap.is_empty() {
            return Err(SvidError::X509("certificate must be X.509 v3".into()));
        }

        // serialNumber
        let serial_raw = tbs.read_tlv_bytes(TAG_INTEGER)?;
        if serial_raw.is_empty() {
            return Err(SvidError::X509("empty serialNumber".into()));
        }
        let serial = strip_leading_zero(serial_raw).to_vec();

        // signature AlgorithmIdentifier (must match outer Ed25519)
        let mut tbs_sig_alg = tbs.read_tlv(TAG_SEQUENCE)?;
        let tbs_sig_oid = tbs_sig_alg.read_tlv_bytes(TAG_OID)?;
        if tbs_sig_oid != OID_ED25519 || !tbs_sig_alg.is_empty() {
            return Err(SvidError::X509(
                "unsupported TBSCertificate signature algorithm (expected Ed25519)".into(),
            ));
        }

        // issuer Name (capture raw DER)
        let issuer_start = tbs.pos;
        let _ = tbs.read_tlv(TAG_SEQUENCE)?;
        let issuer_der = tbs.slice[issuer_start..tbs.pos].to_vec();

        // validity SEQUENCE { notBefore, notAfter }
        let mut validity = tbs.read_tlv(TAG_SEQUENCE)?;
        let not_before_unix_secs = read_der_time(&mut validity)?;
        let not_after_unix_secs = read_der_time(&mut validity)?;
        if !validity.is_empty() {
            return Err(SvidError::X509("trailing bytes in Validity".into()));
        }

        // subject Name (capture raw DER)
        let subject_start = tbs.pos;
        let _ = tbs.read_tlv(TAG_SEQUENCE)?;
        let subject_der = tbs.slice[subject_start..tbs.pos].to_vec();

        // subjectPublicKeyInfo
        let mut spki = tbs.read_tlv(TAG_SEQUENCE)?;
        let mut spki_alg = spki.read_tlv(TAG_SEQUENCE)?;
        let spki_oid = spki_alg.read_tlv_bytes(TAG_OID)?;
        if spki_oid != OID_ED25519 || !spki_alg.is_empty() {
            return Err(SvidError::X509(
                "unsupported subjectPublicKeyInfo algorithm (expected Ed25519)".into(),
            ));
        }
        let pk_bits = spki.read_bit_string()?;
        if pk_bits.len() != 32 || !spki.is_empty() {
            return Err(SvidError::X509("invalid Ed25519 subject public key".into()));
        }
        let mut public_key = [0u8; 32];
        public_key.copy_from_slice(pk_bits);

        // Optional issuerUniqueID [1], subjectUniqueID [2], and extensions [3]
        let mut is_ca = false;
        let mut path_len_constraint = None;
        let mut uri_sans = Vec::new();

        while !tbs.is_empty() {
            let tag = tbs.peek_tag()?;
            match tag {
                TAG_CONTEXT_EXPLICIT_3 => {
                    let mut ext_wrap = tbs.read_tlv(TAG_CONTEXT_EXPLICIT_3)?;
                    let mut exts = ext_wrap.read_tlv(TAG_SEQUENCE)?;
                    while !exts.is_empty() {
                        let mut ext = exts.read_tlv(TAG_SEQUENCE)?;
                        let oid = ext.read_tlv_bytes(TAG_OID)?;
                        if ext.peek_tag().ok() == Some(TAG_BOOLEAN) {
                            let _ = ext.read_tlv_bytes(TAG_BOOLEAN)?;
                        }
                        let val_bytes = ext.read_tlv_bytes(TAG_OCTET_STRING)?;
                        if !ext.is_empty() {
                            return Err(SvidError::X509("trailing bytes in Extension".into()));
                        }
                        if oid == OID_BASIC_CONSTRAINTS {
                            let (ca, path_len) = parse_basic_constraints(val_bytes)?;
                            is_ca = ca;
                            path_len_constraint = path_len;
                        } else if oid == OID_SUBJECT_ALT_NAME {
                            parse_san_uris(val_bytes, &mut uri_sans)?;
                        }
                    }
                    if !ext_wrap.is_empty() {
                        return Err(SvidError::X509("trailing bytes in Extensions".into()));
                    }
                }
                0x81 | 0x82 | 0xa1 | 0xa2 => {
                    let _ = tbs.read_tlv(tag)?;
                }
                other => {
                    return Err(SvidError::X509(format!(
                        "unexpected tag 0x{other:02x} in TBSCertificate"
                    )));
                }
            }
        }

        Ok(Self {
            raw_der: der.to_vec(),
            tbs_der,
            serial,
            issuer_der,
            subject_der,
            not_before_unix_secs,
            not_after_unix_secs,
            public_key,
            signature,
            is_ca,
            path_len_constraint,
            uri_sans,
        })
    }

    /// Returns `true` if `now_unix_secs` falls within `[not_before, not_after]`.
    pub fn is_valid_at(&self, now_unix_secs: i64) -> bool {
        now_unix_secs >= self.not_before_unix_secs && now_unix_secs <= self.not_after_unix_secs
    }

    /// Verifies this certificate's Ed25519 signature using `issuer_public_key`.
    pub fn verify_signature_by(&self, issuer_public_key: &[u8; 32]) -> Result<(), SvidError> {
        let pk = UnparsedPublicKey::new(&ED25519, issuer_public_key);
        pk.verify(&self.tbs_der, &self.signature).map_err(|_| {
            SvidError::TrustVerification("Ed25519 certificate signature invalid".into())
        })
    }

    /// Extracts the single SPIFFE workload identity from this certificate's URI SANs.
    ///
    /// Per the SPIFFE X.509-SVID specification, a leaf SVID must carry exactly one URI SAN
    /// and it must be a valid `spiffe://<trust_domain>/<path>` URI.
    pub fn spiffe_id(&self) -> Result<SvidId, SvidError> {
        if self.uri_sans.len() != 1 {
            return Err(SvidError::TrustVerification(format!(
                "expected exactly 1 URI SAN in X.509-SVID, found {}",
                self.uri_sans.len()
            )));
        }
        SvidId::parse_spiffe_uri(&self.uri_sans[0])
    }
}

/// Builds and signs a DER-encoded RFC 5280 X.509 v3 certificate with Ed25519.
pub(crate) fn issue_ed25519_cert(
    params: &CertParams<'_>,
    issuer_key: &Ed25519KeyPair,
) -> Result<Vec<u8>, SvidError> {
    let tbs = build_tbs_certificate(params)?;
    let sig = issuer_key.sign(&tbs);
    let mut cert_body = Vec::with_capacity(tbs.len() + 96);
    cert_body.extend_from_slice(&tbs);
    encode_ed25519_alg_id(&mut cert_body);
    encode_bit_string(&mut cert_body, 0, sig.as_ref());
    let mut out = Vec::with_capacity(cert_body.len() + 8);
    encode_tlv(&mut out, TAG_SEQUENCE, &cert_body);
    Ok(out)
}

fn build_tbs_certificate(params: &CertParams<'_>) -> Result<Vec<u8>, SvidError> {
    let mut tbs_body = Vec::with_capacity(384);

    // [0] EXPLICIT Version (v3 = 2)
    let mut ver_int = Vec::with_capacity(4);
    encode_tlv(&mut ver_int, TAG_INTEGER, &[2]);
    encode_tlv(&mut tbs_body, TAG_CONTEXT_EXPLICIT_0, &ver_int);

    // serialNumber
    encode_positive_integer(&mut tbs_body, params.serial)?;

    // signature AlgorithmIdentifier (Ed25519)
    encode_ed25519_alg_id(&mut tbs_body);

    // issuer Name
    encode_cn_name(&mut tbs_body, params.issuer_cn);

    // validity
    let mut validity = Vec::with_capacity(40);
    encode_der_time(&mut validity, params.not_before_unix_secs)?;
    encode_der_time(&mut validity, params.not_after_unix_secs)?;
    encode_tlv(&mut tbs_body, TAG_SEQUENCE, &validity);

    // subject Name
    encode_cn_name(&mut tbs_body, params.subject_cn);

    // subjectPublicKeyInfo
    let mut spki = Vec::with_capacity(48);
    encode_ed25519_alg_id(&mut spki);
    encode_bit_string(&mut spki, 0, params.subject_public_key);
    encode_tlv(&mut tbs_body, TAG_SEQUENCE, &spki);

    // [3] EXPLICIT Extensions
    let mut exts = Vec::with_capacity(192);

    // 1. BasicConstraints (critical = true)
    let mut bc_body = Vec::new();
    if params.is_ca {
        encode_tlv(&mut bc_body, TAG_BOOLEAN, &[0xff]);
        if let Some(path_len) = params.path_len_constraint {
            let bytes = path_len.to_be_bytes();
            let trimmed = strip_leading_zero(&bytes);
            let slice = if trimmed.is_empty() {
                &[0u8][..]
            } else {
                trimmed
            };
            encode_positive_integer(&mut bc_body, slice)?;
        }
    }
    let mut bc_seq = Vec::new();
    encode_tlv(&mut bc_seq, TAG_SEQUENCE, &bc_body);
    encode_extension(&mut exts, OID_BASIC_CONSTRAINTS, true, &bc_seq);

    // 2. KeyUsage (critical = true)
    let mut ku_val = Vec::new();
    if params.is_ca {
        // keyCertSign (bit 5 = 0x04) | cRLSign (bit 6 = 0x02) = 0x06, 1 trailing unused bit
        encode_bit_string(&mut ku_val, 1, &[0x06]);
    } else {
        // digitalSignature (bit 0 = 0x80), 7 trailing unused bits
        encode_bit_string(&mut ku_val, 7, &[0x80]);
    }
    encode_extension(&mut exts, OID_KEY_USAGE, true, &ku_val);

    // 3. ExtendedKeyUsage (leaf only: serverAuth + clientAuth)
    if !params.is_ca {
        let mut eku_body = Vec::new();
        encode_tlv(&mut eku_body, TAG_OID, OID_EKU_SERVER_AUTH);
        encode_tlv(&mut eku_body, TAG_OID, OID_EKU_CLIENT_AUTH);
        let mut eku_seq = Vec::new();
        encode_tlv(&mut eku_seq, TAG_SEQUENCE, &eku_body);
        encode_extension(&mut exts, OID_EXT_KEY_USAGE, false, &eku_seq);
    }

    // 4. SubjectAlternativeName (URI SAN for SPIFFE leaf SVID)
    if let Some(uri) = params.spiffe_uri {
        let mut san_body = Vec::new();
        encode_tlv(&mut san_body, TAG_SAN_URI, uri.as_bytes());
        let mut san_seq = Vec::new();
        encode_tlv(&mut san_seq, TAG_SEQUENCE, &san_body);
        encode_extension(&mut exts, OID_SUBJECT_ALT_NAME, false, &san_seq);
    }

    let mut exts_seq = Vec::with_capacity(exts.len() + 8);
    encode_tlv(&mut exts_seq, TAG_SEQUENCE, &exts);
    encode_tlv(&mut tbs_body, TAG_CONTEXT_EXPLICIT_3, &exts_seq);

    let mut tbs = Vec::with_capacity(tbs_body.len() + 8);
    encode_tlv(&mut tbs, TAG_SEQUENCE, &tbs_body);
    Ok(tbs)
}

fn encode_ed25519_alg_id(out: &mut Vec<u8>) {
    let mut oid = Vec::with_capacity(5);
    encode_tlv(&mut oid, TAG_OID, OID_ED25519);
    encode_tlv(out, TAG_SEQUENCE, &oid);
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

fn encode_extension(out: &mut Vec<u8>, oid: &[u8], critical: bool, value: &[u8]) {
    let mut body = Vec::with_capacity(oid.len() + value.len() + 16);
    encode_tlv(&mut body, TAG_OID, oid);
    if critical {
        encode_tlv(&mut body, TAG_BOOLEAN, &[0xff]);
    }
    encode_tlv(&mut body, TAG_OCTET_STRING, value);
    encode_tlv(out, TAG_SEQUENCE, &body);
}

fn encode_positive_integer(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), SvidError> {
    let trimmed = strip_leading_zero(bytes);
    if trimmed.is_empty() {
        encode_tlv(out, TAG_INTEGER, &[0]);
        return Ok(());
    }
    if trimmed[0] & 0x80 != 0 {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0x00);
        padded.extend_from_slice(trimmed);
        encode_tlv(out, TAG_INTEGER, &padded);
    } else {
        encode_tlv(out, TAG_INTEGER, trimmed);
    }
    Ok(())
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

fn strip_leading_zero(mut bytes: &[u8]) -> &[u8] {
    while bytes.len() > 1 && bytes[0] == 0 {
        bytes = &bytes[1..];
    }
    bytes
}

fn parse_basic_constraints(bytes: &[u8]) -> Result<(bool, Option<u32>), SvidError> {
    let mut reader = DerReader::new(bytes);
    let mut seq = reader.read_tlv(TAG_SEQUENCE)?;
    if !reader.is_empty() {
        return Err(SvidError::X509("trailing bytes in BasicConstraints".into()));
    }
    let mut is_ca = false;
    let mut path_len = None;
    if !seq.is_empty() && seq.peek_tag()? == TAG_BOOLEAN {
        let b = seq.read_tlv_bytes(TAG_BOOLEAN)?;
        if b.len() != 1 {
            return Err(SvidError::X509(
                "invalid BOOLEAN in BasicConstraints".into(),
            ));
        }
        is_ca = b[0] != 0;
    }
    if !seq.is_empty() && seq.peek_tag()? == TAG_INTEGER {
        let int_bytes = seq.read_tlv_bytes(TAG_INTEGER)?;
        let trimmed = strip_leading_zero(int_bytes);
        if trimmed.len() > 4 {
            return Err(SvidError::X509("pathLenConstraint overflow".into()));
        }
        let mut val = 0u32;
        for &b in trimmed {
            val = (val << 8) | u32::from(b);
        }
        path_len = Some(val);
    }
    if !seq.is_empty() {
        return Err(SvidError::X509(
            "unexpected trailing element in BasicConstraints".into(),
        ));
    }
    Ok((is_ca, path_len))
}

fn parse_san_uris(bytes: &[u8], out: &mut Vec<String>) -> Result<(), SvidError> {
    let mut reader = DerReader::new(bytes);
    let mut seq = reader.read_tlv(TAG_SEQUENCE)?;
    if !reader.is_empty() {
        return Err(SvidError::X509("trailing bytes in SAN".into()));
    }
    while !seq.is_empty() {
        let tag = seq.peek_tag()?;
        let val = seq.read_tlv_bytes(tag)?;
        if tag == TAG_SAN_URI {
            let s = std::str::from_utf8(val)
                .map_err(|_| SvidError::X509("URI SAN is not valid UTF-8/IA5String".into()))?;
            out.push(s.to_owned());
        }
    }
    Ok(())
}

// ============================================================================
// DER reader
// ============================================================================

struct DerReader<'a> {
    slice: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    fn new(slice: &'a [u8]) -> Self {
        Self { slice, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.slice.len()
    }

    fn peek_tag(&self) -> Result<u8, SvidError> {
        self.slice
            .get(self.pos)
            .copied()
            .ok_or_else(|| SvidError::X509("unexpected EOF reading DER tag".into()))
    }

    fn read_byte(&mut self) -> Result<u8, SvidError> {
        let b = self.peek_tag()?;
        self.pos += 1;
        Ok(b)
    }

    fn read_length(&mut self) -> Result<usize, SvidError> {
        let first = self.read_byte()?;
        if first < 0x80 {
            return Ok(usize::from(first));
        }
        let num_bytes = usize::from(first & 0x7f);
        if num_bytes == 0 || num_bytes > 4 {
            return Err(SvidError::X509("unsupported DER length encoding".into()));
        }
        let mut len = 0usize;
        for _ in 0..num_bytes {
            let b = self.read_byte()?;
            len = (len << 8) | usize::from(b);
        }
        Ok(len)
    }

    fn read_tlv_bytes(&mut self, expected_tag: u8) -> Result<&'a [u8], SvidError> {
        let tag = self.read_byte()?;
        if tag != expected_tag {
            return Err(SvidError::X509(format!(
                "expected DER tag 0x{expected_tag:02x}, got 0x{tag:02x}"
            )));
        }
        let len = self.read_length()?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SvidError::X509("DER length overflow".into()))?;
        if end > self.slice.len() {
            return Err(SvidError::X509(
                "DER element extends past end of buffer".into(),
            ));
        }
        let out = &self.slice[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn read_tlv(&mut self, expected_tag: u8) -> Result<DerReader<'a>, SvidError> {
        let bytes = self.read_tlv_bytes(expected_tag)?;
        Ok(DerReader::new(bytes))
    }

    fn read_bit_string(&mut self) -> Result<&'a [u8], SvidError> {
        let raw = self.read_tlv_bytes(TAG_BIT_STRING)?;
        if raw.is_empty() || raw[0] != 0 {
            return Err(SvidError::X509(
                "expected byte-aligned BIT STRING with 0 unused bits".into(),
            ));
        }
        Ok(&raw[1..])
    }
}

// ============================================================================
// UTC Time / GeneralizedTime <-> Unix seconds (RFC 5280)
// ============================================================================

fn encode_der_time(out: &mut Vec<u8>, unix_secs: i64) -> Result<(), SvidError> {
    let (year, month, day, hour, min, sec) = unix_secs_to_utc(unix_secs);
    if (1950..=2049).contains(&year) {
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
        Err(SvidError::X509(format!(
            "timestamp year out of range: {year}"
        )))
    }
}

fn read_der_time(reader: &mut DerReader<'_>) -> Result<i64, SvidError> {
    let tag = reader.peek_tag()?;
    match tag {
        TAG_UTC_TIME => {
            let bytes = reader.read_tlv_bytes(TAG_UTC_TIME)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|_| SvidError::X509("invalid UTCTime UTF-8".into()))?;
            if s.len() != 13 || !s.ends_with('Z') {
                return Err(SvidError::X509(format!("malformed UTCTime: {s}")));
            }
            let yy: i64 = parse_2(&s[0..2])?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            let month = parse_2(&s[2..4])? as u32;
            let day = parse_2(&s[4..6])? as u32;
            let hour = parse_2(&s[6..8])? as u32;
            let min = parse_2(&s[8..10])? as u32;
            let sec = parse_2(&s[10..12])? as u32;
            utc_to_unix_secs(year, month, day, hour, min, sec)
        }
        TAG_GENERALIZED_TIME => {
            let bytes = reader.read_tlv_bytes(TAG_GENERALIZED_TIME)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|_| SvidError::X509("invalid GeneralizedTime UTF-8".into()))?;
            if s.len() != 15 || !s.ends_with('Z') {
                return Err(SvidError::X509(format!("malformed GeneralizedTime: {s}")));
            }
            let year: i64 = s[0..4]
                .parse()
                .map_err(|_| SvidError::X509("invalid GeneralizedTime year".into()))?;
            let month = parse_2(&s[4..6])? as u32;
            let day = parse_2(&s[6..8])? as u32;
            let hour = parse_2(&s[8..10])? as u32;
            let min = parse_2(&s[10..12])? as u32;
            let sec = parse_2(&s[12..14])? as u32;
            utc_to_unix_secs(year, month, day, hour, min, sec)
        }
        other => Err(SvidError::X509(format!(
            "expected UTCTime or GeneralizedTime, got tag 0x{other:02x}"
        ))),
    }
}

fn parse_2(s: &str) -> Result<i64, SvidError> {
    s.parse::<i64>()
        .map_err(|_| SvidError::X509(format!("invalid two-digit time component: {s}")))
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
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, min, sec)
}

/// Converts UTC `(year, month, day, hour, min, sec)` to Unix seconds.
/// Uses Howard Hinnant's days-from-civil algorithm.
pub(crate) fn utc_to_unix_secs(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Result<i64, SvidError> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return Err(SvidError::X509(
            "calendar time component out of range".into(),
        ));
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    Ok(days * 86_400 + i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))
}

/// Parses an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ` with optional fractional seconds)
/// into Unix seconds.
pub(crate) fn parse_rfc3339_utc(s: &str) -> Result<i64, SvidError> {
    let s = s
        .strip_suffix('Z')
        .ok_or_else(|| SvidError::X509(format!("expected UTC 'Z' suffix in timestamp: {s}")))?;
    let base = s.split('.').next().unwrap_or(s);
    if base.len() != 19
        || &base[4..5] != "-"
        || &base[7..8] != "-"
        || &base[10..11] != "T"
        || &base[13..14] != ":"
        || &base[16..17] != ":"
    {
        return Err(SvidError::X509(format!(
            "malformed RFC 3339 UTC timestamp: {s}Z"
        )));
    }
    let year: i64 = base[0..4]
        .parse()
        .map_err(|_| SvidError::X509("invalid RFC 3339 year".into()))?;
    let month = parse_2(&base[5..7])? as u32;
    let day = parse_2(&base[8..10])? as u32;
    let hour = parse_2(&base[11..13])? as u32;
    let min = parse_2(&base[14..16])? as u32;
    let sec = parse_2(&base[17..19])? as u32;
    utc_to_unix_secs(year, month, day, hour, min, sec)
}
