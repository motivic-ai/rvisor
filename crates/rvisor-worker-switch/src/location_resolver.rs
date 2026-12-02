//! Non-blocking location directory backed by a blocking [`LocationFetch`] source of truth.
//!
//! [`Switch`](crate::Switch) calls [`LocationLookup::lookup`] synchronously on the packet path
//! whenever its per-switch [`LocationCache`](crate::LocationCache) misses. Performing network
//! I/O inside `lookup` would stall every sandbox on the worker for the duration of the request.
//! [`ResolvingLocationDirectory`] sits between the switch and a slow directory: `lookup` only
//! touches an in-memory table under a short mutex critical section, while background resolver
//! threads perform blocking [`LocationFetch::fetch`] calls without holding any lock.
//!
//! # Staleness bounds
//!
//! Every positive entry tracks when it was fetched (or pushed via [`ResolvingLocationDirectory::insert`]):
//!
//! - **`refresh_after` (default 10 s):** once an entry reaches this age, `lookup` still returns
//!   the held entry (a stale hit) and enqueues a single background refresh. This bounds how long
//!   a moved job is tunnelled to its old worker when no `Moved` redirect arrives.
//! - **`max_stale` (default 60 s):** once an entry reaches this age without a successful refresh,
//!   `lookup` stops returning it and treats it as missing. A failing refresh leaves the old entry
//!   in place until `max_stale`. This bounds how long the dataplane survives a control-plane
//!   outage on what it already knows.
//!
//! # Bounded memory and queue
//!
//! - **`max_pending` (default 1024):** caps total outstanding fetches (queued plus in flight).
//!   When full, new misses are dropped and counted rather than growing the queue unboundedly.
//! - **`max_entries` (default 65 536):** caps total entries in the table (positive, negative,
//!   and error marks). This protects the worker against unbounded memory growth if a sandbox
//!   scans the address space for unknown job IDs (each unknown ID produces a negative entry).
//!   When full, expired negative/error marks and over-`max_stale` entries are swept first, then
//!   the least recently fetched entry is evicted. The cost of the bound is one linear sweep per
//!   expiry wave (amortized O(1)) and, under a flood exceeding `max_entries` within
//!   `negative_ttl`, eviction of older live entries (requiring one re-fetch and miss-drop per
//!   evicted active peer).
//!
//! # Clock
//!
//! Because [`LocationLookup::lookup`] takes no timestamp parameter, the directory owns a
//! [`MonotonicClock`] (`Arc<dyn MonotonicClock>`): [`SystemMonotonicClock`] in
//! [`ResolvingLocationDirectory::new`] and any injectable clock (such as
//! [`ManualClock`](crate::ManualClock)) in [`ResolvingLocationDirectory::with_clock`], matching
//! [`Switch`](crate::Switch) and [`LocationCache`](crate::LocationCache).
//!
//! # Lock order and shutdown
//!
//! Two mutexes exist and are never nested:
//! - `shared.inner`: guards the in-memory table, fetch-order queue, pending queue / in-flight
//!   set, stats counters, `stopped` flag, and optional `on_resolved` hook. Never held across
//!   [`LocationFetch::fetch`], condition-variable notifications, or the `on_resolved` hook.
//! - `threads`: guards the resolver thread [`JoinHandle`]s during shutdown. Worker threads never
//!   touch `threads`.
//!
//! Calling [`ResolvingLocationDirectory::stop`] or dropping the directory sets `stopped = true`,
//! drops all queued (not-yet-started) IDs, wakes idle resolver threads via the condition
//! variable, and joins every resolver thread. If a [`LocationFetch::fetch`] call is already in
//! flight, `Drop` / `stop` waits for it to return (on the fetcher's own timeout or cancellation
//! terms) and discards its result. No thread or shared state outlives the directory.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_protocol::{JobId, WorkerId};

use crate::location::{LocationEntry, LocationLookup};
use crate::switch::{MonotonicClock, SystemMonotonicClock};

