#![forbid(unsafe_code)]

//! Live cross-process E2E test for Roadmap Step 6:
//!
//! Spawns BOTH the real `rvisor-infra-api` binary and the real `rvisor-infra-edge service-router`
//! binary (zero in-process cheating!) plus a real TCP HTTP/1.1 replica on `127.0.0.1:0`, and
//! verifies end-to-end over real TLS 1.3 (`rustls` verifying peer certificates against the test CA):
//!
//! 1. **Zero private keys in the router process:** `rvisor-infra-edge service-router` receives only
//!    a scoped `rvrt_...` router token and public PEM certificate files; all TLS 1.3
//!    `CertificateVerify` signatures are performed remotely by `rvisor-infra-api`.
//! 2. **Auth enforced before wake:** A TLS 1.3 request to the generated platform URL without a
//!    valid `rvst_...` service bearer token receives `401 Unauthorized` immediately and does NOT
//!    wake any replica.
//! 3. **Scale-from-zero + generated URL over remote-signed TLS 1.3:** A TLS 1.3 request with a
//!    valid `rvst_...` token while 0 replicas are running is held in `ScaleFromZeroCoordinator`,
//!    posts non-blocking `POST /internal/v1/ingress/wakeup` (`"wait": false`), watches
//!    `GET /internal/v1/ingress/version` until the newly registered replica raises the directory
//!    version, reconciles it into `ServicePool`, forwards the request, and returns `200 OK` with
//!    the replica's response body.
//! 4. **Verified custom domain over remote-signed TLS 1.3 (multi-cert SNI):** A TLS 1.3 request
//!    with SNI equal to the DNS-TXT-verified custom domain receives the custom domain's leaf cert
//!    signed remotely via `rvisor-infra-api` using the scoped `rvrt_...` token and returns `200 OK`.
//! 5. **Unknown / unverified host rejected:** Both unknown/unverified TLS SNI handshakes (fail
//!    closed) and domain-fronting HTTP `Host` headers (`404 Not Found`) are rejected cleanly.
//! 6. **Token revocation:** Revoking the `rvst_...` service bearer token via API causes subsequent
//!    TLS 1.3 requests to receive `401 Unauthorized` after the auth feed refreshes.
//!
//! Shared-machine isolation: `127.0.0.1:0` only, fresh unique `TempDir` cleaned on drop, and RAII
//! `ChildGuard` killing and reaping every spawned child process.

#[path = "support/temp_dir.rs"]
mod temp_dir;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use temp_dir::TempDir;

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, ServerName};
use rvisor_infra_edge::api_client::base64_encode;

const ADMIN_KEY: &str = "e2e-step6-admin-key-01";
const APPS_DOMAIN: &str = "apps.rvisor.local";
const GENERATED_HOST: &str = "demo.apps.rvisor.local";
const CUSTOM_HOST: &str = "api.tenant-demo.example";
const UNVERIFIED_HOST: &str = "pending.tenant-demo.example";
const SERVICE_ID: &str = "svc-demo";
const TENANT_ID: u64 = 10;

// ===========================================================================
// Test Isolation Helpers (TempDir + RAII ChildGuard)
// ===========================================================================

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ===========================================================================
// Pure-Rust X.509 v3 Certificate Builder (ring only, zero external crates)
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

    let ca_name = der_cn_name("rvisor-e2e-test-ca");
    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"491231235959Z"),
    ]);
    let bc_ext = der_ext(
        &[0x55, 0x1d, 0x13],
        true,
        &der_seq(&[der_tlv(0x01, &[0xff])]),
    );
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

fn generate_p256_leaf(
    dns_names: &[&str],
    ca_kp: &EcdsaKeyPair,
    rng: &SystemRandom,
) -> (Vec<u8>, Vec<u8>) {
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, rng)
        .expect("generate leaf key");
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), rng)
        .expect("parse leaf key");
    let pub_bytes = kp.public_key().as_ref().to_vec();
    let spki_alg = der_seq(&[
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
        der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
    ]);
    let spki = der_seq(&[spki_alg, der_bit_string(0, &pub_bytes)]);

    let mut serial = [0u8; 8];
    rng.fill(&mut serial).expect("serial rng");
    serial[0] = (serial[0] & 0x7f) | 0x01;

    let sig_alg = p256_sha256_sig_alg();
    let issuer = der_cn_name("rvisor-e2e-test-ca");
    let cn = dns_names.first().copied().unwrap_or("localhost");
    let subject = der_cn_name(cn);
    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"491231235959Z"),
    ]);

    let bc_ext = der_ext(&[0x55, 0x1d, 0x13], true, &der_seq(&[]));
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
    let cert_der = der_seq(&[tbs, sig_alg, der_bit_string(0, sig.as_ref())]);
    (cert_der, doc.as_ref().to_vec())
}

