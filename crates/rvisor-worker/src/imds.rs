#![forbid(unsafe_code)]

//! IMDSv2 spot reclaim and rebalance recommendation notice poller.
//!
//! Pure-`std`, bounded HTTP/1.1 client with strict timeouts, response size
//! limits, CRLF/header safety validation, IMDSv2 session-token caching, and
//! automatic single-retry refresh on `401 Unauthorized`.
//!
//! Polls:
//! - `/latest/meta-data/spot/instance-action` (reclaim notice)
//! - `/latest/meta-data/events/recommendations/rebalance` (rebalance recommendation)
//!
//! Disabled by default unless `--imds-endpoint <http://host:port>` is
//! configured so local tests and non-cloud hosts incur zero network overhead.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default IMDS polling cadence (AWS recommends every 5 seconds).
pub const DEFAULT_IMDS_POLL_INTERVAL_MS: u64 = 5_000;

/// Default IMDSv2 session token TTL requested via `PUT /latest/api/token`.
pub const DEFAULT_IMDS_TOKEN_TTL_SECS: u64 = 21_600;

/// Default fallback reclaim warning budget (120 s on AWS EC2 Spot) when neither
/// the worker CLI nor the notice payload specifies a tighter duration.
pub const DEFAULT_RECLAIM_FALLBACK_MS: u64 = 120_000;

/// Default GCP Spot/Preemptible termination notice window (30 s).
pub const DEFAULT_GCP_NOTICE_WINDOW_MS: u64 = 30_000;

/// Default Azure Spot Scheduled Events fallback notice window (30 s).
pub const DEFAULT_AZURE_NOTICE_WINDOW_MS: u64 = 30_000;

/// Default per-request timeout for GCP and Azure metadata adapters.
pub const DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT: Duration = DEFAULT_TOTAL_TIMEOUT;

const IMDS_TOKEN_PATH: &str = "/latest/api/token";
const IMDS_RECLAIM_PATH: &str = "/latest/meta-data/spot/instance-action";
const IMDS_REBALANCE_PATH: &str = "/latest/meta-data/events/recommendations/rebalance";
const GCP_PREEMPTED_PATH: &str = "/computeMetadata/v1/instance/preempted";
const GCP_MAINTENANCE_EVENT_PATH: &str = "/computeMetadata/v1/instance/maintenance-event";
const AZURE_SCHEDULED_EVENTS_PATH: &str = "/metadata/scheduledevents?api-version=2020-07-01";
const MAX_JSON_DEPTH: usize = 32;
const MAX_AZURE_EVENTS: usize = 256;

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
const MAX_HTTP_TRAILER_BYTES: usize = 4 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(2);

/// Validated `http://host:port[/prefix]` endpoint for the IMDSv2 client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImdsEndpoint {
    host: String,
    port: u16,
    path_prefix: String,
}

impl ImdsEndpoint {
    /// Parse and validate an `http://host:port` (or `http://host:port/prefix`)
    /// IMDS endpoint string, rejecting CRLF/control characters and non-HTTP
    /// schemes.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .ok_or_else(|| format!("IMDS endpoint must start with `http://`: `{raw}`"))?;
        if rest.is_empty() {
            return Err("IMDS endpoint is missing host:port".into());
        }
        if rest.bytes().any(|b| b <= 0x20 || b >= 0x7F) {
            return Err("IMDS endpoint contains forbidden whitespace or control characters".into());
        }

        let (authority, path_prefix) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_owned()),
            None => (rest, String::new()),
        };

        let (host, port) = parse_authority(authority)?;
        Ok(Self {
            host,
            port,
            path_prefix,
        })
    }

    /// `Host` HTTP header value (`host:port` or `[ipv6]:port`).
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn full_path(&self, suffix: &str) -> String {
        if self.path_prefix.is_empty() {
            suffix.to_owned()
        } else {
            format!("{}{suffix}", self.path_prefix)
        }
    }

    fn connect(&self, timeout: Duration) -> io::Result<TcpStream> {
        let addr_str = self.host_header();
        if let Ok(sock) = addr_str.parse::<SocketAddr>() {
            return TcpStream::connect_timeout(&sock, timeout);
        }
        let mut addrs = addr_str.to_socket_addrs()?;
        let Some(first) = addrs.next() else {
            return Err(io::Error::new(
                ErrorKind::AddrNotAvailable,
                format!("unable to resolve IMDS endpoint `{addr_str}`"),
            ));
        };
        TcpStream::connect_timeout(&first, timeout)
    }
}

fn parse_authority(authority: &str) -> Result<(String, u16), String> {
    if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or_else(|| "invalid IPv6 bracket in IMDS endpoint".to_owned())?;
        let host = &authority[1..close];
        if host.is_empty() {
            return Err("empty IPv6 host in IMDS endpoint".into());
        }
        let tail = &authority[close + 1..];
        let port = if let Some(port_str) = tail.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|e| format!("invalid IMDS port `{port_str}`: {e}"))?
        } else if tail.is_empty() {
            80
        } else {
            return Err(format!("invalid IMDS authority `{authority}`"));
        };
        return Ok((host.to_owned(), port));
    }

    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            if host.is_empty() {
                return Err("empty host in IMDS endpoint".into());
            }
            let port = port_str
                .parse::<u16>()
                .map_err(|e| format!("invalid IMDS port `{port_str}`: {e}"))?;
            Ok((host.to_owned(), port))
        }
        None => {
            if authority.is_empty() {
                return Err("empty host in IMDS endpoint".into());
            }
            Ok((authority.to_owned(), 80))
        }
    }
}

/// Configuration for [`ImdsClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImdsConfig {
    pub endpoint: ImdsEndpoint,
    pub poll_interval: Duration,
    pub token_ttl_secs: u64,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    /// Monotonic overall deadline covering connect, request write, and full response read.
    pub total_timeout: Duration,
    /// Fallback reclaim budget (ms) from worker CLI (`--reclaim-notice-ms`), if non-zero.
    pub configured_reclaim_notice_ms: u32,
}

impl ImdsConfig {
    pub fn new(endpoint: ImdsEndpoint, poll_interval_ms: u64, reclaim_notice_ms: u32) -> Self {
        Self {
            endpoint,
            poll_interval: Duration::from_millis(poll_interval_ms.max(10)),
            token_ttl_secs: DEFAULT_IMDS_TOKEN_TTL_SECS,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            configured_reclaim_notice_ms: reclaim_notice_ms,
        }
    }
}

/// Reclaim notice decoded from `latest/meta-data/spot/instance-action`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReclaimNotice {
    pub action: String,
    pub raw_time: Option<String>,
    /// Remaining monotonic deadline budget in milliseconds.
    pub deadline_ms: u64,
}

/// Rebalance recommendation decoded from `latest/meta-data/events/recommendations/rebalance`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RebalanceNotice {
    pub notice_time: Option<String>,
}

/// Outcome of a single IMDS poll cycle.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImdsPollOutcome {
    pub rebalance: Option<RebalanceNotice>,
    pub reclaim: Option<ReclaimNotice>,
}

/// Errors produced by bounded HTTP/1.1 IMDS operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImdsError {
    Io(String),
    Protocol(String),
    HttpStatus(u16),
}

impl fmt::Display for ImdsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "IMDS I/O error: {msg}"),
            Self::Protocol(msg) => write!(f, "IMDS protocol error: {msg}"),
            Self::HttpStatus(code) => write!(f, "unexpected IMDS HTTP status {code}"),
        }
    }
}

