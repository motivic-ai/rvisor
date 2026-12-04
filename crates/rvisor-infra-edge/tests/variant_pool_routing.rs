#![forbid(unsafe_code)]

//! E2E integration tests for Issue #2900: declarative multi-variant pool routing in
//! `ServiceRouter` (`HeaderExact`, `HeaderDispatch`, `PathPrefix` with stripping, auth-first
//! gating, independent per-variant scale-from-zero, live hot-reconfiguration + replica drain,
//! and WebSocket upgrade forwarding).

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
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
    ServiceAuthConfig, ServiceRouter, ServiceRouterConfig, VariantRoutingConfig, VariantRule,
};
use rvisor_protocol::JobId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

fn run_async<F: Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

struct StubBackend {
    addr: SocketAddr,
    tcp_accepts: Arc<AtomicUsize>,
    seen_uris: Arc<Mutex<Vec<String>>>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl StubBackend {
    async fn start(label: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub backend");
        let addr = listener.local_addr().expect("backend local_addr");
        let tcp_accepts = Arc::new(AtomicUsize::new(0));
        let seen_uris = Arc::new(Mutex::new(Vec::new()));
        let accepts_c = Arc::clone(&tcp_accepts);
        let uris_c = Arc::clone(&seen_uris);

        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                accepts_c.fetch_add(1, Ordering::AcqRel);
                let uris_conn = Arc::clone(&uris_c);
                tokio::spawn(async move {
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let uris_req = Arc::clone(&uris_conn);
                        async move {
                            let uri_str = req.uri().to_string();
                            uris_req.lock().unwrap().push(uri_str.clone());

                            let is_ws = req
                                .headers()
                                .get(header::UPGRADE)
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

                            if is_ws {
                                let upgrade = hyper::upgrade::on(&mut req);
                                tokio::spawn(async move {
                                    let Ok(upgraded) = upgrade.await else {
                                        return;
                                    };
                                    let mut io = TokioIo::new(upgraded);
                                    let mut buf = [0u8; 1024];
                                    loop {
                                        match io.read(&mut buf).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                let mut reply = format!("{label}:").into_bytes();
                                                reply.extend_from_slice(&buf[..n]);
                                                if io.write_all(&reply).await.is_err() {
                                                    break;
                                                }
                                                let _ = io.flush().await;
                                            }
                                        }
                                    }
                                });
                                let mut resp = Response::new(Full::new(Bytes::new()));
                                *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                                resp.headers_mut()
                                    .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                                resp.headers_mut().insert(
                                    header::CONNECTION,
                                    HeaderValue::from_static("Upgrade"),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            let body = format!("{label}|{uri_str}");
                            let resp = Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "text/plain")
                                .body(Full::new(Bytes::from(body)))
                                .unwrap();
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = h1_server::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });

        Self {
            addr,
            tcp_accepts,
            seen_uris,
            accept_task,
        }
    }

    fn tcp_accepts(&self) -> usize {
        self.tcp_accepts.load(Ordering::Acquire)
    }

    fn last_uri(&self) -> Option<String> {
        self.seen_uris.lock().unwrap().last().cloned()
    }
}

impl Drop for StubBackend {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

async fn send_h1(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let stream = TcpStream::connect(addr).await.expect("connect router");
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, "llm.apps.rvisor.test")
        .body(Full::new(Bytes::new()))
        .unwrap();
    for &(k, v) in headers {
        req.headers_mut().append(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }

    let resp = tokio::time::timeout(Duration::from_secs(5), sender.send_request(req))
        .await
        .expect("request timeout")
        .expect("send request");
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

struct RecordingWakeup {
    woken: Arc<Mutex<Vec<String>>>,
    notify: Arc<Notify>,
}

impl RecordingWakeup {
    fn new() -> Self {
        Self {
            woken: Arc::new(Mutex::new(Vec::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    fn woken_services(&self) -> Vec<String> {
        self.woken.lock().unwrap().clone()
    }
}

impl ReplicaWakeup for RecordingWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.woken.lock().unwrap().push(service_id.to_owned());
        self.notify.notify_waiters();
        Ok(())
    }
}

fn make_pool(service_id: &str, tenant_id: u64, sfz: bool) -> Arc<ServicePool> {
    Arc::new(ServicePool::new(
        service_id.to_owned(),
        tenant_id,
        BalancingPolicy::RoundRobin,
        sfz,
    ))
}

#[test]
fn header_dispatch_and_header_exact_routing() {
    run_async(async {
        let b_llama = StubBackend::start("llama").await;
        let b_qwen = StubBackend::start("qwen").await;
        let b_fallback = StubBackend::start("fallback").await;

        let primary = make_pool("svc-llm", 42, false);
        let p_llama = make_pool("svc-llm--llama-70b", 42, false);
        p_llama.add_replica(JobId::new(1, 1), b_llama.addr);
        let p_qwen = make_pool("svc-llm--qwen-32b", 42, false);
        p_qwen.add_replica(JobId::new(1, 2), b_qwen.addr);
        let p_fallback = make_pool("svc-llm--fallback", 42, false);
        p_fallback.add_replica(JobId::new(1, 3), b_fallback.addr);

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::HeaderExact {
                header_name: "X-Model".to_owned(),
                value: "qwen-32b".to_owned(),
                variant: "qwen-32b".to_owned(),
            })
            .with_rule(VariantRule::HeaderDispatch {
                header_name: "X-Rvisor-Variant".to_owned(),
            })
            .with_variant("llama-70b", p_llama)
            .with_variant("qwen-32b", p_qwen)
            .with_variant("fallback", p_fallback)
            .with_default_variant("fallback");

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 42,
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        // HeaderExact routes to qwen-32b.
        let (st, body) = send_h1(addr, "/v1/chat", &[("X-Model", "qwen-32b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/v1/chat");

        // HeaderDispatch routes to llama-70b.
        let (st, body) = send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "llama-70b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/v1/chat");

        // Unknown variant via HeaderDispatch fails closed with 404 (does NOT hit fallback).
        let (st, _) = send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "ghost")]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Duplicate HeaderDispatch fails closed with 400.
        let (st, _) = send_h1(
            addr,
            "/v1/chat",
            &[
                ("X-Rvisor-Variant", "llama-70b"),
                ("X-Rvisor-Variant", "qwen-32b"),
            ],
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Absent headers route to default_variant ("fallback").
        let (st, body) = send_h1(addr, "/v1/health", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "fallback|/v1/health");

        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}

#[test]
fn path_prefix_routing_strip_boundary_query_and_double_slash() {
    run_async(async {
        let b_llama = StubBackend::start("llama").await;
        let b_raw = StubBackend::start("raw").await;

        let primary = make_pool("svc-llm", 7, false);
        let p_llama = make_pool("svc-llm--llama-70b", 7, false);
        p_llama.add_replica(JobId::new(1, 10), b_llama.addr);
        let p_raw = make_pool("svc-llm--raw", 7, false);
        p_raw.add_replica(JobId::new(1, 11), b_raw.addr);

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::PathPrefix {
                prefix: "/llama-70b".to_owned(),
                strip_prefix: true,
                variant: "llama-70b".to_owned(),
            })
            .with_rule(VariantRule::PathPrefix {
                prefix: "/raw".to_owned(),
                strip_prefix: false,
                variant: "raw".to_owned(),
            })
            .with_variant("llama-70b", p_llama)
            .with_variant("raw", p_raw);

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 7,
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        // Stripped prefix + preserved query string.
        let (st, body) = send_h1(addr, "/llama-70b/v1/chat?stream=true", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/v1/chat?stream=true");

        // Exact prefix -> "/".
        let (st, body) = send_h1(addr, "/llama-70b", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/");

        // Exact prefix + query -> "/?foo=bar".
        let (st, body) = send_h1(addr, "/llama-70b?foo=bar", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/?foo=bar");

        // Segment boundary safety: /llama-70b2 MUST NOT match /llama-70b.
        let (st, _) = send_h1(addr, "/llama-70b2/v1/chat", &[]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Scheme-relative double-slash after prefix MUST be rejected with 400.
        let (st, _) = send_h1(addr, "/llama-70b//evil.com/x", &[]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // strip_prefix == false keeps the original URI intact.
        let (st, body) = send_h1(addr, "/raw/v1/models?all=1", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "raw|/raw/v1/models?all=1");

        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}

#[test]
fn auth_gate_runs_before_variant_selection_and_scale_from_zero() {
    run_async(async {
        let wakeup = Arc::new(RecordingWakeup::new());
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_millis(500),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let primary = make_pool("svc-llm", 9, true);
        let p_llama = make_pool("svc-llm--llama-70b", 9, true); // 0 replicas!

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::HeaderDispatch {
                header_name: "X-Rvisor-Variant".to_owned(),
            })
            .with_variant("llama-70b", p_llama);

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 9,
            auth: ServiceAuthConfig::BearerTokens(vec![b"secret-tok".to_vec()]),
            scale_from_zero: Some((coord, Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>)),
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        // Unauthenticated requests for both valid and unknown variants MUST return 401
        // and NEVER wake any pool or leak variant existence.
        let (st1, _) = send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "llama-70b")]).await;
        let (st2, _) = send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "no-such-model")]).await;
        assert_eq!(st1, StatusCode::UNAUTHORIZED);
        assert_eq!(st2, StatusCode::UNAUTHORIZED);
        assert!(
            wakeup.woken_services().is_empty(),
            "unauthenticated probes must never trigger scale-from-zero"
        );
        assert_eq!(router.signals().rejected_auth, 2);

        // Authenticated request for unknown variant returns 404 (and still does not wake).
        let (st3, _) = send_h1(
            addr,
            "/v1/chat",
            &[
                ("Authorization", "Bearer secret-tok"),
                ("X-Rvisor-Variant", "no-such-model"),
            ],
        )
        .await;
        assert_eq!(st3, StatusCode::NOT_FOUND);
        assert!(wakeup.woken_services().is_empty());

        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}

#[test]
fn independent_per_variant_scale_from_zero_and_signals() {
    run_async(async {
        let b_qwen = StubBackend::start("qwen").await;
        let b_llama = StubBackend::start("llama").await;

        let wakeup = Arc::new(RecordingWakeup::new());
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(3),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let primary = make_pool("svc-llm", 11, true);
        let p_qwen = make_pool("svc-llm--qwen-32b", 11, true);
        p_qwen.add_replica(JobId::new(1, 20), b_qwen.addr);
        let p_llama = make_pool("svc-llm--llama-70b", 11, true); // 0 replicas initially

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::HeaderDispatch {
                header_name: "X-Rvisor-Variant".to_owned(),
            })
            .with_variant("qwen-32b", Arc::clone(&p_qwen))
            .with_variant("llama-70b", Arc::clone(&p_llama));

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 11,
            scale_from_zero: Some((
                Arc::clone(&coord),
                Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
            )),
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        // Warm variant qwen-32b serves 200 OK immediately with zero wakeups.
        let (st, body) = send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "qwen-32b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/v1/chat");
        assert!(wakeup.woken_services().is_empty());

        // Cold variant llama-70b holds request, wakes ONLY svc-llm--llama-70b.
        let mut wake_notified = std::pin::pin!(wakeup.notify.notified());
        wake_notified.as_mut().enable();
        let llama_req = tokio::spawn(async move {
            send_h1(addr, "/v1/chat", &[("X-Rvisor-Variant", "llama-70b")]).await
        });

        if wakeup.woken_services().is_empty() {
            tokio::time::timeout(Duration::from_secs(2), wake_notified)
                .await
                .expect("llama-70b wakeup should fire");
        }
        assert_eq!(
            wakeup.woken_services(),
            vec!["svc-llm--llama-70b".to_owned()]
        );

        // Verify per-variant held_requests while held.
        let llama_sig = router.variant_signals("llama-70b").expect("llama signals");
        assert_eq!(llama_sig.held_requests, 1);
        assert_eq!(llama_sig.ready_replicas, 0);

        // Bring llama-70b replica online and notify coordinator.
        p_llama.add_replica(JobId::new(1, 21), b_llama.addr);
        coord.notify_replica_ready("svc-llm--llama-70b");

        let (st, body) = llama_req.await.expect("join llama req");
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/v1/chat");

        // Verify sorted all_variant_signals() and aggregated router signals().
        let all = router.all_variant_signals();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].variant, "llama-70b");
        assert_eq!(all[0].service_id, "svc-llm--llama-70b");
        assert_eq!(all[0].ready_replicas, 1);
        assert_eq!(all[0].held_requests, 0);
        assert_eq!(all[0].total_requests, 1);

        assert_eq!(all[1].variant, "qwen-32b");
        assert_eq!(all[1].service_id, "svc-llm--qwen-32b");
        assert_eq!(all[1].ready_replicas, 1);
        assert_eq!(all[1].total_requests, 1);

        let agg = router.signals();
        assert_eq!(agg.ready_replicas, 2);
        assert_eq!(agg.total_requests, 2);

        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}

#[test]
fn hot_reconfiguration_and_per_variant_replica_drain_without_disturbing_healthy_variants() {
    run_async(async {
        let b_llama = StubBackend::start("llama").await;
        let b_qwen = StubBackend::start("qwen").await;
        let b_mistral = StubBackend::start("mistral").await;

        let primary = make_pool("svc-llm", 21, false);
        let p_llama = make_pool("svc-llm--llama-70b", 21, false);
        let llama_job = JobId::new(1, 30);
        p_llama.add_replica(llama_job, b_llama.addr);

        let p_qwen = make_pool("svc-llm--qwen-32b", 21, false);
        p_qwen.add_replica(JobId::new(1, 31), b_qwen.addr);

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::HeaderDispatch {
                header_name: "X-Rvisor-Variant".to_owned(),
            })
            .with_variant("llama-70b", Arc::clone(&p_llama))
            .with_variant("qwen-32b", Arc::clone(&p_qwen));

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 21,
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        // Warm both variants' upstream pooled keep-alive connections.
        let (st, body) = send_h1(addr, "/ping", &[("X-Rvisor-Variant", "qwen-32b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/ping");
        let (st, body) = send_h1(addr, "/ping", &[("X-Rvisor-Variant", "llama-70b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "llama|/ping");

        // Second request to qwen-32b should reuse its warm pooled upstream TCP connection
        // (proving llama-70b traffic did NOT evict qwen-32b's upstream pool slot!).
        let accepts_before = b_qwen.tcp_accepts();
        let (st, body) = send_h1(addr, "/ping2", &[("X-Rvisor-Variant", "qwen-32b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/ping2");
        assert_eq!(
            b_qwen.tcp_accepts(),
            accepts_before,
            "llama-70b traffic must not evict qwen-32b's warm pooled upstream connection"
        );

        // Hot-add mistral-7b and reject cross-tenant upsert.
        let bad_tenant_pool = make_pool("svc-evil", 999, false);
        assert!(router.upsert_variant("evil", bad_tenant_pool).is_err());

        let p_mistral = make_pool("svc-llm--mistral-7b", 21, false);
        p_mistral.add_replica(JobId::new(1, 32), b_mistral.addr);
        router
            .upsert_variant("mistral-7b", p_mistral)
            .expect("upsert mistral-7b");

        let (st, body) = send_h1(addr, "/gen", &[("X-Rvisor-Variant", "mistral-7b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "mistral|/gen");

        // Remove mistral-7b -> 404.
        assert!(router.remove_variant("mistral-7b"));
        let (st, _) = send_h1(addr, "/gen", &[("X-Rvisor-Variant", "mistral-7b")]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Drain llama-70b's replica -> removes it from llama-70b pool without disturbing qwen-32b!
        let report = router
            .begin_replica_drain_async(llama_job, Duration::from_secs(1))
            .await;
        assert_eq!(report.replica_id, llama_job);
        assert_eq!(p_llama.eligible_replica_count(), 0);
        assert_eq!(p_qwen.eligible_replica_count(), 1);

        // qwen-32b still serves cleanly on its existing warm connection.
        let (st, body) = send_h1(addr, "/after-drain", &[("X-Rvisor-Variant", "qwen-32b")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/after-drain");
        assert_eq!(
            b_qwen.tcp_accepts(),
            accepts_before,
            "draining llama-70b replica must not evict qwen-32b's warm upstream connection"
        );

        // Hot-update rules to path-prefix routing.
        router
            .set_variant_rules(
                vec![VariantRule::PathPrefix {
                    prefix: "/q".to_owned(),
                    strip_prefix: true,
                    variant: "qwen-32b".to_owned(),
                }],
                None,
            )
            .expect("set_variant_rules");
        let (st, body) = send_h1(addr, "/q/v1/chat", &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "qwen|/v1/chat");

        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}

#[test]
fn websocket_upgrade_through_path_prefix_strip() {
    run_async(async {
        let b_llama = StubBackend::start("llama-ws").await;

        let primary = make_pool("svc-llm", 33, false);
        let p_llama = make_pool("svc-llm--llama-70b", 33, false);
        p_llama.add_replica(JobId::new(1, 40), b_llama.addr);

        let vr = VariantRoutingConfig::new()
            .with_rule(VariantRule::PathPrefix {
                prefix: "/llama-70b".to_owned(),
                strip_prefix: true,
                variant: "llama-70b".to_owned(),
            })
            .with_variant("llama-70b", p_llama);

        let cfg = ServiceRouterConfig {
            service_id: "svc-llm".to_owned(),
            tenant_id: 33,
            ..ServiceRouterConfig::default()
        }
        .with_variant_routing(vr);

        let mut router = ServiceRouter::start(cfg, primary).expect("start router");
        let addr = router.local_addr();

        let stream = TcpStream::connect(addr).await.expect("connect router");
        let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
            .await
            .expect("h1 handshake");
        let conn_task = tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        let req = Request::builder()
            .method("GET")
            .uri("/llama-70b/ws/stream?token=1")
            .header(header::HOST, "llm.apps.rvisor.test")
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .body(Full::new(Bytes::new()))
            .unwrap();

        let mut resp = tokio::time::timeout(Duration::from_secs(5), sender.send_request(req))
            .await
            .expect("ws upgrade timeout")
            .expect("ws upgrade send");
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

        let upgraded = hyper::upgrade::on(&mut resp).await.expect("client upgrade");
        let mut io = TokioIo::new(upgraded);
        io.write_all(b"hello-variant").await.expect("ws write");
        io.flush().await.expect("ws flush");

        let expected = b"llama-ws:hello-variant";
        let mut buf = vec![0u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), io.read_exact(&mut buf))
            .await
            .expect("ws echo timeout")
            .expect("ws echo read");
        assert_eq!(buf, expected);

        // Upstream WebSocket handler MUST have received the stripped path + query string!
        assert_eq!(b_llama.last_uri().as_deref(), Some("/ws/stream?token=1"));

        drop(io);
        conn_task.abort();
        router
            .drain_and_shutdown_async(Duration::from_secs(2))
            .await;
    });
}
