#![forbid(unsafe_code)]

//! End-to-end proof tests for cold-start demand signalling and hold outcome counters
//! in `ScaleFromZeroCoordinator` + `ServiceRouter`.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, ApiReplicaWakeup,
    DirectoryVersionWatcher,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, IngressDirectory, ReplicaWakeup, ScaleFromZeroConfig,
    ScaleFromZeroCoordinator, ServicePool, WakeDemand, WakeupError,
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
    send_h1_get_host(addr, TEST_HOST, path).await
}

async fn send_h1_get_host(addr: SocketAddr, host: &str, path: &str) -> (StatusCode, Bytes) {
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
        .header("host", host)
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

struct ExitCounterGuard<'a>(&'a AtomicUsize);

impl Drop for ExitCounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

enum WakeBehavior {
    /// Non-blocking accept: returns `Ok(())` immediately without attaching a replica; the test
    /// attaches a replica and notifies the coordinator once holds and demand calls are observed.
    AcceptNonBlocking,
    /// First call (`queued == 1`) returns `Ok(())` immediately; every demand update returns `Err`.
    AcceptInitialFailUpdates,
    /// Every call returns `Err`.
    AlwaysFail,
}

struct RecordingDemandWakeup {
    demands: Mutex<Vec<WakeDemand>>,
    behavior: WakeBehavior,
    entered: AtomicUsize,
    exited: AtomicUsize,
}

impl RecordingDemandWakeup {
    fn new(behavior: WakeBehavior) -> Self {
        Self {
            demands: Mutex::new(Vec::new()),
            behavior,
            entered: AtomicUsize::new(0),
            exited: AtomicUsize::new(0),
        }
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
    fn ensure_replica(&self, _service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        self.entered.fetch_add(1, Ordering::AcqRel);
        let _exit = ExitCounterGuard(&self.exited);
        self.demands.lock().unwrap().push(demand);

        match self.behavior {
            WakeBehavior::AlwaysFail => Err(WakeupError("control plane unavailable".into())),
            WakeBehavior::AcceptNonBlocking => Ok(()),
            WakeBehavior::AcceptInitialFailUpdates => {
                if demand.queued == 1 {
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
        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
            Arc::clone(&pool),
        )
        .expect("start router");
        let addr = router.local_addr();

        let mut tasks = Vec::with_capacity(32);
        for i in 0..32 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/burst-{i}")).await
            }));
        }

