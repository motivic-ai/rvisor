use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use super::super::*;
use super::{RecordingWakeup, wait_until};

struct GatedWakeupState {
    calls: Vec<(String, WakeDemand)>,
    decisions: Vec<Option<Result<(), WakeupError>>>,
    exited: Vec<bool>,
    closed: bool,
}

struct GatedWakeup {
    state: Mutex<GatedWakeupState>,
    cv: Condvar,
}

impl GatedWakeup {
    fn new() -> Self {
        Self {
            state: Mutex::new(GatedWakeupState {
                calls: Vec::new(),
                decisions: Vec::new(),
                exited: Vec::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn wait_entered(&self, expected_count: usize, timeout: Duration) -> Vec<(String, WakeDemand)> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while st.calls.len() < expected_count {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for {expected_count} wake calls (got {:?})",
                st.calls
            );
            let (next, _) = self
                .cv
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap();
            st = next;
        }
        st.calls.clone()
    }

    fn release(&self, call_idx: usize, result: Result<(), WakeupError>) {
        let mut st = self.state.lock().unwrap();
        assert!(call_idx < st.decisions.len(), "call {call_idx} not entered");
        st.decisions[call_idx] = Some(result);
        self.cv.notify_all();
    }

    fn wait_exited(&self, call_idx: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.exited.get(call_idx).copied().unwrap_or(false) {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for wake call {call_idx} to exit"
            );
            let (next, _) = self
                .cv
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap();
            st = next;
        }
    }

    fn calls(&self) -> Vec<(String, WakeDemand)> {
        self.state.lock().unwrap().calls.clone()
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        self.cv.notify_all();
    }
}

struct CloseGatedWakeupGuard(Arc<GatedWakeup>);

impl Drop for CloseGatedWakeupGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl ReplicaWakeup for GatedWakeup {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        let mut st = self.state.lock().unwrap();
        let idx = st.calls.len();
        st.calls.push((service_id.to_owned(), demand));
        st.decisions.push(None);
        st.exited.push(false);
        self.cv.notify_all();

        let result = loop {
            if let Some(res) = st.decisions[idx].take() {
                break res;
            }
            if st.closed {
                break Ok(());
            }
            st = self.cv.wait(st).unwrap();
        };
        st.exited[idx] = true;
        self.cv.notify_all();
        result
    }
}

#[test]
fn scale_from_zero_late_failure_from_old_episode_does_not_fail_new_episode() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    rt.block_on(async {
        let pool = Arc::new(ServicePool::new(
            "svc-late-fail".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(GatedWakeup::new());
        let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        // Episode 1 starts and blocks inside its Initial wake hook (call 0).
        let ep1 = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40100".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wakeup.wait_entered(1, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1
        });

        // End episode 1 while its Initial wake hook is still in flight.
        ep1.abort();
        let _ = ep1.await;
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats() == HoldStats::default()
        });

        // Episode 2 starts with its own Initial wake (call 1) plus a second held waiter.
        let ep2_a = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40101".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wakeup.wait_entered(2, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1
        });

        let ep2_b = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40102".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wakeup.wait_entered(3, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 2
        });

        // Episode 1's Initial wake (call 0) now fails late.
        wakeup.release(0, Err(WakeupError("stale ep1 failure".into())));
        wakeup.wait_exited(0, Duration::from_secs(10));
        // Wait for call 0's spawn_blocking closure to finish applying (or ignoring) its result:
        // strong_count == 1 (local) + 1 (guard) + 1 (coord) + 2 (still-blocked calls 1 & 2) == 5.
        wait_until(Duration::from_secs(10), || Arc::strong_count(&wakeup) == 5);

        // Episode 2's holds must still be waiting and free of errors.
        assert_eq!(coord.hold_stats().global_held_conns, 2);
        {
            let st = coord.inner.state.lock().unwrap();
            let entry = st.services.get("svc-late-fail").expect("ep2 entry present");
            assert_eq!(entry.held, 2);
            assert!(entry.wake_gen.is_some());
            assert!(entry.wake_error.is_none());
        }

        // A replica appears: both episode 2 holds are served.
        pool.add_replica(JobId::new(1, 10), "127.0.0.1:41100".parse().unwrap());
        coord.notify_replica_ready("svc-late-fail");
        assert!(ep2_a.await.unwrap().is_ok());
        assert!(ep2_b.await.unwrap().is_ok());

        wakeup.release(1, Ok(()));
        wakeup.release(2, Ok(()));
        wakeup.wait_exited(1, Duration::from_secs(10));
        wakeup.wait_exited(2, Duration::from_secs(10));
        assert_eq!(coord.hold_stats(), HoldStats::default());
    });
}

