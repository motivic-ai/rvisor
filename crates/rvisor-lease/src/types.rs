//! Core lease, lock, fencing token, recall, and state-machine command types.

use std::fmt;

use rvisor_protocol::{LeaderTerm, WireError};

/// Maximum permitted UTF-8 byte length for a resource name or holder identifier (64 KiB).
pub const MAX_KEY_LEN: usize = 64 * 1024;

/// Monotonically increasing fencing token issued on each new lease/lock grant for a resource.
///
/// `FencingToken(0)` is the sentinel value indicating no grant has ever been issued; valid grants
/// start at `FencingToken(1)` and strictly increase per resource across expiry, revocation,
/// release, and leader changes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct FencingToken(pub u64);

impl FencingToken {
    /// Sentinel zero token (never granted to any holder).
    pub const ZERO: Self = Self(0);

    /// Raw numeric token value.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Return the next strictly greater token, or `None` on `u64::MAX` overflow.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

impl fmt::Display for FencingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FencingToken({})", self.0)
    }
}

/// Lease / lock concurrency mode.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LeaseMode {
    /// Exclusive non-reentrant lock (`Lock`, exclusive file/directory lease).
    ///
    /// Grants only when no active holder exists. Even the current holder attempting to acquire
    /// again receives [`AcquireOutcome::Contended`].
    Exclusive = 1,
    /// Exclusive reentrant lock (`RLock`).
    ///
    /// Grants when no active holder exists, or when the same holder already holds the resource in
    /// `Reentrant` mode (incrementing `reentrant_depth` up to `max_reentrant_depth`, keeping the
    /// same [`FencingToken`], and refreshing TTL).
    Reentrant = 2,
    /// Shared lock (`RWLock` read lock, shared-write volume lease).
    ///
    /// Multiple distinct holders may hold `Shared` simultaneously, each receiving its own
    /// monotonic [`FencingToken`] and independent TTL. Conflicts with `Exclusive` and `Reentrant`.
    /// The same holder acquiring `Shared` again increments its `reentrant_depth` (up to
    /// `max_reentrant_depth`), keeps the same [`FencingToken`], and refreshes TTL.
    ///
    /// # O(1) Per-Resource Fencing History
    /// Each resource retains O(1) fencing history (`last_token`, `last_holder`, and
    /// `last_disposition`) rather than unbounded per-token history. Consequently:
    /// - If a `Shared` lease with an older token (`token < last_token`, because another concurrent
    ///   `Shared` holder acquired a newer token afterwards) expires or is released, subsequent
    ///   `check`/`renew`/`release` calls for that non-active older token report
    ///   [`LeaseCheckError::Taken`] referencing `last_token`.
    /// - Only the holder of `last_token` (when no newer token has been granted since) receives
    ///   [`LeaseCheckError::Expired`] upon expiry or [`LeaseCheckError::NotHeld`] after release.
    /// - While an older `Shared` token is still actively held by holder `H`, calls by a different
    ///   holder `H' != H` presenting `H`'s active token return [`LeaseCheckError::NotHeld`].
    Shared = 3,
}

impl LeaseMode {
    /// Encode as a stable 1-byte wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode from a 1-byte wire discriminant.
    pub const fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Exclusive),
            2 => Ok(Self::Reentrant),
            3 => Ok(Self::Shared),
            other => Err(WireError::InvalidDiscriminant {
                field: "lease_mode",
                value: other as u64,
            }),
        }
    }
}

/// Configuration parameters governing a [`crate::LeaseEngine`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeaseConfig {
    /// Default lease TTL in milliseconds used when a caller passes `ttl_ms == 0`.
    pub default_ttl_ms: u64,
    /// Maximum permitted lease TTL in milliseconds. Requests larger than `max_ttl_ms` are clamped
    /// to `max_ttl_ms` (if `max_ttl_ms == 0`, no upper clamp is applied).
    pub max_ttl_ms: u64,
    /// Silence window in milliseconds before a recalled holder that stops reporting forward
    /// progress is forcibly revoked.
    pub recall_silence_ms: u64,
    /// Grace extension in milliseconds applied to all active lease and recall deadlines on a
    /// leader change.
    pub leader_grace_ms: u64,
    /// Maximum nesting depth allowed for `Reentrant` (and nested same-holder `Shared`) leases.
    ///
    /// - For [`LeaseMode::Reentrant`], `0` disables reentrant locks entirely (initial `acquire`
    ///   fails with [`LeaseError::MaxReentrantDepthExceeded`] without creating resource state),
    ///   and `1` permits single-level acquisition without nested re-entry.
    /// - For [`LeaseMode::Shared`], distinct holders may always acquire at depth `1`; this limit
    ///   caps same-holder nested re-entry (so values `0` or `1` forbid same-holder nesting beyond
    ///   depth `1`).
    /// - For [`LeaseMode::Exclusive`], this setting has no effect (depth is always `1` and
    ///   re-entry always contends).
    pub max_reentrant_depth: u32,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            default_ttl_ms: 30_000,
            max_ttl_ms: 300_000,
            recall_silence_ms: 5_000,
            leader_grace_ms: 10_000,
            max_reentrant_depth: 256,
        }
    }
}