/// Default age after which a positive entry triggers a background refresh while still being served.
pub const DEFAULT_REFRESH_AFTER: Duration = Duration::from_secs(10);
/// Default maximum age for serving a stale positive entry without a successful refresh.
pub const DEFAULT_MAX_STALE: Duration = Duration::from_secs(60);
/// Default duration for remembering a negative (`Ok(None)`) lookup result.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(1);
/// Default per-job backoff duration after a failed (`Err`) fetch.
pub const DEFAULT_ERROR_BACKOFF: Duration = Duration::from_millis(500);
/// Default cap on queued plus in-flight background fetches.
pub const DEFAULT_MAX_PENDING: usize = 1024;
/// Default cap on total entries held in the in-memory directory table.
pub const DEFAULT_MAX_ENTRIES: usize = 65_536;
/// Default number of background resolver threads.
pub const DEFAULT_WORKERS: usize = 2;

/// Error returned by [`LocationFetch::fetch`] when the upstream directory could not be queried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocationFetchError {
    message: String,
}

impl LocationFetchError {
    /// Construct a fetch error with a short human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Short description of why the directory query failed.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for LocationFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LocationFetchError {}

/// Blocking source of truth for job placement locations.
///
/// Implementations may perform network I/O; [`ResolvingLocationDirectory`] calls [`Self::fetch`]
/// exclusively from its background resolver threads with no internal lock held.
pub trait LocationFetch: Send + Sync {
    /// Query the directory for `job_id`.
    ///
    /// - `Ok(Some(entry))`: the job is placed at `entry`.
    /// - `Ok(None)`: the directory authoritatively reports no live placement for `job_id`.
    /// - `Err(err)`: the directory could not be reached or answered with an error.
    fn fetch(&self, job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError>;
}

/// Configuration for [`ResolvingLocationDirectory`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LocationResolverConfig {
    /// Age after which a positive entry is still served while a background refresh is enqueued.
    pub refresh_after: Duration,
    /// Maximum age after which an unrefreshed positive entry is no longer returned.
    pub max_stale: Duration,
    /// Duration to remember an authoritative `Ok(None)` result without re-fetching.
    pub negative_ttl: Duration,
    /// Per-job backoff after an `Err` fetch result before querying again.
    pub error_backoff: Duration,
    /// Maximum number of distinct job IDs queued or in flight simultaneously.
    pub max_pending: usize,
    /// Maximum total entries (positive, negative, and error marks) kept in memory.
    pub max_entries: usize,
    /// Number of background resolver threads (clamped to at least 1).
    pub workers: usize,
}

impl Default for LocationResolverConfig {
    fn default() -> Self {
        Self {
            refresh_after: DEFAULT_REFRESH_AFTER,
            max_stale: DEFAULT_MAX_STALE,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            error_backoff: DEFAULT_ERROR_BACKOFF,
            max_pending: DEFAULT_MAX_PENDING,
            max_entries: DEFAULT_MAX_ENTRIES,
            workers: DEFAULT_WORKERS,
        }
    }
}

/// Point-in-time snapshot of [`ResolvingLocationDirectory`] counters and occupancy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LocationResolverStats {
    /// Lookups answered from a fresh positive entry (age < `refresh_after`).
    pub hits: u64,
    /// Lookups answered from a stale positive entry (`refresh_after` <= age < `max_stale`).
    pub stale_hits: u64,
    /// Lookups (misses or stale refreshes) that enqueued a background fetch.
    pub misses_enqueued: u64,
    /// Lookups that wanted to enqueue a fetch but were dropped because `max_pending` was reached.
    pub misses_dropped_full: u64,
    /// Lookups suppressed by an active negative (`Ok(None)`) or error-backoff (`Err`) mark.
    pub negative_hits: u64,
    /// Background fetches that completed with `Ok(Some(_))`.
    pub fetches_ok: u64,
    /// Background fetches that completed with `Ok(None)`.
    pub fetches_not_found: u64,
    /// Background fetches that completed with `Err(_)`.
    pub fetches_failed: u64,
    /// Fetched or inserted entries discarded because their `epoch` was lower than the held entry.
    pub stale_epochs_discarded: u64,
    /// Entries evicted from the table to enforce `max_entries`.
    pub evictions: u64,
    /// Current total entries in the in-memory table (positive, negative, and error marks).
    pub entries: usize,
    /// Current number of job IDs queued or in flight in the resolver.
    pub pending: usize,
}

