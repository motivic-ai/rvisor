#![forbid(unsafe_code)]

mod support;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::api_client::ApiClientConfig;
use rvisor_infra_edge::location_directory::{
    ApiLocationDirectory, LocationDirectoryConfig, LocationDirectoryStats,
};
use rvisor_infra_edge::router::{LocationLookup, LookupResult, SandboxLocation};
use rvisor_protocol::{JobId, PlacementEpoch};
use support::{MockApiServer, MockHttpRequest, MockHttpResponse};

const WAIT: Duration = Duration::from_secs(5);

struct Harness {
    dir: ApiLocationDirectory,
    clock_ms: Arc<AtomicU64>,
    requests: mpsc::Receiver<(MockHttpRequest, mpsc::Sender<MockHttpResponse>)>,
    _server: MockApiServer,
}

impl Harness {
    fn new() -> Self {
        Self::configured(LocationDirectoryConfig::default(), WAIT)
    }

    fn configured(config: LocationDirectoryConfig, io_timeout: Duration) -> Self {
        let (server, requests) = MockApiServer::controlled();
        let clock_ms = Arc::new(AtomicU64::new(0));
        let clock = clock_ms.clone();
        let start = Instant::now();
        let dir = ApiLocationDirectory::with_clock(
            ApiClientConfig::new(server.addr())
                .with_bearer_token("test-edge")
                .with_timeouts(WAIT, io_timeout),
            config,
            move || start + Duration::from_millis(clock.load(Ordering::Relaxed)),
        )
        .unwrap();
        Self {
            dir,
            clock_ms,
            requests,
            _server: server,
        }
    }

    fn advance(&self, ms: u64) {
        self.clock_ms.fetch_add(ms, Ordering::Relaxed);
    }

    fn lookup(&self, seq: u64) -> LookupResult<SandboxLocation> {
        self.dir.lookup_location(JobId::new(3, seq))
    }

    fn request(&self, seq: u64) -> mpsc::Sender<MockHttpResponse> {
        let (req, reply) = self.requests.recv_timeout(WAIT).expect("location request");
        assert_eq!(req.method, "GET");
        assert_eq!(
            req.path,
            format!("/v1/internal/locations/{}", JobId::new(3, seq))
        );
        assert_eq!(req.query, None);
        assert_eq!(req.header("authorization"), Some("Bearer test-edge"));
        reply
    }

    fn settled(&self, pred: impl Fn(LocationDirectoryStats) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let stats = self.dir.stats();
            if pred(stats) {
                return;
            }
            assert!(Instant::now() < deadline, "fetch did not settle: {stats:?}");
            thread::yield_now();
        }
    }

    fn place(&self, seq: u64, epoch: u64) {
        let before = self.dir.stats().fetches_ok;
        assert_eq!(self.lookup(seq), LookupResult::Pending);
        self.request(seq).send(placed(epoch)).unwrap();
        self.settled(|s| s.fetches_ok == before + 1);
    }

    fn unplaced(&self, seq: u64) {
        let before = self.dir.stats().fetches_not_found;
        assert_eq!(self.lookup(seq), LookupResult::Pending);
        self.request(seq)
            .send(MockHttpResponse::json(404, "Not Found", ""))
            .unwrap();
        self.settled(|s| s.fetches_not_found == before + 1);
    }
}

fn placed(epoch: u64) -> MockHttpResponse {
    MockHttpResponse::json_chunked(
        200,
        "OK",
        format!(
            r#"{{"job_id":"unused","worker_id":7,"tunnel_addr":"[2001:db8::7]:7000","region_id":1,"epoch":{epoch},"network_id":8}}"#
        ),
    )
}

fn found(seq: u64, epoch: u64) -> LookupResult<SandboxLocation> {
    LookupResult::Found(SandboxLocation {
        job_id: JobId::new(3, seq),
        worker_id: 7,
        worker_addr: "[2001:db8::7]:7000".parse().unwrap(),
        region_id: 1,
        epoch: PlacementEpoch(epoch),
        network_id: 8,
    })
}

#[test]
fn first_lookup_is_pending_then_finds_the_location_by_display_id() {
    let h = Harness::new();
    h.place(17, 42);
    assert_eq!(h.lookup(17), found(17, 42));
    assert_eq!(
        h.dir.stats(),
        LocationDirectoryStats {
            hits: 1,
            misses_queued: 1,
            fetches_ok: 1,
            entries_held: 1,
            ..Default::default()
        }
    );
}

