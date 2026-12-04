//! Short-lived, single- or bounded-use worker join tokens (`rvj_...`).
//!
//! Plaintext tokens are returned once from [`JoinTokenStore::mint`] and never
//! retained at rest. Only their SHA-256 digests are stored, and verification
//! checks the digest using constant-time comparison.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use rvisor_common::id::{ID_PREFIX_TOK, format_opaque_id_u64};

use crate::base64url;
use crate::identity::SvidRoleKind;

/// Canonical secret prefix for worker bootstrap join tokens (`#2969`).
pub const JOIN_TOKEN_PREFIX: &str = "rvj_";

/// Default join-token time-to-live (15 minutes).
pub const DEFAULT_JOIN_TOKEN_TTL_SECS: u64 = 900;

/// Minimum permitted join-token TTL (10 seconds).
pub const MIN_JOIN_TOKEN_TTL_SECS: u64 = 10;

/// Maximum permitted join-token TTL (24 hours).
pub const MAX_JOIN_TOKEN_TTL_SECS: u64 = 24 * 3600;

/// Default maximum number of live join tokens held in memory.
pub const DEFAULT_JOIN_TOKEN_CAPACITY: usize = 4096;

const TOKEN_SECRET_BYTES: usize = 32;

/// Errors returned when minting, verifying, consuming, or revoking join tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinTokenError {
    /// Token string did not start with [`JOIN_TOKEN_PREFIX`] or had invalid base64url payload.
    InvalidFormat(&'static str),
    /// Token minting specification violated configured bounds.
    InvalidSpec(String),
    /// Token does not exist in the store (or was pruned after expiry).
    Invalid,
    /// Token TTL has elapsed (fail-closed).
    Expired,
    /// Token has already been consumed `max_uses` times.
    Exhausted,
    /// Token was explicitly revoked.
    Revoked,
    /// Enrolling worker attributes did not satisfy a token constraint.
    ConstraintMismatch {
        field: &'static str,
        expected: String,
        actual: String,
    },
    /// Store reached its configured live capacity even after pruning expired tokens.
    CapacityExceeded { max: usize },
    /// Underlying CSPRNG failed to generate entropy.
    RngFailed,
}

impl fmt::Display for JoinTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(msg) => write!(f, "invalid join token format: {msg}"),
            Self::InvalidSpec(msg) => write!(f, "invalid join token spec: {msg}"),
            Self::Invalid => f.write_str("invalid or unknown join token"),
            Self::Expired => f.write_str("join token has expired"),
            Self::Exhausted => f.write_str("join token has no remaining uses"),
            Self::Revoked => f.write_str("join token has been revoked"),
            Self::ConstraintMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "join token constraint mismatch for {field}: expected {expected:?}, got {actual:?}"
            ),
            Self::CapacityExceeded { max } => {
                write!(f, "join token store capacity exceeded (max {max})")
            }
            Self::RngFailed => f.write_str("failed to generate random join token secret"),
        }
    }
}

impl std::error::Error for JoinTokenError {}

/// Parameters used when minting a new join token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTokenSpec {
    /// Token lifetime in seconds (default: [`DEFAULT_JOIN_TOKEN_TTL_SECS`]).
    pub ttl_secs: u64,
    /// Maximum number of enrollments permitted by this token (default: `1`).
    pub max_uses: u32,
    /// Optional region constraint enforced during enrollment.
    pub region: Option<String>,
    /// Optional availability-zone constraint enforced during enrollment.
    pub az: Option<String>,
    /// Optional spot-instance constraint (`Some(true)` requires spot, `Some(false)` requires on-demand).
    pub spot_only: Option<bool>,
    /// Target workload role (default: [`SvidRoleKind::Worker`]).
    pub role: SvidRoleKind,
}

impl Default for JoinTokenSpec {
    fn default() -> Self {
        Self {
            ttl_secs: DEFAULT_JOIN_TOKEN_TTL_SECS,
            max_uses: 1,
            region: None,
            az: None,
            spot_only: None,
            role: SvidRoleKind::Worker,
        }
    }
}

impl JoinTokenSpec {
    /// Override the token TTL in seconds.
    pub fn with_ttl_secs(mut self, ttl_secs: u64) -> Self {
        self.ttl_secs = ttl_secs;
        self
    }

