//! Warden-side Lease-Expiry Guardian (`LeaseGuardian`) preventing split-brain when a sandbox
//! holds distributed locks/leases (`Lock`, `RLock`, `RWLock`).
//!
//! # Safety Invariant
//!
//! Wall-clock timestamps can jump forward or backward on NTP sync or snapshot restore. Therefore
//! [`LeaseGuardian`] enforces all local expiry decisions strictly on monotonic [`Instant`], firing
//! the registered freeze/stop callback (`on_deadline_breach`) **strictly before** the server-side
//! lease expires:
//!
//! ```text
//! now + safety_margin >= monotonic_deadline  ==>  FREEZE / STOP GUEST
//! ```
//!
//! # Performance & Control Seam
//!
//! - [`LeaseGuardian::check_local`] and [`LeaseGuardian::check_local_at`] perform an O(1) read-lock
//!   integer lookup (`object_id -> ObjectLeases`) with **zero heap allocation**, plus O(1)
//!   cached earliest-deadline tracking for [`LeaseGuardian::earliest_safe_stop_deadline`] and
//!   [`LeaseGuardian::effective_fence_deadline`] (clean integration seam for
//!   `rvisor_warden_control::LeaseFence`).
//! - [`LeaseGuardian::poll_deadlines_at`] supports 100% deterministic manual-time testing without
//!   sleeps, while [`LeaseGuardian::spawn_watchdog`] runs a condition-variable watchdog thread
//!   that sleeps directly until the exact earliest safe stop deadline and joins cleanly on `Drop`.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::FencingToken;

use super::error::WardenDataError;

/// Default safety lead time before a lease's monotonic server-expiry deadline at which
/// [`LeaseGuardian`] triggers the guest freeze/stop (`now + safety_margin >= monotonic_deadline`).
pub const DEFAULT_SAFETY_MARGIN: Duration = Duration::from_secs(1);

/// Distributed lock/lease primitive kind tracked by [`LeaseGuardian`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LeaseKind {
    /// Exclusive distributed lock (`Lock`).
    Lock = 1,
    /// Reentrant distributed lock (`RLock`).
    RLock = 2,
    /// Shared (reader) side of a distributed read-write lock (`RWLock`).
    RWLockRead = 3,
    /// Exclusive (writer) side of a distributed read-write lock (`RWLock`).
    RWLockWrite = 4,
}

impl LeaseKind {
    /// Decode a wire/snapshot discriminant byte into [`LeaseKind`].
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Lock),
            2 => Some(Self::RLock),
            3 => Some(Self::RWLockRead),
            4 => Some(Self::RWLockWrite),
            _ => None,
        }
    }
}

/// Active distributed lease/lock tracked by [`LeaseGuardian`] on behalf of a guest sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeldLeaseRecord {
    pub object_id: u64,
    pub resource: String,
    pub kind: LeaseKind,
    pub fencing_token: FencingToken,
    /// Monotonic local deadline corresponding to server-side expiry (immune to wall-clock jumps).
    pub monotonic_deadline: Instant,
    /// Informational server wall-clock expiry in Unix milliseconds (persisted in resume snapshots).
    pub wall_deadline_ms: u64,
    /// Safety lead time before `monotonic_deadline` at which the warden must freeze/stop the guest.
    pub safety_margin: Duration,
    /// Reentrant acquisition count (`1` for `Lock`/`RWLock`, `>= 1` for `RLock`).
    pub reentrant_depth: u32,
    /// Set on snapshot resume until the warden re-verifies this lease with the server.
    pub needs_verification: bool,
    /// Internal flag preventing duplicate breach callback storms for the same lease generation.
    breach_fired: bool,
}

impl HeldLeaseRecord {
    /// Construct a new active lease record.
    pub fn new(
        object_id: u64,
        resource: impl Into<String>,
        kind: LeaseKind,
        fencing_token: FencingToken,
        monotonic_deadline: Instant,
        wall_deadline_ms: u64,
        safety_margin: Duration,
    ) -> Self {
        Self {
            object_id,
            resource: resource.into(),
            kind,
            fencing_token,
            monotonic_deadline,
            wall_deadline_ms,
            safety_margin,
            reentrant_depth: 1,
            needs_verification: false,
            breach_fired: false,
        }
    }

    /// Construct a resumed lease record marked as requiring server-side re-verification before use.
    pub fn new_pending_verification(
        object_id: u64,
        resource: impl Into<String>,
        kind: LeaseKind,
        fencing_token: FencingToken,
        anchor_now: Instant,
        wall_deadline_ms: u64,
        safety_margin: Duration,
    ) -> Self {
        Self {
            object_id,
            resource: resource.into(),
            kind,
            fencing_token,
            monotonic_deadline: anchor_now,
            wall_deadline_ms,
            safety_margin,
            reentrant_depth: 1,
            needs_verification: true,
            breach_fired: false,
        }
    }

