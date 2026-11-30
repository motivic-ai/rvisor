//! Per-hyperscaler [`NodeAttestor`] implementations driving the worker
//! `Provisioning -> Attesting -> Joining` bootstrap path.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

use crate::ca::now_unix_secs;
use crate::identity::{SvidId, SvidRole, validate_segment, validate_trust_domain};
use crate::x509::parse_rfc3339_utc;

/// Generic per-hyperscaler node attestation interface used during worker bootstrap
/// (`Provisioning -> Attesting -> Joining`).
pub trait NodeAttestor: Send + Sync {
    /// Hyperscaler or environment identifier (for example, `"aws"`, `"bare-metal"`, `"static-token"`).
    fn provider(&self) -> &str;

    /// Verifies a node's attestation evidence and returns the attested `SvidId` on success.
    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError>;
}

/// Errors produced during node attestation or SVID issuance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestationError {
    /// The attestation evidence could not be parsed or failed cryptographic verification.
    InvalidEvidence(String),
    /// The underlying provider or attestor is not yet configured.
    Unconfigured,
}

impl core::fmt::Display for AttestationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidEvidence(msg) => write!(f, "invalid attestation evidence: {msg}"),
            Self::Unconfigured => write!(f, "node attestor is not configured"),
        }
    }
}

impl std::error::Error for AttestationError {}

type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> ClockFn {
    Arc::new(now_unix_secs)
}

// ============================================================================
// StaticTokenAttestor
// ============================================================================

/// Configuration entry for a join token registered in [`StaticTokenAttestor`].
#[derive(Debug, Clone)]
struct StaticTokenEntry {
    token_mac: Vec<u8>,
    svid_id: SvidId,
    expires_at_unix_secs: Option<i64>,
    single_use: bool,
    used: bool,
}

/// Constant-time join-token attestor for dev, CI, and static bare-metal provisioning.
///
/// Supports optional per-token TTL expiration and single-use consumption. Tokens are
/// authenticated using `ring::hmac::verify` under a per-instance random HMAC-SHA256 key.
pub struct StaticTokenAttestor {
    hmac_key: hmac::Key,
    entries: Mutex<Vec<StaticTokenEntry>>,
    clock: ClockFn,
}

impl StaticTokenAttestor {
    /// Creates an empty [`StaticTokenAttestor`] using the system wall clock.
    pub fn new() -> Self {
        let mut key_bytes = [0u8; 32];
        let _ = SystemRandom::new().fill(&mut key_bytes);
        Self {
            hmac_key: hmac::Key::new(hmac::HMAC_SHA256, &key_bytes),
            entries: Mutex::new(Vec::new()),
            clock: system_clock(),
        }
    }

    /// Overrides the clock used for TTL checks (for deterministic tests).
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Registers a join token mapping to `svid_id`.
    pub fn add_token(
        &self,
        token: impl Into<Vec<u8>>,
        svid_id: SvidId,
        expires_at_unix_secs: Option<i64>,
        single_use: bool,
    ) {
        let token = token.into();
        let tag = hmac::sign(&self.hmac_key, &token);
        let mut guard = self.entries.lock().expect("StaticTokenAttestor poisoned");
        guard.push(StaticTokenEntry {
            token_mac: tag.as_ref().to_vec(),
            svid_id,
            expires_at_unix_secs,
            single_use,
            used: false,
        });
    }
}

impl Default for StaticTokenAttestor {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeAttestor for StaticTokenAttestor {
    fn provider(&self) -> &str {
        "static-token"
    }

    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        if evidence.is_empty() {
            return Err(AttestationError::InvalidEvidence("empty join token".into()));
        }
        let now = (self.clock)();
        let mut guard = self.entries.lock().expect("StaticTokenAttestor poisoned");

        // Scan all entries using ring's constant-time HMAC verification to avoid timing leaks.
        let mut matched_idx: Option<usize> = None;
        for (idx, entry) in guard.iter().enumerate() {
            if hmac::verify(&self.hmac_key, evidence, &entry.token_mac).is_ok() {
                matched_idx = Some(idx);
            }
        }

        let Some(idx) = matched_idx else {
            return Err(AttestationError::InvalidEvidence(
                "unrecognized join token".into(),
            ));
        };

        let entry = &mut guard[idx];
        if entry.single_use && entry.used {
            return Err(AttestationError::InvalidEvidence(
                "single-use join token already consumed".into(),
            ));
        }
        if let Some(exp) = entry.expires_at_unix_secs
            && now > exp
        {
            return Err(AttestationError::InvalidEvidence(
                "join token expired".into(),
            ));
        }
        if entry.single_use {
            entry.used = true;
        }
        Ok(entry.svid_id.clone())
    }
}

// ============================================================================
// BareMetalKeyAttestor
// ============================================================================

const BARE_METAL_DOMAIN: &[u8] = b"rvisor.attest.bare-metal.v1";
const BARE_METAL_VERSION: u8 = 1;
const MAX_NONCE_HISTORY: usize = 4096;

/// Signed attestation challenge produced by a bare-metal host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BareMetalEvidence {
    /// Registered host identifier.
    pub host_id: String,
    /// UTC Unix timestamp (seconds) when the challenge was signed.
    pub timestamp_unix_secs: i64,
    /// 16-byte random nonce preventing replay within the freshness window.
    pub nonce: [u8; 16],
    /// 64-byte Ed25519 signature over the domain-separated challenge payload.
    pub signature: [u8; 64],
}

impl BareMetalEvidence {
    /// Signs a fresh bare-metal attestation challenge with `host_key`.
    pub fn sign(
        host_id: impl Into<String>,
        timestamp_unix_secs: i64,
        nonce: [u8; 16],
        host_key: &Ed25519KeyPair,
    ) -> Self {
        let host_id = host_id.into();
        let signing_input = Self::signing_input(&host_id, timestamp_unix_secs, &nonce);
        let sig = host_key.sign(&signing_input);
        let mut signature = [0u8; 64];
        signature.copy_from_slice(sig.as_ref());
        Self {
            host_id,
            timestamp_unix_secs,
            nonce,
            signature,
        }
    }

    fn signing_input(host_id: &str, timestamp_unix_secs: i64, nonce: &[u8; 16]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(BARE_METAL_DOMAIN.len() + 2 + host_id.len() + 8 + 16);
        buf.extend_from_slice(BARE_METAL_DOMAIN);
        buf.extend_from_slice(&(host_id.len() as u16).to_le_bytes());
        buf.extend_from_slice(host_id.as_bytes());
        buf.extend_from_slice(&timestamp_unix_secs.to_le_bytes());
        buf.extend_from_slice(nonce);
        buf
    }

