#![forbid(unsafe_code)]

//! Committed Production Benchmark for `ServiceRouter` (`crates/rvisor-infra-edge/src/service_router.rs`).
//!
//! Single command (3 back-to-back trials, `--release`, 1 worker thread):
//!   `cargo bench -p rvisor-infra-edge --bench service_router_bench`
//!
//! Measures back-to-back on the same machine in the same process over real TCP + real TLS 1.3
//! (`ring`) + real HTTP/2:
//! 1. Direct TLS 1.3 + HTTP/2 baseline (8 replicas)
//! 2. Production `ServiceRouter` (`worker_threads = 1`, TLS 1.3 `ring` + HTTP/2, `LeastInFlight`):
//!    - Warm H2 p50 / p99 and added warm p50 vs Direct
//!    - New TLS 1.3 + H2 connections/sec per core (16 concurrent clients)
//!    - Multiplexed HTTP/2 requests/sec per core (16 H2 conns x 16 streams = 256 in-flight)
//!    - 8-replica heterogeneous load skew (`1 H2 conn` & `8 skewed conns`, 85.7% 0.2 ms + 14.3%
//!      5.0 ms, 4 slots/replica, 32 in-flight): Pass-through (`ProxyTierServer`) vs `ServiceRouter`
//!    - `50 ms` scale-from-zero per-request hold p50 / p99 TTFB
//! 3. Same-run `HAProxy 2.8` (`haproxy:2.8-alpine`, `nbthread 1`) comparator when Docker is
//!    runnable on this host (skipped cleanly with explicit reason otherwise).

use std::convert::Infallible;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http2 as h2_client;
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::client::ClientConfig;
use rustls::{RootCertStore, ServerConfig};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, DomainConfig, ExposureMode, InMemoryIngressDirectory, NoopReplicaWakeup,
    ProxyTierConfig, ProxyTierServer, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
    ServicePool, ServiceSpec, WakeupError,
};
use rvisor_infra_edge::service_router::{ServiceRouter, ServiceRouterConfig, ServiceTlsConfig};
use rvisor_infra_edge::sni_proxy::{PROXY_V2_SIGNATURE, ProxyV2Header};
use rvisor_protocol::JobId;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const BENCH_SNI_HOST: &str = "svc.apps.rvisor.test";
const REPLICA_CONCURRENCY_SLOTS: usize = 4;
const HAPROXY_IMAGE: &str = "haproxy:2.8-alpine";
const TRIALS: usize = 3;

static HAPROXY_SEQ: AtomicU64 = AtomicU64::new(1);

// ===========================================================================
// Pure-Rust CA + Leaf ECDSA P-256 Certificate & PEM Builder (`ring` only)
// ===========================================================================

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, (len & 0xff) as u8]
    }
}

fn der_tlv(tag: u8, val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + val.len());
    out.push(tag);
    out.extend_from_slice(&der_len(val.len()));
    out.extend_from_slice(val);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut inner = Vec::new();
    for item in items {
        inner.extend_from_slice(item);
    }
    der_tlv(0x30, &inner)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut inner = Vec::new();
    for item in items {
        inner.extend_from_slice(item);
    }
    der_tlv(0x31, &inner)
}

fn der_oid(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

fn der_bit_string(unused: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + data.len());
    v.push(unused);
    v.extend_from_slice(data);
    der_tlv(0x03, &v)
}