impl std::error::Error for ImdsError {}

struct CachedToken {
    value: String,
    refresh_at: Instant,
}

/// Stateful IMDSv2 client maintaining a cached session token across polls.
pub struct ImdsClient {
    config: ImdsConfig,
    token: Option<CachedToken>,
}

impl ImdsClient {
    pub fn new(config: ImdsConfig) -> Self {
        Self {
            config,
            token: None,
        }
    }

    pub fn config(&self) -> &ImdsConfig {
        &self.config
    }

    /// Clear any cached IMDSv2 token (forces fresh acquisition on next request).
    pub fn clear_token(&mut self) {
        self.token = None;
    }

    /// Execute one IMDS poll cycle for both reclaim action and rebalance
    /// recommendation notices.
    ///
    /// Once a `200 OK` reclaim notice is obtained, a subsequent failure on the
    /// rebalance endpoint is treated as best-effort (`None`) so the critical
    /// reclaim notice is never discarded.
    pub fn poll_once(&mut self) -> Result<ImdsPollOutcome, ImdsError> {
        self.poll_once_at(current_unix_ms())
    }

    /// Deterministic variant of [`Self::poll_once`] using an explicit `now_unix_ms`.
    pub fn poll_once_at(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let reclaim = match self.get_metadata(IMDS_RECLAIM_PATH)? {
            Some(body) => Some(parse_reclaim_notice_at(
                &body,
                self.config.configured_reclaim_notice_ms,
                now_unix_ms,
            )),
            None => None,
        };
        let rebalance = match self.get_metadata(IMDS_REBALANCE_PATH) {
            Ok(Some(body)) => Some(parse_rebalance_notice(&body)),
            Ok(None) => None,
            Err(_) if reclaim.is_some() => None,
            Err(err) => return Err(err),
        };
        Ok(ImdsPollOutcome { rebalance, reclaim })
    }

    /// Fetch an IMDS metadata item with IMDSv2 token caching and automatic
    /// single-retry refresh on `401 Unauthorized`.
    ///
    /// Returns `Ok(None)` on `404 Not Found`.
    pub fn get_metadata(&mut self, path: &str) -> Result<Option<String>, ImdsError> {
        validate_path_safe(path)?;
        let token = self.ensure_token()?;
        let resp = self.http_request(
            "GET",
            &self.config.endpoint.full_path(path),
            &[("X-aws-ec2-metadata-token", &token)],
        )?;
        match resp.status {
            200 => Ok(Some(decode_utf8_body(&resp.body)?)),
            404 => Ok(None),
            401 => {
                // Token expired or rejected: refresh once and retry.
                self.token = None;
                let fresh = self.acquire_token()?;
                let retry = self.http_request(
                    "GET",
                    &self.config.endpoint.full_path(path),
                    &[("X-aws-ec2-metadata-token", &fresh)],
                )?;
                match retry.status {
                    200 => Ok(Some(decode_utf8_body(&retry.body)?)),
                    404 => Ok(None),
                    code => Err(ImdsError::HttpStatus(code)),
                }
            }
            code => Err(ImdsError::HttpStatus(code)),
        }
    }

    fn ensure_token(&mut self) -> Result<String, ImdsError> {
        let now = Instant::now();
        if let Some(ref cached) = self.token
            && now < cached.refresh_at
        {
            return Ok(cached.value.clone());
        }
        self.acquire_token()
    }

    fn acquire_token(&mut self) -> Result<String, ImdsError> {
        let ttl = self.config.token_ttl_secs.clamp(1, 21_600);
        let ttl_str = ttl.to_string();
        let resp = self.http_request(
            "PUT",
            &self.config.endpoint.full_path(IMDS_TOKEN_PATH),
            &[
                ("X-aws-ec2-metadata-token-ttl-seconds", &ttl_str),
                ("Content-Length", "0"),
            ],
        )?;
        if resp.status != 200 {
            return Err(ImdsError::HttpStatus(resp.status));
        }
        let raw_token = decode_utf8_body(&resp.body)?;
        let token = raw_token.trim().to_owned();
        if token.is_empty() {
            return Err(ImdsError::Protocol("IMDSv2 returned empty token".into()));
        }
        validate_header_safe(&token, "IMDSv2 token")?;

        let safe_ttl = if ttl > 60 { ttl - 60 } else { (ttl / 2).max(1) };
        let refresh_at = Instant::now() + Duration::from_secs(safe_ttl);
        self.token = Some(CachedToken {
            value: token.clone(),
            refresh_at,
        });
        Ok(token)
    }

    fn http_request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, ImdsError> {
        send_http_request(
            &self.config.endpoint,
            method,
            path,
            headers,
            self.config.connect_timeout,
            self.config.io_timeout,
            self.config.total_timeout,
        )
    }
}

fn send_http_request(
    endpoint: &ImdsEndpoint,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    connect_timeout: Duration,
    io_timeout: Duration,
    total_timeout: Duration,
) -> Result<HttpResponse, ImdsError> {
    validate_token_safe(method, "HTTP method")?;
    validate_path_safe(path)?;

    let mut req = Vec::with_capacity(256);
    req.extend_from_slice(method.as_bytes());
    req.push(b' ');
    req.extend_from_slice(path.as_bytes());
    req.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    req.extend_from_slice(endpoint.host_header().as_bytes());
    req.extend_from_slice(b"\r\nConnection: close\r\n");
    for &(k, v) in headers {
        validate_token_safe(k, "header name")?;
        validate_header_safe(v, "header value")?;
        req.extend_from_slice(k.as_bytes());
        req.extend_from_slice(b": ");
        req.extend_from_slice(v.as_bytes());
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"\r\n");

    // Enforce a single monotonic end-to-end deadline across connect, write, and full read
    // so Slowloris peers drip-feeding bytes cannot hang polling or worker shutdown.
    let deadline = Instant::now() + total_timeout;
    let connect_budget = remaining_budget(deadline)?.min(connect_timeout);

    let mut stream = endpoint
        .connect(connect_budget)
        .map_err(|e| ImdsError::Io(e.to_string()))?;
    let _ = stream.set_nodelay(true);

    write_all_with_deadline(&mut stream, &req, deadline, io_timeout)?;
    read_bounded_http_response_stream(&mut stream, deadline, io_timeout)
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn remaining_budget(deadline: Instant) -> Result<Duration, ImdsError> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(ImdsError::Io(
            "IMDS HTTP request exceeded total timeout".into(),
        ));
    }
    Ok(rem)
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut data: &[u8],
    deadline: Instant,
    io_timeout: Duration,
) -> Result<(), ImdsError> {
    while !data.is_empty() {
        let budget = remaining_budget(deadline)?.min(io_timeout);
        let _ = stream.set_write_timeout(Some(budget));
        match stream.write(data) {
            Ok(0) => {
                return Err(ImdsError::Io("IMDS HTTP write returned zero bytes".into()));
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ImdsError::Io(e.to_string())),
        }
    }
    Ok(())
}

fn validate_path_safe(path: &str) -> Result<(), ImdsError> {
    if !path.starts_with('/') {
        return Err(ImdsError::Protocol(
            "IMDS request path must start with `/`".into(),
        ));
    }
    if path.bytes().any(|b| !(0x21..0x7F).contains(&b)) {
        return Err(ImdsError::Protocol(
            "IMDS request path contains forbidden whitespace, control, or non-ASCII bytes".into(),
        ));
    }
    Ok(())
}