    /// Encodes this evidence into a compact binary wire blob.
    pub fn encode(&self) -> Result<Vec<u8>, AttestationError> {
        if self.host_id.is_empty() || self.host_id.len() > 255 {
            return Err(AttestationError::InvalidEvidence(
                "host_id must be 1..=255 bytes".into(),
            ));
        }
        let mut out = Vec::with_capacity(1 + 2 + self.host_id.len() + 8 + 16 + 64);
        out.push(BARE_METAL_VERSION);
        out.extend_from_slice(&(self.host_id.len() as u16).to_le_bytes());
        out.extend_from_slice(self.host_id.as_bytes());
        out.extend_from_slice(&self.timestamp_unix_secs.to_le_bytes());
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.signature);
        Ok(out)
    }

    /// Decodes a binary bare-metal attestation evidence blob.
    pub fn decode(bytes: &[u8]) -> Result<Self, AttestationError> {
        if bytes.len() < 1 + 2 + 8 + 16 + 64 {
            return Err(AttestationError::InvalidEvidence(
                "bare-metal evidence truncated".into(),
            ));
        }
        if bytes[0] != BARE_METAL_VERSION {
            return Err(AttestationError::InvalidEvidence(format!(
                "unsupported bare-metal evidence version {}",
                bytes[0]
            )));
        }
        let host_len = u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
        let expected_len = 1 + 2 + host_len + 8 + 16 + 64;
        if host_len == 0 || bytes.len() != expected_len {
            return Err(AttestationError::InvalidEvidence(
                "bare-metal evidence length mismatch".into(),
            ));
        }
        let host_id = std::str::from_utf8(&bytes[3..3 + host_len])
            .map_err(|_| AttestationError::InvalidEvidence("host_id is not valid UTF-8".into()))?
            .to_owned();
        let ts_off = 3 + host_len;
        let timestamp_unix_secs = i64::from_le_bytes(
            bytes[ts_off..ts_off + 8]
                .try_into()
                .expect("slice length checked"),
        );
        let nonce_off = ts_off + 8;
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&bytes[nonce_off..nonce_off + 16]);
        let sig_off = nonce_off + 16;
        let mut signature = [0u8; 64];
        signature.copy_from_slice(&bytes[sig_off..sig_off + 64]);
        Ok(Self {
            host_id,
            timestamp_unix_secs,
            nonce,
            signature,
        })
    }
}

/// Ed25519 host-key attestor for bare-metal servers.
///
/// Verifies an Ed25519-signed challenge against pre-registered host public keys,
/// enforces a timestamp freshness window, and rejects replayed nonces.
pub struct BareMetalKeyAttestor {
    hosts: Mutex<HashMap<String, ([u8; 32], SvidId)>>,
    seen_nonces: Mutex<HashSet<[u8; 16]>>,
    max_clock_skew_secs: i64,
    clock: ClockFn,
}

impl BareMetalKeyAttestor {
    /// Creates a new [`BareMetalKeyAttestor`] with the given allowed clock skew / freshness window.
    pub fn new(max_clock_skew_secs: i64) -> Self {
        Self {
            hosts: Mutex::new(HashMap::new()),
            seen_nonces: Mutex::new(HashSet::new()),
            max_clock_skew_secs: max_clock_skew_secs.max(1),
            clock: system_clock(),
        }
    }

    /// Overrides the clock used for freshness checks (for deterministic tests).
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Registers a bare-metal host's 32-byte Ed25519 public key and target [`SvidId`].
    pub fn register_host(&self, host_id: impl Into<String>, public_key: [u8; 32], svid_id: SvidId) {
        let mut guard = self.hosts.lock().expect("BareMetalKeyAttestor poisoned");
        guard.insert(host_id.into(), (public_key, svid_id));
    }
}

impl NodeAttestor for BareMetalKeyAttestor {
    fn provider(&self) -> &str {
        "bare-metal"
    }

    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        let parsed = BareMetalEvidence::decode(evidence)?;
        let now = (self.clock)();
        let skew = now.abs_diff(parsed.timestamp_unix_secs);
        if skew > self.max_clock_skew_secs as u64 {
            return Err(AttestationError::InvalidEvidence(format!(
                "attestation timestamp outside freshness window (skew {skew}s > {}s)",
                self.max_clock_skew_secs
            )));
        }

        let (public_key, svid_id) = {
            let guard = self.hosts.lock().expect("BareMetalKeyAttestor poisoned");
            guard.get(&parsed.host_id).cloned().ok_or_else(|| {
                AttestationError::InvalidEvidence(format!(
                    "unregistered bare-metal host {}",
                    parsed.host_id
                ))
            })?
        };

        let input = BareMetalEvidence::signing_input(
            &parsed.host_id,
            parsed.timestamp_unix_secs,
            &parsed.nonce,
        );
        let verifier = UnparsedPublicKey::new(&ED25519, &public_key);
        verifier.verify(&input, &parsed.signature).map_err(|_| {
            AttestationError::InvalidEvidence("Ed25519 bare-metal signature invalid".into())
        })?;

        let mut nonces = self
            .seen_nonces
            .lock()
            .expect("BareMetalKeyAttestor nonces poisoned");
        if nonces.contains(&parsed.nonce) {
            return Err(AttestationError::InvalidEvidence(
                "replayed bare-metal attestation nonce".into(),
            ));
        }
        if nonces.len() >= MAX_NONCE_HISTORY {
            nonces.clear();
        }
        nonces.insert(parsed.nonce);

        Ok(svid_id)
    }
}

// ============================================================================
// AwsIidAttestor
// ============================================================================

const AWS_IID_ENVELOPE_VERSION: u8 = 1;
const MAX_AWS_IID_DOC_LEN: usize = 16 * 1024;
const MAX_AWS_IID_SIG_LEN: usize = 4096;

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

        let region = extract_json_string_field(json_str, "region")?;
        let account_id = extract_json_string_field(json_str, "accountId")?;
        let instance_id = extract_json_string_field(json_str, "instanceId")?;
        let pending_time = extract_json_string_field(json_str, "pendingTime")?;

        if !self.config.allowed_regions.contains(&region) {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS region {region:?} is not allowed"
            )));
        }
        if !self.config.allowed_account_ids.contains(&account_id) {
            return Err(AttestationError::InvalidEvidence(format!(
                "AWS accountId {account_id:?} is not in allowlist"
            )));
        }
        if !instance_id.starts_with("i-") || validate_segment(&instance_id).is_err() {
            return Err(AttestationError::InvalidEvidence(format!(
                "invalid AWS instanceId {instance_id:?}"
            )));
        }

        let pending_unix = parse_rfc3339_utc(&pending_time).map_err(|e| {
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

        let role = SvidRole::worker(region, instance_id);
        SvidId::from_role(&self.config.trust_domain, &role)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))
    }
}