type WakeHook = Arc<dyn Fn(JobId) + Send + Sync>;

#[derive(Copy, Clone, Debug)]
struct ResolvedConfig {
    refresh_after_ms: u64,
    max_stale_ms: u64,
    negative_ttl_ms: u64,
    error_backoff_ms: u64,
    max_pending: usize,
    max_entries: usize,
}

impl ResolvedConfig {
    fn from_config(cfg: LocationResolverConfig) -> Self {
        Self {
            refresh_after_ms: duration_to_ms(cfg.refresh_after),
            max_stale_ms: duration_to_ms(cfg.max_stale),
            negative_ttl_ms: duration_to_ms(cfg.negative_ttl),
            error_backoff_ms: duration_to_ms(cfg.error_backoff),
            max_pending: cfg.max_pending,
            max_entries: cfg.max_entries,
        }
    }
}

fn duration_to_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Copy, Clone, Debug)]
enum EntryState {
    Positive {
        entry: LocationEntry,
        fetched_at_ms: u64,
        /// Earliest timestamp at which a refresh may be enqueued after a failed or stale-epoch
        /// refresh attempt. `0` means no backoff is active.
        retry_after_ms: u64,
        seq: u64,
    },
    Negative {
        expires_at_ms: u64,
        seq: u64,
    },
    Error {
        expires_at_ms: u64,
        seq: u64,
    },
}

impl EntryState {
    #[inline]
    fn seq(&self) -> u64 {
        match *self {
            Self::Positive { seq, .. } | Self::Negative { seq, .. } | Self::Error { seq, .. } => {
                seq
            }
        }
    }

    #[inline]
    fn dead_at_ms(&self, max_stale_ms: u64) -> u64 {
        match *self {
            Self::Positive { fetched_at_ms, .. } => fetched_at_ms.saturating_add(max_stale_ms),
            Self::Negative { expires_at_ms, .. } | Self::Error { expires_at_ms, .. } => {
                expires_at_ms
            }
        }
    }

    #[inline]
    fn is_dead_at(&self, now_ms: u64, max_stale_ms: u64) -> bool {
        now_ms >= self.dead_at_ms(max_stale_ms)
    }
}

#[derive(Copy, Clone, Debug)]
enum OutstandingState {
    Queued,
    InFlight {
        /// Monotonic table sequence number when this fetch was popped by a worker.
        start_seq: u64,
        /// Set by `invalidate` / `on_worker_departed` while this fetch is in flight so a
        /// pre-invalidation response is discarded on return.
        invalidated: bool,
    },
}

struct Inner {
    entries: HashMap<JobId, EntryState>,
    /// Generation-tagged fetch-order queue `(job_id, seq)` for O(1) amortized eviction of the
    /// least recently fetched entry once expired / over-`max_stale` entries have been swept.
    fetch_order: VecDeque<(JobId, u64)>,
    next_seq: u64,
    /// Conservative lower bound on `dead_at_ms` across all entries in `entries`. When
    /// `now_ms < min_expiry_ms`, no entry is expired or over-`max_stale`, so the Tier-1 sweep is
    /// skipped in O(1).
    min_expiry_ms: u64,
    pending_queue: VecDeque<JobId>,
    outstanding: HashMap<JobId, OutstandingState>,
    stats: LocationResolverStats,
    on_resolved: Option<WakeHook>,
    stopped: bool,
}

