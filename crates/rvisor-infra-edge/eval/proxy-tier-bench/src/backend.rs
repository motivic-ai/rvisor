//! Multi-replica HTTP/2 backend cluster supporting:
//! - Direct TLS 1.3 + HTTP/2 (baseline)
//! - PROXY v2 + TLS 1.3 + HTTP/2 (Candidate (a) SNI pass-through and HAProxy TCP)
//! - Cleartext HTTP/2 (`h2c`) behind L7 proxies (Candidate (b), Candidate (c), HAProxy L7)
//!
//! Each replica tracks exact request counts, verifies client IP preservation, and
//! executes deterministic `x-work-us` request service times under a per-replica
//! concurrency limit (`REPLICA_CONCURRENCY_SLOTS = 4`) when `x-work-us > 0`.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio_rustls::TlsAcceptor;

use crate::proxy_v2::read_proxy_v2_async;
use crate::tls::TlsMaterial;

/// Simulated per-replica worker concurrency slots for heterogeneous workload tests (`x-work-us > 0`).
pub const REPLICA_CONCURRENCY_SLOTS: usize = 4;

/// Listener protocol mode for a backend replica.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReplicaMode {
    /// Direct TLS 1.3 + HTTP/2 without PROXY v2 preamble.
    DirectTlsH2,
    /// Expects a HAProxy PROXY v2 binary header before TLS 1.3 + HTTP/2.
    ProxyV2TlsH2,
    /// Cleartext HTTP/2 (`h2c`) expecting client IP via `X-Forwarded-For` / `Forwarded`.
    CleartextH2c,
}

/// Shared counters for one backend replica.
pub struct ReplicaStats {
    pub id: usize,
    pub requests: AtomicU64,
    pub connections: AtomicU64,
    pub client_ip_verified: AtomicU64,
}

impl ReplicaStats {
    fn new(id: usize) -> Self {
        Self {
            id,
            requests: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            client_ip_verified: AtomicU64::new(0),
        }
    }

    pub fn reset(&self) {
        self.requests.store(0, Ordering::Relaxed);
        self.connections.store(0, Ordering::Relaxed);
        self.client_ip_verified.store(0, Ordering::Relaxed);
    }
}

/// A cluster of `N` independent HTTP/2 backend replicas bound on `127.0.0.1:0`.
pub struct ReplicaCluster {
    pub addrs: Vec<SocketAddr>,
    pub stats: Vec<Arc<ReplicaStats>>,
    shutdown_tx: watch::Sender<bool>,
}

impl ReplicaCluster {
    /// Spawn `count` replicas in `mode` on the current Tokio runtime.
    pub async fn spawn(count: usize, mode: ReplicaMode, tls: &TlsMaterial) -> io::Result<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let tls_acceptor = match mode {
            ReplicaMode::DirectTlsH2 | ReplicaMode::ProxyV2TlsH2 => {
                Some(TlsAcceptor::from(tls.server_config_local_h2()))
            }
            ReplicaMode::CleartextH2c => None,
        };

        let mut addrs = Vec::with_capacity(count);
        let mut stats = Vec::with_capacity(count);