    /// Set the reentrant acquisition depth (`>= 1`).
    pub const fn with_reentrant_depth(mut self, depth: u32) -> Self {
        self.reentrant_depth = if depth == 0 { 1 } else { depth };
        self
    }

    /// Monotonic instant at which the warden MUST freeze/stop the guest (`monotonic_deadline -
    /// safety_margin`), or `None` if subtracting `safety_margin` would underflow the monotonic
    /// epoch (meaning the safe deadline is already in the past).
    #[inline]
    pub fn safe_stop_deadline(&self) -> Option<Instant> {
        self.monotonic_deadline.checked_sub(self.safety_margin)
    }

    /// Returns `true` iff `now + safety_margin >= monotonic_deadline` (overflow-safe).
    #[inline]
    pub fn is_breached_at(&self, now: Instant) -> bool {
        match now.checked_add(self.safety_margin) {
            Some(guarded_now) => guarded_now >= self.monotonic_deadline,
            None => true,
        }
    }

    /// Remaining safe time before the warden must stop the guest (`Duration::ZERO` if breached).
    #[inline]
    pub fn remaining_safe_at(&self, now: Instant) -> Duration {
        match now.checked_add(self.safety_margin) {
            Some(guarded_now) => self
                .monotonic_deadline
                .saturating_duration_since(guarded_now),
            None => Duration::ZERO,
        }
    }

    /// Remaining time until the server-side `monotonic_deadline` (`Duration::ZERO` if expired).
    #[inline]
    pub fn remaining_until_server_expiry_at(&self, now: Instant) -> Duration {
        self.monotonic_deadline.saturating_duration_since(now)
    }
}

/// Fast local check result returned by [`LeaseGuardian::check_local`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LocalLeaseStatus {
    /// Lease is locally valid and strictly inside its safe window (`now + safety_margin <
    /// monotonic_deadline`).
    Valid {
        fencing_token: FencingToken,
        remaining_safe: Duration,
        remaining_until_server_expiry: Duration,
    },
    /// Lease was restored from a resume snapshot and MUST be re-verified with the server before
    /// guest execution may rely on it.
    NeedsVerification { fencing_token: FencingToken },
    /// Safe stop deadline has been reached (`now + safety_margin >= monotonic_deadline`).
    Expired { fencing_token: FencingToken },
    /// No lease is currently held for `(object_id, resource)`.
    NotHeld,
}

impl LocalLeaseStatus {
    /// Returns `true` only when the lease is locally valid and verified.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid { .. })
    }
}

/// Event delivered to the registered freeze/stop callback when a held lease reaches its safe stop
/// deadline (`now + safety_margin >= monotonic_deadline`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeadlineBreachEvent {
    pub object_id: u64,
    pub resource: String,
    pub kind: LeaseKind,
    pub fencing_token: FencingToken,
    pub monotonic_deadline: Instant,
    pub wall_deadline_ms: u64,
    pub safety_margin: Duration,
    pub detected_at: Instant,
}

/// Callback invoked by [`LeaseGuardian`] when any held lease breaches its safe stop deadline.
pub type BreachCallback = Arc<dyn Fn(&DeadlineBreachEvent) + Send + Sync>;

/// Per-`object_id` storage avoiding any `String` allocation on single-resource fast-path lookups.
#[derive(Clone, Debug)]
enum ObjectLeases {
    Single(HeldLeaseRecord),
    Many(HashMap<String, HeldLeaseRecord>),
}

impl ObjectLeases {
    #[inline]
    fn get(&self, resource: &str) -> Option<&HeldLeaseRecord> {
        match self {
            Self::Single(rec) => (rec.resource == resource).then_some(rec),
            Self::Many(map) => map.get(resource),
        }
    }

    #[inline]
    fn get_mut(&mut self, resource: &str) -> Option<&mut HeldLeaseRecord> {
        match self {
            Self::Single(rec) => (rec.resource == resource).then_some(rec),
            Self::Many(map) => map.get_mut(resource),
        }
    }

    fn insert(&mut self, rec: HeldLeaseRecord) {
        match self {
            Self::Single(existing) if existing.resource == rec.resource => {
                *existing = rec;
            }
            Self::Single(_) => {
                let prev = match std::mem::replace(self, Self::Many(HashMap::new())) {
                    Self::Single(p) => p,
                    Self::Many(_) => unreachable!(),
                };
                if let Self::Many(map) = self {
                    map.insert(prev.resource.clone(), prev);
                    map.insert(rec.resource.clone(), rec);
                }
            }
            Self::Many(map) => {
                map.insert(rec.resource.clone(), rec);
            }
        }
    }