impl Inner {
    fn new(max_pending: usize) -> Self {
        let prealloc_pending = max_pending.min(DEFAULT_MAX_PENDING);
        Self {
            entries: HashMap::new(),
            fetch_order: VecDeque::new(),
            next_seq: 0,
            min_expiry_ms: u64::MAX,
            pending_queue: VecDeque::with_capacity(prealloc_pending),
            outstanding: HashMap::with_capacity(prealloc_pending),
            stats: LocationResolverStats::default(),
            on_resolved: None,
            stopped: false,
        }
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    /// Try to enqueue `job_id` for background resolution. Returns `true` if a worker should be
    /// notified on the condition variable after releasing the lock.
    fn try_enqueue(&mut self, job_id: JobId, max_pending: usize) -> bool {
        if self.stopped {
            return false;
        }
        if self.outstanding.contains_key(&job_id) {
            return false;
        }
        if self.outstanding.len() >= max_pending {
            self.stats.misses_dropped_full += 1;
            return false;
        }
        self.outstanding.insert(job_id, OutstandingState::Queued);
        self.pending_queue.push_back(job_id);
        self.stats.misses_enqueued += 1;
        true
    }

    /// Store `state` for `job_id`, enforcing `max_entries` when inserting a new key.
    /// Returns `true` if stored, or `false` if `max_entries == 0`.
    fn store_entry(
        &mut self,
        job_id: JobId,
        state: EntryState,
        now_ms: u64,
        cfg: &ResolvedConfig,
    ) -> bool {
        if cfg.max_entries == 0 {
            return false;
        }
        if !self.entries.contains_key(&job_id) && self.entries.len() >= cfg.max_entries {
            self.evict_for_insert(now_ms, cfg);
        }
        let seq = state.seq();
        let dead_at = state.dead_at_ms(cfg.max_stale_ms);
        self.entries.insert(job_id, state);
        self.fetch_order.push_back((job_id, seq));
        if dead_at < self.min_expiry_ms {
            self.min_expiry_ms = dead_at;
        }
        let compact_limit = cfg.max_entries.saturating_mul(2).saturating_add(64);
        if self.fetch_order.len() > compact_limit {
            self.compact_fetch_order();
        }
        true
    }

    /// Make room for at least one new entry:
    /// 1. Sweep all expired negative/error marks and over-`max_stale` positive entries first.
    /// 2. If still at or above `max_entries`, evict the least recently fetched entry.
    fn evict_for_insert(&mut self, now_ms: u64, cfg: &ResolvedConfig) {
        if now_ms >= self.min_expiry_ms {
            let max_stale_ms = cfg.max_stale_ms;
            let before = self.entries.len();
            let mut next_min = u64::MAX;
            self.entries.retain(|_, state| {
                if state.is_dead_at(now_ms, max_stale_ms) {
                    false
                } else {
                    let d = state.dead_at_ms(max_stale_ms);
                    if d < next_min {
                        next_min = d;
                    }
                    true
                }
            });
            let removed = before - self.entries.len();
            self.stats.evictions += removed as u64;
            self.min_expiry_ms = next_min;
        }

        if self.entries.len() < cfg.max_entries {
            return;
        }

        while let Some((cand_id, cand_seq)) = self.fetch_order.pop_front() {
            if self
                .entries
                .get(&cand_id)
                .is_some_and(|e| e.seq() == cand_seq)
            {
                self.entries.remove(&cand_id);
                self.stats.evictions += 1;
                return;
            }
        }

        // Fallback if fetch_order ever ran dry (unreachable under invariants, kept for totality).
        if let Some((&oldest_id, _)) = self.entries.iter().min_by_key(|(_, e)| e.seq()) {
            self.entries.remove(&oldest_id);
            self.stats.evictions += 1;
        }
    }

    fn compact_fetch_order(&mut self) {
        let entries = &self.entries;
        self.fetch_order
            .retain(|&(id, seq)| entries.get(&id).is_some_and(|e| e.seq() == seq));
    }
}

struct Shared {
    config: ResolvedConfig,
    fetcher: Arc<dyn LocationFetch>,
    clock: Arc<dyn MonotonicClock>,
    inner: Mutex<Inner>,
    cvar: Condvar,
}

impl Shared {
    // `lookup` runs on the switch's packet path: a panic elsewhere under this lock must not
    // become a panic there.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn worker_loop(self: Arc<Self>) {
        loop {
            let job_id = {
                let mut inner = self.lock();
                while !inner.stopped && inner.pending_queue.is_empty() {
                    inner = self.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                if inner.stopped {
                    return;
                }
                let Some(id) = inner.pending_queue.pop_front() else {
                    continue;
                };
                let start_seq = inner.next_seq;
                inner.outstanding.insert(
                    id,
                    OutstandingState::InFlight {
                        start_seq,
                        invalidated: false,
                    },
                );
                id
            };

            // Blocking directory query runs with NO lock held. A fetcher that panics is a failed
            // fetch: the id must not stay in flight for ever and the thread must survive.
            let result = catch_unwind(AssertUnwindSafe(|| self.fetcher.fetch(job_id)))
                .unwrap_or_else(|_| Err(LocationFetchError::new("location fetch panicked")));

            let wake_hook = {
                let mut inner = self.lock();
                let outstanding = inner.outstanding.remove(&job_id);
                if inner.stopped {
                    return;
                }
                let (start_seq, was_invalidated) = match outstanding {
                    Some(OutstandingState::InFlight {
                        start_seq,
                        invalidated,
                    }) => (start_seq, invalidated),
                    _ => (0, false),
                };

                let now = self.clock.now_ms();
                let cfg = self.config;

                if was_invalidated {
                    match result {
                        Ok(Some(_)) => inner.stats.fetches_ok += 1,
                        Ok(None) => inner.stats.fetches_not_found += 1,
                        Err(_) => inner.stats.fetches_failed += 1,
                    }
                    None
                } else {
                    match result {
                        Ok(Some(fetched)) => {
                            inner.stats.fetches_ok += 1;
                            let mut should_wake = false;
                            let mut reject_stale_epoch = false;
                            if let Some(EntryState::Positive {
                                entry: existing,
                                fetched_at_ms,
                                retry_after_ms,
                                ..
                            }) = inner.entries.get_mut(&job_id)
                            {
                                if fetched.epoch < existing.epoch {
                                    *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                    inner.stats.stale_epochs_discarded += 1;
                                    reject_stale_epoch = true;
                                } else {
                                    should_wake =
                                        now.saturating_sub(*fetched_at_ms) >= cfg.max_stale_ms;
                                }
                            } else {
                                should_wake = true;
                            }

                            if reject_stale_epoch {
                                None
                            } else {
                                let seq = inner.alloc_seq();
                                let stored = inner.store_entry(
                                    job_id,
                                    EntryState::Positive {
                                        entry: fetched,
                                        fetched_at_ms: now,
                                        retry_after_ms: 0,
                                        seq,
                                    },
                                    now,
                                    &cfg,
                                );
                                if should_wake && stored {
                                    inner.on_resolved.clone()
                                } else {
                                    None
                                }
                            }
                        }
                        Ok(None) => {
                            inner.stats.fetches_not_found += 1;
                            let newer_positive = matches!(
                                inner.entries.get(&job_id),
                                Some(EntryState::Positive { seq, .. }) if *seq > start_seq
                            );
                            if !newer_positive {
                                let seq = inner.alloc_seq();
                                inner.store_entry(
                                    job_id,
                                    EntryState::Negative {
                                        expires_at_ms: now.saturating_add(cfg.negative_ttl_ms),
                                        seq,
                                    },
                                    now,
                                    &cfg,
                                );
                            }
                            None
                        }
                        Err(_) => {
                            inner.stats.fetches_failed += 1;
                            if let Some(EntryState::Positive {
                                retry_after_ms,
                                seq,
                                ..
                            }) = inner.entries.get_mut(&job_id)
                            {
                                if *seq <= start_seq {
                                    *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                }
                            } else {
                                let seq = inner.alloc_seq();
                                inner.store_entry(
                                    job_id,
                                    EntryState::Error {
                                        expires_at_ms: now.saturating_add(cfg.error_backoff_ms),
                                        seq,
                                    },
                                    now,
                                    &cfg,
                                );
                            }
                            None
                        }
                    }
                }
            };

            if let Some(hook) = wake_hook {
                let _ = catch_unwind(AssertUnwindSafe(|| hook(job_id)));
            }
        }
    }
}

/// Non-blocking [`LocationLookup`] directory backed by background resolver threads.
///
/// See the module documentation for staleness semantics, bounds, lock order, and shutdown.
pub struct ResolvingLocationDirectory {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ResolvingLocationDirectory {
    /// Construct a resolving directory using [`SystemMonotonicClock`] and spawn `config.workers`
    /// (at least 1) background resolver threads.
    pub fn new(fetcher: Arc<dyn LocationFetch>, config: LocationResolverConfig) -> Self {
        Self::with_clock(fetcher, config, Arc::new(SystemMonotonicClock::new()))
    }