/// Active lease grant returned on successful acquire, renew, or check.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LeaseGrant {
    /// Strictly monotonic per-resource fencing token assigned to this grant.
    pub fencing_token: FencingToken,
    /// Concurrency mode of this grant.
    pub mode: LeaseMode,
    /// Timestamp (ms) when this grant was originally acquired.
    pub acquired_at_ms: u64,
    /// Effective expiration timestamp (ms), accounting for pauses and leader-change grace.
    pub expires_at_ms: u64,
    /// Current nesting depth (`1` for non-reentrant or single acquire; `>= 1` while active).
    pub reentrant_depth: u32,
}

/// Result of a successful [`crate::LeaseEngine::check`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LeaseCheckOk {
    /// Current grant details (with effective expiry).
    pub grant: LeaseGrant,
    /// `true` if a recall has been issued for this lease and the holder should flush and release.
    pub recall_pending: bool,
}

/// Result of a successful [`crate::LeaseEngine::release`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ReleaseOutcome {
    /// Remaining nesting depth after this release (`0` when fully released).
    pub remaining_depth: u32,
    /// `true` if the holder no longer holds any lease on the resource.
    pub fully_released: bool,
}

/// Outcome of a valid [`crate::LeaseEngine::acquire`] call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AcquireOutcome {
    /// Lease was granted (or reentered/refreshed).
    Granted(LeaseGrant),
    /// Resource is currently held in a conflicting mode or by another holder.
    Contended {
        /// Highest active fencing token among the currently contending holders.
        current_token: FencingToken,
        /// Latest effective deadline (ms) among currently contending holders.
        expires_at_ms: u64,
        /// Sorted list of active holder identifiers causing contention.
        holders: Vec<String>,
    },
}

/// Error returned by [`crate::LeaseEngine::check`], [`crate::LeaseEngine::renew`], and
/// [`crate::LeaseEngine::release`] when the caller does not actively hold the given token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeaseCheckError {
    /// This holder's grant expired (or was revoked on recall silence timeout) and NO newer
    /// fencing token has been granted on this resource since.
    Expired {
        /// Effective deadline (ms) at which the grant expired or timed out.
        expired_at_ms: u64,
        /// The holder's expired fencing token (which is also the resource's latest token).
        last_token: FencingToken,
    },
    /// Another grant with a strictly newer fencing token (`> caller_token`) was issued on this
    /// resource (whether still active or already released/expired).
    Taken {
        /// Most recent fencing token issued on this resource.
        current_token: FencingToken,
        /// Holder that received `current_token`.
        current_holder: String,
    },
    /// Explicitly released by the holder with no subsequent grant, or unknown resource/token.
    NotHeld,
}

impl fmt::Display for LeaseCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired {
                expired_at_ms,
                last_token,
            } => write!(
                f,
                "lease expired at {expired_at_ms} ms (last token {last_token})"
            ),
            Self::Taken {
                current_token,
                current_holder,
            } => write!(f, "lease taken by {current_holder:?} with {current_token}"),
            Self::NotHeld => write!(f, "lease not held"),
        }
    }
}

impl std::error::Error for LeaseCheckError {}

/// Validation or limit error returned by [`crate::LeaseEngine::acquire`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeaseError {
    /// Resource name was empty.
    EmptyResource,
    /// Holder identifier was empty.
    EmptyHolder,
    /// Resource or holder string exceeded [`MAX_KEY_LEN`].
    KeyTooLong {
        field: &'static str,
        len: usize,
        max: usize,
    },
    /// Resolved TTL was zero (caller passed `0` and `config.default_ttl_ms == 0`).
    InvalidTtl(u64),
    /// Reentrant (or nested shared) acquisition exceeded `config.max_reentrant_depth`.
    MaxReentrantDepthExceeded { max: u32 },
    /// Per-resource fencing token counter reached `u64::MAX`.
    TokenExhausted,
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyResource => write!(f, "lease resource name must not be empty"),
            Self::EmptyHolder => write!(f, "lease holder identifier must not be empty"),
            Self::KeyTooLong { field, len, max } => {
                write!(f, "lease {field} length {len} exceeds maximum {max} bytes")
            }
            Self::InvalidTtl(ttl) => write!(f, "invalid lease TTL: {ttl} ms"),
            Self::MaxReentrantDepthExceeded { max } => {
                write!(f, "reentrant lease depth exceeded maximum ({max})")
            }
            Self::TokenExhausted => write!(f, "per-resource fencing token counter exhausted"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Active recall state attached to a lease.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RecallState {
    /// Timestamp (ms) when recall was first issued.
    pub issued_at_ms: u64,
    /// Base silence deadline (ms) before pause and leader-grace extensions.
    pub silence_deadline_ms: u64,
    /// Last reported remaining bytes to flush, used to verify forward progress.
    pub last_bytes_remaining: Option<u64>,
    /// Opaque caller-defined recall reason code (e.g. `RecallReason as u8` in `rvisor-infra-volume`).
    pub reason: u8,
}

/// Recall notification emitted for an active lease holder when a recall is initiated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecallNotice {
    /// Resource being recalled.
    pub resource: String,
    /// Active holder targeted by the recall.
    pub holder: String,
    /// Fencing token of the recalled lease.
    pub fencing_token: FencingToken,
    /// Mode of the recalled lease.
    pub mode: LeaseMode,
    /// Opaque caller-defined reason code.
    pub reason: u8,
    /// Timestamp (ms) when recall was issued.
    pub issued_at_ms: u64,
    /// Effective silence deadline (ms) at recall issuance time.
    pub silence_deadline_ms: u64,
}

