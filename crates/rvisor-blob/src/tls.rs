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
#[path = "tls_test.rs"]
mod tests;
