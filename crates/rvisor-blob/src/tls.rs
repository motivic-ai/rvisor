//! Pure-Rust TLS 1.2 / 1.3 [`HttpTransport`](crate::HttpTransport) backed by `rustls` (`ring`)
//! and `webpki-roots`, plus minimal pure-Rust PEM certificate decoding (`#![forbid(unsafe_code)]`).

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};

use crate::error::BlobError;
use crate::s3::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT, HttpRequest, HttpResponse, HttpTransport,
    connect_tcp, execute_http_over_buffered, is_stale_close_error, validate_request,
};

const MAX_IDLE_PER_HOST: usize = 8;
const MAX_IDLE_TOTAL: usize = 32;
const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30);

struct PooledConn {
    reader: BufReader<ClientStream>,
    last_used: Instant,
}

#[derive(Default)]
struct ConnPool {
    by_key: HashMap<(bool, String), Vec<PooledConn>>,
    total: usize,
}

impl ConnPool {
    fn is_fresh(conn: &PooledConn, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(conn.last_used) < ttl
    }

    fn purge_expired(&mut self, now: Instant, ttl: Duration) {
        let mut removed = 0usize;
        self.by_key.retain(|_, list| {
            let before = list.len();
            list.retain(|c| Self::is_fresh(c, now, ttl));
            removed += before - list.len();
            !list.is_empty()
        });
        self.total = self.total.saturating_sub(removed);
    }

    fn evict_oldest_global(&mut self) -> bool {
        let oldest_key = self
            .by_key
            .iter()
            .filter_map(|(k, list)| list.first().map(|c| (k, c.last_used)))
            .min_by_key(|(_, ts)| *ts)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest_key else {
            return false;
        };
        if let Some(list) = self.by_key.get_mut(&key) {
            if !list.is_empty() {
                list.remove(0);
                self.total = self.total.saturating_sub(1);
            }
            if list.is_empty() {
                self.by_key.remove(&key);
            }
            return true;
        }
        false
    }

    fn take(&mut self, key: &(bool, String), now: Instant, ttl: Duration) -> Option<PooledConn> {
        let list = self.by_key.get_mut(key)?;
        while let Some(conn) = list.pop() {
            self.total = self.total.saturating_sub(1);
            if Self::is_fresh(&conn, now, ttl) {
                if list.is_empty() {
                    self.by_key.remove(key);
                }
                return Some(conn);
            }
        }
        self.by_key.remove(key);
        None
    }

    fn put(&mut self, key: (bool, String), conn: PooledConn, now: Instant, ttl: Duration) {
        if ttl.is_zero() {
            return;
        }
        if let Some(list) = self.by_key.get_mut(&key) {
            let before = list.len();
            list.retain(|c| Self::is_fresh(c, now, ttl));
            self.total = self.total.saturating_sub(before - list.len());
            while list.len() >= MAX_IDLE_PER_HOST {
                list.remove(0);
                self.total = self.total.saturating_sub(1);
            }
        }
        if self.total >= MAX_IDLE_TOTAL {
            self.purge_expired(now, ttl);
            while self.total >= MAX_IDLE_TOTAL {
                if !self.evict_oldest_global() {
                    break;
                }
            }
        }
        let list = self.by_key.entry(key).or_default();
        list.push(conn);
        self.total += 1;
    }
}

/// Synchronous HTTP/1.1 + HTTPS (`rustls` + `ring`) [`HttpTransport`] with strict X.509 peer
/// certificate verification, bounded HTTP/1.1 keep-alive connection pooling, and TLS session
/// resumption (via shared `rustls::ClientConfig` with in-memory session cache).
///
/// Supports both `http://` (plain TCP) and `https://` (TLS over TCP). Certificate verification
/// is **never** disabled: callers either trust Mozilla's WebPKI roots ([`Self::new`]) or supply
/// explicit private CA root certificates ([`Self::with_custom_root_certs_pem`],
/// [`Self::with_custom_root_certs_der`], [`Self::with_tls_config`]).
///
/// ## Keep-Alive & Stale-Connection Retry Boundary
///
/// Connections are returned to the bounded idle pool (`MAX_IDLE_PER_HOST = 8`,
/// `MAX_IDLE_TOTAL = 32`, default `idle_ttl = 30s`) only when keep-alive is enabled, the response
/// is `HTTP/1.1` (or `HTTP/1.0` with explicit `Connection: keep-alive`) without `Connection: close`,
/// the body is deterministically framed (never EOF-delimited), and no unread bytes remain buffered.
///
/// If a request sent over a **pooled idle connection** fails with a peer-close I/O error
/// (`UnexpectedEof`, `ConnectionReset`, `ConnectionAborted`, `BrokenPipe`, `NotConnected`) before
/// any response byte is received, the transport retries once on a fresh connection. Fresh
/// connections, read/write timeouts (`TimedOut`/`WouldBlock`), protocol/format errors, and
/// failures after any response byte is received are never retried.
#[derive(Clone)]
pub struct RustlsHttpTransport {
    connect_timeout: Duration,
    io_timeout: Duration,
    tls_config: Arc<rustls::ClientConfig>,
    keep_alive: bool,
    idle_ttl: Duration,
    pool: Arc<Mutex<ConnPool>>,
}

