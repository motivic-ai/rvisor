//! Implementations of the three Issue #101 proxy-tier architectures running on
//! dedicated single-core (1 worker thread) Tokio runtimes for clean per-core
//! throughput and latency measurement:
//!
//! - Candidate (a): Shared SNI Pass-Through Proxy (balances per connection, PROXY v2, zero TLS termination)
//! - Candidate (b): Shared L7 Proxy terminating TLS 1.3 (local key OR remote loopback TCP signer),
//!   parsing HTTP/2, balancing per request (`LeastInFlight`)
//! - Candidate (c): Shared SNI Pass-Through Proxy -> Per-Service First-Party Router inside tenant boundary
//!   (two hops, zero cross-tenant plaintext mixing, preserves client IP through PROXY v2
//!   and balances per HTTP/2 request via `LeastInFlight`)

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http2 as h2_client;
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ServerConfig;
use std::sync::mpsc;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio_rustls::TlsAcceptor;

use crate::proxy_v2::{encode_proxy_v2, read_client_hello_sni_async, read_proxy_v2_async};

/// RAII handle to a proxy running inside its own isolated Tokio runtime thread(s).
pub struct RunningProxy {
    addr: SocketAddr,
    shutdown_tx: Option<watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
}

impl RunningProxy {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Atomic least-in-flight replica picker with round-robin tie breaking.
struct LeastInFlightPicker {
    addrs: Vec<SocketAddr>,
    in_flight: Vec<AtomicU64>,
    rr: AtomicUsize,
}

impl LeastInFlightPicker {
    fn new(addrs: Vec<SocketAddr>) -> Self {
        let in_flight = (0..addrs.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            addrs,
            in_flight,
            rr: AtomicUsize::new(0),
        }
    }

    fn acquire(&self) -> (usize, SocketAddr) {
        let n = self.addrs.len();
        let start = self.rr.fetch_add(1, Ordering::Relaxed) % n;
        let mut best_idx = start;
        let mut best_load = self.in_flight[start].load(Ordering::Relaxed);
        for offset in 1..n {
            let idx = (start + offset) % n;
            let load = self.in_flight[idx].load(Ordering::Relaxed);
            if load < best_load {
                best_load = load;
                best_idx = idx;
            }
        }
        self.in_flight[best_idx].fetch_add(1, Ordering::Relaxed);
        (best_idx, self.addrs[best_idx])
    }

    fn release(&self, idx: usize) {
        self.in_flight[idx].fetch_sub(1, Ordering::Relaxed);
    }
}

struct PickerGuard {
    picker: Arc<LeastInFlightPicker>,
    idx: usize,
}

impl Drop for PickerGuard {
    fn drop(&mut self) {
        self.picker.release(self.idx);
    }
}

// ===========================================================================
// Candidate (a): Shared SNI Pass-Through Proxy
// ===========================================================================

/// Spawn Candidate (a) on a dedicated Tokio runtime with `worker_threads` (1 for per-core bench).
pub fn spawn_sni_passthrough(
    backends: Vec<SocketAddr>,
    expected_sni: String,
    worker_threads: usize,
) -> io::Result<RunningProxy> {
    let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let thread = thread::Builder::new()
        .name("bench-cand-a-sni".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads.max(1))
                .enable_all()
                .build()
                .expect("build cand-a runtime");
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let local_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(local_addr));

                let picker = Arc::new(LeastInFlightPicker::new(backends));
                let mut rx = shutdown_rx;
                run_sni_accept_loop(listener, local_addr, picker, expected_sni, &mut rx).await;
            });
        })?;

    let addr = ready_rx
        .recv()
        .map_err(|_| io::Error::other("cand-a exited before bind"))??;

    Ok(RunningProxy {
        addr,
        shutdown_tx: Some(shutdown_tx),
        thread: Some(thread),
    })
}

