#![forbid(unsafe_code)]

//! End-to-end proof tests for cold-start demand signalling and hold outcome counters
//! in `ScaleFromZeroCoordinator` + `ServiceRouter`.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    WakeDemand, WakeupError,
};
use rvisor_infra_edge::service_router::{
    ServiceAuthConfig, ServiceAutoscalerSignals, ServiceRouter, ServiceRouterConfig,
};
use rvisor_protocol::JobId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const TEST_HOST: &str = "cold-demand.apps.rvisor.test";
const WAIT_DEADLINE: Duration = Duration::from_secs(10);

fn run_async<F: Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

struct SimpleReplica {
    job_id: JobId,
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for SimpleReplica {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl SimpleReplica {
    async fn spawn(seq: u64) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Ok((stream, _))) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                tokio::spawn(async move {
                    let svc = service_fn(|_req: Request<Incoming>| async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        Ok(Self {
            job_id: JobId::new(1, seq),
            addr,
            shutdown_tx,
        })
    }
}

async fn send_h1_get(addr: SocketAddr, path: &str) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect router");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.ready().await.expect("sender ready");
    let req = Request::builder()
        .uri(path)
        .header("host", TEST_HOST)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    drop(sender);
    conn_task.abort();
    (status, body)
}

async fn wait_until(mut pred: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + WAIT_DEADLINE;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_router_idle(
    router: &ServiceRouter,
    coord: &ScaleFromZeroCoordinator,
) -> ServiceAutoscalerSignals {
    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        let sig = router.signals();
        if sig.held_requests == 0
            && sig.in_flight_requests == 0
            && coord.hold_stats().global_held_conns == 0
        {
            return sig;
        }
        assert!(
            Instant::now() < deadline,
            "router did not become idle in time: {sig:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_hold_invariant(sig: &ServiceAutoscalerSignals) {
    assert_eq!(
        sig.held_total,
        sig.held_served
            + sig.held_timed_out
            + sig.held_rejected
            + sig.held_wake_failed
            + sig.held_abandoned,
        "hold counter invariant violated: {sig:?}"
    );
}

struct WakeGate {
    released: Mutex<bool>,
    cv: Condvar,
}

impl WakeGate {
    fn new() -> Self {
        Self {
            released: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut g = self.released.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn reset(&self) {
        *self.released.lock().unwrap() = false;
    }
}

struct ReleaseGateOnDrop(Arc<WakeGate>);

impl Drop for ReleaseGateOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct ExitCounterGuard<'a>(&'a AtomicUsize);

impl Drop for ExitCounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

enum WakeBehavior {
    /// On the first call of an armed episode, waits on the gate before attaching a replica.
    GatedReady(Arc<WakeGate>),
    /// Never makes a replica ready (returns `Ok(())`).
    NeverReady,
    /// Blocks every call on the gate and never attaches a replica.
    GatedNeverReady(Arc<WakeGate>),
    /// First call waits on the gate before attaching a replica; every other call returns `Err`.
    GatedReadyThenFailUpdates(Arc<WakeGate>),
    /// Every call returns `Err`.
    AlwaysFail,
}

struct RecordingDemandWakeup {
    demands: Mutex<Vec<WakeDemand>>,
    behavior: WakeBehavior,
    pool: Arc<ServicePool>,
    replica_id: JobId,
    replica_addr: SocketAddr,
    coord: Mutex<Option<Arc<ScaleFromZeroCoordinator>>>,
    episode_armed: AtomicBool,
    entered: AtomicUsize,
    exited: AtomicUsize,
}

impl RecordingDemandWakeup {
    fn new(
        behavior: WakeBehavior,
        pool: Arc<ServicePool>,
        replica_id: JobId,
        replica_addr: SocketAddr,
    ) -> Self {
        Self {
            demands: Mutex::new(Vec::new()),
            behavior,
            pool,
            replica_id,
            replica_addr,
            coord: Mutex::new(None),
            episode_armed: AtomicBool::new(true),
            entered: AtomicUsize::new(0),
            exited: AtomicUsize::new(0),
        }
    }

    fn arm_next_episode(&self) {
        self.episode_armed.store(true, Ordering::Release);
    }

    fn snapshot_demands(&self) -> Vec<WakeDemand> {
        self.demands.lock().unwrap().clone()
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::Acquire)
    }

    fn exited(&self) -> usize {
        self.exited.load(Ordering::Acquire)
    }
}

impl ReplicaWakeup for RecordingDemandWakeup {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        self.entered.fetch_add(1, Ordering::AcqRel);
        let _exit = ExitCounterGuard(&self.exited);
        self.demands.lock().unwrap().push(demand);

        match &self.behavior {
            WakeBehavior::AlwaysFail => Err(WakeupError("control plane unavailable".into())),
            WakeBehavior::NeverReady => Ok(()),
            WakeBehavior::GatedNeverReady(gate) => {
                gate.wait();
                Ok(())
            }
            WakeBehavior::GatedReady(gate) => {
                if demand.queued == 1 && self.episode_armed.swap(false, Ordering::AcqRel) {
                    gate.wait();
                    self.pool.add_replica(self.replica_id, self.replica_addr);
                    if let Some(c) = self.coord.lock().unwrap().as_ref() {
                        c.notify_replica_ready(service_id);
                    }
                }
                Ok(())
            }
            WakeBehavior::GatedReadyThenFailUpdates(gate) => {
                if demand.queued == 1 && self.episode_armed.swap(false, Ordering::AcqRel) {
                    gate.wait();
                    self.pool.add_replica(self.replica_id, self.replica_addr);
                    if let Some(c) = self.coord.lock().unwrap().as_ref() {
                        c.notify_replica_ready(service_id);
                    }
                    Ok(())
                } else {
                    Err(WakeupError("transient demand-update error".into()))
                }
            }
        }
    }
}

#[test]
fn burst_during_cold_start_reports_doubling_demand_and_serves_all() {
    run_async(async {
        let replica = SimpleReplica::spawn(1).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-burst".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-burst".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let mut tasks = Vec::with_capacity(32);
        for i in 0..32 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/burst-{i}")).await
            }));
        }

        // Wait until all 32 requests are held and all 6 doubling wake calls (1..=32) are recorded.
        wait_until(
            || coord.hold_stats().global_held_conns == 32 && wakeup.snapshot_demands().len() == 6,
            "all 32 burst requests held and 6 doubling wakeups recorded",
        )
        .await;

        gate.release();

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "all burst wake hook calls to exit",
        )
        .await;

