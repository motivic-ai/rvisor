//! Packet-path location lookups backed by the internal API.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::api_client::{ApiClientConfig, ApiClientError, HttpApiClient};
use crate::router::{LocationLookup, LookupResult, SandboxLocation};

/// Age at which a lookup starts a background refresh.
pub const DEFAULT_REFRESH_AFTER: Duration = Duration::from_secs(10);
/// Lifetime of a fresh positive answer before it counts as stale.
pub const DEFAULT_POSITIVE_TTL: Duration = Duration::from_secs(30);
/// Maximum age of a served location, measured from its last successful fetch.
pub const DEFAULT_MAX_STALE: Duration = Duration::from_secs(60);
/// Time to remember an authoritative 404.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(1);
/// Minimum retry interval after a failure or a regressing epoch.
pub const DEFAULT_ERROR_BACKOFF: Duration = Duration::from_millis(500);
/// Maximum number of cached jobs, including negative answers and failures. A new record evicts
/// an expired one first, then the oldest remembered 404 or failure, then the oldest location.
pub const DEFAULT_MAX_ENTRIES: usize = 4096;
/// Maximum number of distinct jobs queued or being fetched.
pub const DEFAULT_MAX_PENDING: usize = 1024;
/// Number of threads fetching locations concurrently.
pub const DEFAULT_FETCH_THREADS: usize = 2;

/// Cache lifetimes and capacity limits for the API location directory.
#[derive(Clone, Debug)]
pub struct LocationDirectoryConfig {
    /// Minimum positive age before a lookup schedules a refresh.
    pub refresh_after: Duration,
    /// Positive ages from this threshold to `max_stale` count as stale hits.
    pub positive_ttl: Duration,
    /// Hard positive age limit, including during backoff and refresh.
    pub max_stale: Duration,
    /// Lifetime of an authoritative negative answer.
    pub negative_ttl: Duration,
    /// Delay before retrying a failed or lower-epoch fetch.
    pub error_backoff: Duration,
    /// Maximum number of positive and negative cache records combined.
    pub max_entries: usize,
    /// Maximum number of distinct outstanding fetches, queued and active combined.
    pub max_pending: usize,
    /// Number of fetch workers.
    pub fetch_threads: usize,
}

impl Default for LocationDirectoryConfig {
    fn default() -> Self {
        Self {
            refresh_after: DEFAULT_REFRESH_AFTER,
            positive_ttl: DEFAULT_POSITIVE_TTL,
            max_stale: DEFAULT_MAX_STALE,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            error_backoff: DEFAULT_ERROR_BACKOFF,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_pending: DEFAULT_MAX_PENDING,
            fetch_threads: DEFAULT_FETCH_THREADS,
        }
    }
}

/// Cumulative lookup and fetch counts plus current cache occupancy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocationDirectoryStats {
    /// All lookups answered with a location.
    pub hits: u64,
    /// Hits served at or beyond the positive TTL.
    pub stale_hits: u64,
    /// Cold or expired lookups that scheduled a fetch.
    pub misses_queued: u64,
    /// Misses refused because all fetch slots were occupied.
    pub misses_refused: u64,
    /// All lookups answered with `NotFound`, including refused misses.
    pub negative_answers: u64,
    /// Valid HTTP 200 location responses, including discarded results.
    pub fetches_ok: u64,
    /// Authoritative HTTP 404 responses.
    pub fetches_not_found: u64,
    /// Transport, status or body failures.
    pub fetches_failed: u64,
    /// Locations discarded because the cache held a higher epoch.
    pub lower_epochs_dropped: u64,
    /// Number of cache records held, including expired ones awaiting eviction.
    pub entries_held: usize,
}

struct Entry {
    location: Option<SandboxLocation>,
    observed: Instant,
    // Also holds the negative TTL for a 404.
    pause: Option<(Instant, Duration)>,
}

impl Entry {
    fn paused(&self, now: Instant) -> bool {
        self.pause
            .is_some_and(|(since, ttl)| now.saturating_duration_since(since) < ttl)
    }

    fn keep_rank(&self, now: Instant, cfg: &LocationDirectoryConfig) -> u8 {
        if self.location.is_some() && now.saturating_duration_since(self.observed) < cfg.max_stale {
            2
        } else {
            u8::from(self.paused(now))
        }
    }
}

#[derive(Default, PartialEq)]
enum Stage {
    #[default]
    Queued,
    Fetching,
    Discard,
    FetchAgain,
}