        // Wait until all 32 requests are held and all 6 non-blocking wake calls have returned.
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 32
                    && wakeup.snapshot_demands().len() == 6
                    && wakeup.exited() == 6
            },
            "all 32 burst requests held and 6 doubling wakeups completed",
        )
        .await;

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-burst");

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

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
        let pool = Arc::new(ServicePool::new(
            "svc-timeout".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_millis(150),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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

        // Episode 1: burst reaches depth 8 (>= 2) before the replica becomes ready.
        let mut tasks = Vec::with_capacity(8);
        for i in 0..8 {
            tasks.push(tokio::spawn(async move {
                send_h1_get(addr, &format!("/ep1-{i}")).await
            }));
        }
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 8
                    && wakeup.snapshot_demands().len() == 4
                    && wakeup.exited() == 4
            },
            "episode 1 to reach depth 8 and 4 doubling wakeups",
        )
        .await;

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-ep2");

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }
        let sig1 = wait_router_idle(&router, &coord).await;
        assert_hold_invariant(&sig1);
        assert_eq!(sig1.held_total, 8);
        assert_eq!(sig1.held_served, 8);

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

        // Episode 2: single request starts a fresh episode with queued == 1.
        let ep2_task = tokio::spawn(async move { send_h1_get(addr, "/ep2-0").await });
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 1
                    && wakeup.snapshot_demands().len() == ep1_calls + 1
                    && wakeup.exited() == ep1_calls + 1
            },
            "episode 2 hold and wake call",
        )
        .await;

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-ep2");

        let (status, body) = ep2_task.await.unwrap();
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
            WakeBehavior::AcceptInitialFailUpdates,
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
            Arc::clone(&pool),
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
                    && wakeup.exited() == 5
                    && coord.demand_update_failures() == 4
            },
            "all 16 requests held and 4 demand-update failures counted",
        )
        .await;

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-update-err");

        for t in tasks {
            let (status, body) = t.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), b"ok");
        }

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
        // 1. Hold limit exceeded -> hold 2 first, observe them held, then send 4 more so
        //    held_rejected == 4 and held_timed_out == 2 deterministically.
        let pool_cap = Arc::new(ServicePool::new(
            "svc-cap".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_cap = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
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
        let wakeup_fail = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AlwaysFail));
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
        let pool = Arc::new(ServicePool::new(
            "svc-abandon".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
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
            || {
                coord.hold_stats().global_held_conns == 1
                    && router.signals().held_requests == 1
                    && wakeup.exited() == 1
            },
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

        wait_until(
            || wakeup.exited() == wakeup.entered(),
            "wake hook call to exit",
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
        let pool = Arc::new(ServicePool::new(
            "svc-pool-timeout".into(),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        pool.set_hold_settings(Some(Duration::from_millis(500)), None);

        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(30),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
            elapsed >= Duration::from_millis(400),
            "expected 503 to wait near 500ms (not zero deadline), elapsed={elapsed:?}"
        );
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
        assert_eq!(demands[0].wait, Duration::from_millis(500));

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

        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
            Arc::clone(&pool),
        )
        .expect("start router");
        let addr = router.local_addr();

        let first = tokio::spawn(async move { send_h1_get(addr, "/cap-1").await });
        wait_until(
            || coord.hold_stats().global_held_conns == 1 && wakeup.exited() == 1,
            "first request to enter hold",
        )
        .await;

        let (second_status, _) = send_h1_get(addr, "/cap-2").await;
        assert_eq!(second_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(coord.hold_stats().global_held_conns, 1);

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-pool-cap");

        let (first_status, first_body) = first.await.unwrap();
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(first_body.as_ref(), b"ok");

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

        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(5),
                max_cold_start_timeout: Duration::from_secs(30),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
            Arc::clone(&pool),
        )
        .expect("start router");
        let addr = router.local_addr();

        let req = tokio::spawn(async move { send_h1_get(addr, "/clamp").await });
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 1
                    && wakeup.snapshot_demands().len() == 1
                    && wakeup.exited() == 1
            },
            "clamped request to enter hold and record demand",
        )
        .await;
        assert_eq!(wakeup.snapshot_demands()[0].wait, Duration::from_secs(30));

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-pool-clamp");

        let (status, body) = req.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"ok");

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

        let wakeup = Arc::new(RecordingDemandWakeup::new(WakeBehavior::AcceptNonBlocking));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(10),
                max_held_connections_per_service: 4,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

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
            || {
                coord.hold_stats().global_held_conns == 1
                    && wakeup.snapshot_demands().len() == 1
                    && wakeup.exited() == 1
            },
            "phase 1 request to enter hold",
        )
        .await;
        assert_eq!(wakeup.snapshot_demands()[0].wait, Duration::from_secs(6));

        let (rejected_status, _) = send_h1_get(addr, "/clear-p1-rej").await;
        assert_eq!(rejected_status, StatusCode::SERVICE_UNAVAILABLE);

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-pool-clear");

        let (p1_status, _) = p1.await.unwrap();
        assert_eq!(p1_status, StatusCode::OK);
        let _ = wait_router_idle(&router, &coord).await;

        // Return pool to zero ready replicas and clear per-service hold settings.
        let _ = router
            .begin_replica_drain_async(replica.job_id, Duration::from_secs(1))
            .await;
        assert_eq!(pool.eligible_replica_count(), 0);
        pool.set_hold_settings(None, None);
        assert_eq!(pool.hold_timeout(), None);
        assert_eq!(pool.max_held(), None);

        // Phase 2: edge defaults apply again (wait=10s, max_held=4 -> 2 concurrent holds succeed).
        let p2_a = tokio::spawn(async move { send_h1_get(addr, "/clear-p2-a").await });
        let p2_b = tokio::spawn(async move { send_h1_get(addr, "/clear-p2-b").await });
        wait_until(
            || {
                coord.hold_stats().global_held_conns == 2
                    && wakeup.snapshot_demands().len() == 3
                    && wakeup.exited() == 3
            },
            "both phase 2 requests held with edge defaults",
        )
        .await;

        let demands = wakeup.snapshot_demands();
        assert_eq!(demands[1].wait, Duration::from_secs(10));
        assert_eq!(demands[2].wait, Duration::from_secs(10));

        pool.add_replica(replica.job_id, replica.addr);
        coord.notify_replica_ready("svc-pool-clear");

        let (status_a, body_a) = p2_a.await.unwrap();
        let (status_b, body_b) = p2_b.await.unwrap();
        assert_eq!(status_a, StatusCode::OK);
        assert_eq!(body_a.as_ref(), b"ok");
        assert_eq!(status_b, StatusCode::OK);
        assert_eq!(body_b.as_ref(), b"ok");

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