    /// Override the maximum number of uses.
    pub fn with_max_uses(mut self, max_uses: u32) -> Self {
        self.max_uses = max_uses;
        self
    }

    /// Restrict this token to a specific region.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Restrict this token to a specific availability zone.
    pub fn with_az(mut self, az: impl Into<String>) -> Self {
        self.az = Some(az.into());
        self
    }

    /// Restrict this token by spot-instance eligibility.
    pub fn with_spot_only(mut self, spot_only: bool) -> Self {
        self.spot_only = Some(spot_only);
        self
    }

    /// Override the target workload role.
    pub fn with_role(mut self, role: SvidRoleKind) -> Self {
        self.role = role;
        self
    }
}

/// Non-secret metadata stored for an issued join token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTokenRecord {
    /// Opaque token resource identifier (`tok-<20 crockford base32>`).
    pub token_id: String,
    /// UTC Unix timestamp (seconds) when the token was minted.
    pub issued_at_unix_secs: u64,
    /// UTC Unix timestamp (seconds) when the token expires.
    pub expires_at_unix_secs: u64,
    /// Configured maximum number of uses.
    pub max_uses: u32,
    /// Remaining uses left before the token is exhausted.
    pub remaining_uses: u32,
    /// Whether this token has been explicitly revoked.
    pub revoked: bool,
    /// Optional region constraint.
    pub region: Option<String>,
    /// Optional availability-zone constraint.
    pub az: Option<String>,
    /// Optional spot-instance constraint.
    pub spot_only: Option<bool>,
    /// Target workload role.
    pub role: SvidRoleKind,
}

/// One-time response returned when minting a join token.
///
/// `Debug` redacts [`Self::token`] so secret material is not leaked into logs.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedJoinToken {
    /// Opaque token resource identifier (`tok-<20 crockford base32>`).
    pub token_id: String,
    /// Secret join token (`rvj_<base64url>`). Returned once and never stored in plaintext.
    pub token: String,
    /// UTC Unix timestamp (seconds) when the token was minted.
    pub issued_at_unix_secs: u64,
    /// UTC Unix timestamp (seconds) when the token expires.
    pub expires_at_unix_secs: u64,
    /// Configured maximum number of uses.
    pub max_uses: u32,
    /// Optional region constraint.
    pub region: Option<String>,
    /// Optional availability-zone constraint.
    pub az: Option<String>,
    /// Optional spot-instance constraint.
    pub spot_only: Option<bool>,
    /// Target workload role.
    pub role: SvidRoleKind,
}

impl fmt::Debug for IssuedJoinToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedJoinToken")
            .field("token_id", &self.token_id)
            .field("token", &"<redacted>")
            .field("issued_at_unix_secs", &self.issued_at_unix_secs)
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("max_uses", &self.max_uses)
            .field("region", &self.region)
            .field("az", &self.az)
            .field("spot_only", &self.spot_only)
            .field("role", &self.role)
            .finish()
    }
}

/// Worker attributes validated against a join token's optional constraints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinTokenClaim {
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot: Option<bool>,
}

struct StoredJoinToken {
    hash: [u8; 32],
    record: JoinTokenRecord,
}

#[derive(Default)]
struct StoreState {
    by_hash: HashMap<[u8; 32], StoredJoinToken>,
    by_id: HashMap<String, [u8; 32]>,
}

/// Thread-safe, bounded, hash-only store for short-lived worker join tokens.
pub struct JoinTokenStore {
    min_ttl_secs: u64,
    max_ttl_secs: u64,
    max_capacity: usize,
    next_seq: AtomicU64,
    state: Mutex<StoreState>,
}

impl Default for JoinTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for JoinTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinTokenStore")
            .field("min_ttl_secs", &self.min_ttl_secs)
            .field("max_ttl_secs", &self.max_ttl_secs)
            .field("max_capacity", &self.max_capacity)
            .field("len", &self.len())
            .finish()
    }
}

impl JoinTokenStore {
    /// Creates a store with default TTL bounds (`10s..=24h`) and capacity (`4096`).
    pub fn new() -> Self {
        Self::with_limits(
            MIN_JOIN_TOKEN_TTL_SECS,
            MAX_JOIN_TOKEN_TTL_SECS,
            DEFAULT_JOIN_TOKEN_CAPACITY,
        )
    }