#[test]
fn location_lookup_sends_the_configured_ingress_signer_token() {
    let (server, requests) = MockApiServer::controlled();
    let dir = ApiLocationDirectory::new(
        ApiClientConfig::new(server.addr()).with_ingress_signer_token("test-edge"),
        LocationDirectoryConfig::default(),
    )
    .unwrap();
    assert_eq!(
        dir.lookup_location(JobId::new(3, 17)),
        LookupResult::Pending
    );
    let (req, reply) = requests.recv_timeout(WAIT).unwrap();
    assert_eq!(req.header("authorization"), Some("Bearer test-edge"));
    reply.send(placed(1)).unwrap();
}

#[test]
fn authoritative_404_is_cached_until_the_negative_ttl() {
    let h = Harness::new();
    h.place(1, 42);
    h.advance(10_000);
    assert_eq!(h.lookup(1), found(1, 42));
    h.request(1)
        .send(MockHttpResponse::json(404, "Not Found", ""))
        .unwrap();
    h.settled(|s| s.fetches_not_found == 1);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
    h.advance(999);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
    assert_eq!(h.dir.stats().misses_queued, 1);
    h.advance(1);
    h.place(1, 43);
    assert_eq!(h.lookup(1), found(1, 43));
    assert_eq!(h.dir.stats().negative_answers, 2);
}

#[test]
fn failed_fetches_back_off_and_preserve_usable_locations() {
    for failure in [
        MockHttpResponse::json(500, "Internal Server Error", "{}"),
        MockHttpResponse::drop_connection(),
        MockHttpResponse::json(200, "OK", "{"),
    ] {
        let h = Harness::configured(
            LocationDirectoryConfig {
                max_pending: 1,
                ..Default::default()
            },
            WAIT,
        );
        assert_eq!(h.lookup(1), LookupResult::Pending);
        h.request(1).send(failure.clone()).unwrap();
        h.settled(|s| s.fetches_failed == 1);
        h.advance(499);
        assert_eq!(h.lookup(1), LookupResult::NotFound);
        assert_eq!(h.dir.stats().misses_queued, 1);
        h.advance(1);
        h.place(1, 42);

        h.advance(30_000);
        assert_eq!(h.lookup(1), found(1, 42));
        h.request(1).send(failure).unwrap();
        h.settled(|s| s.fetches_failed == 2);
        h.advance(499);
        assert_eq!(h.lookup(1), found(1, 42));
        // The only fetch slot is still free just before the backoff ends.
        h.place(2, 1);
        h.advance(1);
        assert_eq!(h.lookup(1), found(1, 42));
        h.request(1).send(placed(43)).unwrap();
        h.settled(|s| s.fetches_ok == 3);
        assert_eq!(h.lookup(1), found(1, 43));
    }
}

#[test]
fn background_refresh_serves_old_location_until_the_new_epoch_arrives() {
    let h = Harness::configured(
        LocationDirectoryConfig {
            max_pending: 1,
            ..Default::default()
        },
        WAIT,
    );
    h.place(1, 7);
    h.advance(9999);
    assert_eq!(h.lookup(1), found(1, 7));
    h.place(2, 1);
    h.advance(1);
    assert_eq!(h.lookup(1), found(1, 7));
    let reply = h.request(1);
    h.advance(20_000);
    assert_eq!(h.lookup(1), found(1, 7));
    assert_eq!(h.dir.stats().stale_hits, 1);
    reply.send(placed(9)).unwrap();
    h.settled(|s| s.fetches_ok == 3);
    assert_eq!(h.lookup(1), found(1, 9));
    assert_eq!(h.dir.stats().misses_queued, 2);
}

#[test]
fn lower_epoch_cannot_replace_or_extend_a_newer_location() {
    let h = Harness::new();
    h.place(1, 42);
    h.advance(59_999);
    assert_eq!(h.lookup(1), found(1, 42));
    h.request(1).send(placed(41)).unwrap();
    h.settled(|s| s.fetches_ok == 2);
    assert_eq!(h.lookup(1), found(1, 42));
    assert_eq!(h.dir.stats().lower_epochs_dropped, 1);
    h.advance(1);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
}

