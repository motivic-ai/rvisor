#![forbid(unsafe_code)]

//! Integration tests for [`ResolvingLocationDirectory`] and switch-level location-miss accounting.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};
use rvisor_worker_switch::{
    DEFAULT_MAX_ENTRIES, DEFAULT_MAX_PENDING_PER_REQUESTER, EgressPolicy, InMemoryAliasDirectory,
    InMemoryNicPort, LocationAnswer, LocationEntry, LocationFetch, LocationFetchError,
    LocationLookup, LocationResolverConfig, ManualClock, MeshSet, MockUpstreamResolver,
    MonotonicClock, NicFrame, RateLimits, ResolvingLocationDirectory, SandboxRegistration, Switch,
    SwitchConfig, SwitchStats, UdpTunnelTransport, build_ipv6_udp_packet,
};

type FetchResult = Result<Option<LocationEntry>, LocationFetchError>;

#[derive(Clone, Debug)]
struct GateEntry {
    blocked: bool,
    /// Number of waiting calls permitted to pass while `blocked == true`.
    permits: usize,
    response: FetchResult,
}

impl Default for GateEntry {
    fn default() -> Self {
        Self {
            blocked: false,
            permits: 0,
            response: Ok(None),
        }
    }
}

struct FakeState {
    default_blocked: bool,
    gates: HashMap<JobId, GateEntry>,
    call_log: Vec<(JobId, Instant)>,
    fetches_entered: usize,
    fetches_left: usize,
    in_flight: usize,
}

/// Gated fake [`LocationFetch`] with per-id blocking gates, scripted outcomes, call log, and
/// entered/left counters.
struct FakeLocationFetch {
    state: Mutex<FakeState>,
    cvar: Condvar,
}

/// RAII guard that unblocks every gate on drop so test unwinds never hang `Drop` of
/// [`ResolvingLocationDirectory`].
struct ReleaseOnDrop(Arc<FakeLocationFetch>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

impl FakeLocationFetch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                default_blocked: false,
                gates: HashMap::new(),
                call_log: Vec::new(),
                fetches_entered: 0,
                fetches_left: 0,
                in_flight: 0,
            }),
            cvar: Condvar::new(),
        })
    }

    fn new_all_blocked() -> Arc<Self> {
        let fake = Self::new();
        fake.state.lock().unwrap().default_blocked = true;
        fake
    }

    fn release_on_drop(self: &Arc<Self>) -> ReleaseOnDrop {
        ReleaseOnDrop(Arc::clone(self))
    }

    /// Block all future fetches for `job_id` until released or opened.
    fn block(&self, job_id: JobId) {
        let mut st = self.state.lock().unwrap();
        let gate = st.gates.entry(job_id).or_default();
        gate.blocked = true;
        gate.permits = 0;
    }

    /// Open `job_id` permanently (until `block` is called again) returning `response`.
    fn open(&self, job_id: JobId, response: FetchResult) {
        {
            let mut st = self.state.lock().unwrap();
            let gate = st.gates.entry(job_id).or_default();
            gate.blocked = false;
            gate.permits = 0;
            gate.response = response;
        }
        self.cvar.notify_all();
    }

    /// Set `response` for `job_id` and allow one blocked fetch to proceed (keeping the gate
    /// closed for any subsequent fetch).
    fn release_once(&self, job_id: JobId, response: FetchResult) {
        {
            let mut st = self.state.lock().unwrap();
            let gate = st.gates.entry(job_id).or_default();
            gate.blocked = true;
            gate.permits += 1;
            gate.response = response;
        }
        self.cvar.notify_all();
    }

    /// Unblock every gate immediately (unconfigured IDs return `Ok(None)`).
    fn release_all(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.default_blocked = false;
            for gate in st.gates.values_mut() {
                gate.blocked = false;
            }
        }
        self.cvar.notify_all();
    }

    fn call_count(&self, job_id: JobId) -> usize {
        self.state
            .lock()
            .unwrap()
            .call_log
            .iter()
            .filter(|(id, _)| *id == job_id)
            .count()
    }

    fn call_log(&self) -> Vec<(JobId, Instant)> {
        self.state.lock().unwrap().call_log.clone()
    }

    fn fetches_entered(&self) -> usize {
        self.state.lock().unwrap().fetches_entered
    }

    fn fetches_left(&self) -> usize {
        self.state.lock().unwrap().fetches_left
    }

    fn in_flight(&self) -> usize {
        self.state.lock().unwrap().in_flight
    }

    fn wait_for_entered(&self, job_id: JobId, min_count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        loop {
            let count = st.call_log.iter().filter(|(id, _)| *id == job_id).count();
            if count >= min_count {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {min_count} fetches of {job_id:?} (got {count})"
            );
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }

    fn wait_for_in_flight(&self, min_in_flight: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.in_flight < min_in_flight {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {min_in_flight} in-flight fetches (got {})",
                st.in_flight
            );
            let (guard, _) = self.cvar.wait_timeout(st, rem).unwrap();
            st = guard;
        }
    }
}

impl LocationFetch for FakeLocationFetch {
    fn fetch(&self, job_id: JobId) -> FetchResult {
        let mut st = self.state.lock().unwrap();
        st.call_log.push((job_id, Instant::now()));
        st.fetches_entered += 1;
        st.in_flight += 1;
        self.cvar.notify_all();

        let response = loop {
            let default_blocked = st.default_blocked;
            let blocked = match st.gates.get_mut(&job_id) {
                Some(gate) => {
                    if !gate.blocked {
                        false
                    } else if gate.permits > 0 {
                        gate.permits -= 1;
                        false
                    } else {
                        true
                    }
                }
                None => default_blocked,
            };
            if !blocked {
                break st
                    .gates
                    .get(&job_id)
                    .map(|g| g.response.clone())
                    .unwrap_or(Ok(None));
            }
            st = self.cvar.wait(st).unwrap();
        };

        st.in_flight -= 1;
        st.fetches_left += 1;
        self.cvar.notify_all();
        response
    }
}

fn entry(job_id: JobId, worker_id: WorkerId, port: u16, epoch: u64) -> LocationEntry {
    LocationEntry {
        job_id,
        worker_id,
        worker_addr: SocketAddr::from(([127, 0, 0, 1], port)),
        region_id: 1,
        epoch: PlacementEpoch(epoch),
        tenant_id: 1,
        environment_id: 0,
        network_id: 42,
        mesh_ids: MeshSet::EMPTY,
    }
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::yield_now();
    }
}

// ============================================================================
// Test 1: Non-blocking miss, release, and concurrent deduplication
// ============================================================================

#[test]
fn lookup_returns_none_while_blocked_and_deduplicates_concurrent_misses() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job1 = JobId::new(1, 101);
    fake.block(job1);

    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        clock,
    ));
    let _guard = fake.release_on_drop();

    // The gate for job1 stays closed until release_once below, so returning here proves lookup
    // did not wait on fetch.
    assert_eq!(dir.lookup(job1), None);

    fake.wait_for_entered(job1, 1, Duration::from_secs(5));

    // N concurrent lookups for the same id must all return None and enqueue no extra fetches.
    const THREADS: usize = 16;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let dir = Arc::clone(&dir);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for _ in 0..10 {
                assert_eq!(dir.lookup(job1), None);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(fake.call_count(job1), 1);
    let st = dir.stats();
    assert_eq!(st.misses_enqueued, 1);
    assert_eq!(st.pending, 1);

    let expected = entry(job1, 10, 7001, 1);
    fake.release_once(job1, Ok(Some(expected)));

    wait_until("resolved entry", Duration::from_secs(5), || {
        dir.stats().pending == 0 && dir.stats().fetches_ok == 1
    });

    assert_eq!(dir.lookup(job1), Some(expected));
    assert_eq!(fake.call_count(job1), 1);
    let st = dir.stats();
    assert_eq!(st.hits, 1);
    assert_eq!(st.fetches_ok, 1);
    assert_eq!(st.entries, 1);
    assert_eq!(st.pending, 0);
}

// ============================================================================
// Test 2: Stale-while-refreshing and failing refresh until max_stale
// ============================================================================

