#![forbid(unsafe_code)]

//! Integration tests verifying that open WebSockets (`101 Switching Protocols`) through
//! `ServiceRouter` are immediately closed when `HashedServiceAuth` revokes the token,
//! flips `auth_required` from `false` to `true`, or expires past `deny_after`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::client::conn::http1 as h1_client;
use hyper::server::conn::http1 as h1_server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rvisor_infra_edge::proxy_tier::{BalancingPolicy, ServicePool};
use rvisor_infra_edge::service_router::{
    HashedServiceAuth, HashedServiceToken, ServiceAuthConfig, ServiceAuthSnapshot, ServiceRouter,
    ServiceRouterConfig, service_token_hash,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const TEST_HOST: &str = "ws-revoke.svc.rvisor.local";

struct WsEchoBackend {
    addr: SocketAddr,
    upstream_closed: Arc<AtomicUsize>,
    upstream_closed_notify: Arc<Notify>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl WsEchoBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ws echo backend");
        let addr = listener.local_addr().expect("backend local_addr");
        let upstream_closed = Arc::new(AtomicUsize::new(0));
        let upstream_closed_notify = Arc::new(Notify::new());
        let closed_c = Arc::clone(&upstream_closed);
        let notify_c = Arc::clone(&upstream_closed_notify);

        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let closed_conn = Arc::clone(&closed_c);
                let notify_conn = Arc::clone(&notify_c);
                tokio::spawn(async move {
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let closed_req = Arc::clone(&closed_conn);
                        let notify_req = Arc::clone(&notify_conn);
                        async move {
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
                                            let mut reply = b"echo:".to_vec();
                                            reply.extend_from_slice(&buf[..n]);
                                            if io.write_all(&reply).await.is_err() {
                                                break;
                                            }
                                            let _ = io.flush().await;
                                        }
                                    }
                                }
                                closed_req.fetch_add(1, Ordering::AcqRel);
                                notify_req.notify_waiters();
                            });

                            let mut resp = Response::new(Full::new(Bytes::new()));
                            *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                            resp.headers_mut()
                                .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                            resp.headers_mut()
                                .insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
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
            upstream_closed,
            upstream_closed_notify,
            accept_task,
        }
    }

    async fn wait_for_upstream_closes(&self, expected: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.upstream_closed_notify.notified();
            if self.upstream_closed.load(Ordering::Acquire) >= expected {
                return;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .expect("timed out waiting for upstream WebSocket EOF");
        }
    }
}

impl Drop for WsEchoBackend {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

struct OpenWs {
    io: TokioIo<hyper::upgrade::Upgraded>,
    conn_task: tokio::task::JoinHandle<()>,
}

impl OpenWs {
    async fn echo(&mut self, msg: &[u8]) -> Vec<u8> {
        self.io.write_all(msg).await.expect("ws write");
        self.io.flush().await.expect("ws flush");
        let mut expected = b"echo:".to_vec();
        expected.extend_from_slice(msg);
        let mut buf = vec![0u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), self.io.read_exact(&mut buf))
            .await
            .expect("ws echo timed out")
            .expect("ws echo read");
        assert_eq!(buf, expected);
        buf
    }

    async fn expect_closed(&mut self, timeout: Duration) {
        let mut buf = [0u8; 64];
        let res = tokio::time::timeout(timeout, self.io.read(&mut buf))
            .await
            .expect("timed out waiting for client WebSocket close");
        match res {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!(
                "expected WebSocket EOF/close, got {n} bytes: {:?}",
                &buf[..n]
            ),
        }
    }
}

impl Drop for OpenWs {
    fn drop(&mut self) {
        self.conn_task.abort();
    }
}

async fn open_ws(addr: SocketAddr, bearer: Option<&str>) -> OpenWs {
    let stream = TcpStream::connect(addr).await.expect("connect router");
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = h1_client::handshake(TokioIo::new(stream))
        .await
        .expect("h1 handshake");
    let conn_task = tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    sender.ready().await.expect("sender ready");

    let mut req = Request::builder()
        .uri("/ws")
        .header(header::HOST, TEST_HOST)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket");
    if let Some(tok) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let mut resp = sender
        .send_request(req.body(Full::new(Bytes::new())).unwrap())
        .await
        .expect("send ws upgrade");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    let upgraded = hyper::upgrade::on(&mut resp).await.expect("client upgrade");
    OpenWs {
        io: TokioIo::new(upgraded),
        conn_task,
    }
}

fn hashed_token(token_id: &str, token: &str, salt: [u8; 16]) -> HashedServiceToken {
    HashedServiceToken {
        token_id: token_id.to_owned(),
        salt,
        hash: service_token_hash(&salt, token.as_bytes()),
    }
}

async fn wait_for_in_flight(router: &ServiceRouter, expected: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if router.signals().in_flight_requests == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for in_flight_requests == {expected}, got {}",
            router.signals().in_flight_requests
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn start_router(backend_addr: SocketAddr, auth: Arc<HashedServiceAuth>) -> ServiceRouter {
    let pool = Arc::new(ServicePool::new(
        "ws-revoke-test".to_owned(),
        42,
        1,
        BalancingPolicy::RoundRobin,
        false,
    ));
    pool.add_replica(rvisor_protocol::JobId::new(1, 1), backend_addr);
    ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "ws-revoke-test".to_owned(),
            tenant_id: 42,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 1,
            auth: ServiceAuthConfig::HashedTokens(auth),
            ..ServiceRouterConfig::default()
        },
        pool,
    )
    .expect("start ServiceRouter")
}