#[test]
fn maximum_staleness_stops_serving_an_entry_even_during_refresh() {
    let h = Harness::new();
    h.place(1, 42);
    h.advance(59_999);
    assert_eq!(h.lookup(1), found(1, 42));
    let reply = h.request(1);
    h.advance(1);
    assert_eq!(h.lookup(1), LookupResult::Pending);
    reply.send(MockHttpResponse::drop_connection()).unwrap();
    h.settled(|s| s.fetches_failed == 1);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
}

#[test]
fn concurrent_lookups_of_one_job_queue_one_request() {
    let h = Harness::new();
    let dir = &h.dir;
    let barrier = &Barrier::new(16);
    thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(dir.lookup_location(JobId::new(3, 1)), LookupResult::Pending);
            });
        }
    });
    assert_eq!(dir.stats().misses_queued, 1);
    h.request(1).send(placed(42)).unwrap();
    h.settled(|s| s.fetches_ok == 1);
    assert_eq!(h.lookup(1), found(1, 42));
}

#[test]
fn full_queue_refuses_a_new_miss_while_a_fetch_is_blocked() {
    let h = Harness::configured(
        LocationDirectoryConfig {
            max_pending: 2,
            fetch_threads: 1,
            ..Default::default()
        },
        WAIT,
    );
    assert_eq!(h.lookup(1), LookupResult::Pending);
    let held = h.request(1);
    assert_eq!(h.lookup(2), LookupResult::Pending);
    assert_eq!(h.lookup(3), LookupResult::NotFound);
    assert_eq!(h.lookup(2), LookupResult::Pending);
    assert_eq!(h.dir.stats().misses_refused, 1);
    assert_eq!(h.dir.stats().negative_answers, 1);
    assert_eq!(h.dir.stats().misses_queued, 2);
    held.send(placed(1)).unwrap();
    h.request(2).send(placed(2)).unwrap();
    h.settled(|s| s.fetches_ok == 2);
    h.place(3, 3);
}

#[test]
fn entry_cap_evicts_expired_entries_first_then_the_oldest() {
    let h = Harness::configured(
        LocationDirectoryConfig {
            max_entries: 2,
            ..Default::default()
        },
        WAIT,
    );
    h.place(1, 1);
    h.advance(1);
    assert_eq!(h.lookup(2), LookupResult::Pending);
    h.request(2)
        .send(MockHttpResponse::json(404, "Not Found", ""))
        .unwrap();
    h.settled(|s| s.fetches_not_found == 1);
    h.advance(1000);
    h.place(3, 3);
    assert_eq!(h.dir.stats().entries_held, 2);
    assert_eq!(h.lookup(1), found(1, 1));
    h.advance(1);
    h.place(2, 2);
    assert_eq!(h.dir.stats().entries_held, 2);
    assert_eq!(h.lookup(3), found(3, 3));
    assert_eq!(h.lookup(1), LookupResult::Pending);
}

#[test]
fn invalidate_discards_a_cached_answer_and_an_in_flight_refresh() {
    let h = Harness::new();
    h.place(1, 1);
    h.advance(10_000);
    assert_eq!(h.lookup(1), found(1, 1));
    let old = h.request(1);
    h.dir.invalidate(JobId::new(3, 1));
    assert_eq!(h.dir.stats().entries_held, 0);
    assert_eq!(h.lookup(1), LookupResult::Pending);
    old.send(placed(2)).unwrap();
    let new = h.request(1);
    assert_eq!(h.lookup(1), LookupResult::Pending);
    new.send(placed(3)).unwrap();
    h.settled(|s| s.fetches_ok == 3);
    assert_eq!(h.lookup(1), found(1, 3));
}

#[test]
fn a_full_cache_evicts_a_remembered_404_before_an_older_location() {
    let h = Harness::configured(
        LocationDirectoryConfig {
            max_entries: 2,
            ..Default::default()
        },
        WAIT,
    );
    h.place(1, 1);
    h.advance(1);
    h.unplaced(2);
    h.advance(1);
    h.unplaced(3);
    assert_eq!(h.dir.stats().entries_held, 2);
    assert_eq!(h.lookup(1), found(1, 1));
    assert_eq!(h.lookup(3), LookupResult::NotFound);
    assert_eq!(h.lookup(2), LookupResult::Pending);
}