    /// Remove `resource`, returning `(removed_record, bucket_now_empty)`.
    fn remove(&mut self, resource: &str) -> (Option<HeldLeaseRecord>, bool) {
        match self {
            Self::Single(rec) if rec.resource == resource => {
                let dummy = Self::Many(HashMap::new());
                let prev = match std::mem::replace(self, dummy) {
                    Self::Single(r) => r,
                    Self::Many(_) => unreachable!(),
                };
                (Some(prev), true)
            }
            Self::Single(_) => (None, false),
            Self::Many(map) => {
                let removed = map.remove(resource);
                let empty = map.is_empty();
                (removed, empty)
            }
        }
    }

    fn for_each<F: FnMut(&HeldLeaseRecord)>(&self, mut f: F) {
        match self {
            Self::Single(rec) => f(rec),
            Self::Many(map) => {
                for rec in map.values() {
                    f(rec);
                }
            }
        }
    }

    fn for_each_mut<F: FnMut(&mut HeldLeaseRecord)>(&mut self, mut f: F) {
        match self {
            Self::Single(rec) => f(rec),
            Self::Many(map) => {
                for rec in map.values_mut() {
                    f(rec);
                }
            }
        }
    }
}

/// Cached earliest safe stop deadline across all active leases.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CachedStop {
    /// No active leases are held.
    None,
    /// At least one lease's `monotonic_deadline - safety_margin` underflowed (immediately due).
    Immediate,
    /// Earliest concrete monotonic instant at which any lease must trigger a guest stop.
    At(Instant),
}

struct GuardianTable {
    by_object: HashMap<u64, ObjectLeases>,
    total_leases: usize,
    unverified_count: usize,
    earliest_server_deadline: Option<Instant>,
    earliest_safe_stop: CachedStop,
}

impl GuardianTable {
    fn new() -> Self {
        Self {
            by_object: HashMap::new(),
            total_leases: 0,
            unverified_count: 0,
            earliest_server_deadline: None,
            earliest_safe_stop: CachedStop::None,
        }
    }

    fn recompute_earliest(&mut self) {
        let mut min_server: Option<Instant> = None;
        let mut min_stop = CachedStop::None;
        let mut count = 0usize;
        let mut unverified = 0usize;

        for bucket in self.by_object.values() {
            bucket.for_each(|rec| {
                count += 1;
                if rec.needs_verification {
                    unverified += 1;
                }
                min_server = Some(match min_server {
                    Some(cur) => cur.min(rec.monotonic_deadline),
                    None => rec.monotonic_deadline,
                });
                if !rec.needs_verification && !rec.breach_fired {
                    min_stop = match (min_stop, rec.safe_stop_deadline()) {
                        (CachedStop::Immediate, _) | (_, None) => CachedStop::Immediate,
                        (CachedStop::None, Some(t)) => CachedStop::At(t),
                        (CachedStop::At(a), Some(b)) => CachedStop::At(a.min(b)),
                    };
                }
            });
        }
        self.total_leases = count;
        self.unverified_count = unverified;
        self.earliest_server_deadline = min_server;
        self.earliest_safe_stop = min_stop;
    }
}

struct GuardianInner {
    table: RwLock<GuardianTable>,
    on_breach: RwLock<Option<BreachCallback>>,
    frozen: AtomicBool,
    wake_lock: Mutex<u64>,
    wake_cv: Condvar,
}

impl GuardianInner {
    fn notify_watchdog(&self) {
        let mut seq = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake_cv.notify_all();
    }
}

/// Warden-side lease-expiry guardian enforcing monotonic freeze/stop deadlines strictly before
/// server-side lease TTL expiration.
#[derive(Clone)]
pub struct LeaseGuardian {
    inner: Arc<GuardianInner>,
}

impl fmt::Debug for LeaseGuardian {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("LeaseGuardian")
            .field("active_leases", &table.total_leases)
            .field("earliest_server_deadline", &table.earliest_server_deadline)
            .field("earliest_safe_stop", &table.earliest_safe_stop)
            .field("frozen", &self.is_frozen())
            .finish()
    }
}