/// Like `ApiReplicaWakeup::attach_coordinator` (which `rvisor-infra-edge service-router` in
/// `src/lib.rs` uses directly), notifies `coord` when the adopted pool has a ready replica, and
/// additionally counts refreshes in `refreshes` so tests can observe inline and post-release
/// watcher refreshes.
fn attach_counting_watcher_callback(
    watcher: &DirectoryVersionWatcher,
    pool: Arc<ServicePool>,
    coord: &Arc<ScaleFromZeroCoordinator>,
    refreshes: Arc<AtomicUsize>,
) {
    let coord_weak = Arc::downgrade(coord);
    watcher.set_on_refresh(Arc::new(move |svc_id| {
        if svc_id != pool.service_id() {
            return;
        }
        refreshes.fetch_add(1, Ordering::AcqRel);
        if pool.eligible_replica_count() > 0
            && let Some(coord) = coord_weak.upgrade()
        {
            coord.notify_replica_ready(svc_id);
        }
    }));
}

fn query_param_u64(query: Option<&str>, key: &str) -> Option<u64> {
    let q = query?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return v.parse().ok();
        }
    }
    None
}

struct MockHoldApiState {
    host: String,
    service_id: String,
    tenant_id: u64,
    hold_timeout_ms: u64,
    max_held: u32,
    post_wake_hold_timeout_ms: u64,
    post_wake_max_held: u32,
    replica_endpoint: Option<(JobId, SocketAddr)>,
    woken: AtomicBool,
    wake_bodies: Mutex<Vec<String>>,
}

struct MockHoldApi {
    addr: SocketAddr,
    state: Arc<MockHoldApiState>,
    wake_release_tx: watch::Sender<bool>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for MockHoldApi {
    fn drop(&mut self) {
        let _ = self.wake_release_tx.send(true);
        let _ = self.shutdown_tx.send(true);
    }
}

impl MockHoldApi {
    async fn spawn(state: MockHoldApiState) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(state);
        let (wake_release_tx, wake_release_rx) = watch::channel(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let state_srv = Arc::clone(&state);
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
                let st = Arc::clone(&state_srv);
                let release_rx = wake_release_rx.clone();
                let conn_shutdown_rx = shutdown_rx.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        let mut release_rx = release_rx.clone();
                        let conn_shutdown_rx = conn_shutdown_rx.clone();
                        async move {
                            let path = req.uri().path().to_owned();
                            if path == "/v1/ingress/lookup" {
                                let woken = st.woken.load(Ordering::Acquire);
                                let (ver, hold_ms, max_held, replicas_json) = if woken {
                                    let reps = match st.replica_endpoint {
                                        Some((jid, ep)) => format!(
                                            r#"[{{"job_id":"{}:{}","endpoint":"{}","state":"healthy"}}]"#,
                                            jid.shard, jid.sequence, ep
                                        ),
                                        None => "[]".to_owned(),
                                    };
                                    (
                                        2u64,
                                        st.post_wake_hold_timeout_ms,
                                        st.post_wake_max_held,
                                        reps,
                                    )
                                } else {
                                    (1u64, st.hold_timeout_ms, st.max_held, "[]".to_owned())
                                };
                                let body = format!(
                                    r#"{{
                                        "routable": true,
                                        "hostname": "{}",
                                        "directory_epoch": "0123456789abcdef",
                                        "directory_version": {ver},
                                        "tenant_id": {},
                                        "domain_kind": "custom",
                                        "exposure_mode": "dedicated_url",
                                        "cert_id": 9,
                                        "cert_tenant_id": {},
                                        "ownership_state": "verified",
                                        "target": {{
                                            "kind": "replica_pool",
                                            "service_id": "{}",
                                            "tenant_id": {},
                                            "network_id": 1,
                                            "balancing_policy": "least_in_flight",
                                            "scale_from_zero": true,
                                            "drain_timeout_ms": 5000,
                                            "hold_timeout_ms": {hold_ms},
                                            "max_held": {max_held},
                                            "replicas": {replicas_json}
                                        }}
                                    }}"#,
                                    st.host,
                                    st.tenant_id,
                                    st.tenant_id,
                                    st.service_id,
                                    st.tenant_id,
                                );
                                let resp = Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap();
                                return Ok::<_, Infallible>(resp);
                            }