fn validate_token_safe(value: &str, label: &str) -> Result<(), ImdsError> {
    if value.is_empty() || value.bytes().any(|b| !(0x21..0x7F).contains(&b)) {
        return Err(ImdsError::Protocol(format!(
            "{label} contains forbidden whitespace, control, or non-ASCII characters"
        )));
    }
    Ok(())
}

fn validate_header_safe(value: &str, label: &str) -> Result<(), ImdsError> {
    if value.bytes().any(|b| !(0x20..0x7F).contains(&b)) {
        return Err(ImdsError::Protocol(format!(
            "{label} contains forbidden control, CRLF, or non-ASCII characters"
        )));
    }
    Ok(())
}

fn read_bounded_http_response_stream(
    stream: &mut TcpStream,
    deadline: Instant,
    io_timeout: Duration,
) -> Result<HttpResponse, ImdsError> {
    read_bounded_http_response_with(|buf| {
        let budget = remaining_budget(deadline)?.min(io_timeout);
        let _ = stream.set_read_timeout(Some(budget));
        loop {
            match stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => {
                    let b = remaining_budget(deadline)?.min(io_timeout);
                    let _ = stream.set_read_timeout(Some(b));
                }
                Err(e) => return Err(ImdsError::Io(e.to_string())),
            }
        }
    })
}

#[cfg(test)]
fn read_bounded_http_response<R: Read>(reader: &mut R) -> Result<HttpResponse, ImdsError> {
    read_bounded_http_response_with(|buf| {
        loop {
            match reader.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(ImdsError::Io(e.to_string())),
            }
        }
    })
}

fn read_bounded_http_response_with<F>(mut read_chunk: F) -> Result<HttpResponse, ImdsError>
where
    F: FnMut(&mut [u8]) -> Result<usize, ImdsError>,
{
    let mut raw = Vec::with_capacity(512);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&raw) {
            if pos > MAX_HTTP_HEADER_BYTES {
                return Err(ImdsError::Protocol(
                    "HTTP response headers exceeded 16 KiB limit".into(),
                ));
            }
            break pos;
        }
        // If we already have more than `MAX_HTTP_HEADER_BYTES + 3` bytes with no `\r\n\r\n`,
        // the header section itself cannot fit within `MAX_HTTP_HEADER_BYTES`.
        if raw.len() > MAX_HTTP_HEADER_BYTES + 3 {
            return Err(ImdsError::Protocol(
                "HTTP response headers exceeded 16 KiB limit".into(),
            ));
        }
        let n = read_chunk(&mut chunk)?;
        if n == 0 {
            return Err(ImdsError::Protocol(
                "unexpected EOF before end of HTTP response headers".into(),
            ));
        }
        // Never truncate bytes from `chunk` past `\r\n\r\n`: body bytes that arrive in
        // the same read as the end of a near-16 KiB header block must be preserved intact.
        raw.extend_from_slice(&chunk[..n]);
    };

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| ImdsError::Protocol("HTTP headers are not valid UTF-8".into()))?;
    let mut lines = header_text.split("\r\n");
    let Some(status_line) = lines.next() else {
        return Err(ImdsError::Protocol("missing HTTP status line".into()));
    };
    let status = parse_status_code(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ImdsError::Protocol("invalid Content-Length header".into()));
                }
                let len = value
                    .parse::<usize>()
                    .map_err(|_| ImdsError::Protocol("invalid Content-Length header".into()))?;
                if len > MAX_HTTP_BODY_BYTES {
                    return Err(ImdsError::Protocol(format!(
                        "HTTP Content-Length {len} exceeds {MAX_HTTP_BODY_BYTES} byte limit"
                    )));
                }
                if let Some(prev) = content_length
                    && prev != len
                {
                    return Err(ImdsError::Protocol(
                        "conflicting duplicate Content-Length headers".into(),
                    ));
                }
                content_length = Some(len);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                if value
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                {
                    is_chunked = true;
                } else {
                    return Err(ImdsError::Protocol(format!(
                        "unsupported Transfer-Encoding `{value}`"
                    )));
                }
            }
        }
    }

    if is_chunked && content_length.is_some() {
        return Err(ImdsError::Protocol(
            "HTTP response contains both Transfer-Encoding: chunked and Content-Length".into(),
        ));
    }

    let initial_body = &raw[header_end + 4..];
    if is_chunked {
        let mut decoder = ChunkedDecoder::new();
        decoder.push(initial_body)?;
        while !decoder.is_done() {
            let n = read_chunk(&mut chunk)?;
            if n == 0 {
                return Err(ImdsError::Protocol(
                    "unexpected EOF inside chunked HTTP body".into(),
                ));
            }
            decoder.push(&chunk[..n])?;
        }
        return Ok(HttpResponse {
            status,
            body: decoder.into_body(),
        });
    }

    let mut body = initial_body.to_vec();
    if let Some(expected) = content_length {
        while body.len() < expected {
            let need = expected - body.len();
            let to_read = need.min(chunk.len());
            let n = read_chunk(&mut chunk[..to_read])?;
            if n == 0 {
                return Err(ImdsError::Protocol(
                    "unexpected EOF before Content-Length satisfied".into(),
                ));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(expected);
        return Ok(HttpResponse { status, body });
    }

    // Fallback: read until EOF up to MAX_HTTP_BODY_BYTES.
    loop {
        if body.len() > MAX_HTTP_BODY_BYTES {
            return Err(ImdsError::Protocol(
                "HTTP response body exceeded 64 KiB limit".into(),
            ));
        }
        let n = read_chunk(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if body.len() > MAX_HTTP_BODY_BYTES {
        return Err(ImdsError::Protocol(
            "HTTP response body exceeded 64 KiB limit".into(),
        ));
    }
    Ok(HttpResponse { status, body })
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_status_code(status_line: &str) -> Result<u16, ImdsError> {
    let mut parts = status_line.split_whitespace();
    let Some(version) = parts.next() else {
        return Err(ImdsError::Protocol("empty HTTP status line".into()));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(ImdsError::Protocol(format!(
            "unsupported HTTP version `{version}`"
        )));
    }
    let Some(code_str) = parts.next() else {
        return Err(ImdsError::Protocol("missing HTTP status code".into()));
    };
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ImdsError::Protocol(format!(
            "invalid HTTP status code `{code_str}`"
        )));
    }
    code_str
        .parse::<u16>()
        .map_err(|_| ImdsError::Protocol(format!("invalid HTTP status code `{code_str}`")))
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ChunkState {
    ReadingSize,
    ReadingData { remaining: usize },
    ReadingDataCrlf,
    ReadingTrailers { total_trailer_bytes: usize },
    Done,
}

/// Incremental O(N) HTTP/1.1 `Transfer-Encoding: chunked` decoder with strict
/// CRLF/trailer validation and bounded body/trailer size limits.
struct ChunkedDecoder {
    state: ChunkState,
    pending: Vec<u8>,
    out: Vec<u8>,
}

impl ChunkedDecoder {
    fn new() -> Self {
        Self {
            state: ChunkState::ReadingSize,
            pending: Vec::new(),
            out: Vec::new(),
        }
    }

    fn is_done(&self) -> bool {
        self.state == ChunkState::Done
    }

    fn into_body(self) -> Vec<u8> {
        self.out
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), ImdsError> {
        self.pending.extend_from_slice(bytes);
        loop {
            match self.state {
                ChunkState::ReadingSize => {
                    let Some(pos) = self.pending.windows(2).position(|w| w == b"\r\n") else {
                        if self.pending.len() > 256 {
                            return Err(ImdsError::Protocol("chunk size line too long".into()));
                        }
                        return Ok(());
                    };
                    let line = std::str::from_utf8(&self.pending[..pos])
                        .map_err(|_| ImdsError::Protocol("invalid UTF-8 in chunk header".into()))?;
                    let size_hex = line.split(';').next().unwrap_or("").trim();
                    if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(ImdsError::Protocol(format!(
                            "invalid chunk size `{size_hex}`"
                        )));
                    }
                    let size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                        ImdsError::Protocol(format!("invalid chunk size `{size_hex}`"))
                    })?;
                    self.pending.drain(..pos + 2);
                    if size == 0 {
                        self.state = ChunkState::ReadingTrailers {
                            total_trailer_bytes: 0,
                        };
                    } else {
                        if self.out.len().saturating_add(size) > MAX_HTTP_BODY_BYTES {
                            return Err(ImdsError::Protocol(
                                "decoded chunked HTTP body exceeded 64 KiB limit".into(),
                            ));
                        }
                        self.state = ChunkState::ReadingData { remaining: size };
                    }
                }
                ChunkState::ReadingData { remaining } => {
                    if self.pending.is_empty() {
                        return Ok(());
                    }
                    let take = remaining.min(self.pending.len());
                    self.out.extend_from_slice(&self.pending[..take]);
                    self.pending.drain(..take);
                    if take == remaining {
                        self.state = ChunkState::ReadingDataCrlf;
                    } else {
                        self.state = ChunkState::ReadingData {
                            remaining: remaining - take,
                        };
                        return Ok(());
                    }
                }
                ChunkState::ReadingDataCrlf => {
                    if self.pending.len() < 2 {
                        return Ok(());
                    }
                    if &self.pending[..2] != b"\r\n" {
                        return Err(ImdsError::Protocol(
                            "missing CRLF after HTTP chunk data".into(),
                        ));
                    }
                    self.pending.drain(..2);
                    self.state = ChunkState::ReadingSize;
                }
                ChunkState::ReadingTrailers {
                    total_trailer_bytes,
                } => {
                    let Some(pos) = self.pending.windows(2).position(|w| w == b"\r\n") else {
                        if total_trailer_bytes.saturating_add(self.pending.len())
                            > MAX_HTTP_TRAILER_BYTES
                        {
                            return Err(ImdsError::Protocol(
                                "HTTP chunked trailers exceeded limit".into(),
                            ));
                        }
                        return Ok(());
                    };
                    if pos == 0 {
                        // Empty line terminates chunked body (either `0\r\n\r\n` or end of trailers).
                        self.pending.drain(..2);
                        self.state = ChunkState::Done;
                        return Ok(());
                    }
                    // Validate trailer line syntax (`name: value`) and bounded size.
                    let line = std::str::from_utf8(&self.pending[..pos])
                        .map_err(|_| ImdsError::Protocol("invalid UTF-8 in HTTP trailer".into()))?;
                    if !line.contains(':') {
                        return Err(ImdsError::Protocol(
                            "malformed trailer line after final HTTP chunk".into(),
                        ));
                    }
                    let next_total = total_trailer_bytes.saturating_add(pos + 2);
                    if next_total > MAX_HTTP_TRAILER_BYTES {
                        return Err(ImdsError::Protocol(
                            "HTTP chunked trailers exceeded limit".into(),
                        ));
                    }
                    self.pending.drain(..pos + 2);
                    self.state = ChunkState::ReadingTrailers {
                        total_trailer_bytes: next_total,
                    };
                }
                ChunkState::Done => return Ok(()),
            }
        }
    }
}