#[test]
fn stale_while_refreshing_and_failed_refresh_until_max_stale() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job1 = JobId::new(1, 201);
    let v1 = entry(job1, 10, 7010, 1);
    let v2 = entry(job1, 20, 7020, 2);

    fake.open(job1, Ok(Some(v1)));

    let cfg = LocationResolverConfig {
        refresh_after: Duration::from_secs(10),
        max_stale: Duration::from_secs(60),
        error_backoff: Duration::from_millis(500),
        ..LocationResolverConfig::default()
    };
    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        cfg,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _guard = fake.release_on_drop();

    // Populate v1 at t = 1_000.
    assert_eq!(dir.lookup(job1), None);
    wait_until("v1 stored", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 1 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job1), Some(v1));
    assert_eq!(dir.stats().hits, 1);

    // Advance to refresh_after (t = 11_000): still returns v1, enqueues exactly one refresh.
    fake.block(job1);
    clock.set_ms(11_000);
    for _ in 0..5 {
        assert_eq!(dir.lookup(job1), Some(v1));
    }
    fake.wait_for_entered(job1, 2, Duration::from_secs(5));
    assert_eq!(fake.call_count(job1), 2);
    assert_eq!(dir.stats().stale_hits, 5);
    assert_eq!(dir.stats().misses_enqueued, 2);

    // Release v2 (higher epoch, different worker address); it replaces v1 at t = 11_000.
    fake.release_once(job1, Ok(Some(v2)));
    wait_until("v2 stored", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 2 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job1), Some(v2));

    // Now simulate a control-plane outage: refresh fails at t = 21_000.
    fake.open(job1, Err(LocationFetchError::new("directory unreachable")));
    clock.set_ms(21_000);
    assert_eq!(dir.lookup(job1), Some(v2));
    wait_until("failed refresh settled", Duration::from_secs(5), || {
        dir.stats().fetches_failed == 1 && dir.stats().pending == 0
    });

    // Old entry stays in place while within error_backoff (no extra fetch) and right up to max_stale.
    clock.set_ms(21_200);
    assert_eq!(dir.lookup(job1), Some(v2));
    wait_until(
        "no pending fetch during backoff",
        Duration::from_secs(5),
        || dir.stats().pending == 0,
    );
    assert_eq!(dir.stats().misses_enqueued, 3);
    assert_eq!(fake.call_count(job1), 3);

    // At t = 11_000 + 59_999 (1 ms before max_stale): still returns v2.
    clock.set_ms(70_999);
    assert_eq!(dir.lookup(job1), Some(v2));
    wait_until(
        "second failed refresh settled",
        Duration::from_secs(5),
        || dir.stats().fetches_failed == 2 && dir.stats().pending == 0,
    );

    // At t = 11_000 + 60_000 (at max_stale): no longer returned.
    clock.set_ms(71_000);
    assert_eq!(dir.lookup(job1), None);

    // After error_backoff elapses, over-max_stale triggers a fetch again.
    let before_calls = fake.call_count(job1);
    clock.set_ms(71_500);
    assert_eq!(dir.lookup(job1), None);
    fake.wait_for_entered(job1, before_calls + 1, Duration::from_secs(5));
}

// ============================================================================
// Test 3: Negative and error marks bound fetch rate
// ============================================================================

#[test]
fn negative_and_error_marks_bound_fetch_rate() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job_nf = JobId::new(1, 301);
    let job_err = JobId::new(1, 302);
    let job_rate_nf = JobId::new(1, 303);
    let job_rate_err = JobId::new(1, 304);

    fake.open(job_nf, Ok(None));
    fake.open(job_err, Err(LocationFetchError::new("connect refused")));
    fake.open(job_rate_nf, Ok(None));
    fake.open(job_rate_err, Err(LocationFetchError::new("503")));

    let cfg = LocationResolverConfig {
        negative_ttl: Duration::from_secs(1),
        error_backoff: Duration::from_millis(500),
        ..LocationResolverConfig::default()
    };
    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        cfg,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _guard = fake.release_on_drop();

    // Ok(None) remembered for negative_ttl (1 s).
    assert_eq!(dir.lookup(job_nf), None);
    wait_until("not found recorded", Duration::from_secs(5), || {
        dir.stats().fetches_not_found == 1 && dir.stats().pending == 0
    });
    for _ in 0..25 {
        assert_eq!(dir.lookup(job_nf), None);
    }
    clock.set_ms(1_999);
    for _ in 0..25 {
        assert_eq!(dir.lookup(job_nf), None);
    }
    assert_eq!(fake.call_count(job_nf), 1);
    assert_eq!(dir.stats().negative_hits, 50);

    clock.set_ms(2_000);
    assert_eq!(dir.lookup(job_nf), None);
    wait_until("second not-found fetch", Duration::from_secs(5), || {
        dir.stats().fetches_not_found == 2 && dir.stats().pending == 0
    });
    assert_eq!(fake.call_count(job_nf), 2);

    // Err remembered for error_backoff (500 ms).
    assert_eq!(dir.lookup(job_err), None);
    wait_until("error recorded", Duration::from_secs(5), || {
        dir.stats().fetches_failed == 1 && dir.stats().pending == 0
    });
    clock.set_ms(2_499);
    for _ in 0..20 {
        assert_eq!(dir.lookup(job_err), None);
    }
    assert_eq!(fake.call_count(job_err), 1);

    clock.set_ms(2_500);
    assert_eq!(dir.lookup(job_err), None);
    wait_until("second error fetch", Duration::from_secs(5), || {
        dir.stats().fetches_failed == 2 && dir.stats().pending == 0
    });
    assert_eq!(fake.call_count(job_err), 2);

    // Tight lookup loop across a 3 000 ms driven clock window (30 steps of 100 ms):
    // negative_ttl = 1 000 ms -> exactly 3 fetches; error_backoff = 500 ms -> exactly 6 fetches.
    clock.set_ms(10_000);
    for step in 0..30u64 {
        clock.set_ms(10_000 + step * 100);
        for _ in 0..20 {
            assert_eq!(dir.lookup(job_rate_nf), None);
            assert_eq!(dir.lookup(job_rate_err), None);
        }
        wait_until("step fetches settled", Duration::from_secs(5), || {
            dir.stats().pending == 0
        });
    }
    assert_eq!(fake.call_count(job_rate_nf), 3);
    assert_eq!(fake.call_count(job_rate_err), 6);
}

// ============================================================================
// Test 4: Monotonic PlacementEpoch fencing for fetch and insert
// ============================================================================

#[test]
fn monotonic_epoch_fencing_for_fetch_and_insert() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job1 = JobId::new(1, 401);

    let cfg = LocationResolverConfig {
        refresh_after: Duration::from_secs(5),
        max_stale: Duration::from_secs(30),
        error_backoff: Duration::from_millis(500),
        ..LocationResolverConfig::default()
    };
    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        cfg,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );
    let _guard = fake.release_on_drop();

    let e5 = entry(job1, 10, 7005, 5);
    assert!(dir.insert(e5));
    assert_eq!(dir.lookup(job1), Some(e5));

    // Lower epoch via insert is discarded and counted.
    let e4 = entry(job1, 9, 7004, 4);
    assert!(!dir.insert(e4));
    assert_eq!(dir.stats().stale_epochs_discarded, 1);
    assert_eq!(dir.lookup(job1), Some(e5));

    // Equal epoch via insert replaces.
    let e5_b = entry(job1, 10, 7055, 5);
    assert!(dir.insert(e5_b));
    assert_eq!(dir.lookup(job1), Some(e5_b));

    // Lower epoch via background fetch is discarded and counted.
    let e3 = entry(job1, 8, 7003, 3);
    fake.open(job1, Ok(Some(e3)));
    clock.set_ms(6_000);
    assert_eq!(dir.lookup(job1), Some(e5_b));
    wait_until(
        "stale epoch fetch completed",
        Duration::from_secs(5),
        || dir.stats().fetches_ok == 1 && dir.stats().pending == 0,
    );
    assert_eq!(dir.stats().stale_epochs_discarded, 2);
    assert_eq!(dir.lookup(job1), Some(e5_b));

    // Higher epoch via background fetch replaces.
    let e6 = entry(job1, 11, 7006, 6);
    fake.open(job1, Ok(Some(e6)));
    clock.set_ms(6_500);
    assert_eq!(dir.lookup(job1), Some(e5_b));
    wait_until("higher epoch fetch applied", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 2 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job1), Some(e6));
    assert_eq!(dir.stats().stale_epochs_discarded, 2);
}

// ============================================================================
// Test 5: Pending queue bound and table eviction order
// ============================================================================