    /// Construct a resolving directory with an explicit [`MonotonicClock`] and spawn
    /// `config.workers` (at least 1) background resolver threads.
    pub fn with_clock(
        fetcher: Arc<dyn LocationFetch>,
        config: LocationResolverConfig,
        clock: Arc<dyn MonotonicClock>,
    ) -> Self {
        let worker_count = config.workers.max(1);
        let resolved_cfg = ResolvedConfig::from_config(config);
        let shared = Arc::new(Shared {
            config: resolved_cfg,
            fetcher,
            clock,
            inner: Mutex::new(Inner::new(resolved_cfg.max_pending)),
            cvar: Condvar::new(),
        });

        let mut threads = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_clone = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("loc-resolver-{idx}"))
                .spawn(move || shared_clone.worker_loop())
                .expect("spawn location resolver thread");
            threads.push(handle);
        }

        Self {
            shared,
            threads: Mutex::new(threads),
        }
    }

    /// Forget any cached entry, negative result, or error mark for `job_id` so the next
    /// [`LocationLookup::lookup`] fetches again.
    ///
    /// Returns `true` if an entry was present and removed. If a fetch for `job_id` is currently
    /// in flight, its response will be discarded when it returns.
    pub fn invalidate(&self, job_id: JobId) -> bool {
        let mut inner = self.shared.lock();
        let removed = inner.entries.remove(&job_id).is_some();
        if let Some(OutstandingState::InFlight { invalidated, .. }) =
            inner.outstanding.get_mut(&job_id)
        {
            *invalidated = true;
        }
        removed
    }