fn decode_utf8_body(body: &[u8]) -> Result<String, ImdsError> {
    std::str::from_utf8(body)
        .map(|s| s.to_owned())
        .map_err(|_| ImdsError::Protocol("HTTP body is not valid UTF-8".into()))
}

/// Parse AWS `spot/instance-action` JSON (e.g. `{"action":"terminate","time":"..."}`)
/// into a [`ReclaimNotice`].
pub fn parse_reclaim_notice(body: &str, configured_notice_ms: u32) -> ReclaimNotice {
    parse_reclaim_notice_at(body, configured_notice_ms, current_unix_ms())
}

/// Deterministic variant of [`parse_reclaim_notice`] using an explicit `now_unix_ms`.
///
/// When `time` parses cleanly as RFC 3339 UTC, computes `target_ms.saturating_sub(now_unix_ms)`
/// so past or imminent deadlines report `0 ms` immediately instead of falling back
/// to a full 120 s window. The fallback budget is used only when `time` is absent
/// or unparseable.
pub fn parse_reclaim_notice_at(
    body: &str,
    configured_notice_ms: u32,
    now_unix_ms: u64,
) -> ReclaimNotice {
    let action = extract_json_string_field(body, "action").unwrap_or_else(|| "terminate".into());
    let raw_time = extract_json_string_field(body, "time");

    let fallback_ms = if configured_notice_ms > 0 {
        u64::from(configured_notice_ms)
    } else {
        DEFAULT_RECLAIM_FALLBACK_MS
    };

    let deadline_ms = match raw_time.as_deref().and_then(parse_rfc3339_utc_unix_ms) {
        Some(target_ms) => {
            let delta = target_ms.saturating_sub(now_unix_ms);
            if configured_notice_ms > 0 {
                delta.min(u64::from(configured_notice_ms))
            } else {
                delta
            }
        }
        None => fallback_ms,
    };

    ReclaimNotice {
        action,
        raw_time,
        deadline_ms,
    }
}

/// Parse AWS `events/recommendations/rebalance` JSON (e.g. `{"noticeTime":"..."}`).
pub fn parse_rebalance_notice(body: &str) -> RebalanceNotice {
    RebalanceNotice {
        notice_time: extract_json_string_field(body, "noticeTime"),
    }
}

/// Minimal zero-dependency extractor for simple top-level JSON string fields
/// (`"key": "value"`).
fn extract_json_string_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;

    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// Parse an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ` or fractional
/// seconds) into Unix milliseconds.
///
/// Strictly bounds years to `1970..=9999`, requires pure ASCII digits on all
/// components including fractional seconds, and uses checked arithmetic so
/// untrusted input can never panic or overflow.
pub fn parse_rfc3339_utc_unix_ms(ts: &str) -> Option<u64> {
    let s = ts.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let year_s = d.next()?;
    let month_s = d.next()?;
    let day_s = d.next()?;
    if d.next().is_some()
        || year_s.len() != 4
        || month_s.len() != 2
        || day_s.len() != 2
        || !year_s.bytes().all(|b| b.is_ascii_digit())
        || !month_s.bytes().all(|b| b.is_ascii_digit())
        || !day_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let year: i64 = year_s.parse().ok()?;
    let month: u32 = month_s.parse().ok()?;
    let day: u32 = day_s.parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }

    let (hms, frac_ms) = match time.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let bytes = frac.as_bytes();
            let d0 = u64::from(bytes[0] - b'0');
            let d1 = bytes.get(1).map_or(0, |&b| u64::from(b - b'0'));
            let d2 = bytes.get(2).map_or(0, |&b| u64::from(b - b'0'));
            (hms, d0 * 100 + d1 * 10 + d2)
        }
        None => (time, 0u64),
    };
    let mut t = hms.split(':');
    let hour_s = t.next()?;
    let min_s = t.next()?;
    let sec_s = t.next()?;
    if t.next().is_some()
        || hour_s.len() != 2
        || min_s.len() != 2
        || sec_s.len() != 2
        || !hour_s.bytes().all(|b| b.is_ascii_digit())
        || !min_s.bytes().all(|b| b.is_ascii_digit())
        || !sec_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u64 = hour_s.parse().ok()?;
    let min: u64 = min_s.parse().ok()?;
    let sec: u64 = sec_s.parse().ok()?;
    if hour >= 24 || min >= 60 || sec >= 60 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    total_secs.checked_mul(1_000)?.checked_add(frac_ms)
}