    /// Creates a store with custom TTL bounds and maximum live token capacity.
    pub fn with_limits(min_ttl_secs: u64, max_ttl_secs: u64, max_capacity: usize) -> Self {
        Self {
            min_ttl_secs,
            max_ttl_secs,
            max_capacity,
            next_seq: AtomicU64::new(1),
            state: Mutex::new(StoreState::default()),
        }
    }

    /// Mints a new cryptographically random join token and stores only its SHA-256 digest.
    pub fn mint(
        &self,
        spec: JoinTokenSpec,
        now_unix_secs: u64,
    ) -> Result<IssuedJoinToken, JoinTokenError> {
        if spec.ttl_secs < self.min_ttl_secs || spec.ttl_secs > self.max_ttl_secs {
            return Err(JoinTokenError::InvalidSpec(format!(
                "ttl_secs {} outside allowed range {}..={}",
                spec.ttl_secs, self.min_ttl_secs, self.max_ttl_secs
            )));
        }
        if spec.max_uses == 0 {
            return Err(JoinTokenError::InvalidSpec(
                "max_uses must be at least 1".into(),
            ));
        }
        if let Some(ref r) = spec.region
            && r.trim().is_empty()
        {
            return Err(JoinTokenError::InvalidSpec(
                "region constraint must not be empty".into(),
            ));
        }
        if let Some(ref az) = spec.az
            && az.trim().is_empty()
        {
            return Err(JoinTokenError::InvalidSpec(
                "az constraint must not be empty".into(),
            ));
        }

        let expires_at_unix_secs = now_unix_secs
            .checked_add(spec.ttl_secs)
            .ok_or_else(|| JoinTokenError::InvalidSpec("expires_at_unix_secs overflow".into()))?;

        let mut secret = [0u8; TOKEN_SECRET_BYTES];
        let rng = SystemRandom::new();
        rng.fill(&mut secret)
            .map_err(|_| JoinTokenError::RngFailed)?;
        let token = format!("{JOIN_TOKEN_PREFIX}{}", base64url::encode(&secret));
        let token_hash = sha256_bytes(token.as_bytes());

        let mut guard = self.state.lock().expect("JoinTokenStore lock poisoned");
        prune_expired_locked(&mut guard, now_unix_secs);
        if guard.by_hash.len() >= self.max_capacity {
            return Err(JoinTokenError::CapacityExceeded {
                max: self.max_capacity,
            });
        }

        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let token_id = format_opaque_id_u64(ID_PREFIX_TOK, seq);
        let record = JoinTokenRecord {
            token_id: token_id.clone(),
            issued_at_unix_secs: now_unix_secs,
            expires_at_unix_secs,
            max_uses: spec.max_uses,
            remaining_uses: spec.max_uses,
            revoked: false,
            region: spec.region.clone(),
            az: spec.az.clone(),
            spot_only: spec.spot_only,
            role: spec.role,
        };

        guard.by_id.insert(token_id.clone(), token_hash);
        guard.by_hash.insert(
            token_hash,
            StoredJoinToken {
                hash: token_hash,
                record,
            },
        );

        Ok(IssuedJoinToken {
            token_id,
            token,
            issued_at_unix_secs: now_unix_secs,
            expires_at_unix_secs,
            max_uses: spec.max_uses,
            region: spec.region,
            az: spec.az,
            spot_only: spec.spot_only,
            role: spec.role,
        })
    }

    /// Atomically verifies `raw_token` and `claim` at `now_unix_secs`, decrementing
    /// `remaining_uses` by 1 on success.
    pub fn consume(
        &self,
        raw_token: &str,
        claim: &JoinTokenClaim,
        now_unix_secs: u64,
    ) -> Result<JoinTokenRecord, JoinTokenError> {
        validate_token_syntax(raw_token)?;
        let candidate_hash = sha256_bytes(raw_token.as_bytes());

        let mut guard = self.state.lock().expect("JoinTokenStore lock poisoned");
        let Some(entry) = guard.by_hash.get_mut(&candidate_hash) else {
            return Err(JoinTokenError::Invalid);
        };
        if !ct_eq_bytes(&entry.hash, &candidate_hash) {
            return Err(JoinTokenError::Invalid);
        }
        if entry.record.revoked {
            return Err(JoinTokenError::Revoked);
        }
        if now_unix_secs >= entry.record.expires_at_unix_secs {
            return Err(JoinTokenError::Expired);
        }
        if entry.record.remaining_uses == 0 {
            return Err(JoinTokenError::Exhausted);
        }

        verify_claim(&entry.record, claim)?;
        entry.record.remaining_uses -= 1;
        Ok(entry.record.clone())
    }