fn der_ext(oid: &[u8], critical: bool, val: &[u8]) -> Vec<u8> {
    let mut parts = vec![der_oid(oid)];
    if critical {
        parts.push(der_tlv(0x01, &[0xff]));
    }
    parts.push(der_tlv(0x04, val));
    der_seq(&parts)
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < der.len() {
        let b0 = der[i];
        let b1 = if i + 1 < der.len() { der[i + 1] } else { 0 };
        let b2 = if i + 2 < der.len() { der[i + 2] } else { 0 };
        b64.push(TABLE[(b0 >> 2) as usize] as char);
        b64.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < der.len() {
            b64.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            b64.push('=');
        }
        if i + 2 < der.len() {
            b64.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        i += 3;
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    let _ = writeln!(out, "-----END {label}-----");
    out
}

#[derive(Clone)]
struct BenchTlsMaterial {
    ca_cert_der: Vec<u8>,
    leaf_cert_der: Vec<u8>,
    key_pkcs8_der: Vec<u8>,
    combined_pem: String,
    server_name: ServerName<'static>,
}

impl BenchTlsMaterial {
    fn generate() -> Self {
        let rng = SystemRandom::new();
        let sig_alg = der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
        let spki_alg = der_seq(&[
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]);
        let cn = |name: &str| {
            der_seq(&[der_set(&[der_seq(&[
                der_oid(&[0x55, 0x04, 0x03]),
                der_tlv(0x0c, name.as_bytes()),
            ])])])
        };
        let validity = der_seq(&[
            der_tlv(0x17, b"200101000000Z"),
            der_tlv(0x17, b"491231235959Z"),
        ]);

        // 1. CA certificate.
        let ca_doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate CA P-256");
        let ca_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_doc.as_ref(), &rng)
                .expect("parse CA P-256");
        let ca_spki = der_seq(&[
            spki_alg.clone(),
            der_bit_string(0, ca_kp.public_key().as_ref()),
        ]);
        let mut ca_serial = [0u8; 8];
        rng.fill(&mut ca_serial).unwrap();
        ca_serial[0] = (ca_serial[0] & 0x7f) | 0x01;
        let ca_name = cn("rvisor-bench-ca");
        let ca_bc = der_ext(
            &[0x55, 0x1d, 0x13],
            true,
            &der_seq(&[der_tlv(0x01, &[0xff])]),
        );
        let ca_ku = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(1, &[0x06]));
        let ca_exts = der_tlv(0xa3, &der_seq(&[ca_bc, ca_ku]));
        let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
        let ca_tbs = der_seq(&[
            version.clone(),
            der_tlv(0x02, &ca_serial),
            sig_alg.clone(),
            ca_name.clone(),
            validity.clone(),
            ca_name.clone(),
            ca_spki,
            ca_exts,
        ]);
        let ca_sig = ca_kp.sign(&rng, &ca_tbs).unwrap();
        let ca_cert_der = der_seq(&[ca_tbs, sig_alg.clone(), der_bit_string(0, ca_sig.as_ref())]);

        // 2. End-entity server certificate signed by CA.
        let leaf_doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate leaf P-256");
        let leaf_kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_doc.as_ref(), &rng)
                .expect("parse leaf P-256");
        let leaf_spki = der_seq(&[spki_alg, der_bit_string(0, leaf_kp.public_key().as_ref())]);
        let mut leaf_serial = [0u8; 8];
        rng.fill(&mut leaf_serial).unwrap();
        leaf_serial[0] = (leaf_serial[0] & 0x7f) | 0x01;
        let leaf_name = cn(BENCH_SNI_HOST);
        let leaf_bc = der_ext(&[0x55, 0x1d, 0x13], true, &der_seq(&[]));
        let leaf_ku = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(7, &[0x80]));
        let leaf_eku = der_ext(
            &[0x55, 0x1d, 0x25],
            false,
            &der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
        );
        let leaf_san = der_ext(
            &[0x55, 0x1d, 0x11],
            false,
            &der_seq(&[
                der_tlv(0x82, BENCH_SNI_HOST.as_bytes()),
                der_tlv(0x82, b"*.apps.rvisor.test"),
                der_tlv(0x82, b"localhost"),
            ]),
        );
        let leaf_exts = der_tlv(0xa3, &der_seq(&[leaf_bc, leaf_ku, leaf_eku, leaf_san]));
        let leaf_tbs = der_seq(&[
            version,
            der_tlv(0x02, &leaf_serial),
            sig_alg.clone(),
            ca_name,
            validity,
            leaf_name,
            leaf_spki,
            leaf_exts,
        ]);
        let leaf_sig = ca_kp.sign(&rng, &leaf_tbs).unwrap();
        let leaf_cert_der = der_seq(&[leaf_tbs, sig_alg, der_bit_string(0, leaf_sig.as_ref())]);

        let key_pkcs8_der = leaf_doc.as_ref().to_vec();
        let combined_pem = format!(
            "{}{}{}",
            encode_pem("CERTIFICATE", &leaf_cert_der),
            encode_pem("CERTIFICATE", &ca_cert_der),
            encode_pem("PRIVATE KEY", &key_pkcs8_der),
        );
        let server_name = ServerName::try_from(BENCH_SNI_HOST.to_owned()).unwrap();

        Self {
            ca_cert_der,
            leaf_cert_der,
            key_pkcs8_der,
            combined_pem,
            server_name,
        }
    }

    fn client_config_h2(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca_cert_der.clone()))
            .expect("add bench CA");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.resumption = rustls::client::Resumption::disabled();
        Arc::new(cfg)
    }

    fn server_config_h2(&self) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()));
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(self.leaf_cert_der.clone())], key)
            .expect("server cert");
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg.send_tls13_tickets = 0;
        Arc::new(cfg)
    }
}

// ===========================================================================
// Backend Replica Cluster (Direct TLS+H2, PROXY v2+TLS+H2, Cleartext h2c)
// ===========================================================================

#[derive(Copy, Clone, Eq, PartialEq)]
enum ReplicaMode {
    DirectTlsH2,
    ProxyV2TlsH2,
    CleartextH2c,
}

struct ReplicaStats {
    id: usize,
    requests: AtomicU64,
    client_ip_verified: AtomicU64,
}