#[test]
fn pending_queue_and_table_eviction_bounds() {
    // Part A: max_pending bound with all fetches blocked.
    {
        let fake = FakeLocationFetch::new_all_blocked();
        let clock = Arc::new(ManualClock::new(1_000));
        let max_pending = 8usize;
        let overflow = 5usize;
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                max_pending,
                workers: 2,
                ..LocationResolverConfig::default()
            },
            clock,
        );
        let _guard = fake.release_on_drop();

        for i in 1..=(max_pending + overflow) as u64 {
            assert_eq!(dir.lookup(JobId::new(1, i)), None);
        }
        let st = dir.stats();
        assert_eq!(st.misses_enqueued, max_pending as u64);
        assert_eq!(st.misses_dropped_full, overflow as u64);
        assert_eq!(st.pending, max_pending);

        // Looking up the already-pending IDs again neither re-enqueues nor counts as full-dropped.
        for i in 1..=max_pending as u64 {
            assert_eq!(dir.lookup(JobId::new(1, i)), None);
        }
        assert_eq!(dir.stats().misses_enqueued, max_pending as u64);
        assert_eq!(dir.stats().misses_dropped_full, overflow as u64);

        fake.release_all();
        wait_until("all pending drained", Duration::from_secs(5), || {
            dir.stats().pending == 0
        });
        let log = fake.call_log();
        assert_eq!(log.len(), max_pending);
        let unique: std::collections::HashSet<JobId> = log.iter().map(|(id, _)| *id).collect();
        assert_eq!(unique.len(), max_pending);
    }

    // Part B: max_entries eviction rule:
    // - When marks exist, a new id evicts the oldest mark (expired or not) and no positive.
    // - When no marks exist, a new id evicts the least recently fetched positive.
    // - Refreshing a positive moves it to the back so it is not the next victim.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                refresh_after: Duration::from_secs(10),
                max_stale: Duration::from_secs(60),
                negative_ttl: Duration::from_secs(10),
                error_backoff: Duration::from_secs(10),
                max_entries: 4,
                workers: 1,
                ..LocationResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let _guard = fake.release_on_drop();

        let pos_a = JobId::new(2, 1);
        let neg_1 = JobId::new(2, 2);
        let pos_b = JobId::new(2, 3);
        let err_2 = JobId::new(2, 4);
        let pos_c = JobId::new(2, 5);
        let pos_d = JobId::new(2, 6);
        let pos_e = JobId::new(2, 7);

        // Fill table with 2 positives and 2 unexpired marks (order: pos_a, neg_1, pos_b, err_2).
        assert!(dir.insert(entry(pos_a, 10, 7001, 1)));
        clock.set_ms(1_100);
        fake.open(neg_1, Ok(None));
        assert_eq!(dir.lookup(neg_1), None);
        wait_until("neg_1 stored", Duration::from_secs(5), || {
            dir.stats().fetches_not_found == 1 && dir.stats().pending == 0
        });
        clock.set_ms(1_200);
        assert!(dir.insert(entry(pos_b, 10, 7003, 1)));
        clock.set_ms(1_300);
        fake.open(err_2, Err(LocationFetchError::new("temporary error")));
        assert_eq!(dir.lookup(err_2), None);
        wait_until("err_2 stored", Duration::from_secs(5), || {
            dir.stats().fetches_failed == 1 && dir.stats().pending == 0
        });
        assert_eq!(dir.stats().entries, 4);

        // 1. Table full of positives and marks: storing pos_c evicts the oldest mark (neg_1)
        // even though it has not expired, and evicts no positive.
        clock.set_ms(1_400);
        assert!(dir.insert(entry(pos_c, 10, 7005, 1)));
        assert_eq!(dir.stats().evictions, 1);
        assert_eq!(dir.stats().entries, 4);

        // pos_a, pos_b, pos_c all survive; err_2 is still cached as a mark; neg_1 was evicted.
        let misses_before = dir.stats().misses_enqueued;
        let neg_hits_before = dir.stats().negative_hits;
        assert!(dir.lookup(pos_a).is_some());
        assert!(dir.lookup(pos_b).is_some());
        assert!(dir.lookup(pos_c).is_some());
        assert_eq!(dir.lookup(err_2), None);
        assert_eq!(dir.stats().misses_enqueued, misses_before);
        assert_eq!(dir.stats().negative_hits, neg_hits_before + 1);

        // Storing pos_d evicts the remaining mark (err_2), leaving all 4 positives in the table.
        clock.set_ms(1_500);
        assert!(dir.insert(entry(pos_d, 10, 7006, 1)));
        assert_eq!(dir.stats().evictions, 2);
        assert_eq!(dir.stats().entries, 4);
        let misses_before = dir.stats().misses_enqueued;
        assert!(dir.lookup(pos_a).is_some());
        assert!(dir.lookup(pos_b).is_some());
        assert!(dir.lookup(pos_c).is_some());
        assert!(dir.lookup(pos_d).is_some());
        assert_eq!(dir.stats().misses_enqueued, misses_before);

        // 2. Refresh pos_a so positives order becomes [pos_b, pos_c, pos_d, pos_a]:
        // pos_a is NOT the next victim; pos_b (least recently fetched) is.
        clock.set_ms(1_600);
        assert!(dir.insert(entry(pos_a, 10, 7001, 2)));
        assert_eq!(dir.stats().evictions, 2);
        assert_eq!(dir.stats().entries, 4);

        // 3. With no marks present, storing pos_e evicts the least recently fetched positive (pos_b).
        clock.set_ms(1_700);
        assert!(dir.insert(entry(pos_e, 10, 7007, 1)));
        assert_eq!(dir.stats().evictions, 3);
        assert_eq!(dir.stats().entries, 4);

        let misses_before = dir.stats().misses_enqueued;
        assert!(dir.lookup(pos_a).is_some());
        assert!(dir.lookup(pos_c).is_some());
        assert!(dir.lookup(pos_d).is_some());
        assert!(dir.lookup(pos_e).is_some());
        assert_eq!(dir.stats().misses_enqueued, misses_before);

        // pos_b was evicted, so looking it up now misses and enqueues a fetch.
        fake.block(pos_b);
        assert_eq!(dir.lookup(pos_b), None);
        assert_eq!(dir.stats().misses_enqueued, misses_before + 1);
    }
}

// ============================================================================
// Test 6: invalidate and on_worker_departed
// ============================================================================

#[test]
fn invalidate_and_on_worker_departed() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job_a = JobId::new(1, 601);
    let job_b = JobId::new(1, 602);
    let job_c = JobId::new(1, 603);
    let job_neg = JobId::new(1, 604);

    let entry_a = entry(job_a, 10, 7010, 1);
    let entry_b = entry(job_b, 10, 7010, 1);
    let entry_c = entry(job_c, 20, 7020, 1);
    fake.open(job_a, Ok(Some(entry_a)));
    fake.open(job_b, Ok(Some(entry_b)));
    fake.open(job_neg, Ok(None));

    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        clock,
    );
    let _guard = fake.release_on_drop();

    assert!(dir.insert(entry_a));
    assert!(dir.insert(entry_b));
    assert!(dir.insert(entry_c));
    assert_eq!(dir.lookup(job_neg), None);
    wait_until("negative cached", Duration::from_secs(5), || {
        dir.stats().fetches_not_found == 1 && dir.stats().pending == 0
    });

    // invalidate forgets a negative mark so the next lookup fetches immediately.
    assert!(dir.invalidate(job_neg));
    assert!(!dir.invalidate(job_neg));
    assert_eq!(dir.lookup(job_neg), None);
    wait_until(
        "refetched after invalidate(neg)",
        Duration::from_secs(5),
        || dir.stats().fetches_not_found == 2 && dir.stats().pending == 0,
    );

    // invalidate forgets a positive entry so the next lookup fetches again.
    assert!(dir.invalidate(job_a));
    assert_eq!(dir.lookup(job_a), None);
    wait_until("job_a refetched", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 1 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job_a), Some(entry_a));

    // on_worker_departed(10) drops job_a and job_b, leaving job_c (worker 20) untouched.
    assert_eq!(dir.on_worker_departed(10), 2);
    assert_eq!(dir.lookup(job_c), Some(entry_c));
    assert_eq!(fake.call_count(job_c), 0);

    assert_eq!(dir.lookup(job_a), None);
    assert_eq!(dir.lookup(job_b), None);
    wait_until(
        "departed worker jobs refetched",
        Duration::from_secs(5),
        || fake.call_count(job_a) == 2 && fake.call_count(job_b) == 1 && dir.stats().pending == 0,
    );
}

// ============================================================================
// Test 7: Wake hook fires once per resolved miss, off-lock, on a resolver thread
// ============================================================================

