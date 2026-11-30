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
const MAX_AWS_IID_SIG_LEN: usize = 1024;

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
}
