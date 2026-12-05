#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 4 PR 2 (#3163): zero-teardown L7 tunnel
//! preservation across in-place `sb.rollback(snap)`.
//!
//! Exercises `ServiceRouter` + `ApiIngressDirectory` + `MemberPushReceiver` +
//! `ScaleFromZeroCoordinator` + a real loopback HTTP/1.1 keep-alive backend that stamps
//! each accepted TCP connection with the phase (`"before-rollback"` vs `"after-rollback"`)
//! observed at accept time — proving that `ServiceRouter` evicts all stale pre-rollback
//! pooled connections while preserving `ServicePool` membership with zero 0-replica window
//! and zero scale-from-zero wakeups.

use std::convert::Infallible;
use std::future::Future;
use std::io::{self, BufReader};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rvisor_common::http1::{HttpLimits, HttpRequest, HttpResponse, read_response, write_request};
use rvisor_infra_edge::api_client::{
    ApiClientConfig, ApiIngressDirectory, ApiIngressDirectoryConfig, AutoResumeTarget,
    INGRESS_ROLLBACK_PATH, MemberPushReceiver, MemberPushReceiverConfig,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    WakeDemand, WakeupError,
};
use rvisor_infra_edge::service_router::{ServiceAuthConfig, ServiceRouter, ServiceRouterConfig};
use rvisor_protocol::JobId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const TENANT_ID: u64 = 42;
const PUSH_TOKEN: &str = "rvrt_rollback_push_secret_98765";

fn run_async<F: Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

#[derive(Default)]
struct CountingWakeup {
    calls: AtomicUsize,
}

impl ReplicaWakeup for CountingWakeup {
    fn ensure_replica(&self, _service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// Loopback HTTP/1.1 keep-alive backend that captures `phase_at_accept` when each TCP
/// connection is accepted. If `ServiceRouter` ever reused a stale pre-rollback keep-alive
/// socket after rollback, the response would still return `"before-rollback"`.
struct PhasedBackend {
    addr: SocketAddr,
    after_rollback: Arc<AtomicBool>,
    accepted_conns: Arc<AtomicUsize>,
    requests_served: Arc<AtomicUsize>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for PhasedBackend {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl PhasedBackend {
    async fn spawn() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let after_rollback = Arc::new(AtomicBool::new(false));
        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let requests_served = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let phase_bg = Arc::clone(&after_rollback);
        let conns_bg = Arc::clone(&accepted_conns);
        let reqs_bg = Arc::clone(&requests_served);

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
                conns_bg.fetch_add(1, Ordering::AcqRel);
                let phase_at_accept: &'static str = if phase_bg.load(Ordering::Acquire) {
                    "after-rollback"
                } else {
                    "before-rollback"
                };
                let reqs_conn = Arc::clone(&reqs_bg);
                tokio::spawn(async move {
                    let svc = service_fn(move |_req: Request<Incoming>| {
                        let reqs = Arc::clone(&reqs_conn);
                        async move {
                            reqs.fetch_add(1, Ordering::AcqRel);
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                                phase_at_accept.as_bytes(),
                            ))))
                        }
                    });
                    let _ = h1_server::Builder::new()
                        .keep_alive(true)
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        Ok(Self {
            addr,
            after_rollback,
            accepted_conns,
            requests_served,
            shutdown_tx,
        })
    }

    fn enter_post_rollback_phase(&self) {
        self.after_rollback.store(true, Ordering::Release);
    }

    fn accepted_conns(&self) -> usize {
        self.accepted_conns.load(Ordering::Acquire)
    }

    fn requests_served(&self) -> usize {
        self.requests_served.load(Ordering::Acquire)
    }
}

