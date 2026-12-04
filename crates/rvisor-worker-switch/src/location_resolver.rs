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
//! - **`max_pending_per_requester` (default 32):** caps the outstanding fetches one requester
//!   caused to be enqueued, for lookups made through
//!   [`LocationLookup::lookup_or_pending_for`]: fetches for IDs it missed and refreshes of
//!   entries it is being served, together. A fetch is charged to the requester whose lookup
//!   enqueued it, until it leaves the outstanding set. A requester at its bound gets `Absent`
//!   for a further unknown ID (counted in `misses_dropped_requester`) and nothing is
//!   enqueued; for an entry that is due a refresh it still gets the held entry at once, and
//!   the refresh is left for a later lookup (counted in `refreshes_skipped_requester`). A
//!   lookup for an ID that is already queued or in flight shares that fetch and is never
//!   charged or refused. So a sandbox, whether it scans unknown IDs or talks to many known
//!   peers while the directory is slow, occupies at most this many queue slots, and another
//!   sandbox's fetch waits behind at most this many per such sandbox instead of finding the
//!   whole queue taken. The queue itself stays first-in first-out. A requester whose
//!   refreshes are skipped for longer than `max_stale` loses those entries like any that
//!   could not be refreshed. A requester may be unregistered while its fetches are
//!   outstanding: each charge is released when its fetch settles, and a sandbox registered
//!   again under the same job ID meanwhile inherits what is still outstanding.
//! - **`max_entries` (default 65 536):** caps total entries in the table (positive, negative,
//!   and error marks). Entries live in a slab indexed by `HashMap<JobId, usize>` and linked into
//!   two intrusive doubly linked lists ordered from oldest-stored (front) to most-recently-stored
//!   (back): **marks** (negative and error entries) and **positives**. When the table is full and
//!   a new ID is stored, if the marks list is non-empty its front (the oldest mark, expired or
//!   not) is evicted; otherwise the front of the positives list (the least recently fetched) is
//!   evicted — one eviction per store. Nothing scans the table: every operation under the lock
//!   is a constant number of map and list steps, O(1) amortised. The amortisation is the index's:
//!   a `HashMap` rehashes when it grows (the index and the slab are allocated up front for up to
//!   the default bound, so not in ordinary use) and, under steady insert-and-evict churn, now and
//!   then to reclaim deleted slots. Consequently, a sandbox scanning unknown IDs can only evict
//!   other marks (at most one positive slot if the table held zero marks when the scan began),
//!   while positive entries are evicted by other positive entries, least recently fetched first.
//!   An evicted mark costs one more fetch when its ID is asked for again, so "one fetch per ID per
//!   `negative_ttl`" holds only while the mark is still in the table; once a scan cycles through
//!   more unknown IDs than the table has room for marks, what bounds the fetch rate is the number
//!   of resolver threads and `max_pending`. An expired mark or an over-`max_stale` positive entry
//!   that is never asked for again stays in the table until evicted, which is fine because the
//!   table is bounded; `stats().entries` counts them.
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
//! - `shared.inner`: guards the in-memory slab table (index and two intrusive lists), pending
//!   queue / in-flight set, stats counters, `stopped` flag, and optional `on_resolved` hook. Never
//!   held across [`LocationFetch::fetch`], clock reads, condition-variable notifications, or the
//!   `on_resolved` hook (including dropping a replaced or stopped hook).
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

use crate::location::{LocationAnswer, LocationEntry, LocationLookup};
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
/// Default cap on outstanding fetches charged to one requester.
pub const DEFAULT_MAX_PENDING_PER_REQUESTER: usize = 32;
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
    /// Age after which a positive entry is still served while a background refresh is enqueued
    /// (clamped to `max_stale`).
    pub refresh_after: Duration,
    /// Maximum age after which an unrefreshed positive entry is no longer returned.
    pub max_stale: Duration,
    /// Duration to remember an authoritative `Ok(None)` result without re-fetching.
    pub negative_ttl: Duration,
    /// Per-job backoff after an `Err` fetch result before querying again.
    pub error_backoff: Duration,
    /// Maximum number of distinct job IDs queued or in flight simultaneously, whoever asked.
    pub max_pending: usize,
    /// Maximum number of those that one requester's lookups may have enqueued, misses and
    /// refreshes together (see [`LocationLookup::lookup_or_pending_for`]). 0 is treated as 1;
    /// a value above `max_pending` as `max_pending`.
    pub max_pending_per_requester: usize,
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
            max_pending_per_requester: DEFAULT_MAX_PENDING_PER_REQUESTER,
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
    /// Lookups that wanted to enqueue a fetch but were dropped because their requester already
    /// had `max_pending_per_requester` fetches outstanding.
    pub misses_dropped_requester: u64,
    /// Refreshes of a served entry not enqueued because the requester already had
    /// `max_pending_per_requester` fetches outstanding. The lookup was answered from the entry.
    pub refreshes_skipped_requester: u64,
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
    /// Current number of requesters with at least one outstanding fetch charged to them.
    pub requesters_charged: usize,
}