#[test]
fn scale_from_zero_late_failure_with_no_holds_leaves_no_state() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    rt.block_on(async {
        let pool = Arc::new(ServicePool::new(
            "svc-late-empty".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(GatedWakeup::new());
        let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        // Episode 1 starts and blocks inside call 0.
        let ep1 = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40200".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wakeup.wait_entered(1, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1
        });

        // End episode 1 before call 0 finishes.
        ep1.abort();
        let _ = ep1.await;
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats() == HoldStats::default()
        });

        // Public notify_wakeup_failed with no entry must also be a no-op.
        coord.notify_wakeup_failed("svc-late-empty", "stray failure");
        assert!(coord.inner.state.lock().unwrap().services.is_empty());

        // Call 0 fails late with no active holds.
        wakeup.release(0, Err(WakeupError("late empty failure".into())));
        wakeup.wait_exited(0, Duration::from_secs(10));
        // strong_count == 1 (local) + 1 (guard) + 1 (coord) == 3 once spawn_blocking finishes.
        wait_until(Duration::from_secs(10), || Arc::strong_count(&wakeup) == 3);

        assert_eq!(coord.hold_stats(), HoldStats::default());
        assert!(coord.inner.state.lock().unwrap().services.is_empty());

        // A following episode starts clean and succeeds when a replica appears.
        let ep2 = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40201".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        let calls = wakeup.wait_entered(2, Duration::from_secs(10));
        assert_eq!(calls[1].1.queued, 1);
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1
        });

        pool.add_replica(JobId::new(1, 11), "127.0.0.1:41200".parse().unwrap());
        coord.notify_replica_ready("svc-late-empty");
        assert!(ep2.await.unwrap().is_ok());

        wakeup.release(1, Ok(()));
        wakeup.wait_exited(1, Duration::from_secs(10));
        assert_eq!(coord.hold_stats(), HoldStats::default());
        assert!(coord.inner.state.lock().unwrap().services.is_empty());
    });
}

#[test]
fn scale_from_zero_stale_demand_update_is_skipped_after_episode_ends() {
    // One blocking thread lets us hold the Initial wake inside the hook while a
    // DemandUpdate closure sits queued behind it, then end the episode before releasing.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    rt.block_on(async {
        let pool = Arc::new(ServicePool::new(
            "svc-stale-update".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(GatedWakeup::new());
        let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        // Hold 1 starts Initial wake (call 0), occupying the sole blocking thread.
        let h1 = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40300".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wakeup.wait_entered(1, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 1
        });

        // Hold 2 queues a DemandUpdate behind call 0 on the single blocking thread.
        let h2 = {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40301".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 2
                && coord.inner.state.lock().unwrap().in_flight_demand_updates == 1
        });

        // End episode 1 completely while the DemandUpdate is still queued.
        pool.add_replica(JobId::new(1, 12), "127.0.0.1:41300".parse().unwrap());
        coord.notify_replica_ready("svc-stale-update");
        assert!(h1.await.unwrap().is_ok());
        assert!(h2.await.unwrap().is_ok());
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // Release call 0 so the queued DemandUpdate runs, observes stale gen, and skips.
        wakeup.release(0, Ok(()));
        wakeup.wait_exited(0, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
                && Arc::strong_count(&wakeup) == 3
        });

        let calls = wakeup.calls();
        assert_eq!(
            calls.len(),
            1,
            "stale demand update after episode ended must be skipped, got {calls:?}"
        );
        assert_eq!(calls[0].1.queued, 1);
    });
}