                            if path == "/v1/internal/ingress/wakeup" {
                                let raw = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                st.wake_bodies
                                    .lock()
                                    .unwrap()
                                    .push(String::from_utf8_lossy(&raw).into_owned());

                                let ver = if st.woken.load(Ordering::Acquire) {
                                    2u64
                                } else {
                                    1u64
                                };
                                let body = format!(
                                    r#"{{"directory_epoch":"0123456789abcdef","directory_version":{ver}}}"#
                                );
                                let resp = Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap();
                                return Ok(resp);
                            }

                            if path == "/v1/internal/ingress/version" {
                                let after =
                                    query_param_u64(req.uri().query(), "after").unwrap_or(0);
                                let timeout_ms = query_param_u64(req.uri().query(), "timeout_ms")
                                    .unwrap_or(5_000);
                                let deadline =
                                    tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
                                let ver = loop {
                                    let ver = if st.woken.load(Ordering::Acquire) {
                                        2u64
                                    } else {
                                        1u64
                                    };
                                    if ver > after
                                        || *conn_shutdown_rx.borrow()
                                        || tokio::time::Instant::now() >= deadline
                                    {
                                        break ver;
                                    }
                                    match tokio::time::timeout_at(deadline, release_rx.changed())
                                        .await
                                    {
                                        Ok(Ok(())) => {}
                                        Ok(Err(_)) | Err(_) => {
                                            break if st.woken.load(Ordering::Acquire) {
                                                2u64
                                            } else {
                                                1u64
                                            };
                                        }
                                    }
                                };
                                let body = format!(
                                    r#"{{"directory_epoch":"0123456789abcdef","directory_version":{ver}}}"#
                                );
                                let resp = Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap();
                                return Ok(resp);
                            }

                            let resp = Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::from_static(b"not found")))
                                .unwrap();
                            Ok(resp)
                        }
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        Ok(Self {
            addr,
            state,
            wake_release_tx,
            shutdown_tx,
        })
    }

    fn release_wake(&self) {
        if self.state.replica_endpoint.is_some() {
            self.state.woken.store(true, Ordering::Release);
        }
        let _ = self.wake_release_tx.send(true);
    }

    fn wake_bodies(&self) -> Vec<String> {
        self.state.wake_bodies.lock().unwrap().clone()
    }
}

