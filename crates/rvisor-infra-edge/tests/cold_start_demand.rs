#![forbid(unsafe_code)]

//! End-to-end proof tests for cold-start demand signalling and hold outcome counters
//! in `ScaleFromZeroCoordinator` + `ServiceRouter`.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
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

async fn wait_router_idle(
    router: &ServiceRouter,
    coord: &ScaleFromZeroCoordinator,
) -> ServiceAutoscalerSignals {
    let deadline = Instant::now() + Duration::from_secs(3);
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

enum WakeBehavior {
    /// Schedules one replica ready after `delay` on the first call of an episode.
    ReadyAfter(Duration),
    /// Never makes a replica ready (returns `Ok(())`).
    NeverReady,
    /// First call schedules replica ready after `delay`; every later call returns `Err`.
    ReadyAfterThenFailUpdates(Duration),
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
        }
    }

    fn arm_next_episode(&self) {
        self.episode_armed.store(true, Ordering::Release);
    }

    fn snapshot_demands(&self) -> Vec<WakeDemand> {
        self.demands.lock().unwrap().clone()
    }
}

impl ReplicaWakeup for RecordingDemandWakeup {
    fn ensure_replica(&self, service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        self.demands.lock().unwrap().push(demand);

        match self.behavior {
            WakeBehavior::AlwaysFail => Err(WakeupError("control plane unavailable".into())),
            WakeBehavior::NeverReady => Ok(()),
            WakeBehavior::ReadyAfter(delay) => {
                if demand.queued == 1 && self.episode_armed.swap(false, Ordering::AcqRel) {
                    std::thread::sleep(delay);
                    self.pool.add_replica(self.replica_id, self.replica_addr);
                    if let Some(c) = self.coord.lock().unwrap().as_ref() {
                        c.notify_replica_ready(service_id);
                    }
                }
                Ok(())
            }
            WakeBehavior::ReadyAfterThenFailUpdates(delay) => {
                if demand.queued == 1 && self.episode_armed.swap(false, Ordering::AcqRel) {
                    std::thread::sleep(delay);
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
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::ReadyAfter(Duration::from_millis(200)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(3),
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
        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

        let demands = wakeup.snapshot_demands();
        let max_queued = demands.iter().map(|d| d.queued).max().unwrap_or(0);
        assert!(
            max_queued >= 16,
            "expected max recorded queued >= 16, got {max_queued} ({demands:?})"
        );
        assert!(
            (2..=6).contains(&demands.len()),
            "expected 2..=6 wake hook calls for 32-request burst, got {} ({demands:?})",
            demands.len()
        );

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert!(sig.held_total >= 16, "expected held requests, got {sig:?}");
        assert_eq!(sig.held_served, sig.held_total);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_rejected, 0);
        assert_eq!(sig.held_wake_failed, 0);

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
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::ReadyAfter(Duration::from_millis(80)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(3),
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

        // Episode 1: burst wakes replica and all requests succeed.
        let mut tasks = Vec::with_capacity(8);
        for i in 0..8 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/ep1-{i}")).await
            }));
        }
        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }
        let sig1 = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig1);
        assert_eq!(sig1.held_served, sig1.held_total);

        // Drain the replica so the pool returns to zero ready replicas.
        let _ = router
            .begin_replica_drain_async(replica.job_id, Duration::from_secs(1))
            .await;
        assert_eq!(pool.eligible_replica_count(), 0);

        let ep1_calls = wakeup.snapshot_demands().len();
        wakeup.arm_next_episode();

        // Episode 2: single request starts a fresh episode with queued == 1.
        let (status, body) = send_h1_get(addr, "/ep2-0").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"ok");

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
        let wakeup = Arc::new(RecordingDemandWakeup::new(
            WakeBehavior::ReadyAfterThenFailUpdates(Duration::from_millis(180)),
            Arc::clone(&pool),
            replica.job_id,
            replica.addr,
        ));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(3),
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
        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

        let demands = wakeup.snapshot_demands();
        assert!(
            demands.len() >= 2,
            "expected at least one demand update attempt, got {demands:?}"
        );
        // Demand updates run on spawn_blocking; wait briefly for error count to settle.
        let deadline = Instant::now() + Duration::from_secs(2);
        while coord.demand_update_failures() == 0 {
            assert!(
                Instant::now() < deadline,
                "expected at least one recorded demand-update failure"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let sig = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig);
        assert_eq!(sig.held_served, sig.held_total);
        assert_eq!(sig.held_wake_failed, 0);
        assert_eq!(sig.held_timed_out, 0);
        assert_eq!(sig.held_rejected, 0);

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

#[test]
fn hold_limit_and_initial_wake_failure_update_outcome_counters() {
    run_async(async {
        let replica = SimpleReplica::spawn(5).await.expect("spawn replica");

        // 1. Hold limit exceeded -> held_rejected counted in held_total.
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
                cold_start_timeout: Duration::from_millis(120),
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

        let mut cap_tasks = Vec::with_capacity(6);
        for i in 0..6 {
            cap_tasks.push(tokio::spawn(async move {
                send_h1_get(cap_addr, &format!("/cap-{i}")).await
            }));
        }
        for t in cap_tasks {
            let (status, _) = t.await.unwrap();
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        let sig_cap = wait_router_idle(&router_cap, &coord_cap).await;
        assert_hold_invariant(&sig_cap);
        assert_eq!(sig_cap.held_total, 6);
        assert!(
            sig_cap.held_rejected >= 1,
            "expected rejections: {sig_cap:?}"
        );
        assert!(
            sig_cap.held_timed_out >= 1,
            "expected timeouts: {sig_cap:?}"
        );
        assert_eq!(sig_cap.held_served, 0);
        assert_eq!(sig_cap.held_wake_failed, 0);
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
                cold_start_timeout: Duration::from_secs(2),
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
        let _ = router_fail
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}
