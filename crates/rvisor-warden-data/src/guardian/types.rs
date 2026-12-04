use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use rvisor_protocol::FencingToken;

/// Default safety lead time before a lease's monotonic server-expiry deadline at which
/// [`super::LeaseGuardian`] triggers the guest freeze/stop (`now + safety_margin >= monotonic_deadline`).
pub const DEFAULT_SAFETY_MARGIN: Duration = Duration::from_secs(1);

/// Distributed lock/lease primitive kind tracked by [`super::LeaseGuardian`].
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

/// Active distributed lease/lock tracked by [`super::LeaseGuardian`] on behalf of a guest sandbox.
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
    pub(super) breach_fired: bool,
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

/// Fast local check result returned by [`super::LeaseGuardian::check_local`].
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

/// Callback invoked by [`super::LeaseGuardian`] when any held lease breaches its safe stop deadline.
pub type BreachCallback = Arc<dyn Fn(&DeadlineBreachEvent) + Send + Sync>;

/// Per-`object_id` storage avoiding any `String` allocation on single-resource fast-path lookups.
#[derive(Clone, Debug)]
pub(super) enum ObjectLeases {
    Single(HeldLeaseRecord),
    Many(HashMap<String, HeldLeaseRecord>),
}

impl ObjectLeases {
    #[inline]
    pub(super) fn get(&self, resource: &str) -> Option<&HeldLeaseRecord> {
        match self {
            Self::Single(rec) => (rec.resource == resource).then_some(rec),
            Self::Many(map) => map.get(resource),
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, resource: &str) -> Option<&mut HeldLeaseRecord> {
        match self {
            Self::Single(rec) => (rec.resource == resource).then_some(rec),
            Self::Many(map) => map.get_mut(resource),
        }
    }

    pub(super) fn insert(&mut self, rec: HeldLeaseRecord) {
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
    pub(super) fn remove(&mut self, resource: &str) -> (Option<HeldLeaseRecord>, bool) {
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

    pub(super) fn for_each<F: FnMut(&HeldLeaseRecord)>(&self, mut f: F) {
        match self {
            Self::Single(rec) => f(rec),
            Self::Many(map) => {
                for rec in map.values() {
                    f(rec);
                }
            }
        }
    }

    pub(super) fn for_each_mut<F: FnMut(&mut HeldLeaseRecord)>(&mut self, mut f: F) {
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
pub(super) enum CachedStop {
    /// No active leases are held.
    None,
    /// At least one lease's `monotonic_deadline - safety_margin` underflowed (immediately due).
    Immediate,
    /// Earliest concrete monotonic instant at which any lease must trigger a guest stop.
    At(Instant),
}

pub(super) struct GuardianTable {
    pub(super) by_object: HashMap<u64, ObjectLeases>,
    pub(super) total_leases: usize,
    pub(super) unverified_count: usize,
    pub(super) earliest_server_deadline: Option<Instant>,
    pub(super) earliest_safe_stop: CachedStop,
}

impl GuardianTable {
    pub(super) fn new() -> Self {
        Self {
            by_object: HashMap::new(),
            total_leases: 0,
            unverified_count: 0,
            earliest_server_deadline: None,
            earliest_safe_stop: CachedStop::None,
        }
    }

    pub(super) fn recompute_earliest(&mut self) {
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

pub(super) struct GuardianInner {
    pub(super) table: RwLock<GuardianTable>,
    pub(super) on_breach: RwLock<Option<BreachCallback>>,
    pub(super) frozen: AtomicBool,
    pub(super) wake_lock: Mutex<u64>,
    pub(super) wake_cv: Condvar,
}

impl GuardianInner {
    pub(super) fn notify_watchdog(&self) {
        let mut seq = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake_cv.notify_all();
    }
}