#[test]
fn wake_hook_fires_once_per_resolved_miss_without_lock_held() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let job1 = JobId::new(1, 701);
    let v1 = entry(job1, 10, 7010, 1);
    let v2 = entry(job1, 20, 7020, 2);
    let v3 = entry(job1, 30, 7030, 3);

    fake.block(job1);

    let cfg = LocationResolverConfig {
        refresh_after: Duration::from_secs(10),
        max_stale: Duration::from_secs(60),
        ..LocationResolverConfig::default()
    };
    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        cfg,
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    ));
    let _guard = fake.release_on_drop();

    let caller_tid = thread::current().id();
    let (tx, rx) = mpsc::channel();
    let dir_weak = Arc::downgrade(&dir);
    dir.set_on_resolved(Box::new(move |id| {
        let dir = dir_weak.upgrade().expect("directory alive during hook");
        // Calling lookup() and stats() from inside the hook proves no directory lock is held.
        let found = dir.lookup(id);
        let stats = dir.stats();
        let _ = tx.send((id, thread::current().id(), found, stats));
    }));

    assert_eq!(dir.lookup(job1), None);
    fake.wait_for_entered(job1, 1, Duration::from_secs(5));
    fake.release_once(job1, Ok(Some(v1)));

    let (woke_id, hook_tid, found_in_hook, stats_in_hook) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("wake hook must fire on resolved miss");
    assert_eq!(woke_id, job1);
    assert_ne!(hook_tid, caller_tid, "hook must run on a resolver thread");
    assert_eq!(found_in_hook, Some(v1));
    assert_eq!(stats_in_hook.entries, 1);

    // A stale refresh (not missing) must NOT fire the wake hook again.
    clock.set_ms(11_000);
    assert_eq!(dir.lookup(job1), Some(v1));
    fake.wait_for_entered(job1, 2, Duration::from_secs(5));
    fake.release_once(job1, Ok(Some(v2)));
    wait_until("stale refresh completed", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 2 && dir.stats().pending == 0
    });
    assert!(rx.try_recv().is_err(), "stale refresh must not fire hook");

    // Once over max_stale (treated as missing), resolving again fires the hook once.
    clock.set_ms(71_000);
    assert_eq!(dir.lookup(job1), None);
    fake.wait_for_entered(job1, 3, Duration::from_secs(5));
    fake.release_once(job1, Ok(Some(v3)));
    let (woke_id2, _, found2, _) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("hook must fire after over-max_stale miss resolves");
    assert_eq!(woke_id2, job1);
    assert_eq!(found2, Some(v3));
    assert!(rx.try_recv().is_err());

    // Absent (Ok(None)), failed (Err), and invalidated fetches for missing IDs also fire the hook.
    let job_absent = JobId::new(1, 702);
    fake.block(job_absent);
    assert_eq!(dir.lookup(job_absent), None);
    fake.wait_for_entered(job_absent, 1, Duration::from_secs(5));
    fake.release_once(job_absent, Ok(None));
    let (woke_absent, _, found_absent, _) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("hook must fire when missing id settles absent");
    assert_eq!(woke_absent, job_absent);
    assert_eq!(found_absent, None);

    let job_err = JobId::new(1, 703);
    fake.block(job_err);
    assert_eq!(dir.lookup(job_err), None);
    fake.wait_for_entered(job_err, 1, Duration::from_secs(5));
    fake.release_once(job_err, Err(LocationFetchError::new("boom")));
    let (woke_err, _, found_err, _) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("hook must fire when missing id settles with error");
    assert_eq!(woke_err, job_err);
    assert_eq!(found_err, None);

    let job_inv = JobId::new(1, 704);
    fake.block(job_inv);
    assert_eq!(dir.lookup(job_inv), None);
    fake.wait_for_entered(job_inv, 1, Duration::from_secs(5));
    assert!(!dir.invalidate(job_inv));
    fake.release_once(job_inv, Ok(Some(entry(job_inv, 10, 7010, 1))));
    let (woke_inv, _, _, _) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("hook must fire when missing id fetch is discarded by invalidate");
    assert_eq!(woke_inv, job_inv);
    assert!(rx.try_recv().is_err());
}

// ============================================================================
// Test 8: stop() and Drop wait for in-flight fetch and discard post-stop result
// ============================================================================

#[test]
fn stop_and_drop_wait_for_in_flight_fetch_and_discard_result() {
    // Subtest A: stop() waits for the in-flight fetch to return and discards its result.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let job1 = JobId::new(1, 801);
        fake.block(job1);

        let dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                workers: 2,
                ..LocationResolverConfig::default()
            },
            clock,
        ));
        let _guard = fake.release_on_drop();

        assert_eq!(dir.lookup(job1), None);
        fake.wait_for_in_flight(1, Duration::from_secs(5));

        let (done_tx, done_rx) = mpsc::channel();
        let stopper_dir = Arc::clone(&dir);
        let stopper = thread::spawn(move || {
            stopper_dir.stop();
            let _ = done_tx.send(());
        });

        // stop() must wait while the in-flight fetch is still blocked on its gate.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "stop() returned while fetch was still in flight"
        );

        fake.release_once(job1, Ok(Some(entry(job1, 10, 7001, 1))));
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stop() must return promptly once in-flight fetch finishes");
        stopper.join().unwrap();

        assert_eq!(fake.fetches_entered(), 1);
        assert_eq!(fake.fetches_left(), 1);
        assert_eq!(fake.in_flight(), 0);
        // Result arriving after stop() must NOT be stored.
        assert_eq!(dir.lookup(job1), None);
        let st = dir.stats();
        assert_eq!(st.entries, 0);
        assert_eq!(st.pending, 0);
    }

    // Subtest B: Drop waits for an in-flight fetch blocked on its gate and joins every thread.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let job2 = JobId::new(1, 802);
        fake.block(job2);

        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                workers: 2,
                ..LocationResolverConfig::default()
            },
            clock,
        );
        let _guard = fake.release_on_drop();

        assert_eq!(dir.lookup(job2), None);
        fake.wait_for_in_flight(1, Duration::from_secs(5));

        let (dropped_tx, dropped_rx) = mpsc::channel();
        let dropper = thread::spawn(move || {
            drop(dir);
            let _ = dropped_tx.send(());
        });

        assert!(
            dropped_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "Drop returned while fetch was still in flight"
        );

        fake.release_once(job2, Ok(Some(entry(job2, 10, 7002, 1))));
        dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Drop must return promptly once gate is released");
        dropper.join().unwrap();

        assert_eq!(fake.fetches_entered(), 1);
        assert_eq!(fake.fetches_left(), 1);
        assert_eq!(fake.in_flight(), 0);
    }
}

// ============================================================================
// Test 9: Slow directory does not slow the packet path
// ============================================================================

#[test]
fn slow_directory_does_not_slow_packet_path() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let max_pending = 256usize;
    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig {
            max_pending,
            workers: 2,
            ..LocationResolverConfig::default()
        },
        clock,
    );
    let _guard = fake.release_on_drop();

    let start = Instant::now();
    for i in 0..10_000u64 {
        let id = JobId::new(1, i % 1_000);
        assert_eq!(dir.lookup(id), None);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "10 000 lookups with every fetch blocked took too long: {elapsed:?}"
    );

    let st = dir.stats();
    assert!(st.misses_enqueued <= max_pending as u64);
    assert_eq!(st.misses_enqueued, max_pending as u64);
    assert_eq!(st.pending, max_pending);
    assert!(st.misses_dropped_full > 0);
}

// ============================================================================
// Test 10: Switch level — hold & release on settlement, plus hold_ms = 0 drop
// ============================================================================