#[test]
fn scale_from_zero_bounds_concurrent_demand_updates() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    rt.block_on(async {
        let pool_a = Arc::new(ServicePool::new(
            "svc-bound-a".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let pool_b = Arc::new(ServicePool::new(
            "svc-bound-b".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(GatedWakeup::new());
        let _close = CloseGatedWakeupGuard(Arc::clone(&wakeup));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_in_flight_demand_updates: 1,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let spawn_hold = |pool: &Arc<ServicePool>, port: u16| {
            let pool_bg = Arc::clone(pool);
            let coord_bg = Arc::clone(&coord);
            tokio::spawn(async move {
                let ctx =
                    RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], port)));
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            })
        };

        // svc-a hold 1: Initial wake (unbounded). Complete it so wake_gen remains active.
        let a1 = spawn_hold(&pool_a, 40401);
        wakeup.wait_entered(1, Duration::from_secs(10));
        wakeup.release(0, Ok(()));
        wakeup.wait_exited(0, Duration::from_secs(10));

        // svc-a hold 2: DemandUpdate occupies the sole demand-update slot (call 1).
        let a2 = spawn_hold(&pool_a, 40402);
        let calls = wakeup.wait_entered(2, Duration::from_secs(10));
        assert_eq!(calls[1].0, "svc-bound-a");
        assert_eq!(calls[1].1.queued, 2);
        assert_eq!(
            coord.inner.state.lock().unwrap().in_flight_demand_updates,
            1
        );

        // svc-b hold 1: Initial wake is never bounded even while the demand-update slot is full.
        let b1 = spawn_hold(&pool_b, 40403);
        let calls = wakeup.wait_entered(3, Duration::from_secs(10));
        assert_eq!(calls[2].0, "svc-bound-b");
        assert_eq!(calls[2].1.queued, 1);
        wakeup.release(2, Ok(()));
        wakeup.wait_exited(2, Duration::from_secs(10));

        // svc-b hold 2: DemandUpdate is dropped and counted without advancing reported_depth.
        let b2 = spawn_hold(&pool_b, 40404);
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == 4
        });
        assert_eq!(coord.demand_updates_dropped(), 1);
        assert_eq!(wakeup.calls().len(), 3);

        // Release svc-a's DemandUpdate (call 1) so the slot is freed.
        wakeup.release(1, Ok(()));
        wakeup.wait_exited(1, Duration::from_secs(10));
        wait_until(Duration::from_secs(10), || {
            coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
        });

        // svc-b hold 3: reported_depth remained 1, so queued=3 >= 2*1 now sends a DemandUpdate.
        let b3 = spawn_hold(&pool_b, 40405);
        let calls = wakeup.wait_entered(4, Duration::from_secs(10));
        assert_eq!(calls[3].0, "svc-bound-b");
        assert_eq!(calls[3].1.queued, 3);
        wakeup.release(3, Ok(()));
        wakeup.wait_exited(3, Duration::from_secs(10));

        pool_a.add_replica(JobId::new(1, 20), "127.0.0.1:41400".parse().unwrap());
        pool_b.add_replica(JobId::new(1, 21), "127.0.0.1:41401".parse().unwrap());
        coord.notify_replica_ready("svc-bound-a");
        coord.notify_replica_ready("svc-bound-b");
        for h in [a1, a2, b1, b2, b3] {
            assert!(h.await.unwrap().is_ok());
        }
        wait_until(Duration::from_secs(10), || {
            coord.inner.state.lock().unwrap().in_flight_demand_updates == 0
        });
        assert_eq!(coord.hold_stats(), HoldStats::default());
        assert_eq!(coord.demand_updates_dropped(), 1);
    });
}