async fn run_sni_accept_loop(
    listener: TcpListener,
    local_addr: SocketAddr,
    picker: Arc<LeastInFlightPicker>,
    expected_sni: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let expected_lower = expected_sni.to_ascii_lowercase();
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            res = listener.accept() => {
                let Ok((mut client, client_addr)) = res else {
                    break;
                };
                let _ = client.set_nodelay(true);
                let picker = Arc::clone(&picker);
                let exp = expected_lower.clone();
                tokio::spawn(async move {
                    let Ok((sni, raw_hello)) = read_client_hello_sni_async(&mut client).await else {
                        return;
                    };
                    if sni != exp {
                        return;
                    }
                    let (idx, backend_addr) = picker.acquire();
                    let _guard = PickerGuard { picker, idx };

                    let Ok(mut backend) = TcpStream::connect(backend_addr).await else {
                        return;
                    };
                    let _ = backend.set_nodelay(true);

                    let Ok(proxy_hdr) = encode_proxy_v2(client_addr, local_addr) else {
                        return;
                    };
                    if backend.write_all(&proxy_hdr).await.is_err()
                        || backend.write_all(&raw_hello).await.is_err()
                    {
                        return;
                    }

                    let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
                });
            }
        }
    }
}

// ===========================================================================
// Upstream Persistent HTTP/2 Connection Pool (for Candidates (b) and (c))
// ===========================================================================

struct UpstreamH2Pool {
    picker: Arc<LeastInFlightPicker>,
    senders: Vec<Mutex<Option<h2_client::SendRequest<Full<Bytes>>>>>,
}

impl UpstreamH2Pool {
    fn new(backends: Vec<SocketAddr>) -> Self {
        let n = backends.len();
        let senders = (0..n).map(|_| Mutex::new(None)).collect();
        Self {
            picker: Arc::new(LeastInFlightPicker::new(backends)),
            senders,
        }
    }

