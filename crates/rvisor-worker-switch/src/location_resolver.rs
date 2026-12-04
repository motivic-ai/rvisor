//! Non-blocking location directory backed by a blocking [`LocationFetch`] source of truth.
//!
//! [`Switch`](crate::Switch) calls [`LocationLookup::lookup`] synchronously on the packet path
//! whenever its per-switch [`LocationCache`](crate::LocationCache) misses. Performing network
//! I/O inside `lookup` would stall every sandbox on the worker for the duration of the request.
//! [`ResolvingLocationDirectory`] sits between the switch and a slow directory: `lookup` only
//! touches an in-memory slab-backed LRU table under a short mutex critical section, while
//! background resolver threads perform blocking [`LocationFetch::fetch`] calls without holding
//! any lock.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::{JobId, WorkerId};

use crate::location::{LocationAnswer, LocationEntry, LocationLookup};
use crate::resolver_cache::{
    AsyncLruResolver, FetchOutcome, LookupAnswer, ResolverCacheConfig, ResolverCacheStats,
};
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

impl From<ResolverCacheStats> for LocationResolverStats {
    fn from(s: ResolverCacheStats) -> Self {
        Self {
            hits: s.hits,
            stale_hits: s.stale_hits,
            misses_enqueued: s.misses_enqueued,
            misses_dropped_full: s.misses_dropped_full,
            misses_dropped_requester: s.misses_dropped_requester,
            refreshes_skipped_requester: s.refreshes_skipped_requester,
            negative_hits: s.negative_hits,
            fetches_ok: s.fetches_ok,
            fetches_not_found: s.fetches_not_found,
            fetches_failed: s.fetches_failed,
            stale_epochs_discarded: s.stale_epochs_discarded,
            evictions: s.evictions,
            entries: s.entries,
            pending: s.pending,
            requesters_charged: s.requesters_charged,
        }
    }
}

/// Non-blocking [`LocationLookup`] directory backed by background resolver threads.
pub struct ResolvingLocationDirectory {
    inner: AsyncLruResolver<JobId, LocationEntry>,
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
        let resolved_cfg = ResolverCacheConfig::new(
            config.refresh_after,
            config.max_stale,
            config.negative_ttl,
            config.error_backoff,
            config.max_pending,
            config.max_pending_per_requester,
            config.max_entries,
            config.workers,
        );
        let fetch_fn = Arc::new(move |job_id: &JobId| match fetcher.fetch(*job_id) {
            Ok(Some(entry)) => FetchOutcome::Found(entry),
            Ok(None) => FetchOutcome::NotFound,
            Err(_) => FetchOutcome::Failed,
        });
        Self {
            inner: AsyncLruResolver::new(
                "loc-resolver",
                resolved_cfg,
                clock,
                fetch_fn,
                |existing, incoming| incoming.epoch.cmp(&existing.epoch),
            ),
        }
    }

    /// Forget any cached entry, negative result, or error mark for `job_id` so the next
    /// [`LocationLookup::lookup`] fetches again.
    pub fn invalidate(&self, job_id: JobId) -> bool {
        self.inner.invalidate(&job_id)
    }

    /// Forget every positive entry currently pointing at `worker_id` and invalidate every fetch
    /// currently in flight (for any job ID).
    pub fn on_worker_departed(&self, worker_id: WorkerId) -> usize {
        self.inner
            .invalidate_positives_where(|entry| entry.worker_id == worker_id)
    }

    /// Seed or push a placement entry obtained elsewhere (for example from a `Moved` redirect or
    /// control-plane push), enforcing the monotonic `PlacementEpoch` rule.
    pub fn insert(&self, entry: LocationEntry) -> bool {
        self.inner.insert(entry.job_id, entry)
    }

    /// Register a wake hook called from a resolver thread, with no lock held (panics caught),
    /// whenever a fetch settles for a job ID that had no servable entry when the fetch started.
    pub fn set_on_resolved(&self, hook: Box<dyn Fn(JobId) + Send + Sync>) {
        self.inner
            .set_on_resolved(Arc::new(move |job_id: &JobId| hook(*job_id)));
    }

    /// Return a consistent snapshot of resolver counters and current table/queue occupancy.
    pub fn stats(&self) -> LocationResolverStats {
        self.inner.stats().into()
    }

    /// Stop all resolver threads promptly and join them. Idempotent.
    pub fn stop(&self) {
        self.inner.stop();
    }

    fn answer(&self, job_id: JobId, requester: Option<JobId>) -> LocationAnswer {
        match self.inner.lookup(job_id, requester, |_| true) {
            LookupAnswer::Found(entry) => LocationAnswer::Found(entry),
            LookupAnswer::Pending => LocationAnswer::Pending,
            LookupAnswer::Absent => LocationAnswer::Absent,
        }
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

#[cfg(test)]
#[path = "location_resolver_test.rs"]
mod tests;