type WakeHook = Arc<dyn Fn(JobId) + Send + Sync>;

#[derive(Copy, Clone, Debug)]
struct ResolvedConfig {
    refresh_after_ms: u64,
    max_stale_ms: u64,
    negative_ttl_ms: u64,
    error_backoff_ms: u64,
    max_pending: usize,
    max_pending_per_requester: usize,
    max_entries: usize,
}

impl ResolvedConfig {
    fn from_config(cfg: LocationResolverConfig) -> Self {
        let max_stale_ms = duration_to_ms(cfg.max_stale);
        let refresh_after_ms = duration_to_ms(cfg.refresh_after).min(max_stale_ms);
        Self {
            refresh_after_ms,
            max_stale_ms,
            negative_ttl_ms: duration_to_ms(cfg.negative_ttl),
            error_backoff_ms: duration_to_ms(cfg.error_backoff),
            max_pending: cfg.max_pending,
            max_pending_per_requester: cfg
                .max_pending_per_requester
                .max(1)
                .min(cfg.max_pending.max(1)),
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
        /// Monotonic store sequence assigned when this positive entry was stored, used to order
        /// concurrent `insert` calls against fetches that started earlier.
        seq: u64,
    },
    Negative {
        expires_at_ms: u64,
    },
    Error {
        expires_at_ms: u64,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ListKind {
    Marks,
    Positives,
}

impl EntryState {
    #[inline]
    fn list_kind(&self) -> ListKind {
        match *self {
            Self::Positive { .. } => ListKind::Positives,
            Self::Negative { .. } | Self::Error { .. } => ListKind::Marks,
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct ListEnds {
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Copy, Clone, Debug)]
struct EntryNode {
    job_id: JobId,
    state: EntryState,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Slab-backed table with a `HashMap<JobId, usize>` index and two intrusive doubly linked lists
/// (`marks` and `positives`), each ordered from oldest-stored (`head`) to most-recently-stored
/// (`tail`). Every point operation (`get`, `get_mut`, `store`, `remove`, eviction) is a constant
/// number of map and list steps: O(1), amortised over the index's occasional rehash.
struct EntryTable {
    index: HashMap<JobId, usize>,
    slots: Vec<Option<EntryNode>>,
    free_list: Vec<usize>,
    marks: ListEnds,
    positives: ListEnds,
}

impl EntryTable {
    fn new(max_entries: usize) -> Self {
        let prealloc = max_entries.min(DEFAULT_MAX_ENTRIES);
        Self {
            index: HashMap::with_capacity(prealloc),
            slots: Vec::with_capacity(prealloc),
            free_list: Vec::new(),
            marks: ListEnds::default(),
            positives: ListEnds::default(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    fn list_mut(&mut self, kind: ListKind) -> &mut ListEnds {
        match kind {
            ListKind::Marks => &mut self.marks,
            ListKind::Positives => &mut self.positives,
        }
    }

    #[inline]
    fn get(&self, job_id: &JobId) -> Option<&EntryState> {
        let &idx = self.index.get(job_id)?;
        self.slots[idx].as_ref().map(|node| &node.state)
    }

    /// Borrow an entry's state mutably in place. Callers must not change the `EntryState`
    /// variant (and therefore its [`ListKind`]); use [`Self::store`] to replace an entry.
    #[inline]
    fn get_mut(&mut self, job_id: &JobId) -> Option<&mut EntryState> {
        let &idx = self.index.get(job_id)?;
        self.slots[idx].as_mut().map(|node| &mut node.state)
    }

    fn unlink(&mut self, idx: usize, kind: ListKind) {
        let (prev, next) = {
            let node = self.slots[idx]
                .as_mut()
                .expect("unlink called on vacant slot");
            let prev = node.prev.take();
            let next = node.next.take();
            (prev, next)
        };

        match prev {
            Some(p) => {
                self.slots[p]
                    .as_mut()
                    .expect("prev node must be occupied")
                    .next = next;
            }
            None => {
                self.list_mut(kind).head = next;
            }
        }

        match next {
            Some(n) => {
                self.slots[n]
                    .as_mut()
                    .expect("next node must be occupied")
                    .prev = prev;
            }
            None => {
                self.list_mut(kind).tail = prev;
            }
        }
    }

    fn push_back(&mut self, idx: usize, kind: ListKind) {
        let old_tail = self.list_mut(kind).tail;
        {
            let node = self.slots[idx]
                .as_mut()
                .expect("push_back called on vacant slot");
            node.prev = old_tail;
            node.next = None;
        }

        match old_tail {
            Some(t) => {
                self.slots[t]
                    .as_mut()
                    .expect("tail node must be occupied")
                    .next = Some(idx);
            }
            None => {
                self.list_mut(kind).head = Some(idx);
            }
        }
        self.list_mut(kind).tail = Some(idx);
    }

    fn remove_slot(&mut self, idx: usize, kind: ListKind) {
        self.unlink(idx, kind);
        let node = self.slots[idx]
            .take()
            .expect("remove_slot called on vacant slot");
        self.index.remove(&node.job_id);
        self.free_list.push(idx);
    }

    fn evict_one(&mut self) -> bool {
        let Some((victim_idx, kind)) = self
            .marks
            .head
            .map(|idx| (idx, ListKind::Marks))
            .or_else(|| self.positives.head.map(|idx| (idx, ListKind::Positives)))
        else {
            return false;
        };
        self.remove_slot(victim_idx, kind);
        true
    }

    /// Store `state` for `job_id`, enforcing `max_entries`.
    /// Returns `(stored, evicted)`.
    fn store(&mut self, job_id: JobId, state: EntryState, max_entries: usize) -> (bool, bool) {
        if max_entries == 0 {
            return (false, false);
        }

        let new_kind = state.list_kind();

        if let Some(&idx) = self.index.get(&job_id) {
            let old_kind = self.slots[idx]
                .as_ref()
                .expect("indexed slot must be occupied")
                .state
                .list_kind();
            self.unlink(idx, old_kind);
            if let Some(node) = self.slots[idx].as_mut() {
                node.state = state;
            }
            self.push_back(idx, new_kind);
            return (true, false);
        }

        let evicted = if self.index.len() >= max_entries {
            self.evict_one()
        } else {
            false
        };

        let node = EntryNode {
            job_id,
            state,
            prev: None,
            next: None,
        };
        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(Some(node));
            new_idx
        };
        self.index.insert(job_id, idx);
        self.push_back(idx, new_kind);
        (true, evicted)
    }

    fn remove(&mut self, job_id: &JobId) -> bool {
        let Some(&idx) = self.index.get(job_id) else {
            return false;
        };
        let kind = self.slots[idx]
            .as_ref()
            .expect("indexed slot must be occupied")
            .state
            .list_kind();
        self.remove_slot(idx, kind);
        true
    }

    /// Remove every positive entry pointing at `worker_id` in a single pass over the positives
    /// list, returning the number of entries removed.
    fn remove_positives_for_worker(&mut self, worker_id: WorkerId) -> usize {
        let mut removed = 0usize;
        let mut cursor = self.positives.head;
        while let Some(idx) = cursor {
            let (next, matches_worker) = {
                let node = self.slots[idx]
                    .as_ref()
                    .expect("positives list node must be occupied");
                let matches = matches!(
                    node.state,
                    EntryState::Positive { entry, .. } if entry.worker_id == worker_id
                );
                (node.next, matches)
            };
            if matches_worker {
                self.remove_slot(idx, ListKind::Positives);
                removed += 1;
            }
            cursor = next;
        }
        removed
    }
}

#[derive(Copy, Clone, Debug)]
enum OutstandingState {
    Queued {
        /// Whether settling this fetch must invoke `on_resolved` (true whenever no servable
        /// entry existed when enqueued or a caller observed `Pending`).
        notify_on_settle: bool,
        /// The requester whose miss enqueued this fetch, if it was made on behalf of one.
        charged_to: Option<JobId>,
    },
    InFlight {
        /// Monotonic positive-store sequence number when this fetch was popped by a worker.
        start_seq: u64,
        /// `Inner::departure_gen` snapshot when this fetch started; if `on_worker_departed` runs
        /// before the fetch completes, the mismatch discards its result.
        departure_gen: u64,
        /// Set by `invalidate` while this fetch is in flight so a pre-invalidation response is
        /// discarded on return.
        invalidated: bool,
        /// Whether settling this fetch must invoke `on_resolved` (true whenever no servable
        /// entry existed when the fetch started or a caller observed `Pending`).
        notify_on_settle: bool,
        /// Carried over from `Queued`.
        charged_to: Option<JobId>,
    },
}

struct Inner {
    table: EntryTable,
    next_seq: u64,
    departure_gen: u64,
    pending_queue: VecDeque<JobId>,
    outstanding: HashMap<JobId, OutstandingState>,
    /// Outstanding fetches per requester they are charged to. No entry at zero, so at most
    /// one entry per outstanding fetch.
    charges: HashMap<JobId, usize>,
    stats: LocationResolverStats,
    on_resolved: Option<WakeHook>,
    stopped: bool,
}

impl Inner {
    fn new(max_pending: usize, max_entries: usize) -> Self {
        let prealloc_pending = max_pending.min(DEFAULT_MAX_PENDING);
        Self {
            table: EntryTable::new(max_entries),
            next_seq: 0,
            departure_gen: 0,
            pending_queue: VecDeque::with_capacity(prealloc_pending),
            outstanding: HashMap::with_capacity(prealloc_pending),
            charges: HashMap::with_capacity(prealloc_pending),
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

    /// Try to enqueue `job_id` for background resolution.
    ///
    /// `missing` is false for the refresh of an entry that is being served. A fetch enqueued
    /// on behalf of `requester` is charged to it and refused at its bound, miss or refresh;
    /// an ID that is already outstanding is shared, with no charge.
    ///
    /// Returns `(is_pending, notify_worker)`:
    /// - `is_pending`: `true` if the directory is not stopped and `job_id` is now queued or in
    ///   flight.
    /// - `notify_worker`: `true` if a new entry was queued and a worker should be notified on the
    ///   condition variable after releasing the lock.
    fn try_enqueue(
        &mut self,
        job_id: JobId,
        cfg: &ResolvedConfig,
        missing: bool,
        requester: Option<JobId>,
    ) -> (bool, bool) {
        if self.stopped {
            return (false, false);
        }
        if let Some(existing) = self.outstanding.get_mut(&job_id) {
            if missing {
                match existing {
                    OutstandingState::Queued {
                        notify_on_settle, ..
                    }
                    | OutstandingState::InFlight {
                        notify_on_settle, ..
                    } => {
                        *notify_on_settle = true;
                    }
                }
            }
            return (true, false);
        }
        let charged_to = requester;
        if let Some(r) = charged_to
            && self.charges.get(&r).copied().unwrap_or(0) >= cfg.max_pending_per_requester
        {
            if missing {
                self.stats.misses_dropped_requester += 1;
            } else {
                self.stats.refreshes_skipped_requester += 1;
            }
            return (false, false);
        }
        if self.outstanding.len() >= cfg.max_pending {
            self.stats.misses_dropped_full += 1;
            return (false, false);
        }
        if let Some(r) = charged_to {
            *self.charges.entry(r).or_insert(0) += 1;
        }
        self.outstanding.insert(
            job_id,
            OutstandingState::Queued {
                notify_on_settle: missing,
                charged_to,
            },
        );
        self.pending_queue.push_back(job_id);
        self.stats.misses_enqueued += 1;
        (true, true)
    }

    /// Release the charge of a fetch that left `outstanding`.
    fn release_charge(&mut self, state: Option<OutstandingState>) {
        let (Some(OutstandingState::Queued { charged_to, .. })
        | Some(OutstandingState::InFlight { charged_to, .. })) = state
        else {
            return;
        };
        let Some(requester) = charged_to else {
            return;
        };
        if let Some(n) = self.charges.get_mut(&requester) {
            *n -= 1;
            if *n == 0 {
                self.charges.remove(&requester);
            }
        }
    }

    /// Store `state` for `job_id`, enforcing `max_entries` when inserting a new key.
    /// Returns `true` if stored, or `false` if `max_entries == 0`.
    fn store_entry(&mut self, job_id: JobId, state: EntryState, max_entries: usize) -> bool {
        let (stored, evicted) = self.table.store(job_id, state, max_entries);
        if evicted {
            self.stats.evictions += 1;
        }
        stored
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
                let (queued_notify, charged_to) = match inner.outstanding.get(&id) {
                    Some(OutstandingState::Queued {
                        notify_on_settle,
                        charged_to,
                    }) => (*notify_on_settle, *charged_to),
                    _ => (true, None),
                };
                let no_positive_entry =
                    !matches!(inner.table.get(&id), Some(EntryState::Positive { .. }));
                let start_seq = inner.next_seq;
                let departure_gen = inner.departure_gen;
                inner.outstanding.insert(
                    id,
                    OutstandingState::InFlight {
                        start_seq,
                        departure_gen,
                        invalidated: false,
                        notify_on_settle: queued_notify || no_positive_entry,
                        charged_to,
                    },
                );
                id
            };

            // Blocking directory query and clock read run with NO lock held. A fetcher that
            // panics is a failed fetch: the id must not stay in flight for ever and the thread
            // must survive.
            let result = catch_unwind(AssertUnwindSafe(|| self.fetcher.fetch(job_id)))
                .unwrap_or_else(|_| Err(LocationFetchError::new("location fetch panicked")));
            let now = self.clock.now_ms();

            let wake_hook = {
                let mut inner = self.lock();
                let outstanding = inner.outstanding.remove(&job_id);
                inner.release_charge(outstanding);
                if inner.stopped {
                    return;
                }
                let (start_seq, was_invalidated, notify_on_settle) = match outstanding {
                    Some(OutstandingState::InFlight {
                        start_seq,
                        departure_gen,
                        invalidated,
                        notify_on_settle,
                        ..
                    }) => (
                        start_seq,
                        invalidated || departure_gen != inner.departure_gen,
                        notify_on_settle,
                    ),
                    _ => (0, false, false),
                };

                let cfg = self.config;
                let mut became_unservable_positive = false;

                if was_invalidated {
                    match result {
                        Ok(Some(_)) => inner.stats.fetches_ok += 1,
                        Ok(None) => inner.stats.fetches_not_found += 1,
                        Err(_) => inner.stats.fetches_failed += 1,
                    }
                } else {
                    match result {
                        Ok(Some(fetched)) => {
                            inner.stats.fetches_ok += 1;
                            let mut reject = false;
                            if let Some(EntryState::Positive {
                                entry: existing,
                                fetched_at_ms,
                                retry_after_ms,
                                seq: existing_seq,
                            }) = inner.table.get_mut(&job_id)
                            {
                                if fetched.epoch < existing.epoch {
                                    if *existing_seq <= start_seq {
                                        *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                    }
                                    inner.stats.stale_epochs_discarded += 1;
                                    reject = true;
                                } else if fetched.epoch == existing.epoch
                                    && *existing_seq > start_seq
                                {
                                    // The held entry was stored after this fetch started at the
                                    // same epoch; the later-stored entry wins.
                                    reject = true;
                                } else if now.saturating_sub(*fetched_at_ms) >= cfg.max_stale_ms {
                                    became_unservable_positive = true;
                                }
                            } else {
                                became_unservable_positive = true;
                            }

                            if !reject {
                                let seq = inner.alloc_seq();
                                let stored = inner.store_entry(
                                    job_id,
                                    EntryState::Positive {
                                        entry: fetched,
                                        fetched_at_ms: now,
                                        retry_after_ms: 0,
                                        seq,
                                    },
                                    cfg.max_entries,
                                );
                                if !stored {
                                    became_unservable_positive = false;
                                }
                            }
                        }
                        Ok(None) => {
                            inner.stats.fetches_not_found += 1;
                            let newer_positive = matches!(
                                inner.table.get(&job_id),
                                Some(EntryState::Positive { seq, .. }) if *seq > start_seq
                            );
                            if !newer_positive {
                                inner.store_entry(
                                    job_id,
                                    EntryState::Negative {
                                        expires_at_ms: now.saturating_add(cfg.negative_ttl_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                        Err(_) => {
                            inner.stats.fetches_failed += 1;
                            if let Some(EntryState::Positive {
                                retry_after_ms,
                                seq,
                                ..
                            }) = inner.table.get_mut(&job_id)
                            {
                                if *seq <= start_seq {
                                    *retry_after_ms = now.saturating_add(cfg.error_backoff_ms);
                                }
                            } else {
                                inner.store_entry(
                                    job_id,
                                    EntryState::Error {
                                        expires_at_ms: now.saturating_add(cfg.error_backoff_ms),
                                    },
                                    cfg.max_entries,
                                );
                            }
                        }
                    }
                }

                if notify_on_settle || became_unservable_positive {
                    inner.on_resolved.clone()
                } else {
                    None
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
            inner: Mutex::new(Inner::new(
                resolved_cfg.max_pending,
                resolved_cfg.max_entries,
            )),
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
        let removed = inner.table.remove(&job_id);
        if let Some(OutstandingState::InFlight { invalidated, .. }) =
            inner.outstanding.get_mut(&job_id)
        {
            *invalidated = true;
        }
        removed
    }

    /// Forget every positive entry currently pointing at `worker_id` and invalidate every fetch
    /// currently in flight (for any job ID).
    ///
    /// Positive entries on other workers, negative and error marks, and queued IDs that have not
    /// started fetching are untouched. Returns the number of positive entries removed.
    ///
    /// Holds `shared.inner` for a single pass over the positive entries list; this is accepted
    /// because worker departures are rare and every positive entry must be checked against the
    /// departed worker.
    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        let mut inner = self.shared.lock();
        inner.departure_gen = inner.departure_gen.wrapping_add(1);
        inner.table.remove_positives_for_worker(worker_id)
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
        }) = inner.table.get(&entry.job_id)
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
            cfg.max_entries,
        )
    }

    /// Register a wake hook called from a resolver thread, with no lock held (panics caught),
    /// whenever a fetch settles for a job ID that had no servable entry when the fetch started
    /// (or for which a caller observed [`LocationAnswer::Pending`] while it ran): whether the
    /// fetch returned present, absent, failed, or was discarded by [`Self::invalidate`] or
    /// [`Self::on_worker_departed`].
    ///
    /// Does not fire for a background refresh of a positive entry that was already being served.
    /// Replacing an existing hook drops the old hook after releasing the internal lock.
    ///
    /// A hook must not hold a strong reference (`Arc`) to the directory — capture a
    /// [`std::sync::Weak`] instead — or [`Drop`] will never run.
    pub fn set_on_resolved(&self, hook: Box<dyn Fn(JobId) + Send + Sync>) {
        let hook: WakeHook = Arc::from(hook);
        let old_hook = {
            let mut inner = self.shared.lock();
            if inner.stopped {
                Some(hook)
            } else {
                inner.on_resolved.replace(hook)
            }
        };
        drop(old_hook);
    }

    /// Return a consistent snapshot of resolver counters and current table/queue occupancy.
    pub fn stats(&self) -> LocationResolverStats {
        let inner = self.shared.lock();
        let mut snap = inner.stats;
        snap.entries = inner.table.len();
        snap.pending = inner.outstanding.len();
        snap.requesters_charged = inner.charges.len();
        snap
    }

    /// Stop all resolver threads promptly and join them.
    ///
    /// Queued IDs that have not started fetching are discarded immediately. Any fetch already in
    /// flight finishes on the fetcher's own terms and its result is discarded. Any installed
    /// `on_resolved` hook is removed under the lock and dropped after releasing it. Idempotent.
    pub fn stop(&self) {
        let old_hook = {
            let mut inner = self.shared.lock();
            inner.stopped = true;
            while let Some(id) = inner.pending_queue.pop_front() {
                if matches!(
                    inner.outstanding.get(&id),
                    Some(OutstandingState::Queued { .. })
                ) {
                    let dropped = inner.outstanding.remove(&id);
                    inner.release_charge(dropped);
                }
            }
            inner.on_resolved.take()
        };
        self.shared.cvar.notify_all();

        let current_id = thread::current().id();
        {
            let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
            for handle in threads.drain(..) {
                if handle.thread().id() != current_id {
                    let _ = handle.join();
                }
            }
        }
        drop(old_hook);
    }
}

impl LocationLookup for ResolvingLocationDirectory {
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry> {
        match self.lookup_or_pending(job_id) {
            LocationAnswer::Found(entry) => Some(entry),
            LocationAnswer::Absent | LocationAnswer::Pending => None,
        }
    }

    fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
        self.answer(job_id, None)
    }

    fn lookup_or_pending_for(&self, job_id: JobId, requester: JobId) -> LocationAnswer {
        self.answer(job_id, Some(requester))
    }
}

impl ResolvingLocationDirectory {
    fn answer(&self, job_id: JobId, requester: Option<JobId>) -> LocationAnswer {
        let now = self.shared.clock.now_ms();
        let cfg = self.shared.config;

        let (answer, notify) = {
            let mut inner = self.shared.lock();
            match inner.table.get(&job_id).copied() {
                Some(EntryState::Positive {
                    entry,
                    fetched_at_ms,
                    retry_after_ms,
                    ..
                }) => {
                    let age = now.saturating_sub(fetched_at_ms);
                    if age < cfg.refresh_after_ms {
                        inner.stats.hits += 1;
                        (LocationAnswer::Found(entry), false)
                    } else if age < cfg.max_stale_ms {
                        inner.stats.stale_hits += 1;
                        let notify = if now >= retry_after_ms {
                            inner.try_enqueue(job_id, &cfg, false, requester).1
                        } else {
                            false
                        };
                        (LocationAnswer::Found(entry), notify)
                    } else if now < retry_after_ms {
                        inner.stats.negative_hits += 1;
                        (LocationAnswer::Absent, false)
                    } else {
                        let (pending, notify) = inner.try_enqueue(job_id, &cfg, true, requester);
                        let ans = if pending {
                            LocationAnswer::Pending
                        } else {
                            LocationAnswer::Absent
                        };
                        (ans, notify)
                    }
                }
                Some(EntryState::Negative { expires_at_ms })
                | Some(EntryState::Error { expires_at_ms })
                    if now < expires_at_ms =>
                {
                    inner.stats.negative_hits += 1;
                    (LocationAnswer::Absent, false)
                }
                Some(EntryState::Negative { .. }) | Some(EntryState::Error { .. }) | None => {
                    let (pending, notify) = inner.try_enqueue(job_id, &cfg, true, requester);
                    let ans = if pending {
                        LocationAnswer::Pending
                    } else {
                        LocationAnswer::Absent
                    };
                    (ans, notify)
                }
            }
        };

        if notify {
            self.shared.cvar.notify_one();
        }
        answer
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
                refresh_after: Duration::from_secs(120),
                max_stale: Duration::from_secs(30),
                ..LocationResolverConfig::default()
            },
            clock,
        );
        assert_eq!(dir.threads.lock().unwrap().len(), 1);
        assert_eq!(
            dir.shared.config.refresh_after_ms,
            dir.shared.config.max_stale_ms
        );
        dir.stop();
        dir.stop();
        assert_eq!(dir.threads.lock().unwrap().len(), 0);
        assert_eq!(dir.lookup(JobId::new(1, 1)), None);
        assert_eq!(dir.stats().misses_enqueued, 0);
    }

    #[test]
    fn entry_table_slab_and_list_invariants() {
        use std::collections::HashSet;

        fn assert_invariants(table: &EntryTable, max_entries: usize) {
            assert!(table.index.len() <= max_entries);
            assert!(table.slots.len() <= max_entries);
            assert_eq!(table.index.len() + table.free_list.len(), table.slots.len());

            let mut free_seen = HashSet::new();
            for &idx in &table.free_list {
                assert!(idx < table.slots.len());
                assert!(table.slots[idx].is_none());
                assert!(free_seen.insert(idx), "duplicate free_list index {idx}");
            }

            for (&id, &idx) in &table.index {
                let node = table.slots[idx].as_ref().expect("indexed slot occupied");
                assert_eq!(node.job_id, id);
                assert!(!free_seen.contains(&idx));
            }

            let mut visited = HashSet::new();
            for (kind, ends) in [
                (ListKind::Marks, table.marks),
                (ListKind::Positives, table.positives),
            ] {
                assert_eq!(ends.head.is_some(), ends.tail.is_some());
                let mut prev = None;
                let mut cur = ends.head;
                while let Some(idx) = cur {
                    assert!(visited.insert(idx), "cycle or duplicate node {idx}");
                    let node = table.slots[idx].as_ref().expect("linked slot occupied");
                    assert_eq!(node.state.list_kind(), kind);
                    assert_eq!(node.prev, prev);
                    assert_eq!(table.index.get(&node.job_id), Some(&idx));
                    prev = Some(idx);
                    cur = node.next;
                }
                assert_eq!(prev, ends.tail);
            }
            assert_eq!(visited.len(), table.index.len());
        }

        let pos = |seq: u64, worker_id: WorkerId| EntryState::Positive {
            entry: LocationEntry {
                worker_id,
                ..make_entry(seq, 1)
            },
            fetched_at_ms: 1_000,
            retry_after_ms: 0,
            seq,
        };
        let neg = EntryState::Negative {
            expires_at_ms: 2_000,
        };
        let err = EntryState::Error {
            expires_at_ms: 1_500,
        };

        let cap = 4;
        let mut table = EntryTable::new(cap);
        assert_invariants(&table, cap);

        // Fill with 2 positives and 2 marks.
        assert_eq!(
            table.store(JobId::new(1, 1), pos(1, 10), cap),
            (true, false)
        );
        assert_eq!(table.store(JobId::new(1, 2), neg, cap), (true, false));
        assert_eq!(
            table.store(JobId::new(1, 3), pos(3, 20), cap),
            (true, false)
        );
        assert_eq!(table.store(JobId::new(1, 4), err, cap), (true, false));
        assert_invariants(&table, cap);

        // Repeated refreshes of an existing entry never grow slots or evict.
        for s in 10..30 {
            assert_eq!(
                table.store(JobId::new(1, 1), pos(s, 10), cap),
                (true, false)
            );
            assert_invariants(&table, cap);
        }
        assert_eq!(table.slots.len(), 4);

        // New store when full evicts oldest mark (id 2), reusing its slot.
        assert_eq!(table.store(JobId::new(1, 5), pos(5, 10), cap), (true, true));
        assert!(table.get(&JobId::new(1, 2)).is_none());
        assert_invariants(&table, cap);

        // Transition an existing mark (id 4) into a positive (moves across lists).
        assert_eq!(
            table.store(JobId::new(1, 4), pos(4, 20), cap),
            (true, false)
        );
        assert!(table.marks.head.is_none());
        assert_invariants(&table, cap);

        // Transition an existing positive (id 3) into a mark (moves back to marks).
        assert_eq!(table.store(JobId::new(1, 3), neg, cap), (true, false));
        assert_invariants(&table, cap);

        // remove_positives_for_worker(10) drops ids 1 and 5, leaving positive 4 and mark 3.
        assert_eq!(table.remove_positives_for_worker(10), 2);
        assert_eq!(table.len(), 2);
        assert!(table.get(&JobId::new(1, 4)).is_some());
        assert!(table.get(&JobId::new(1, 3)).is_some());
        assert_invariants(&table, cap);

        // Remove remaining entries down to empty.
        assert!(table.remove(&JobId::new(1, 4)));
        assert!(table.remove(&JobId::new(1, 3)));
        assert!(!table.remove(&JobId::new(1, 3)));
        assert_eq!(table.len(), 0);
        assert_invariants(&table, cap);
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
        struct ReleaseGateOnDrop(Arc<GatedFetch>);
        impl Drop for ReleaseGateOnDrop {
            fn drop(&mut self) {
                let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                st.1 = true;
                self.0.cvar.notify_all();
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
        let release_guard = ReleaseGateOnDrop(Arc::clone(&gated));

        assert_eq!(dir.lookup(id), None);
        {
            let mut st = gated.state.lock().unwrap();
            while !st.0 {
                st = gated.cvar.wait(st).unwrap();
            }
        }

        // Invalidate while fetch is in flight; release fetch; result must be discarded.
        assert!(!dir.invalidate(id));
        drop(release_guard);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dir.stats().pending != 0 {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.stats().fetches_ok, 1);
        assert_eq!(dir.stats().entries, 0);
    }

    #[test]
    fn stop_and_replace_drop_hook_off_lock() {
        struct DropChecksUnlocked {
            dir: std::sync::Weak<ResolvingLocationDirectory>,
            _token: Arc<()>,
        }
        impl Drop for DropChecksUnlocked {
            fn drop(&mut self) {
                if let Some(dir) = self.dir.upgrade() {
                    // Acquiring shared.inner here would deadlock if the hook were dropped under it.
                    let _ = dir.stats();
                }
            }
        }

        let clock = Arc::new(ManualClock::new(1_000));
        let dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::new(NullFetch),
            LocationResolverConfig::default(),
            clock,
        ));

        let token1 = Arc::new(());
        let guard1 = DropChecksUnlocked {
            dir: Arc::downgrade(&dir),
            _token: Arc::clone(&token1),
        };
        dir.set_on_resolved(Box::new(move |_| {
            let _keep = &guard1;
        }));
        assert_eq!(Arc::strong_count(&token1), 2);

        let token2 = Arc::new(());
        let guard2 = DropChecksUnlocked {
            dir: Arc::downgrade(&dir),
            _token: Arc::clone(&token2),
        };
        dir.set_on_resolved(Box::new(move |_| {
            let _keep = &guard2;
        }));
        assert_eq!(Arc::strong_count(&token1), 1);
        assert_eq!(Arc::strong_count(&token2), 2);

        dir.stop();
        assert_eq!(Arc::strong_count(&token2), 1);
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

    #[test]
    fn a_panicking_hook_stores_entry_and_the_thread_survives() {
        struct StaticFetch;
        impl LocationFetch for StaticFetch {
            fn fetch(&self, job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
                Ok(Some(make_entry(job_id.sequence, 1)))
            }
        }

        let id1 = JobId::new(1, 88);
        let id2 = JobId::new(1, 89);
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::new(StaticFetch),
            LocationResolverConfig {
                workers: 1,
                ..LocationResolverConfig::default()
            },
            clock,
        );

        let (tx, rx) = std::sync::mpsc::channel();
        dir.set_on_resolved(Box::new(move |job_id| {
            assert_ne!(job_id, id1, "hook panics on first id");
            let _ = tx.send(job_id);
        }));

        assert_eq!(dir.lookup(id1), None);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !(dir.stats().fetches_ok == 1 && dir.stats().pending == 0) {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.lookup(id1), Some(make_entry(88, 1)));
        assert_eq!(dir.stats().fetches_ok, 1);
        assert_eq!(dir.stats().fetches_failed, 0);

        // The single resolver thread survived the panicking hook and resolves id2 afterwards.
        assert_eq!(dir.lookup(id2), None);
        let woke = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("surviving thread must resolve second id and invoke hook");
        assert_eq!(woke, id2);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dir.stats().pending != 0 {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dir.lookup(id2), Some(make_entry(89, 1)));
        assert_eq!(dir.stats().fetches_ok, 2);
    }
}
