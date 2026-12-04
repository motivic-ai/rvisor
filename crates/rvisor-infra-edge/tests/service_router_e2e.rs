#![forbid(unsafe_code)]

//! Comprehensive E2E integration tests for the production first-party `ServiceRouter`
//! (`crates/rvisor-infra-edge/src/service_router.rs`) and `rvisor-infra-edge service-router` CLI.
//!
//! Zero `#[ignore]` attributes, zero proc-macros, zero `rcgen` (pure-Rust X.509 v3 DER certs
//! signed via `ring`), ephemeral `127.0.0.1:0` sockets only, and strict bounded timeouts.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper::server::conn::http2 as h2_server;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as auto_server;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair,
};
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, ServerName};
use rvisor_infra_edge::DEFAULT_SERVICE_AUTH_REQUIRED;
use rvisor_infra_edge::api_client::{
    AsyncRemoteSignerConfig, AsyncRemoteSignerPool, RemoteSignBackend, RemoteSignScheme,
    SignPoolError, SignRequest,
};
use rvisor_infra_edge::proxy_tier::{
    BalancingPolicy, ClientIpForwardingConfig, CustomDomainState, DomainConfig, ExposureMode,
    HashKeySource, InMemoryIngressDirectory, IngressDirectory, NoopReplicaWakeup, ProxyTierConfig,
    ProxyTierServer, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator, ServicePool,
    ServiceSpec, WakeDemand, WakeupError,
};
use rvisor_infra_edge::service_domains::{
    DEFAULT_LOCAL_SERVICE_DOMAIN, ServiceUrlSpec, format_service_fqdn, format_service_label,
    is_valid_rfc1123_label, matches_wildcard_service_domain,
};
use rvisor_infra_edge::service_router::{
    ServiceAuthConfig, ServiceRouter, ServiceRouterConfig, ServiceTlsConfig, TlsKeySource,
};
use rvisor_protocol::JobId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio_rustls::TlsConnector;

const TEST_HOST: &str = "svc.apps.rvisor.test";

fn run_async<F: Future<Output = ()>>(fut: F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build test tokio runtime");
    rt.block_on(fut);
}

// ===========================================================================
// Pure-Rust X.509 v3 Self-Signed Certificate Builder (ring only, 0 proc-macros)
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
    let mut out = Vec::with_capacity(1 + 3 + val.len());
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

fn der_oid(oid_bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid_bytes)
}

fn der_bit_string(unused_bits: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + data.len());
    v.push(unused_bits);
    v.extend_from_slice(data);
    der_tlv(0x03, &v)
}

fn der_ext(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut parts = vec![der_oid(oid)];
    if critical {
        parts.push(der_tlv(0x01, &[0xff]));
    }
    parts.push(der_tlv(0x04, value));
    der_seq(&parts)
}

#[derive(Clone)]
struct EphemeralCert {
    ca_cert_der: Vec<u8>,
    cert_der: Vec<u8>,
    pkcs8_der: Vec<u8>,
    scheme: RemoteSignScheme,
}

impl EphemeralCert {
    fn generate_p256(dns_names: &[&str]) -> Self {
        let rng = SystemRandom::new();
        let (ca_cert_der, ca_kp) = generate_test_ca(&rng);
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate P-256 key");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), &rng)
            .expect("parse P-256 pkcs8");
        let pub_bytes = kp.public_key().as_ref().to_vec();
        let spki_alg = der_seq(&[
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
        ]);
        let spki = der_seq(&[spki_alg, der_bit_string(0, &pub_bytes)]);
        let cert_der = build_leaf_cert_signed_by_ca(dns_names, spki, &ca_kp, &rng);
        Self {
            ca_cert_der,
            cert_der,
            pkcs8_der: doc.as_ref().to_vec(),
            scheme: RemoteSignScheme::EcdsaP256Sha256,
        }
    }

    fn generate_p384(dns_names: &[&str]) -> Self {
        let rng = SystemRandom::new();
        let (ca_cert_der, ca_kp) = generate_test_ca(&rng);
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, &rng)
            .expect("generate P-384 key");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, doc.as_ref(), &rng)
            .expect("parse P-384 pkcs8");
        let pub_bytes = kp.public_key().as_ref().to_vec();
        let spki_alg = der_seq(&[
            der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
            der_oid(&[0x2b, 0x81, 0x04, 0x00, 0x22]),
        ]);
        let spki = der_seq(&[spki_alg, der_bit_string(0, &pub_bytes)]);
        let cert_der = build_leaf_cert_signed_by_ca(dns_names, spki, &ca_kp, &rng);
        Self {
            ca_cert_der,
            cert_der,
            pkcs8_der: doc.as_ref().to_vec(),
            scheme: RemoteSignScheme::EcdsaP384Sha384,
        }
    }

    fn generate_ed25519(dns_names: &[&str]) -> Self {
        let rng = SystemRandom::new();
        let (ca_cert_der, ca_kp) = generate_test_ca(&rng);
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate Ed25519 key");
        let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).expect("parse Ed25519 pkcs8");
        let pub_bytes = kp.public_key().as_ref().to_vec();
        let spki_alg = der_seq(&[der_oid(&[0x2b, 0x65, 0x70])]);
        let spki = der_seq(&[spki_alg, der_bit_string(0, &pub_bytes)]);
        let cert_der = build_leaf_cert_signed_by_ca(dns_names, spki, &ca_kp, &rng);
        Self {
            ca_cert_der,
            cert_der,
            pkcs8_der: doc.as_ref().to_vec(),
            scheme: RemoteSignScheme::Ed25519,
        }
    }

    fn client_tls_config(&self, alpn: &[&[u8]]) -> Arc<rustls::ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(self.ca_cert_der.clone()))
            .expect("add root CA cert");
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("tls 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Arc::new(cfg)
    }
}

fn der_cn_name(cn: &str) -> Vec<u8> {
    der_seq(&[der_set(&[der_seq(&[
        der_oid(&[0x55, 0x04, 0x03]),
        der_tlv(0x0c, cn.as_bytes()),
    ])])])
}

fn p256_sha256_sig_alg() -> Vec<u8> {
    der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])])
}

fn generate_test_ca(rng: &SystemRandom) -> (Vec<u8>, EcdsaKeyPair) {
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, rng)
        .expect("generate CA key");
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), rng)
        .expect("parse CA key");
    let pub_bytes = kp.public_key().as_ref().to_vec();
    let sig_alg = p256_sha256_sig_alg();
    let spki_alg = der_seq(&[
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
    ]);
    let spki = der_seq(&[spki_alg, der_bit_string(0, &pub_bytes)]);

    let mut serial = [0u8; 8];
    rng.fill(&mut serial).expect("serial rng");
    serial[0] = (serial[0] & 0x7f) | 0x01;

    let ca_name = der_cn_name("rvisor-test-ca");
    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"491231235959Z"),
    ]);
    let bc_ext = der_ext(
        &[0x55, 0x1d, 0x13],
        true,
        &der_seq(&[der_tlv(0x01, &[0xff])]),
    );
    // KeyUsage: keyCertSign (bit 5) + cRLSign (bit 6) = 0x06, 1 unused bit.
    let ku_ext = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(1, &[0x06]));
    let extensions = der_tlv(0xa3, &der_seq(&[bc_ext, ku_ext]));
    let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
    let tbs = der_seq(&[
        version,
        der_tlv(0x02, &serial),
        sig_alg.clone(),
        ca_name.clone(),
        validity,
        ca_name,
        spki,
        extensions,
    ]);
    let sig = kp.sign(rng, &tbs).expect("sign CA tbs");
    let cert_der = der_seq(&[tbs, sig_alg, der_bit_string(0, sig.as_ref())]);
    (cert_der, kp)
}

