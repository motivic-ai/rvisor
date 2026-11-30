#![forbid(unsafe_code)]

//! Reproducible loopback HTTP/1.1 keep-alive & TLS session-reuse benchmark for
//! [`RustlsHttpTransport`] vs [`PlainHttpTransport`].
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-blob --bench http_keepalive
//! ```

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rvisor_blob::{HttpRequest, HttpTransport, PlainHttpTransport, RustlsHttpTransport};

const TRIALS: usize = 3;
const WARMUP_REQS: usize = 50;
const REQS_PER_TRIAL: usize = 500;
const GET_BODY_BYTES: usize = 64 * 1024;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct EphemeralTls {
    ca_cert_der: Vec<u8>,
    leaf_cert_der: Vec<u8>,
    leaf_key_pkcs8_der: Vec<u8>,
}

fn generate_ephemeral_ec_p256_certs() -> EphemeralTls {
    let tmp = TempDir::new("rvisor-blob-bench-tls");
    let ca_key = tmp.0.join("ca_key.pem");
    let ca_cert_pem = tmp.0.join("ca_cert.pem");
    let ca_cert_der = tmp.0.join("ca_cert.der");
    let leaf_key_pem = tmp.0.join("leaf_key.pem");
    let leaf_key_der = tmp.0.join("leaf_key.der");
    let leaf_csr = tmp.0.join("leaf.csr");
    let leaf_ext = tmp.0.join("leaf_ext.cnf");
    let leaf_cert_der = tmp.0.join("leaf_cert.der");

    let run_openssl = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_cert_pem.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=rvisor-blob-bench-ca",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run_openssl(&[
        "x509",
        "-in",
        ca_cert_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        ca_cert_der.to_str().unwrap(),
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        leaf_key_pem.to_str().unwrap(),
        "-out",
        leaf_csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        leaf_key_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        leaf_key_der.to_str().unwrap(),
    ]);
    fs::write(
        &leaf_ext,
        "basicConstraints=critical,CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=IP:127.0.0.1,DNS:localhost\n",
    )
    .expect("write leaf_ext.cnf");
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        leaf_csr.to_str().unwrap(),
        "-CA",
        ca_cert_pem.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-outform",
        "DER",
        "-out",
        leaf_cert_der.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        leaf_ext.to_str().unwrap(),
    ]);

    EphemeralTls {
        ca_cert_der: fs::read(&ca_cert_der).expect("read ca_cert.der"),
        leaf_cert_der: fs::read(&leaf_cert_der).expect("read leaf_cert.der"),
        leaf_key_pkcs8_der: fs::read(&leaf_key_der).expect("read leaf_key.der"),
    }
}

/// Blocking single-threaded loopback server for sequential client benchmarking (zero polling
/// sleep and zero per-connection thread-spawn noise).
struct LoopbackServer {
    addr: String,
    accepted_conns: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackServer {
    fn start(tls_cfg: Option<Arc<rustls::ServerConfig>>, body_payload: Arc<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local_addr").to_string();
        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let acc_c = Arc::clone(&accepted_conns);
        let sd_c = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while let Ok((tcp, _)) = listener.accept() {
                if sd_c.load(Ordering::SeqCst) {
                    break;
                }
                let _ = tcp.set_nodelay(true);
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
                acc_c.fetch_add(1, Ordering::SeqCst);
                if let Some(ref server_cfg) = tls_cfg {
                    let conn =
                        rustls::ServerConnection::new(Arc::clone(server_cfg)).expect("server conn");
                    let stream = rustls::StreamOwned::new(conn, tcp);
                    serve_http11(stream, &body_payload);
                } else {
                    serve_http11(tcp, &body_payload);
                }
            }
        });