impl ReplicaStats {
    fn new(id: usize) -> Self {
        Self {
            id,
            requests: AtomicU64::new(0),
            client_ip_verified: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.requests.store(0, Ordering::Relaxed);
        self.client_ip_verified.store(0, Ordering::Relaxed);
    }
}

struct ReplicaCluster {
    addrs: Vec<SocketAddr>,
    stats: Vec<Arc<ReplicaStats>>,
    shutdown_tx: watch::Sender<bool>,
}

impl ReplicaCluster {
    async fn spawn(count: usize, mode: ReplicaMode, tls: &BenchTlsMaterial) -> io::Result<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let acceptor = match mode {
            ReplicaMode::DirectTlsH2 | ReplicaMode::ProxyV2TlsH2 => {
                Some(TlsAcceptor::from(tls.server_config_h2()))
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
            let rx = shutdown_rx.clone();
            let acc_bg = acceptor.clone();
            let st_bg = Arc::clone(&st);

            tokio::spawn(async move {
                loop {
                    let accepted =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    if *rx.borrow() {
                        break;
                    }
                    let Ok(Ok((mut stream, peer_addr))) = accepted else {
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let st_c = Arc::clone(&st_bg);
                    let sem_c = Arc::clone(&sem);
                    let acc_c = acc_bg.clone();
                    tokio::spawn(async move {
                        match mode {
                            ReplicaMode::DirectTlsH2 => {
                                let Some(acc) = acc_c else { return };
                                let Ok(tls_s) = acc.accept(stream).await else {
                                    return;
                                };
                                serve_h2_backend(
                                    TokioIo::new(tls_s),
                                    peer_addr.ip().to_string(),
                                    false,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                            ReplicaMode::ProxyV2TlsH2 => {
                                let Ok(hdr) = read_proxy_v2_header(&mut stream).await else {
                                    return;
                                };
                                let client_ip = hdr.src_addr.unwrap_or(peer_addr).ip().to_string();
                                let Some(acc) = acc_c else { return };
                                let Ok(tls_s) = acc.accept(stream).await else {
                                    return;
                                };
                                serve_h2_backend(
                                    TokioIo::new(tls_s),
                                    client_ip,
                                    false,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                            ReplicaMode::CleartextH2c => {
                                serve_h2_backend(
                                    TokioIo::new(stream),
                                    peer_addr.ip().to_string(),
                                    true,
                                    st_c,
                                    sem_c,
                                )
                                .await;
                            }
                        }
                    });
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

    fn reset_stats(&self) {
        for s in &self.stats {
            s.reset();
        }
    }

    fn request_counts(&self) -> Vec<u64> {
        self.stats
            .iter()
            .map(|s| s.requests.load(Ordering::Relaxed))
            .collect()
    }
}

impl Drop for ReplicaCluster {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn read_proxy_v2_header(stream: &mut TcpStream) -> io::Result<ProxyV2Header> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[0..12] != PROXY_V2_SIGNATURE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad proxy v2"));
    }
    let payload_len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    let mut full = Vec::with_capacity(16 + payload_len);
    full.extend_from_slice(&fixed);
    if payload_len > 0 {
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await?;
        full.extend_from_slice(&payload);
    }
    ProxyV2Header::decode(&full)
        .map(|(h, _)| h)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "decode proxy v2"))
}

async fn serve_h2_backend<I>(
    io: TokioIo<I>,
    conn_ip: String,
    check_xff: bool,
    stats: Arc<ReplicaStats>,
    sem: Arc<Semaphore>,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = h2_server::Builder::new(TokioExecutor::new());
    builder
        .max_concurrent_streams(1024)
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let svc = service_fn(move |req: Request<Incoming>| {
        let stats = Arc::clone(&stats);
        let sem = Arc::clone(&sem);
        let conn_ip = conn_ip.clone();
        async move {
            let work_us = req
                .headers()
                .get("x-work-us")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);

            let observed_ip = if check_xff {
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
                let _permit = sem.acquire().await.expect("sem");
                tokio::time::sleep(Duration::from_micros(work_us)).await;
            }

            let mut resp = Response::new(Full::new(Bytes::from_static(b"ok")));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                HeaderName::from_static("x-replica-id"),
                HeaderValue::from(stats.id as u64),
            );
            if let Some(ip) = observed_ip
                && let Ok(hv) = HeaderValue::from_str(&ip)
            {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-client-ip"), hv);
            }
            Ok::<_, Infallible>(resp)
        }
    });

    let _ = builder.serve_connection(io, svc).await;
}

// ===========================================================================
// Optional HAProxy 2.8 Yardstick Comparator (`haproxy:2.8-alpine`, `nbthread 1`)
// ===========================================================================

fn probe_haproxy_version() -> Result<String, String> {
    let out = Command::new("docker")
        .args(["run", "--rm", HAPROXY_IMAGE, "haproxy", "-v"])
        .output()
        .map_err(|e| format!("failed to execute docker: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "docker haproxy probe failed (exit {:?}): {}",
            out.status.code(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(stdout
        .lines()
        .next()
        .unwrap_or("HAProxy 2.8")
        .trim()
        .to_owned())
}

struct HaproxyInstance {
    listen_addr: SocketAddr,
    container_name: String,
    temp_dir: PathBuf,
    child: Option<Child>,
}

impl HaproxyInstance {
    fn start_l7_h2(backends: &[SocketAddr], tls: &BenchTlsMaterial) -> Result<Self, String> {
        let seq = HAPROXY_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let container_name = format!("rvisor-svc-router-bench-haproxy-{pid}-{seq}");
        let temp_dir =
            std::env::temp_dir().join(format!("rvisor-svc-router-bench-haproxy-{pid}-{seq}"));
        fs::create_dir_all(&temp_dir).map_err(|e| format!("create temp dir: {e}"))?;
        let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o755));

        let l = StdTcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("allocate ephemeral port: {e}"))?;
        let listen_addr = l.local_addr().map_err(|e| format!("local_addr: {e}"))?;
        drop(l);

        let cert_path = temp_dir.join("cert.pem");
        fs::write(&cert_path, &tls.combined_pem).map_err(|e| format!("write cert.pem: {e}"))?;
        let _ = fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o644));

        let mut cfg = format!(
            "global\n  nbthread 1\n  maxconn 16384\n\
             ssl-default-bind-options ssl-min-ver TLSv1.3 no-tls-tickets\n\
             defaults\n  mode http\n  timeout connect 5s\n  timeout client 60s\n  timeout server 60s\n  timeout http-keep-alive 60s\n\
             frontend ft_h2\n  bind {listen_addr} ssl crt /usr/local/etc/haproxy/cert.pem alpn h2,http/1.1\n  \
             option forwardfor\n  \
             http-request set-header Forwarded \"for=%[src]\"\n  \
             default_backend bk_h2\n\
             backend bk_h2\n  mode http\n  balance leastconn\n  http-reuse always\n"
        );
        for (i, addr) in backends.iter().enumerate() {
            let _ = writeln!(cfg, "  server r{i} {addr} proto h2 maxconn 256");
        }
        let cfg_path = temp_dir.join("haproxy.cfg");
        fs::write(&cfg_path, &cfg).map_err(|e| format!("write haproxy.cfg: {e}"))?;
        let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644));

        let mount = format!("{}:/usr/local/etc/haproxy:ro", temp_dir.display());
        let child = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--name",
                &container_name,
                "--network",
                "host",
                "-v",
                &mount,
                HAPROXY_IMAGE,
                "haproxy",
                "-f",
                "/usr/local/etc/haproxy/haproxy.cfg",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn docker haproxy: {e}"))?;

        let mut inst = Self {
            listen_addr,
            container_name,
            temp_dir,
            child: Some(child),
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(ref mut ch) = inst.child
                && let Ok(Some(status)) = ch.try_wait()
            {
                let mut err_msg = String::new();
                if let Some(mut se) = ch.stderr.take() {
                    let _ = io::Read::read_to_string(&mut se, &mut err_msg);
                }
                return Err(format!(
                    "haproxy exited prematurely ({status}): {}",
                    err_msg.trim()
                ));
            }
            if StdTcpStream::connect_timeout(&listen_addr, Duration::from_millis(50)).is_ok() {
                thread::sleep(Duration::from_millis(30));
                return Ok(inst);
            }
            thread::sleep(Duration::from_millis(25));
        }

        Err(format!("timed out waiting for haproxy on {listen_addr}"))
    }

    fn addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

impl Drop for HaproxyInstance {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

// ===========================================================================
// Benchmark Primitives (Warm H2, New Conns/s, Mux Reqs/s, Skew, Scale-From-Zero)
// ===========================================================================

#[derive(Clone, Copy, Debug)]
struct LatencyStats {
    p50_us: f64,
    p99_us: f64,
}

fn summarize_us(samples: &mut [f64]) -> LatencyStats {
    if samples.is_empty() {
        return LatencyStats {
            p50_us: 0.0,
            p99_us: 0.0,
        };
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let p99_idx = ((n as f64) * 0.99).ceil() as usize;
    LatencyStats {
        p50_us: samples[n / 2],
        p99_us: samples[p99_idx.saturating_sub(1).min(n - 1)],
    }
}

async fn connect_h2_tls(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
) -> io::Result<(
    h2_client::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<()>,
)> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(client_cfg);
    let tls_stream = connector
        .connect(tls.server_name.clone(), tcp)
        .await
        .map_err(|e| io::Error::other(format!("tls connect {addr}: {e}")))?;

    let mut builder = h2_client::Builder::new(TokioExecutor::new());
    builder
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);

    let (sender, conn) = builder
        .handshake(TokioIo::new(tls_stream))
        .await
        .map_err(|e| io::Error::other(format!("h2 handshake {addr}: {e}")))?;
    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn send_one_h2(
    sender: &mut h2_client::SendRequest<Full<Bytes>>,
    work_us: u64,
) -> io::Result<u16> {
    sender
        .ready()
        .await
        .map_err(|e| io::Error::other(format!("h2 ready: {e}")))?;
    let mut rb = Request::builder().uri(format!("https://{BENCH_SNI_HOST}/infer"));
    if work_us > 0 {
        rb = rb.header("x-work-us", work_us.to_string());
    }
    let req = rb
        .body(Full::new(Bytes::new()))
        .map_err(|e| io::Error::other(format!("build req: {e}")))?;
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| io::Error::other(format!("h2 send: {e}")))?;
    let status = resp.status().as_u16();
    let _ = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| io::Error::other(format!("h2 body: {e}")))?;
    Ok(status)
}

async fn bench_warm_latency(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    warmup: usize,
    iters: usize,
) -> io::Result<LatencyStats> {
    let (mut sender, handle) = connect_h2_tls(addr, tls, client_cfg).await?;
    for _ in 0..warmup {
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
        samples.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
    }
    drop(sender);
    handle.abort();
    Ok(summarize_us(&mut samples))
}

async fn bench_conns_per_sec(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    concurrency: usize,
    duration: Duration,
) -> io::Result<(f64, LatencyStats)> {
    for _ in 0..8 {
        let (mut s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        let _ = send_one_h2(&mut s, 0).await?;
        drop(s);
        h.abort();
    }
    let deadline = Instant::now() + duration;
    let start = Instant::now();
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let tls_c = tls.clone();
        let cfg_c = Arc::clone(&client_cfg);
        tasks.push(tokio::spawn(async move {
            let mut lats = Vec::with_capacity(512);
            while Instant::now() < deadline {
                let t0 = Instant::now();
                let Ok((mut s, h)) = connect_h2_tls(addr, &tls_c, Arc::clone(&cfg_c)).await else {
                    break;
                };
                if let Ok(200) = send_one_h2(&mut s, 0).await {
                    lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0);
                }
                drop(s);
                h.abort();
            }
            lats
        }));
    }
    let mut all = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all.append(&mut v);
        }
    }
    let cps = (all.len() as f64) / start.elapsed().as_secs_f64().max(1e-6);
    Ok((cps, summarize_us(&mut all)))
}