#[test]
fn switch_holds_first_frame_and_delivers_on_settle_or_drops_when_hold_disabled() {
    const NETWORK: u64 = 42;
    const INTER_KEY: [u8; 32] = [0x3C; 32];
    const POLICY_KEY: [u8; 32] = [0xA5; 32];
    const INTRA_KEY: [u8; 32] = [0x11; 32];

    // Part A: default hold enabled — first frame is held, not dropped, and delivered byte-for-byte
    // once the fetch settles and one poll_once runs.
    {
        let clock = Arc::new(ManualClock::new(1_000));
        let fake = FakeLocationFetch::new();
        let job_a = JobId::new(1, 1001);
        let job_b = JobId::new(1, 1002);
        fake.block(job_b);

        let resolving_dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        ));
        let _guard = fake.release_on_drop();

        let spawn_switch =
            |worker_id: WorkerId, locations: Arc<dyn LocationLookup>| -> Arc<Switch> {
                let mut cfg = SwitchConfig::new(worker_id, 1, INTER_KEY, POLICY_KEY);
                cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
                let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
                Arc::new(
                    Switch::new(
                        cfg,
                        Arc::new(UdpTunnelTransport::bind(addr).expect("bind tunnel socket")),
                        locations,
                        Arc::new(InMemoryAliasDirectory::new()),
                        Arc::new(MockUpstreamResolver::new()),
                        Arc::clone(&clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
                        None,
                    )
                    .expect("Switch::new"),
                )
            };

        let sw1 = spawn_switch(1, Arc::clone(&resolving_dir) as Arc<dyn LocationLookup>);
        let sw2 = spawn_switch(2, Arc::clone(&resolving_dir) as Arc<dyn LocationLookup>);

        let (settled_tx, settled_rx) = mpsc::channel();
        let sw1_weak = Arc::downgrade(&sw1);
        resolving_dir.set_on_resolved(Box::new(move |id| {
            if let Some(sw) = sw1_weak.upgrade() {
                sw.on_location_settled(id);
            }
            let _ = settled_tx.send(id);
        }));

        let (port_a, warden_a) = InMemoryNicPort::pair(64);
        let ip_a = sw1
            .register_sandbox(SandboxRegistration {
                job_id: job_a,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_a),
                imported_state: None,
            })
            .expect("register job_a");

        let (port_b, warden_b) = InMemoryNicPort::pair(64);
        let ip_b = sw2
            .register_sandbox(SandboxRegistration {
                job_id: job_b,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_b),
                imported_state: None,
            })
            .expect("register job_b");

        let sent_payload = build_ipv6_udp_packet(ip_a, ip_b, 40_001, 50_001, b"first-frame-held");
        warden_a
            .tx_send(NicFrame::new_ip(sent_payload.clone()))
            .expect("send first packet");

        assert_eq!(sw1.poll_once(), 1);
        assert_eq!(sw1.held_location_frame_count(), 1);
        assert_eq!(
            sw1.stats(),
            SwitchStats {
                location_held_frames: 1,
                ..SwitchStats::default()
            }
        );
        let mut rx_buf = Vec::new();
        assert_eq!(warden_b.rx_recv_batch(&mut rx_buf, 8), 0);

        // Open gate; wait until the hook has called sw1.on_location_settled(job_b).
        fake.wait_for_entered(job_b, 1, Duration::from_secs(5));
        fake.release_once(
            job_b,
            Ok(Some(LocationEntry {
                job_id: job_b,
                worker_id: sw2.worker_id(),
                worker_addr: sw2.local_tunnel_addr(),
                region_id: sw2.region_id(),
                epoch: PlacementEpoch(1),
                tenant_id: 1,
                environment_id: 0,
                network_id: NETWORK,
                mesh_ids: MeshSet::EMPTY,
            })),
        );
        assert_eq!(settled_rx.recv_timeout(Duration::from_secs(5)), Ok(job_b));

        // One poll_once on sw1 releases and tunnels the held frame.
        assert_eq!(sw1.poll_once(), 1);
        assert_eq!(sw1.held_location_frame_count(), 0);
        assert_eq!(
            sw1.stats(),
            SwitchStats {
                location_held_frames: 1,
                location_hold_released: 1,
                tunnel_tx_datagrams: 1,
                ..SwitchStats::default()
            }
        );

        wait_until("peer delivers held frame", Duration::from_secs(5), || {
            sw2.poll_once();
            warden_b.rx_recv_batch(&mut rx_buf, 8) > 0
        });
        assert_eq!(rx_buf.len(), 1);
        assert_eq!(rx_buf[0].payload, sent_payload);
        // No duplicate delivery.
        assert_eq!(sw1.poll_once(), 0);
        sw2.poll_once();
        assert_eq!(warden_b.rx_recv_batch(&mut rx_buf, 8), 0);
        assert_eq!(
            sw2.stats(),
            SwitchStats {
                tunnel_rx_datagrams: 1,
                gro_frames_delivered: 1,
                ..SwitchStats::default()
            }
        );
    }

    // Part B: location_hold_ms = 0 disables holding — old drop-and-retransmit behaviour preserved.
    {
        let clock = Arc::new(ManualClock::new(1_000));
        let fake = FakeLocationFetch::new();
        let job_a = JobId::new(1, 1003);
        let job_b = JobId::new(1, 1004);
        fake.block(job_b);

        let resolving_dir = Arc::new(ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        ));
        let _guard = fake.release_on_drop();

        let spawn_switch = |worker_id: WorkerId, locations: Arc<dyn LocationLookup>| -> Switch {
            let mut cfg = SwitchConfig::new(worker_id, 1, INTER_KEY, POLICY_KEY);
            cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
            cfg.location_hold_ms = 0;
            let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
            Switch::new(
                cfg,
                Arc::new(UdpTunnelTransport::bind(addr).expect("bind tunnel socket")),
                locations,
                Arc::new(InMemoryAliasDirectory::new()),
                Arc::new(MockUpstreamResolver::new()),
                Arc::clone(&clock) as Arc<dyn rvisor_worker_switch::MonotonicClock>,
                None,
            )
            .expect("Switch::new")
        };

        let sw1 = spawn_switch(1, Arc::clone(&resolving_dir) as Arc<dyn LocationLookup>);
        let sw2 = spawn_switch(2, Arc::clone(&resolving_dir) as Arc<dyn LocationLookup>);

        let (port_a, warden_a) = InMemoryNicPort::pair(64);
        let ip_a = sw1
            .register_sandbox(SandboxRegistration {
                job_id: job_a,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_a),
                imported_state: None,
            })
            .expect("register job_a");

        let (port_b, warden_b) = InMemoryNicPort::pair(64);
        let ip_b = sw2
            .register_sandbox(SandboxRegistration {
                job_id: job_b,
                tenant_id: 1,
                network_id: NETWORK,
                epoch: PlacementEpoch(1),
                lease_deadline_ms: u64::MAX,
                egress_blocks: Vec::new(),
                dedicated_ingress_ips: Vec::new(),
                egress_policy: EgressPolicy::deny_all(),
                rate_limits: RateLimits::UNLIMITED,
                nic: Arc::new(port_b),
                imported_state: None,
            })
            .expect("register job_b");

        let pkt1 = NicFrame::new_ip(build_ipv6_udp_packet(
            ip_a,
            ip_b,
            40_001,
            50_001,
            b"first-attempt",
        ));
        warden_a.tx_send(pkt1).expect("send first packet");

        wait_until("sw1 drops first packet", Duration::from_secs(5), || {
            sw1.poll_once();
            sw1.stats().location_miss_drops == 1
        });
        assert_eq!(sw1.held_location_frame_count(), 0);
        assert_eq!(
            sw1.stats(),
            SwitchStats {
                location_miss_drops: 1,
                ..SwitchStats::default()
            }
        );

        fake.wait_for_entered(job_b, 1, Duration::from_secs(5));
        fake.release_once(
            job_b,
            Ok(Some(LocationEntry {
                job_id: job_b,
                worker_id: sw2.worker_id(),
                worker_addr: sw2.local_tunnel_addr(),
                region_id: sw2.region_id(),
                epoch: PlacementEpoch(1),
                tenant_id: 1,
                environment_id: 0,
                network_id: NETWORK,
                mesh_ids: MeshSet::EMPTY,
            })),
        );
        wait_until(
            "resolving directory stores job_b",
            Duration::from_secs(5),
            || resolving_dir.stats().fetches_ok == 1 && resolving_dir.stats().pending == 0,
        );

        let pkt2 = NicFrame::new_ip(build_ipv6_udp_packet(
            ip_a,
            ip_b,
            40_001,
            50_001,
            b"retransmit-ok",
        ));
        warden_a.tx_send(pkt2).expect("send retransmitted packet");

        let mut rx_buf = Vec::new();
        wait_until(
            "retransmitted packet delivered to job_b",
            Duration::from_secs(5),
            || {
                sw1.poll_once();
                sw2.poll_once();
                warden_b.rx_recv_batch(&mut rx_buf, 8) > 0
            },
        );
        assert_eq!(rx_buf.len(), 1);
        assert!(rx_buf[0].payload.ends_with(b"retransmit-ok"));
        assert_eq!(
            sw1.stats(),
            SwitchStats {
                location_miss_drops: 1,
                tunnel_tx_datagrams: 1,
                ..SwitchStats::default()
            }
        );
    }
}

// ============================================================================
// Test 11: Full 65 536-entry table + 65 536 more stores under concurrent lookup
// ============================================================================

#[test]
fn full_table_evictions_preserve_bound_under_concurrent_lookup() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let cap = DEFAULT_MAX_ENTRIES;
    assert_eq!(cap, 65_536);

    let dir = Arc::new(ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig {
            max_entries: cap,
            ..LocationResolverConfig::default()
        },
        clock,
    ));
    let _guard = fake.release_on_drop();

    // Fill the table to 65 536 entries, placing the watched positive entry at the back.
    for i in 1..(cap as u64) {
        let id = JobId::new(10, i);
        assert!(dir.insert(entry(id, 10, 7000, 1)));
    }
    let held_id = JobId::new(10, cap as u64);
    let held_entry = entry(held_id, 20, 7020, 1);
    assert!(dir.insert(held_entry));
    assert_eq!(dir.stats().entries, cap);
    assert_eq!(dir.stats().evictions, 0);

    let start_barrier = Arc::new(Barrier::new(2));
    let done = Arc::new(AtomicBool::new(false));
    let reader_dir = Arc::clone(&dir);
    let reader_barrier = Arc::clone(&start_barrier);
    let reader_done = Arc::clone(&done);
    let reader = thread::spawn(move || {
        reader_barrier.wait();
        let mut lookups = 0u64;
        loop {
            assert_eq!(reader_dir.lookup(held_id), Some(held_entry));
            lookups += 1;
            if lookups.is_multiple_of(64) {
                assert!(reader_dir.stats().entries <= cap);
            }
            if reader_done.load(Ordering::Acquire) {
                break;
            }
        }
        assert!(reader_dir.stats().entries <= cap);
        lookups
    });

    start_barrier.wait();
    // Store 65 536 more distinct ids, refreshing held_id once halfway through so it stays held
    // for the entire run while every new store evicts the least recently fetched positive.
    let half = (cap / 2) as u64;
    for offset in 1..=(cap as u64) {
        if offset == half + 1 {
            assert!(dir.insert(held_entry));
        }
        let id = JobId::new(10, (cap as u64) + offset);
        assert!(dir.insert(entry(id, 10, 7000, 1)));
    }
    done.store(true, Ordering::Release);

    let lookups = reader.join().unwrap();
    assert!(lookups > 0);
    assert_eq!(dir.lookup(held_id), Some(held_entry));
    let st = dir.stats();
    assert_eq!(st.entries, cap);
    assert_eq!(st.evictions, cap as u64);
}