fn build_leaf_cert_signed_by_ca(
    dns_names: &[&str],
    spki: Vec<u8>,
    ca_kp: &EcdsaKeyPair,
    rng: &SystemRandom,
) -> Vec<u8> {
    let mut serial = [0u8; 8];
    rng.fill(&mut serial).expect("serial rng");
    serial[0] = (serial[0] & 0x7f) | 0x01;

    let sig_alg = p256_sha256_sig_alg();
    let issuer = der_cn_name("rvisor-test-ca");
    let cn = dns_names.first().copied().unwrap_or("localhost");
    let subject = der_cn_name(cn);
    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"491231235959Z"),
    ]);

    // End-entity BasicConstraints: CA = FALSE (empty SEQUENCE).
    let bc_ext = der_ext(&[0x55, 0x1d, 0x13], true, &der_seq(&[]));
    // KeyUsage: digitalSignature (bit 0) = 0x80, 7 unused bits.
    let ku_ext = der_ext(&[0x55, 0x1d, 0x0f], true, &der_bit_string(7, &[0x80]));
    let eku_ext = der_ext(
        &[0x55, 0x1d, 0x25],
        false,
        &der_seq(&[der_oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
    );
    let san_entries: Vec<Vec<u8>> = dns_names
        .iter()
        .map(|d| der_tlv(0x82, d.as_bytes()))
        .collect();
    let san_ext = der_ext(&[0x55, 0x1d, 0x11], false, &der_seq(&san_entries));
    let extensions = der_tlv(0xa3, &der_seq(&[bc_ext, ku_ext, eku_ext, san_ext]));

    let version = der_tlv(0xa0, &der_tlv(0x02, &[2]));
    let tbs = der_seq(&[
        version,
        der_tlv(0x02, &serial),
        sig_alg.clone(),
        issuer,
        validity,
        subject,
        spki,
        extensions,
    ]);

    let sig = ca_kp.sign(rng, &tbs).expect("sign leaf tbs");
    der_seq(&[tbs, sig_alg, der_bit_string(0, sig.as_ref())])
}

// ===========================================================================
// Reusable Streaming + WebSocket + gRPC-Trailers Test Backend Cluster
// ===========================================================================

struct ChannelBody {
    rx: mpsc::UnboundedReceiver<Frame<Bytes>>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(frame)) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct TestReplica {
    job_id: JobId,
    addr: SocketAddr,
    requests: Arc<AtomicU64>,
    release_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for TestReplica {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl TestReplica {
    async fn spawn(id: usize, h2_only: bool) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let requests = Arc::new(AtomicU64::new(0));
        let release_notify = Arc::new(Notify::new());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let req_bg = Arc::clone(&requests);
        let rel_bg = Arc::clone(&release_notify);

        tokio::spawn(async move {
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                if *shutdown_rx.borrow() {
                    break;
                }
                let Ok(Ok((stream, _peer))) = accepted else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let req_c = Arc::clone(&req_bg);
                let rel_c = Arc::clone(&rel_bg);

                tokio::spawn(async move {
                    let svc = service_fn(move |mut req: Request<Incoming>| {
                        let req_c = Arc::clone(&req_c);
                        let rel_c = Arc::clone(&rel_c);
                        async move {
                            req_c.fetch_add(1, Ordering::Relaxed);

                            let xff_copy = req
                                .headers()
                                .get("x-forwarded-for")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let fwd_copy = req
                                .headers()
                                .get(header::FORWARDED)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let path = req.uri().path().to_owned();

                            // 1. WebSocket upgrade echo server (`101 Switching Protocols`).
                            if path == "/ws" {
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
                                                let mut reply = format!("r{id}:").into_bytes();
                                                reply.extend_from_slice(&buf[..n]);
                                                if io.write_all(&reply).await.is_err() {
                                                    break;
                                                }
                                                let _ = io.flush().await;
                                            }
                                        }
                                    }
                                });
                                let (_tx, rx) = mpsc::unbounded_channel();
                                let mut resp = Response::new(ChannelBody { rx });
                                *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                                resp.headers_mut()
                                    .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                                resp.headers_mut().insert(
                                    header::CONNECTION,
                                    HeaderValue::from_static("Upgrade"),
                                );
                                resp.headers_mut().insert(
                                    HeaderName::from_static("x-replica-id"),
                                    HeaderValue::from(id as u64),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            // 2. SSE streaming endpoint: sends chunk 1 immediately, waits for `release_notify`, sends chunk 2.
                            if path == "/sse" {
                                let (tx, rx) = mpsc::unbounded_channel();
                                let _ = tx.send(Frame::data(Bytes::from(format!(
                                    "data: r{id}-event-1\n\n"
                                ))));
                                let rel = Arc::clone(&rel_c);
                                tokio::spawn(async move {
                                    rel.notified().await;
                                    let _ = tx.send(Frame::data(Bytes::from(format!(
                                        "data: r{id}-event-2\n\n"
                                    ))));
                                });
                                let mut resp = Response::new(ChannelBody { rx });
                                resp.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("text/event-stream"),
                                );
                                resp.headers_mut().insert(
                                    HeaderName::from_static("x-replica-id"),
                                    HeaderValue::from(id as u64),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            // 3. HTTP/2 streaming endpoint: sends chunk 1 immediately, waits for `release_notify`, sends chunk 2.
                            if path == "/h2stream" {
                                let (tx, rx) = mpsc::unbounded_channel();
                                let _ =
                                    tx.send(Frame::data(Bytes::from(format!("h2-r{id}-chunk1|"))));
                                let rel = Arc::clone(&rel_c);
                                tokio::spawn(async move {
                                    rel.notified().await;
                                    let _ = tx
                                        .send(Frame::data(Bytes::from(format!("h2-r{id}-chunk2"))));
                                });
                                let mut resp = Response::new(ChannelBody { rx });
                                resp.headers_mut().insert(
                                    HeaderName::from_static("x-replica-id"),
                                    HeaderValue::from(id as u64),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            // 4. Stuck endpoint: sends chunk 1 and holds stream open forever (tests forced drain timeout).
                            if path == "/stuck" {
                                let (tx, rx) = mpsc::unbounded_channel();
                                let _ =
                                    tx.send(Frame::data(Bytes::from(format!("stuck-r{id}-open"))));
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_secs(60)).await;
                                    drop(tx);
                                });
                                let mut resp = Response::new(ChannelBody { rx });
                                resp.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("text/event-stream"),
                                );
                                resp.headers_mut().insert(
                                    HeaderName::from_static("x-replica-id"),
                                    HeaderValue::from(id as u64),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            // 5. gRPC trailers endpoint: verifies `te: trailers` and returns `grpc-status` + `grpc-message` trailers!
                            if path == "/grpc.Test/Call" {
                                let saw_te = req
                                    .headers()
                                    .get(header::TE)
                                    .and_then(|v| v.to_str().ok())
                                    .is_some_and(|s| s.eq_ignore_ascii_case("trailers"));
                                let (tx, rx) = mpsc::unbounded_channel();
                                let _ = tx.send(Frame::data(Bytes::from_static(b"grpc-payload")));
                                let mut trailers = http::HeaderMap::new();
                                trailers.insert(
                                    HeaderName::from_static("grpc-status"),
                                    HeaderValue::from_static("0"),
                                );
                                trailers.insert(
                                    HeaderName::from_static("grpc-message"),
                                    HeaderValue::from_static(if saw_te {
                                        "ok-te"
                                    } else {
                                        "no-te"
                                    }),
                                );
                                let _ = tx.send(Frame::trailers(trailers));
                                let mut resp = Response::new(ChannelBody { rx });
                                resp.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("application/grpc"),
                                );
                                resp.headers_mut().insert(
                                    HeaderName::from_static("x-replica-id"),
                                    HeaderValue::from(id as u64),
                                );
                                return Ok::<_, Infallible>(resp);
                            }

                            // 6. Standard request with optional `x-work-ms` delay.
                            let work_ms = req
                                .headers()
                                .get("x-work-ms")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(0);
                            if work_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(work_ms)).await;
                            }

                            let (tx, rx) = mpsc::unbounded_channel();
                            let _ = tx.send(Frame::data(Bytes::from(format!("ok-r{id}"))));
                            drop(tx);
                            let mut resp = Response::new(ChannelBody { rx });
                            resp.headers_mut().insert(
                                HeaderName::from_static("x-replica-id"),
                                HeaderValue::from(id as u64),
                            );
                            if let Ok(hv) = HeaderValue::from_str(&xff_copy) {
                                resp.headers_mut()
                                    .insert(HeaderName::from_static("x-seen-xff"), hv);
                            }
                            if let Ok(hv) = HeaderValue::from_str(&fwd_copy) {
                                resp.headers_mut()
                                    .insert(HeaderName::from_static("x-seen-forwarded"), hv);
                            }
                            Ok::<_, Infallible>(resp)
                        }
                    });

                    if h2_only {
                        let mut b = h2_server::Builder::new(TokioExecutor::new());
                        b.max_concurrent_streams(1024);
                        let _ = b.serve_connection(TokioIo::new(stream), svc).await;
                    } else {
                        let mut b = auto_server::Builder::new(TokioExecutor::new());
                        b.http2().max_concurrent_streams(1024);
                        let _ = b
                            .serve_connection_with_upgrades(TokioIo::new(stream), svc)
                            .await;
                    }
                });
            }
            let _ = shutdown_rx.changed().await;
        });

        Ok(Self {
            job_id: JobId::new(1, (id as u64) + 1),
            addr,
            requests,
            release_notify,
            shutdown_tx,
        })
    }

    fn count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    fn reset_count(&self) {
        self.requests.store(0, Ordering::Relaxed);
    }
}

async fn connect_h2_tls(
    addr: SocketAddr,
    sni: &str,
    client_cfg: Arc<rustls::ClientConfig>,
) -> io::Result<(
    h2_client::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<()>,
)> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(client_cfg);
    let server_name = ServerName::try_from(sni.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("sni: {e}")))?;
    let tls_stream = connector.connect(server_name, tcp).await?;
    assert_eq!(
        tls_stream.get_ref().1.alpn_protocol(),
        Some(b"h2".as_slice()),
        "expected ALPN h2 negotiation"
    );

    let mut builder = h2_client::Builder::new(TokioExecutor::new());
    builder
        .initial_connection_window_size(4 * 1024 * 1024)
        .initial_stream_window_size(1024 * 1024);
    let (sender, conn) = builder
        .handshake(TokioIo::new(tls_stream))
        .await
        .map_err(|e| io::Error::other(format!("h2 handshake: {e}")))?;
    let handle = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((sender, handle))
}

async fn connect_h1_plain(
    addr: SocketAddr,
) -> io::Result<(
    h1_client::SendRequest<Full<Bytes>>,
    tokio::task::JoinHandle<()>,
)> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    let (sender, conn) = h1_client::handshake(TokioIo::new(tcp))
        .await
        .map_err(|e| io::Error::other(format!("h1 handshake: {e}")))?;
    let handle = tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    Ok((sender, handle))
}

// ===========================================================================
// Test 1: Full Candidate (c) Chain: ProxyTierServer -> ServiceRouter -> 8 H2 Replicas
// ===========================================================================