async fn bench_reqs_per_sec(
    addr: SocketAddr,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    num_conns: usize,
    streams_per_conn: usize,
    duration: Duration,
) -> io::Result<(f64, LatencyStats)> {
    let mut senders = Vec::with_capacity(num_conns);
    let mut handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (mut s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        assert_eq!(send_one_h2(&mut s, 0).await?, 200);
        senders.push(s);
        handles.push(h);
    }

    let deadline = Instant::now() + duration;
    let start = Instant::now();
    let mut tasks = Vec::with_capacity(num_conns * streams_per_conn);
    for s in &senders {
        for _ in 0..streams_per_conn {
            let mut sender = s.clone();
            tasks.push(tokio::spawn(async move {
                let mut lats = Vec::with_capacity(2048);
                while Instant::now() < deadline {
                    let t0 = Instant::now();
                    match send_one_h2(&mut sender, 0).await {
                        Ok(200) => lats.push(t0.elapsed().as_nanos() as f64 / 1_000.0),
                        _ => break,
                    }
                }
                lats
            }));
        }
    }
    let mut all = Vec::new();
    for t in tasks {
        if let Ok(mut v) = t.await {
            all.append(&mut v);
        }
    }
    let rps = (all.len() as f64) / start.elapsed().as_secs_f64().max(1e-6);
    drop(senders);
    for h in handles {
        h.abort();
    }
    Ok((rps, summarize_us(&mut all)))
}

#[derive(Clone, Debug)]
struct SkewResult {
    max_over_mean: f64,
    idle_replicas: usize,
    p50_ms: f64,
    p99_ms: f64,
    counts: Vec<u64>,
}