// ============================================================================
// Test 12: on_worker_departed invalidates all in-flight fetches (not queued)
// ============================================================================

#[test]
fn on_worker_departed_invalidates_all_in_flight_fetches_but_not_queued() {
    // Subtest A: in-flight fetch for an id with no entry raced against on_worker_departed.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let job_missing = JobId::new(1, 1201);
        fake.block(job_missing);

        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig::default(),
            clock,
        );
        let _guard = fake.release_on_drop();

        let (tx, rx) = mpsc::channel();
        dir.set_on_resolved(Box::new(move |id| {
            let _ = tx.send(id);
        }));

        assert_eq!(dir.lookup(job_missing), None);
        fake.wait_for_entered(job_missing, 1, Duration::from_secs(5));

        assert_eq!(dir.on_worker_departed(10), 0);

        let pre_departure = entry(job_missing, 10, 7010, 1);
        fake.release_once(job_missing, Ok(Some(pre_departure)));
        wait_until("invalidated fetch settled", Duration::from_secs(5), || {
            dir.stats().fetches_ok == 1 && dir.stats().pending == 0
        });
        assert_eq!(dir.stats().entries, 0);
        // Fetch for a missing id discarded by on_worker_departed still fires the settle hook
        // so held frames can re-enqueue a post-departure fetch without waiting for their deadline.
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_missing));

        // Next lookup fetches again and stores the post-departure placement.
        assert_eq!(dir.lookup(job_missing), None);
        fake.wait_for_entered(job_missing, 2, Duration::from_secs(5));
        let post_departure = entry(job_missing, 20, 7020, 2);
        fake.release_once(job_missing, Ok(Some(post_departure)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_missing));
        wait_until(
            "post-departure fetch stored",
            Duration::from_secs(5),
            || dir.stats().fetches_ok == 2 && dir.stats().pending == 0,
        );
        assert_eq!(dir.lookup(job_missing), Some(post_departure));
    }

    // Subtest B: in-flight fetch refreshing a held entry on another worker raced against
    // on_worker_departed.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let job_other = JobId::new(1, 1202);
        let old_w20 = entry(job_other, 20, 7020, 1);
        let refreshed_w20 = entry(job_other, 20, 7021, 2);
        fake.block(job_other);

        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                refresh_after: Duration::from_secs(10),
                max_stale: Duration::from_secs(60),
                ..LocationResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let _guard = fake.release_on_drop();

        let (tx, rx) = mpsc::channel();
        dir.set_on_resolved(Box::new(move |id| {
            let _ = tx.send(id);
        }));

        assert!(dir.insert(old_w20));
        clock.set_ms(11_000);
        assert_eq!(dir.lookup(job_other), Some(old_w20));
        fake.wait_for_entered(job_other, 1, Duration::from_secs(5));

        // Worker 10 departs while job_other (on worker 20) has a refresh in flight.
        assert_eq!(dir.on_worker_departed(10), 0);

        fake.release_once(job_other, Ok(Some(refreshed_w20)));
        wait_until(
            "invalidated refresh settled",
            Duration::from_secs(5),
            || dir.stats().fetches_ok == 1 && dir.stats().pending == 0,
        );
        assert!(rx.try_recv().is_err());

        // Held entry was not updated; next lookup still serves old_w20 and fetches again.
        assert_eq!(dir.lookup(job_other), Some(old_w20));
        fake.wait_for_entered(job_other, 2, Duration::from_secs(5));
        fake.release_once(job_other, Ok(Some(refreshed_w20)));
        wait_until("second refresh applied", Duration::from_secs(5), || {
            dir.stats().fetches_ok == 2 && dir.stats().pending == 0
        });
        assert_eq!(dir.lookup(job_other), Some(refreshed_w20));
        assert!(rx.try_recv().is_err());
    }

    // Subtest C: queued id that has not started fetching is left alone by on_worker_departed.
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let job_inflight = JobId::new(1, 1203);
        let job_queued = JobId::new(1, 1204);
        let e_inflight = entry(job_inflight, 10, 7010, 1);
        let e_queued = entry(job_queued, 20, 7020, 1);
        fake.block(job_inflight);
        fake.open(job_queued, Ok(Some(e_queued)));

        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                workers: 1,
                ..LocationResolverConfig::default()
            },
            clock,
        );
        let _guard = fake.release_on_drop();

        let (tx, rx) = mpsc::channel();
        dir.set_on_resolved(Box::new(move |id| {
            let _ = tx.send(id);
        }));

        // Occupy the sole worker with job_inflight, then queue job_queued behind it.
        assert_eq!(dir.lookup(job_inflight), None);
        fake.wait_for_entered(job_inflight, 1, Duration::from_secs(5));
        assert_eq!(dir.lookup(job_queued), None);
        assert_eq!(fake.call_count(job_queued), 0);
        assert_eq!(dir.stats().pending, 2);

        assert_eq!(dir.on_worker_departed(10), 0);

        fake.release_once(job_inflight, Ok(Some(e_inflight)));
        wait_until("both fetches completed", Duration::from_secs(5), || {
            dir.stats().fetches_ok == 2 && dir.stats().pending == 0
        });

        // job_inflight was discarded (missing at start -> settle hook fires), while job_queued
        // fetched after departure and was stored (settle hook fires too).
        assert_eq!(dir.stats().entries, 1);
        assert_eq!(dir.lookup(job_queued), Some(e_queued));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_inflight));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_queued));
        assert!(rx.try_recv().is_err());
    }
}

// ============================================================================
// Test 13: insert racing an in-flight fetch (lower, equal, higher epoch, None)
// ============================================================================

#[test]
fn insert_racing_in_flight_fetch_respects_epoch_and_store_order() {
    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingLocationDirectory::with_clock(
        Arc::clone(&fake) as Arc<dyn LocationFetch>,
        LocationResolverConfig::default(),
        clock,
    );
    let _guard = fake.release_on_drop();

    let (tx, rx) = mpsc::channel();
    dir.set_on_resolved(Box::new(move |id| {
        let _ = tx.send(id);
    }));

    // 1. Fetch returns a lower epoch than the concurrent insert -> discarded, counted as stale.
    // Because the id had no entry when the fetch started, the settle hook fires so held frames
    // wake immediately and see the inserted entry.
    let job_lower = JobId::new(1, 1301);
    fake.block(job_lower);
    assert_eq!(dir.lookup(job_lower), None);
    fake.wait_for_entered(job_lower, 1, Duration::from_secs(5));
    let inserted_lower = entry(job_lower, 10, 7050, 5);
    assert!(dir.insert(inserted_lower));
    fake.release_once(job_lower, Ok(Some(entry(job_lower, 9, 7040, 4))));
    wait_until("lower-epoch fetch settled", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 1 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job_lower), Some(inserted_lower));
    assert_eq!(dir.stats().stale_epochs_discarded, 1);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_lower));

    // 2. Fetch returns an equal epoch to the concurrent insert -> later-stored insert wins.
    let job_equal = JobId::new(1, 1302);
    fake.block(job_equal);
    assert_eq!(dir.lookup(job_equal), None);
    fake.wait_for_entered(job_equal, 1, Duration::from_secs(5));
    let inserted_equal = entry(job_equal, 10, 7050, 5);
    assert!(dir.insert(inserted_equal));
    fake.release_once(job_equal, Ok(Some(entry(job_equal, 11, 7051, 5))));
    wait_until("equal-epoch fetch settled", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 2 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job_equal), Some(inserted_equal));
    assert_eq!(dir.stats().stale_epochs_discarded, 1);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_equal));

    // 3. Fetch returns a strictly higher epoch than the concurrent insert -> fetched replaces it.
    let job_higher = JobId::new(1, 1303);
    fake.block(job_higher);
    assert_eq!(dir.lookup(job_higher), None);
    fake.wait_for_entered(job_higher, 1, Duration::from_secs(5));
    let inserted_higher = entry(job_higher, 10, 7050, 5);
    assert!(dir.insert(inserted_higher));
    let fetched_higher = entry(job_higher, 12, 7060, 6);
    fake.release_once(job_higher, Ok(Some(fetched_higher)));
    wait_until("higher-epoch fetch settled", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 3 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job_higher), Some(fetched_higher));
    assert_eq!(dir.stats().stale_epochs_discarded, 1);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_higher));

    // 4. Fetch returns Ok(None) after a concurrent insert -> inserted entry is kept.
    let job_none = JobId::new(1, 1304);
    fake.block(job_none);
    assert_eq!(dir.lookup(job_none), None);
    fake.wait_for_entered(job_none, 1, Duration::from_secs(5));
    let inserted_none = entry(job_none, 10, 7050, 5);
    assert!(dir.insert(inserted_none));
    fake.release_once(job_none, Ok(None));
    wait_until("not-found fetch settled", Duration::from_secs(5), || {
        dir.stats().fetches_not_found == 1 && dir.stats().pending == 0
    });
    assert_eq!(dir.lookup(job_none), Some(inserted_none));
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(job_none));
    assert!(rx.try_recv().is_err());
}

