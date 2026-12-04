//! Constant-time static join-token and Ed25519 bare-metal host-key attestors.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};

use crate::identity::SvidId;

use super::{AttestationError, ClockFn, NodeAttestor, system_clock};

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