fn der_to_pem(der: &[u8]) -> String {
    let b64 = base64_encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).expect("ascii b64"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn json_escape_pem(pem: &str) -> String {
    pem.replace('\n', "\\n")
}

// ===========================================================================
// Child Process Spawners (`rvisor-infra-api` + `rvisor-infra-edge`)
// ===========================================================================

fn api_binary() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let release = std::env::current_exe()
        .expect("current_exe")
        .ancestors()
        .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("release"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args([
        "build",
        "--quiet",
        "-p",
        "rvisor-infra-api",
        "--bin",
        "rvisor-infra-api",
    ]);
    if release {
        cmd.arg("--release");
    }
    assert!(
        cmd.status()
            .expect("cargo build rvisor-infra-api")
            .success()
    );
    target
        .join(if release { "release" } else { "debug" })
        .join(format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX))
}

fn start_api(tmp: &TempDir) -> (ChildGuard, SocketAddr, SocketAddr) {
    let addr_file = tmp.0.join("api.addr");
    let internal_addr_file = tmp.0.join("api.internal.addr");
    let child = Command::new(api_binary())
        .args([
            "--listen",
            "127.0.0.1:0",
            "--internal-listen",
            "127.0.0.1:0",
            "--state-dir",
        ])
        .arg(tmp.0.join("api-state"))
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--internal-addr-file")
        .arg(&internal_addr_file)
        .args(["--api-key", ADMIN_KEY, "--apps-domain", APPS_DOMAIN])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let mut guard = ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && let Ok(a) = s.trim().parse()
            && let Ok(si) = fs::read_to_string(&internal_addr_file)
            && let Ok(ai) = si.trim().parse()
        {
            return (guard, a, ai);
        }
        if let Some(status) = guard.0.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
            panic!("rvisor-infra-api exited early: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "rvisor-infra-api never wrote its address"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn spawn_service_router(args: &[String]) -> (ChildGuard, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-edge service-router");
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let mut guard = ChildGuard(Some(child));

    let mut line = String::new();
    let n = BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read ready line");
    if n == 0 {
        let mut err_buf = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut err_buf);
        let status = guard.0.as_mut().and_then(|c| c.try_wait().ok().flatten());
        panic!(
            "rvisor-infra-edge service-router exited before ready (status={status:?}): {err_buf}"
        );
    }
    let addr = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("no listen= in ready line: {line:?}"))
        .parse()
        .expect("parse router listen addr");
    (guard, addr)
}

// ===========================================================================
// Plain HTTP/1.1 API Client & Real TLS 1.3 Client Helpers
// ===========================================================================

struct HttpResp {
    status: u16,
    body: String,
}

fn api_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResp {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad API response: {text}"));
    HttpResp {
        status,
        body: resp_body.to_owned(),
    }
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    Some(body[start..start + body[start..].find('"')?].to_owned())
}

fn build_tls13_client_config(ca_cert_der: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca_cert_der.to_vec()))
        .expect("add test CA cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

/// Perform a real TLS 1.3 handshake + HTTP/1.1 request against `router_addr` using `sni` and `host`.
/// Returns `(HttpResp, leaf_cert_der)` on success or `Err(io::Error)` if the TLS handshake fails.
fn tls13_http_get(
    router_addr: SocketAddr,
    client_cfg: &Arc<rustls::ClientConfig>,
    sni: &str,
    host_header: &str,
    bearer_token: Option<&str>,
) -> std::io::Result<(HttpResp, Vec<u8>)> {
    let server_name = ServerName::try_from(sni.to_owned())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("sni: {e}")))?;
    let mut conn = rustls::ClientConnection::new(Arc::clone(client_cfg), server_name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("tls: {e}")))?;
    let mut tcp = TcpStream::connect_timeout(&router_addr, Duration::from_secs(5))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(10)))?;

    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let mut req = format!("GET /hello HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    tls.write_all(req.as_bytes())?;
    tls.flush()?;

    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw);
    let leaf_der = tls
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|c| c.as_ref().to_vec())
        .unwrap_or_default();

    if raw.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "empty TLS HTTP response",
        ));
    }
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("bad HTTP response: {text}"),
            )
        })?;
    Ok((
        HttpResp {
            status,
            body: resp_body.to_owned(),
        },
        leaf_der,
    ))
}