    async fn get_sender(&self, idx: usize) -> io::Result<h2_client::SendRequest<Full<Bytes>>> {
        {
            let guard = self.senders[idx].lock().await;
            if let Some(ref s) = *guard
                && !s.is_closed()
            {
                return Ok(s.clone());
            }
        }

        let addr = self.picker.addrs[idx];
        let stream = TcpStream::connect(addr).await?;
        let _ = stream.set_nodelay(true);

        let mut builder = h2_client::Builder::new(TokioExecutor::new());
        builder
            .initial_connection_window_size(4 * 1024 * 1024)
            .initial_stream_window_size(1024 * 1024);

        let (sender, conn) = builder
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|e| io::Error::other(format!("upstream h2 handshake: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut guard = self.senders[idx].lock().await;
        *guard = Some(sender.clone());
        Ok(sender)
    }

    async fn forward_request(
        &self,
        req: Request<Incoming>,
        client_ip: &str,
    ) -> Response<Full<Bytes>> {
        let (idx, _addr) = self.picker.acquire();
        let _guard = PickerGuard {
            picker: Arc::clone(&self.picker),
            idx,
        };

        let mut sender = match self.get_sender(idx).await {
            Ok(s) => s,
            Err(_) => {
                let mut r = Response::new(Full::new(Bytes::from_static(b"upstream connect error")));
                *r.status_mut() = StatusCode::BAD_GATEWAY;
                return r;
            }
        };

        let (parts, body) = req.into_parts();
        let body_bytes = match body.collect().await {
            Ok(c) => c.to_bytes(),
            Err(_) => Bytes::new(),
        };

        let mut out_req = Request::builder()
            .method(parts.method)
            .uri(parts.uri)
            .body(Full::new(body_bytes))
            .expect("build upstream request");

        for (name, val) in &parts.headers {
            let lower = name.as_str();
            if lower == "x-forwarded-for" || lower == "forwarded" {
                continue;
            }
            out_req.headers_mut().append(name.clone(), val.clone());
        }
        if let Ok(hv) = HeaderValue::from_str(client_ip) {
            out_req
                .headers_mut()
                .insert(HeaderName::from_static("x-forwarded-for"), hv);
        }
        let fwd_val = if client_ip.contains(':') {
            format!("for=\"[{client_ip}]\"")
        } else {
            format!("for={client_ip}")
        };
        if let Ok(hv) = HeaderValue::from_str(&fwd_val) {
            out_req
                .headers_mut()
                .insert(HeaderName::from_static("forwarded"), hv);
        }

        if sender.ready().await.is_err() {
            // Reconnect once if upstream recycled.
            {
                let mut guard = self.senders[idx].lock().await;
                *guard = None;
            }
            sender = match self.get_sender(idx).await {
                Ok(s) => s,
                Err(_) => {
                    let mut r =
                        Response::new(Full::new(Bytes::from_static(b"upstream retry fail")));
                    *r.status_mut() = StatusCode::BAD_GATEWAY;
                    return r;
                }
            };
            if sender.ready().await.is_err() {
                let mut r = Response::new(Full::new(Bytes::from_static(b"upstream not ready")));
                *r.status_mut() = StatusCode::BAD_GATEWAY;
                return r;
            }
        }

        match sender.send_request(out_req).await {
            Ok(resp) => {
                let (rparts, rbody) = resp.into_parts();
                let bytes = match rbody.collect().await {
                    Ok(c) => c.to_bytes(),
                    Err(_) => Bytes::new(),
                };
                let mut out = Response::new(Full::new(bytes));
                *out.status_mut() = rparts.status;
                *out.headers_mut() = rparts.headers;
                out
            }
            Err(_) => {
                let mut r = Response::new(Full::new(Bytes::from_static(b"upstream error")));
                *r.status_mut() = StatusCode::BAD_GATEWAY;
                r
            }
        }
    }
}

async fn run_l7_accept_loop(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    expect_proxy_v2: bool,
    pool: Arc<UpstreamH2Pool>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let acceptor = TlsAcceptor::from(tls_config);
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            res = listener.accept() => {
                let Ok((mut stream, peer_addr)) = res else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let acc = acceptor.clone();
                let pool = Arc::clone(&pool);
                tokio::spawn(async move {
                    let client_ip = if expect_proxy_v2 {
                        match read_proxy_v2_async(&mut stream).await {
                            Ok((real_src, _dst)) => real_src.ip().to_string(),
                            Err(_) => return,
                        }
                    } else {
                        peer_addr.ip().to_string()
                    };

                    let Ok(tls_stream) = acc.accept(stream).await else {
                        return;
                    };

                    let mut builder = h2_server::Builder::new(TokioExecutor::new());
                    builder
                        .max_concurrent_streams(1024)
                        .initial_connection_window_size(4 * 1024 * 1024)
                        .initial_stream_window_size(1024 * 1024);

                    let svc = service_fn(move |req: Request<Incoming>| {
                        let pool = Arc::clone(&pool);
                        let ip = client_ip.clone();
                        async move {
                            let resp = pool.forward_request(req, &ip).await;
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });

                    let _ = builder.serve_connection(TokioIo::new(tls_stream), svc).await;
                });
            }
        }
    }
}

// ===========================================================================
// Candidate (b): Shared L7 Proxy Terminating TLS 1.3 (Local OR Remote Signer)
// ===========================================================================

/// Spawn Candidate (b) terminating TLS 1.3 and balancing per HTTP/2 request.
pub fn spawn_shared_l7_proxy(
    backends: Vec<SocketAddr>,
    tls_config: Arc<ServerConfig>,
    worker_threads: usize,
) -> io::Result<RunningProxy> {
    let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let thread = thread::Builder::new()
        .name("bench-cand-b-l7".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads.max(1))
                .enable_all()
                .build()
                .expect("build cand-b runtime");
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let local_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(local_addr));