#[derive(Default)]
struct Pending {
    stage: Stage,
    socket: Option<TcpStream>,
}

#[derive(Default)]
struct State {
    entries: HashMap<JobId, Entry>,
    pending: HashMap<JobId, Pending>,
    queue: VecDeque<JobId>,
    stats: LocationDirectoryStats,
    stopped: bool,
}

impl State {
    fn invalidate(&mut self, id: JobId) {
        self.entries.remove(&id);
        if let Some(work) = self.pending.get_mut(&id)
            && work.stage != Stage::Queued
        {
            work.stage = Stage::Discard;
        }
    }

    fn complete(
        &mut self,
        id: JobId,
        result: Result<Option<SandboxLocation>, ApiClientError>,
        now: Instant,
        cfg: &LocationDirectoryConfig,
    ) {
        match &result {
            Ok(Some(_)) => self.stats.fetches_ok += 1,
            Ok(None) => self.stats.fetches_not_found += 1,
            Err(_) => self.stats.fetches_failed += 1,
        }
        match self.pending.remove(&id).unwrap().stage {
            Stage::FetchAgain => {
                self.pending.insert(id, Pending::default());
                self.queue.push_back(id);
                return;
            }
            Stage::Discard => return,
            Stage::Fetching => {}
            Stage::Queued => unreachable!(),
        }
        if self.entries.len() == cfg.max_entries && !self.entries.contains_key(&id) {
            let (&victim, _) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.keep_rank(now, cfg), e.observed))
                .unwrap();
            self.invalidate(victim);
        }
        let entry = self.entries.entry(id).or_insert(Entry {
            location: None,
            observed: now,
            pause: None,
        });
        match result {
            Ok(Some(new))
                if entry
                    .location
                    .as_ref()
                    .is_some_and(|old| old.epoch > new.epoch) =>
            {
                self.stats.lower_epochs_dropped += 1;
                entry.pause = Some((now, cfg.error_backoff));
            }
            Ok(location) => {
                entry.pause = location.is_none().then_some((now, cfg.negative_ttl));
                entry.location = location;
                entry.observed = now;
            }
            Err(_) => {
                entry.pause = Some((now, cfg.error_backoff));
                if entry.location.is_none() {
                    entry.observed = now;
                }
            }
        }
    }
}

struct Shared {
    config: LocationDirectoryConfig,
    client: HttpApiClient,
    now: Box<dyn Fn() -> Instant + Send + Sync>,
    state: Mutex<State>,
    ready: Condvar,
}

impl Shared {
    fn run(&self) {
        loop {
            let mut state = self.state.lock().unwrap();
            while state.queue.is_empty() && !state.stopped {
                state = self.ready.wait(state).unwrap();
            }
            if state.stopped {
                return;
            }
            let id = state.queue.pop_front().unwrap();
            state.pending.get_mut(&id).unwrap().stage = Stage::Fetching;
            drop(state);

            let result = self.client.fetch_location(id, |stream| {
                let mut state = self.state.lock().unwrap();
                if state.stopped {
                    return false;
                }
                let work = state.pending.get_mut(&id).unwrap();
                work.socket = stream.try_clone().ok();
                work.socket.is_some()
            });
            let mut state = self.state.lock().unwrap();
            state.complete(id, result, (self.now)(), &self.config);
        }
    }
}

/// In-memory packet-path directory with bounded, asynchronous API fetches.
pub struct ApiLocationDirectory {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl ApiLocationDirectory {
    /// Start the fetch workers using the monotonic system clock.
    pub fn new(client: ApiClientConfig, config: LocationDirectoryConfig) -> io::Result<Self> {
        Self::with_clock(client, config, Instant::now)
    }