    /// Forget every positive entry currently pointing at `worker_id`.
    ///
    /// Entries on other workers, as well as negative and error marks, are untouched. Returns the
    /// number of entries removed. Any in-flight fetch for a removed job will have its result
    /// discarded on return.
    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        let mut inner = self.shared.lock();
        let mut removed_ids = Vec::new();
        inner.entries.retain(|&id, state| {
            let drop_entry = matches!(
                state,
                EntryState::Positive { entry, .. } if entry.worker_id == worker_id
            );
            if drop_entry {
                removed_ids.push(id);
                false
            } else {
                true
            }
        });
        for id in &removed_ids {
            if let Some(OutstandingState::InFlight { invalidated, .. }) =
                inner.outstanding.get_mut(id)
            {
                *invalidated = true;
            }
        }
        removed_ids.len()
    }

    /// Seed or push a placement entry obtained elsewhere (for example from a `Moved` redirect or
    /// control-plane push), enforcing the monotonic `PlacementEpoch` rule.
    ///
    /// Returns `true` if stored, or `false` if discarded as a lower epoch (which increments
    /// `stale_epochs_discarded`) or if `max_entries == 0`.
    pub fn insert(&self, entry: LocationEntry) -> bool {
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;
        let mut inner = self.shared.lock();
        if let Some(EntryState::Positive {
            entry: existing, ..
        }) = inner.entries.get(&entry.job_id)
            && entry.epoch < existing.epoch
        {
            inner.stats.stale_epochs_discarded += 1;
            return false;
        }
        let seq = inner.alloc_seq();
        inner.store_entry(
            entry.job_id,
            EntryState::Positive {
                entry,
                fetched_at_ms: now,
                retry_after_ms: 0,
                seq,
            },
            now,
            &cfg,
        )
    }

    /// Register a wake hook called from a resolver thread, with no lock held, after a missing
    /// (absent, negative, error-marked, or over-`max_stale`) job ID becomes a fresh positive entry.
    pub fn set_on_resolved(&self, hook: Box<dyn Fn(JobId) + Send + Sync>) {
        let hook: WakeHook = Arc::from(hook);
        let mut inner = self.shared.lock();
        inner.on_resolved = Some(hook);
    }

    /// Return a consistent snapshot of resolver counters and current table/queue occupancy.
    pub fn stats(&self) -> LocationResolverStats {
        let inner = self.shared.lock();
        let mut snap = inner.stats;
        snap.entries = inner.entries.len();
        snap.pending = inner.outstanding.len();
        snap
    }

    /// Stop all resolver threads promptly and join them.
    ///
    /// Queued IDs that have not started fetching are discarded immediately. Any fetch already in
    /// flight finishes on the fetcher's own terms and its result is discarded. Idempotent.
    pub fn stop(&self) {
        {
            let mut inner = self.shared.lock();
            inner.stopped = true;
            while let Some(id) = inner.pending_queue.pop_front() {
                if matches!(inner.outstanding.get(&id), Some(OutstandingState::Queued)) {
                    inner.outstanding.remove(&id);
                }
            }
        }
        self.shared.cvar.notify_all();

        let current_id = thread::current().id();
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        for handle in threads.drain(..) {
            if handle.thread().id() != current_id {
                let _ = handle.join();
            }
        }
    }
}