async fn send_router_get(router_addr: SocketAddr, host: &str, path: &str) -> (StatusCode, String) {
    let stream = TcpStream::connect(router_addr)
        .await
        .expect("connect to ServiceRouter");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 client handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.expect("send_request");
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn send_push_request(addr: SocketAddr, bearer: Option<&str>, body: &str) -> HttpResponse {
    let mut stream = StdTcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    let mut req = HttpRequest::new("POST", INGRESS_ROLLBACK_PATH);
    req.headers
        .push(("Host".to_owned(), "127.0.0.1".to_owned()));
    req.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    if let Some(tok) = bearer {
        req.headers
            .push(("Authorization".to_owned(), format!("Bearer {tok}")));
    }
    req.body = body.as_bytes().to_vec();
    write_request(&mut stream, &req).unwrap();
    let mut reader = BufReader::new(&mut stream);
    read_response(&mut reader, &HttpLimits::default()).unwrap()
}

#[test]
fn l7_tunnel_preserves_pool_and_evicts_stale_keepalive_connections_on_rollback() {
    run_async(async {
        let service_id = "tunnel-rollback-e2e";
        let host = "rollback-e2e.apps.rvisor.test";
        let job_id = JobId::new(1, 801);
        let wrong_job_id = JobId::new(1, 802);

        let backend = PhasedBackend::spawn().await.expect("spawn phased backend");

        let dir = Arc::new(ApiIngressDirectory::new(ApiIngressDirectoryConfig::new(
            ApiClientConfig::new("127.0.0.1:9".parse().unwrap()),
        )));
        let pool = Arc::new(ServicePool::new(
            service_id.to_owned(),
            TENANT_ID,
            BalancingPolicy::RoundRobin,
            true,
        ));
        pool.add_replica(job_id, backend.addr);
        dir.adopt_service_pool(Arc::clone(&pool))
            .expect("adopt pool");
        dir.register_auto_resume_target(
            service_id,
            AutoResumeTarget {
                job_id,
                tenant_id: TENANT_ID,
            },
        );

        let wakeup = Arc::new(CountingWakeup::default());
        let wakeup_dyn: Arc<dyn ReplicaWakeup> = Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>;
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig::default(),
            Arc::clone(&wakeup_dyn),
        ));

        let mut push_rx = MemberPushReceiver::start(
            MemberPushReceiverConfig::new("127.0.0.1:0".parse().unwrap())
                .with_bearer_token(PUSH_TOKEN),
            Arc::clone(&dir),
        )
        .expect("start MemberPushReceiver");
        let push_addr = push_rx.local_addr();

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: service_id.to_owned(),
                tenant_id: TENANT_ID,
                worker_threads: 2,
                auth: ServiceAuthConfig::Public,
                known_hosts: vec![host.to_owned()],
                scale_from_zero: Some((Arc::clone(&coord), wakeup_dyn)),
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool),
        )
        .expect("start ServiceRouter");
        let router_addr = router.local_addr();

        // 1. Pre-rollback: 3 sequential requests all reuse 1 pooled keep-alive TCP connection.
        for i in 0..3 {
            let (status, body) = send_router_get(router_addr, host, &format!("/pre/{i}")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, "before-rollback");
        }
        assert_eq!(backend.requests_served(), 3);
        assert_eq!(
            backend.accepted_conns(),
            1,
            "expected HTTP/1.1 keep-alive connection reuse before rollback"
        );
        assert_eq!(pool.eligible_replica_count(), 1);
        assert_eq!(wakeup.calls.load(Ordering::Acquire), 0);

        // 2. Rejected rollback pushes (401 / 403 / 404) must fail closed without evicting the warm connection.
        let valid_body = format!(
            r#"{{"service_id":"{service_id}","job_id":"{job_id}","tenant_id":{TENANT_ID}}}"#
        );
        let wrong_tenant =
            format!(r#"{{"service_id":"{service_id}","job_id":"{job_id}","tenant_id":999}}"#);
        let wrong_job = format!(
            r#"{{"service_id":"{service_id}","job_id":"{wrong_job_id}","tenant_id":{TENANT_ID}}}"#
        );
        let unknown_svc = format!(
            r#"{{"service_id":"unknown-svc","job_id":"{job_id}","tenant_id":{TENANT_ID}}}"#
        );

        assert_eq!(send_push_request(push_addr, None, &valid_body).status, 401);
        assert_eq!(
            send_push_request(push_addr, Some("rvrt_wrong"), &valid_body).status,
            401
        );
        assert_eq!(
            send_push_request(push_addr, Some(PUSH_TOKEN), &wrong_tenant).status,
            403
        );
        assert_eq!(
            send_push_request(push_addr, Some(PUSH_TOKEN), &wrong_job).status,
            403
        );
        assert_eq!(
            send_push_request(push_addr, Some(PUSH_TOKEN), &unknown_svc).status,
            404
        );

        // Warm connection is still intact after rejected pushes!
        let (status, body) = send_router_get(router_addr, host, "/still-warm").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "before-rollback");
        assert_eq!(backend.accepted_conns(), 1);

        // 3. Flip backend to post-rollback phase and deliver authenticated rollback push.
        backend.enter_post_rollback_phase();
        let rb_resp = send_push_request(push_addr, Some(PUSH_TOKEN), &valid_body);
        assert_eq!(rb_resp.status, 200);
        let rb_body = std::str::from_utf8(&rb_resp.body).unwrap();
        assert!(rb_body.contains(r#""reset":true"#), "body={rb_body}");
        assert!(rb_body.contains(r#""reset_gen":1"#), "body={rb_body}");

        // Zero teardown: replica remained eligible throughout, auto_resume_target preserved, zero wakeups.
        assert_eq!(pool.eligible_replica_count(), 1);
        assert_eq!(
            dir.auto_resume_target(service_id),
            Some(AutoResumeTarget {
                job_id,
                tenant_id: TENANT_ID,
            })
        );
        assert_eq!(wakeup.calls.load(Ordering::Acquire), 0);

        // 4. First post-rollback request IMMEDIATELY dials a fresh TCP connection and gets "after-rollback".
        let (status, body) = send_router_get(router_addr, host, "/post/0").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "after-rollback");
        assert_eq!(
            backend.accepted_conns(),
            2,
            "first post-rollback request must dial a fresh TCP connection"
        );

        // Subsequent post-rollback requests reuse the fresh keep-alive connection.
        let (status, body) = send_router_get(router_addr, host, "/post/1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "after-rollback");
        assert_eq!(backend.accepted_conns(), 2);
        assert_eq!(pool.eligible_replica_count(), 1);
        assert_eq!(wakeup.calls.load(Ordering::Acquire), 0);

        push_rx.shutdown();
        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}