// ============================================================================
// Per-requester bound on outstanding fetches
// ============================================================================

fn gated_directory(
    fake: &Arc<FakeLocationFetch>,
    clock: &Arc<ManualClock>,
    cfg: LocationResolverConfig,
) -> ResolvingLocationDirectory {
    ResolvingLocationDirectory::with_clock(
        Arc::clone(fake) as Arc<dyn LocationFetch>,
        cfg,
        Arc::clone(clock) as Arc<dyn MonotonicClock>,
    )
}

#[test]
fn one_requester_cannot_fill_the_queue() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = gated_directory(&fake, &clock, LocationResolverConfig::default());
    let _guard = fake.release_on_drop();

    let scanner = JobId::new(1, 9_001);
    let other = JobId::new(1, 9_002);
    let bound = DEFAULT_MAX_PENDING_PER_REQUESTER;
    assert_eq!(bound, 32);

    for i in 0..100u64 {
        let answer = dir.lookup_or_pending_for(JobId::new(1, 20_000 + i), scanner);
        let expected = if (i as usize) < bound {
            LocationAnswer::Pending
        } else {
            LocationAnswer::Absent
        };
        assert_eq!(answer, expected, "scan lookup {i}");
    }
    let st = dir.stats();
    assert_eq!(st.misses_enqueued, 32);
    assert_eq!(st.misses_dropped_requester, 68);
    assert_eq!(st.misses_dropped_full, 0);
    assert_eq!(st.pending, 32);
    assert_eq!(st.requesters_charged, 1);

    let wanted = JobId::new(1, 30_000);
    assert_eq!(
        dir.lookup_or_pending_for(wanted, other),
        LocationAnswer::Pending
    );
    let st = dir.stats();
    assert_eq!(st.misses_enqueued, 33);
    assert_eq!(st.pending, 33);
    assert_eq!(st.requesters_charged, 2);

    // A lookup with no requester is not charged to anyone and is not refused.
    assert_eq!(
        dir.lookup_or_pending(JobId::new(1, 30_001)),
        LocationAnswer::Pending
    );
    assert_eq!(dir.stats().requesters_charged, 2);

    fake.release_all();
    wait_until("queue drains", Duration::from_secs(5), || {
        dir.stats().pending == 0
    });
    let st = dir.stats();
    assert_eq!(st.requesters_charged, 0);
    assert_eq!(st.fetches_not_found, 34);
    let log = fake.call_log();
    assert_eq!(log.len(), 34);
    let scanned = log
        .iter()
        .filter(|(id, _)| (20_000..20_100).contains(&id.sequence))
        .count();
    assert_eq!(scanned, 32);
    assert_eq!(fake.call_count(wanted), 1);
}

#[test]
fn requester_charge_is_released_on_every_exit() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = Arc::new(gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            workers: 1,
            max_pending_per_requester: 2,
            ..LocationResolverConfig::default()
        },
    ));
    let _guard = fake.release_on_drop();

    let requester = JobId::new(1, 9_100);
    let id = |n: u64| JobId::new(1, 40_000 + n);
    let mut probe = 0u64;
    let mut dropped = 0u64;
    let mut assert_at_bound = |what: &str| {
        probe += 1;
        dropped += 1;
        assert_eq!(
            dir.lookup_or_pending_for(JobId::new(1, 50_000 + probe), requester),
            LocationAnswer::Absent,
            "{what}"
        );
        assert_eq!(dir.stats().misses_dropped_requester, dropped, "{what}");
        assert_eq!(dir.stats().pending, 2, "{what}");
    };
    let enqueue = |n: u64| {
        assert_eq!(
            dir.lookup_or_pending_for(id(n), requester),
            LocationAnswer::Pending,
            "enqueue {n}"
        );
    };

    // One fetch in flight, one queued: the bound.
    enqueue(1);
    enqueue(2);
    fake.wait_for_entered(id(1), 1, Duration::from_secs(5));
    assert_at_bound("two outstanding");

    // Present.
    fake.release_once(id(1), Ok(Some(entry(id(1), 10, 7_101, 1))));
    wait_until("present settles", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 1
    });
    enqueue(3);
    fake.wait_for_entered(id(2), 1, Duration::from_secs(5));
    assert_at_bound("after present");

    // Absent.
    fake.release_once(id(2), Ok(None));
    wait_until("absent settles", Duration::from_secs(5), || {
        dir.stats().fetches_not_found == 1
    });
    enqueue(4);
    fake.wait_for_entered(id(3), 1, Duration::from_secs(5));
    assert_at_bound("after absent");

    // Error.
    fake.release_once(id(3), Err(LocationFetchError::new("down")));
    wait_until("error settles", Duration::from_secs(5), || {
        dir.stats().fetches_failed == 1
    });
    enqueue(5);
    fake.wait_for_entered(id(4), 1, Duration::from_secs(5));
    assert_at_bound("after error");

    // Discarded by `invalidate`: the charge stays until the fetch returns.
    dir.invalidate(id(4));
    assert_at_bound("invalidated, still in flight");
    fake.release_once(id(4), Ok(Some(entry(id(4), 10, 7_104, 1))));
    wait_until("invalidated fetch returns", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 2
    });
    assert_eq!(dir.lookup(id(4)), None);
    assert_eq!(fake.call_count(id(4)), 1);
    fake.wait_for_entered(id(5), 1, Duration::from_secs(5));
    // The plain lookup above enqueued id(4) again, charged to nobody.
    assert_eq!(dir.stats().pending, 2);
    assert_eq!(dir.stats().requesters_charged, 1);
    enqueue(6);

    // Discarded by `on_worker_departed`.
    dir.on_worker_departed(10);
    fake.release_once(id(5), Ok(Some(entry(id(5), 10, 7_105, 1))));
    wait_until("departed fetch returns", Duration::from_secs(5), || {
        dir.stats().fetches_ok == 3
    });
    // Outstanding now: id(4) again (nobody's) in flight, id(6) queued.
    fake.wait_for_entered(id(4), 2, Duration::from_secs(5));
    enqueue(7);
    assert_eq!(dir.stats().pending, 3);
    probe += 1;
    assert_eq!(
        dir.lookup_or_pending_for(JobId::new(1, 50_000 + probe), requester),
        LocationAnswer::Absent
    );

    // `stop()` drops the queued ones at once; the fetch in flight is nobody's.
    let stopper = {
        let dir = Arc::clone(&dir);
        thread::spawn(move || dir.stop())
    };
    wait_until("queued fetches dropped", Duration::from_secs(5), || {
        dir.stats().pending == 1
    });
    assert_eq!(dir.stats().requesters_charged, 0);
    fake.release_all();
    stopper.join().unwrap();
    assert_eq!(dir.stats().pending, 0);
    assert_eq!(dir.stats().requesters_charged, 0);
}

#[test]
fn requester_charge_of_a_fetch_in_flight_at_stop_is_released() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = Arc::new(gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            workers: 1,
            ..LocationResolverConfig::default()
        },
    ));
    let _guard = fake.release_on_drop();

    let requester = JobId::new(1, 9_150);
    let first = JobId::new(1, 41_000);
    for n in 0..3u64 {
        assert_eq!(
            dir.lookup_or_pending_for(JobId::new(1, 41_000 + n), requester),
            LocationAnswer::Pending
        );
    }
    fake.wait_for_entered(first, 1, Duration::from_secs(5));
    let stopper = {
        let dir = Arc::clone(&dir);
        thread::spawn(move || dir.stop())
    };
    wait_until("queued fetches dropped", Duration::from_secs(5), || {
        dir.stats().pending == 1
    });
    assert_eq!(dir.stats().requesters_charged, 1);
    fake.release_all();
    stopper.join().unwrap();
    assert_eq!(dir.stats().pending, 0);
    assert_eq!(dir.stats().requesters_charged, 0);
}

#[test]
fn an_outstanding_fetch_is_shared_without_a_charge() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            workers: 1,
            max_pending_per_requester: 2,
            ..LocationResolverConfig::default()
        },
    );
    let _guard = fake.release_on_drop();

    let a = JobId::new(1, 9_200);
    let b = JobId::new(1, 9_201);
    let id = |n: u64| JobId::new(1, 42_000 + n);

    // A enqueues Y; B asks for Y and is not charged: B can still enqueue its full bound.
    assert_eq!(dir.lookup_or_pending_for(id(1), a), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(1), b), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(2), b), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(3), b), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(4), b), LocationAnswer::Absent);
    assert_eq!(dir.stats().misses_dropped_requester, 1);

    // A reaches its bound, then asks for an ID that B enqueued: shared, not refused.
    assert_eq!(dir.lookup_or_pending_for(id(5), a), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(6), a), LocationAnswer::Absent);
    assert_eq!(dir.stats().misses_dropped_requester, 2);
    assert_eq!(dir.lookup_or_pending_for(id(2), a), LocationAnswer::Pending);
    assert_eq!(dir.lookup_or_pending_for(id(5), a), LocationAnswer::Pending);
    let st = dir.stats();
    assert_eq!(st.misses_dropped_requester, 2);
    assert_eq!(st.misses_enqueued, 4);
    assert_eq!(st.pending, 4);
    assert_eq!(st.requesters_charged, 2);
}