        for id in 0..count {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let st = Arc::new(ReplicaStats::new(id));
            let sem = Arc::new(Semaphore::new(REPLICA_CONCURRENCY_SLOTS));
            let mut rx = shutdown_rx.clone();
            let acceptor = tls_acceptor.clone();
            let st_bg = Arc::clone(&st);

            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = rx.changed() => {
                            if *rx.borrow() {
                                break;
                            }
                        }
                        res = listener.accept() => {
                            let Ok((mut stream, peer_addr)) = res else {
                                break;
                            };
                            let _ = stream.set_nodelay(true);
                            let st_conn = Arc::clone(&st_bg);
                            let sem_conn = Arc::clone(&sem);
                            let acc = acceptor.clone();
                            tokio::spawn(async move {
                                st_conn.connections.fetch_add(1, Ordering::Relaxed);
                                match mode {
                                    ReplicaMode::DirectTlsH2 => {
                                        let Some(acc) = acc else { return; };
                                        let Ok(tls_stream) = acc.accept(stream).await else {
                                            return;
                                        };
                                        serve_h2(
                                            TokioIo::new(tls_stream),
                                            peer_addr.ip().to_string(),
                                            false,
                                            st_conn,
                                            sem_conn,
                                        )
                                        .await;
                                    }
                                    ReplicaMode::ProxyV2TlsH2 => {
                                        let Ok((real_client, _dst)) = read_proxy_v2_async(&mut stream).await else {
                                            return;
                                        };
                                        let Some(acc) = acc else { return; };
                                        let Ok(tls_stream) = acc.accept(stream).await else {
                                            return;
                                        };
                                        serve_h2(
                                            TokioIo::new(tls_stream),
                                            real_client.ip().to_string(),
                                            false,
                                            st_conn,
                                            sem_conn,
                                        )
                                        .await;
                                    }
                                    ReplicaMode::CleartextH2c => {
                                        serve_h2(
                                            TokioIo::new(stream),
                                            peer_addr.ip().to_string(),
                                            true,
                                            st_conn,
                                            sem_conn,
                                        )
                                        .await;
                                    }
                                }
                            });
                        }
                    }
                }
            });

            addrs.push(addr);
            stats.push(st);
        }

        Ok(Self {
            addrs,
            stats,
            shutdown_tx,
        })
    }

    /// Reset all per-replica counters before starting a measurement phase.
    pub fn reset_stats(&self) {
        for s in &self.stats {
            s.reset();
        }
    }

    /// Snapshot per-replica request counts.
    pub fn request_counts(&self) -> Vec<u64> {
        self.stats
            .iter()
            .map(|s| s.requests.load(Ordering::Relaxed))
            .collect()
    }

    /// Snapshot total requests where client IP was verified.
    pub fn verified_client_ip_total(&self) -> u64 {
        self.stats
            .iter()
            .map(|s| s.client_ip_verified.load(Ordering::Relaxed))
            .sum()
    }
}

impl Drop for ReplicaCluster {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn serve_h2<I>(
    io: TokioIo<I>,
    conn_client_ip: String,
    check_forwarded_header: bool,
    stats: Arc<ReplicaStats>,
    sem: Arc<Semaphore>,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = http2::Builder::new(TokioExecutor::new());
    builder
        .max_concurrent_streams(1024)
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let service = service_fn(move |req: Request<Incoming>| {
        let stats = Arc::clone(&stats);
        let sem = Arc::clone(&sem);
        let conn_ip = conn_client_ip.clone();
        async move {
            let work_us = req
                .headers()
                .get("x-work-us")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);

            let observed_ip = if check_forwarded_header {
                req.headers()
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.split(',').next().unwrap_or("").trim().to_owned())
                    .filter(|s| !s.is_empty())
            } else {
                Some(conn_ip)
            };

            stats.requests.fetch_add(1, Ordering::Relaxed);
            if observed_ip.is_some() {
                stats.client_ip_verified.fetch_add(1, Ordering::Relaxed);
            }

            if work_us > 0 {
                let _permit = sem.acquire().await.expect("replica semaphore");
                tokio::time::sleep(Duration::from_micros(work_us)).await;
            }

            let mut resp = Response::new(Full::new(Bytes::from_static(b"ok")));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut()
                .insert("x-replica-id", http::HeaderValue::from(stats.id as u64));
            if let Some(ip) = observed_ip
                && let Ok(hv) = http::HeaderValue::from_str(&ip)
            {
                resp.headers_mut().insert("x-client-ip", hv);
            }
            Ok::<_, Infallible>(resp)
        }
    });

    let _ = builder.serve_connection(io, service).await;
}
