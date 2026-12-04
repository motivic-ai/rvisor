use super::*;
use crate::location::MeshSet;
use crate::switch::ManualClock;
use rvisor_protocol::PlacementEpoch;
use std::net::SocketAddr;
use std::sync::{Condvar, Mutex};
use std::thread;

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
    assert_eq!(dir.inner.worker_count(), 1);
    assert_eq!(
        dir.inner.config().refresh_after_ms,
        dir.inner.config().max_stale_ms
    );
    dir.stop();
    dir.stop();
    assert_eq!(dir.inner.worker_count(), 0);
    assert_eq!(dir.lookup(JobId::new(1, 1)), None);
    assert_eq!(dir.stats().misses_enqueued, 0);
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
    clock.advance_ms(u64::try_from(DEFAULT_ERROR_BACKOFF.as_millis()).unwrap());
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