impl LocationLookup for ResolvingLocationDirectory {
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry> {
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;

        let (result, notify) = {
            let mut inner = self.shared.lock();
            match inner.entries.get(&job_id).copied() {
                Some(EntryState::Positive {
                    entry,
                    fetched_at_ms,
                    retry_after_ms,
                    ..
                }) => {
                    let age = now.saturating_sub(fetched_at_ms);
                    if age < cfg.refresh_after_ms {
                        inner.stats.hits += 1;
                        (Some(entry), false)
                    } else if age < cfg.max_stale_ms {
                        inner.stats.stale_hits += 1;
                        let notify = if now >= retry_after_ms {
                            inner.try_enqueue(job_id, cfg.max_pending)
                        } else {
                            false
                        };
                        (Some(entry), notify)
                    } else if now < retry_after_ms {
                        inner.stats.negative_hits += 1;
                        (None, false)
                    } else {
                        let notify = inner.try_enqueue(job_id, cfg.max_pending);
                        (None, notify)
                    }
                }
                Some(EntryState::Negative { expires_at_ms, .. })
                | Some(EntryState::Error { expires_at_ms, .. })
                    if now < expires_at_ms =>
                {
                    inner.stats.negative_hits += 1;
                    (None, false)
                }
                Some(EntryState::Negative { .. }) | Some(EntryState::Error { .. }) | None => {
                    let notify = inner.try_enqueue(job_id, cfg.max_pending);
                    (None, notify)
                }
            }
        };

        if notify {
            self.shared.cvar.notify_one();
        }
        result
    }
}

impl Drop for ResolvingLocationDirectory {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::MeshSet;
    use crate::switch::ManualClock;
    use rvisor_protocol::PlacementEpoch;
    use std::net::SocketAddr;

    struct NullFetch;
    impl LocationFetch for NullFetch {
        fn fetch(&self, _job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
            Ok(None)
        }
    }

    fn make_entry(seq: u64, epoch: u64) -> LocationEntry {
        LocationEntry {
            job_id: JobId::new(1, seq),
            worker_id: 10,
            worker_addr: "127.0.0.1:7000".parse::<SocketAddr>().unwrap(),
            region_id: 1,
            epoch: PlacementEpoch(epoch),
            tenant_id: 1,
            environment_id: 0,
            network_id: 42,
            mesh_ids: MeshSet::EMPTY,
        }
    }

