use super::*;
use std::fs;
use std::io::BufRead;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct EphemeralTlsMaterial {
    ca_cert_der: Vec<u8>,
    leaf_cert_der: Vec<u8>,
    leaf_key_pkcs8_der: Vec<u8>,
}

fn test_tls_material() -> &'static EphemeralTlsMaterial {
    static MATERIAL: OnceLock<EphemeralTlsMaterial> = OnceLock::new();
    MATERIAL.get_or_init(|| {
        let tmp = TestTempDir::new("rvisor-blob-tls-test");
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
            "/CN=rvisor-blob-test-ca",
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

        EphemeralTlsMaterial {
            ca_cert_der: fs::read(&ca_cert_der).expect("read ca_cert.der"),
            leaf_cert_der: fs::read(&leaf_cert_der).expect("read leaf_cert.der"),
            leaf_key_pkcs8_der: fs::read(&leaf_key_der).expect("read leaf_key.der"),
        }
    })
}

fn build_test_server_config() -> Arc<rustls::ServerConfig> {
    let mat = test_tls_material();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default TLS versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(mat.leaf_cert_der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(mat.leaf_key_pkcs8_der.clone())),
        )
        .expect("build test ServerConfig");
    Arc::new(cfg)
}

#[derive(Clone, Copy)]
enum ServerMode {
    KeepAlive,
    CloseAfterOneRequest,
    ResponseConnectionClose,
    EofFramedBody,
    Http10DefaultClose,
    Http10ExplicitKeepAlive,
    DelayOnSecondRequest(Duration),
}