async fn bench_skew(
    addr: SocketAddr,
    cluster: &ReplicaCluster,
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    num_conns: usize,
    skewed: bool,
    total_requests: usize,
) -> io::Result<SkewResult> {
    cluster.reset_stats();
    let mut senders = Vec::with_capacity(num_conns);
    let mut handles = Vec::with_capacity(num_conns);
    for _ in 0..num_conns {
        let (s, h) = connect_h2_tls(addr, tls, Arc::clone(&client_cfg)).await?;
        senders.push(s);
        handles.push(h);
    }

    let mut schedule = Vec::with_capacity(total_requests);
    if skewed && num_conns == 8 {
        let weights: [i64; 8] = [35, 25, 7, 7, 7, 7, 6, 6];
        let total_w: i64 = weights.iter().sum();
        let mut current = [0i64; 8];
        for _ in 0..total_requests {
            let mut best = 0usize;
            for i in 0..8 {
                current[i] += weights[i];
                if current[i] > current[best] {
                    best = i;
                }
            }
            current[best] -= total_w;
            schedule.push(best);
        }
    } else {
        for i in 0..total_requests {
            schedule.push(i % num_conns);
        }
    }

    let sem = Arc::new(Semaphore::new(32));
    let seq = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::with_capacity(total_requests);
    for c_idx in schedule {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let mut sender = senders[c_idx].clone();
        let i = seq.fetch_add(1, Ordering::Relaxed);
        let work_us = if i.is_multiple_of(7) { 5_000 } else { 200 };
        tasks.push(tokio::spawn(async move {
            let _p = permit;
            let t0 = Instant::now();
            match send_one_h2(&mut sender, work_us).await {
                Ok(200) => Some(t0.elapsed().as_secs_f64() * 1_000.0),
                _ => None,
            }
        }));
    }

    let mut lats_ms = Vec::with_capacity(total_requests);
    for t in tasks {
        if let Ok(Some(ms)) = t.await {
            lats_ms.push(ms);
        }
    }
    drop(senders);
    for h in handles {
        h.abort();
    }

    let counts = cluster.request_counts();
    let sum: u64 = counts.iter().sum();
    let mean = (sum as f64) / (counts.len().max(1) as f64);
    let max_c = counts.iter().copied().max().unwrap_or(0);
    let idle = counts.iter().filter(|&&c| c == 0).count();
    lats_ms.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = lats_ms.get(lats_ms.len() / 2).copied().unwrap_or(0.0);
    let p99_idx = ((lats_ms.len() as f64) * 0.99).ceil() as usize;
    let p99_ms = lats_ms
        .get(
            p99_idx
                .saturating_sub(1)
                .min(lats_ms.len().saturating_sub(1)),
        )
        .copied()
        .unwrap_or(0.0);

    Ok(SkewResult {
        max_over_mean: if mean > 0.0 {
            (max_c as f64) / mean
        } else {
            0.0
        },
        idle_replicas: idle,
        p50_ms,
        p99_ms,
        counts,
    })
}

struct BenchDelayedWakeup {
    cold_start: Duration,
    pool: Arc<ServicePool>,
    replica_id: JobId,
    replica_addr: SocketAddr,
    coord: Mutex<Option<Arc<ScaleFromZeroCoordinator>>>,
}

impl ReplicaWakeup for BenchDelayedWakeup {
    fn ensure_replica(&self, service_id: &str) -> Result<(), WakeupError> {
        thread::sleep(self.cold_start);
        self.pool.add_replica(self.replica_id, self.replica_addr);
        if let Some(c) = self.coord.lock().unwrap().as_ref() {
            c.notify_replica_ready(service_id);
        }
        Ok(())
    }
}

async fn bench_scale_from_zero_50ms(
    tls: &BenchTlsMaterial,
    client_cfg: Arc<ClientConfig>,
    backend_addr: SocketAddr,
    samples: usize,
) -> io::Result<(f64, f64)> {
    let mut ttfbs_ms = Vec::with_capacity(samples);
    for s_idx in 0..samples {
        let pool = Arc::new(ServicePool::new(
            format!("bench-s0-{s_idx}"),
            1,
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(BenchDelayedWakeup {
            cold_start: Duration::from_millis(50),
            pool: Arc::clone(&pool),
            replica_id: JobId::new(1, 1),
            replica_addr: backend_addr,
            coord: Mutex::new(None),
        });
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: format!("bench-s0-{s_idx}"),
                tenant_id: 1,
                worker_threads: 1,
                tls: Some(ServiceTlsConfig::local_der(
                    vec![tls.leaf_cert_der.clone()],
                    tls.key_pkcs8_der.clone(),
                )),
                upstream_h2_prior_knowledge: true,
                scale_from_zero: Some((coord, wakeup as Arc<dyn ReplicaWakeup>)),
                ..ServiceRouterConfig::default()
            },
            pool,
        )?;

        let t0 = Instant::now();
        let (mut sender, h) =
            connect_h2_tls(router.local_addr(), tls, Arc::clone(&client_cfg)).await?;
        assert_eq!(send_one_h2(&mut sender, 0).await?, 200);
        ttfbs_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);

        drop(sender);
        h.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_millis(200))
            .await;
    }

    ttfbs_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = ttfbs_ms[ttfbs_ms.len() / 2];
    let p99_idx = ((ttfbs_ms.len() as f64) * 0.99).ceil() as usize;
    let p99 = ttfbs_ms[p99_idx.saturating_sub(1).min(ttfbs_ms.len() - 1)];
    Ok((p50, p99))
}

#[derive(Clone)]
struct TrialMetrics {
    direct_warm: LatencyStats,
    router_warm: LatencyStats,
    haproxy_warm: Option<LatencyStats>,
    direct_cps: f64,
    router_cps: f64,
    haproxy_cps: Option<f64>,
    direct_rps: f64,
    router_rps: f64,
    haproxy_rps: Option<f64>,
    skew_1c_passthrough: SkewResult,
    skew_1c_router: SkewResult,
    skew_1c_haproxy: Option<SkewResult>,
    skew_8s_passthrough: SkewResult,
    skew_8s_router: SkewResult,
    skew_8s_haproxy: Option<SkewResult>,
    s0_50ms_p50: f64,
    s0_50ms_p99: f64,
}

fn med_min_max(vals: &[f64]) -> (f64, f64, f64) {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    (s[s.len() / 2], s[0], s[s.len() - 1])
}