#[test]
fn a_full_cache_evicts_an_expired_404_before_a_stale_location_in_backoff() {
    let h = Harness::configured(
        LocationDirectoryConfig {
            max_entries: 2,
            ..Default::default()
        },
        WAIT,
    );
    h.place(1, 1);
    h.advance(1);
    h.unplaced(2);
    h.advance(59_999);
    assert_eq!(h.lookup(1), LookupResult::Pending);
    h.request(1)
        .send(MockHttpResponse::json(500, "Internal Server Error", "{}"))
        .unwrap();
    h.settled(|s| s.fetches_failed == 1);
    h.place(3, 3);
    assert_eq!(h.dir.stats().entries_held, 2);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
    assert_eq!(h.lookup(3), found(3, 3));
    assert_eq!(h.dir.stats().misses_queued, 4);
}

#[test]
fn limits_that_could_never_answer_are_refused() {
    let zero = Duration::ZERO;
    let base = LocationDirectoryConfig::default;
    for (what, config) in [
        (
            "max_entries",
            LocationDirectoryConfig {
                max_entries: 0,
                ..base()
            },
        ),
        (
            "max_pending",
            LocationDirectoryConfig {
                max_pending: 0,
                ..base()
            },
        ),
        (
            "fetch_threads",
            LocationDirectoryConfig {
                fetch_threads: 0,
                ..base()
            },
        ),
        (
            "negative_ttl",
            LocationDirectoryConfig {
                negative_ttl: zero,
                ..base()
            },
        ),
        (
            "error_backoff",
            LocationDirectoryConfig {
                error_backoff: zero,
                ..base()
            },
        ),
        (
            "max_stale",
            LocationDirectoryConfig {
                refresh_after: zero,
                positive_ttl: zero,
                max_stale: zero,
                ..base()
            },
        ),
        (
            "refresh_after > positive_ttl",
            LocationDirectoryConfig {
                refresh_after: base().positive_ttl + Duration::from_millis(1),
                ..base()
            },
        ),
        (
            "positive_ttl > max_stale",
            LocationDirectoryConfig {
                positive_ttl: base().max_stale + Duration::from_millis(1),
                ..base()
            },
        ),
    ] {
        let unused = ApiClientConfig::new("127.0.0.1:1".parse().unwrap());
        let refused = ApiLocationDirectory::new(unused, config).err();
        assert_eq!(
            refused.map(|e| e.kind()),
            Some(std::io::ErrorKind::InvalidInput),
            "{what}"
        );
    }
    let config = LocationDirectoryConfig {
        refresh_after: zero,
        positive_ttl: zero,
        ..base()
    };
    let h = Harness::configured(config, WAIT);
    h.place(1, 1);
    assert_eq!(h.lookup(1), found(1, 1));
    assert_eq!(h.dir.stats().stale_hits, 1);
    h.request(1).send(placed(2)).unwrap();
    h.settled(|s| s.fetches_ok == 2);
    assert_eq!(h.lookup(1), found(1, 2));
}

#[test]
fn silent_server_times_out_as_a_failed_fetch() {
    let h = Harness::configured(
        LocationDirectoryConfig::default(),
        Duration::from_millis(200),
    );
    assert_eq!(h.lookup(1), LookupResult::Pending);
    let _silent = h.request(1);
    h.settled(|s| s.fetches_failed == 1);
    assert_eq!(h.lookup(1), LookupResult::NotFound);
}

// The I/O timeout (60 s) and the mock's own give-up (30 s) are both beyond the 20 s this
// test may take from its start, so only the shutdown of the registered socket lets it pass.
#[test]
fn drop_cancels_a_fetch_blocked_on_a_silent_server_and_joins_its_workers() {
    let began = Instant::now();
    let h = Harness::configured(LocationDirectoryConfig::default(), Duration::from_secs(60));
    assert_eq!(h.lookup(2), LookupResult::Pending);
    let silent = h.request(2);
    let workers_clock = Arc::downgrade(&h.clock_ms);
    drop(h.clock_ms);
    thread::scope(|scope| {
        let (done, joined) = mpsc::channel();
        scope.spawn(move || {
            drop(h.dir);
            let _ = done.send(());
        });
        joined
            .recv_timeout(WAIT)
            .expect("drop must join with the request still unanswered");
        assert!(began.elapsed() < Duration::from_secs(20));
        assert!(workers_clock.upgrade().is_none());
        drop(silent);
    });
}
