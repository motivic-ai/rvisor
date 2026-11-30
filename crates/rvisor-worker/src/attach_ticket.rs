//! Direct interactive attach ticket verifier and single-use replay guard for `rvisor-worker`.
//!
//! Wraps [`rvisor_infra_svid::AttachTicketVerifier`] so a worker can authenticate direct
//! `rvisor shell` / `rvisor exec` connections carrying `X-Rvisor-Attach-Ticket` (or `?ticket=`),
//! validating the Ed25519 signature, expiration, `job_id`, `tenant_id`, placement `epoch`,
//! [`AttachTicketKind`], optional `target_addr` binding, and single-use `session_id` replay
//! protection with a bounded cache.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use rvisor_infra_svid::{
    AttachTicketClaims, AttachTicketKind, AttachTicketVerifier, AttachTicketVerifyOptions,
    TicketError,
};
use rvisor_protocol::JobId;

/// HTTP header carrying a signed direct-attach ticket.
pub const ATTACH_TICKET_HEADER: &str = "X-Rvisor-Attach-Ticket";

/// Query string parameter key carrying a signed direct-attach ticket fallback.
pub const ATTACH_TICKET_QUERY_KEY: &str = "ticket";

/// Default maximum number of active `session_id` entries retained in the replay guard cache.
pub const DEFAULT_REPLAY_CACHE_CAPACITY: usize = 8_192;

/// Extracts a raw attach ticket from HTTP request headers or query string.
///
/// Checks the `X-Rvisor-Attach-Ticket` header (case-insensitive, trimmed, non-empty) first,
/// then falls back to the `ticket=<val>` query parameter (splitting on `&`, trimming, non-empty).
/// Returns `None` if neither is present or if the extracted value is blank.
pub fn extract_attach_ticket_from_http<'a>(
    headers: &'a [(String, String)],
    query: Option<&'a str>,
) -> Option<&'a str> {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case(ATTACH_TICKET_HEADER) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }

    let raw_query = query?.strip_prefix('?').unwrap_or(query?);
    for pair in raw_query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == ATTACH_TICKET_QUERY_KEY
        {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }

    None
}

/// Reason a direct interactive attach ticket was rejected by [`WorkerAttachTicketGuard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachTicketRejectReason {
    /// Cryptographic, decoding, expiration, or key-lookup failure from [`AttachTicketVerifier`].
    Ticket(TicketError),
    /// Ticket `job_id` did not match the requested job.
    JobMismatch { expected: JobId, actual: JobId },
    /// Ticket `tenant_id` did not match the owning tenant of the job.
    TenantMismatch { expected: u64, actual: u64 },
    /// Ticket placement `epoch` did not match the worker's current placement epoch.
    EpochMismatch { expected: u64, actual: u64 },
    /// Ticket interactive session `kind` did not match the endpoint's required kind.
    KindMismatch {
        expected: AttachTicketKind,
        actual: AttachTicketKind,
    },
    /// Ticket `target_addr` did not match this worker's configured target address.
    TargetAddrMismatch { expected: String, actual: String },
    /// Ticket `session_id` has already been consumed within its validity window.
    SessionReplayed { session_id: u128 },
}

impl fmt::Display for AttachTicketRejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ticket(err) => write!(f, "attach ticket verification failed: {err}"),
            Self::JobMismatch { expected, actual } => write!(
                f,
                "attach ticket job_id mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::TenantMismatch { expected, actual } => write!(
                f,
                "attach ticket tenant_id mismatch: expected {expected}, got {actual}"
            ),
            Self::EpochMismatch { expected, actual } => write!(
                f,
                "attach ticket epoch mismatch: expected {expected}, got {actual}"
            ),
            Self::KindMismatch { expected, actual } => write!(
                f,
                "attach ticket kind mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::TargetAddrMismatch { expected, actual } => write!(
                f,
                "attach ticket target_addr mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::SessionReplayed { session_id } => {
                write!(
                    f,
                    "attach ticket session_id {session_id:#034x} was replayed"
                )
            }
        }
    }
}

impl std::error::Error for AttachTicketRejectReason {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ticket(err) => Some(err),
            Self::JobMismatch { .. }
            | Self::TenantMismatch { .. }
            | Self::EpochMismatch { .. }
            | Self::KindMismatch { .. }
            | Self::TargetAddrMismatch { .. }
            | Self::SessionReplayed { .. } => None,
        }
    }
}

impl From<TicketError> for AttachTicketRejectReason {
    fn from(err: TicketError) -> Self {
        Self::Ticket(err)
    }
}

/// Request-scoped expectations checked against an attach ticket's signed claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequestContext {
    /// Expected target job identifier.
    pub job_id: JobId,
    /// Expected owning tenant identifier.
    pub tenant_id: u64,
    /// Expected placement epoch for the job on this worker.
    pub epoch: u64,
    /// Optional required interactive session kind (`Pty` or `Exec`).
    pub required_kind: Option<AttachTicketKind>,
}

#[derive(Debug)]
struct ReplayCache {
    entries: HashMap<u128, u64>,
    order: VecDeque<(u128, u64)>,
    capacity: usize,
}