async fn run_one_trial(
    trial: usize,
    tls: &BenchTlsMaterial,
    client_cfg: &Arc<ClientConfig>,
    haproxy_enabled: bool,
) -> Result<TrialMetrics, Box<dyn std::error::Error>> {
    println!("=== TRIAL {trial}/{TRIALS} ===");

    let direct_cluster = ReplicaCluster::spawn(8, ReplicaMode::DirectTlsH2, tls).await?;
    let passthrough_cluster = ReplicaCluster::spawn(8, ReplicaMode::ProxyV2TlsH2, tls).await?;
    let h2c_cluster = ReplicaCluster::spawn(8, ReplicaMode::CleartextH2c, tls).await?;

    // Production ServiceRouter (worker_threads = 1, TLS 1.3 ring + H2, LeastInFlight) -> 8 h2c replicas.
    let router_pool = Arc::new(ServicePool::new(
        "bench-svc-router".into(),
        1,
        1,
        BalancingPolicy::LeastInFlight,
        false,
    ));
    for (i, addr) in h2c_cluster.addrs.iter().enumerate() {
        router_pool.add_replica(JobId::new(1, (i as u64) + 1), *addr);
    }
    let mut service_router = ServiceRouter::start(
        ServiceRouterConfig {
            service_id: "bench-svc-router".into(),
            tenant_id: 1,
            worker_threads: 1,
            tls: Some(ServiceTlsConfig::local_der(
                vec![tls.leaf_cert_der.clone()],
                tls.key_pkcs8_der.clone(),
            )),
            upstream_h2_prior_knowledge: true,
            ..ServiceRouterConfig::default()
        },
        router_pool,
    )?;

    // Production ProxyTierServer (SNI pass-through -> 8 ProxyV2TlsH2 replicas) for skew comparison.
    let domains = DomainConfig::new("apps.rvisor.test", "api.rvisor.test", "console.rvisor.test")?;
    let dir = Arc::new(InMemoryIngressDirectory::new(domains));
    let edge_pool = dir.register_service(ServiceSpec {
        service_id: "bench-pt".into(),
        tenant_id: 1,
        network_id: 1,
        exposure: ExposureMode::SharedProxy,
        wildcard_hostname: Some(BENCH_SNI_HOST.into()),
        public_ipv6: None,
        policy: BalancingPolicy::LeastInFlight,
        scale_from_zero: false,
    })?;
    for (i, addr) in passthrough_cluster.addrs.iter().enumerate() {
        edge_pool.add_replica(JobId::new(2, (i as u64) + 1), *addr);
    }
    let s0_noop = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig::default(),
        Arc::new(NoopReplicaWakeup),
    ));
    let mut passthrough_proxy = ProxyTierServer::start(ProxyTierConfig::default(), dir, s0_noop)?;

    // Optional same-run HAProxy 2.8 comparator (nbthread 1, TLS 1.3 + H2 -> 8 h2c replicas).
    let haproxy = if haproxy_enabled {
        match HaproxyInstance::start_l7_h2(&h2c_cluster.addrs, tls) {
            Ok(inst) => Some(inst),
            Err(err) => {
                eprintln!("WARN: HAProxy failed to start in trial {trial}: {err}");
                None
            }
        }
    } else {
        None
    };

    // 1. Warm H2 latency (N=2,000)
    let direct_warm = bench_warm_latency(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        50,
        2_000,
    )
    .await?;
    let router_warm = bench_warm_latency(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        50,
        2_000,
    )
    .await?;
    let haproxy_warm = if let Some(ref hp) = haproxy {
        Some(bench_warm_latency(hp.addr(), tls, Arc::clone(client_cfg), 50, 2_000).await?)
    } else {
        None
    };

    println!(
        "  warm_h2_us: direct=({:.1} p50, {:.1} p99) service_router=({:.1} p50, {:.1} p99, added={:+.1} us){}",
        direct_warm.p50_us,
        direct_warm.p99_us,
        router_warm.p50_us,
        router_warm.p99_us,
        router_warm.p50_us - direct_warm.p50_us,
        haproxy_warm
            .map(|h| format!(
                " haproxy28=({:.1} p50, {:.1} p99, added={:+.1} us)",
                h.p50_us,
                h.p99_us,
                h.p50_us - direct_warm.p50_us
            ))
            .unwrap_or_default()
    );

    // 2. New TLS 1.3 + H2 conns/s/core (16 concurrent clients, 1.0s)
    let (direct_cps, _) = bench_conns_per_sec(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        16,
        Duration::from_secs(1),
    )
    .await?;
    let (router_cps, _) = bench_conns_per_sec(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        16,
        Duration::from_secs(1),
    )
    .await?;
    let haproxy_cps = if let Some(ref hp) = haproxy {
        Some(
            bench_conns_per_sec(
                hp.addr(),
                tls,
                Arc::clone(client_cfg),
                16,
                Duration::from_secs(1),
            )
            .await?
            .0,
        )
    } else {
        None
    };

    println!(
        "  new_tls13_h2_cps_per_core: direct={:.1} service_router={:.1}{}",
        direct_cps,
        router_cps,
        haproxy_cps
            .map(|c| format!(" haproxy28={c:.1}"))
            .unwrap_or_default()
    );

    // 3. Multiplexed H2 reqs/s/core (16 conns x 16 streams = 256 in-flight, 1.5s)
    let (direct_rps, _) = bench_reqs_per_sec(
        direct_cluster.addrs[0],
        tls,
        Arc::clone(client_cfg),
        16,
        16,
        Duration::from_millis(1_500),
    )
    .await?;
    let (router_rps, _) = bench_reqs_per_sec(
        service_router.local_addr(),
        tls,
        Arc::clone(client_cfg),
        16,
        16,
        Duration::from_millis(1_500),
    )
    .await?;
    let haproxy_rps = if let Some(ref hp) = haproxy {
        Some(
            bench_reqs_per_sec(
                hp.addr(),
                tls,
                Arc::clone(client_cfg),
                16,
                16,
                Duration::from_millis(1_500),
            )
            .await?
            .0,
        )
    } else {
        None
    };

    println!(
        "  mux_h2_rps_per_core: direct={:.1} service_router={:.1}{}",
        direct_rps,
        router_rps,
        haproxy_rps
            .map(|r| format!(" haproxy28={r:.1}"))
            .unwrap_or_default()
    );

    // 4. 8-Replica Heterogeneous Load Skew (85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N=1,200)
    let skew_1c_passthrough = bench_skew(
        passthrough_proxy.local_addr(),
        &passthrough_cluster,
        tls,
        Arc::clone(client_cfg),
        1,
        false,
        1_200,
    )
    .await?;
    let skew_1c_router = bench_skew(
        service_router.local_addr(),
        &h2c_cluster,
        tls,
        Arc::clone(client_cfg),
        1,
        false,
        1_200,
    )
    .await?;
    let skew_1c_haproxy = if let Some(ref hp) = haproxy {
        Some(
            bench_skew(
                hp.addr(),
                &h2c_cluster,
                tls,
                Arc::clone(client_cfg),
                1,
                false,
                1_200,
            )
            .await?,
        )
    } else {
        None
    };

    let skew_8s_passthrough = bench_skew(
        passthrough_proxy.local_addr(),
        &passthrough_cluster,
        tls,
        Arc::clone(client_cfg),
        8,
        true,
        1_200,
    )
    .await?;
    let skew_8s_router = bench_skew(
        service_router.local_addr(),
        &h2c_cluster,
        tls,
        Arc::clone(client_cfg),
        8,
        true,
        1_200,
    )
    .await?;
    let skew_8s_haproxy = if let Some(ref hp) = haproxy {
        Some(
            bench_skew(
                hp.addr(),
                &h2c_cluster,
                tls,
                Arc::clone(client_cfg),
                8,
                true,
                1_200,
            )
            .await?,
        )
    } else {
        None
    };

    println!(
        "  skew_1_h2_conn: passthrough=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}) service_router=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}){}",
        skew_1c_passthrough.max_over_mean,
        skew_1c_passthrough.idle_replicas,
        skew_1c_passthrough.p50_ms,
        skew_1c_passthrough.p99_ms,
        skew_1c_passthrough.counts,
        skew_1c_router.max_over_mean,
        skew_1c_router.idle_replicas,
        skew_1c_router.p50_ms,
        skew_1c_router.p99_ms,
        skew_1c_router.counts,
        skew_1c_haproxy
            .as_ref()
            .map(|h| format!(
                " haproxy28=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms)",
                h.max_over_mean, h.idle_replicas, h.p50_ms, h.p99_ms
            ))
            .unwrap_or_default()
    );
    println!(
        "  skew_8_skewed_conns: passthrough=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}) service_router=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms, dist={:?}){}",
        skew_8s_passthrough.max_over_mean,
        skew_8s_passthrough.idle_replicas,
        skew_8s_passthrough.p50_ms,
        skew_8s_passthrough.p99_ms,
        skew_8s_passthrough.counts,
        skew_8s_router.max_over_mean,
        skew_8s_router.idle_replicas,
        skew_8s_router.p50_ms,
        skew_8s_router.p99_ms,
        skew_8s_router.counts,
        skew_8s_haproxy
            .as_ref()
            .map(|h| format!(
                " haproxy28=(max/mean={:.2}x, idle={}/8, p50={:.2}ms, p99={:.2}ms)",
                h.max_over_mean, h.idle_replicas, h.p50_ms, h.p99_ms
            ))
            .unwrap_or_default()
    );

    // 5. 50 ms Scale-From-Zero Hold p50 / p99 TTFB (7 cold-start samples per trial)
    let (s0_50ms_p50, s0_50ms_p99) =
        bench_scale_from_zero_50ms(tls, Arc::clone(client_cfg), h2c_cluster.addrs[0], 7).await?;
    println!(
        "  scale_from_zero_50ms_ttfb_ms: service_router=(p50={:.2}ms, p99={:.2}ms, overhead={:+.2}ms)",
        s0_50ms_p50,
        s0_50ms_p99,
        (s0_50ms_p50 - 50.0).max(0.0)
    );
    println!();

    let _ = passthrough_proxy.begin_node_drain(Duration::from_millis(300));
    let _ = service_router
        .drain_and_shutdown_async(Duration::from_millis(300))
        .await;
    drop(haproxy);

    Ok(TrialMetrics {
        direct_warm,
        router_warm,
        haproxy_warm,
        direct_cps,
        router_cps,
        haproxy_cps,
        direct_rps,
        router_rps,
        haproxy_rps,
        skew_1c_passthrough,
        skew_1c_router,
        skew_1c_haproxy,
        skew_8s_passthrough,
        skew_8s_router,
        skew_8s_haproxy,
        s0_50ms_p50,
        s0_50ms_p99,
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()?;

    let tls = BenchTlsMaterial::generate();
    let client_cfg = tls.client_config_h2();
    let haproxy_version = match probe_haproxy_version() {
        Ok(v) => Some(v),
        Err(reason) => {
            eprintln!("WARN: skipping HAProxy 2.8 comparator: {reason}");
            None
        }
    };

    println!("# Production ServiceRouter Benchmark (3 Back-to-Back Trials, 1 Worker Thread)");
    println!("tls_provider=rustls-ring protocol=TLS1.3+HTTP/2 replicas=8 worker_threads=1");
    match &haproxy_version {
        Some(v) => println!("haproxy_comparator=\"{v}\" (nbthread 1)"),
        None => println!("haproxy_comparator=SKIPPED"),
    }
    println!();

    let mut trials = Vec::with_capacity(TRIALS);
    for t in 1..=TRIALS {
        let m = rt.block_on(run_one_trial(
            t,
            &tls,
            &client_cfg,
            haproxy_version.is_some(),
        ))?;
        trials.push(m);
    }

    // Print 3-trial median [min-max] summary table.
    let fmt_mmm = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.1} [{min:.1}–{max:.1}] {unit}")
    };
    let fmt_mmm2 = |vals: &[f64], unit: &str| -> String {
        let (med, min, max) = med_min_max(vals);
        format!("{med:.2} [{min:.2}–{max:.2}] {unit}")
    };

    let d_p50: Vec<f64> = trials.iter().map(|t| t.direct_warm.p50_us).collect();
    let d_p99: Vec<f64> = trials.iter().map(|t| t.direct_warm.p99_us).collect();
    let r_p50: Vec<f64> = trials.iter().map(|t| t.router_warm.p50_us).collect();
    let r_p99: Vec<f64> = trials.iter().map(|t| t.router_warm.p99_us).collect();
    let r_add: Vec<f64> = trials
        .iter()
        .map(|t| t.router_warm.p50_us - t.direct_warm.p50_us)
        .collect();
    let d_cps: Vec<f64> = trials.iter().map(|t| t.direct_cps).collect();
    let r_cps: Vec<f64> = trials.iter().map(|t| t.router_cps).collect();
    let d_rps: Vec<f64> = trials.iter().map(|t| t.direct_rps).collect();
    let r_rps: Vec<f64> = trials.iter().map(|t| t.router_rps).collect();

    let s1_pt_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_passthrough.max_over_mean)
        .collect();
    let s1_pt_p99: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_passthrough.p99_ms)
        .collect();
    let s1_sr_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_1c_router.max_over_mean)
        .collect();
    let s1_sr_p99: Vec<f64> = trials.iter().map(|t| t.skew_1c_router.p99_ms).collect();

    let s8_pt_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_passthrough.max_over_mean)
        .collect();
    let s8_pt_p99: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_passthrough.p99_ms)
        .collect();
    let s8_sr_mm: Vec<f64> = trials
        .iter()
        .map(|t| t.skew_8s_router.max_over_mean)
        .collect();
    let s8_sr_p99: Vec<f64> = trials.iter().map(|t| t.skew_8s_router.p99_ms).collect();

    let s0_p50: Vec<f64> = trials.iter().map(|t| t.s0_50ms_p50).collect();
    let s0_p99: Vec<f64> = trials.iter().map(|t| t.s0_50ms_p99).collect();

    let hp_p50: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p50_us))
        .collect();
    let hp_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p99_us))
        .collect();
    let hp_add: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.haproxy_warm.map(|w| w.p50_us - t.direct_warm.p50_us))
        .collect();
    let hp_cps: Vec<f64> = trials.iter().filter_map(|t| t.haproxy_cps).collect();
    let hp_rps: Vec<f64> = trials.iter().filter_map(|t| t.haproxy_rps).collect();
    let hp_s1_mm: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_1c_haproxy.as_ref().map(|s| s.max_over_mean))
        .collect();
    let hp_s1_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_1c_haproxy.as_ref().map(|s| s.p99_ms))
        .collect();
    let hp_s8_mm: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_8s_haproxy.as_ref().map(|s| s.max_over_mean))
        .collect();
    let hp_s8_p99: Vec<f64> = trials
        .iter()
        .filter_map(|t| t.skew_8s_haproxy.as_ref().map(|s| s.p99_ms))
        .collect();

    println!("## 3-Trial Summary (Median [Min–Max])");
    println!(
        "| Metric | Direct TLS 1.3 + H2 | Production ServiceRouter (1c) | HAProxy 2.8 (nbthread 1) |"
    );
    println!("|---|---:|---:|---:|");
    println!(
        "| Warm H2 p50 | {} | {} | {} |",
        fmt_mmm(&d_p50, "us"),
        fmt_mmm(&r_p50, "us"),
        if hp_p50.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_p50, "us")
        }
    );
    println!(
        "| Warm H2 p99 | {} | {} | {} |",
        fmt_mmm(&d_p99, "us"),
        fmt_mmm(&r_p99, "us"),
        if hp_p99.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_p99, "us")
        }
    );
    println!(
        "| Added Warm p50 vs Direct | +0.0 us | {} | {} |",
        fmt_mmm(&r_add, "us"),
        if hp_add.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_add, "us")
        }
    );
    println!(
        "| New TLS 1.3+H2 conns/s/core | {} | {} | {} |",
        fmt_mmm(&d_cps, "conns/s"),
        fmt_mmm(&r_cps, "conns/s"),
        if hp_cps.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_cps, "conns/s")
        }
    );
    println!(
        "| Mux H2 reqs/s/core (256 in-flight) | {} | {} | {} |",
        fmt_mmm(&d_rps, "reqs/s"),
        fmt_mmm(&r_rps, "reqs/s"),
        if hp_rps.is_empty() {
            "SKIPPED".into()
        } else {
            fmt_mmm(&hp_rps, "reqs/s")
        }
    );
    println!(
        "| Skew 1 H2 conn (max/mean; p99) | pass-through: {}; {} | {}; {} | {} |",
        fmt_mmm2(&s1_pt_mm, "x"),
        fmt_mmm2(&s1_pt_p99, "ms"),
        fmt_mmm2(&s1_sr_mm, "x"),
        fmt_mmm2(&s1_sr_p99, "ms"),
        if hp_s1_mm.is_empty() {
            "SKIPPED".into()
        } else {
            format!(
                "{}; {}",
                fmt_mmm2(&hp_s1_mm, "x"),
                fmt_mmm2(&hp_s1_p99, "ms")
            )
        }
    );
    println!(
        "| Skew 8 skewed conns (max/mean; p99) | pass-through: {}; {} | {}; {} | {} |",
        fmt_mmm2(&s8_pt_mm, "x"),
        fmt_mmm2(&s8_pt_p99, "ms"),
        fmt_mmm2(&s8_sr_mm, "x"),
        fmt_mmm2(&s8_sr_p99, "ms"),
        if hp_s8_mm.is_empty() {
            "SKIPPED".into()
        } else {
            format!(
                "{}; {}",
                fmt_mmm2(&hp_s8_mm, "x"),
                fmt_mmm2(&hp_s8_p99, "ms")
            )
        }
    );
    println!(
        "| 50 ms Scale-From-Zero Hold TTFB (p50; p99) | N/A | {}; {} | N/A |",
        fmt_mmm2(&s0_p50, "ms"),
        fmt_mmm2(&s0_p99, "ms")
    );

    Ok(())
}