// ===========================================================================
// Real TCP HTTP/1.1 Replica Server
// ===========================================================================

struct LiveReplica {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    saw_authorization: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LiveReplica {
    fn start(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind replica");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let saw_authorization = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, a, st) = (
            Arc::clone(&hits),
            Arc::clone(&saw_authorization),
            Arc::clone(&stop),
        );
        let thread = thread::spawn(move || {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            while !st.load(Ordering::Acquire) {
                let Ok((mut c, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                c.set_nonblocking(false).unwrap();
                c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut buf = Vec::new();
                let mut b = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") && c.read(&mut b).ok() == Some(1) {
                    buf.push(b[0]);
                }
                h.fetch_add(1, Ordering::AcqRel);
                if String::from_utf8_lossy(&buf)
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization:")
                {
                    a.fetch_add(1, Ordering::AcqRel);
                }
                let _ = c.write_all(reply.as_bytes());
            }
        });
        Self {
            addr,
            hits,
            saw_authorization,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for LiveReplica {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn wait_until(limit: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < limit, "{what}: timed out after {limit:?}");
        thread::sleep(Duration::from_millis(25));
    }
}

// ===========================================================================
// Roadmap Step 6 Capstone Live Cross-Process E2E Test
// ===========================================================================

#[test]
fn live_cross_process_service_router_tls13_scale_from_zero_and_multi_cert_sni() {
    let tmp = TempDir::new();
    let (_api_guard, api_addr, internal_api_addr) = start_api(&tmp);
    let admin_auth = format!("Bearer {ADMIN_KEY}");
    let admin_h = [("Authorization", admin_auth.as_str())];

    // 1. Create tenant and obtain tenant API key.
    let t_resp = api_http(
        internal_api_addr,
        "POST",
        "/internal/v1/tenants",
        &admin_h,
        &format!(r#"{{"tenant_id":{TENANT_ID},"name":"demo-tenant","issue_key":true}}"#),
    );
    assert_eq!(t_resp.status, 201, "create tenant: {}", t_resp.body);
    let tenant_key = json_str(&t_resp.body, "api_key").expect("tenant api_key");
    let tenant_auth = format!("Bearer {tenant_key}");
    let tenant_h = [("Authorization", tenant_auth.as_str())];

    // 2. Generate test CA + wildcard cert (*.apps.rvisor.local) + custom domain cert
    //    (api.tenant-demo.example). Private keys are uploaded ONLY to `rvisor-infra-api`;
    //    only the public PEM cert files are written to disk for `rvisor-infra-edge`.
    let rng = SystemRandom::new();
    let (ca_cert_der, ca_kp) = generate_test_ca(&rng);
    let (wild_cert_der, wild_pkcs8_der) =
        generate_p256_leaf(&["*.apps.rvisor.local"], &ca_kp, &rng);
    let (custom_cert_der, custom_pkcs8_der) = generate_p256_leaf(&[CUSTOM_HOST], &ca_kp, &rng);

    let wild_pem = der_to_pem(&wild_cert_der);
    let custom_pem = der_to_pem(&custom_cert_der);
    let wild_pem_path = tmp.0.join("wildcard.pem");
    let custom_pem_path = tmp.0.join("custom.pem");
    fs::write(&wild_pem_path, &wild_pem).expect("write wildcard.pem");
    fs::write(&custom_pem_path, &custom_pem).expect("write custom.pem");

    // Store platform wildcard cert in rvisor-infra-api.
    let wc_resp = api_http(
        internal_api_addr,
        "POST",
        "/internal/v1/ingress/wildcard-certs",
        &admin_h,
        &format!(
            r#"{{"cert_chain_pem":"{}","private_key":"{}"}}"#,
            json_escape_pem(&wild_pem),
            base64_encode(&wild_pkcs8_der),
        ),
    );
    assert_eq!(wc_resp.status, 201, "store wildcard cert: {}", wc_resp.body);
    let wild_cert_id_str = json_str(&wc_resp.body, "cert_id").expect("wildcard cert_id");
    let wild_cert_id = rvisor_common::id::parse_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_CERT,
        &wild_cert_id_str,
    )
    .expect("parse wildcard cert_id");

    // Register & verify custom domain via DNS TXT ownership flow.
    let dom_resp = api_http(
        api_addr,
        "POST",
        "/v1/ingress/domains",
        &tenant_h,
        &format!(r#"{{"hostname":"{CUSTOM_HOST}"}}"#),
    );
    assert_eq!(
        dom_resp.status, 201,
        "register custom domain: {}",
        dom_resp.body
    );
    let txt_token = json_str(&dom_resp.body, "txt_token").expect("txt_token");
    let ver_resp = api_http(
        internal_api_addr,
        "POST",
        &format!("/internal/v1/ingress/domains/{CUSTOM_HOST}/verify"),
        &admin_h,
        &format!(r#"{{"txt_token":"{txt_token}"}}"#),
    );
    assert_eq!(
        ver_resp.status, 200,
        "verify custom domain: {}",
        ver_resp.body
    );

    // Also register an UNVERIFIED custom domain (never verified) to confirm rejection.
    let unv_resp = api_http(
        api_addr,
        "POST",
        "/v1/ingress/domains",
        &tenant_h,
        &format!(r#"{{"hostname":"{UNVERIFIED_HOST}"}}"#),
    );
    assert_eq!(
        unv_resp.status, 201,
        "register unverified domain: {}",
        unv_resp.body
    );

    // Store custom domain cert in rvisor-infra-api (server assigns opaque `cert-*` ID).
    let cc_resp = api_http(
        api_addr,
        "POST",
        "/v1/ingress/certs",
        &tenant_h,
        &format!(
            r#"{{"hostname":"{CUSTOM_HOST}","cert_chain_pem":"{}","private_key":"{}"}}"#,
            json_escape_pem(&custom_pem),
            base64_encode(&custom_pkcs8_der),
        ),
    );
    assert_eq!(cc_resp.status, 201, "store custom cert: {}", cc_resp.body);
    let custom_cert_id_str = json_str(&cc_resp.body, "cert_id").expect("custom cert_id");
    let custom_cert_id = rvisor_common::id::parse_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_CERT,
        &custom_cert_id_str,
    )
    .expect("parse custom cert_id");

    // 3. Register both routes (generated URL + verified custom domain) with 0 initial replicas
    //    and `scale_from_zero: true`.
    let route_gen_cold = format!(
        r#"{{
            "hostname": "{GENERATED_HOST}",
            "exposure_mode": "shared_proxy",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{SERVICE_ID}",
                "tenant_id": {TENANT_ID},
                "network_id": {TENANT_ID},
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": []
            }}
        }}"#
    );
    let r1 = api_http(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &tenant_h,
        &route_gen_cold,
    );
    assert_eq!(r1.status, 201, "seed generated cold route: {}", r1.body);