const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days inverse (`1970-01-01` -> `0`), using checked
/// arithmetic for years in `1970..=9999`.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(i64::try_from(doe).ok()?)?
        .checked_sub(719_468)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Hyperscaler metadata endpoint flavor polled by a [`CloudMetadataAdapter`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MetadataProviderKind {
    AwsImdsV2,
    GcpMetadata,
    AzureScheduledEvents,
}

impl fmt::Display for MetadataProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AwsImdsV2 => f.write_str("aws-imdsv2"),
            Self::GcpMetadata => f.write_str("gcp-metadata"),
            Self::AzureScheduledEvents => f.write_str("azure-scheduled-events"),
        }
    }
}

/// Uniform per-hyperscaler worker-local metadata preemption poller interface.
pub trait CloudMetadataAdapter: Send + Sync {
    fn provider(&self) -> MetadataProviderKind;
    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError>;
}

/// AWS EC2 IMDSv2 adapter wrapping [`ImdsClient`] behind [`CloudMetadataAdapter`].
pub struct AwsImdsV2Adapter {
    client: ImdsClient,
}

impl AwsImdsV2Adapter {
    pub fn new(config: ImdsConfig) -> Self {
        Self {
            client: ImdsClient::new(config),
        }
    }

    pub fn from_client(client: ImdsClient) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &ImdsClient {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut ImdsClient {
        &mut self.client
    }
}

impl CloudMetadataAdapter for AwsImdsV2Adapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::AwsImdsV2
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        self.client.poll_once_at(now_unix_ms)
    }
}

/// Configuration for [`GcpMetadataAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpMetadataConfig {
    pub endpoint: ImdsEndpoint,
    pub request_timeout: Duration,
    /// Remaining deadline budget (ms) surfaced when GCP reports preemption or
    /// host-maintenance termination (defaults to `30_000` ms).
    pub notice_window_ms: u64,
}

impl GcpMetadataConfig {
    pub fn new(endpoint: ImdsEndpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT,
            notice_window_ms: DEFAULT_GCP_NOTICE_WINDOW_MS,
        }
    }
}

/// GCP Compute Engine local metadata preemption and maintenance-event poller.
///
/// Polls:
/// - `GET /computeMetadata/v1/instance/preempted`
/// - `GET /computeMetadata/v1/instance/maintenance-event`
///
/// Always sends the required `Metadata-Flavor: Google` header.
pub struct GcpMetadataAdapter {
    config: GcpMetadataConfig,
}

impl GcpMetadataAdapter {
    pub fn new(config: GcpMetadataConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GcpMetadataConfig {
        &self.config
    }

    fn get_gcp_metadata(&self, path: &str) -> Result<Option<String>, ImdsError> {
        validate_path_safe(path)?;
        let resp = send_http_request(
            &self.config.endpoint,
            "GET",
            &self.config.endpoint.full_path(path),
            &[("Metadata-Flavor", "Google")],
            self.config.request_timeout,
            self.config.request_timeout,
            self.config.request_timeout,
        )?;
        match resp.status {
            200 => Ok(Some(decode_utf8_body(&resp.body)?)),
            404 => Ok(None),
            code => Err(ImdsError::HttpStatus(code)),
        }
    }
}

impl CloudMetadataAdapter for GcpMetadataAdapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::GcpMetadata
    }

    fn poll_once(&mut self, _now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let mut reclaim = match self.get_gcp_metadata(GCP_PREEMPTED_PATH)? {
            Some(body) => {
                let trimmed = body.trim();
                if trimmed.eq_ignore_ascii_case("true") {
                    Some(ReclaimNotice {
                        action: "terminate".into(),
                        raw_time: None,
                        deadline_ms: self.config.notice_window_ms,
                    })
                } else if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("false") {
                    None
                } else {
                    return Err(ImdsError::Protocol(format!(
                        "unexpected GCP preempted value `{trimmed}`"
                    )));
                }
            }
            None => None,
        };

        let mut rebalance = None;
        match self.get_gcp_metadata(GCP_MAINTENANCE_EVENT_PATH) {
            Ok(Some(body)) => {
                let trimmed = body.trim();
                if trimmed.eq_ignore_ascii_case("TERMINATE_ON_HOST_MAINTENANCE") {
                    if reclaim.is_none() {
                        reclaim = Some(ReclaimNotice {
                            action: "terminate".into(),
                            raw_time: None,
                            deadline_ms: self.config.notice_window_ms,
                        });
                    }
                } else if trimmed.eq_ignore_ascii_case("MIGRATE_ON_HOST_MAINTENANCE") {
                    rebalance = Some(RebalanceNotice { notice_time: None });
                }
            }
            Ok(None) => {}
            Err(_) if reclaim.is_some() => {}
            Err(err) => return Err(err),
        }

        Ok(ImdsPollOutcome { rebalance, reclaim })
    }
}

/// Configuration for [`AzureScheduledEventsAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AzureMetadataConfig {
    pub endpoint: ImdsEndpoint,
    pub request_timeout: Duration,
    /// Fallback deadline budget (ms) when an Azure `Preempt`/`Terminate` event
    /// omits `NotBefore` or supplies an unparseable timestamp (defaults to `30_000` ms).
    pub default_notice_window_ms: u64,
}

impl AzureMetadataConfig {
    pub fn new(endpoint: ImdsEndpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT,
            default_notice_window_ms: DEFAULT_AZURE_NOTICE_WINDOW_MS,
        }
    }
}

/// Azure Instance Metadata Service Scheduled Events poller.
///
/// Polls `GET /metadata/scheduledevents?api-version=2020-07-01` with the
/// required `Metadata: true` header.
pub struct AzureScheduledEventsAdapter {
    config: AzureMetadataConfig,
}

impl AzureScheduledEventsAdapter {
    pub fn new(config: AzureMetadataConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AzureMetadataConfig {
        &self.config
    }
}

impl CloudMetadataAdapter for AzureScheduledEventsAdapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::AzureScheduledEvents
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let resp = send_http_request(
            &self.config.endpoint,
            "GET",
            &self.config.endpoint.full_path(AZURE_SCHEDULED_EVENTS_PATH),
            &[("Metadata", "true")],
            self.config.request_timeout,
            self.config.request_timeout,
            self.config.request_timeout,
        )?;
        match resp.status {
            200 => {
                let body = decode_utf8_body(&resp.body)?;
                parse_azure_scheduled_events_at(
                    &body,
                    self.config.default_notice_window_ms,
                    now_unix_ms,
                )
            }
            404 => Ok(ImdsPollOutcome::default()),
            code => Err(ImdsError::HttpStatus(code)),
        }
    }
}

/// Zero-vtable polymorphic wrapper over all supported cloud metadata adapters.
pub enum MultiCloudMetadataPoller {
    Aws(AwsImdsV2Adapter),
    Gcp(GcpMetadataAdapter),
    Azure(AzureScheduledEventsAdapter),
}