        Self {
            addr,
            accepted_conns,
            shutdown,
            handle: Some(handle),
        }
    }

    fn reset_accepted(&self) {
        self.accepted_conns.store(0, Ordering::SeqCst);
    }

    fn accepted(&self) -> usize {
        self.accepted_conns.load(Ordering::SeqCst)
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_http11<S: Read + Write>(stream: S, payload: &[u8]) {
    let head_resp = format!(
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    let get_resp_head = format!(
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    let head_resp_close = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    let get_resp_head_close = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    )
    .into_bytes();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let is_head = line.starts_with("HEAD ");
        let mut client_close = false;
        let mut content_len = 0usize;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("connection")
                    && v.to_ascii_lowercase().contains("close")
                {
                    client_close = true;
                } else if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if content_len > 0 {
            let mut discard = vec![0u8; content_len];
            if reader.read_exact(&mut discard).is_err() {
                break;
            }
        }

        let writer = reader.get_mut();
        let res = if is_head {
            let hdr = if client_close {
                &head_resp_close
            } else {
                &head_resp
            };
            writer.write_all(hdr).and_then(|()| writer.flush())
        } else {
            let hdr = if client_close {
                &get_resp_head_close
            } else {
                &get_resp_head
            };
            writer
                .write_all(hdr)
                .and_then(|()| writer.write_all(payload))
                .and_then(|()| writer.flush())
        };
        if res.is_err() || client_close {
            break;
        }
    }
}

fn make_req(scheme: &str, addr: &str, method: &str) -> HttpRequest {
    HttpRequest {
        scheme: scheme.to_owned(),
        method: method.to_owned(),
        url_host: addr.to_owned(),
        host_header: addr.to_owned(),
        target: "/bench-obj".to_owned(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn run_trials<T: HttpTransport>(
    transport: T,
    scheme: &str,
    server: &LoopbackServer,
    method: &str,
    expected_body_len: usize,
) -> (Vec<f64>, usize) {
    server.reset_accepted();
    // Warmup
    for _ in 0..WARMUP_REQS {
        let resp = transport
            .send(make_req(scheme, &server.addr, method))
            .expect("warmup request");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.len(), expected_body_len);
    }

    let mut us_per_req = Vec::with_capacity(TRIALS);
    for _ in 0..TRIALS {
        let t0 = Instant::now();
        for _ in 0..REQS_PER_TRIAL {
            let resp = transport
                .send(make_req(scheme, &server.addr, method))
                .expect("bench request");
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body.len(), expected_body_len);
        }
        let elapsed = t0.elapsed();
        us_per_req.push(elapsed.as_secs_f64() * 1e6 / (REQS_PER_TRIAL as f64));
    }
    let conns = server.accepted();
    drop(transport);
    (us_per_req, conns)
}

fn stats(samples: &[f64]) -> (f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let min = sorted[0];
    let med = sorted[sorted.len() / 2];
    let max = sorted[sorted.len() - 1];
    (min, med, max)
}

fn build_no_resumption_transport(ca_der: &[u8]) -> RustlsHttpTransport {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca_der.to_vec()))
        .expect("add CA");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.resumption = rustls::client::Resumption::disabled();
    RustlsHttpTransport::with_tls_config(
        Duration::from_secs(5),
        Duration::from_secs(5),
        Arc::new(cfg),
    )
    .with_keep_alive(false)
}