    let route_custom_cold = format!(
        r#"{{
            "hostname": "{CUSTOM_HOST}",
            "exposure_mode": "dedicated_url",
            "cert_id": "{custom_cert_id_str}",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{SERVICE_ID}",
                "tenant_id": {TENANT_ID},
                "network_id": {TENANT_ID},
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": []
            }}
        }}"#
    );
    let r2 = api_http(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &tenant_h,
        &route_custom_cold,
    );
    assert_eq!(r2.status, 201, "seed custom cold route: {}", r2.body);

    // 4. Issue a scoped router token (`rvrt_...`) for `(TENANT_ID, SERVICE_ID)` and a service
    //    bearer token (`rvst_...`).
    let rt_resp = api_http(
        internal_api_addr,
        "POST",
        &format!("/internal/v1/services/{SERVICE_ID}/router-tokens"),
        &admin_h,
        r#"{"label":"step6-e2e-router"}"#,
    );
    assert_eq!(rt_resp.status, 201, "issue router token: {}", rt_resp.body);
    let router_token = json_str(&rt_resp.body, "token").expect("router token");
    assert!(router_token.starts_with("rvrt_"), "{router_token}");

    let st_resp = api_http(
        api_addr,
        "POST",
        &format!("/v1/services/{SERVICE_ID}/tokens"),
        &tenant_h,
        r#"{"label":"step6-client"}"#,
    );
    assert_eq!(st_resp.status, 201, "issue service token: {}", st_resp.body);
    let service_token = json_str(&st_resp.body, "token").expect("service token");
    let service_token_id = json_str(&st_resp.body, "token_id").expect("service token_id");
    assert!(service_token.starts_with("rvst_"), "{service_token}");

    // 5. Spawn the REAL `rvisor-infra-edge service-router` binary with 0 `--backend` flags,
    //    scoped `--router-token-file`, `--api-host-check`, `--scale-from-zero`, and
    //    `--tls-remote-signer` (zero private keys!).
    let router_token_path = tmp.0.join("router.token");
    fs::write(&router_token_path, &router_token).expect("write router token");
    let wakeup_token_path = tmp.0.join("wakeup.token");
    fs::write(&wakeup_token_path, ADMIN_KEY).expect("write wakeup token");
    let router_args = vec![
        "service-router".to_owned(),
        "--listen".to_owned(),
        "127.0.0.1:0".to_owned(),
        "--service-id".to_owned(),
        SERVICE_ID.to_owned(),
        "--tenant-id".to_owned(),
        TENANT_ID.to_string(),
        "--api".to_owned(),
        internal_api_addr.to_string(),
        "--router-token-file".to_owned(),
        router_token_path.display().to_string(),
        "--api-host-check".to_owned(),
        "--host-cache-ttl-ms".to_owned(),
        "200".to_owned(),
        "--auth-poll-ms".to_owned(),
        "100".to_owned(),
        "--scale-from-zero".to_owned(),
        "--wakeup-token-file".to_owned(),
        wakeup_token_path.display().to_string(),
        "--cold-start-timeout-ms".to_owned(),
        "8000".to_owned(),
        "--tls-remote-signer".to_owned(),
        "--service-domain".to_owned(),
        APPS_DOMAIN.to_owned(),
        "--tls-cert".to_owned(),
        format!(
            "{GENERATED_HOST}={wild_cert_id}:{}",
            wild_pem_path.display()
        ),
        "--tls-custom-cert".to_owned(),
        format!(
            "{CUSTOM_HOST}={custom_cert_id}:{}",
            custom_pem_path.display()
        ),
    ];
    let (_router_guard, router_addr) = spawn_service_router(&router_args);

    let tls_client = build_tls13_client_config(&ca_cert_der);
    let replica = LiveReplica::start("STEP6_REMOTE_TLS13_REPLICA_OK");
    let replica_addr = replica.addr;

    // Wait briefly for the router's ServiceAuthFeed to ingest its initial snapshot.
    thread::sleep(Duration::from_millis(200));

    // =========================================================================
    // Scenario 1: Auth enforced BEFORE wake (401 immediately, 0 replica hits)
    // =========================================================================
    let (unauth_resp, wild_peer_der) = tls13_http_get(
        router_addr,
        &tls_client,
        GENERATED_HOST,
        GENERATED_HOST,
        None,
    )
    .expect("TLS 1.3 unauthenticated request to generated URL");
    assert_eq!(
        unauth_resp.status, 401,
        "missing bearer token must return 401 immediately"
    );
    assert_eq!(
        wild_peer_der, wild_cert_der,
        "generated URL must serve the remote-signed wildcard certificate"
    );
    assert_eq!(
        replica.hits.load(Ordering::Acquire),
        0,
        "unauthenticated request must never wake or hit replica"
    );

    // =========================================================================
    // Scenario 2: Scale-from-zero + generated URL over remote-signed TLS 1.3
    // =========================================================================
    let scaler_admin_auth = admin_auth.clone();
    let scaler_thread = thread::spawn(move || {
        // Give the router's request time to enter ScaleFromZeroCoordinator and invoke
        // `POST /internal/v1/ingress/wakeup` on `rvisor-infra-api`.
        thread::sleep(Duration::from_millis(120));
        let create_resp = api_http(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[("Authorization", scaler_admin_auth.as_str())],
            &format!(r#"{{"tenant_id":{TENANT_ID},"wait":false}}"#),
        );
        assert_eq!(
            create_resp.status, 201,
            "create live replica sandbox: {}",
            create_resp.body
        );
        let replica_job_id =
            json_str(&create_resp.body, "job_id").expect("live replica sandbox job_id");
        let warm_gen = format!(
            r#"{{
                "tenant_id": {TENANT_ID},
                "hostname": "{GENERATED_HOST}",
                "exposure_mode": "shared_proxy",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "{SERVICE_ID}",
                    "tenant_id": {TENANT_ID},
                    "network_id": {TENANT_ID},
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        {{ "job_id": "{replica_job_id}", "endpoint": "{replica_addr}", "state": "ready" }}
                    ]
                }}
            }}"#
        );
        let w = api_http(
            api_addr,
            "POST",
            "/v1/ingress/routes",
            &[("Authorization", scaler_admin_auth.as_str())],
            &warm_gen,
        );
        assert_eq!(w.status, 201, "register live replica route: {}", w.body);

        // Keep the custom domain route for the same service in sync with the woken replica;
        // the router reconciles its single pool from whichever host is looked up.
        let warm_custom = format!(
            r#"{{
                "tenant_id": {TENANT_ID},
                "hostname": "{CUSTOM_HOST}",
                "exposure_mode": "dedicated_url",
                "cert_id": "{custom_cert_id_str}",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "{SERVICE_ID}",
                    "tenant_id": {TENANT_ID},
                    "network_id": {TENANT_ID},
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        {{ "job_id": "{replica_job_id}", "endpoint": "{replica_addr}", "state": "ready" }}
                    ]
                }}
            }}"#
        );
        let wc = api_http(
            api_addr,
            "POST",
            "/v1/ingress/routes",
            &[("Authorization", scaler_admin_auth.as_str())],
            &warm_custom,
        );
        assert_eq!(
            wc.status, 201,
            "register live replica on custom route: {}",
            wc.body
        );
    });

    let (wake_resp, peer_der_after_wake) = tls13_http_get(
        router_addr,
        &tls_client,
        GENERATED_HOST,
        GENERATED_HOST,
        Some(&service_token),
    )
    .expect("TLS 1.3 scale-from-zero request to generated URL");
    scaler_thread.join().expect("scaler thread");

    assert_eq!(
        wake_resp.status, 200,
        "scale-from-zero request must succeed once replica wakes: {}",
        wake_resp.body
    );
    assert_eq!(wake_resp.body, "STEP6_REMOTE_TLS13_REPLICA_OK");
    assert_eq!(peer_der_after_wake, wild_cert_der);
    assert_eq!(replica.hits.load(Ordering::Acquire), 1);

    // =========================================================================
    // Scenario 3: Verified custom domain over remote-signed TLS 1.3 (multi-cert SNI)
    // =========================================================================
    let (custom_resp, custom_peer_der) = tls13_http_get(
        router_addr,
        &tls_client,
        CUSTOM_HOST,
        CUSTOM_HOST,
        Some(&service_token),
    )
    .expect("TLS 1.3 request to verified custom domain");
    assert_eq!(
        custom_resp.status, 200,
        "verified custom domain request must return 200: {}",
        custom_resp.body
    );
    assert_eq!(custom_resp.body, "STEP6_REMOTE_TLS13_REPLICA_OK");
    assert_eq!(
        custom_peer_der, custom_cert_der,
        "custom domain SNI must serve the custom domain leaf cert, not the wildcard cert"
    );
    assert_eq!(replica.hits.load(Ordering::Acquire), 2);
    // Service bearer token is stripped before reaching the replica.
    assert_eq!(replica.saw_authorization.load(Ordering::Acquire), 0);

    // =========================================================================
    // Scenario 4: Unknown / unverified hosts rejected (both TLS SNI and HTTP Host)
    // =========================================================================
    assert!(
        tls13_http_get(
            router_addr,
            &tls_client,
            "unknown.apps.rvisor.local",
            "unknown.apps.rvisor.local",
            Some(&service_token),
        )
        .is_err(),
        "unknown platform SNI must fail closed during TLS handshake"
    );
    assert!(
        tls13_http_get(
            router_addr,
            &tls_client,
            UNVERIFIED_HOST,
            UNVERIFIED_HOST,
            Some(&service_token),
        )
        .is_err(),
        "unverified custom domain SNI must fail closed during TLS handshake"
    );
    // Domain-fronting attempt: valid TLS SNI, unknown HTTP Host header -> 404 Not Found.
    let (fronted_resp, _) = tls13_http_get(
        router_addr,
        &tls_client,
        GENERATED_HOST,
        "unknown.apps.rvisor.local",
        Some(&service_token),
    )
    .expect("TLS handshake for generated URL succeeds; HTTP Host must be rejected");
    assert_eq!(
        fronted_resp.status, 404,
        "unknown HTTP Host header must be rejected with 404"
    );

    // =========================================================================
    // Scenario 5: Service token revocation -> 401 Unauthorized after feed refresh
    // =========================================================================
    let rev_resp = api_http(
        api_addr,
        "DELETE",
        &format!("/v1/services/{SERVICE_ID}/tokens/{service_token_id}"),
        &tenant_h,
        "",
    );
    assert_eq!(
        rev_resp.status, 200,
        "revoke service token: {}",
        rev_resp.body
    );
    wait_until(
        Duration::from_secs(5),
        "revoked service token rejected with 401 over TLS 1.3",
        || {
            tls13_http_get(
                router_addr,
                &tls_client,
                GENERATED_HOST,
                GENERATED_HOST,
                Some(&service_token),
            )
            .is_ok_and(|(r, _)| r.status == 401)
        },
    );
}