/// Reason a lease was forcibly revoked by [`crate::LeaseEngine::tick`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RevokeReason {
    /// Lease TTL elapsed without renewal.
    Expired = 1,
    /// Holder failed to release or report forward progress before the recall silence deadline.
    RecallTimeout = 2,
}

impl RevokeReason {
    /// Encode as a stable 1-byte discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode from a 1-byte discriminant.
    pub const fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Expired),
            2 => Ok(Self::RecallTimeout),
            other => Err(WireError::InvalidDiscriminant {
                field: "revoke_reason",
                value: other as u64,
            }),
        }
    }
}

/// Record describing a lease revoked during [`crate::LeaseEngine::tick`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevokedLease {
    /// Resource whose lease was revoked.
    pub resource: String,
    /// Holder whose lease was revoked.
    pub holder: String,
    /// Fencing token of the revoked lease.
    pub fencing_token: FencingToken,
    /// Mode of the revoked lease.
    pub mode: LeaseMode,
    /// Why the lease was revoked.
    pub reason: RevokeReason,
}

/// Deterministic command applied to [`crate::LeaseEngine::apply`] for WAL / Raft replication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeaseCommand {
    /// Acquire (or reenter/refresh) a lease on `resource` for `holder`.
    Acquire {
        resource: String,
        holder: String,
        mode: LeaseMode,
        ttl_ms: u64,
        now_ms: u64,
    },
    /// Renew an active lease held by `(holder, fencing_token)`.
    Renew {
        resource: String,
        holder: String,
        fencing_token: FencingToken,
        ttl_ms: u64,
        now_ms: u64,
    },
    /// Release (or decrement depth of) an active lease held by `(holder, fencing_token)`.
    Release {
        resource: String,
        holder: String,
        fencing_token: FencingToken,
        now_ms: u64,
    },
    /// Request recall of all currently active, non-recalled holders of `resource`.
    RequestRecall {
        resource: String,
        reason: u8,
        now_ms: u64,
    },
    /// Request recall of all currently active, non-recalled holders of `resource` except `exclude_holder`.
    RequestRecallExcept {
        resource: String,
        exclude_holder: String,
        reason: u8,
        now_ms: u64,
    },
    /// Report forward flush progress for a recalled lease held by `(holder, fencing_token)`,
    /// extending its silence deadline.
    ReportRecallProgress {
        resource: String,
        holder: String,
        fencing_token: FencingToken,
        bytes_remaining: u64,
        now_ms: u64,
    },
    /// Announce a planned pause (e.g. live migration) at `now_ms` excusing `holder`'s currently
    /// non-expired leases until `pause_until_ms`.
    AnnouncePause {
        holder: String,
        pause_until_ms: u64,
        now_ms: u64,
    },
    /// Notify the state machine of a consensus leader change, extending active deadlines by `leader_grace_ms`.
    LeaderChange { new_term: LeaderTerm, now_ms: u64 },
    /// Reap all leases expired or timed out on recall at `now_ms`.
    Tick { now_ms: u64 },
}

/// Deterministic outcome produced by [`crate::LeaseEngine::apply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LeaseEvent {
    Acquire(Result<AcquireOutcome, LeaseError>),
    Renew(Result<LeaseGrant, LeaseCheckError>),
    Release(Result<ReleaseOutcome, LeaseCheckError>),
    RecallRequested(Vec<RecallNotice>),
    RecallProgress(bool),
    PauseAnnounced,
    LeaderChanged {
        new_term: LeaderTerm,
        grace_until_ms: u64,
    },
    Ticked(Vec<RevokedLease>),
}