    /// Start the fetch workers with a caller-supplied monotonic clock.
    pub fn with_clock(
        client: ApiClientConfig,
        config: LocationDirectoryConfig,
        now: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if config.max_entries == 0
            || config.max_pending == 0
            || config.fetch_threads == 0
            || config.max_stale.is_zero()
            || config.negative_ttl.is_zero()
            || config.error_backoff.is_zero()
            || config.refresh_after > config.positive_ttl
            || config.positive_ttl > config.max_stale
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "need non-zero max_entries, max_pending, fetch_threads, max_stale, negative_ttl \
                 and error_backoff, and refresh_after <= positive_ttl <= max_stale",
            ));
        }
        let workers = config.fetch_threads;
        let mut dir = Self {
            shared: Arc::new(Shared {
                config,
                client: HttpApiClient::new(client),
                now: Box::new(now),
                state: Mutex::default(),
                ready: Condvar::new(),
            }),
            workers: Vec::new(),
        };
        for _ in 0..workers {
            let shared = Arc::clone(&dir.shared);
            dir.workers.push(
                thread::Builder::new()
                    .name("edge-location-fetch".into())
                    .spawn(move || shared.run())?,
            );
        }
        Ok(dir)
    }

    /// Forget a cached answer and discard any fetch started before invalidation.
    pub fn invalidate(&self, job_id: JobId) {
        self.shared.state.lock().unwrap().invalidate(job_id);
    }

    /// Snapshot the counters and cache occupancy under one lock.
    pub fn stats(&self) -> LocationDirectoryStats {
        let state = self.shared.state.lock().unwrap();
        LocationDirectoryStats {
            entries_held: state.entries.len(),
            ..state.stats
        }
    }
}

impl LocationLookup for ApiLocationDirectory {
    fn lookup_location(&self, id: JobId) -> LookupResult<SandboxLocation> {
        let cfg = &self.shared.config;
        let mut state = self.shared.state.lock().unwrap();
        let now = (self.shared.now)();
        let mut answer = LookupResult::Pending;
        let mut fetch = true;
        if let Some(entry) = state.entries.get(&id) {
            let age = now.saturating_duration_since(entry.observed);
            fetch = !entry.paused(now);
            if let Some(loc) = &entry.location
                && age < cfg.max_stale
            {
                answer = LookupResult::Found(loc.clone());
                fetch &= age >= cfg.refresh_after;
                state.stats.hits += 1;
                state.stats.stale_hits += u64::from(age >= cfg.positive_ttl);
            } else if !fetch {
                answer = LookupResult::NotFound;
            }
        }
        if fetch {
            let miss = answer == LookupResult::Pending;
            if let Some(work) = state.pending.get_mut(&id) {
                if work.stage == Stage::Discard {
                    work.stage = Stage::FetchAgain;
                    state.stats.misses_queued += u64::from(miss);
                }
            } else if state.pending.len() < cfg.max_pending {
                state.pending.insert(id, Pending::default());
                state.queue.push_back(id);
                state.stats.misses_queued += u64::from(miss);
                self.shared.ready.notify_one();
            } else if miss {
                state.stats.misses_refused += 1;
                answer = LookupResult::NotFound;
            }
        }
        if answer == LookupResult::NotFound {
            state.stats.negative_answers += 1;
        }
        answer
    }
}

impl Drop for ApiLocationDirectory {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.stopped = true;
        for work in state.pending.values() {
            if let Some(stream) = &work.socket {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        self.shared.ready.notify_all();
        drop(state);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::PlacementEpoch;

    #[test]
    fn out_of_order_instant_timestamps_do_not_panic() {
        let cfg = LocationDirectoryConfig::default();
        let earlier = Instant::now();
        let later = earlier + Duration::from_secs(10);
        let id = JobId::new(1, 7);

        let loc = SandboxLocation {
            job_id: id,
            worker_id: 1,
            worker_addr: "127.0.0.1:4000".parse().unwrap(),
            epoch: PlacementEpoch(1),
            network_id: 1,
            region_id: 1,
        };

        let positive = Entry {
            location: Some(loc),
            observed: later,
            pause: Some((later, cfg.error_backoff)),
        };
        // `earlier < later`: saturating_duration_since returns Duration::ZERO instead of panicking.
        assert!(positive.paused(earlier));
        assert_eq!(positive.keep_rank(earlier, &cfg), 2);

        let negative = Entry {
            location: None,
            observed: later,
            pause: Some((later, cfg.negative_ttl)),
        };
        assert!(negative.paused(earlier));
        assert_eq!(negative.keep_rank(earlier, &cfg), 1);

        // Also verify lookup path when clock moves backward relative to a cached entry.
        let dir = ApiLocationDirectory::with_clock(
            ApiClientConfig::new("127.0.0.1:1".parse().unwrap()),
            cfg,
            move || earlier,
        )
        .unwrap();
        {
            let mut state = dir.shared.state.lock().unwrap();
            state.entries.insert(id, positive);
        }
        assert!(matches!(dir.lookup_location(id), LookupResult::Found(_)));
    }
}