fn bench_workload(
    label: &str,
    method: &str,
    expected_body_len: usize,
    http_server: &LoopbackServer,
    https_server: &LoopbackServer,
    ca_der: &[u8],
) {
    let plain_close = PlainHttpTransport::new(Duration::from_secs(5), Duration::from_secs(5));
    let (plain_s, plain_conns) =
        run_trials(plain_close, "http", http_server, method, expected_body_len);

    let http_ka = RustlsHttpTransport::with_custom_root_certs_der(
        Duration::from_secs(5),
        Duration::from_secs(5),
        vec![ca_der.to_vec()],
    )
    .expect("http_ka")
    .with_keep_alive(true);
    let (http_ka_s, http_ka_conns) =
        run_trials(http_ka, "http", http_server, method, expected_body_len);

    let tls_close_no_resume = build_no_resumption_transport(ca_der);
    let (tls_no_res_s, tls_no_res_conns) = run_trials(
        tls_close_no_resume,
        "https",
        https_server,
        method,
        expected_body_len,
    );

    let tls_close = RustlsHttpTransport::with_custom_root_certs_der(
        Duration::from_secs(5),
        Duration::from_secs(5),
        vec![ca_der.to_vec()],
    )
    .expect("tls_close")
    .with_keep_alive(false);
    let (tls_close_s, tls_close_conns) =
        run_trials(tls_close, "https", https_server, method, expected_body_len);

    let tls_ka = RustlsHttpTransport::with_custom_root_certs_der(
        Duration::from_secs(5),
        Duration::from_secs(5),
        vec![ca_der.to_vec()],
    )
    .expect("tls_ka")
    .with_keep_alive(true);
    let (tls_ka_s, tls_ka_conns) =
        run_trials(tls_ka, "https", https_server, method, expected_body_len);

    println!("\n=== {label} ({TRIALS} trials x {REQS_PER_TRIAL} reqs, warmup {WARMUP_REQS}) ===");
    println!(
        "{:<48} | {:>9} | {:>9} | {:>9} | {:>17} | {:>5}",
        "transport", "trial1 us", "trial2 us", "trial3 us", "min / med / max", "conns"
    );
    println!("{}", "-".repeat(113));
    let rows = [
        ("PlainHttpTransport (http, close)", &plain_s, plain_conns),
        (
            "RustlsHttpTransport (http, keep-alive)",
            &http_ka_s,
            http_ka_conns,
        ),
        (
            "RustlsHttpTransport (https, close, full hs)",
            &tls_no_res_s,
            tls_no_res_conns,
        ),
        (
            "RustlsHttpTransport (https, close, resumed)",
            &tls_close_s,
            tls_close_conns,
        ),
        (
            "RustlsHttpTransport (https, keep-alive)",
            &tls_ka_s,
            tls_ka_conns,
        ),
    ];
    for (name, s, conns) in rows {
        let (mn, md, mx) = stats(s);
        println!(
            "{name:<48} | {:>9.2} | {:>9.2} | {:>9.2} | {:>5.1}/{:>5.1}/{:>5.1} | {:>5}",
            s[0], s[1], s[2], mn, md, mx, conns
        );
    }

    let (_, plain_med, _) = stats(&plain_s);
    let (_, http_ka_med, _) = stats(&http_ka_s);
    let (_, tls_no_res_med, _) = stats(&tls_no_res_s);
    let (_, tls_close_med, _) = stats(&tls_close_s);
    let (_, tls_ka_med, _) = stats(&tls_ka_s);

    println!(
        "  delta (https keep-alive vs PlainHttpTransport close): {:+.2} us/req",
        tls_ka_med - plain_med
    );
    println!(
        "  delta (https keep-alive vs http keep-alive):          {:+.2} us/req",
        tls_ka_med - http_ka_med
    );
    println!(
        "  delta (https close full vs PlainHttpTransport close): {:+.2} us/req",
        tls_no_res_med - plain_med
    );
    println!(
        "  delta (https close res. vs PlainHttpTransport close): {:+.2} us/req",
        tls_close_med - plain_med
    );
    println!(
        "  savings (https close full -> https keep-alive):       {:.2} us/req ({:.2}x faster)",
        tls_no_res_med - tls_ka_med,
        tls_no_res_med / tls_ka_med
    );
    println!(
        "  savings (https close res. -> https keep-alive):       {:.2} us/req ({:.2}x faster)",
        tls_close_med - tls_ka_med,
        tls_close_med / tls_ka_med
    );
}

fn main() {
    let tls = generate_ephemeral_ec_p256_certs();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(tls.leaf_cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(tls.leaf_key_pkcs8_der)),
            )
            .expect("ServerConfig"),
    );

    let payload = Arc::new(vec![0xABu8; GET_BODY_BYTES]);
    let http_server = LoopbackServer::start(None, Arc::clone(&payload));
    let https_server = LoopbackServer::start(Some(server_cfg), Arc::clone(&payload));

    println!("rvisor-blob HTTP/1.1 Keep-Alive & TLS Session Reuse Benchmark (loopback, EC P-256)");
    bench_workload(
        "HEAD (0 B body)",
        "HEAD",
        0,
        &http_server,
        &https_server,
        &tls.ca_cert_der,
    );
    bench_workload(
        "GET 64 KiB",
        "GET",
        GET_BODY_BYTES,
        &http_server,
        &https_server,
        &tls.ca_cert_der,
    );
}