impl Default for LeaseGuardian {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseGuardian {
    /// Create a new [`LeaseGuardian`] with no breach callback registered yet.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(GuardianInner {
                table: RwLock::new(GuardianTable::new()),
                on_breach: RwLock::new(None),
                frozen: AtomicBool::new(false),
                wake_lock: Mutex::new(0),
                wake_cv: Condvar::new(),
            }),
        }
    }

    /// Create a new [`LeaseGuardian`] with a freeze/stop callback invoked whenever any held lease
    /// reaches `now + safety_margin >= monotonic_deadline`.
    pub fn with_breach_callback(cb: BreachCallback) -> Self {
        let g = Self::new();
        g.set_breach_callback(cb);
        g
    }

    /// Install or replace the freeze/stop breach callback.
    pub fn set_breach_callback(&self, cb: BreachCallback) {
        *self
            .inner
            .on_breach
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    /// Register a newly acquired distributed lease (`Lock`, `RLock`, `RWLockRead`, `RWLockWrite`).
    ///
    /// - Rejects `safety_margin == Duration::ZERO` so every lease enforces a strictly-before-expiry
    ///   stop lead time.
    /// - Rejects fencing-token regressions (`fencing_token < existing.fencing_token`) for the same
    ///   `(object_id, resource)`.
    /// - Rejects equal-token overwrites for non-reentrant leases (`Lock`, `RWLockRead`,
    ///   `RWLockWrite`) or kind mismatches.
    /// - For [`LeaseKind::RLock`] re-entry with the same `fencing_token`, increments
    ///   `reentrant_depth` and advances the deadline if newer.
    pub fn register_lease(&self, record: HeldLeaseRecord) -> Result<(), WardenDataError> {
        if record.safety_margin.is_zero() {
            return Err(WardenDataError::InvalidRequest(
                "lease safety_margin must be > 0".into(),
            ));
        }
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = table.by_object.get_mut(&record.object_id) {
                if let Some(existing) = bucket.get_mut(&record.resource) {
                    if record.fencing_token < existing.fencing_token {
                        return Err(WardenDataError::StaleFencingToken {
                            object_id: record.object_id,
                            resource: record.resource,
                            expected: existing.fencing_token,
                            got: record.fencing_token,
                        });
                    }
                    if record.fencing_token == existing.fencing_token {
                        if record.kind == LeaseKind::RLock && existing.kind == LeaseKind::RLock {
                            existing.reentrant_depth = existing.reentrant_depth.saturating_add(1);
                            if record.monotonic_deadline > existing.monotonic_deadline {
                                existing.monotonic_deadline = record.monotonic_deadline;
                                existing.wall_deadline_ms = record.wall_deadline_ms;
                                existing.breach_fired = false;
                            }
                            existing.safety_margin =
                                existing.safety_margin.max(record.safety_margin);
                            existing.needs_verification |= record.needs_verification;
                        } else {
                            return Err(WardenDataError::StaleFencingToken {
                                object_id: record.object_id,
                                resource: record.resource,
                                expected: existing.fencing_token,
                                got: record.fencing_token,
                            });
                        }
                    } else {
                        bucket.insert(record);
                    }
                } else {
                    bucket.insert(record);
                }
            } else {
                table
                    .by_object
                    .insert(record.object_id, ObjectLeases::Single(record));
            }
            table.recompute_earliest();
        }
        self.inner.notify_watchdog();
        Ok(())
    }

    /// Extend an existing held lease's monotonic and wall-clock deadlines upon server renewal.
    ///
    /// Rejects unknown leases, mismatched/stale fencing tokens, `safety_margin == Duration::ZERO`,
    /// and backwards deadline regressions (`new_monotonic_deadline < existing.monotonic_deadline`).
    pub fn renew_lease(
        &self,
        object_id: u64,
        resource: &str,
        fencing_token: FencingToken,
        new_monotonic_deadline: Instant,
        new_wall_deadline_ms: u64,
        new_safety_margin: Option<Duration>,
    ) -> Result<(), WardenDataError> {
        if let Some(margin) = new_safety_margin
            && margin.is_zero()
        {
            return Err(WardenDataError::InvalidRequest(
                "lease safety_margin must be > 0".into(),
            ));
        }
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            let Some(bucket) = table.by_object.get_mut(&object_id) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            let Some(rec) = bucket.get_mut(resource) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            if fencing_token != rec.fencing_token {
                return Err(WardenDataError::StaleFencingToken {
                    object_id,
                    resource: resource.to_owned(),
                    expected: rec.fencing_token,
                    got: fencing_token,
                });
            }
            if new_monotonic_deadline < rec.monotonic_deadline {
                return Err(WardenDataError::InvalidRequest(format!(
                    "renew_lease cannot move monotonic_deadline backwards for object={object_id} resource={resource:?}"
                )));
            }
            rec.monotonic_deadline = new_monotonic_deadline;
            rec.wall_deadline_ms = new_wall_deadline_ms;
            if let Some(margin) = new_safety_margin {
                rec.safety_margin = margin;
            }
            rec.needs_verification = false;
            rec.breach_fired = false;
            table.recompute_earliest();
        }
        self.inner.notify_watchdog();
        Ok(())
    }

    /// Update an existing held lease's deadline from an authoritative server `LockRenew` reply,
    /// permitting a shorter renewed TTL so local expiry enforcement remains strictly conservative.
    pub(crate) fn apply_server_renew(
        &self,
        object_id: u64,
        resource: &str,
        fencing_token: FencingToken,
        new_monotonic_deadline: Instant,
        new_wall_deadline_ms: u64,
    ) -> Result<(), WardenDataError> {
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            let Some(bucket) = table.by_object.get_mut(&object_id) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            let Some(rec) = bucket.get_mut(resource) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            if fencing_token != rec.fencing_token {
                return Err(WardenDataError::StaleFencingToken {
                    object_id,
                    resource: resource.to_owned(),
                    expected: rec.fencing_token,
                    got: fencing_token,
                });
            }
            rec.monotonic_deadline = new_monotonic_deadline;
            rec.wall_deadline_ms = new_wall_deadline_ms;
            rec.needs_verification = false;
            rec.breach_fired = false;
            table.recompute_earliest();
        }
        self.inner.notify_watchdog();
        Ok(())
    }

    /// Authoritatively apply a server-confirmed `LockAcquire` reply.
    ///
    /// Unlike [`Self::register_lease`], this accepts same-holder equal-token re-entry for any
    /// server-reentrant lock mode (including `RWLock` `Shared` re-entry and pre-authorized
    /// `RLock` objects acquired with `LockMode::Exclusive`, which the server coerces to
    /// `Reentrant`), updating `reentrant_depth` and the conservative send-anchored deadline from
    /// the server reply.
    pub(crate) fn apply_server_acquire(
        &self,
        record: HeldLeaseRecord,
    ) -> Result<(), WardenDataError> {
        if record.safety_margin.is_zero() {
            return Err(WardenDataError::InvalidRequest(
                "safety_margin must be non-zero".into(),
            ));
        }
        let frozen = self.is_frozen();
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = table.by_object.get_mut(&record.object_id) {
                if let Some(existing) = bucket.get_mut(&record.resource) {
                    if record.fencing_token < existing.fencing_token {
                        return Err(WardenDataError::StaleFencingToken {
                            object_id: record.object_id,
                            resource: record.resource,
                            expected: existing.fencing_token,
                            got: record.fencing_token,
                        });
                    }
                    if record.fencing_token == existing.fencing_token {
                        if record.kind == LeaseKind::RLock {
                            existing.kind = LeaseKind::RLock;
                        }
                        existing.reentrant_depth = record.reentrant_depth.max(1);
                        existing.monotonic_deadline = record.monotonic_deadline;
                        existing.wall_deadline_ms = record.wall_deadline_ms;
                        existing.safety_margin = existing.safety_margin.max(record.safety_margin);
                        existing.needs_verification |= record.needs_verification;
                        if !frozen {
                            existing.breach_fired = false;
                        }
                    } else {
                        bucket.insert(record);
                    }
                } else {
                    bucket.insert(record);
                }
            } else {
                table
                    .by_object
                    .insert(record.object_id, ObjectLeases::Single(record));
            }
            table.recompute_earliest();
        }
        self.inner.notify_watchdog();
        Ok(())
    }

    /// Authoritatively apply a server-confirmed `LockRelease` reply using the server's reported
    /// `remaining_depth`.
    ///
    /// Keeps the lease tracked whenever `remaining_depth > 0` (regardless of `LeaseKind`, covering
    /// `RLock`, pre-authorized `RLock`, and reentrant `RWLock` `Shared` holds) and removes it only
    /// once `remaining_depth == 0`.
    pub(crate) fn apply_server_release(
        &self,
        object_id: u64,
        resource: &str,
        fencing_token: FencingToken,
        remaining_depth: u32,
    ) -> Result<bool, WardenDataError> {
        let removed_completely = {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            let Some(bucket) = table.by_object.get_mut(&object_id) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            let Some(rec) = bucket.get_mut(resource) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            if fencing_token != rec.fencing_token {
                return Err(WardenDataError::StaleFencingToken {
                    object_id,
                    resource: resource.to_owned(),
                    expected: rec.fencing_token,
                    got: fencing_token,
                });
            }
            if remaining_depth > 0 {
                rec.reentrant_depth = remaining_depth;
                false
            } else {
                let (_, empty) = bucket.remove(resource);
                if empty {
                    table.by_object.remove(&object_id);
                }
                table.recompute_earliest();
                true
            }
        };
        if removed_completely {
            self.inner.notify_watchdog();
        }
        Ok(removed_completely)
    }

    /// Mark a resume-restored lease as verified by the server with a fresh monotonic deadline.
    pub fn mark_verified(
        &self,
        object_id: u64,
        resource: &str,
        fencing_token: FencingToken,
        fresh_monotonic_deadline: Instant,
        fresh_wall_deadline_ms: u64,
    ) -> Result<(), WardenDataError> {
        self.renew_lease(
            object_id,
            resource,
            fencing_token,
            fresh_monotonic_deadline,
            fresh_wall_deadline_ms,
            None,
        )
    }

    /// Reject a resumed/handed-over lease that failed server-side verification (e.g., expired or
    /// taken by another holder during handover).
    ///
    /// Atomically drops the lease so it can never be resurrected, latches [`Self::is_frozen`] to
    /// `true`, and invokes the registered breach callback outside all internal locks.
    pub fn reject_unverified_lease(
        &self,
        object_id: u64,
        resource: &str,
        now: Instant,
    ) -> Option<DeadlineBreachEvent> {
        let rec = self.drop_lease(object_id, resource)?;
        let ev = DeadlineBreachEvent {
            object_id: rec.object_id,
            resource: rec.resource,
            kind: rec.kind,
            fencing_token: rec.fencing_token,
            monotonic_deadline: rec.monotonic_deadline,
            wall_deadline_ms: rec.wall_deadline_ms,
            safety_margin: rec.safety_margin,
            detected_at: now,
        };
        self.record_handover_expiry(std::slice::from_ref(&ev));
        Some(ev)
    }

    /// Latch [`Self::is_frozen`] and deliver breach events for leases that expired during a
    /// warden handover window (invoked outside all table locks).
    pub(crate) fn record_handover_expiry(&self, events: &[DeadlineBreachEvent]) {
        if events.is_empty() {
            return;
        }
        self.inner.frozen.store(true, Ordering::Release);
        let cb = self
            .inner
            .on_breach
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(callback) = cb {
            for ev in events {
                callback(ev);
            }
        }
        self.inner.notify_watchdog();
    }

    /// Release one acquisition of `(object_id, resource)`.
    ///
    /// For reentrant `RLock` with `reentrant_depth > 1`, decrements the depth and keeps the lease
    /// active; otherwise removes the lease completely. Returns `true` if the lease was fully
    /// removed (or `false` if still held with remaining reentrant depth).
    pub fn release_lease(
        &self,
        object_id: u64,
        resource: &str,
        fencing_token: Option<FencingToken>,
    ) -> Result<bool, WardenDataError> {
        let removed_completely = {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            let Some(bucket) = table.by_object.get_mut(&object_id) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            let Some(rec) = bucket.get_mut(resource) else {
                return Err(WardenDataError::LeaseNotFound {
                    object_id,
                    resource: resource.to_owned(),
                });
            };
            if let Some(tok) = fencing_token
                && tok != rec.fencing_token
            {
                return Err(WardenDataError::StaleFencingToken {
                    object_id,
                    resource: resource.to_owned(),
                    expected: rec.fencing_token,
                    got: tok,
                });
            }
            if rec.kind == LeaseKind::RLock && rec.reentrant_depth > 1 {
                rec.reentrant_depth -= 1;
                false
            } else {
                let (_, empty) = bucket.remove(resource);
                if empty {
                    table.by_object.remove(&object_id);
                }
                table.recompute_earliest();
                true
            }
        };
        if removed_completely {
            self.inner.notify_watchdog();
        }
        Ok(removed_completely)
    }

    /// Unconditionally drop a lease regardless of `reentrant_depth` (e.g. after server revocation).
    pub fn drop_lease(&self, object_id: u64, resource: &str) -> Option<HeldLeaseRecord> {
        let removed = {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            let bucket = table.by_object.get_mut(&object_id)?;
            let (rec, empty) = bucket.remove(resource);
            if empty {
                table.by_object.remove(&object_id);
            }
            if rec.is_some() {
                table.recompute_earliest();
            }
            rec
        };
        if removed.is_some() {
            self.inner.notify_watchdog();
        }
        removed
    }

    /// Remove EVERY held lease from this guardian (used on clone restore so a clone NEVER inherits
    /// any parent lease or lock).
    pub fn clear_all_leases(&self) {
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            table.by_object.clear();
            table.total_leases = 0;
            table.unverified_count = 0;
            table.earliest_server_deadline = None;
            table.earliest_safe_stop = CachedStop::None;
        }
        self.inner.frozen.store(false, Ordering::Release);
        self.inner.notify_watchdog();
    }

    /// O(1) local fast check using `Instant::now()` before or alongside a server check.
    #[inline]
    pub fn check_local(&self, object_id: u64, resource: &str) -> LocalLeaseStatus {
        self.check_local_at(object_id, resource, Instant::now())
    }

    /// O(1) local fast check at an explicit monotonic timestamp `now` (zero allocation,
    /// deterministic testability).
    #[inline]
    pub fn check_local_at(&self, object_id: u64, resource: &str, now: Instant) -> LocalLeaseStatus {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        let Some(bucket) = table.by_object.get(&object_id) else {
            return LocalLeaseStatus::NotHeld;
        };
        let Some(rec) = bucket.get(resource) else {
            return LocalLeaseStatus::NotHeld;
        };
        if rec.needs_verification {
            return LocalLeaseStatus::NeedsVerification {
                fencing_token: rec.fencing_token,
            };
        }
        if rec.is_breached_at(now) {
            return LocalLeaseStatus::Expired {
                fencing_token: rec.fencing_token,
            };
        }
        LocalLeaseStatus::Valid {
            fencing_token: rec.fencing_token,
            remaining_safe: rec.remaining_safe_at(now),
            remaining_until_server_expiry: rec.remaining_until_server_expiry_at(now),
        }
    }

    /// O(1) cached check reporting whether ANY active verified lease has breached its safe stop
    /// deadline at `now`.
    #[inline]
    pub fn any_breached_at(&self, now: Instant) -> bool {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        match table.earliest_safe_stop {
            CachedStop::None => false,
            CachedStop::Immediate => true,
            CachedStop::At(dl) => now >= dl,
        }
    }

    /// Earliest server-side `monotonic_deadline` across all currently held leases.
    pub fn earliest_deadline(&self) -> Option<Instant> {
        self.inner
            .table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .earliest_server_deadline
    }

    /// Earliest safe stop deadline (`monotonic_deadline - safety_margin`) across all active
    /// verified leases — the primary integration seam for `rvisor_warden_control::LeaseFence`.
    ///
    /// Returns `Some(Instant::now())` if an active lease's safe stop deadline underflowed the
    /// monotonic epoch (immediately due), or `None` if no active verified leases are held.
    pub fn earliest_safe_stop_deadline(&self) -> Option<Instant> {
        self.earliest_safe_stop_deadline_at(Instant::now())
    }

    /// Deterministic version of [`Self::earliest_safe_stop_deadline`] anchored at `now`.
    pub fn earliest_safe_stop_deadline_at(&self, now: Instant) -> Option<Instant> {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        match table.earliest_safe_stop {
            CachedStop::None => None,
            CachedStop::Immediate => Some(now),
            CachedStop::At(t) => Some(t),
        }
    }

    /// Combine a warden sandbox's existing `rvisor_warden_control::LeaseFence::deadline()` with
    /// this guardian's [`Self::earliest_safe_stop_deadline`], returning whichever stop deadline
    /// occurs first so the warden always freezes before either the placement lease OR any held
    /// distributed data lock expires.
    ///
    /// Fails closed when [`Self::has_unverified_leases`] is `true` (e.g. immediately after
    /// `restore_resume` before server verification completes), returning `Some(now)` (or an even
    /// earlier `sandbox_fence_deadline`) so guest execution cannot proceed until every restored
    /// lease is verified or dropped.
    pub fn effective_fence_deadline(
        &self,
        sandbox_fence_deadline: Option<Instant>,
    ) -> Option<Instant> {
        self.effective_fence_deadline_at(sandbox_fence_deadline, Instant::now())
    }

    /// Deterministic version of [`Self::effective_fence_deadline`].
    ///
    /// Fails closed to `Some(now)` (or earlier `sandbox_fence_deadline`) whenever any restored
    /// lease still requires server verification.
    pub fn effective_fence_deadline_at(
        &self,
        sandbox_fence_deadline: Option<Instant>,
        now: Instant,
    ) -> Option<Instant> {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        let data_deadline = if table.unverified_count > 0 {
            Some(now)
        } else {
            match table.earliest_safe_stop {
                CachedStop::None => None,
                CachedStop::Immediate => Some(now),
                CachedStop::At(t) => Some(t),
            }
        };
        match (sandbox_fence_deadline, data_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Remaining safe milliseconds until the earliest held lease forces a guest freeze (suitable
    /// for feeding into `rvisor_warden_control::LeaseFence::from_instant_and_ms`).
    ///
    /// Fails closed to `Some(0)` whenever any restored lease still requires server verification.
    pub fn fence_remaining_ms_at(&self, now: Instant) -> Option<u64> {
        let stop = self.effective_fence_deadline_at(None, now)?;
        let rem = stop.saturating_duration_since(now);
        Some(u64::try_from(rem.as_millis()).unwrap_or(u64::MAX))
    }

    /// Scan active leases against `Instant::now()`, invoking `on_deadline_breach` (outside locks)
    /// for every newly breached lease (`now + safety_margin >= monotonic_deadline`).
    pub fn poll_deadlines(&self) -> Vec<DeadlineBreachEvent> {
        self.poll_deadlines_at(Instant::now())
    }

    /// Deterministic manual-time deadline poll at `now`.
    ///
    /// Fires the registered freeze/stop callback outside all internal locks for each active
    /// verified lease where `now + safety_margin >= monotonic_deadline` (once per lease
    /// generation; renewing the lease re-arms monitoring).
    pub fn poll_deadlines_at(&self, now: Instant) -> Vec<DeadlineBreachEvent> {
        // Fast path: check cached earliest safe stop under a shared read lock first!
        {
            let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
            match table.earliest_safe_stop {
                CachedStop::None => return Vec::new(),
                CachedStop::At(dl) if now < dl => return Vec::new(),
                CachedStop::Immediate | CachedStop::At(_) => {}
            }
        }

        let mut events = Vec::new();
        {
            let mut table = self.inner.table.write().unwrap_or_else(|e| e.into_inner());
            for bucket in table.by_object.values_mut() {
                bucket.for_each_mut(|rec| {
                    if !rec.needs_verification && !rec.breach_fired && rec.is_breached_at(now) {
                        rec.breach_fired = true;
                        events.push(DeadlineBreachEvent {
                            object_id: rec.object_id,
                            resource: rec.resource.clone(),
                            kind: rec.kind,
                            fencing_token: rec.fencing_token,
                            monotonic_deadline: rec.monotonic_deadline,
                            wall_deadline_ms: rec.wall_deadline_ms,
                            safety_margin: rec.safety_margin,
                            detected_at: now,
                        });
                    }
                });
            }
            if !events.is_empty() {
                table.recompute_earliest();
            }
        }

        if !events.is_empty() {
            self.inner.frozen.store(true, Ordering::Release);
            let cb = self
                .inner
                .on_breach
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(callback) = cb {
                for ev in &events {
                    callback(ev);
                }
            }
        }

        events
    }

    /// Returns `true` if a deadline breach has tripped the local freeze latch.
    pub fn is_frozen(&self) -> bool {
        self.inner.frozen.load(Ordering::Acquire)
    }

    /// Clear the local freeze latch (e.g. after guest pause/recovery or lease release).
    pub fn clear_frozen(&self) {
        self.inner.frozen.store(false, Ordering::Release);
    }

    /// Number of leases currently tracked (including unverified resumed leases).
    pub fn active_lease_count(&self) -> usize {
        self.inner
            .table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .total_leases
    }

    /// Returns `true` if any restored lease is still awaiting server-side re-verification before
    /// guest execution may resume.
    pub fn has_unverified_leases(&self) -> bool {
        self.inner
            .table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .unverified_count
            > 0
    }

    /// Return all restored leases still awaiting server-side re-verification.
    pub fn unverified_leases(&self) -> Vec<HeldLeaseRecord> {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for bucket in table.by_object.values() {
            bucket.for_each(|rec| {
                if rec.needs_verification {
                    out.push(rec.clone());
                }
            });
        }
        out.sort_by(|a, b| {
            a.object_id
                .cmp(&b.object_id)
                .then(a.resource.cmp(&b.resource))
        });
        out
    }

    /// Return a deterministic clone of all currently held lease records (for snapshot capture).
    pub fn held_leases(&self) -> Vec<HeldLeaseRecord> {
        let table = self.inner.table.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(table.total_leases);
        for bucket in table.by_object.values() {
            bucket.for_each(|rec| out.push(rec.clone()));
        }
        out.sort_by(|a, b| {
            a.object_id
                .cmp(&b.object_id)
                .then(a.resource.cmp(&b.resource))
        });
        out
    }

    /// Spawn a background watchdog thread that sleeps on a condition variable until the exact
    /// [`Self::earliest_safe_stop_deadline`] (capped by `max_poll_interval`) and automatically
    /// calls [`Self::poll_deadlines`] to freeze the guest before any lease expires.
    ///
    /// Dropping the returned [`LeaseWatchdogHandle`] stops and joins the watchdog thread cleanly.
    pub fn spawn_watchdog(
        &self,
        max_poll_interval: Duration,
    ) -> Result<LeaseWatchdogHandle, WardenDataError> {
        let guardian = self.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let max_wait = max_poll_interval.max(Duration::from_millis(1));

        let thread = thread::Builder::new()
            .name("warden-lease-watchdog".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Acquire) {
                    // Sample the wake sequence BEFORE reading deadlines so any concurrent
                    // `register_lease` / `renew_lease` / `shutdown` notification occurring before
                    // we re-acquire `wake_lock` causes an immediate re-check instead of a lost
                    // wakeup!
                    let observed_seq = *guardian
                        .inner
                        .wake_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());

                    let _ = guardian.poll_deadlines();
                    if stop_thread.load(Ordering::Acquire) {
                        break;
                    }

                    let wait_dur = match guardian.earliest_safe_stop_deadline() {
                        Some(stop_at) => {
                            let rem = stop_at.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                continue;
                            }
                            rem.min(max_wait)
                        }
                        None => max_wait,
                    };

                    let seq_guard = guardian
                        .inner
                        .wake_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if stop_thread.load(Ordering::Acquire) {
                        break;
                    }
                    if *seq_guard != observed_seq {
                        continue;
                    }
                    let _ = guardian
                        .inner
                        .wake_cv
                        .wait_timeout(seq_guard, wait_dur)
                        .unwrap_or_else(|e| e.into_inner());
                }
            })?;

        Ok(LeaseWatchdogHandle {
            guardian: self.clone(),
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }
}

/// RAII handle for a running [`LeaseGuardian`] background watchdog thread.
///
/// Stops and joins the watchdog thread cleanly on [`Drop`].
pub struct LeaseWatchdogHandle {
    guardian: LeaseGuardian,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for LeaseWatchdogHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseWatchdogHandle")
            .field("stopped", &self.stop.load(Ordering::Acquire))
            .finish()
    }
}

impl LeaseWatchdogHandle {
    /// Stop and join the background watchdog thread. Idempotent.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.guardian.inner.notify_watchdog();
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LeaseWatchdogHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