impl fmt::Debug for RustlsHttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsHttpTransport")
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("keep_alive", &self.keep_alive)
            .field("idle_ttl", &self.idle_ttl)
            .finish()
    }
}

impl Default for RustlsHttpTransport {
    fn default() -> Self {
        Self::new(DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT)
    }
}

impl RustlsHttpTransport {
    /// Construct a transport trusting Mozilla's WebPKI root certificates (`webpki-roots`) with
    /// `rustls`'s `ring` crypto provider and HTTP/1.1 keep-alive enabled.
    pub fn new(connect_timeout: Duration, io_timeout: Duration) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config = build_client_config(roots);
        Self::with_tls_config(connect_timeout, io_timeout, Arc::new(tls_config))
    }

    /// Construct a transport with a caller-provided [`rustls::ClientConfig`].
    pub fn with_tls_config(
        connect_timeout: Duration,
        io_timeout: Duration,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Self {
        Self {
            connect_timeout,
            io_timeout,
            tls_config,
            keep_alive: true,
            idle_ttl: DEFAULT_IDLE_TTL,
            pool: Arc::new(Mutex::new(ConnPool::default())),
        }
    }

    /// Enable or disable HTTP/1.1 keep-alive connection pooling (enabled by default).
    pub fn with_keep_alive(mut self, enabled: bool) -> Self {
        self.keep_alive = enabled;
        self
    }

    /// Override the idle TTL for pooled connections (default: 30 s).
    pub fn with_idle_ttl(mut self, ttl: Duration) -> Self {
        self.idle_ttl = ttl;
        self
    }

    /// Return the current number of non-expired idle pooled connections, purging any expired
    /// entries first.
    pub fn idle_connections(&self) -> usize {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.purge_expired(Instant::now(), self.idle_ttl);
        pool.total
    }

    /// Construct a transport trusting **only** the provided DER-encoded X.509 root CA
    /// certificates for strict peer verification (ideal for private/local S3 CAs).
    pub fn with_custom_root_certs_der(
        connect_timeout: Duration,
        io_timeout: Duration,
        der_certs: Vec<Vec<u8>>,
    ) -> Result<Self, BlobError> {
        if der_certs.is_empty() {
            return Err(BlobError::InvalidConfig(
                "with_custom_root_certs_der requires at least one root certificate".into(),
            ));
        }
        let mut roots = rustls::RootCertStore::empty();
        for (idx, der) in der_certs.into_iter().enumerate() {
            roots.add(CertificateDer::from(der)).map_err(|e| {
                BlobError::InvalidConfig(format!("invalid DER root certificate #{idx}: {e}"))
            })?;
        }
        let tls_config = build_client_config(roots);
        Ok(Self::with_tls_config(
            connect_timeout,
            io_timeout,
            Arc::new(tls_config),
        ))
    }

    /// Construct a transport trusting **only** the PEM-encoded X.509 root CA certificates in
    /// `pem` (`-----BEGIN CERTIFICATE-----` blocks) for strict peer verification.
    pub fn with_custom_root_certs_pem(
        connect_timeout: Duration,
        io_timeout: Duration,
        pem: &[u8],
    ) -> Result<Self, BlobError> {
        let ders = decode_pem_certificates(pem)?;
        Self::with_custom_root_certs_der(connect_timeout, io_timeout, ders)
    }

    fn open_stream(
        &self,
        use_tls: bool,
        url_host: &str,
    ) -> Result<BufReader<ClientStream>, BlobError> {
        let tcp = connect_tcp(url_host, self.connect_timeout, self.io_timeout)?;
        let stream = if use_tls {
            let host = extract_tls_host(url_host)?;
            let server_name = ServerName::try_from(host.clone()).map_err(|e| {
                BlobError::InvalidConfig(format!("invalid TLS server name {host:?}: {e}"))
            })?;
            let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(|e| {
                    BlobError::Io(io::Error::other(format!(
                        "TLS client connection init failed: {e}"
                    )))
                })?;
            ClientStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            ClientStream::Plain(tcp)
        };
        Ok(BufReader::new(stream))
    }
}

fn build_client_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default safe TLS protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Explicitly enable in-memory TLS 1.2 / 1.3 session resumption so fresh connections after
    // idle eviction or concurrency bursts reuse TLS sessions.
    config.resumption = rustls::client::Resumption::in_memory_sessions(256);
    config
}

enum ClientStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