#[test]
fn a_refresh_is_charged_and_skipped_at_the_requester_bound_while_the_entry_is_served() {
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            workers: 1,
            max_pending_per_requester: 1,
            ..LocationResolverConfig::default()
        },
    );
    let _guard = fake.release_on_drop();

    let requester = JobId::new(1, 9_300);
    let other = JobId::new(1, 9_301);
    let first = entry(JobId::new(1, 43_000), 10, 7_300, 1);
    let second = entry(JobId::new(1, 43_001), 10, 7_301, 1);
    assert!(dir.insert(first));
    assert!(dir.insert(second));
    clock.set_ms(1_000 + 11_000);

    // The first refresh takes the requester's one slot.
    assert_eq!(
        dir.lookup_or_pending_for(first.job_id, requester),
        LocationAnswer::Found(first)
    );
    let st = dir.stats();
    assert_eq!((st.stale_hits, st.misses_enqueued, st.pending), (1, 1, 1));
    assert_eq!(st.requesters_charged, 1);

    // At the bound: the entry is still served at once, its refresh is left for later.
    assert_eq!(
        dir.lookup_or_pending_for(second.job_id, requester),
        LocationAnswer::Found(second)
    );
    let st = dir.stats();
    assert_eq!((st.stale_hits, st.misses_enqueued, st.pending), (2, 1, 1));
    assert_eq!(st.refreshes_skipped_requester, 1);
    assert_eq!(st.misses_dropped_requester, 0);

    // A miss at the bound is refused as before.
    assert_eq!(
        dir.lookup_or_pending_for(JobId::new(1, 43_002), requester),
        LocationAnswer::Absent
    );
    assert_eq!(dir.stats().misses_dropped_requester, 1);

    // Its own outstanding refresh is shared, not counted again.
    assert_eq!(
        dir.lookup_or_pending_for(first.job_id, requester),
        LocationAnswer::Found(first)
    );
    assert_eq!(dir.stats().refreshes_skipped_requester, 1);

    // Another requester's lookup of the skipped entry enqueues its refresh on its own budget,
    // and the first requester then shares it.
    assert_eq!(
        dir.lookup_or_pending_for(second.job_id, other),
        LocationAnswer::Found(second)
    );
    let st = dir.stats();
    assert_eq!(
        (st.misses_enqueued, st.pending, st.requesters_charged),
        (2, 2, 2)
    );
    assert_eq!(
        dir.lookup_or_pending_for(second.job_id, requester),
        LocationAnswer::Found(second)
    );
    assert_eq!(dir.stats().refreshes_skipped_requester, 1);

    // A lookup with no requester is not bounded.
    let third = entry(JobId::new(1, 43_003), 10, 7_303, 1);
    assert!(dir.insert(third));
    clock.set_ms(1_000 + 22_000);
    assert_eq!(
        dir.lookup_or_pending(third.job_id),
        LocationAnswer::Found(third)
    );
    assert_eq!(dir.stats().pending, 3);
}

#[test]
fn refreshes_from_one_requester_cannot_fill_the_queue() {
    // One sandbox that talks to many known peers while the directory is slow: every entry it
    // uses is due a refresh and no fetch returns.
    let fake = FakeLocationFetch::new_all_blocked();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = gated_directory(&fake, &clock, LocationResolverConfig::default());
    let _guard = fake.release_on_drop();

    let busy = JobId::new(1, 9_350);
    let other = JobId::new(1, 9_351);
    let known: Vec<LocationEntry> = (0..1_024u64)
        .map(|n| entry(JobId::new(1, 90_000 + n), 10, 7_400, 1))
        .collect();
    for e in &known {
        assert!(dir.insert(*e));
    }
    clock.set_ms(1_000 + 11_000);

    for e in &known {
        assert_eq!(
            dir.lookup_or_pending_for(e.job_id, busy),
            LocationAnswer::Found(*e)
        );
    }
    let st = dir.stats();
    assert_eq!(st.stale_hits, 1_024);
    assert_eq!(st.pending, DEFAULT_MAX_PENDING_PER_REQUESTER);
    assert_eq!(st.requesters_charged, 1);
    assert_eq!(
        st.refreshes_skipped_requester as usize,
        1_024 - DEFAULT_MAX_PENDING_PER_REQUESTER
    );

    // Another sandbox's first lookup of a new peer still gets a fetch.
    assert_eq!(
        dir.lookup_or_pending_for(JobId::new(1, 95_000), other),
        LocationAnswer::Pending
    );
    let st = dir.stats();
    assert_eq!(st.misses_dropped_full, 0);
    assert_eq!(st.pending, DEFAULT_MAX_PENDING_PER_REQUESTER + 1);
    assert_eq!(st.requesters_charged, 2);
}

#[test]
fn requester_bound_of_zero_is_one_and_above_max_pending_is_max_pending() {
    let clock = Arc::new(ManualClock::new(1_000));
    let requester = JobId::new(1, 9_400);

    let fake = FakeLocationFetch::new_all_blocked();
    let dir = gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            max_pending_per_requester: 0,
            ..LocationResolverConfig::default()
        },
    );
    let _guard = fake.release_on_drop();
    assert_eq!(
        dir.lookup_or_pending_for(JobId::new(1, 44_000), requester),
        LocationAnswer::Pending
    );
    assert_eq!(
        dir.lookup_or_pending_for(JobId::new(1, 44_001), requester),
        LocationAnswer::Absent
    );
    assert_eq!(dir.stats().misses_dropped_requester, 1);

    let fake2 = FakeLocationFetch::new_all_blocked();
    let dir2 = gated_directory(
        &fake2,
        &clock,
        LocationResolverConfig {
            max_pending: 4,
            max_pending_per_requester: 100,
            ..LocationResolverConfig::default()
        },
    );
    let _guard2 = fake2.release_on_drop();
    for n in 0..4u64 {
        assert_eq!(
            dir2.lookup_or_pending_for(JobId::new(1, 44_100 + n), requester),
            LocationAnswer::Pending
        );
    }
    assert_eq!(
        dir2.lookup_or_pending_for(JobId::new(1, 44_104), requester),
        LocationAnswer::Absent
    );
    let st = dir2.stats();
    assert_eq!(st.misses_dropped_requester, 1);
    assert_eq!(st.misses_dropped_full, 0);
}

#[test]
fn requester_charges_return_to_zero_under_concurrent_lookups_and_invalidation() {
    const REQUESTERS: u64 = 4;
    const BOUND: usize = 4;
    const IDS: u64 = 48;
    const ROUNDS: u64 = 3_000;

    let fake = FakeLocationFetch::new();
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = Arc::new(gated_directory(
        &fake,
        &clock,
        LocationResolverConfig {
            max_pending_per_requester: BOUND,
            negative_ttl: Duration::ZERO,
            ..LocationResolverConfig::default()
        },
    ));
    let _guard = fake.release_on_drop();

    let done = Arc::new(AtomicBool::new(false));
    let disturber = {
        let dir = Arc::clone(&dir);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut n = 0u64;
            while !done.load(Ordering::Acquire) {
                dir.invalidate(JobId::new(1, 60_000 + n % IDS));
                if n.is_multiple_of(16) {
                    dir.on_worker_departed(10);
                }
                n += 1;
                thread::yield_now();
            }
        })
    };
    let mut handles = Vec::new();
    for r in 0..REQUESTERS {
        let dir = Arc::clone(&dir);
        handles.push(thread::spawn(move || {
            let requester = JobId::new(1, 9_500 + r);
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(r + 1);
            for _ in 0..ROUNDS {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let _ = dir.lookup_or_pending_for(JobId::new(1, 60_000 + x % IDS), requester);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    done.store(true, Ordering::Release);
    disturber.join().unwrap();

    wait_until("queue drains", Duration::from_secs(10), || {
        dir.stats().pending == 0
    });
    let st = dir.stats();
    assert_eq!(st.requesters_charged, 0);
    assert_eq!(
        st.misses_enqueued,
        st.fetches_ok + st.fetches_not_found + st.fetches_failed
    );
    assert_eq!(st.misses_enqueued as usize, fake.fetches_left());

    // Every requester has its whole bound again.
    {
        let mut gate = fake.state.lock().unwrap();
        gate.default_blocked = true;
    }
    for r in 0..REQUESTERS {
        let requester = JobId::new(1, 9_500 + r);
        for n in 0..BOUND as u64 {
            assert_eq!(
                dir.lookup_or_pending_for(JobId::new(1, 70_000 + r * 100 + n), requester),
                LocationAnswer::Pending,
                "requester {r} slot {n}"
            );
        }
        assert_eq!(
            dir.lookup_or_pending_for(JobId::new(1, 70_000 + r * 100 + 99), requester),
            LocationAnswer::Absent
        );
    }
}