struct LoopbackTlsServer {
    addr: String,
    accepted_conns: Arc<AtomicUsize>,
    handled_reqs: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackTlsServer {
    fn start(mode: ServerMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking listener");
        let addr = listener.local_addr().expect("local_addr").to_string();
        let server_cfg = build_test_server_config();
        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let handled_reqs = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let acc_c = Arc::clone(&accepted_conns);
        let req_c = Arc::clone(&handled_reqs);
        let sd_c = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !sd_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_nodelay(true);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
                        acc_c.fetch_add(1, Ordering::SeqCst);
                        let cfg = Arc::clone(&server_cfg);
                        let req_counter = Arc::clone(&req_c);
                        let sd_worker = Arc::clone(&sd_c);
                        workers.push(thread::spawn(move || {
                            let conn = rustls::ServerConnection::new(cfg).expect("server conn");
                            let tls = rustls::StreamOwned::new(conn, tcp);
                            handle_tls_connection(tls, mode, &req_counter, &sd_worker);
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            addr,
            accepted_conns,
            handled_reqs,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for LoopbackTlsServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_tls_connection(
    stream: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    mode: ServerMode,
    handled_reqs: &AtomicUsize,
    shutdown: &AtomicBool,
) {
    let mut reader = BufReader::new(stream);
    let mut reqs_on_conn = 0usize;
    while !shutdown.load(Ordering::Relaxed) {
        let mut req_line = String::new();
        match reader.read_line(&mut req_line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let parts: Vec<&str> = req_line.split_whitespace().collect();
        if parts.len() < 2 {
            break;
        }
        let method = parts[0].to_owned();
        let path = parts[1].to_owned();

        let mut content_length = 0usize;
        let mut client_wants_close = false;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                } else if k.trim().eq_ignore_ascii_case("connection")
                    && v.to_ascii_lowercase().contains("close")
                {
                    client_wants_close = true;
                }
            }
        }
        let mut req_body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut req_body).is_err() {
            break;
        }

        reqs_on_conn += 1;
        handled_reqs.fetch_add(1, Ordering::SeqCst);

        let writer = reader.get_mut();
        match mode {
            ServerMode::KeepAlive => {
                let resp = build_standard_response(&method, &path, &req_body, false);
                if writer.write_all(&resp).is_err() || writer.flush().is_err() {
                    break;
                }
                if client_wants_close {
                    break;
                }
            }
            ServerMode::CloseAfterOneRequest => {
                let resp = build_standard_response(&method, &path, &req_body, false);
                if writer.write_all(&resp).is_err() || writer.flush().is_err() {
                    break;
                }
                // Pretend to keep alive, then immediately close the socket after the first
                // response so the client's pooled connection becomes stale.
                break;
            }
            ServerMode::ResponseConnectionClose => {
                let resp = build_standard_response(&method, &path, &req_body, true);
                let _ = writer.write_all(&resp);
                let _ = writer.flush();
                writer.conn.send_close_notify();
                let _ = writer.conn.complete_io(&mut writer.sock);
                break;
            }
            ServerMode::EofFramedBody => {
                let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\neof-body";
                let _ = writer.write_all(resp);
                let _ = writer.flush();
                writer.conn.send_close_notify();
                let _ = writer.conn.complete_io(&mut writer.sock);
                break;
            }
            ServerMode::Http10DefaultClose => {
                let resp = b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok";
                let _ = writer.write_all(resp);
                let _ = writer.flush();
                writer.conn.send_close_notify();
                let _ = writer.conn.complete_io(&mut writer.sock);
                break;
            }
            ServerMode::Http10ExplicitKeepAlive => {
                let resp =
                    b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok";
                if writer.write_all(resp).is_err() || writer.flush().is_err() {
                    break;
                }
                if client_wants_close {
                    break;
                }
            }
            ServerMode::DelayOnSecondRequest(delay) => {
                if reqs_on_conn >= 2 {
                    thread::sleep(delay);
                }
                let resp = build_standard_response(&method, &path, &req_body, false);
                if writer.write_all(&resp).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        }
    }
}

fn build_standard_response(method: &str, path: &str, req_body: &[u8], close: bool) -> Vec<u8> {
    let conn_hdr = if close {
        "Connection: close\r\n"
    } else {
        "Connection: keep-alive\r\n"
    };
    if method == "HEAD" {
        format!("HTTP/1.1 200 OK\r\n{conn_hdr}Content-Length: 4096\r\n\r\n").into_bytes()
    } else if method == "PUT" {
        let body = format!("put:{}", req_body.len());
        format!(
            "HTTP/1.1 200 OK\r\n{conn_hdr}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    } else if path == "/chunked" {
        format!(
            "HTTP/1.1 200 OK\r\n{conn_hdr}Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
        )
        .into_bytes()
    } else if path == "/204" {
        format!("HTTP/1.1 204 No Content\r\n{conn_hdr}\r\n").into_bytes()
    } else {
        let body = format!("get:{path}");
        format!(
            "HTTP/1.1 200 OK\r\n{conn_hdr}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }
}

fn make_https_req(addr: &str, method: &str, target: &str, body: Vec<u8>) -> HttpRequest {
    HttpRequest {
        scheme: "https".into(),
        method: method.into(),
        url_host: addr.into(),
        host_header: addr.into(),
        target: target.into(),
        headers: Vec::new(),
        body,
    }
}

fn test_transport() -> RustlsHttpTransport {
    let mat = test_tls_material();
    RustlsHttpTransport::with_custom_root_certs_der(
        Duration::from_secs(2),
        Duration::from_secs(2),
        vec![mat.ca_cert_der.clone()],
    )
    .expect("build RustlsHttpTransport")
}

#[test]
fn extract_tls_host_handles_dns_ipv4_and_ipv6() {
    assert_eq!(
        extract_tls_host("s3.us-east-1.amazonaws.com:443").unwrap(),
        "s3.us-east-1.amazonaws.com"
    );
    assert_eq!(extract_tls_host("127.0.0.1:9000").unwrap(), "127.0.0.1");
    assert_eq!(extract_tls_host("[::1]:9000").unwrap(), "::1");
    assert_eq!(extract_tls_host("localhost").unwrap(), "localhost");
    assert!(extract_tls_host("").is_err());
    assert!(extract_tls_host("[::1").is_err());

    // Verify ServerName::try_from accepts DNS, IPv4, and IPv6 extracted hosts.
    assert!(ServerName::try_from(extract_tls_host("localhost:9000").unwrap()).is_ok());
    assert!(ServerName::try_from(extract_tls_host("127.0.0.1:9000").unwrap()).is_ok());
    assert!(ServerName::try_from(extract_tls_host("[::1]:9000").unwrap()).is_ok());
}

#[test]
fn decode_pem_certificates_parses_single_and_multi_blocks() {
    let pem = b"comment before\r\n\
-----BEGIN CERTIFICATE-----\r\n\
AQID\r\n\
BAUG\r\n\
-----END CERTIFICATE-----\n\
-----BEGIN CERTIFICATE-----\n\
//4=\n\
-----END CERTIFICATE-----\n";
    let certs = decode_pem_certificates(pem).expect("decode valid PEM");
    assert_eq!(certs.len(), 2);
    assert_eq!(certs[0], vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(certs[1], vec![0xff, 0xfe]);
}

#[test]
fn decode_pem_certificates_rejects_malformed_inputs() {
    assert!(decode_pem_certificates(b"no pem here").is_err());
    assert!(decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\nAQID").is_err());
    assert!(
        decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\nAQ!\n-----END CERTIFICATE-----")
            .is_err()
    );
    assert!(
        decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\n\n-----END CERTIFICATE-----")
            .is_err()
    );
}

#[test]
fn keep_alive_reuses_single_tls_connection_across_get_head_put_chunked_and_204() {
    let server = LoopbackTlsServer::start(ServerMode::KeepAlive);
    let transport = test_transport();

    let r1 = transport
        .send(make_https_req(&server.addr, "GET", "/a", Vec::new()))
        .expect("GET /a");
    assert_eq!(r1.status, 200);
    assert_eq!(r1.body, b"get:/a");
    assert_eq!(transport.idle_connections(), 1);

    // HEAD carries Content-Length: 4096 with no body and must remain reusable.
    let r2 = transport
        .send(make_https_req(&server.addr, "HEAD", "/obj", Vec::new()))
        .expect("HEAD /obj");
    assert_eq!(r2.status, 200);
    assert!(r2.body.is_empty());
    assert_eq!(r2.header("content-length"), Some("4096"));
    assert_eq!(transport.idle_connections(), 1);

    // PUT with non-empty body on the same pooled TLS connection.
    let r3 = transport
        .send(make_https_req(&server.addr, "PUT", "/k", vec![b'x'; 256]))
        .expect("PUT /k");
    assert_eq!(r3.status, 200);
    assert_eq!(r3.body, b"put:256");
    assert_eq!(transport.idle_connections(), 1);

    // Chunked response and 204 No Content also stay reusable.
    let r4 = transport
        .send(make_https_req(&server.addr, "GET", "/chunked", Vec::new()))
        .expect("GET /chunked");
    assert_eq!(r4.status, 200);
    assert_eq!(r4.body, b"hello");

    let r5 = transport
        .send(make_https_req(&server.addr, "GET", "/204", Vec::new()))
        .expect("GET /204");
    assert_eq!(r5.status, 204);
    assert!(r5.body.is_empty());

    assert_eq!(transport.idle_connections(), 1);
    assert_eq!(
        server.accepted_conns.load(Ordering::SeqCst),
        1,
        "all 5 requests (GET, HEAD, PUT, chunked, 204) must reuse 1 TCP/TLS connection"
    );
    assert_eq!(server.handled_reqs.load(Ordering::SeqCst), 5);
}

#[test]
fn stale_pooled_connection_retries_once_transparently_for_get_head_and_put() {
    let server = LoopbackTlsServer::start(ServerMode::CloseAfterOneRequest);
    let transport = test_transport();

    // Request 1 succeeds and is pooled; server immediately closes the idle socket.
    let r1 = transport
        .send(make_https_req(&server.addr, "GET", "/1", Vec::new()))
        .expect("GET /1");
    assert_eq!(r1.body, b"get:/1");
    assert_eq!(transport.idle_connections(), 1);

    // Give the server thread a brief moment to close the socket after flushing.
    thread::sleep(Duration::from_millis(15));

    // Request 2 (HEAD) hits the stale pooled socket, retries once on a fresh connection, and
    // succeeds.
    let r2 = transport
        .send(make_https_req(&server.addr, "HEAD", "/2", Vec::new()))
        .expect("HEAD /2 after stale retry");
    assert_eq!(r2.status, 200);
    assert!(r2.body.is_empty());

    thread::sleep(Duration::from_millis(15));

    // Request 3 (PUT with payload) also transparently retries once on stale socket.
    let r3 = transport
        .send(make_https_req(&server.addr, "PUT", "/3", vec![b'z'; 64]))
        .expect("PUT /3 after stale retry");
    assert_eq!(r3.body, b"put:64");

    assert_eq!(server.accepted_conns.load(Ordering::SeqCst), 3);
    assert_eq!(server.handled_reqs.load(Ordering::SeqCst), 3);
}

#[test]
fn read_timeout_on_pooled_connection_is_not_retried() {
    let server =
        LoopbackTlsServer::start(ServerMode::DelayOnSecondRequest(Duration::from_millis(300)));
    let mat = test_tls_material();
    let transport = RustlsHttpTransport::with_custom_root_certs_der(
        Duration::from_secs(2),
        Duration::from_millis(80),
        vec![mat.ca_cert_der.clone()],
    )
    .expect("build transport");

    let r1 = transport
        .send(make_https_req(&server.addr, "GET", "/fast", Vec::new()))
        .expect("first fast request");
    assert_eq!(r1.status, 200);
    assert_eq!(transport.idle_connections(), 1);

    // Second request times out waiting for response on the pooled socket and must NOT open a
    // second connection to retry.
    let err = transport
        .send(make_https_req(&server.addr, "PUT", "/slow", vec![1, 2, 3]))
        .expect_err("second request must time out");
    assert!(
        matches!(err, BlobError::Io(ref e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)),
        "expected timeout I/O error, got {err:?}"
    );
    assert_eq!(
        server.accepted_conns.load(Ordering::SeqCst),
        1,
        "timeout on pooled connection must not retry on a second connection"
    );
    assert_eq!(transport.idle_connections(), 0);
}

#[test]
fn connection_close_response_is_not_pooled() {
    let server = LoopbackTlsServer::start(ServerMode::ResponseConnectionClose);
    let transport = test_transport();

    let r1 = transport
        .send(make_https_req(&server.addr, "GET", "/1", Vec::new()))
        .expect("GET /1");
    assert_eq!(r1.status, 200);
    assert_eq!(transport.idle_connections(), 0);

    let r2 = transport
        .send(make_https_req(&server.addr, "GET", "/2", Vec::new()))
        .expect("GET /2");
    assert_eq!(r2.status, 200);
    assert_eq!(transport.idle_connections(), 0);
    assert_eq!(server.accepted_conns.load(Ordering::SeqCst), 2);
}

#[test]
fn eof_framed_response_is_not_pooled() {
    let server = LoopbackTlsServer::start(ServerMode::EofFramedBody);
    let transport = test_transport();

    let r1 = transport
        .send(make_https_req(&server.addr, "GET", "/eof", Vec::new()))
        .expect("GET /eof");
    assert_eq!(r1.status, 200);
    assert_eq!(r1.body, b"eof-body");
    assert_eq!(
        transport.idle_connections(),
        0,
        "EOF-delimited response must never be returned to pool"
    );
}

#[test]
fn http10_pooling_requires_explicit_keep_alive_header() {
    let server_close = LoopbackTlsServer::start(ServerMode::Http10DefaultClose);
    let transport = test_transport();
    let r1 = transport
        .send(make_https_req(&server_close.addr, "GET", "/10", Vec::new()))
        .expect("HTTP/1.0 default close");
    assert_eq!(r1.body, b"ok");
    assert_eq!(transport.idle_connections(), 0);

    let server_ka = LoopbackTlsServer::start(ServerMode::Http10ExplicitKeepAlive);
    let r2 = transport
        .send(make_https_req(&server_ka.addr, "GET", "/10ka1", Vec::new()))
        .expect("HTTP/1.0 keep-alive 1");
    assert_eq!(r2.body, b"ok");
    assert_eq!(transport.idle_connections(), 1);
    let r3 = transport
        .send(make_https_req(&server_ka.addr, "GET", "/10ka2", Vec::new()))
        .expect("HTTP/1.0 keep-alive 2");
    assert_eq!(r3.body, b"ok");
    assert_eq!(server_ka.accepted_conns.load(Ordering::SeqCst), 1);
}

#[test]
fn with_keep_alive_false_closes_every_connection() {
    let server = LoopbackTlsServer::start(ServerMode::KeepAlive);
    let transport = test_transport().with_keep_alive(false);

    for i in 0..4 {
        let r = transport
            .send(make_https_req(
                &server.addr,
                "GET",
                &format!("/{i}"),
                Vec::new(),
            ))
            .expect("GET with keep_alive=false");
        assert_eq!(r.status, 200);
        assert_eq!(transport.idle_connections(), 0);
    }
    assert_eq!(server.accepted_conns.load(Ordering::SeqCst), 4);
}

#[test]
fn idle_ttl_eviction_and_pool_caps_bound_idle_connections() {
    // 1. Idle TTL eviction.
    let server = LoopbackTlsServer::start(ServerMode::KeepAlive);
    let transport = test_transport().with_idle_ttl(Duration::from_millis(30));

    transport
        .send(make_https_req(&server.addr, "GET", "/ttl1", Vec::new()))
        .expect("GET /ttl1");
    assert_eq!(transport.idle_connections(), 1);

    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        transport.idle_connections(),
        0,
        "expired idle connection must be evicted"
    );

    transport
        .send(make_https_req(&server.addr, "GET", "/ttl2", Vec::new()))
        .expect("GET /ttl2");
    assert_eq!(
        server.accepted_conns.load(Ordering::SeqCst),
        2,
        "expired connection must not be reused"
    );

    // 2. Per-host cap (MAX_IDLE_PER_HOST) via concurrent requests to the same host.
    let cap_transport = Arc::new(test_transport());
    let mut handles = Vec::new();
    for i in 0..(MAX_IDLE_PER_HOST + 4) {
        let t = Arc::clone(&cap_transport);
        let addr = server.addr.clone();
        handles.push(thread::spawn(move || {
            t.send(make_https_req(&addr, "GET", &format!("/c{i}"), Vec::new()))
                .expect("concurrent GET");
        }));
    }
    for h in handles {
        h.join().expect("join worker");
    }
    assert!(
        cap_transport.idle_connections() <= MAX_IDLE_PER_HOST,
        "idle connections {} exceeded MAX_IDLE_PER_HOST ({MAX_IDLE_PER_HOST})",
        cap_transport.idle_connections()
    );

    // 3. Direct ConnPool unit test for MAX_IDLE_PER_HOST and MAX_IDLE_TOTAL oldest eviction.
    let mut pool = ConnPool::default();
    let ttl = Duration::from_secs(60);
    let base = Instant::now();
    let make_dummy_conn = |offset_ms: u64| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        PooledConn {
            reader: BufReader::new(ClientStream::Plain(client)),
            last_used: base + Duration::from_millis(offset_ms),
        }
    };
    // Fill 5 distinct hosts with MAX_IDLE_PER_HOST each (= 40 > MAX_IDLE_TOTAL = 32).
    for host_idx in 0..5usize {
        let key = (false, format!("host-{host_idx}:80"));
        for slot in 0..(MAX_IDLE_PER_HOST + 2) {
            let ts = (host_idx * 100 + slot) as u64;
            pool.put(
                key.clone(),
                make_dummy_conn(ts),
                base + Duration::from_millis(ts),
                ttl,
            );
        }
    }
    assert_eq!(pool.total, MAX_IDLE_TOTAL);
    let counted: usize = pool.by_key.values().map(Vec::len).sum();
    assert_eq!(counted, MAX_IDLE_TOTAL);
    // Host 0 (oldest timestamps) should have been evicted completely to stay within
    // MAX_IDLE_TOTAL = 32 (4 hosts * 8 = 32).
    assert!(
        !pool.by_key.contains_key(&(false, "host-0:80".to_owned())),
        "oldest host entries should have been evicted"
    );
}