impl HttpTransport for RustlsHttpTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        let use_tls = if req.scheme.eq_ignore_ascii_case("https") {
            true
        } else if req.scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return Err(BlobError::InvalidConfig(format!(
                "RustlsHttpTransport supports http:// and https:// (got {}://)",
                req.scheme
            )));
        };

        validate_request(&req)?;
        let key = (use_tls, req.url_host.clone());

        if self.keep_alive {
            let pooled = {
                let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                pool.take(&key, Instant::now(), self.idle_ttl)
            };
            if let Some(mut conn) = pooled {
                match execute_http_over_buffered(&mut conn.reader, &req, true) {
                    Ok((resp, reusable)) => {
                        if reusable {
                            let now = Instant::now();
                            conn.last_used = now;
                            self.pool.lock().unwrap_or_else(|e| e.into_inner()).put(
                                key,
                                conn,
                                now,
                                self.idle_ttl,
                            );
                        }
                        return Ok(resp);
                    }
                    Err((err, true)) if is_stale_close_error(&err) => {
                        // Stale idle connection closed by the peer before any response byte was
                        // received (EOF / ECONNRESET / EPIPE, never timeouts or protocol errors):
                        // fall through and retry once on a fresh connection.
                    }
                    Err((err, _)) => return Err(err),
                }
            }
        }

        let mut reader = self.open_stream(use_tls, &req.url_host)?;
        let (resp, reusable) = execute_http_over_buffered(&mut reader, &req, self.keep_alive)
            .map_err(|(err, _)| err)?;
        if reusable {
            let now = Instant::now();
            self.pool.lock().unwrap_or_else(|e| e.into_inner()).put(
                key,
                PooledConn {
                    reader,
                    last_used: now,
                },
                now,
                self.idle_ttl,
            );
        }
        Ok(resp)
    }
}

/// Extract the bare DNS hostname or unbracketed IP literal from `"host:port"` or `"[::1]:port"`.
pub(crate) fn extract_tls_host(url_host: &str) -> Result<String, BlobError> {
    if let Some(rest) = url_host.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| {
            BlobError::InvalidConfig(format!("unclosed IPv6 literal in url_host: {url_host:?}"))
        })?;
        let inner = &rest[..end];
        if inner.is_empty() {
            return Err(BlobError::InvalidConfig(format!(
                "empty IPv6 literal in url_host: {url_host:?}"
            )));
        }
        Ok(inner.to_owned())
    } else if let Some((h, _port)) = url_host.rsplit_once(':') {
        if h.is_empty() {
            return Err(BlobError::InvalidConfig(format!(
                "empty host in url_host: {url_host:?}"
            )));
        }
        Ok(h.to_owned())
    } else if !url_host.is_empty() {
        Ok(url_host.to_owned())
    } else {
        Err(BlobError::InvalidConfig("empty url_host".into()))
    }
}

/// Decode one or more `-----BEGIN CERTIFICATE-----` PEM blocks into DER byte vectors.
///
/// Pure-Rust implementation requiring zero external PEM crates.
pub fn decode_pem_certificates(pem: &[u8]) -> Result<Vec<Vec<u8>>, BlobError> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    let text = std::str::from_utf8(pem)
        .map_err(|e| BlobError::InvalidConfig(format!("PEM input is not valid UTF-8: {e}")))?;

    let mut certs = Vec::new();
    let mut cursor = text;
    while let Some(begin_pos) = cursor.find(BEGIN) {
        let after_begin = &cursor[begin_pos + BEGIN.len()..];
        let Some(end_pos) = after_begin.find(END) else {
            return Err(BlobError::InvalidConfig(
                "unterminated PEM CERTIFICATE block".into(),
            ));
        };
        let b64_block = &after_begin[..end_pos];
        let der = decode_base64_ignoring_ws(b64_block)?;
        if der.is_empty() {
            return Err(BlobError::InvalidConfig(
                "empty PEM CERTIFICATE block".into(),
            ));
        }
        certs.push(der);
        cursor = &after_begin[end_pos + END.len()..];
    }

    if certs.is_empty() {
        return Err(BlobError::InvalidConfig(
            "no -----BEGIN CERTIFICATE----- blocks found in PEM input".into(),
        ));
    }
    Ok(certs)
}

fn decode_base64_ignoring_ws(input: &str) -> Result<Vec<u8>, BlobError> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if !clean.len().is_multiple_of(4) {
        return Err(BlobError::InvalidConfig(format!(
            "invalid PEM base64 length {}",
            clean.len()
        )));
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for (idx, chunk) in clean.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == clean.len();
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(BlobError::InvalidConfig(
                    "invalid PEM base64 padding".into(),
                ));
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err(BlobError::InvalidConfig(
                    "invalid PEM base64 padding".into(),
                ));
            }
            let c = b64_val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64_val(chunk[2])?;
            let d = b64_val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u8, BlobError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(BlobError::InvalidConfig(format!(
            "invalid PEM base64 byte {b:#04x}"
        ))),
    }
}

#[cfg(test)]
mod tests {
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
}