impl ReplayCache {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: cap,
        }
    }

    fn purge_expired(&mut self, now_unix_ms: u64) {
        self.entries.retain(|_, exp| *exp > now_unix_ms);
        self.order
            .retain(|(sid, exp)| *exp > now_unix_ms && self.entries.get(sid) == Some(exp));
    }

    fn check_and_insert(
        &mut self,
        session_id: u128,
        exp_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<(), AttachTicketRejectReason> {
        self.purge_expired(now_unix_ms);

        if self.entries.contains_key(&session_id) {
            return Err(AttachTicketRejectReason::SessionReplayed { session_id });
        }

        while self.entries.len() >= self.capacity {
            if let Some((oldest_sid, oldest_exp)) = self.order.pop_front() {
                if self.entries.get(&oldest_sid) == Some(&oldest_exp) {
                    self.entries.remove(&oldest_sid);
                }
            } else {
                self.entries.clear();
                break;
            }
        }

        self.entries.insert(session_id, exp_unix_ms);
        self.order.push_back((session_id, exp_unix_ms));
        Ok(())
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Thread-safe worker attach ticket verifier and bounded single-use replay guard.
///
/// Shares an [`Arc<AttachTicketVerifier>`] so live signing key rotations (`add_key` /
/// `remove_key` / `replace_keys`) take effect immediately without recreating the guard.
pub struct WorkerAttachTicketGuard {
    verifier: Arc<AttachTicketVerifier>,
    expected_target_addr: Option<String>,
    replay_cache: Mutex<ReplayCache>,
}

impl fmt::Debug for WorkerAttachTicketGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerAttachTicketGuard")
            .field("expected_target_addr", &self.expected_target_addr)
            .field("active_replay_entries", &self.active_replay_entries())
            .finish_non_exhaustive()
    }
}

impl WorkerAttachTicketGuard {
    /// Creates a new attach ticket guard with [`DEFAULT_REPLAY_CACHE_CAPACITY`] and no
    /// `target_addr` binding.
    pub fn new(verifier: Arc<AttachTicketVerifier>) -> Self {
        Self {
            verifier,
            expected_target_addr: None,
            replay_cache: Mutex::new(ReplayCache::new(DEFAULT_REPLAY_CACHE_CAPACITY)),
        }
    }

    /// Binds this guard to require every ticket's `target_addr` to match `target_addr`.
    pub fn with_expected_target_addr(mut self, target_addr: impl Into<String>) -> Self {
        self.expected_target_addr = Some(target_addr.into());
        self
    }

    /// Overrides the bounded replay cache capacity (clamped to at least `1`).
    pub fn with_replay_capacity(mut self, capacity: usize) -> Self {
        self.replay_cache = Mutex::new(ReplayCache::new(capacity));
        self
    }

    /// Returns a reference to the underlying shared [`AttachTicketVerifier`].
    pub fn verifier(&self) -> &Arc<AttachTicketVerifier> {
        &self.verifier
    }

    /// Returns the configured expected `target_addr`, if any.
    pub fn expected_target_addr(&self) -> Option<&str> {
        self.expected_target_addr.as_deref()
    }

    /// Returns the number of `session_id` entries currently tracked in the replay cache.
    pub fn active_replay_entries(&self) -> usize {
        self.replay_cache
            .lock()
            .expect("WorkerAttachTicketGuard replay lock poisoned")
            .len()
    }

    /// Verifies `raw_ticket`'s Ed25519 signature, expiration at `now_unix_ms`, and claim bindings
    /// against `ctx` and `expected_target_addr`, then consumes its `session_id` for single-use
    /// replay protection.
    ///
    /// All claim checks execute before the replay cache is mutated, so mismatched or invalid
    /// probes never pollute or consume a valid ticket's `session_id`.
    pub fn verify_and_consume(
        &self,
        raw_ticket: &str,
        ctx: &AttachRequestContext,
        now_unix_ms: u64,
    ) -> Result<AttachTicketClaims, AttachTicketRejectReason> {
        let claims = self
            .verifier
            .verify(raw_ticket, &AttachTicketVerifyOptions::at(now_unix_ms))?;

        if claims.job_id != ctx.job_id {
            return Err(AttachTicketRejectReason::JobMismatch {
                expected: ctx.job_id,
                actual: claims.job_id,
            });
        }
        if claims.tenant_id != ctx.tenant_id {
            return Err(AttachTicketRejectReason::TenantMismatch {
                expected: ctx.tenant_id,
                actual: claims.tenant_id,
            });
        }
        if claims.epoch.0 != ctx.epoch {
            return Err(AttachTicketRejectReason::EpochMismatch {
                expected: ctx.epoch,
                actual: claims.epoch.0,
            });
        }
        if let Some(expected_kind) = ctx.required_kind
            && claims.kind != expected_kind
        {
            return Err(AttachTicketRejectReason::KindMismatch {
                expected: expected_kind,
                actual: claims.kind,
            });
        }
        if let Some(ref expected_addr) = self.expected_target_addr
            && &claims.target_addr != expected_addr
        {
            return Err(AttachTicketRejectReason::TargetAddrMismatch {
                expected: expected_addr.clone(),
                actual: claims.target_addr,
            });
        }

        let mut cache = self
            .replay_cache
            .lock()
            .expect("WorkerAttachTicketGuard replay lock poisoned");
        cache.check_and_insert(claims.session_id, claims.exp_unix_ms, now_unix_ms)?;

        Ok(claims)
    }
}