    /// Explicitly revokes a join token by its opaque `token_id`.
    pub fn revoke(&self, token_id: &str) -> Result<(), JoinTokenError> {
        let mut guard = self.state.lock().expect("JoinTokenStore lock poisoned");
        let Some(&hash) = guard.by_id.get(token_id) else {
            return Err(JoinTokenError::Invalid);
        };
        let Some(entry) = guard.by_hash.get_mut(&hash) else {
            return Err(JoinTokenError::Invalid);
        };
        entry.record.revoked = true;
        Ok(())
    }

    /// Looks up non-secret metadata for a join token by `token_id`.
    pub fn get(&self, token_id: &str) -> Option<JoinTokenRecord> {
        let guard = self.state.lock().expect("JoinTokenStore lock poisoned");
        let hash = guard.by_id.get(token_id)?;
        guard.by_hash.get(hash).map(|e| e.record.clone())
    }

    /// Removes all tokens whose `expires_at_unix_secs <= now_unix_secs`, returning the count removed.
    pub fn prune_expired(&self, now_unix_secs: u64) -> usize {
        let mut guard = self.state.lock().expect("JoinTokenStore lock poisoned");
        prune_expired_locked(&mut guard, now_unix_secs)
    }

    /// Returns the number of tokens currently tracked in the store.
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .expect("JoinTokenStore lock poisoned")
            .by_hash
            .len()
    }

    /// Returns `true` if the store holds no tokens.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn validate_token_syntax(raw_token: &str) -> Result<(), JoinTokenError> {
    let Some(encoded) = raw_token.strip_prefix(JOIN_TOKEN_PREFIX) else {
        return Err(JoinTokenError::InvalidFormat("missing rvj_ prefix"));
    };
    let decoded = base64url::decode_bounded(encoded, TOKEN_SECRET_BYTES)
        .map_err(|_| JoinTokenError::InvalidFormat("malformed base64url secret"))?;
    if decoded.len() != TOKEN_SECRET_BYTES {
        return Err(JoinTokenError::InvalidFormat("unexpected token length"));
    }
    Ok(())
}

fn verify_claim(record: &JoinTokenRecord, claim: &JoinTokenClaim) -> Result<(), JoinTokenError> {
    if let Some(ref expected) = record.region {
        let actual = claim.region.as_deref().unwrap_or("");
        if actual != expected {
            return Err(JoinTokenError::ConstraintMismatch {
                field: "region",
                expected: expected.clone(),
                actual: actual.to_owned(),
            });
        }
    }
    if let Some(ref expected) = record.az {
        let actual = claim.az.as_deref().unwrap_or("");
        if actual != expected {
            return Err(JoinTokenError::ConstraintMismatch {
                field: "az",
                expected: expected.clone(),
                actual: actual.to_owned(),
            });
        }
    }
    if let Some(spot_only) = record.spot_only {
        let actual = claim.spot.unwrap_or(false);
        if actual != spot_only {
            return Err(JoinTokenError::ConstraintMismatch {
                field: "spot",
                expected: spot_only.to_string(),
                actual: actual.to_string(),
            });
        }
    }
    Ok(())
}

fn prune_expired_locked(state: &mut StoreState, now_unix_secs: u64) -> usize {
    let before = state.by_hash.len();
    state
        .by_hash
        .retain(|_, entry| now_unix_secs < entry.record.expires_at_unix_secs);
    let remaining_hashes = &state.by_hash;
    state
        .by_id
        .retain(|_, hash| remaining_hashes.contains_key(hash));
    before - state.by_hash.len()
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, input);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Constant-time comparison of two equal-length byte slices (returns `false` on length mismatch).
pub(super) fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Constant-time comparison of two arbitrary-length secrets by comparing their SHA-256 digests.
pub(super) fn ct_eq_secret(a: &[u8], b: &[u8]) -> bool {
    let ha = sha256_bytes(a);
    let hb = sha256_bytes(b);
    ct_eq_bytes(&ha, &hb)
}