#[test]
fn websocket_survives_refresh_and_closes_immediately_on_token_revocation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut router = rt.block_on(async {
        let backend = WsEchoBackend::start().await;
        let auth = Arc::new(HashedServiceAuth::new());

        let tok_a = "rvst_tokaaaaaaaaaaaaaaaaaaaaa.secret-a";
        let tok_b = "rvst_tokbbbbbbbbbbbbbbbbbbbbb.secret-b";
        let entry_a = hashed_token("tokaaaaaaaaaaaaaaaaaaaaa", tok_a, [1u8; 16]);
        let entry_b = hashed_token("tokbbbbbbbbbbbbbbbbbbbbb", tok_b, [2u8; 16]);

        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: vec![entry_a.clone(), entry_b.clone()],
            fetched_at: Instant::now(),
            max_age: Duration::from_millis(250),
        });

        let router = start_router(backend.addr, Arc::clone(&auth));
        let addr = router.local_addr();

        // Open two WebSockets with different tokens.
        let mut ws_a = open_ws(addr, Some(tok_a)).await;
        let mut ws_b = open_ws(addr, Some(tok_b)).await;
        ws_a.echo(b"hello-a-1").await;
        ws_b.echo(b"hello-b-1").await;
        wait_for_in_flight(&router, 2, Duration::from_secs(2)).await;

        // Refresh snapshot extending deny_after while keeping both tokens; wait past the
        // original 250ms max_age to prove the watcher adopted the extended deadline.
        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: vec![entry_a.clone(), entry_b.clone()],
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(30),
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        ws_a.echo(b"hello-a-after-refresh").await;
        ws_b.echo(b"hello-b-after-refresh").await;
        assert_eq!(router.signals().in_flight_requests, 2);

        // Revoke tok_a only; tok_b remains valid.
        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: vec![entry_b.clone()],
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(30),
        });

        // ws_a must close immediately on both client and upstream, dropping in_flight to 1.
        ws_a.expect_closed(Duration::from_secs(1)).await;
        backend
            .wait_for_upstream_closes(1, Duration::from_secs(1))
            .await;
        wait_for_in_flight(&router, 1, Duration::from_secs(1)).await;

        // ws_b (non-revoked token) must remain open and keep exchanging frames cleanly.
        ws_b.echo(b"hello-b-still-alive").await;

        // Now revoke tok_b as well; ws_b closes and in_flight drops to 0.
        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: Vec::new(),
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(30),
        });
        ws_b.expect_closed(Duration::from_secs(1)).await;
        backend
            .wait_for_upstream_closes(2, Duration::from_secs(1))
            .await;
        wait_for_in_flight(&router, 0, Duration::from_secs(1)).await;

        router
    });
    router.drain_and_shutdown(Duration::from_secs(2));
}

#[test]
fn websocket_admitted_public_closes_immediately_when_auth_required_flips_true() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut router = rt.block_on(async {
        let backend = WsEchoBackend::start().await;
        let auth = Arc::new(HashedServiceAuth::new());

        auth.install(ServiceAuthSnapshot {
            auth_required: false,
            tokens: Vec::new(),
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(30),
        });

        let router = start_router(backend.addr, Arc::clone(&auth));
        let mut ws = open_ws(router.local_addr(), None).await;
        ws.echo(b"public-ping").await;
        wait_for_in_flight(&router, 1, Duration::from_secs(2)).await;

        // Flip auth_required -> true.
        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: Vec::new(),
            fetched_at: Instant::now(),
            max_age: Duration::from_secs(30),
        });

        ws.expect_closed(Duration::from_secs(1)).await;
        backend
            .wait_for_upstream_closes(1, Duration::from_secs(1))
            .await;
        wait_for_in_flight(&router, 0, Duration::from_secs(1)).await;

        router
    });
    router.drain_and_shutdown(Duration::from_secs(2));
}

#[test]
fn websocket_closes_when_auth_snapshot_expires_past_deny_after() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut router = rt.block_on(async {
        let backend = WsEchoBackend::start().await;
        let auth = Arc::new(HashedServiceAuth::new());

        let tok = "rvst_tokexpiring0000000000000.secret-exp";
        let entry = hashed_token("tokexpiring0000000000000", tok, [3u8; 16]);

        auth.install(ServiceAuthSnapshot {
            auth_required: true,
            tokens: vec![entry],
            fetched_at: Instant::now(),
            max_age: Duration::from_millis(150),
        });

        let router = start_router(backend.addr, Arc::clone(&auth));
        let mut ws = open_ws(router.local_addr(), Some(tok)).await;
        ws.echo(b"before-expiry").await;
        wait_for_in_flight(&router, 1, Duration::from_secs(2)).await;

        // Do not refresh; once 150ms max_age elapses, the WebSocket must close.
        ws.expect_closed(Duration::from_secs(2)).await;
        backend
            .wait_for_upstream_closes(1, Duration::from_secs(2))
            .await;
        wait_for_in_flight(&router, 0, Duration::from_secs(2)).await;

        router
    });
    router.drain_and_shutdown(Duration::from_secs(2));
}