impl MultiCloudMetadataPoller {
    pub fn aws(config: ImdsConfig) -> Self {
        Self::Aws(AwsImdsV2Adapter::new(config))
    }

    pub fn gcp(config: GcpMetadataConfig) -> Self {
        Self::Gcp(GcpMetadataAdapter::new(config))
    }

    pub fn azure(config: AzureMetadataConfig) -> Self {
        Self::Azure(AzureScheduledEventsAdapter::new(config))
    }
}

impl CloudMetadataAdapter for MultiCloudMetadataPoller {
    fn provider(&self) -> MetadataProviderKind {
        match self {
            Self::Aws(adapter) => adapter.provider(),
            Self::Gcp(adapter) => adapter.provider(),
            Self::Azure(adapter) => adapter.provider(),
        }
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        match self {
            Self::Aws(adapter) => adapter.poll_once(now_unix_ms),
            Self::Gcp(adapter) => adapter.poll_once(now_unix_ms),
            Self::Azure(adapter) => adapter.poll_once(now_unix_ms),
        }
    }
}

/// Parse an RFC 1123 / IMF-fixdate UTC timestamp (e.g.
/// `"Mon, 19 Sep 2016 18:29:47 GMT"`) into Unix milliseconds.
pub fn parse_rfc1123_utc_unix_ms(ts: &str) -> Option<u64> {
    let trimmed = ts.trim();
    let (weekday, rest) = trimmed.split_once(',')?;
    let weekday = weekday.trim();
    if !matches!(
        weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) && !matches!(
        weekday.to_ascii_lowercase().as_str(),
        "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
    ) {
        return None;
    }

    let mut parts = rest.split_ascii_whitespace();
    let day_s = parts.next()?;
    let month_s = parts.next()?;
    let year_s = parts.next()?;
    let hms_s = parts.next()?;
    let tz_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if !tz_s.eq_ignore_ascii_case("GMT") && !tz_s.eq_ignore_ascii_case("UTC") {
        return None;
    }

    if !(1..=2).contains(&day_s.len())
        || year_s.len() != 4
        || !day_s.bytes().all(|b| b.is_ascii_digit())
        || !year_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let month = match month_s.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };

    let year: i64 = year_s.parse().ok()?;
    let day: u32 = day_s.parse().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }

    let mut t = hms_s.split(':');
    let hour_s = t.next()?;
    let min_s = t.next()?;
    let sec_s = t.next()?;
    if t.next().is_some()
        || hour_s.len() != 2
        || min_s.len() != 2
        || sec_s.len() != 2
        || !hour_s.bytes().all(|b| b.is_ascii_digit())
        || !min_s.bytes().all(|b| b.is_ascii_digit())
        || !sec_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u64 = hour_s.parse().ok()?;
    let min: u64 = min_s.parse().ok()?;
    let sec: u64 = sec_s.parse().ok()?;
    if hour >= 24 || min >= 60 || sec >= 60 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    total_secs.checked_mul(1_000)
}

fn parse_cloud_timestamp_utc_unix_ms(ts: &str) -> Option<u64> {
    parse_rfc3339_utc_unix_ms(ts).or_else(|| parse_rfc1123_utc_unix_ms(ts))
}

#[derive(Default)]
struct AzureScheduledEvent {
    event_type: Option<String>,
    event_status: Option<String>,
    not_before: Option<String>,
}