        let demands = wakeup.snapshot_demands();
        let mut depths: Vec<usize> = demands.iter().map(|d| d.queued).collect();
        depths.sort_unstable();
        assert_eq!(depths, vec![1, 2, 4, 8, 16, 32]);

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 32);
        assert_eq!(sig.held_served, 32);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_rejected, 0);
        assert_eq!(sig.held_wake_failed, 0);
        assert_eq!(sig.held_abandoned, 0);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn cold_start_timeout_returns_503_and_counts_held_timed_out() {
    run_async(async {
        let replica = SimpleReplica::spawn(2).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-timeout".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::NeverReady,
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_millis(150),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-timeout".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let mut tasks = Vec::with_capacity(8);
        for i in 0..8 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/timeout-{i}")).await
            }));
        }
        for t in tasks {
            let (status, _) = t.await.unwrap();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 8);
        assert_eq!(sig.held_timed_out, sig.held_total);
        assert_eq!(sig.held_served, 0);
        assert_eq!(sig.held_rejected, 0);
        assert_eq!(sig.held_wake_failed, 0);
        assert_eq!(sig.held_abandoned, 0);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn second_episode_after_replica_drain_starts_fresh_at_queued_one() {
    run_async(async {
        let replica = SimpleReplica::spawn(3).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-ep2".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-ep2".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool),
        )
        .expect("start router");
        let addr = router.local_addr();

        // Episode 1: burst reaches depth 8 (>= 2) before releasing the wake gate.
        let mut tasks = Vec::with_capacity(8);
        for i in 0..8 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/ep1-{i}")).await
            }));
        }
        wait_until(
            || coord.hold_stats().global_held_conns == 8 && wakeup.snapshot_demands().len() == 4,
            "episode 1 to reach depth 8 and 4 doubling wakeups",
        )
        .await;

        gate.release();

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }
        let sig1 = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig1);
        assert_eq!(sig1.held_total, 8);
        assert_eq!(sig1.held_served, 8);

        // Wait for every episode 1 hook call to return before sampling.
        wait_until(
            || wakeup.entered() == 4 && wakeup.exited() == 4,
            "all episode 1 wake hook calls to finish",
        )
        .await;

        // Drain the replica so the pool returns to zero ready replicas.
        let _ = router
            .begin_replica_drain_async(replica.job_id, Duration::from_secs(1))
            .await;
        assert_eq!(pool.eligible_replica_count(), 0);

        let ep1_demands = wakeup.snapshot_demands();
        let ep1_calls = ep1_demands.len();
        assert_eq!(ep1_calls, 4);
        assert!(
            ep1_demands.iter().map(|d| d.queued).max().unwrap_or(0) >= 2,
            "episode 1 must have reached depth >= 2, got {ep1_demands:?}"
        );

        gate.reset();
        wakeup.arm_next_episode();

        // Episode 2: single request starts a fresh episode with queued == 1.
        let ep2_task = tokio::spawn(async move { send_h1_get(addr, "/ep2-0").await });
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 1
                    && wakeup.snapshot_demands().len() == ep1_calls + 1
            },
            "episode 2 hold and wake call",
        )
        .await;

        gate.release();

        let (status, body) = ep2_task.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"ok");

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "episode 2 wake hook call to finish",
        )
        .await;

        let demands = wakeup.snapshot_demands();
        assert_eq!(
            demands.len(),
            ep1_calls + 1,
            "expected exactly one fresh wakeup call in episode 2, got {demands:?}"
        );
        assert_eq!(
            demands[ep1_calls].queued, 1,
            "fresh episode must report queued == 1"
        );

        let sig2 = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig2);
        assert_eq!(sig2.held_served, sig2.held_total);
        assert_eq!(sig2.held_total, sig1.held_total + 1);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn demand_update_failure_is_not_fatal_to_held_burst() {
    run_async(async {
        let replica = SimpleReplica::spawn(4).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-update-err".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReadyThenFailUpdates(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-update-err".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let mut tasks = Vec::with_capacity(16);
        for i in 0..16 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/upd-err-{i}")).await
            }));
        }

        // Wait for all 16 holds, all 5 wake calls (1, 2, 4, 8, 16), and all 4 update failures.
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 16
                    && wakeup.snapshot_demands().len() == 5
                    && coord.demand_update_failures() == 4
            },
            "all 16 requests held and 4 demand-update failures counted",
        )
        .await;

        gate.release();

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "all wake hook calls to finish",
        )
        .await;

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 16);
        assert_eq!(sig.held_served, 16);
        assert_eq!(sig.held_wake_failed, 0);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_rejected, 0);
        assert_eq!(sig.held_abandoned, 0);
        assert_eq!(coord.demand_update_failures(), 4);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn hold_limit_and_initial_wake_failure_update_outcome_counters() {
    run_async(async {
        let replica = SimpleReplica::spawn(5).await.expect("spawn replica");

        // 1. Hold limit exceeded -> hold 2 first, observe them held, then send 4 more so
        //    held_rejected == 4 and held_timed_out == 2 deterministically.
        let pool_cap = Arc::new(ServicePool::new(
            "svc-cap".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_cap = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::NeverReady,
            Arc::clone(&pool_cap),
            replica.job_id,
            replica.addr,
        ));
        let coord_cap = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(3),
                max_held_connections_per_service: 2,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_cap) as Arc<dyn ReplicaWakeup>,
        ));
        let mut router_cap = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-cap".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord_cap),
                    Arc::clone(&wakeup_cap) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool_cap,
        )
        .expect("start cap router");
        let cap_addr = router_cap.local_addr();

        let mut held_tasks = Vec::with_capacity(2);
        for i in 0..2 {
            held_tasks.push(tokio::spawn(async move {
                send_h1_get(cap_addr, &format!("/cap-hold-{i}")).await
            }));
        }
        wait_until(
            || coord_cap.hold_stats().global_held_conns == 2,
            "first 2 cap requests to enter hold",
        )
        .await;

        let mut rejected_tasks = Vec::with_capacity(4);
        for i in 0..4 {
            rejected_tasks.push(tokio::spawn(async move {
                send_h1_get(cap_addr, &format!("/cap-reject-{i}")).await
            }));
        }
        for t in rejected_tasks {
            let (status, _) = t.await.unwrap();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        for t in held_tasks {
            let (status, _) = t.await.unwrap();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }

        let sig_cap = wait_router_idle(&router_cap, &coord_cap).await;
        assert_hold_invariant(&sig_cap);
        assert_eq!(sig_cap.held_total, 6);
        assert_eq!(sig_cap.held_rejected, 4);
        assert_eq!(sig_cap.held_timed_out, 2);
        assert_eq!(sig_cap.held_served, 0);
        assert_eq!(sig_cap.held_wake_failed, 0);
        assert_eq!(sig_cap.held_abandoned, 0);
        let _ = router_cap
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // 2. Initial wakeup failure -> held_wake_failed counted in held_total.
        let pool_fail = Arc::new(ServicePool::new(
            "svc-wake-fail".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_fail = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::AlwaysFail,
            Arc::clone(&pool_fail),
            replica.job_id,
            replica.addr,
        ));
        let coord_fail = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_fail) as Arc<dyn ReplicaWakeup>,
        ));
        let mut router_fail = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-wake-fail".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord_fail),
                    Arc::clone(&wakeup_fail) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool_fail,
        )
        .expect("start fail router");
        let fail_addr = router_fail.local_addr();

        let (status, _) = send_h1_get(fail_addr, "/fail-0").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let sig_fail = wait_router_idle(&router_fail, &coord_fail).await;
        assert_hold_invariant(&sig_fail);
        assert_eq!(sig_fail.held_total, 1);
        assert_eq!(sig_fail.held_wake_failed, 1);
        assert_eq!(sig_fail.held_served, 0);
        assert_eq!(sig_fail.held_timed_out, 0);
        assert_eq!(sig_fail.held_rejected, 0);
        assert_eq!(sig_fail.held_abandoned, 0);
        let _ = router_fail
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn cancelled_h2_stream_during_hold_counts_held_abandoned() {
    run_async(async {
        let replica = SimpleReplica::spawn(6).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-abandon".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedNeverReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-abandon".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start abandon router");
        let addr = router.local_addr();

        let stream = TcpStream::connect(addr).await.expect("connect router");
        let _ = stream.set_nodelay(true);
        let (mut sender, conn) = h2_client::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("h2 handshake");
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        sender.ready().await.expect("h2 sender ready");
        let req = Request::builder()
            .uri(format!("http://{TEST_HOST}/abandon-0"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let req_fut = sender.send_request(req);
        let req_task = tokio::spawn(req_fut);

        wait_until(
            || coord.hold_stats().global_held_conns == 1 && router.signals().held_requests == 1,
            "h2 stream to enter scale-from-zero hold",
        )
        .await;

        // Dropping the H2 response future causes hyper to send RST_STREAM(CANCEL).
        let cancel_at = Instant::now();
        req_task.abort();
        let _ = req_task.await;

        let sig = wait_router_idle(&router, &coord).await;
        assert!(
            cancel_at.elapsed() < Duration::from_secs(5),
            "expected prompt cancellation before cold_start_timeout, elapsed={:?}",
            cancel_at.elapsed()
        );
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_abandoned, 1);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_served, 0);
        assert_eq!(sig.held_rejected, 0);
        assert_eq!(sig.held_wake_failed, 0);

        gate.release();
        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "gated wake hook call to exit",
        )
        .await;

        drop(sender);
        conn_task.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn per_service_hold_timeout_fires_before_edge_default() {
    run_async(async {
        let replica = SimpleReplica::spawn(7).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-pool-timeout".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(Some(Duration::from_millis(200)), None);

        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::NeverReady,
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(30),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-pool-timeout".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let t0 = Instant::now();
        let (status, _) = send_h1_get(addr, "/pool-timeout").await;
        let elapsed = t0.elapsed();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            elapsed < Duration::from_secs(5),
            "expected 503 well before 30s edge default, elapsed={elapsed:?}"
        );

        wait_until(
            || wakeup.exited() == wakeup.entered() && !wakeup.snapshot_demands().is_empty(),
            "wake hook call recorded and finished",
        )
        .await;
        let demands = wakeup.snapshot_demands();
        assert_eq!(demands.len(), 1);
        assert_eq!(demands[0].wait, Duration::from_millis(200));

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_timed_out, 1);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn per_service_max_held_refuses_second_request_below_edge_default() {
    run_async(async {
        let replica = SimpleReplica::spawn(8).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-pool-cap".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(None, Some(1));

        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-pool-cap".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let first = tokio::spawn(async move { send_h1_get(addr, "/cap-1").await });
        wait_until(
            || coord.hold_stats().global_held_conns == 1 && wakeup.entered() == 1,
            "first request to enter hold",
        )
        .await;

        let (second_status, _) = send_h1_get(addr, "/cap-2").await;
        assert_eq!(second_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(coord.hold_stats().global_held_conns, 1);

        gate.release();
        let (first_status, first_body) = first.await.unwrap();
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(first_body.as_ref(), b"ok");

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "wake hook call to exit",
        )
        .await;

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 2);
        assert_eq!(sig.held_served, 1);
        assert_eq!(sig.held_rejected, 1);
        assert_eq!(sig.held_timed_out, 0);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn per_service_hold_timeout_clamped_to_max_cold_start_timeout() {
    run_async(async {
        let replica = SimpleReplica::spawn(9).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-pool-clamp".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(Some(Duration::from_secs(600)), None);

        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(5),
                max_cold_start_timeout: Duration::from_secs(30),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-pool-clamp".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            pool,
        )
        .expect("start router");
        let addr = router.local_addr();

        let req = tokio::spawn(async move { send_h1_get(addr, "/clamp").await });
        wait_until(
            || coord.hold_stats().global_held_conns == 1 && wakeup.snapshot_demands().len() == 1,
            "clamped request to enter hold and record demand",
        )
        .await;
        assert_eq!(wakeup.snapshot_demands()[0].wait, Duration::from_secs(30));

        gate.release();
        let (status, body) = req.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"ok");

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "clamped wake hook call to exit",
        )
        .await;
        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 1);
        assert_eq!(sig.held_served, 1);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn clearing_hold_settings_restores_edge_defaults() {
    run_async(async {
        let replica = SimpleReplica::spawn(10).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-pool-clear".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(Some(Duration::from_secs(6)), Some(1));

        let gate = Arc::new(WakeGate::new());
        let _release_on_drop = ReleaseGateOnDrop(Arc::clone(&gate));
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::GatedReady(Arc::clone(&gate)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 4,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-pool-clear".into(),
                tenant_id: 1,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                scale_from_zero: Some((
                    Arc::clone(&coord),
                    Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool),
        )
        .expect("start router");
        let addr = router.local_addr();

        // Phase 1: per-service settings active (wait=6s, max_held=1).
        let p1 = tokio::spawn(async move { send_h1_get(addr, "/clear-p1").await });
        wait_until(
            || coord.hold_stats().global_held_conns == 1 && wakeup.snapshot_demands().len() == 1,
            "phase 1 request to enter hold",
        )
        .await;
        assert_eq!(wakeup.snapshot_demands()[0].wait, Duration::from_secs(6));

        let (rejected_status, _) = send_h1_get(addr, "/clear-p1-rej").await;
        assert_eq!(rejected_status, StatusCode::SERVICE_UNAVAILABLE);

        gate.release();
        let (p1_status, _) = p1.await.unwrap();
        assert_eq!(p1_status, StatusCode::OK);
        wait_until(
            || wakeup.entered() == 1 && wakeup.exited() == 1,
            "phase 1 wake hook call to finish",
        )
        .await;
        let _ = wait_router_idle(&router, &coord).await;

        // Return pool to zero ready replicas and clear per-service hold settings.
        let _ = router
            .begin_replica_drain_async(replica.job_id, Duration::from_secs(1))
            .await;
        assert_eq!(pool.eligible_replica_count(), 0);
        pool.set_hold_settings(None, None);
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);

        gate.reset();
        wakeup.arm_next_episode();

        // Phase 2: edge defaults apply again (wait=10s, max_held=4 -> 2 concurrent holds succeed).
        let p2_a = tokio::spawn(async move { send_h1_get(addr, "/clear-p2-a").await });
        let p2_b = tokio::spawn(async move { send_h1_get(addr, "/clear-p2-b").await });
        wait_until(
            || coord.hold_stats().global_held_conns == 2 && wakeup.snapshot_demands().len() == 3,
            "both phase 2 requests held with edge defaults",
        )
        .await;

        let demands = wakeup.snapshot_demands();
        assert_eq!(demands[1].wait, Duration::from_secs(10));
        assert_eq!(demands[2].wait, Duration::from_secs(10));

        gate.release();
        let (status_a, body_a) = p2_a.await.unwrap();
        let (status_b, body_b) = p2_b.await.unwrap();
        assert_eq!(status_a, StatusCode::OK);
        assert_eq!(body_a.as_ref(), b"ok");
        assert_eq!(status_b, StatusCode::OK);
        assert_eq!(body_b.as_ref(), b"ok");

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "phase 2 wake hook calls to finish",
        )
        .await;
        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_total, 4);
        assert_eq!(sig.held_served, 3);
        assert_eq!(sig.held_rejected, 1);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}