// Pins the flags and that the real API accepts the report body on its wake route. It does not
// pin the cadence: the API exposes nothing that counts reports (`tests/load_report.rs` does that
// against the mock).
#[test]
fn live_cross_process_service_router_periodic_load_report_against_real_api() {
    let tmp = TempDir::new();
    let (_api_guard, api_addr, internal_api_addr) = start_api(&tmp);
    let admin_auth = format!("Bearer {ADMIN_KEY}");
    let admin_h = [("Authorization", admin_auth.as_str())];

    let tenant_id = 11u64;
    let service_id = "svc-load-live";
    let host = "load-live.apps.rvisor.local";

    let t_resp = api_http(
        internal_api_addr,
        "POST",
        "/internal/v1/tenants",
        &admin_h,
        &format!(r#"{{"tenant_id":{tenant_id},"name":"load-live-tenant","issue_key":true}}"#),
    );
    assert_eq!(t_resp.status, 201, "create tenant: {}", t_resp.body);
    let tenant_key = json_str(&t_resp.body, "api_key").expect("tenant api_key");
    let tenant_auth = format!("Bearer {tenant_key}");
    let tenant_h = [("Authorization", tenant_auth.as_str())];

    let cold_route = format!(
        r#"{{
            "hostname": "{host}",
            "exposure_mode": "shared_proxy",
            "target": {{
                "kind": "replica_pool",
                "service_id": "{service_id}",
                "tenant_id": {tenant_id},
                "network_id": {tenant_id},
                "balancing_policy": "least_in_flight",
                "scale_from_zero": true,
                "drain_timeout_ms": 5000,
                "replicas": []
            }}
        }}"#
    );
    let r = api_http(
        api_addr,
        "POST",
        "/v1/ingress/routes",
        &tenant_h,
        &cold_route,
    );
    assert_eq!(r.status, 201, "seed cold route: {}", r.body);

    let rt_resp = api_http(
        internal_api_addr,
        "POST",
        &format!("/internal/v1/services/{service_id}/router-tokens"),
        &admin_h,
        r#"{"label":"load-live-router"}"#,
    );
    assert_eq!(rt_resp.status, 201, "issue router token: {}", rt_resp.body);
    let router_token = json_str(&rt_resp.body, "token").expect("router token");

    let st_resp = api_http(
        api_addr,
        "POST",
        &format!("/v1/services/{service_id}/tokens"),
        &tenant_h,
        r#"{"label":"load-live-client"}"#,
    );
    assert_eq!(st_resp.status, 201, "issue service token: {}", st_resp.body);
    let service_token = json_str(&st_resp.body, "token").expect("service token");

    // Spawn the real `service-router` binary with --scale-from-zero, extended
    // --cold-start-timeout-ms 120000 (> 60 s), and --load-report-ms 1000, capturing stderr.
    let router_token_path = tmp.0.join("router-load.token");
    fs::write(&router_token_path, &router_token).expect("write router token");
    let wakeup_token_path = tmp.0.join("wakeup-load.token");
    fs::write(&wakeup_token_path, ADMIN_KEY).expect("write wakeup token");
    let router_args = vec![
        "service-router".to_owned(),
        "--listen".to_owned(),
        "127.0.0.1:0".to_owned(),
        "--service-id".to_owned(),
        service_id.to_owned(),
        "--tenant-id".to_owned(),
        tenant_id.to_string(),
        "--api".to_owned(),
        internal_api_addr.to_string(),
        "--router-token-file".to_owned(),
        router_token_path.display().to_string(),
        "--api-host-check".to_owned(),
        "--host-cache-ttl-ms".to_owned(),
        "200".to_owned(),
        "--auth-poll-ms".to_owned(),
        "100".to_owned(),
        "--scale-from-zero".to_owned(),
        "--wakeup-token-file".to_owned(),
        wakeup_token_path.display().to_string(),
        "--cold-start-timeout-ms".to_owned(),
        "120000".to_owned(),
        "--load-report-ms".to_owned(),
        "1000".to_owned(),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .args(&router_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service-router");
    let stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let mut router_guard = ChildGuard(Some(child));

    let stderr_thread = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        buf
    });

    let mut line = String::new();
    let n = BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read ready line");
    assert!(n > 0, "service-router exited before ready");
    let router_addr: SocketAddr = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("no listen= in ready line: {line:?}"))
        .parse()
        .expect("parse router listen addr");

    // Wait for auth feed to ingest the initial snapshot.
    thread::sleep(Duration::from_millis(200));

    let replica = LiveReplica::start("LIVE_LOAD_REPORT_OK");
    let replica_addr = replica.addr;

    // Hold the cold request past one full 1000 ms load-report period so at least one periodic
    // load report posts to the real `rvisor-infra-api` binary during the hold, then register the
    // ready replica and confirm the request succeeds cleanly.
    let scaler_auth = admin_auth.clone();
    let scaler_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1_300));
        let create_resp = api_http(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[("Authorization", scaler_auth.as_str())],
            &format!(r#"{{"tenant_id":{tenant_id},"wait":false}}"#),
        );
        assert_eq!(
            create_resp.status, 201,
            "create live replica sandbox: {}",
            create_resp.body
        );
        let replica_job_id =
            json_str(&create_resp.body, "job_id").expect("live replica sandbox job_id");
        let warm_route = format!(
            r#"{{
                "tenant_id": {tenant_id},
                "hostname": "{host}",
                "exposure_mode": "shared_proxy",
                "target": {{
                    "kind": "replica_pool",
                    "service_id": "{service_id}",
                    "tenant_id": {tenant_id},
                    "network_id": {tenant_id},
                    "balancing_policy": "least_in_flight",
                    "scale_from_zero": true,
                    "drain_timeout_ms": 5000,
                    "replicas": [
                        {{ "job_id": "{replica_job_id}", "endpoint": "{replica_addr}", "state": "ready" }}
                    ]
                }}
            }}"#
        );
        let w = api_http(
            api_addr,
            "POST",
            "/v1/ingress/routes",
            &[("Authorization", scaler_auth.as_str())],
            &warm_route,
        );
        assert_eq!(w.status, 201, "register live replica route: {}", w.body);
    });

    let mut s =
        TcpStream::connect_timeout(&router_addr, Duration::from_secs(5)).expect("connect router");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!(
        "GET /hello HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {service_token}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad router response: {text}"));
    scaler_thread.join().expect("scaler thread");

    assert_eq!(status, 200, "cold request failed: {resp_body}");
    assert_eq!(resp_body, "LIVE_LOAD_REPORT_OK");
    assert_eq!(replica.hits.load(Ordering::Acquire), 1);

    // Stop the router so stderr closes cleanly, and assert zero load-report failures were logged.
    if let Some(mut c) = router_guard.0.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    let stderr_text = stderr_thread.join().expect("join stderr reader");
    assert!(
        !stderr_text.contains("load report failed"),
        "unexpected load-report errors against real API binary: {stderr_text:?}"
    );
}