#[test]
fn service_router_e2e_passthrough_chain_h2_multiplex_balance_and_client_ip() {
    run_async(async {
        let cert = EphemeralCert::generate_p256(&[TEST_HOST, "*.apps.rvisor.test", "localhost"]);
        let client_cfg = cert.client_tls_config(&[b"h2"]);

        // 1. Spawn 8 real H2 backend replicas.
        let mut replicas = Vec::new();
        for i in 0..8 {
            replicas.push(TestReplica::spawn(i, true).await.expect("spawn replica"));
        }

        // 2. Start ServiceRouter (TLS 1.3 ALPN h2 + expect_proxy_v2 + anti-spoofing XFF/Forwarded).
        let svc_pool = Arc::new(ServicePool::new(
            "svc-infer".into(),
            42,
            BalancingPolicy::LeastInFlight,
            false,
        ));
        for r in &replicas {
            svc_pool.add_replica(r.job_id, r.addr);
        }

        let router_cfg = ServiceRouterConfig {
            service_id: "svc-infer".into(),
            tenant_id: 42,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 1,
            tls: Some(
                ServiceTlsConfig::local_der(vec![cert.cert_der.clone()], cert.pkcs8_der.clone())
                    .with_service_domain("apps.rvisor.test"),
            ),
            expect_proxy_v2: true,
            client_ip_forwarding: ClientIpForwardingConfig::default(),
            upstream_h2_prior_knowledge: true,
            ..ServiceRouterConfig::default()
        };
        let mut router =
            ServiceRouter::start(router_cfg, Arc::clone(&svc_pool)).expect("start ServiceRouter");

        // 3. Front ServiceRouter with production ProxyTierServer (SNI pass-through + PROXY v2)!
        let domains =
            DomainConfig::new("apps.rvisor.test", "api.rvisor.test", "console.rvisor.test")
                .expect("domains");
        let dir = Arc::new(InMemoryIngressDirectory::new(domains));
        let edge_pool = dir
            .register_service(ServiceSpec {
                service_id: "svc-infer".into(),
                tenant_id: 42,
                exposure: ExposureMode::SharedProxy,
                wildcard_hostname: Some(TEST_HOST.into()),
                public_ipv6: None,
                policy: BalancingPolicy::RoundRobin,
                scale_from_zero: false,
            })
            .expect("register service");
        edge_pool.add_replica(JobId::new(9, 1), router.local_addr());

        let s0 = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig::default(),
            Arc::new(NoopReplicaWakeup),
        ));
        let mut edge = ProxyTierServer::start(ProxyTierConfig::default(), dir, s0)
            .expect("start ProxyTierServer");

        // 4. Open ONE single TLS 1.3 + HTTP/2 connection through ProxyTierServer -> ServiceRouter!
        let (sender, conn_handle) = connect_h2_tls(edge.local_addr(), TEST_HOST, client_cfg)
            .await
            .expect("connect through full chain");

        for policy in [BalancingPolicy::LeastInFlight, BalancingPolicy::RoundRobin] {
            svc_pool.set_policy(policy.clone());
            for r in &replicas {
                r.reset_count();
            }

            // Fire 240 pipelined/concurrent requests over the SINGLE H2 connection!
            let mut handles = Vec::with_capacity(240);
            for _ in 0..240 {
                let mut s = sender.clone();
                handles.push(tokio::spawn(async move {
                    s.ready().await.expect("h2 ready");
                    let req = Request::builder()
                        .uri(format!("https://{TEST_HOST}/predict"))
                        // Attempt to spoof XFF & Forwarded — anti-spoofing MUST strip both!
                        .header("x-forwarded-for", "1.2.3.4")
                        .header("forwarded", "for=1.2.3.4")
                        .header("x-work-ms", "2")
                        .body(Full::new(Bytes::new()))
                        .unwrap();
                    let resp = s.send_request(req).await.expect("h2 send");
                    assert_eq!(resp.status(), StatusCode::OK);
                    let seen_xff = resp
                        .headers()
                        .get("x-seen-xff")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let seen_fwd = resp
                        .headers()
                        .get("x-seen-forwarded")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let _ = resp.into_body().collect().await.expect("body");
                    (seen_xff, seen_fwd)
                }));
            }

            for h in handles {
                let (seen_xff, seen_fwd) = h.await.expect("task join");
                assert_eq!(
                    seen_xff, "127.0.0.1",
                    "original client IP must reach backend with spoofed XFF stripped"
                );
                assert!(
                    seen_fwd.contains("for=127.0.0.1;proto=https") && !seen_fwd.contains("1.2.3.4"),
                    "RFC 7239 Forwarded must preserve real client IP and strip spoofing: {seen_fwd}"
                );
            }

            let counts: Vec<u64> = replicas.iter().map(TestReplica::count).collect();
            let total: u64 = counts.iter().sum();
            assert_eq!(total, 240);
            let idle = counts.iter().filter(|&&c| c == 0).count();
            let max_c = counts.iter().copied().max().unwrap_or(0);
            let mean = (total as f64) / 8.0;
            let max_over_mean = (max_c as f64) / mean;
            assert_eq!(
                idle, 0,
                "0/8 replicas must be idle under {policy:?}, got counts={counts:?}"
            );
            // A replica that finishes its handshake or a request early is picked again while
            // the burst is still being sent, so LeastInFlight is close to even, not exact.
            // Pinning the connection to one replica would give 8.0.
            assert!(
                max_over_mean <= 2.0,
                "single H2 conn load skew max/mean must be <= 2.0 under {policy:?}, got {max_over_mean:.2} counts={counts:?}"
            );
        }

        // 5. Verify gRPC request headers (`te: trailers`) & trailing headers (`grpc-status`, `grpc-message`) pass through!
        {
            let mut s = sender.clone();
            s.ready().await.expect("grpc ready");
            let req = Request::builder()
                .method("POST")
                .uri(format!("https://{TEST_HOST}/grpc.Test/Call"))
                .header("content-type", "application/grpc")
                .header("te", "trailers")
                .body(Full::new(Bytes::from_static(b"req-bytes")))
                .unwrap();
            let resp = s.send_request(req).await.expect("grpc send");
            assert_eq!(resp.status(), StatusCode::OK);
            let collected = resp.into_body().collect().await.expect("collect grpc");
            let trailers = collected.trailers().expect("gRPC trailers preserved");
            assert_eq!(trailers.get("grpc-status").unwrap(), "0");
            assert_eq!(trailers.get("grpc-message").unwrap(), "ok-te");
            assert_eq!(collected.to_bytes().as_ref(), b"grpc-payload");
        }

        let sig = router.signals();
        assert_eq!(sig.service_id, "svc-infer");
        assert_eq!(sig.total_requests, 481);
        assert_eq!(sig.ready_replicas, 8);
        assert_eq!(sig.in_flight_requests, 0);

        drop(sender);
        conn_handle.abort();
        let _ = edge.begin_node_drain(Duration::from_secs(1));
        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

// ===========================================================================
// Test 2: BoundedConsistentHash (Header & Cookie + Hot-Key Spill) & LeastLoadedReported
// ===========================================================================

#[test]
fn service_router_e2e_bounded_consistent_hash_and_least_loaded_reported() {
    run_async(async {
        let mut replicas = Vec::new();
        for i in 0..4 {
            replicas.push(TestReplica::spawn(i, false).await.expect("spawn replica"));
        }

        let pool = Arc::new(ServicePool::new(
            "svc-policies".into(),
            7,
            BalancingPolicy::BoundedConsistentHash {
                key_source: HashKeySource::Header("x-session-id".into()),
                load_bound_pct: 125,
            },
            false,
        ));
        for r in &replicas {
            pool.add_replica(r.job_id, r.addr);
        }

        let load_ttl = Duration::from_millis(120);
        let cfg = ServiceRouterConfig {
            service_id: "svc-policies".into(),
            tenant_id: 7,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 2,
            load_ttl,
            ..ServiceRouterConfig::default()
        };
        let mut router = ServiceRouter::start(cfg, Arc::clone(&pool)).expect("start router");
        let addr = router.local_addr();

        // Part A: BoundedConsistentHash for Header and Cookie key sources.
        for (source, hdr_name, hdr_val) in [
            (
                HashKeySource::Header("x-session-id".into()),
                "x-session-id",
                "hot-session-42",
            ),
            (
                HashKeySource::Cookie("rv_aff".into()),
                "cookie",
                "theme=dark; rv_aff=user-99; lang=en",
            ),
        ] {
            pool.set_policy(BalancingPolicy::BoundedConsistentHash {
                key_source: source.clone(),
                load_bound_pct: 125,
            });
            for r in &replicas {
                r.reset_count();
            }

            // 1. Unloaded affinity: 15 sequential requests pin to the exact same primary replica.
            let (mut s, h) = connect_h1_plain(addr).await.expect("connect h1");
            let mut first_replica = None;
            for _ in 0..15 {
                s.ready().await.unwrap();
                let req = Request::builder()
                    .uri("/affinity")
                    .header("host", TEST_HOST)
                    .header(hdr_name, hdr_val)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = s.send_request(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let rid: usize = resp
                    .headers()
                    .get("x-replica-id")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                let _ = resp.into_body().collect().await.unwrap();
                match first_replica {
                    None => first_replica = Some(rid),
                    Some(prev) => assert_eq!(
                        rid, prev,
                        "unloaded affinity failed for {source:?}: expected replica {prev}, got {rid}"
                    ),
                }
            }
            drop(s);
            h.abort();

            // 2. Hot-key overflow under concurrency: 16 simultaneous held requests with identical key
            //    must respect load_bound_pct = 125% (cap <= ceil(1.25 * 4) = 5) and spill!
            for r in &replicas {
                r.reset_count();
            }
            let mut tasks = Vec::with_capacity(16);
            for _ in 0..16 {
                let hdr_n = hdr_name.to_owned();
                let hdr_v = hdr_val.to_owned();
                tasks.push(tokio::spawn(async move {
                    let (mut s, h) = connect_h1_plain(addr).await.expect("connect hot");
                    s.ready().await.unwrap();
                    let req = Request::builder()
                        .uri("/hot")
                        .header("host", TEST_HOST)
                        .header(hdr_n, hdr_v)
                        .header("x-work-ms", "80")
                        .body(Full::new(Bytes::new()))
                        .unwrap();
                    let resp = s.send_request(req).await.unwrap();
                    assert_eq!(resp.status(), StatusCode::OK);
                    let rid: usize = resp
                        .headers()
                        .get("x-replica-id")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    let _ = resp.into_body().collect().await.unwrap();
                    drop(s);
                    h.abort();
                    rid
                }));
            }
            let mut per_replica: HashMap<usize, usize> = HashMap::new();
            for t in tasks {
                let rid = t.await.unwrap();
                *per_replica.entry(rid).or_insert(0) += 1;
            }
            let max_hit = per_replica.values().copied().max().unwrap_or(0);
            assert!(
                per_replica.len() >= 3 && max_hit <= 6,
                "hot-key overflow for {source:?} must spill across replicas under 125% bound, got {per_replica:?}"
            );
        }

        // Part B: LeastLoadedReported — routes strictly to lowest score, shifts dynamically,
        //         and falls back to LeastInFlight after `load_ttl` expires!
        pool.set_policy(BalancingPolicy::LeastLoadedReported {
            max_staleness_ms: load_ttl.as_millis() as u64,
        });
        pool.update_replica_load(replicas[0].job_id, 900);
        pool.update_replica_load(replicas[1].job_id, 400);
        pool.update_replica_load(replicas[2].job_id, 10);
        pool.update_replica_load(replicas[3].job_id, 700);

        let (mut s, h) = connect_h1_plain(addr).await.expect("connect llr");
        for _ in 0..8 {
            s.ready().await.unwrap();
            let req = Request::builder()
                .uri("/llr1")
                .header("host", TEST_HOST)
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = s.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let rid: usize = resp
                .headers()
                .get("x-replica-id")
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            let _ = resp.into_body().collect().await.unwrap();
            assert_eq!(
                rid, 2,
                "must route strictly to lowest reported load replica 2"
            );
        }

        // Shift scores dynamically so replica 0 is now lowest!
        pool.update_replica_load(replicas[0].job_id, 5);
        pool.update_replica_load(replicas[2].job_id, 950);
        for _ in 0..8 {
            s.ready().await.unwrap();
            let req = Request::builder()
                .uri("/llr2")
                .header("host", TEST_HOST)
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = s.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let rid: usize = resp
                .headers()
                .get("x-replica-id")
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            let _ = resp.into_body().collect().await.unwrap();
            assert_eq!(rid, 0, "must dynamically shift to newly lowest replica 0");
        }
        drop(s);
        h.abort();

        // Wait past `load_ttl` so scores expire -> must fall back to LeastInFlight across all 4 replicas!
        tokio::time::sleep(load_ttl + Duration::from_millis(50)).await;
        let mut stale_tasks = Vec::with_capacity(12);
        for _ in 0..12 {
            stale_tasks.push(tokio::spawn(async move {
                let (mut s, h) = connect_h1_plain(addr).await.unwrap();
                s.ready().await.unwrap();
                let req = Request::builder()
                    .uri("/llr-stale")
                    .header("host", TEST_HOST)
                    .header("x-work-ms", "50")
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = s.send_request(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let rid: usize = resp
                    .headers()
                    .get("x-replica-id")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                let _ = resp.into_body().collect().await.unwrap();
                drop(s);
                h.abort();
                rid
            }));
        }
        let mut stale_hits: HashMap<usize, usize> = HashMap::new();
        for t in stale_tasks {
            *stale_hits.entry(t.await.unwrap()).or_insert(0) += 1;
        }
        assert_eq!(
            stale_hits.len(),
            4,
            "expired load scores must fall back to LeastInFlight across all 4 replicas, got {stale_hits:?}"
        );

        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

// ===========================================================================
// Test 3: ServiceAuthConfig::BearerTokens Blocks Unauthenticated Scale-From-Zero
// ===========================================================================

struct CountingDelayedWakeup {
    calls: Arc<AtomicUsize>,
    delay: Duration,
    pool: Arc<ServicePool>,
    replica_id: JobId,
    replica_addr: SocketAddr,
    coord: Mutex<Option<Arc<ScaleFromZeroCoordinator>>>,
    attach_replica: bool,
}

impl ReplicaWakeup for CountingDelayedWakeup {
    fn ensure_replica(&self, service_id: &str, _demand: WakeDemand) -> Result<(), WakeupError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        std::thread::sleep(self.delay);
        if self.attach_replica {
            self.pool.add_replica(self.replica_id, self.replica_addr);
            if let Some(c) = self.coord.lock().unwrap().as_ref() {
                c.notify_replica_ready(service_id);
            }
        }
        Ok(())
    }
}

#[test]
fn service_router_e2e_bearer_auth_blocks_unauthenticated_scale_from_zero() {
    run_async(async {
        let replica = TestReplica::spawn(0, false).await.expect("spawn replica");
        let pool = Arc::new(ServicePool::new(
            "svc-auth".into(),
            11,
            BalancingPolicy::LeastInFlight,
            true,
        ));

        let wakeup_calls = Arc::new(AtomicUsize::new(0));
        let wakeup = Arc::new(CountingDelayedWakeup {
            calls: Arc::clone(&wakeup_calls),
            delay: Duration::from_millis(30),
            pool: Arc::clone(&pool),
            replica_id: replica.job_id,
            replica_addr: replica.addr,
            coord: Mutex::new(None),
            attach_replica: true,
        });
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let cfg = ServiceRouterConfig {
            service_id: "svc-auth".into(),
            tenant_id: 11,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 1,
            auth: ServiceAuthConfig::BearerTokens(vec![
                b"tok-primary-xyz".to_vec(),
                b"tok-secondary-999".to_vec(),
            ]),
            scale_from_zero: Some((Arc::clone(&coord), wakeup as Arc<dyn ReplicaWakeup>)),
            ..ServiceRouterConfig::default()
        };
        let mut router = ServiceRouter::start(cfg, Arc::clone(&pool)).expect("start router");

        // 1. Unauthenticated probes MUST get 401 + WWW-Authenticate: Bearer and trigger 0 wakeups!
        let (mut s, h) = connect_h1_plain(router.local_addr()).await.unwrap();
        for bad_auth in [None, Some("Basic dXNlcjpwYXNz"), Some("Bearer wrong-token")] {
            s.ready().await.unwrap();
            let mut rb = Request::builder().uri("/secret").header("host", TEST_HOST);
            if let Some(val) = bad_auth {
                rb = rb.header(header::AUTHORIZATION, val);
            }
            let resp = s
                .send_request(rb.body(Full::new(Bytes::new())).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                "Bearer"
            );
            let _ = resp.into_body().collect().await.unwrap();
        }
        assert_eq!(
            wakeup_calls.load(Ordering::Acquire),
            0,
            "unauthenticated requests must NEVER trigger scale-from-zero wakeup"
        );
        assert_eq!(pool.eligible_replica_count(), 0);
        assert_eq!(router.signals().rejected_auth, 3);

        // 2. Valid bearer token wakes replica from zero and succeeds with 200 OK!
        s.ready().await.unwrap();
        let req = Request::builder()
            .uri("/secret")
            .header("host", TEST_HOST)
            .header(header::AUTHORIZATION, "Bearer tok-secondary-999")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = s.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"ok-r0");
        assert_eq!(wakeup_calls.load(Ordering::Acquire), 1);
        assert_eq!(pool.eligible_replica_count(), 1);

        drop(s);
        h.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

// ===========================================================================
// Test 4: Scale-From-Zero Hold on BOTH H2 Concurrent Streams & HTTP/1.1 + 503 Timeout
// ===========================================================================

#[test]
fn service_router_e2e_scale_from_zero_h2_and_h1_coalesced_hold_and_timeout() {
    run_async(async {
        let cert = EphemeralCert::generate_p256(&[TEST_HOST, "localhost"]);
        let client_cfg = cert.client_tls_config(&[b"h2"]);
        let replica = TestReplica::spawn(0, false).await.expect("spawn replica");

        let pool = Arc::new(ServicePool::new(
            "svc-s0".into(),
            12,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_calls = Arc::new(AtomicUsize::new(0));
        let wakeup = Arc::new(CountingDelayedWakeup {
            calls: Arc::clone(&wakeup_calls),
            delay: Duration::from_millis(60),
            pool: Arc::clone(&pool),
            replica_id: replica.job_id,
            replica_addr: replica.addr,
            coord: Mutex::new(None),
            attach_replica: true,
        });
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord));

        let cfg = ServiceRouterConfig {
            service_id: "svc-s0".into(),
            tenant_id: 12,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            worker_threads: 1,
            tls: Some(
                ServiceTlsConfig::local_der(vec![cert.cert_der.clone()], cert.pkcs8_der.clone())
                    .with_service_domain("apps.rvisor.test"),
            ),
            scale_from_zero: Some((Arc::clone(&coord), wakeup as Arc<dyn ReplicaWakeup>)),
            ..ServiceRouterConfig::default()
        };
        let mut router = ServiceRouter::start(cfg, Arc::clone(&pool)).expect("start s0 router");

        // Part A: 8 concurrent HTTP/2 streams on 1 connection at 0 replicas -> doubling demand wakeups!
        let (sender, h2_conn) = connect_h2_tls(router.local_addr(), TEST_HOST, client_cfg)
            .await
            .expect("connect h2");
        let mut h2_tasks = Vec::with_capacity(8);
        for i in 0..8 {
            let mut s = sender.clone();
            h2_tasks.push(tokio::spawn(async move {
                s.ready().await.unwrap();
                let req = Request::builder()
                    .uri(format!("https://{TEST_HOST}/cold-h2-{i}"))
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = s.send_request(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(body.as_ref(), b"ok-r0");
            }));
        }
        for t in h2_tasks {
            t.await.unwrap();
        }
        let h2_wakeups = wakeup_calls.load(Ordering::Acquire);
        assert!(
            (1..=4).contains(&h2_wakeups),
            "8 concurrent H2 streams must trigger doubling wakeups (1..=4), got {h2_wakeups}"
        );
        let sig = router.signals();
        assert_eq!(sig.held_requests, 0);
        assert!(
            sig.queue_wait_p50_us >= 30_000,
            "queue_wait_p50_us should reflect cold-start hold, got {} us",
            sig.queue_wait_p50_us
        );
        drop(sender);
        h2_conn.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // Part B: 4 concurrent HTTP/1.1 requests at 0 replicas -> doubling demand wakeups!
        let pool_h1 = Arc::new(ServicePool::new(
            "svc-s0-h1".into(),
            12,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let h1_calls = Arc::new(AtomicUsize::new(0));
        let h1_wakeup = Arc::new(CountingDelayedWakeup {
            calls: Arc::clone(&h1_calls),
            delay: Duration::from_millis(50),
            pool: Arc::clone(&pool_h1),
            replica_id: replica.job_id,
            replica_addr: replica.addr,
            coord: Mutex::new(None),
            attach_replica: true,
        });
        let coord_h1 = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&h1_wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        *h1_wakeup.coord.lock().unwrap() = Some(Arc::clone(&coord_h1));

        let mut router_h1 = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-s0-h1".into(),
                tenant_id: 12,
                worker_threads: 1,
                scale_from_zero: Some((Arc::clone(&coord_h1), h1_wakeup as Arc<dyn ReplicaWakeup>)),
                ..ServiceRouterConfig::default()
            },
            pool_h1,
        )
        .expect("start h1 s0 router");
        let h1_addr = router_h1.local_addr();

        let mut h1_tasks = Vec::with_capacity(4);
        for i in 0..4 {
            h1_tasks.push(tokio::spawn(async move {
                let (mut s, h) = connect_h1_plain(h1_addr).await.unwrap();
                s.ready().await.unwrap();
                let req = Request::builder()
                    .uri(format!("/cold-h1-{i}"))
                    .header("host", TEST_HOST)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = s.send_request(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                assert_eq!(body.as_ref(), b"ok-r0");
                drop(s);
                h.abort();
            }));
        }
        for t in h1_tasks {
            t.await.unwrap();
        }
        let h1_wakeups = h1_calls.load(Ordering::Acquire);
        assert!(
            (1..=3).contains(&h1_wakeups),
            "4 concurrent HTTP/1.1 requests must trigger doubling wakeups (1..=3), got {h1_wakeups}"
        );
        let _ = router_h1
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // Part C: Hold timeout -> 503 Service Unavailable with Retry-After!
        let pool_to = Arc::new(ServicePool::new(
            "svc-s0-timeout".into(),
            12,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let to_calls = Arc::new(AtomicUsize::new(0));
        let to_wakeup = Arc::new(CountingDelayedWakeup {
            calls: Arc::clone(&to_calls),
            delay: Duration::from_millis(350),
            pool: Arc::clone(&pool_to),
            replica_id: replica.job_id,
            replica_addr: replica.addr,
            coord: Mutex::new(None),
            attach_replica: false,
        });
        let coord_to = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_millis(80),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&to_wakeup) as Arc<dyn ReplicaWakeup>,
        ));
        let mut router_to = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-s0-timeout".into(),
                tenant_id: 12,
                worker_threads: 1,
                scale_from_zero: Some((Arc::clone(&coord_to), to_wakeup as Arc<dyn ReplicaWakeup>)),
                ..ServiceRouterConfig::default()
            },
            pool_to,
        )
        .expect("start timeout router");

        let (mut s, h) = connect_h1_plain(router_to.local_addr()).await.unwrap();
        s.ready().await.unwrap();
        let t0 = Instant::now();
        let req = Request::builder()
            .uri("/timeout")
            .header("host", TEST_HOST)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = s.send_request(req).await.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            resp.headers().get(header::RETRY_AFTER).is_some(),
            "503 timeout response must include Retry-After header"
        );
        assert!(
            elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(300),
            "503 timeout should fire near cold_start_timeout=80ms, elapsed={elapsed:?}"
        );
        let _ = resp.into_body().collect().await.unwrap();
        assert_eq!(router_to.signals().rejected_503, 1);
        assert_eq!(coord_to.hold_stats().global_held_conns, 0);

        drop(s);
        h.abort();
        let _ = router_to
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

// ===========================================================================
// Test 5: Long-Lived WebSocket + SSE + H2 Stream Draining + Straggler Timeout + Router GOAWAY
// ===========================================================================

#[test]
fn service_router_e2e_websocket_sse_h2_stream_graceful_replica_and_router_drain() {
    run_async(async {
        let cert = EphemeralCert::generate_p256(&[TEST_HOST, "localhost"]);
        let h2_client_cfg = cert.client_tls_config(&[b"h2"]);

        let r0 = TestReplica::spawn(0, false).await.expect("spawn r0");
        let r1 = TestReplica::spawn(1, false).await.expect("spawn r1");
        let r2 = TestReplica::spawn(2, false).await.expect("spawn r2");

        let pool = Arc::new(ServicePool::new(
            "svc-drain".into(),
            20,
            BalancingPolicy::LeastInFlight,
            false,
        ));
        // Start with only r0 so our 3 long-lived streams (WebSocket, SSE, H2 stream) all pin to r0.
        pool.add_replica(r0.job_id, r0.addr);

        let mut router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-drain".into(),
                tenant_id: 20,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                worker_threads: 2,
                tls: None, // Cleartext auto_server handles HTTP/1.1 WS + SSE + h2c prior knowledge!
                ..ServiceRouterConfig::default()
            },
            Arc::clone(&pool),
        )
        .expect("start drain router");
        let addr = router.local_addr();

        // 1. Open active WebSocket (`101 Switching Protocols`) on r0.
        let (mut ws_sender, ws_conn) = connect_h1_plain(addr).await.unwrap();
        ws_sender.ready().await.unwrap();
        let ws_req = Request::builder()
            .uri("/ws")
            .header("host", TEST_HOST)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut ws_resp = ws_sender.send_request(ws_req).await.unwrap();
        assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(ws_resp.headers().get("x-replica-id").unwrap(), "0");
        let mut ws_io = TokioIo::new(hyper::upgrade::on(&mut ws_resp).await.unwrap());
        ws_io.write_all(b"ping1").await.unwrap();
        let mut ws_buf = [0u8; 64];
        let n = ws_io.read(&mut ws_buf).await.unwrap();
        assert_eq!(&ws_buf[..n], b"r0:ping1");

        // 2. Open active SSE (`text/event-stream`) on r0 and verify chunk 1 arrives IMMEDIATELY before EOF!
        let (mut sse_sender, sse_conn) = connect_h1_plain(addr).await.unwrap();
        sse_sender.ready().await.unwrap();
        let sse_req = Request::builder()
            .uri("/sse")
            .header("host", TEST_HOST)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut sse_resp = sse_sender.send_request(sse_req).await.unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert_eq!(
            sse_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        let first_sse = tokio::time::timeout(Duration::from_secs(2), sse_resp.body_mut().frame())
            .await
            .expect("SSE chunk 1 must stream immediately without waiting for EOF")
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(first_sse.as_ref(), b"data: r0-event-1\n\n");

        // 3. Open active HTTP/2 (`h2c` prior knowledge) streaming response on r0!
        let h2_tcp = TcpStream::connect(addr).await.unwrap();
        let _ = h2_tcp.set_nodelay(true);
        let (mut h2_sender, h2_conn_fut) =
            h2_client::handshake(TokioExecutor::new(), TokioIo::new(h2_tcp))
                .await
                .unwrap();
        let h2_conn = tokio::spawn(async move {
            let _ = h2_conn_fut.await;
        });
        h2_sender.ready().await.unwrap();
        let h2_req = Request::builder()
            .uri(format!("http://{TEST_HOST}/h2stream"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut h2_resp = h2_sender.send_request(h2_req).await.unwrap();
        assert_eq!(h2_resp.status(), StatusCode::OK);
        let first_h2 = tokio::time::timeout(Duration::from_secs(2), h2_resp.body_mut().frame())
            .await
            .expect("H2 chunk 1 must stream immediately")
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(first_h2.as_ref(), b"h2-r0-chunk1|");

        // Confirm all 3 leases are currently active on r0!
        assert_eq!(router.signals().in_flight_requests, 3);

        // 4. Add r1 and start draining r0 concurrently!
        pool.add_replica(r1.job_id, r1.addr);
        let r0_id = r0.job_id;
        let router_ref = &router;
        let drain_fut = router_ref.begin_replica_drain_async(r0_id, Duration::from_secs(5));
        let verify_and_finish = async {
            // Brief yield so `begin_replica_drain_async` marks r0 Draining first.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let sig = router_ref.signals();
            assert_eq!(sig.draining_replicas, 1);
            assert_eq!(sig.ready_replicas, 1);

            // All 10 new requests MUST route exclusively to r1 (0 to draining r0)!
            let (mut new_s, new_h) = connect_h1_plain(addr).await.unwrap();
            for _ in 0..10 {
                new_s.ready().await.unwrap();
                let req = Request::builder()
                    .uri("/new-traffic")
                    .header("host", TEST_HOST)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let resp = new_s.send_request(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(
                    resp.headers().get("x-replica-id").unwrap(),
                    "1",
                    "draining replica 0 must receive zero new requests"
                );
                let _ = resp.into_body().collect().await.unwrap();
            }
            drop(new_s);
            new_h.abort();

            // Active WebSocket on draining r0 still exchanges frames cleanly!
            ws_io.write_all(b"during-drain").await.unwrap();
            let n2 = ws_io.read(&mut ws_buf).await.unwrap();
            assert_eq!(&ws_buf[..n2], b"r0:during-drain");

            // Now let all 3 long-lived streams on r0 complete cleanly!
            r0.release_notify.notify_waiters();
            let second_sse = sse_resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(second_sse.as_ref(), b"data: r0-event-2\n\n");

            let second_h2 = h2_resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(second_h2.as_ref(), b"h2-r0-chunk2");

            let _ = ws_io.shutdown().await;
            drop(ws_io);
            drop(ws_sender);
            drop(sse_sender);
            drop(h2_sender);
            ws_conn.abort();
            sse_conn.abort();
            h2_conn.abort();
        };

        let (report, ()) = join2(drain_fut, verify_and_finish).await;
        assert_eq!(report.replica_id, r0.job_id);
        assert_eq!(
            report.drained_gracefully, 3,
            "WebSocket + SSE + H2 stream must all drain gracefully: {report:?}"
        );
        assert_eq!(report.forcibly_reset, 0);

        // 5. Forced straggler termination at `drain_timeout` (replica r2 stuck stream, while r1 stays healthy!).
        pool.remove_replica(r1.job_id);
        pool.add_replica(r2.job_id, r2.addr);
        let (mut stuck_s, stuck_h) = connect_h1_plain(addr).await.unwrap();
        stuck_s.ready().await.unwrap();
        let stuck_req = Request::builder()
            .uri("/stuck")
            .header("host", TEST_HOST)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut stuck_resp = stuck_s.send_request(stuck_req).await.unwrap();
        let stuck_first = stuck_resp
            .body_mut()
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(stuck_first.as_ref(), b"stuck-r2-open");

        pool.add_replica(r1.job_id, r1.addr);
        let forced_report = router
            .begin_replica_drain_async(r2.job_id, Duration::from_millis(120))
            .await;
        assert_eq!(forced_report.drained_gracefully, 0);
        assert_eq!(forced_report.forcibly_reset, 1);
        assert!(
            forced_report.elapsed >= Duration::from_millis(100)
                && forced_report.elapsed < Duration::from_secs(2),
            "forced drain must fire at drain_timeout: {forced_report:?}"
        );
        // Client reads error/EOF on the forcibly terminated stuck stream immediately.
        let next_frame =
            tokio::time::timeout(Duration::from_secs(1), stuck_resp.body_mut().frame())
                .await
                .expect("cancelled stuck stream must terminate immediately");
        assert!(
            matches!(next_frame, None | Some(Err(_))),
            "expected stream termination after forced drain, got {next_frame:?}"
        );
        drop(stuck_s);
        stuck_h.abort();
        let _ = router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // 6. Router self-upgrade `drain_and_shutdown` sending HTTP/2 GOAWAY(NO_ERROR) cleanly!
        let pool_tls = Arc::new(ServicePool::new(
            "svc-goaway".into(),
            20,
            BalancingPolicy::LeastInFlight,
            false,
        ));
        pool_tls.add_replica(r1.job_id, r1.addr);
        let mut tls_router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-goaway".into(),
                tenant_id: 20,
                worker_threads: 1,
                tls: Some(
                    ServiceTlsConfig::local_der(
                        vec![cert.cert_der.clone()],
                        cert.pkcs8_der.clone(),
                    )
                    .with_service_domain("apps.rvisor.test"),
                ),
                upstream_h2_prior_knowledge: true,
                ..ServiceRouterConfig::default()
            },
            pool_tls,
        )
        .expect("start tls goaway router");
        let tls_addr = tls_router.local_addr();

        let (mut h2_s, h2_h) = connect_h2_tls(tls_addr, TEST_HOST, h2_client_cfg)
            .await
            .unwrap();
        h2_s.ready().await.unwrap();
        let inflight_req = Request::builder()
            .uri(format!("https://{TEST_HOST}/h2stream"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut inflight_resp = h2_s.send_request(inflight_req).await.unwrap();
        let c1 = inflight_resp
            .body_mut()
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(c1.as_ref(), b"h2-r1-chunk1|");

        // Trigger router drain_and_shutdown while the H2 stream is mid-flight!
        let shutdown_fut = tls_router.drain_and_shutdown_async(Duration::from_secs(3));
        let client_finish = async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            // New TCP connections must already be refused after listener drop.
            assert!(
                TcpStream::connect(tls_addr).await.is_err(),
                "listener must reject new connections during drain_and_shutdown"
            );
            // Finish the in-flight H2 stream cleanly — GOAWAY allows active streams to finish!
            r1.release_notify.notify_waiters();
            let c2 = inflight_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            assert_eq!(c2.as_ref(), b"h2-r1-chunk2");
            // After GOAWAY + active stream completion, the H2 connection closes cleanly.
            let _ = tokio::time::timeout(Duration::from_secs(1), h2_h).await;
            drop(h2_s);
        };

        let (router_report, ()) = join2(shutdown_fut, client_finish).await;
        assert_eq!(router_report.service_id, "svc-goaway");
        assert!(router_report.drained_gracefully >= 1);
        assert_eq!(router_report.forcibly_reset, 0);
    });
}

async fn join2<A, B, FA, FB>(a: FA, b: FB) -> (A, B)
where
    FA: Future<Output = A>,
    FB: Future<Output = B>,
{
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    let mut out_a: Option<A> = None;
    let mut out_b: Option<B> = None;
    std::future::poll_fn(|cx| {
        if out_a.is_none()
            && let Poll::Ready(val) = a.as_mut().poll(cx)
        {
            out_a = Some(val);
        }
        if out_b.is_none()
            && let Poll::Ready(val) = b.as_mut().poll(cx)
        {
            out_b = Some(val);
        }
        if out_a.is_some() && out_b.is_some() {
            Poll::Ready((out_a.take().unwrap(), out_b.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}

// ===========================================================================
// Test 6: Remote TLS 1.3 Signing via AsyncRemoteSignerPool (Zero Local Private Key)
// ===========================================================================

struct InMemoryRemoteSignerBackend {
    scheme: RemoteSignScheme,
    pkcs8_der: Vec<u8>,
}

impl RemoteSignBackend for InMemoryRemoteSignerBackend {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError> {
        if request.scheme != self.scheme {
            return Err(SignPoolError::BackendFailed(format!(
                "scheme mismatch: expected {:?}, got {:?}",
                self.scheme, request.scheme
            )));
        }
        let rng = SystemRandom::new();
        match self.scheme {
            RemoteSignScheme::EcdsaP256Sha256 => {
                let kp = EcdsaKeyPair::from_pkcs8(
                    &ECDSA_P256_SHA256_ASN1_SIGNING,
                    &self.pkcs8_der,
                    &rng,
                )
                .map_err(|_| SignPoolError::BackendFailed("invalid P-256 key".into()))?;
                let sig = kp
                    .sign(&rng, &request.payload)
                    .map_err(|_| SignPoolError::BackendFailed("P-256 sign failed".into()))?;
                Ok(sig.as_ref().to_vec())
            }
            RemoteSignScheme::EcdsaP384Sha384 => {
                let kp = EcdsaKeyPair::from_pkcs8(
                    &ECDSA_P384_SHA384_ASN1_SIGNING,
                    &self.pkcs8_der,
                    &rng,
                )
                .map_err(|_| SignPoolError::BackendFailed("invalid P-384 key".into()))?;
                let sig = kp
                    .sign(&rng, &request.payload)
                    .map_err(|_| SignPoolError::BackendFailed("P-384 sign failed".into()))?;
                Ok(sig.as_ref().to_vec())
            }
            RemoteSignScheme::Ed25519 => {
                let kp = Ed25519KeyPair::from_pkcs8(&self.pkcs8_der)
                    .map_err(|_| SignPoolError::BackendFailed("invalid Ed25519 key".into()))?;
                Ok(kp.sign(&request.payload).as_ref().to_vec())
            }
        }
    }
}

#[test]
fn service_router_e2e_remote_tls13_signer_zero_local_private_key() {
    run_async(async {
        let replica = TestReplica::spawn(0, true).await.expect("spawn h2 replica");

        for cert in [
            EphemeralCert::generate_p256(&[TEST_HOST]),
            EphemeralCert::generate_p384(&[TEST_HOST]),
            EphemeralCert::generate_ed25519(&[TEST_HOST]),
        ] {
            let backend = Arc::new(InMemoryRemoteSignerBackend {
                scheme: cert.scheme,
                pkcs8_der: cert.pkcs8_der.clone(),
            });
            let signer_pool = Arc::new(
                AsyncRemoteSignerPool::start(AsyncRemoteSignerConfig::default(), backend)
                    .expect("start AsyncRemoteSignerPool"),
            );

            let pool = Arc::new(ServicePool::new(
                "svc-remote-tls".into(),
                99,
                BalancingPolicy::LeastInFlight,
                false,
            ));
            pool.add_replica(replica.job_id, replica.addr);

            // Notice: ServiceRouter receives ONLY the public cert DER + AsyncRemoteSignerPool!
            // ZERO private key material is ever handed to ServiceRouter!
            let mut router = ServiceRouter::start(
                ServiceRouterConfig {
                    service_id: "svc-remote-tls".into(),
                    tenant_id: 99,
                    worker_threads: 1,
                    tls: Some(
                        ServiceTlsConfig::remote_signer(
                            vec![cert.cert_der.clone()],
                            Arc::clone(&signer_pool),
                            99,
                            TEST_HOST,
                            777,
                        )
                        .with_service_domain("apps.rvisor.test"),
                    ),
                    upstream_h2_prior_knowledge: true,
                    ..ServiceRouterConfig::default()
                },
                pool,
            )
            .expect("start remote-signer router");

            let client_cfg = cert.client_tls_config(&[b"h2"]);
            let (mut sender, conn) = connect_h2_tls(router.local_addr(), TEST_HOST, client_cfg)
                .await
                .expect("TLS 1.3 + H2 handshake via AsyncRemoteSignerPool");
            sender.ready().await.unwrap();
            let req = Request::builder()
                .uri(format!("https://{TEST_HOST}/remote-signed"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), b"ok-r0");

            let stats = signer_pool.stats();
            assert_eq!(
                stats.completed, 1,
                "TLS 1.3 CertificateVerify for {:?} must complete via AsyncRemoteSignerPool: {stats:?}",
                cert.scheme
            );
            assert_eq!(stats.rejected_prefix, 0);
            assert_eq!(stats.failed, 0);

            drop(sender);
            conn.abort();
            let _ = router
                .drain_and_shutdown_async(Duration::from_secs(1))
                .await;
        }
    });
}

// ===========================================================================
// Test 7: CLI Entrypoint Smoke (`rvisor-infra-edge service-router`)
// ===========================================================================

#[test]
fn service_router_cli_subcommand_smoke() {
    let tmp = std::env::temp_dir().join(format!(
        "rvisor-edge-sr-smoke-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).expect("create temp dir");
    let tok_file = tmp.join("bearer.token");
    std::fs::write(&tok_file, "smoke-tok").expect("write bearer token");
    let tok_path = tok_file.to_string_lossy().into_owned();
    let args: Vec<String> = vec![
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "cli-smoke",
        "--policy",
        "least-in-flight",
        "--backend",
        "127.0.0.1:9",
        "--drain-timeout-ms",
        "100",
        "--expect-proxy-v2",
        "--bearer-token-file",
        &tok_path,
        "--run-ms",
        "25",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let res = rvisor_infra_edge::run_cli(&args);
    let _ = std::fs::remove_dir_all(&tmp);
    res.expect("service-router CLI smoke must succeed");
}

// ===========================================================================
// Test 8: Issue #210 Service URLs, Multi-Cert SNI and the Router's Host Check Driven by
//         an `IngressDirectory` (TLS 1.3 + HTTP/2 & Cleartext)
// ===========================================================================

#[test]
fn service_router_e2e_issue210_service_urls_multi_cert_sni_and_custom_domain_lifecycle() {
    // Part A: Single-label generated URL formatting, >63-byte truncation, invalid inputs, wildcard matching.
    let short_no_env = ServiceUrlSpec::new("Acme", None, "Billing", "Web");
    assert_eq!(
        format_service_fqdn(&short_no_env, DEFAULT_LOCAL_SERVICE_DOMAIN).unwrap(),
        "acme--billing--web.svc.rvisor.local"
    );

    let short_with_env = ServiceUrlSpec::new("acme", Some("prod"), "billing", "api");
    let generated_fqdn =
        format_service_fqdn(&short_with_env, DEFAULT_LOCAL_SERVICE_DOMAIN).unwrap();
    assert_eq!(generated_fqdn, "acme--prod--billing--api.svc.rvisor.local");
    assert!(matches_wildcard_service_domain(
        &generated_fqdn,
        DEFAULT_LOCAL_SERVICE_DOMAIN
    ));
    assert!(matches_wildcard_service_domain(
        "ACME--PROD--BILLING--API.SVC.RVISOR.LOCAL.",
        "Svc.Rvisor.Local."
    ));
    assert!(!matches_wildcard_service_domain(
        "a.b.svc.rvisor.local",
        DEFAULT_LOCAL_SERVICE_DOMAIN
    ));

    let long_a = ServiceUrlSpec::new(
        "enterprise-customer-tenant",
        Some("staging-us-west-2"),
        "realtime-model-serving-gateway",
        "pool-alpha",
    );
    let long_b = ServiceUrlSpec::new(
        "enterprise-customer-tenant",
        Some("staging-us-west-2"),
        "realtime-model-serving-gateway",
        "pool-beta",
    );
    let label_a = format_service_label(&long_a).unwrap();
    let label_b = format_service_label(&long_b).unwrap();
    assert!(label_a.len() <= 63 && is_valid_rfc1123_label(&label_a));
    assert!(label_b.len() <= 63 && is_valid_rfc1123_label(&label_b));
    assert_ne!(label_a, label_b);
    assert_eq!(label_a, format_service_label(&long_a).unwrap());
    assert!(format_service_label(&ServiceUrlSpec::new("acme", Some(""), "app", "web")).is_err());
    assert!(format_service_label(&ServiceUrlSpec::new("---", None, "app", "web")).is_err());

    // Part B: Full live TLS 1.3 SNI + HTTP/2 & cleartext lifecycle on a SINGLE ServiceRouter.
    run_async(async {
        let replica = TestReplica::spawn(0, false).await.expect("spawn replica");

        // The in-memory directory stands in for `ApiIngressDirectory` (`/v1/ingress/lookup`):
        // the router only asks it which service a host is, and keeps no copy of its own.
        let directory = Arc::new(InMemoryIngressDirectory::new(
            DomainConfig::new(
                DEFAULT_LOCAL_SERVICE_DOMAIN,
                "api.rvisor.local",
                "console.rvisor.local",
            )
            .expect("domain config"),
        ));
        let spec = |service_id: &str, tenant_id, host: &str| ServiceSpec {
            service_id: service_id.into(),
            tenant_id,
            exposure: ExposureMode::SharedProxy,
            wildcard_hostname: Some(host.into()),
            public_ipv6: None,
            policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: false,
        };
        let pool = directory
            .register_service(spec("svc-urls", 42, &generated_fqdn))
            .expect("register svc-urls");
        let other_fqdn = format_service_fqdn(
            &ServiceUrlSpec::new("other", None, "app", "web"),
            DEFAULT_LOCAL_SERVICE_DOMAIN,
        )
        .unwrap();
        directory
            .register_service(spec("svc-other", 99, &other_fqdn))
            .expect("register svc-other");
        let hosts: Arc<dyn IngressDirectory> = directory.clone();

        // Distinct trust roots prove the EXACT certificate chosen by TLS SNI!
        let wildcard_cert = EphemeralCert::generate_p256(&["*.svc.rvisor.local"]);
        let custom_domain_local = "api.acme-tenant.test";
        let custom_cert_local = EphemeralCert::generate_p256(&[custom_domain_local]);
        let custom_domain_remote = "remote.acme-tenant.test";
        let custom_cert_remote = EphemeralCert::generate_ed25519(&[custom_domain_remote]);

        let remote_backend = Arc::new(InMemoryRemoteSignerBackend {
            scheme: custom_cert_remote.scheme,
            pkcs8_der: custom_cert_remote.pkcs8_der.clone(),
        });
        let signer_pool = Arc::new(
            AsyncRemoteSignerPool::start(AsyncRemoteSignerConfig::default(), remote_backend)
                .expect("start remote signer pool"),
        );

        pool.add_replica(replica.job_id, replica.addr);

        // Pre-install custom_cert_local BEFORE proof completes to verify cert presence
        // NEVER bypasses proof-of-ownership!
        let tls_cfg = ServiceTlsConfig::local_der(
            vec![wildcard_cert.cert_der.clone()],
            wildcard_cert.pkcs8_der.clone(),
        )
        .with_service_domain(DEFAULT_LOCAL_SERVICE_DOMAIN)
        .with_custom_domain_cert(
            custom_domain_local,
            TlsKeySource::LocalDer {
                cert_chain_der: vec![custom_cert_local.cert_der.clone()],
                private_key_der: custom_cert_local.pkcs8_der.clone(),
            },
        );

        let mut tls_router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-urls".into(),
                tenant_id: 42,
                worker_threads: 1,
                tls: Some(tls_cfg),
                ..ServiceRouterConfig::default()
            }
            .with_service_hosts(Arc::clone(&hosts)),
            Arc::clone(&pool),
        )
        .expect("start multi-cert TLS ServiceRouter");

        let mut plain_router = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-urls".into(),
                tenant_id: 42,
                worker_threads: 1,
                ..ServiceRouterConfig::default()
            }
            .with_service_hosts(Arc::clone(&hosts)),
            Arc::clone(&pool),
        )
        .expect("start cleartext ServiceRouter");

        let wildcard_client = wildcard_cert.client_tls_config(&[b"h2"]);
        let custom_local_client = custom_cert_local.client_tls_config(&[b"h2"]);
        let custom_remote_client = custom_cert_remote.client_tls_config(&[b"h2"]);

        // 1. Ownership pending -> the directory says unverified -> TLS & HTTP both refuse.
        let pending_local = directory
            .request_custom_domain(custom_domain_local, "svc-urls", 42, 1)
            .expect("request local custom domain");
        let CustomDomainState::PendingOwnership {
            expected_txt_value: txt_local,
            ..
        } = pending_local.state
        else {
            panic!("custom domain must start pending");
        };

        assert!(
            connect_h2_tls(
                tls_router.local_addr(),
                custom_domain_local,
                Arc::clone(&custom_local_client),
            )
            .await
            .is_err(),
            "unverified custom domain MUST fail closed at TLS SNI handshake"
        );
        assert!(
            connect_h2_tls(
                tls_router.local_addr(),
                "a.b.svc.rvisor.local",
                Arc::clone(&wildcard_client),
            )
            .await
            .is_err(),
            "multi-label subdomain under service_domain MUST be rejected"
        );
        assert!(
            connect_h2_tls(
                tls_router.local_addr(),
                &other_fqdn,
                Arc::clone(&wildcard_client),
            )
            .await
            .is_err(),
            "another service's generated URL MUST be rejected at TLS SNI"
        );

        let (mut plain_s, plain_h) = connect_h1_plain(plain_router.local_addr()).await.unwrap();
        for (host, reason) in [
            (custom_domain_local, &b"custom domain not verified"[..]),
            (other_fqdn.as_str(), &b"unknown service host"[..]),
            ("nobody.example.test", &b"unknown service host"[..]),
        ] {
            plain_s.ready().await.unwrap();
            let resp = plain_s
                .send_request(
                    Request::builder()
                        .uri("/refused")
                        .header(header::HOST, host)
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{host}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), reason, "{host}");
        }
        assert_eq!(replica.count(), 0, "refused hosts must never reach replica");

        // Generated URL works via wildcard cert right now!
        let (mut gen_s, gen_h) = connect_h2_tls(
            tls_router.local_addr(),
            &generated_fqdn,
            Arc::clone(&wildcard_client),
        )
        .await
        .expect("generated FQDN handshake via wildcard cert");
        gen_s.ready().await.unwrap();
        let gen_resp = gen_s
            .send_request(
                Request::builder()
                    .uri(format!("https://{generated_fqdn}/generated"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gen_resp.status(), StatusCode::OK);
        assert_eq!(
            gen_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"ok-r0"
        );
        drop(gen_s);
        gen_h.abort();

        // 2. Ownership verified -> SAME ServiceRouter now serves per-domain cert AND wildcard cert.
        directory
            .verify_custom_domain_txt(custom_domain_local, 42, &[txt_local.as_str()], 2)
            .expect("verify local custom domain");

        // Connect using client trusting ONLY custom_cert_local's CA -> proves per-domain cert selected!
        let (mut custom_s, custom_h) = connect_h2_tls(
            tls_router.local_addr(),
            "API.ACME-TENANT.TEST",
            Arc::clone(&custom_local_client),
        )
        .await
        .expect("verified custom domain handshake via per-domain cert");
        custom_s.ready().await.unwrap();
        let custom_resp = custom_s
            .send_request(
                Request::builder()
                    .uri(format!("https://{custom_domain_local}/custom-ok"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(custom_resp.status(), StatusCode::OK);
        assert_eq!(
            custom_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"ok-r0"
        );

        // Generated URL STILL works alongside the verified custom domain!
        let (mut gen_s2, gen_h2) = connect_h2_tls(
            tls_router.local_addr(),
            &generated_fqdn,
            Arc::clone(&wildcard_client),
        )
        .await
        .expect("generated URL remains active after custom domain added");
        gen_s2.ready().await.unwrap();
        let gen_resp2 = gen_s2
            .send_request(
                Request::builder()
                    .uri(format!("https://{generated_fqdn}/still-active"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gen_resp2.status(), StatusCode::OK);
        let _ = gen_resp2.into_body().collect().await.unwrap();
        drop(gen_s2);
        gen_h2.abort();

        // 3. Dynamically attach a RemoteSigner per-domain cert on the SAME running ServiceRouter!
        let pending_remote = directory
            .request_custom_domain(custom_domain_remote, "svc-urls", 42, 3)
            .expect("request remote custom domain");
        let CustomDomainState::PendingOwnership {
            expected_txt_value: txt_remote,
            ..
        } = pending_remote.state
        else {
            panic!("custom domain must start pending");
        };
        directory
            .verify_custom_domain_txt(custom_domain_remote, 42, &[txt_remote.as_str()], 4)
            .expect("verify remote custom domain");
        tls_router
            .upsert_custom_domain_cert(
                custom_domain_remote,
                &TlsKeySource::RemoteSigner {
                    cert_chain_der: vec![custom_cert_remote.cert_der.clone()],
                    signer_pool: Arc::clone(&signer_pool),
                    tenant_id: 42,
                    hostname: custom_domain_remote.to_owned(),
                    cert_id: 7002,
                },
            )
            .expect("install live RemoteSigner per-domain cert");

        let (mut rem_s, rem_h) = connect_h2_tls(
            tls_router.local_addr(),
            custom_domain_remote,
            Arc::clone(&custom_remote_client),
        )
        .await
        .expect("remote-signed custom domain handshake");
        rem_s.ready().await.unwrap();
        let rem_resp = rem_s
            .send_request(
                Request::builder()
                    .uri(format!("https://{custom_domain_remote}/remote-custom"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rem_resp.status(), StatusCode::OK);
        let _ = rem_resp.into_body().collect().await.unwrap();
        assert_eq!(signer_pool.stats().completed, 1);
        drop(rem_s);
        rem_h.abort();

        // Removing a custom domain's cert never disables the generated URL.
        assert!(tls_router.remove_custom_domain_cert(custom_domain_remote));
        assert!(
            connect_h2_tls(
                tls_router.local_addr(),
                custom_domain_remote,
                Arc::clone(&custom_remote_client),
            )
            .await
            .is_err()
        );

        // 4. Revoked in the directory -> refused at once, even on an ALREADY-OPEN H2 connection,
        //    although the router still holds the domain's certificate.
        directory
            .revoke_custom_domain(custom_domain_local, 42, 5, 60_000)
            .expect("revoke local custom domain");
        custom_s.ready().await.unwrap();
        let after_revoke = custom_s
            .send_request(
                Request::builder()
                    .uri(format!("https://{custom_domain_local}/after-revoke"))
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_revoke.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            after_revoke
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"custom domain revoked"
        );
        drop(custom_s);
        custom_h.abort();

        assert!(
            connect_h2_tls(
                tls_router.local_addr(),
                custom_domain_local,
                Arc::clone(&custom_local_client),
            )
            .await
            .is_err(),
            "revoked custom domain MUST be rejected at TLS SNI"
        );
        plain_s.ready().await.unwrap();
        let resp = plain_s
            .send_request(
                Request::builder()
                    .uri("/revoked")
                    .header(header::HOST, custom_domain_local)
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let _ = resp.into_body().collect().await.unwrap();
        drop(plain_s);
        plain_h.abort();

        let _ = tls_router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
        let _ = plain_router
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}

// ===========================================================================
// Test 9: Issue #210 `DEFAULT_SERVICE_AUTH_REQUIRED` Single-Constant Default &
//         Fail-Closed Empty Token List
// ===========================================================================

#[test]
fn service_router_e2e_issue210_default_service_auth_constant_and_fail_closed_empty_tokens() {
    const { assert!(DEFAULT_SERVICE_AUTH_REQUIRED) };

    run_async(async {
        let replica = TestReplica::spawn(0, false).await.expect("spawn replica");

        // 1. Default service auth with EMPTY token list MUST fail closed with 401 and
        //    never touch the pool or wake from zero!
        let pool_empty = Arc::new(ServicePool::new(
            "svc-default-auth-empty".into(),
            51,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup_calls_empty = Arc::new(AtomicUsize::new(0));
        let wakeup_empty = Arc::new(CountingDelayedWakeup {
            calls: Arc::clone(&wakeup_calls_empty),
            delay: Duration::from_millis(10),
            pool: Arc::clone(&pool_empty),
            replica_id: replica.job_id,
            replica_addr: replica.addr,
            coord: Mutex::new(None),
            attach_replica: true,
        });
        let coord_empty = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout: Duration::from_secs(2),
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup_empty) as Arc<dyn ReplicaWakeup>,
        ));
        *wakeup_empty.coord.lock().unwrap() = Some(Arc::clone(&coord_empty));

        let mut router_empty = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-default-auth-empty".into(),
                tenant_id: 51,
                worker_threads: 1,
                scale_from_zero: Some((
                    Arc::clone(&coord_empty),
                    wakeup_empty as Arc<dyn ReplicaWakeup>,
                )),
                ..ServiceRouterConfig::default()
            }
            .with_default_service_auth(Vec::new()),
            Arc::clone(&pool_empty),
        )
        .expect("start fail-closed default-auth router");

        let (mut s_empty, h_empty) = connect_h1_plain(router_empty.local_addr()).await.unwrap();
        for auth_hdr in [None, Some("Bearer any-token-at-all"), Some("Bearer ")] {
            s_empty.ready().await.unwrap();
            let mut rb = Request::builder()
                .uri("/check")
                .header(header::HOST, TEST_HOST);
            if let Some(val) = auth_hdr {
                rb = rb.header(header::AUTHORIZATION, val);
            }
            let resp = s_empty
                .send_request(rb.body(Full::new(Bytes::new())).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "empty token list with DEFAULT_SERVICE_AUTH_REQUIRED=true must fail closed"
            );
            assert_eq!(
                resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                "Bearer"
            );
            let _ = resp.into_body().collect().await.unwrap();
        }
        assert_eq!(wakeup_calls_empty.load(Ordering::Acquire), 0);
        assert_eq!(replica.count(), 0);
        assert_eq!(router_empty.signals().rejected_auth, 3);
        drop(s_empty);
        h_empty.abort();
        let _ = router_empty
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // 2. Default service auth with a configured token enforces 401 -> 200.
        let pool_tok = Arc::new(ServicePool::new(
            "svc-default-auth-tok".into(),
            52,
            BalancingPolicy::LeastInFlight,
            false,
        ));
        pool_tok.add_replica(replica.job_id, replica.addr);
        let mut router_tok = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-default-auth-tok".into(),
                tenant_id: 52,
                worker_threads: 1,
                ..ServiceRouterConfig::default()
            }
            .with_default_service_auth(vec![b"tok-issue-210".to_vec()]),
            pool_tok,
        )
        .expect("start tokenized default-auth router");

        let (mut s_tok, h_tok) = connect_h1_plain(router_tok.local_addr()).await.unwrap();
        s_tok.ready().await.unwrap();
        let unauth = s_tok
            .send_request(
                Request::builder()
                    .uri("/protected")
                    .header(header::HOST, TEST_HOST)
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        let _ = unauth.into_body().collect().await.unwrap();

        s_tok.ready().await.unwrap();
        let authed = s_tok
            .send_request(
                Request::builder()
                    .uri("/protected")
                    .header(header::HOST, TEST_HOST)
                    .header(header::AUTHORIZATION, "Bearer tok-issue-210")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);
        assert_eq!(
            authed
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"ok-r0"
        );
        drop(s_tok);
        h_tok.abort();
        let _ = router_tok
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;

        // 3. Explicit per-service opt-out (`auth_override = Some(false)`) permits public access.
        let pool_pub = Arc::new(ServicePool::new(
            "svc-public-override".into(),
            53,
            BalancingPolicy::LeastInFlight,
            false,
        ));
        pool_pub.add_replica(replica.job_id, replica.addr);
        let mut router_pub = ServiceRouter::start(
            ServiceRouterConfig {
                service_id: "svc-public-override".into(),
                tenant_id: 53,
                worker_threads: 1,
                ..ServiceRouterConfig::default()
            }
            .with_service_auth(Some(false), Vec::new()),
            pool_pub,
        )
        .expect("start public override router");

        let (mut s_pub, h_pub) = connect_h1_plain(router_pub.local_addr()).await.unwrap();
        s_pub.ready().await.unwrap();
        let pub_resp = s_pub
            .send_request(
                Request::builder()
                    .uri("/public")
                    .header(header::HOST, TEST_HOST)
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_resp.status(), StatusCode::OK);
        let _ = pub_resp.into_body().collect().await.unwrap();
        drop(s_pub);
        h_pub.abort();
        let _ = router_pub
            .drain_and_shutdown_async(Duration::from_secs(1))
            .await;
    });
}