#[test]
fn scale_from_zero_per_service_hold_settings_sync() {
    let default_cfg = ScaleFromZeroConfig::default();
    assert_eq!(default_cfg.max_cold_start_timeout, Duration::from_secs(60));
    assert_eq!(
        ScaleFromZeroConfig::with_load_reporter().max_cold_start_timeout,
        Duration::from_secs(600)
    );
    assert_eq!(default_cfg.max_held_per_service_cap, 1024);
    assert_eq!(default_cfg.max_held_connections_global, 4096);

    let ctx = RequestContext::from_client_addr("127.0.0.1:40500".parse().unwrap());

    // 1. Pool hold_timeout shorter than edge default times out at its own value.
    let pool_to = Arc::new(ServicePool::new(
        "svc-sync-timeout".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool_to.set_hold_settings(Some(Duration::from_millis(200)), None);
    assert_eq!(pool_to.hold_timeout(), Some(Duration::from_millis(200)));
    assert_eq!(pool_to.max_held(), None);

    let wakeup_to = Arc::new(RecordingWakeup::new(false));
    let coord_to = ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(30),
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup_to) as Arc<dyn ReplicaWakeup>,
    );
    let t0 = Instant::now();
    let err = coord_to.acquire_or_hold(&pool_to, 64, &ctx).err();
    let elapsed = t0.elapsed();
    assert_eq!(err, Some(ScaleFromZeroError::ColdStartTimeout));
    assert!(
        elapsed >= Duration::from_millis(150),
        "expected timeout to wait near 200ms (not zero deadline), elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "expected timeout well before 30s default, elapsed={elapsed:?}"
    );
    {
        let recorded = wakeup_to.demands.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].wait, Duration::from_millis(200));
    }

    // 2. Pool max_held = 1 refuses the second concurrent request below edge default,
    //    and clamping bounds both pool values and edge defaults to max_cold_start_timeout.
    let pool = Arc::new(ServicePool::new(
        "svc-sync-settings".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.set_hold_settings(Some(Duration::from_secs(600)), Some(1));
    assert_eq!(pool.hold_timeout(), Some(Duration::from_secs(600)));
    assert_eq!(pool.max_held(), Some(1));

    let wakeup = Arc::new(RecordingWakeup::new(false));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_cold_start_timeout: Duration::from_secs(45),
            max_held_connections_per_service: 8,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));

    let pool_bg = Arc::clone(&pool);
    let coord_bg = Arc::clone(&coord);
    let h1 = thread::spawn(move || {
        let ctx1 = RequestContext::from_client_addr("127.0.0.1:40501".parse().unwrap());
        coord_bg.acquire_or_hold(&pool_bg, 64, &ctx1)
    });
    wait_until(Duration::from_secs(10), || {
        coord.hold_stats().global_held_conns == 1 && wakeup.recorded_queued().len() == 1
    });
    assert_eq!(
        wakeup.demands.lock().unwrap()[0].wait,
        Duration::from_secs(45)
    );
    assert_eq!(
        coord.acquire_or_hold(&pool, 64, &ctx).err(),
        Some(ScaleFromZeroError::HoldLimitExceeded)
    );

    let rep = JobId::new(1, 30);
    pool.add_replica(rep, "127.0.0.1:41500".parse().unwrap());
    coord.notify_replica_ready("svc-sync-settings");
    assert!(h1.join().unwrap().is_ok());
    assert_eq!(coord.hold_stats(), HoldStats::default());

    // 3. Clearing hold settings restores edge defaults (cold_start_timeout=10s, max_held=8).
    pool.remove_replica(rep);
    pool.set_hold_settings(None, None);
    assert_eq!(pool.hold_timeout(), None);
    assert_eq!(pool.max_held(), None);

    let mut handles = Vec::new();
    for i in 0..2u16 {
        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        handles.push(thread::spawn(move || {
            let ctx_i =
                RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40510 + i)));
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
        }));
    }
    wait_until(Duration::from_secs(10), || {
        coord.hold_stats().global_held_conns == 2 && wakeup.recorded_queued().len() == 3
    });
    {
        let recorded = wakeup.demands.lock().unwrap();
        assert_eq!(recorded[1].wait, Duration::from_secs(10));
        assert_eq!(recorded[2].wait, Duration::from_secs(10));
    }

    pool.add_replica(JobId::new(1, 31), "127.0.0.1:41501".parse().unwrap());
    coord.notify_replica_ready("svc-sync-settings");
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(coord.hold_stats(), HoldStats::default());

    // 4. Edge default cold_start_timeout above max_cold_start_timeout is also clamped.
    let pool_cfg_clamp = Arc::new(ServicePool::new(
        "svc-cfg-clamp".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let wakeup_cfg_clamp = Arc::new(RecordingWakeup::new(false));
    let coord_cfg_clamp = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(600),
            max_cold_start_timeout: Duration::from_secs(40),
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup_cfg_clamp) as Arc<dyn ReplicaWakeup>,
    ));
    let pool_bg = Arc::clone(&pool_cfg_clamp);
    let coord_bg = Arc::clone(&coord_cfg_clamp);
    let h_clamp = thread::spawn(move || {
        let ctx_c = RequestContext::from_client_addr("127.0.0.1:40520".parse().unwrap());
        coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_c)
    });
    wait_until(Duration::from_secs(10), || {
        coord_cfg_clamp.hold_stats().global_held_conns == 1
            && wakeup_cfg_clamp.recorded_queued().len() == 1
    });
    assert_eq!(
        wakeup_cfg_clamp.demands.lock().unwrap()[0].wait,
        Duration::from_secs(40)
    );
    pool_cfg_clamp.add_replica(JobId::new(1, 32), "127.0.0.1:41502".parse().unwrap());
    coord_cfg_clamp.notify_replica_ready("svc-cfg-clamp");
    assert!(h_clamp.join().unwrap().is_ok());
    assert_eq!(coord_cfg_clamp.hold_stats(), HoldStats::default());
}