#[test]
fn service_router_enforces_api_directory_hold_settings_on_first_cold_requests() {
    run_async(async {
        // Part A: fresh ServiceRouter wired the way `service-router` CLI wires it (standalone
        // ServicePool adopted by ApiIngressDirectory + ApiReplicaWakeup::new) enforces lookup
        // `max_held = 1` and sends lookup `hold_timeout_ms = 15000` with `wait: false` on its very
        // first cold requests, before any replica wakes, and updates settings from the post-wake
        // lookup. Unlike `src/lib.rs` (which calls `ApiReplicaWakeup::attach_coordinator`), Part A
        // keeps a custom `on_refresh` callback only so it can count `refreshes_a`.
        let replica = SimpleReplica::spawn(11).await.expect("spawn replica");
        let host_a = "cli-cap.apps.rvisor.test";
        let api_a = MockHoldApi::spawn(MockHoldApiState {
            host: host_a.to_owned(),
            service_id: "svc-cli-cap".to_owned(),
            tenant_id: 7,
            hold_timeout_ms: 15_000,
            max_held: 1,
            post_wake_hold_timeout_ms: 4_000,
            post_wake_max_held: 3,
            replica_endpoint: Some((replica.job_id, replica.addr)),
            woken: AtomicBool::new(false),
            wake_bodies: Mutex::new(Vec::new()),
        })
        .await
        .expect("spawn mock api A");

        let pool_a = Arc::new(ServicePool::new(
            "svc-cli-cap".into(),
            7,
            0,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        assert_eq!(pool_a.hold_timeout(), None);
        assert_eq!(pool_a.max_held(), None);

        let api_cfg_a = ApiClientConfig::new(api_a.addr);
        let dir_a = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
            api_cfg_a.clone(),
        )));
        dir_a
            .adopt_service_pool(Arc::clone(&pool_a))
            .expect("adopt pool A");
        let api_wakeup_a = Arc::new(ApiReplicaWakeup::new(api_cfg_a, Arc::clone(&dir_a)));
        let wakeup_a: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup_a) as Arc<dyn ReplicaWakeup>;
        let coord_a = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(30),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_a),
        ));
        let refreshes_a = Arc::new(AtomicUsize::new(0));
        attach_counting_watcher_callback(
            api_wakeup_a.watcher(),
            Arc::clone(&pool_a),
            &coord_a,
            Arc::clone(&refreshes_a),
        );

        let mut router_a = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-cli-cap".into(),
                tenant_id: 7,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                service_hosts: Some(Arc::clone(&dir_a) as Arc<dyn IngressDirectory>),
                scale_from_zero: Some((Arc::clone(&coord_a), Arc::clone(&wakeup_a))),
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool_a),
        )
        .expect("start router A");
        let addr_a = router_a.local_addr();

        let first = tokio::spawn(async move { send_h1_get_host(addr_a, host_a, "/first").await });
        wait_until(
            || coord_a.hold_stats().global_held_conns == 1 && !api_a.wake_bodies().is_empty(),
            "first cold request to enter hold and post wakeup",
        )
        .await;
        assert_eq!(pool_a.hold_timeout(), Some(Duration::from_millis(15_000)));
        assert_eq!(pool_a.max_held(), Some(1));
        let bodies_a = api_a.wake_bodies();
        assert_eq!(bodies_a.len(), 1);
        assert!(
            bodies_a[0].contains("\"timeout_ms\":15000")
                && bodies_a[0].contains("\"queued\":1")
                && bodies_a[0].contains("\"wait\":false"),
            "expected timeout_ms=15000, queued=1, wait=false from lookup, got {}",
            bodies_a[0]
        );

        // Second concurrent cold request is rejected immediately by lookup max_held = 1
        // (despite edge default max_held_connections_per_service = 8).
        let (second_status, _) = send_h1_get_host(addr_a, host_a, "/second").await;
        assert_eq!(second_status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(coord_a.hold_stats().global_held_conns, 1);

        // Wait for the initial inline refresh to complete before releasing wake so the
        // post-release count proves a watcher refresh ran after `release_wake()`.
        wait_until(
            || refreshes_a.load(Ordering::Acquire) >= 1,
            "initial inline refresh A to finish",
        )
        .await;
        let refreshes_before_release = refreshes_a.load(Ordering::Acquire);

        // Release wake (version 1 -> 2, replica becomes ready); watcher refreshes directory,
        // reconciling post-wake hold settings and replica onto the adopted `pool_a` in place,
        // and the callback notifies `coord_a`.
        api_a.release_wake();
        let (first_status, first_body) = first.await.unwrap();
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(first_body.as_ref(), b"ok");
        wait_until(
            || refreshes_a.load(Ordering::Acquire) > refreshes_before_release,
            "post-release watcher refresh A to finish",
        )
        .await;
        assert_eq!(pool_a.hold_timeout(), Some(Duration::from_millis(4_000)));
        assert_eq!(pool_a.max_held(), Some(3));

        let sig_a = wait_router_idle(&router_a, &coord_a).await;
        assert_hold_invariant(&sig_a);
        assert_eq!(sig_a.held_total, 2);
        assert_eq!(sig_a.held_served, 1);
        assert_eq!(sig_a.held_rejected, 1);
        assert_eq!(sig_a.held_timed_out, 0);

        api_wakeup_a.watcher().stop();
        let _ = router_a
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // Part B: fresh ServiceRouter wired identically to `service-router` CLI in `src/lib.rs`
        // (`adopt_service_pool` + `ApiReplicaWakeup::new` + `attach_coordinator`) enforces lookup
        // `hold_timeout_ms = 500` on its very first cold request (well before the 30 s default).
        let host_b = "cli-timeout.apps.rvisor.test";
        let api_b = MockHoldApi::spawn(MockHoldApiState {
            host: host_b.to_owned(),
            service_id: "svc-cli-timeout".to_owned(),
            tenant_id: 8,
            hold_timeout_ms: 500,
            max_held: 2,
            post_wake_hold_timeout_ms: 500,
            post_wake_max_held: 2,
            replica_endpoint: None,
            woken: AtomicBool::new(false),
            wake_bodies: Mutex::new(Vec::new()),
        })
        .await
        .expect("spawn mock api B");

        let pool_b = Arc::new(ServicePool::new(
            "svc-cli-timeout".into(),
            8,
            0,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        assert_eq!(pool_b.hold_timeout(), None);
        assert_eq!(pool_b.max_held(), None);

        let api_cfg_b = ApiClientConfig::new(api_b.addr);
        let dir_b = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
            api_cfg_b.clone(),
        )));
        dir_b
            .adopt_service_pool(Arc::clone(&pool_b))
            .expect("adopt pool B");
        let api_wakeup_b = Arc::new(ApiReplicaWakeup::new(api_cfg_b, Arc::clone(&dir_b)));
        let wakeup_b: Arc<dyn ReplicaWakeup> = Arc::clone(&api_wakeup_b) as Arc<dyn ReplicaWakeup>;
        let coord_b = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(30),
                max_held_connections_per_service: 8,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_b),
        ));
        api_wakeup_b.attach_coordinator(Arc::clone(&coord_b));

        let mut router_b = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-cli-timeout".into(),
                tenant_id: 8,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                service_hosts: Some(Arc::clone(&dir_b) as Arc<dyn IngressDirectory>),
                scale_from_zero: Some((Arc::clone(&coord_b), Arc::clone(&wakeup_b))),
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool_b),
        )
        .expect("start router B");
        let addr_b = router_b.local_addr();

        let t0 = Instant::now();
        let (status_b, _) = send_h1_get_host(addr_b, host_b, "/timeout").await;
        let elapsed_b = t0.elapsed();
        assert_eq!(status_b, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            elapsed_b >= Duration::from_millis(400),
            "expected 503 to wait near 500ms (not zero deadline), elapsed={elapsed_b:?}"
        );
        assert!(
            elapsed_b < Duration::from_secs(5),
            "expected 503 well before 30s edge default, elapsed={elapsed_b:?}"
        );
        assert_eq!(pool_b.hold_timeout(), Some(Duration::from_millis(500)));
        assert_eq!(pool_b.max_held(), Some(2));

        wait_until(
            || !api_b.wake_bodies().is_empty(),
            "wakeup POST for router B to arrive",
        )
        .await;
        let bodies_b = api_b.wake_bodies();
        assert!(
            bodies_b[0].contains("\"timeout_ms\":500") && bodies_b[0].contains("\"wait\":false"),
            "expected timeout_ms=500 and wait=false from lookup, got {}",
            bodies_b[0]
        );

        let sig_b = wait_router_idle(&router_b, &coord_b).await;
        assert_hold_invariant(&sig_b);
        assert_eq!(sig_b.held_total, 1);
        assert_eq!(sig_b.held_timed_out, 1);

        api_wakeup_b.watcher().stop();
        let _ = router_b
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}
