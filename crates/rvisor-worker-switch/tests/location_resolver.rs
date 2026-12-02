#![forbid(unsafe_code)]

//! Integration tests for [`ResolvingLocationDirectory`] and switch-level location-miss accounting.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Barrier, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryNicPort, LocationEntry, LocationFetch,
    LocationFetchError, LocationLookup, LocationResolverConfig, ManualClock, MeshSet,
    MockUpstreamResolver, MonotonicClock, NicFrame, RateLimits, ResolvingLocationDirectory,
    SandboxRegistration, Switch, SwitchConfig, SwitchStats, UdpTunnelTransport,
    build_ipv6_udp_packet,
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

    let start = Instant::now();
    assert_eq!(dir.lookup(job1), None);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "lookup must not wait on blocked fetch; took {elapsed:?}"
    );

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

    // Part B: max_entries eviction order (expired negative & over-max_stale first, then LRF).
    {
        let fake = FakeLocationFetch::new();
        let clock = Arc::new(ManualClock::new(1_000));
        let dir = ResolvingLocationDirectory::with_clock(
            Arc::clone(&fake) as Arc<dyn LocationFetch>,
            LocationResolverConfig {
                refresh_after: Duration::from_millis(4_500),
                max_stale: Duration::from_secs(5),
                negative_ttl: Duration::from_secs(1),
                error_backoff: Duration::from_millis(500),
                max_entries: 3,
                workers: 1,
                ..LocationResolverConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
        );
        let _guard = fake.release_on_drop();

        let fresh_a = JobId::new(2, 1);
        let neg_x = JobId::new(2, 2);
        let fresh_b = JobId::new(2, 3);
        let fresh_c = JobId::new(2, 4);
        let fresh_d = JobId::new(2, 5);
        let fresh_e = JobId::new(2, 6);

        // 1. Expired negative is evicted before an older fresh positive entry.
        assert!(dir.insert(entry(fresh_a, 10, 7001, 1))); // fetched_at = 1_000 (oldest seq)
        clock.set_ms(1_100);
        fake.open(neg_x, Ok(None));
        assert_eq!(dir.lookup(neg_x), None);
        wait_until("neg_x stored", Duration::from_secs(5), || {
            dir.stats().fetches_not_found == 1 && dir.stats().pending == 0
        }); // expires at 2_100
        clock.set_ms(1_200);
        assert!(dir.insert(entry(fresh_b, 10, 7003, 1))); // fetched_at = 1_200
        assert_eq!(dir.stats().entries, 3);

        // Advance past neg_x's negative_ttl; fresh_a and fresh_b are still live.
        clock.set_ms(2_200);
        assert!(dir.insert(entry(fresh_c, 10, 7004, 1)));
        assert_eq!(dir.stats().evictions, 1);
        assert_eq!(dir.stats().entries, 3);
        // fresh_a (oldest) and fresh_b must both survive; neg_x was evicted.
        let misses_before = dir.stats().misses_enqueued;
        assert!(dir.lookup(fresh_a).is_some());
        assert!(dir.lookup(fresh_b).is_some());
        assert!(dir.lookup(fresh_c).is_some());
        assert_eq!(dir.stats().misses_enqueued, misses_before);

        // 2. Over-max_stale positive entry is evicted before fresh entries.
        // Refresh fresh_a at t = 5_500 so its max_stale is 10_500; fresh_b is over-stale at 6_200;
        // fresh_c is over-stale at 7_200.
        clock.set_ms(5_500);
        assert!(dir.insert(entry(fresh_a, 10, 7001, 2)));
        clock.set_ms(6_300);
        assert!(dir.insert(entry(fresh_d, 10, 7005, 1)));
        assert_eq!(dir.stats().evictions, 2);
        assert_eq!(dir.stats().entries, 3);
        let misses_before = dir.stats().misses_enqueued;
        assert!(dir.lookup(fresh_a).is_some());
        assert!(dir.lookup(fresh_c).is_some());
        assert!(dir.lookup(fresh_d).is_some());
        assert_eq!(dir.stats().misses_enqueued, misses_before);

        // 3. When all entries are live (none expired or over-max_stale), least recently fetched
        // is evicted: fetch order is fresh_c (t=2_200), fresh_a (t=5_500), fresh_d (t=6_300).
        clock.set_ms(6_400);
        assert!(dir.insert(entry(fresh_e, 10, 7006, 1)));
        assert_eq!(dir.stats().evictions, 3);
        assert_eq!(dir.stats().entries, 3);
        assert!(dir.lookup(fresh_a).is_some());
        assert!(dir.lookup(fresh_d).is_some());
        assert!(dir.lookup(fresh_e).is_some());

        // fresh_c was evicted, so looking it up now misses and enqueues a fetch.
        fake.block(fresh_c);
        let misses_before = dir.stats().misses_enqueued;
        assert_eq!(dir.lookup(fresh_c), None);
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
// Test 10: Switch level — miss drops & counts once, retransmission tunnels
// ============================================================================

#[test]
fn switch_counts_location_miss_drop_and_tunnels_retransmission_after_resolve() {
    const NETWORK: u64 = 42;
    const INTER_KEY: [u8; 32] = [0x3C; 32];
    const POLICY_KEY: [u8; 32] = [0xA5; 32];
    const INTRA_KEY: [u8; 32] = [0x11; 32];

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

    let spawn_switch = |worker_id: WorkerId, locations: Arc<dyn LocationLookup>| -> Switch {
        let mut cfg = SwitchConfig::new(worker_id, 1, INTER_KEY, POLICY_KEY);
        cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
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

    // First packet to job_b hits a location miss while job_b's fetch is blocked on its gate.
    let pkt1 = NicFrame::new_ip(build_ipv6_udp_packet(
        ip_a,
        ip_b,
        40_001,
        50_001,
        b"first-attempt",
    ));
    warden_a.tx_send(pkt1).expect("send first packet");

    wait_until("sw1 processes first packet", Duration::from_secs(5), || {
        sw1.poll_once();
        sw1.stats().location_miss_drops == 1
    });

    // Only location_miss_drops changed; every other SwitchStats counter stays zero.
    assert_eq!(
        sw1.stats(),
        SwitchStats {
            location_miss_drops: 1,
            ..SwitchStats::default()
        }
    );
    let mut rx_buf = Vec::new();
    assert_eq!(warden_b.rx_recv_batch(&mut rx_buf, 8), 0);

    // Wait for the background resolver to enter fetch(job_b), then release it with sw2's address.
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

    // Retransmitted packet now finds job_b and is tunnelled across to sw2.
    let pkt2 = NicFrame::new_ip(build_ipv6_udp_packet(
        ip_a,
        ip_b,
        40_001,
        50_001,
        b"retransmit-ok",
    ));
    warden_a.tx_send(pkt2).expect("send retransmitted packet");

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
    let frame = rx_buf.pop().expect("delivered frame");
    assert!(
        frame.payload.ends_with(b"retransmit-ok"),
        "expected retransmitted payload, got {:?}",
        frame.payload
    );
    assert_eq!(
        sw1.stats(),
        SwitchStats {
            location_miss_drops: 1,
            tunnel_tx_datagrams: 1,
            ..SwitchStats::default()
        }
    );
    assert_eq!(
        sw2.stats(),
        SwitchStats {
            tunnel_rx_datagrams: 1,
            gro_frames_delivered: 1,
            ..SwitchStats::default()
        }
    );
}