#[test]
fn scale_from_zero_max_held_per_service_cap_clamps_pool_and_default() {
    let ctx = RequestContext::from_client_addr("127.0.0.1:40600".parse().unwrap());

    // 1. Pool max_held above max_held_per_service_cap is clamped to the cap.
    let pool = Arc::new(ServicePool::new(
        "svc-cap-pool".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.set_hold_settings(None, Some(5_000));
    assert_eq!(pool.max_held(), Some(5_000));

    let wakeup = Arc::new(RecordingWakeup::new(false));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_held_connections_per_service: 1,
            max_held_per_service_cap: 2,
            max_held_connections_global: 16,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));

    let mut handles = Vec::new();
    for i in 0..2u16 {
        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        handles.push(thread::spawn(move || {
            let ctx_i =
                RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40610 + i)));
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
        }));
    }
    wait_until(Duration::from_secs(10), || {
        coord.hold_stats().global_held_conns == 2
    });
    assert_eq!(
        coord.acquire_or_hold(&pool, 64, &ctx).err(),
        Some(ScaleFromZeroError::HoldLimitExceeded)
    );
    assert_eq!(coord.hold_stats().global_held_conns, 2);

    pool.add_replica(JobId::new(1, 40), "127.0.0.1:41600".parse().unwrap());
    coord.notify_replica_ready("svc-cap-pool");
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(coord.hold_stats(), HoldStats::default());

    // 2. Edge default max_held_connections_per_service above cap is also clamped.
    let pool_def = Arc::new(ServicePool::new(
        "svc-cap-default".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let wakeup_def = Arc::new(RecordingWakeup::new(false));
    let coord_def = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_held_connections_per_service: 10,
            max_held_per_service_cap: 1,
            max_held_connections_global: 16,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup_def) as Arc<dyn ReplicaWakeup>,
    ));
    let pool_bg = Arc::clone(&pool_def);
    let coord_bg = Arc::clone(&coord_def);
    let h_def = thread::spawn(move || {
        let ctx_d = RequestContext::from_client_addr("127.0.0.1:40620".parse().unwrap());
        coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_d)
    });
    wait_until(Duration::from_secs(10), || {
        coord_def.hold_stats().global_held_conns == 1
    });
    assert_eq!(
        coord_def.acquire_or_hold(&pool_def, 64, &ctx).err(),
        Some(ScaleFromZeroError::HoldLimitExceeded)
    );
    pool_def.add_replica(JobId::new(1, 41), "127.0.0.1:41601".parse().unwrap());
    coord_def.notify_replica_ready("svc-cap-default");
    assert!(h_def.join().unwrap().is_ok());
    assert_eq!(coord_def.hold_stats(), HoldStats::default());
}

#[test]
fn scale_from_zero_lowering_max_held_below_current_count_rejects_new_and_drains_existing() {
    let pool = Arc::new(ServicePool::new(
        "svc-lower-max-held".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    pool.set_hold_settings(None, Some(3));

    let wakeup = Arc::new(RecordingWakeup::new(false));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            max_held_connections_per_service: 8,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));

    let mut handles = Vec::new();
    for i in 0..3u16 {
        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        handles.push(thread::spawn(move || {
            let ctx_i =
                RequestContext::from_client_addr(SocketAddr::from(([127, 0, 0, 1], 40700 + i)));
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx_i)
        }));
    }
    wait_until(Duration::from_secs(10), || {
        coord.hold_stats().global_held_conns == 3 && wakeup.recorded_queued().len() == 2
    });

    // Lower max_held below the 3 currently held requests.
    pool.set_hold_settings(None, Some(1));

    // New arrivals are rejected cleanly without perturbing existing hold counters.
    let ctx_new = RequestContext::from_client_addr("127.0.0.1:40799".parse().unwrap());
    assert_eq!(
        coord.acquire_or_hold(&pool, 64, &ctx_new).err(),
        Some(ScaleFromZeroError::HoldLimitExceeded)
    );
    assert_eq!(coord.hold_stats().global_held_conns, 3);
    assert_eq!(coord.hold_stats().global_held_bytes, 3 * 64);

    // Existing 3 holds all finish when a replica becomes ready.
    pool.add_replica(JobId::new(1, 50), "127.0.0.1:41700".parse().unwrap());
    coord.notify_replica_ready("svc-lower-max-held");
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(coord.hold_stats(), HoldStats::default());
}