    #[test]
    fn workers_zero_clamped_to_one_and_stop_is_idempotent() {
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::new(NullFetch),
            LocationResolverConfig {
                workers: 0,
                ..LocationResolverConfig::default()
            },
            clock,
        );
        assert_eq!(dir.threads.lock().unwrap().len(), 1);
        dir.stop();
        dir.stop();
        assert_eq!(dir.threads.lock().unwrap().len(), 0);
        assert_eq!(dir.lookup(JobId::new(1, 1)), None);
        assert_eq!(dir.stats().misses_enqueued, 0);
    }

    #[test]
    fn fetch_order_compacts_after_repeated_refreshes() {
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::new(NullFetch),
            LocationResolverConfig {
                max_entries: 4,
                ..LocationResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let id = JobId::new(1, 1);
        for epoch in 1..=200 {
            assert!(dir.insert(make_entry(1, epoch)));
            clock.advance_ms(1);
        }
        let inner = dir.shared.inner.lock().unwrap();
        assert_eq!(inner.entries.len(), 1);
        // Compaction keeps fetch_order bounded by 2 * max_entries + 64.
        assert!(inner.fetch_order.len() <= 2 * 4 + 64);
        assert!(inner.entries.contains_key(&id));
    }

    #[test]
    fn max_entries_zero_stores_nothing_cleanly() {
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::new(NullFetch),
            LocationResolverConfig {
                max_entries: 0,
                ..LocationResolverConfig::default()
            },
            clock,
        );
        assert!(!dir.insert(make_entry(1, 1)));
        assert_eq!(dir.stats().entries, 0);
    }

    #[test]
    fn fetch_error_message_and_display() {
        let err = LocationFetchError::new("timeout talking to directory");
        assert_eq!(err.message(), "timeout talking to directory");
        assert_eq!(err.to_string(), "timeout talking to directory");
    }

    #[test]
    fn invalidate_during_in_flight_fetch_discards_stale_response() {
        struct GatedFetch {
            state: Mutex<(bool, bool)>, // (entered, released)
            cvar: Condvar,
            entry: LocationEntry,
        }
        impl LocationFetch for GatedFetch {
            fn fetch(&self, _job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
                let mut st = self.state.lock().unwrap();
                st.0 = true;
                self.cvar.notify_all();
                while !st.1 {
                    st = self.cvar.wait(st).unwrap();
                }
                Ok(Some(self.entry))
            }
        }

        let id = JobId::new(1, 99);
        let gated = Arc::new(GatedFetch {
            state: Mutex::new((false, false)),
            cvar: Condvar::new(),
            entry: make_entry(99, 1),
        });
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&gated) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            clock,
        );

        assert_eq!(dir.lookup(id), None);
        {
            let mut st = gated.state.lock().unwrap();
            while !st.0 {
                st = gated.cvar.wait(st).unwrap();
            }
        }

        // Invalidate while fetch is in flight; release fetch; result must be discarded.
        assert!(!dir.invalidate(id));
        {
            let mut st = gated.state.lock().unwrap();
            st.1 = true;
            gated.cvar.notify_all();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dir.stats().pending != 0 {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.stats().fetches_ok, 1);
        assert_eq!(dir.stats().entries, 0);
    }
    #[test]
    fn a_panicking_fetch_is_a_failed_fetch_and_the_thread_survives() {
        struct PanicOnce {
            calls: Mutex<u32>,
            entry: LocationEntry,
        }
        impl LocationFetch for PanicOnce {
            fn fetch(&self, _job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                let first = *calls == 1;
                drop(calls);
                assert!(!first, "first fetch panics");
                Ok(Some(self.entry))
            }
        }

        let id = JobId::new(1, 77);
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::new(PanicOnce {
                calls: Mutex::new(0),
                entry: make_entry(77, 1),
            }),
            LocationResolverConfig {
                workers: 1,
                ..LocationResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let settle = |what: &str, pred: &dyn Fn(LocationResolverStats) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred(dir.stats()) {
                assert!(std::time::Instant::now() < deadline, "{what}");
                thread::yield_now();
            }
        };

        assert_eq!(dir.lookup(id), None);
        settle("the panic is counted as a failed fetch", &|s| {
            s.fetches_failed == 1 && s.pending == 0
        });
        // Inside the error backoff the id is not asked again; after it, the one thread fetches.
        assert_eq!(dir.lookup(id), None);
        assert_eq!(dir.stats().misses_enqueued, 1);
        clock.advance_ms(duration_to_ms(DEFAULT_ERROR_BACKOFF));
        assert_eq!(dir.lookup(id), None);
        settle("the surviving thread fetched again", &|s| s.fetches_ok == 1);
        assert_eq!(dir.lookup(id), Some(make_entry(77, 1)));
    }
}