                let pool = Arc::new(UpstreamH2Pool::new(backends));
                let mut rx = shutdown_rx;
                run_l7_accept_loop(listener, tls_config, false, pool, &mut rx).await;
            });
        })?;

    let addr = ready_rx
        .recv()
        .map_err(|_| io::Error::other("cand-b exited before bind"))??;

    Ok(RunningProxy {
        addr,
        shutdown_tx: Some(shutdown_tx),
        thread: Some(thread),
    })
}

// ===========================================================================
// Candidate (c): Shared SNI Pass-Through -> Per-Service Tenant Router
// ===========================================================================

/// Spawn Candidate (c) with both hops sharing a single runtime (`combined_1core = true`)
/// OR on two independent 1-core runtimes (`combined_1core = false`, matching edge + tenant sandbox).
pub struct CandidateCStack {
    pub entry_addr: SocketAddr,
    _edge: RunningProxy,
    _router: Option<RunningProxy>,
}

impl CandidateCStack {
    pub fn spawn_split(
        backends: Vec<SocketAddr>,
        expected_sni: String,
        tenant_tls_config: Arc<ServerConfig>,
        edge_threads: usize,
        router_threads: usize,
    ) -> io::Result<Self> {
        let router = spawn_tenant_router(backends, tenant_tls_config, router_threads)?;
        let edge = spawn_sni_passthrough(vec![router.addr()], expected_sni, edge_threads)?;
        let entry_addr = edge.addr();
        Ok(Self {
            entry_addr,
            _edge: edge,
            _router: Some(router),
        })
    }

    pub fn spawn_combined_single_core(
        backends: Vec<SocketAddr>,
        expected_sni: String,
        tenant_tls_config: Arc<ServerConfig>,
    ) -> io::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let thread = thread::Builder::new()
            .name("bench-cand-c-1core".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .expect("build cand-c combined runtime");
                rt.block_on(async move {
                    let router_listener = match TcpListener::bind("127.0.0.1:0").await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let router_addr = match router_listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let edge_listener = match TcpListener::bind("127.0.0.1:0").await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let edge_addr = match edge_listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(edge_addr));

                    let pool = Arc::new(UpstreamH2Pool::new(backends));
                    let mut rx_router = shutdown_rx.clone();
                    let router_task = tokio::spawn(async move {
                        run_l7_accept_loop(
                            router_listener,
                            tenant_tls_config,
                            true,
                            pool,
                            &mut rx_router,
                        )
                        .await;
                    });

                    let picker = Arc::new(LeastInFlightPicker::new(vec![router_addr]));
                    let mut rx_edge = shutdown_rx;
                    run_sni_accept_loop(
                        edge_listener,
                        edge_addr,
                        picker,
                        expected_sni,
                        &mut rx_edge,
                    )
                    .await;
                    let _ = router_task.await;
                });
            })?;

        let entry_addr = ready_rx
            .recv()
            .map_err(|_| io::Error::other("cand-c combined exited before bind"))??;

        let edge = RunningProxy {
            addr: entry_addr,
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
        };
        Ok(Self {
            entry_addr,
            _edge: edge,
            _router: None,
        })
    }
}

fn spawn_tenant_router(
    backends: Vec<SocketAddr>,
    tls_config: Arc<ServerConfig>,
    worker_threads: usize,
) -> io::Result<RunningProxy> {
    let (ready_tx, ready_rx) = mpsc::channel::<io::Result<SocketAddr>>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let thread = thread::Builder::new()
        .name("bench-cand-c-router".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads.max(1))
                .enable_all()
                .build()
                .expect("build cand-c router runtime");
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let local_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(local_addr));

                let pool = Arc::new(UpstreamH2Pool::new(backends));
                let mut rx = shutdown_rx;
                run_l7_accept_loop(listener, tls_config, true, pool, &mut rx).await;
            });
        })?;

    let addr = ready_rx
        .recv()
        .map_err(|_| io::Error::other("cand-c router exited before bind"))??;

    Ok(RunningProxy {
        addr,
        shutdown_tx: Some(shutdown_tx),
        thread: Some(thread),
    })
}