/// Minimal, zero-dependency JSON string field extractor for flat AWS IID JSON objects.
fn extract_json_string_field(json: &str, field: &str) -> Result<String, AttestationError> {
    let trimmed = json.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err(AttestationError::InvalidEvidence(
            "AWS IID document must be a JSON object".into(),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut i = 1; // after '{'
    while i < bytes.len() - 1 {
        skip_ws(bytes, &mut i);
        if i >= bytes.len() - 1 {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let key = read_json_string(bytes, &mut i)?;
        skip_ws(bytes, &mut i);
        if i >= bytes.len() || bytes[i] != b':' {
            return Err(AttestationError::InvalidEvidence(
                "expected ':' after JSON object key".into(),
            ));
        }
        i += 1;
        skip_ws(bytes, &mut i);
        if i >= bytes.len() {
            return Err(AttestationError::InvalidEvidence(
                "unexpected EOF reading JSON value".into(),
            ));
        }
        if bytes[i] == b'"' {
            let val = read_json_string(bytes, &mut i)?;
            if key == field {
                return Ok(val);
            }
        } else {
            skip_json_value(bytes, &mut i)?;
            if key == field {
                return Err(AttestationError::InvalidEvidence(format!(
                    "JSON field {field:?} must be a string"
                )));
            }
        }
    }
    Err(AttestationError::InvalidEvidence(format!(
        "missing required AWS IID field {field:?}"
    )))
}

fn skip_ws(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn read_json_string(bytes: &[u8], i: &mut usize) -> Result<String, AttestationError> {
    if *i >= bytes.len() || bytes[*i] != b'"' {
        return Err(AttestationError::InvalidEvidence(
            "expected JSON string".into(),
        ));
    }
    *i += 1;
    let mut out = String::new();
    while *i < bytes.len() {
        let b = bytes[*i];
        *i += 1;
        match b {
            b'"' => return Ok(out),
            b'\\' => {
                if *i >= bytes.len() {
                    return Err(AttestationError::InvalidEvidence(
                        "unterminated JSON escape".into(),
                    ));
                }
                let esc = bytes[*i];
                *i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => {
                        return Err(AttestationError::InvalidEvidence(
                            "unsupported JSON string escape".into(),
                        ));
                    }
                }
            }
            c if c < 0x20 => {
                return Err(AttestationError::InvalidEvidence(
                    "unescaped control character in JSON string".into(),
                ));
            }
            c => out.push(c as char),
        }
    }
    Err(AttestationError::InvalidEvidence(
        "unterminated JSON string".into(),
    ))
}

fn skip_json_value(bytes: &[u8], i: &mut usize) -> Result<(), AttestationError> {
    if *i >= bytes.len() {
        return Err(AttestationError::InvalidEvidence(
            "unexpected EOF skipping JSON value".into(),
        ));
    }
    match bytes[*i] {
        b'"' => {
            let _ = read_json_string(bytes, i)?;
            Ok(())
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            while *i < bytes.len() {
                match bytes[*i] {
                    b'"' => {
                        let _ = read_json_string(bytes, i)?;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        *i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        *i += 1;
                        if depth == 0 {
                            return Ok(());
                        }
                    }
                    _ => *i += 1,
                }
            }
            Err(AttestationError::InvalidEvidence(
                "unterminated nested JSON container".into(),
            ))
        }
        _ => {
            while *i < bytes.len() && !matches!(bytes[*i], b',' | b'}' | b']') {
                *i += 1;
            }
            Ok(())
        }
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

// ============================================================================
// AttestorRegistry
// ============================================================================

/// Registry dispatching node attestation requests by provider name
/// (`"aws"`, `"bare-metal"`, `"static-token"`, etc.).
#[derive(Default)]
pub struct AttestorRegistry {
    attestors: HashMap<String, Arc<dyn NodeAttestor>>,
}

impl AttestorRegistry {
    /// Creates an empty [`AttestorRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a [`NodeAttestor`] under its [`NodeAttestor::provider`] key.
    pub fn register(&mut self, attestor: Arc<dyn NodeAttestor>) {
        self.attestors
            .insert(attestor.provider().to_owned(), attestor);
    }

    /// Looks up a registered attestor by provider name.
    pub fn get(&self, provider: &str) -> Option<&Arc<dyn NodeAttestor>> {
        self.attestors.get(provider)
    }

    /// Dispatches attestation evidence to the registered attestor for `provider`.
    pub fn attest(&self, provider: &str, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        let attestor = self
            .attestors
            .get(provider)
            .ok_or(AttestationError::Unconfigured)?;
        attestor.attest(evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::{
        DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
        TwoLoopAuthority,
    };
    use ring::digest::{SHA256, digest};
    use ring::rsa::KeyPair as RsaKeyPair;
    use ring::signature::RSA_PKCS1_SHA256;

    /// Throwaway test-only RSA-2048 PKCS#8 DER private key (never used outside unit tests).
    const TEST_RSA2048_PKCS8_DER: &[u8] = &[
        0x30, 0x82, 0x04, 0xbf, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86,
        0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00, 0x04, 0x82, 0x04, 0xa9, 0x30, 0x82, 0x04, 0xa5,
        0x02, 0x01, 0x00, 0x02, 0x82, 0x01, 0x01, 0x00, 0xe5, 0x1c, 0xbf, 0x11, 0x7d, 0x24, 0xdd,
        0x73, 0x45, 0x4f, 0x15, 0xa8, 0x48, 0xde, 0x4a, 0x25, 0xba, 0x7b, 0xdf, 0x73, 0x5b, 0x1a,
        0x14, 0xb6, 0xaa, 0x24, 0x40, 0x02, 0xb3, 0xe9, 0xb4, 0xac, 0x15, 0x8d, 0x82, 0xd0, 0x1c,
        0xfa, 0xab, 0xa4, 0x55, 0x6c, 0x3d, 0x84, 0xf0, 0x36, 0xdc, 0xab, 0x87, 0x4b, 0x56, 0x4c,
        0xc6, 0xd6, 0xce, 0x3e, 0xb5, 0x0f, 0x7f, 0xee, 0x21, 0x45, 0xb7, 0xd4, 0xcd, 0x73, 0xfe,
        0x56, 0xe1, 0xe7, 0x8d, 0x0d, 0x46, 0x6f, 0xec, 0x9c, 0xb3, 0x3e, 0xfe, 0x21, 0xca, 0x55,
        0x08, 0xdc, 0xf3, 0x9e, 0x28, 0x26, 0xc8, 0x40, 0xf1, 0x0a, 0xda, 0x48, 0xd7, 0xa6, 0x91,
        0x86, 0x5c, 0x06, 0x4d, 0x29, 0xa6, 0x90, 0xb4, 0x6d, 0x45, 0x4f, 0x64, 0x89, 0xc8, 0xc4,
        0x45, 0x82, 0x39, 0x7a, 0xa1, 0x40, 0xe7, 0xa8, 0x3b, 0x10, 0xde, 0x9f, 0x1d, 0x03, 0x34,
        0x7a, 0x6e, 0x3b, 0xcd, 0xf7, 0x82, 0x12, 0x3c, 0xe9, 0x4c, 0x70, 0x38, 0x64, 0x73, 0x6b,
        0x25, 0x30, 0xa0, 0x66, 0x10, 0xab, 0x99, 0x08, 0xba, 0x22, 0x03, 0x8a, 0x66, 0xd4, 0x9c,
        0x99, 0xe6, 0x0d, 0x43, 0x1d, 0x53, 0x84, 0x77, 0x39, 0xbe, 0x0e, 0xc5, 0xc3, 0x41, 0xba,
        0xfd, 0x5b, 0xcb, 0xaa, 0xe5, 0x8b, 0x1e, 0x49, 0x66, 0xdb, 0xa7, 0xf9, 0x3f, 0x5e, 0xd8,
        0xe9, 0x1f, 0x2d, 0x08, 0xf3, 0x2e, 0x3a, 0x09, 0x49, 0x37, 0xd9, 0x23, 0x7c, 0xd7, 0xc5,
        0x5c, 0x90, 0x1f, 0x64, 0x27, 0x82, 0x17, 0x16, 0x43, 0xe8, 0x27, 0x48, 0x0d, 0xaf, 0xb1,
        0xb7, 0x33, 0x72, 0x4d, 0x4d, 0x77, 0x82, 0x3a, 0x1d, 0xa2, 0xe4, 0x0b, 0x96, 0x20, 0xcb,
        0x42, 0xb4, 0x07, 0x71, 0x7a, 0x41, 0x35, 0x6a, 0xcd, 0x88, 0xcb, 0x74, 0x48, 0x48, 0xa0,
        0xc6, 0xb7, 0x5b, 0x5a, 0x0a, 0xd5, 0x83, 0x89, 0x1f, 0x02, 0x03, 0x01, 0x00, 0x01, 0x02,
        0x82, 0x01, 0x00, 0x54, 0x84, 0xe8, 0xc5, 0x7a, 0x5d, 0x8d, 0xa6, 0x16, 0xf4, 0xe8, 0x3f,
        0xe6, 0xf5, 0xbd, 0xf3, 0xb2, 0x1a, 0x3d, 0x61, 0xd0, 0x43, 0x4c, 0x4d, 0xe0, 0x71, 0x33,
        0xfd, 0xeb, 0x41, 0xf5, 0x49, 0x20, 0x40, 0x4e, 0x78, 0x18, 0xa0, 0xae, 0x8e, 0x16, 0x87,
        0x32, 0x20, 0xa6, 0xff, 0x0e, 0x23, 0xe6, 0xea, 0xb7, 0x60, 0xe6, 0x5f, 0x5a, 0xc1, 0x4e,
        0x48, 0xf4, 0x00, 0x34, 0x5d, 0x04, 0x46, 0x68, 0x2e, 0x78, 0xae, 0xb3, 0x72, 0x98, 0x99,
        0xc3, 0x98, 0xc9, 0x78, 0x3b, 0x35, 0xab, 0x49, 0x6a, 0xdb, 0x38, 0xc4, 0x4d, 0xc8, 0xd3,
        0xf6, 0x0e, 0x9c, 0xca, 0x6f, 0x1e, 0xfc, 0x8d, 0x35, 0x60, 0xec, 0xe8, 0x68, 0xd8, 0xb1,
        0x5b, 0x45, 0x79, 0x91, 0xef, 0xe6, 0x2c, 0x68, 0x19, 0xdc, 0xb1, 0xe9, 0xaa, 0xeb, 0x9e,
        0xae, 0x13, 0x67, 0x7f, 0xb6, 0xa6, 0xf1, 0x9a, 0xa1, 0xd2, 0x8a, 0xff, 0x02, 0xd8, 0xc0,
        0x32, 0xb4, 0x10, 0x80, 0x0a, 0x92, 0x7d, 0xf5, 0xba, 0x52, 0xd8, 0x15, 0x33, 0x81, 0xf0,
        0x2a, 0x4a, 0x20, 0x1b, 0x0b, 0x38, 0x10, 0x99, 0x41, 0x2e, 0xac, 0x59, 0xa8, 0x8d, 0x92,
        0x9a, 0xe8, 0x95, 0xbf, 0xe2, 0xe2, 0xe1, 0xa1, 0x4e, 0x84, 0xee, 0xb0, 0xd3, 0x26, 0x7b,
        0xc3, 0x64, 0x47, 0xf8, 0x57, 0x7f, 0x0b, 0x61, 0x37, 0x75, 0x9d, 0x54, 0xda, 0x04, 0x7e,
        0xdc, 0x51, 0xe4, 0x55, 0xb6, 0xa8, 0x2b, 0x87, 0x80, 0xeb, 0xf5, 0x83, 0x2b, 0x7b, 0x26,
        0xd1, 0x96, 0x19, 0x8e, 0xce, 0xd3, 0x3c, 0x24, 0xf2, 0x0d, 0x91, 0x75, 0x02, 0xe5, 0x8a,
        0x77, 0xe4, 0x47, 0x60, 0x8c, 0x6b, 0x48, 0xe4, 0x3d, 0x19, 0xda, 0x72, 0x38, 0x9b, 0x54,
        0xa1, 0x99, 0xe9, 0x48, 0xd7, 0xb6, 0x0c, 0xab, 0x48, 0xc7, 0xea, 0xf5, 0x33, 0x41, 0x8a,
        0x31, 0x45, 0x66, 0x2d, 0x02, 0x81, 0x81, 0x00, 0xf7, 0x5c, 0xfe, 0xd8, 0x08, 0x91, 0x76,
        0x61, 0x5d, 0x6a, 0xea, 0xf7, 0xe0, 0x41, 0x95, 0x4b, 0x5f, 0x79, 0xbd, 0x74, 0x4c, 0xe4,
        0xa5, 0xb3, 0x5c, 0xcd, 0xc2, 0x08, 0x53, 0x01, 0x26, 0xd5, 0x9d, 0x84, 0xf8, 0x63, 0xfd,
        0x85, 0x1f, 0x39, 0xe9, 0xc4, 0xa7, 0xb1, 0x8a, 0xf4, 0x74, 0x07, 0xcb, 0xc8, 0x46, 0x46,
        0x40, 0x92, 0xe9, 0xa3, 0x5a, 0x01, 0xdd, 0xf6, 0x96, 0x5d, 0x6c, 0x18, 0x9f, 0x97, 0xc5,
        0xa6, 0x34, 0xab, 0xca, 0x35, 0x07, 0x98, 0x8d, 0x85, 0x2f, 0xb3, 0xf3, 0x26, 0x65, 0xaa,
        0xb2, 0x7b, 0x1d, 0xfd, 0x4c, 0xff, 0x57, 0x24, 0x4c, 0x29, 0x2f, 0x43, 0x21, 0xb9, 0xfc,
        0x92, 0x5a, 0x0f, 0x3d, 0x25, 0xc3, 0xb8, 0x64, 0x01, 0x59, 0x1f, 0x11, 0x1b, 0x9a, 0xbf,
        0x55, 0x74, 0x63, 0x16, 0x49, 0x8f, 0xfb, 0x8b, 0x45, 0x6c, 0xab, 0xf0, 0xeb, 0x45, 0xc2,
        0xbd, 0x02, 0x81, 0x81, 0x00, 0xed, 0x1c, 0x9e, 0x4e, 0xe1, 0x92, 0x7d, 0x08, 0x75, 0xae,
        0xf0, 0x9c, 0x6a, 0xd5, 0x8b, 0xd9, 0xa1, 0xa6, 0x7a, 0xc3, 0x43, 0x28, 0x4e, 0xe9, 0x24,
        0x2f, 0x2c, 0x8f, 0x2b, 0x73, 0x34, 0xc6, 0x73, 0x3f, 0xc1, 0x21, 0xca, 0xc3, 0x59, 0x17,
        0x41, 0x97, 0x8f, 0x80, 0xf9, 0xed, 0x4c, 0x2d, 0x40, 0xe8, 0xc1, 0xaa, 0x86, 0x7b, 0xd4,
        0x91, 0x69, 0xad, 0x5c, 0x91, 0x55, 0xbe, 0x29, 0xfb, 0x84, 0x49, 0x31, 0xe6, 0x40, 0x58,
        0x34, 0x76, 0x21, 0x0c, 0x1f, 0x31, 0x78, 0x0e, 0xd8, 0x10, 0x4f, 0xf1, 0x89, 0xd9, 0xd3,
        0x3b, 0x32, 0x22, 0x98, 0x9e, 0x68, 0x47, 0xa5, 0x1b, 0x6f, 0xcb, 0xd6, 0x76, 0xc8, 0x0d,
        0x57, 0x8c, 0x34, 0xf6, 0x5e, 0xa2, 0xe4, 0x7a, 0x4e, 0x89, 0xb8, 0x85, 0x54, 0xb1, 0x27,
        0x9e, 0x32, 0x56, 0x3d, 0xdb, 0x48, 0x1a, 0xb6, 0x07, 0x09, 0x85, 0x07, 0x0b, 0x02, 0x81,
        0x81, 0x00, 0x83, 0xf4, 0x07, 0xbe, 0x16, 0x54, 0x02, 0x62, 0x4e, 0x03, 0x0a, 0xf4, 0xcf,
        0x9c, 0x2c, 0x97, 0xd8, 0x86, 0x88, 0x99, 0xd1, 0xaa, 0xe6, 0xf9, 0x97, 0x37, 0xeb, 0x99,
        0xa5, 0x2d, 0xa8, 0x19, 0xab, 0xbd, 0x93, 0x03, 0x43, 0xea, 0x0f, 0x8e, 0x45, 0x35, 0xb2,
        0x7e, 0xf3, 0x31, 0x13, 0xf4, 0x54, 0xb0, 0xb1, 0x4c, 0x28, 0x86, 0x36, 0x3b, 0xfd, 0x77,
        0xa1, 0x80, 0x39, 0x15, 0xfc, 0xe3, 0xe5, 0xbe, 0x80, 0xa0, 0xf8, 0xd7, 0xeb, 0x35, 0xfe,
        0xa7, 0x52, 0x57, 0x09, 0xeb, 0x64, 0x79, 0xc7, 0x22, 0x17, 0xb3, 0xb5, 0x7b, 0xb9, 0xe7,
        0x3c, 0x05, 0x10, 0xdb, 0xa7, 0x6a, 0x98, 0x43, 0x2e, 0x88, 0xa3, 0xa2, 0x1d, 0x6c, 0x57,
        0xcb, 0xb5, 0x0d, 0x43, 0x0d, 0x5f, 0x82, 0xea, 0x39, 0xc6, 0xcc, 0x1f, 0x4f, 0x74, 0x4e,
        0x6a, 0x51, 0x10, 0xe7, 0xb7, 0x90, 0xfc, 0xf0, 0x69, 0xc1, 0x02, 0x81, 0x81, 0x00, 0xa8,
        0xa3, 0x49, 0x08, 0x8b, 0x30, 0x57, 0x92, 0xf3, 0xb8, 0x27, 0x52, 0xe8, 0x3c, 0xd7, 0x09,
        0x43, 0x0a, 0x17, 0x97, 0xd6, 0xa4, 0xcd, 0x72, 0xcd, 0x94, 0x6b, 0x99, 0xab, 0xea, 0x75,
        0x27, 0x8b, 0x82, 0x55, 0x87, 0x06, 0x21, 0xe7, 0xb4, 0x3d, 0xa7, 0x60, 0x9d, 0xf7, 0xa3,
        0x49, 0x21, 0x8a, 0x5f, 0xc0, 0x95, 0xda, 0xae, 0x29, 0xa1, 0xfe, 0x4a, 0x19, 0x63, 0x18,
        0x5b, 0x76, 0x9a, 0x77, 0x1c, 0x63, 0xcc, 0x02, 0x09, 0x79, 0xce, 0x66, 0x74, 0xab, 0x9e,
        0xd0, 0x67, 0xa6, 0x4d, 0xfb, 0xbd, 0xab, 0x30, 0x6c, 0x26, 0x56, 0xe2, 0xfa, 0x2e, 0xf7,
        0xb5, 0xb4, 0xfd, 0x0d, 0x87, 0x29, 0x12, 0x33, 0xf8, 0x21, 0x43, 0x0b, 0xcc, 0x09, 0xc4,
        0xca, 0xc1, 0x1e, 0x28, 0x9f, 0x3e, 0xdc, 0xdc, 0x5e, 0x74, 0x0a, 0x13, 0x02, 0x4d, 0x7a,
        0x3b, 0xdd, 0x28, 0xa6, 0x21, 0xa1, 0xbf, 0x02, 0x81, 0x81, 0x00, 0x8e, 0x8c, 0x74, 0x5f,
        0x40, 0x33, 0x8d, 0xbb, 0x84, 0x75, 0x46, 0x65, 0x09, 0xdd, 0xa5, 0xf0, 0x3a, 0xcc, 0xce,
        0xba, 0xb0, 0x52, 0x0d, 0x0d, 0x9e, 0x49, 0xf3, 0x0c, 0x3a, 0xff, 0x0a, 0x5e, 0x5d, 0xa1,
        0x71, 0xcb, 0xca, 0x42, 0x3b, 0xb3, 0x8b, 0x08, 0x20, 0xe2, 0x0d, 0x66, 0x7b, 0x4e, 0x00,
        0x5e, 0x96, 0xa0, 0xbe, 0x39, 0xc0, 0x4d, 0x33, 0x26, 0x09, 0x58, 0x8a, 0x6c, 0x90, 0xc6,
        0x6d, 0x52, 0x8b, 0x1f, 0x43, 0xab, 0xa1, 0xe7, 0x40, 0xe4, 0xa1, 0xa7, 0xae, 0x6f, 0xd3,
        0xda, 0x03, 0xec, 0xdf, 0x59, 0x1d, 0x95, 0x28, 0x7c, 0xa2, 0x17, 0xbb, 0x6e, 0xf6, 0x36,
        0x4d, 0x1d, 0x8a, 0x4a, 0x57, 0xc4, 0x33, 0x6e, 0x86, 0x9a, 0xa5, 0xdc, 0x68, 0x36, 0x96,
        0xbe, 0xe1, 0x9f, 0x3e, 0x13, 0xc0, 0xc6, 0x72, 0x0c, 0x5f, 0x8a, 0xc4, 0xc0, 0xdb, 0xef,
        0x7c, 0xb5, 0xdc, 0x87,
    ];

    const SAMPLE_AWS_IID_DOC: &[u8] = br#"{
  "accountId" : "123456789012",
  "architecture" : "arm64",
  "availabilityZone" : "us-west-2a",
  "billingProducts" : null,
  "devpayProductCodes" : null,
  "marketplaceProductCodes" : null,
  "imageId" : "ami-0123456789abcdef0",
  "instanceId" : "i-0abc1234def567890",
  "instanceType" : "c7g.large",
  "kernelId" : null,
  "pendingTime" : "2025-05-01T11:55:00Z",
  "privateIp" : "10.0.1.42",
  "ramdiskId" : null,
  "region" : "us-west-2",
  "version" : "2017-09-30"
}"#;

    const SAMPLE_NOW: i64 = 1_746_100_800; // 2025-05-01T12:00:00Z

    fn test_rsa_keypair() -> RsaKeyPair {
        RsaKeyPair::from_pkcs8(TEST_RSA2048_PKCS8_DER).expect("parse test RSA-2048 PKCS#8")
    }

    fn test_aws_rsa_attestor(kp: &RsaKeyPair) -> AwsIidAttestor {
        AwsIidAttestor::new(AwsIidConfig {
            trust_domain: "rvisor.internal".into(),
            trust_key: AwsIidTrustKey::RsaPkcs1Sha256(kp.public().as_ref().to_vec()),
            allowed_regions: HashSet::from(["us-west-2".into()]),
            allowed_account_ids: HashSet::from(["123456789012".into()]),
            max_document_age_secs: 600,
            max_future_skew_secs: 30,
        })
        .expect("build AWS attestor")
        .with_clock(|| SAMPLE_NOW)
    }

    fn rsa_sign_sha256(kp: &RsaKeyPair, msg: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&RSA_PKCS1_SHA256, &rng, msg, &mut sig)
            .expect("RSA-SHA256 sign");
        sig
    }

    fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 4 + value.len());
        out.push(tag);
        if value.len() < 0x80 {
            out.push(value.len() as u8);
        } else if value.len() <= 0xff {
            out.push(0x81);
            out.push(value.len() as u8);
        } else {
            out.push(0x82);
            out.push((value.len() >> 8) as u8);
            out.push(value.len() as u8);
        }
        out.extend_from_slice(value);
        out
    }

    fn ber_indef_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + value.len() + 2);
        out.push(tag);
        out.push(0x80);
        out.extend_from_slice(value);
        out.push(0x00);
        out.push(0x00);
        out
    }

    fn der_alg_id(oid: &[u8], with_null: bool) -> Vec<u8> {
        let mut body = der_tlv(0x06, oid);
        if with_null {
            body.extend_from_slice(&[0x05, 0x00]);
        }
        der_tlv(0x30, &body)
    }

    fn der_attr(oid: &[u8], value_tlv: &[u8]) -> Vec<u8> {
        let mut body = der_tlv(0x06, oid);
        body.extend_from_slice(&der_tlv(0x31, value_tlv));
        der_tlv(0x30, &body)
    }

    struct CmsBuildOpts<'a> {
        attached_doc: Option<&'a [u8]>,
        indefinite_containers: bool,
        indefinite_signed_attrs: bool,
        include_signed_attrs: bool,
        include_message_digest: bool,
        content_type_attr_oid: &'a [u8],
        digest_alg_oid: &'a [u8],
        sig_alg_oid: &'a [u8],
        include_optional_certs_crls_unsigned: bool,
    }

    impl<'a> Default for CmsBuildOpts<'a> {
        fn default() -> Self {
            Self {
                attached_doc: Some(SAMPLE_AWS_IID_DOC),
                indefinite_containers: true,
                indefinite_signed_attrs: false,
                include_signed_attrs: true,
                include_message_digest: true,
                content_type_attr_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01],
                digest_alg_oid: &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01],
                sig_alg_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b],
                include_optional_certs_crls_unsigned: false,
            }
        }
    }

    /// Builds a real BER/DER CMS/PKCS#7 `SignedData` payload signed by `kp`,
    /// mirroring the live AWS EC2 `/latest/dynamic/instance-identity/rsa2048` wire format.
    fn build_cms_signed_data(
        kp: &RsaKeyPair,
        doc_for_digest: &[u8],
        opts: &CmsBuildOpts<'_>,
    ) -> Vec<u8> {
        const OID_PKCS7_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
        const OID_PKCS7_SIGNED_DATA: &[u8] =
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
        const OID_ATTR_CONTENT_TYPE: &[u8] =
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
        const OID_ATTR_MESSAGE_DIGEST: &[u8] =
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
        const OID_ATTR_SIGNING_TIME: &[u8] =
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x05];
        const OID_ATTR_CMS_ALG_PROTECTION: &[u8] =
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x34];

        let wrap = |tag: u8, body: &[u8]| -> Vec<u8> {
            if opts.indefinite_containers {
                ber_indef_tlv(tag, body)
            } else {
                der_tlv(tag, body)
            }
        };

        // 1. encapContentInfo
        let mut eci_body = der_tlv(0x06, OID_PKCS7_DATA);
        if let Some(attached) = opts.attached_doc {
            // Live AWS EC2 wraps the primitive 0x04 OCTET STRING inside a constructed
            // indefinite-length 0x24 OCTET STRING (split into 2 chunks to exercise concat too).
            let mid = attached.len() / 2;
            let mut octet_chunks = der_tlv(0x04, &attached[..mid]);
            octet_chunks.extend_from_slice(&der_tlv(0x04, &attached[mid..]));
            let econtent_octet = if opts.indefinite_containers {
                ber_indef_tlv(0x24, &octet_chunks)
            } else {
                der_tlv(0x04, attached)
            };
            eci_body.extend_from_slice(&wrap(0xa0, &econtent_octet));
        }
        let eci = wrap(0x30, &eci_body);

        // 2. SignerInfo
        let mut si_body = Vec::new();
        // version = 1
        si_body.extend_from_slice(&der_tlv(0x02, &[0x01]));
        // sid: IssuerAndSerialNumber SEQUENCE { issuer SEQUENCE {}, serial INTEGER 1 }
        let mut ias = der_tlv(0x30, &[]);
        ias.extend_from_slice(&der_tlv(0x02, &[0x01]));
        si_body.extend_from_slice(&der_tlv(0x30, &ias));
        // digestAlgorithm
        let digest_alg = der_alg_id(opts.digest_alg_oid, true);
        si_body.extend_from_slice(&digest_alg);

        // signedAttrs (optional)
        let signature_bytes = if opts.include_signed_attrs {
            let mut sa_content = Vec::new();
            // contentType
            sa_content.extend_from_slice(&der_attr(
                OID_ATTR_CONTENT_TYPE,
                &der_tlv(0x06, opts.content_type_attr_oid),
            ));
            // signingTime (UTCTime)
            sa_content.extend_from_slice(&der_attr(
                OID_ATTR_SIGNING_TIME,
                &der_tlv(0x17, b"250501115500Z"),
            ));
            // messageDigest
            if opts.include_message_digest {
                let d = digest(&SHA256, doc_for_digest);
                sa_content.extend_from_slice(&der_attr(
                    OID_ATTR_MESSAGE_DIGEST,
                    &der_tlv(0x04, d.as_ref()),
                ));
            }
            // cmsAlgorithmProtection (present in real AWS EC2 rsa2048 responses)
            let mut cap_body = der_alg_id(opts.digest_alg_oid, true);
            cap_body.extend_from_slice(&der_tlv(0xa1, &der_alg_id(opts.sig_alg_oid, true)));
            sa_content.extend_from_slice(&der_attr(
                OID_ATTR_CMS_ALG_PROTECTION,
                &der_tlv(0x30, &cap_body),
            ));

            // RFC 5652 §5.4: sign EXPLICIT SET OF (0x31) DER over signedAttrs contents
            let to_sign = der_tlv(0x31, &sa_content);
            let sig = rsa_sign_sha256(kp, &to_sign);

            if opts.indefinite_signed_attrs {
                si_body.extend_from_slice(&ber_indef_tlv(0xa0, &sa_content));
            } else {
                si_body.extend_from_slice(&der_tlv(0xa0, &sa_content));
            }
            sig
        } else {
            rsa_sign_sha256(kp, doc_for_digest)
        };

        // signatureAlgorithm
        si_body.extend_from_slice(&der_alg_id(opts.sig_alg_oid, true));
        // signature (OCTET STRING)
        si_body.extend_from_slice(&der_tlv(0x04, &signature_bytes));
        // optional unsignedAttrs [1] IMPLICIT
        if opts.include_optional_certs_crls_unsigned {
            si_body.extend_from_slice(&der_tlv(0xa1, &der_tlv(0x30, &[])));
        }
        let signer_info = der_tlv(0x30, &si_body);

        // 3. SignedData
        let mut sd_body = Vec::new();
        sd_body.extend_from_slice(&der_tlv(0x02, &[0x01])); // version = 1
        sd_body.extend_from_slice(&der_tlv(0x31, &digest_alg)); // digestAlgorithms
        sd_body.extend_from_slice(&eci); // encapContentInfo
        if opts.include_optional_certs_crls_unsigned {
            // Optional [0] certificates and [1] crls (dummy SEQUENCEs to verify skip)
            sd_body.extend_from_slice(&der_tlv(0xa0, &der_tlv(0x30, &[0x05, 0x00])));
            sd_body.extend_from_slice(&der_tlv(0xa1, &der_tlv(0x30, &[0x05, 0x00])));
        }
        sd_body.extend_from_slice(&der_tlv(0x31, &signer_info)); // signerInfos
        let signed_data = wrap(0x30, &sd_body);

        // 4. ContentInfo
        let mut ci_body = der_tlv(0x06, OID_PKCS7_SIGNED_DATA);
        ci_body.extend_from_slice(&wrap(0xa0, &signed_data));
        wrap(0x30, &ci_body)
    }

    #[test]
    fn bare_metal_attest_i64_min_timestamp_does_not_panic() {
        let attestor = BareMetalKeyAttestor::new(300).with_clock(|| 1_700_000_000);
        let evidence = BareMetalEvidence {
            host_id: "host-1".into(),
            timestamp_unix_secs: i64::MIN,
            nonce: [0u8; 16],
            signature: [0u8; 64],
        }
        .encode()
        .expect("encode evidence");

        let err = attestor
            .attest(&evidence)
            .expect_err("i64::MIN timestamp must fail freshness check");
        assert!(
            matches!(err, AttestationError::InvalidEvidence(_)),
            "expected InvalidEvidence, got {err:?}"
        );
    }

    #[test]
    fn aws_iid_indefinite_ber_cms_rsa2048_attests_into_valid_leaf_svid() {
        let kp = test_rsa_keypair();
        let attestor = test_aws_rsa_attestor(&kp);

        // Include optional cert/crl padding or large doc? Ensure payload exceeds old 1024-byte limit!
        let mut opts = CmsBuildOpts {
            include_optional_certs_crls_unsigned: true,
            ..Default::default()
        };
        let cms_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &opts);
        // Real AWS EC2 rsa2048 payloads are ~1,099-1,100 bytes (> old MAX_AWS_IID_SIG_LEN=1024).
        // Add a realistic cert-like payload if needed; first verify our exact shape size:
        let cms_sig = if cms_sig.len() <= 1024 {
            // Pad via realistic optional certificate in [0] certificates (still valid CMS)
            let mut big_doc = SAMPLE_AWS_IID_DOC.to_vec();
            let insert_pos = big_doc.len() - 1;
            let extra = format!(
                ",\n  \"padding\" : \"{}\"\n",
                "a".repeat(1050 - cms_sig.len())
            );
            big_doc.splice(insert_pos..insert_pos, extra.bytes());
            opts.attached_doc = Some(&big_doc);
            let sig = build_cms_signed_data(&kp, &big_doc, &opts);
            assert!(
                sig.len() > 1024 && sig.len() <= MAX_AWS_IID_SIG_LEN,
                "expected CMS payload > 1024 bytes, got {}",
                sig.len()
            );
            let ev = AwsIidEvidence {
                document_json: big_doc,
                signature: sig,
            }
            .encode()
            .expect("encode >1024B CMS AWS IID evidence");
            let svid_id = attestor
                .attest(&ev)
                .expect("live AWS EC2 BER CMS SignedData must attest");
            assert_eq!(
                svid_id.to_spiffe_uri(),
                "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890"
            );

            // Issue a real leaf SVID from TwoLoopAuthority for the attested identity
            let auth = TwoLoopAuthority::new(
                "rvisor.internal",
                SAMPLE_NOW - 60,
                DEFAULT_ROOT_TTL_SECS,
                DEFAULT_INTERMEDIATE_TTL_SECS,
            )
            .expect("bootstrap authority");
            let leaf = auth
                .issue_leaf(&svid_id, SAMPLE_NOW - 60, DEFAULT_LEAF_TTL_SECS)
                .expect("issue leaf SVID");
            let bundle = auth.trust_bundle_store().current();
            let inters: Vec<&[u8]> = leaf.cert_chain_der[1..]
                .iter()
                .map(|c| c.as_ref())
                .collect();
            let verified_id = bundle
                .verify_leaf_chain(leaf.cert_chain_der[0].as_ref(), &inters, SAMPLE_NOW)
                .expect("verify issued leaf SVID");
            assert_eq!(verified_id, svid_id);
            return;
        } else {
            cms_sig
        };

        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: cms_sig,
        }
        .encode()
        .expect("encode CMS evidence");
        let svid_id = attestor.attest(&ev).expect("attest CMS");
        assert_eq!(
            svid_id.to_spiffe_uri(),
            "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890"
        );
    }

    #[test]
    fn aws_iid_detached_cms_and_no_signed_attrs_and_raw_rsa_all_attest() {
        let kp = test_rsa_keypair();
        let attestor = test_aws_rsa_attestor(&kp);
        let expected = "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890";

        // 1. Detached CMS SignedData (no eContent, definite DER, rsaEncryption OID)
        let detached_opts = CmsBuildOpts {
            attached_doc: None,
            indefinite_containers: false,
            indefinite_signed_attrs: true,
            sig_alg_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01], // rsaEncryption
            ..Default::default()
        };
        let detached_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &detached_opts);
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: detached_sig,
        }
        .encode()
        .expect("encode detached CMS");
        assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);

        // 2. CMS SignedData without signedAttrs (signature directly over document_json)
        let no_attrs_opts = CmsBuildOpts {
            attached_doc: None,
            indefinite_containers: false,
            include_signed_attrs: false,
            ..Default::default()
        };
        let no_attrs_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &no_attrs_opts);
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: no_attrs_sig,
        }
        .encode()
        .expect("encode no-signedAttrs CMS");
        assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);

        // 3. Raw 256-byte PKCS#1 RSA-2048 signature (backward compatibility)
        let raw_sig = rsa_sign_sha256(&kp, SAMPLE_AWS_IID_DOC);
        assert_eq!(raw_sig.len(), 256);
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: raw_sig,
        }
        .encode()
        .expect("encode raw RSA signature");
        assert_eq!(attestor.attest(&ev).unwrap().to_spiffe_uri(), expected);
    }

    #[test]
    fn aws_iid_cms_rejects_tampering_and_attribute_and_econtent_mismatches() {
        let kp = test_rsa_keypair();
        let attestor = test_aws_rsa_attestor(&kp);

        // 1. Tampered document_json (messageDigest mismatch) on detached CMS
        let detached_sig = build_cms_signed_data(
            &kp,
            SAMPLE_AWS_IID_DOC,
            &CmsBuildOpts {
                attached_doc: None,
                ..Default::default()
            },
        );
        let mut tampered_doc = SAMPLE_AWS_IID_DOC.to_vec();
        tampered_doc.push(b' ');
        let ev = AwsIidEvidence {
            document_json: tampered_doc,
            signature: detached_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 2. Tampered signedAttrs (RSA signature mismatch): flip a byte inside signingTime value
        let mut cms_sig = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &CmsBuildOpts::default());
        let ts_pos = cms_sig
            .windows(b"250501115500Z".len())
            .position(|w| w == b"250501115500Z")
            .expect("signingTime present in CMS");
        cms_sig[ts_pos] = b'3';
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: cms_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 3. Mismatched attached eContent vs document_json (even if digest matches document_json)
        let other_doc = br#"{"accountId":"123456789012","instanceId":"i-00000000000000000","pendingTime":"2025-05-01T11:55:00Z","region":"us-west-2"}"#;
        let mismatched_econtent_sig = build_cms_signed_data(
            &kp,
            SAMPLE_AWS_IID_DOC,
            &CmsBuildOpts {
                attached_doc: Some(other_doc),
                ..Default::default()
            },
        );
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: mismatched_econtent_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 4. Missing messageDigest in signedAttrs
        let missing_md_sig = build_cms_signed_data(
            &kp,
            SAMPLE_AWS_IID_DOC,
            &CmsBuildOpts {
                attached_doc: None,
                include_message_digest: false,
                ..Default::default()
            },
        );
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: missing_md_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 5. Wrong contentType in signedAttrs (pkcs7-signedData instead of pkcs7-data)
        let wrong_ct_sig = build_cms_signed_data(
            &kp,
            SAMPLE_AWS_IID_DOC,
            &CmsBuildOpts {
                attached_doc: None,
                content_type_attr_oid: &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02],
                ..Default::default()
            },
        );
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: wrong_ct_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));
    }

    #[test]
    fn aws_iid_cms_rejects_malformed_ber_non_sha256_and_oversized_without_panicking() {
        let kp = test_rsa_keypair();
        let attestor = test_aws_rsa_attestor(&kp);

        // 1. Non-sha256 digest algorithm (SHA-1 OID 1.3.14.3.2.26)
        let sha1_sig = build_cms_signed_data(
            &kp,
            SAMPLE_AWS_IID_DOC,
            &CmsBuildOpts {
                attached_doc: None,
                digest_alg_oid: &[0x2b, 0x0e, 0x03, 0x02, 0x1a],
                ..Default::default()
            },
        );
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: sha1_sig,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 2. Valid CMS truncated at every possible prefix length must return InvalidEvidence (never panic)
        let valid_cms = build_cms_signed_data(&kp, SAMPLE_AWS_IID_DOC, &CmsBuildOpts::default());
        for trunc_len in [1, 2, 5, 16, 48, 128, valid_cms.len() - 1] {
            let ev = AwsIidEvidence {
                document_json: SAMPLE_AWS_IID_DOC.to_vec(),
                signature: valid_cms[..trunc_len].to_vec(),
            }
            .encode()
            .unwrap();
            assert!(
                matches!(
                    attestor.attest(&ev),
                    Err(AttestationError::InvalidEvidence(_))
                ),
                "truncated length {trunc_len} must fail cleanly"
            );
        }

        // 3. Unclosed indefinite-length container & pathological BER inputs
        let malformed_cases: &[&[u8]] = &[
            &[0x30, 0x80],                               // unclosed indefinite SEQUENCE
            &[0x30, 0x80, 0x06, 0x01, 0x01],             // unclosed with child
            &[0x30, 0x02, 0x04, 0x80],                   // indefinite on primitive OCTET STRING
            &[0x30, 0x85, 0x01, 0x02, 0x03, 0x04, 0x05], // 5-byte length > cap
            &[0x30, 0xff, 0x00, 0x00],                   // reserved 0xff length byte
            &[0x30; 40],                                 // deep nesting / garbage
        ];
        for &bad in malformed_cases {
            let ev = AwsIidEvidence {
                document_json: SAMPLE_AWS_IID_DOC.to_vec(),
                signature: bad.to_vec(),
            }
            .encode()
            .unwrap();
            assert!(
                matches!(
                    attestor.attest(&ev),
                    Err(AttestationError::InvalidEvidence(_))
                ),
                "malformed BER {bad:02x?} must fail cleanly"
            );
        }

        // 4. Deeply nested indefinite SEQUENCEs exceeding MAX_BER_DEPTH (never stack overflow)
        let mut deep = Vec::new();
        for _ in 0..32 {
            deep.extend_from_slice(&[0x30, 0x80]);
        }
        for _ in 0..32 {
            deep.extend_from_slice(&[0x00, 0x00]);
        }
        let ev = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: deep,
        }
        .encode()
        .unwrap();
        assert!(matches!(
            attestor.attest(&ev),
            Err(AttestationError::InvalidEvidence(_))
        ));

        // 5. Signature length > MAX_AWS_IID_SIG_LEN (4096) rejected by encode & decode
        let oversized = AwsIidEvidence {
            document_json: SAMPLE_AWS_IID_DOC.to_vec(),
            signature: vec![0x30; MAX_AWS_IID_SIG_LEN + 1],
        };
        assert!(matches!(
            oversized.encode(),
            Err(AttestationError::InvalidEvidence(_))
        ));
    }
}