/// Parse an Azure Scheduled Events JSON payload into an [`ImdsPollOutcome`].
pub fn parse_azure_scheduled_events_at(
    body: &str,
    default_notice_window_ms: u64,
    now_unix_ms: u64,
) -> Result<ImdsPollOutcome, ImdsError> {
    let mut parser = JsonParser::new(body);
    let events = parser.parse_azure_root()?;

    let mut reclaim: Option<ReclaimNotice> = None;
    let mut rebalance: Option<RebalanceNotice> = None;

    for ev in events {
        if let Some(ref status) = ev.event_status
            && (status.eq_ignore_ascii_case("Completed") || status.eq_ignore_ascii_case("Canceled"))
        {
            continue;
        }
        let Some(ref ev_type) = ev.event_type else {
            continue;
        };
        let not_before = ev.not_before.filter(|s| !s.trim().is_empty());

        if ev_type.eq_ignore_ascii_case("Preempt") || ev_type.eq_ignore_ascii_case("Terminate") {
            let deadline_ms = match not_before
                .as_deref()
                .and_then(parse_cloud_timestamp_utc_unix_ms)
            {
                Some(target_ms) => target_ms.saturating_sub(now_unix_ms),
                None => default_notice_window_ms,
            };
            let candidate = ReclaimNotice {
                action: ev_type.to_ascii_lowercase(),
                raw_time: not_before,
                deadline_ms,
            };
            let replace = match &reclaim {
                Some(existing) => candidate.deadline_ms < existing.deadline_ms,
                None => true,
            };
            if replace {
                reclaim = Some(candidate);
            }
        } else if (ev_type.eq_ignore_ascii_case("Freeze")
            || ev_type.eq_ignore_ascii_case("Reboot")
            || ev_type.eq_ignore_ascii_case("Redeploy"))
            && rebalance.is_none()
        {
            rebalance = Some(RebalanceNotice {
                notice_time: not_before,
            });
        }
    }

    Ok(ImdsPollOutcome { rebalance, reclaim })
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), ImdsError> {
        self.skip_ws();
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            Some(b) => Err(ImdsError::Protocol(format!(
                "invalid Azure scheduled events JSON: expected `{}`, found byte 0x{b:02x}",
                expected as char
            ))),
            None => Err(ImdsError::Protocol(format!(
                "invalid Azure scheduled events JSON: unexpected EOF waiting for `{}`",
                expected as char
            ))),
        }
    }

    fn enter_nesting(&mut self) -> Result<(), ImdsError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(ImdsError::Protocol(
                "Azure scheduled events JSON exceeded maximum nesting depth".into(),
            ));
        }
        Ok(())
    }

    fn leave_nesting(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_azure_root(&mut self) -> Result<Vec<AzureScheduledEvent>, ImdsError> {
        self.expect_byte(b'{')?;
        self.enter_nesting()?;
        self.skip_ws();

        let mut events: Option<Vec<AzureScheduledEvent>> = None;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.leave_nesting();
        } else {
            loop {
                let key = self.parse_string()?;
                self.expect_byte(b':')?;
                if key == "Events" {
                    events = Some(self.parse_events_array()?);
                } else {
                    self.skip_value()?;
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b'}') => {
                        self.pos += 1;
                        self.leave_nesting();
                        break;
                    }
                    _ => {
                        return Err(ImdsError::Protocol(
                            "invalid Azure scheduled events JSON: expected `,` or `}`".into(),
                        ));
                    }
                }
            }
        }

        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(ImdsError::Protocol(
                "invalid Azure scheduled events JSON: trailing data after root object".into(),
            ));
        }

        events.ok_or_else(|| {
            ImdsError::Protocol(
                "invalid Azure scheduled events JSON: missing `Events` array".into(),
            )
        })
    }

    fn parse_events_array(&mut self) -> Result<Vec<AzureScheduledEvent>, ImdsError> {
        self.expect_byte(b'[')?;
        self.enter_nesting()?;
        self.skip_ws();

        let mut out = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.leave_nesting();
            return Ok(out);
        }

        loop {
            if out.len() >= MAX_AZURE_EVENTS {
                return Err(ImdsError::Protocol(format!(
                    "Azure scheduled events JSON exceeded {MAX_AZURE_EVENTS} event limit"
                )));
            }
            out.push(self.parse_event_object()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    self.leave_nesting();
                    return Ok(out);
                }
                _ => {
                    return Err(ImdsError::Protocol(
                        "invalid Azure scheduled events JSON: expected `,` or `]`".into(),
                    ));
                }
            }
        }
    }

    fn parse_event_object(&mut self) -> Result<AzureScheduledEvent, ImdsError> {
        self.expect_byte(b'{')?;
        self.enter_nesting()?;
        self.skip_ws();

        let mut ev = AzureScheduledEvent::default();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.leave_nesting();
            return Ok(ev);
        }

        loop {
            let key = self.parse_string()?;
            self.expect_byte(b':')?;
            self.skip_ws();
            match key.as_str() {
                "EventType" => {
                    ev.event_type = self.parse_optional_string()?;
                }
                "EventStatus" => {
                    ev.event_status = self.parse_optional_string()?;
                }
                "NotBefore" => {
                    ev.not_before = self.parse_optional_string()?;
                }
                _ => {
                    self.skip_value()?;
                }
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    self.leave_nesting();
                    return Ok(ev);
                }
                _ => {
                    return Err(ImdsError::Protocol(
                        "invalid Azure scheduled events JSON: expected `,` or `}` in event object"
                            .into(),
                    ));
                }
            }
        }
    }

    fn parse_optional_string(&mut self) -> Result<Option<String>, ImdsError> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"null") {
            self.pos += 4;
            return Ok(None);
        }
        self.parse_string().map(Some)
    }

    fn parse_string(&mut self) -> Result<String, ImdsError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(ImdsError::Protocol(
                            "unterminated escape sequence in JSON string".into(),
                        ));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.bytes.get(self.pos..self.pos + 4).ok_or_else(|| {
                                ImdsError::Protocol(
                                    "truncated \\uXXXX escape in JSON string".into(),
                                )
                            })?;
                            let hex_str = std::str::from_utf8(hex).map_err(|_| {
                                ImdsError::Protocol("invalid \\uXXXX escape in JSON string".into())
                            })?;
                            let code = u32::from_str_radix(hex_str, 16).map_err(|_| {
                                ImdsError::Protocol("invalid \\uXXXX escape in JSON string".into())
                            })?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            } else {
                                out.push(char::REPLACEMENT_CHARACTER);
                            }
                        }
                        _ => {
                            return Err(ImdsError::Protocol(
                                "invalid escape character in JSON string".into(),
                            ));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(ImdsError::Protocol(
                        "unescaped control character in JSON string".into(),
                    ));
                }
                _ => {
                    // Advance across full UTF-8 character slice from the already-validated `&str`.
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len() && (self.bytes[self.pos] & 0xC0) == 0x80 {
                        self.pos += 1;
                    }
                    let slice =
                        std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| {
                            ImdsError::Protocol("invalid UTF-8 inside JSON string".into())
                        })?;
                    out.push_str(slice);
                }
            }
        }
        Err(ImdsError::Protocol("unterminated JSON string".into()))
    }

    fn skip_value(&mut self) -> Result<(), ImdsError> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.enter_nesting()?;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    self.leave_nesting();
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            self.leave_nesting();
                            return Ok(());
                        }
                        _ => {
                            return Err(ImdsError::Protocol(
                                "malformed JSON object in Azure scheduled events".into(),
                            ));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.enter_nesting()?;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    self.leave_nesting();
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            self.leave_nesting();
                            return Ok(());
                        }
                        _ => {
                            return Err(ImdsError::Protocol(
                                "malformed JSON array in Azure scheduled events".into(),
                            ));
                        }
                    }
                }
            }
            Some(b't') if self.bytes[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'f') if self.bytes[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(())
            }
            Some(b'n') if self.bytes[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'-') | Some(b'0'..=b'9') => self.skip_number(),
            _ => Err(ImdsError::Protocol(
                "unexpected token in Azure scheduled events JSON".into(),
            )),
        }
    }

    fn skip_number(&mut self) -> Result<(), ImdsError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(ImdsError::Protocol(
                    "invalid number in Azure scheduled events JSON".into(),
                ));
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ImdsError::Protocol(
                    "invalid fractional number in Azure scheduled events JSON".into(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ImdsError::Protocol(
                    "invalid exponent in Azure scheduled events JSON".into(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    #[test]
    fn endpoint_parser_validates_scheme_and_rejects_crlf() {
        let ep = ImdsEndpoint::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(ep.host_header(), "127.0.0.1:8080");
        assert_eq!(ep.full_path("/latest/api/token"), "/latest/api/token");

        let ep_pref = ImdsEndpoint::parse("http://127.0.0.1:9000/imds/").unwrap();
        assert_eq!(
            ep_pref.full_path("/latest/api/token"),
            "/imds/latest/api/token"
        );

        assert!(ImdsEndpoint::parse("https://169.254.169.254").is_err());
        assert!(ImdsEndpoint::parse("http://127.0.0.1:80\r\nX-Injected: 1").is_err());
        assert!(ImdsEndpoint::parse("http://").is_err());
    }

    #[test]
    fn rfc3339_and_reclaim_notice_parsing() {
        assert_eq!(parse_rfc3339_utc_unix_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.250Z"),
            Some(1_250)
        );
        assert_eq!(
            parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00Z"),
            Some(1_795_910_400_000)
        );

        let notice = parse_reclaim_notice(
            r#"{"action": "terminate", "time": "2099-01-01T00:00:00Z"}"#,
            120_000,
        );
        assert_eq!(notice.action, "terminate");
        assert_eq!(notice.deadline_ms, 120_000);

        let reb = parse_rebalance_notice(r#"{"noticeTime": "2026-11-29T08:48:00Z"}"#);
        assert_eq!(reb.notice_time.as_deref(), Some("2026-11-29T08:48:00Z"));
    }

    #[test]
    fn imdsv2_token_caching_401_refresh_and_notices_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token_requests = Arc::new(AtomicUsize::new(0));
        let reject_first_token = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let srv_tokens = Arc::clone(&token_requests);
        let srv_reject = Arc::clone(&reject_first_token);
        let srv_stop = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut active_token = String::from("tok-1");
            while !srv_stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                if first_line.starts_with("PUT /latest/api/token ") {
                    let count = srv_tokens.fetch_add(1, Ordering::AcqRel) + 1;
                    active_token = format!("tok-{count}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        active_token.len(),
                        active_token
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    continue;
                }

                let sent_token = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("x-aws-ec2-metadata-token")
                            .then(|| v.trim())
                    })
                    .unwrap_or("");

                if srv_reject.swap(false, Ordering::AcqRel) || sent_token != active_token {
                    let _ = stream.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }

                if first_line.starts_with("GET /latest/meta-data/events/recommendations/rebalance ")
                {
                    let body = r#"{"noticeTime":"2026-11-29T08:48:00Z"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /latest/meta-data/spot/instance-action ") {
                    let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
        let mut client = ImdsClient::new(ImdsConfig::new(ep, 50, 120_000));

        // Poll 1: acquires token once and caches it for both metadata requests.
        let out1 = client.poll_once().unwrap();
        assert!(out1.rebalance.is_some());
        assert_eq!(out1.reclaim.as_ref().unwrap().action, "terminate");
        assert_eq!(out1.reclaim.as_ref().unwrap().deadline_ms, 120_000);
        assert_eq!(token_requests.load(Ordering::Acquire), 1);

        // Poll 2: reuses cached token (still 1 token fetch).
        let _ = client.poll_once().unwrap();
        assert_eq!(token_requests.load(Ordering::Acquire), 1);

        // Poll 3: server rejects cached token with 401 -> automatic single refresh!
        reject_first_token.store(true, Ordering::Release);
        let out3 = client.poll_once().unwrap();
        assert!(out3.reclaim.is_some());
        assert_eq!(token_requests.load(Ordering::Acquire), 2);

        stop.store(true, Ordering::Release);
        handle.join().unwrap();
    }

    #[test]
    fn rfc3339_rejects_overflow_years_and_bad_fractionals_and_past_reclaim_is_zero() {
        // Extreme / out-of-range years must return None without panicking.
        assert_eq!(
            parse_rfc3339_utc_unix_ms("9999999999999999-01-01T00:00:00Z"),
            None
        );
        assert_eq!(parse_rfc3339_utc_unix_ms("10000-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("1969-12-31T23:59:59Z"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("-2026-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("+2026-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("2025-02-29T00:00:00Z"), None);
        assert!(parse_rfc3339_utc_unix_ms("2024-02-29T00:00:00Z").is_some());

        // Malformed fractional seconds (`+5`, trailing garbage, empty) must be rejected.
        assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.+5Z"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.12xZ"), None);
        assert_eq!(parse_rfc3339_utc_unix_ms("2026-11-29T00:00:00.Z"), None);
        assert_eq!(
            parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.5Z"),
            Some(1_500)
        );
        assert_eq!(
            parse_rfc3339_utc_unix_ms("1970-01-01T00:00:01.050999Z"),
            Some(1_050)
        );

        // Past or exact-now RFC 3339 reclaim timestamp MUST report 0ms (never 120s fallback!).
        let now_ms = parse_rfc3339_utc_unix_ms("2026-11-29T12:00:00Z").unwrap();
        let past = parse_reclaim_notice_at(
            r#"{"action":"terminate","time":"2026-11-29T11:59:55Z"}"#,
            120_000,
            now_ms,
        );
        assert_eq!(past.deadline_ms, 0);

        let imminent = parse_reclaim_notice_at(
            r#"{"action":"terminate","time":"2026-11-29T12:00:00Z"}"#,
            120_000,
            now_ms,
        );
        assert_eq!(imminent.deadline_ms, 0);

        // Missing or unparseable time falls back to configured budget.
        let unparseable = parse_reclaim_notice_at(
            r#"{"action":"terminate","time":"not-a-date"}"#,
            90_000,
            now_ms,
        );
        assert_eq!(unparseable.deadline_ms, 90_000);
    }

    #[test]
    fn slowloris_peer_aborts_within_total_request_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = Arc::clone(&stop);

        let srv = thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            // Drip-feed 1 byte every 40ms (faster than io_timeout=500ms, exceeding total_timeout=200ms).
            for b in b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n" {
                if srv_stop.load(Ordering::Acquire) {
                    break;
                }
                if stream.write_all(&[*b]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
        });

        let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
        let mut cfg = ImdsConfig::new(ep, 50, 120_000);
        cfg.io_timeout = Duration::from_millis(500);
        cfg.total_timeout = Duration::from_millis(200);
        let mut client = ImdsClient::new(cfg);

        let start = Instant::now();
        let res = client.poll_once();
        let elapsed = start.elapsed();

        assert!(res.is_err(), "Slowloris peer must fail with timeout error");
        assert!(
            elapsed < Duration::from_millis(450),
            "Slowloris request must abort near total_timeout=200ms, took {elapsed:?}"
        );

        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }

    #[test]
    fn near_16k_header_preserves_body_in_same_chunk_and_rejects_oversized_headers() {
        use std::io::Cursor;

        // Header block of ~16,300 bytes + "\r\n\r\n" + body arriving cleanly across reads.
        let mut resp = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nX-Pad: ".to_vec();
        let pad_len = (MAX_HTTP_HEADER_BYTES - 16) - resp.len();
        resp.resize(resp.len() + pad_len, b'a');
        resp.extend_from_slice(b"\r\n\r\nhello-world!");

        let mut cur = Cursor::new(resp);
        let parsed = read_bounded_http_response(&mut cur).unwrap();
        assert_eq!(parsed.status, 200);
        assert_eq!(parsed.body, b"hello-world!");

        // Header block strictly > 16 KiB must be rejected.
        let mut too_big = b"HTTP/1.1 200 OK\r\nX-Pad: ".to_vec();
        too_big.resize(MAX_HTTP_HEADER_BYTES + 8, b'b');
        too_big.extend_from_slice(b"\r\n\r\nok");
        let mut cur_big = Cursor::new(too_big);
        assert!(matches!(
            read_bounded_http_response(&mut cur_big),
            Err(ImdsError::Protocol(_))
        ));
    }

    #[test]
    fn http_parser_rejects_smuggling_headers_and_decodes_chunked_incrementally() {
        use std::io::Cursor;

        // Conflicting Content-Length headers rejected.
        let dup_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\nabcd";
        assert!(matches!(
            read_bounded_http_response(&mut Cursor::new(&dup_cl[..])),
            Err(ImdsError::Protocol(_))
        ));

        // Simultaneous Transfer-Encoding: chunked + Content-Length rejected.
        let both =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n4\r\nabcd\r\n0\r\n\r\n";
        assert!(matches!(
            read_bounded_http_response(&mut Cursor::new(&both[..])),
            Err(ImdsError::Protocol(_))
        ));

        // Valid chunked response with trailers.
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let ok = read_bounded_http_response(&mut Cursor::new(&chunked[..])).unwrap();
        assert_eq!(ok.body, b"hello world");

        // Malformed final chunk without trailing CRLF / invalid trailer rejected.
        let bad_term =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\ngarbage\r\n";
        assert!(matches!(
            read_bounded_http_response(&mut Cursor::new(&bad_term[..])),
            Err(ImdsError::Protocol(_))
        ));

        // Path validation rejects spaces, non-ASCII, and missing leading slash.
        assert!(validate_path_safe("/latest/meta-data/spot/instance-action").is_ok());
        assert!(validate_path_safe("/latest/foo HTTP/1.1").is_err());
        assert!(validate_path_safe("latest/no-leading-slash").is_err());
        assert!(validate_path_safe("/latest/\u{00e9}").is_err());
    }

    #[test]
    fn poll_once_preserves_reclaim_notice_when_rebalance_endpoint_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = Arc::clone(&stop);

        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !srv_stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                if first.starts_with("PUT /latest/api/token ") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\ntok-x",
                    );
                } else if first.starts_with("GET /latest/meta-data/spot/instance-action ") {
                    let body = r#"{"action":"terminate","time":"2099-01-01T00:00:00Z"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    // Simulate 500 error on rebalance endpoint!
                    let _ = stream.write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let ep = ImdsEndpoint::parse(&format!("http://{addr}")).unwrap();
        let mut client = ImdsClient::new(ImdsConfig::new(ep, 50, 120_000));
        let outcome = client.poll_once().unwrap();
        assert!(
            outcome.reclaim.is_some(),
            "200 OK reclaim notice must NEVER be discarded when rebalance poll fails"
        );
        assert!(outcome.rebalance.is_none());

        stop.store(true, Ordering::Release);
        srv.join().unwrap();
    }
}
