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

const IMDS_TOKEN_PATH: &str = "/latest/api/token";
const IMDS_RECLAIM_PATH: &str = "/latest/meta-data/spot/instance-action";
const IMDS_REBALANCE_PATH: &str = "/latest/meta-data/events/recommendations/rebalance";

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(1);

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
        if rest
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || b == b'\r' || b == b'\n')
        {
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
    pub fn poll_once(&mut self) -> Result<ImdsPollOutcome, ImdsError> {
        let reclaim = match self.get_metadata(IMDS_RECLAIM_PATH)? {
            Some(body) => Some(parse_reclaim_notice(
                &body,
                self.config.configured_reclaim_notice_ms,
            )),
            None => None,
        };
        let rebalance = self
            .get_metadata(IMDS_REBALANCE_PATH)?
            .map(|body| parse_rebalance_notice(&body));
        Ok(ImdsPollOutcome { rebalance, reclaim })
    }

    /// Fetch an IMDS metadata item with IMDSv2 token caching and automatic
    /// single-retry refresh on `401 Unauthorized`.
    ///
    /// Returns `Ok(None)` on `404 Not Found`.
    pub fn get_metadata(&mut self, path: &str) -> Result<Option<String>, ImdsError> {
        validate_header_safe(path, "request path")?;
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
        validate_header_safe(method, "HTTP method")?;
        validate_header_safe(path, "HTTP path")?;

        let mut req = Vec::with_capacity(256);
        req.extend_from_slice(method.as_bytes());
        req.push(b' ');
        req.extend_from_slice(path.as_bytes());
        req.extend_from_slice(b" HTTP/1.1\r\nHost: ");
        req.extend_from_slice(self.config.endpoint.host_header().as_bytes());
        req.extend_from_slice(b"\r\nConnection: close\r\n");
        for &(k, v) in headers {
            validate_header_safe(k, "header name")?;
            validate_header_safe(v, "header value")?;
            req.extend_from_slice(k.as_bytes());
            req.extend_from_slice(b": ");
            req.extend_from_slice(v.as_bytes());
            req.extend_from_slice(b"\r\n");
        }
        req.extend_from_slice(b"\r\n");

        let mut stream = self
            .config
            .endpoint
            .connect(self.config.connect_timeout)
            .map_err(|e| ImdsError::Io(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(self.config.io_timeout));
        let _ = stream.set_write_timeout(Some(self.config.io_timeout));

        stream
            .write_all(&req)
            .map_err(|e| ImdsError::Io(e.to_string()))?;
        read_bounded_http_response(&mut stream)
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn validate_header_safe(value: &str, label: &str) -> Result<(), ImdsError> {
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || b < 0x20 || b == 0x7F)
    {
        return Err(ImdsError::Protocol(format!(
            "{label} contains forbidden control or CRLF characters"
        )));
    }
    Ok(())
}

fn read_bounded_http_response<R: Read>(reader: &mut R) -> Result<HttpResponse, ImdsError> {
    let mut raw = Vec::with_capacity(512);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(ImdsError::Protocol(
                "HTTP response headers exceeded 16 KiB limit".into(),
            ));
        }
        match reader.read(&mut chunk) {
            Ok(0) => {
                return Err(ImdsError::Protocol(
                    "unexpected EOF before end of HTTP response headers".into(),
                ));
            }
            Ok(n) => {
                let take = n.min(MAX_HTTP_HEADER_BYTES + 4 - raw.len());
                raw.extend_from_slice(&chunk[..take]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ImdsError::Io(e.to_string())),
        }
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
                let len = value
                    .parse::<usize>()
                    .map_err(|_| ImdsError::Protocol("invalid Content-Length header".into()))?;
                if len > MAX_HTTP_BODY_BYTES {
                    return Err(ImdsError::Protocol(format!(
                        "HTTP Content-Length {len} exceeds {MAX_HTTP_BODY_BYTES} byte limit"
                    )));
                }
                content_length = Some(len);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let mut body = raw[header_end + 4..].to_vec();
    if is_chunked {
        while body.len() <= MAX_HTTP_BODY_BYTES + 1024 {
            if let Some(decoded) = try_decode_chunked(&body)? {
                return Ok(HttpResponse {
                    status,
                    body: decoded,
                });
            }
            match reader.read(&mut chunk) {
                Ok(0) => {
                    return Err(ImdsError::Protocol(
                        "unexpected EOF inside chunked HTTP body".into(),
                    ));
                }
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(ImdsError::Io(e.to_string())),
            }
        }
        return Err(ImdsError::Protocol(
            "chunked HTTP response exceeded body size limit".into(),
        ));
    }

    if let Some(expected) = content_length {
        while body.len() < expected {
            let need = expected - body.len();
            let to_read = need.min(chunk.len());
            match reader.read(&mut chunk[..to_read]) {
                Ok(0) => {
                    return Err(ImdsError::Protocol(
                        "unexpected EOF before Content-Length satisfied".into(),
                    ));
                }
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(ImdsError::Io(e.to_string())),
            }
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
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ImdsError::Io(e.to_string())),
        }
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

fn try_decode_chunked(buf: &[u8]) -> Result<Option<Vec<u8>>, ImdsError> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(rel_end) = buf[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&buf[pos..pos + rel_end])
            .map_err(|_| ImdsError::Protocol("invalid UTF-8 in chunk header".into()))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| ImdsError::Protocol(format!("invalid chunk size `{size_hex}`")))?;
        pos += rel_end + 2;
        if size == 0 {
            if buf.len() < pos + 2 {
                return Ok(None);
            }
            return Ok(Some(out));
        }
        if out.len().saturating_add(size) > MAX_HTTP_BODY_BYTES {
            return Err(ImdsError::Protocol(
                "decoded chunked HTTP body exceeded 64 KiB limit".into(),
            ));
        }
        if buf.len() < pos + size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        if &buf[pos + size..pos + size + 2] != b"\r\n" {
            return Err(ImdsError::Protocol(
                "missing CRLF after HTTP chunk data".into(),
            ));
        }
        pos += size + 2;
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
    let action = extract_json_string_field(body, "action").unwrap_or_else(|| "terminate".into());
    let raw_time = extract_json_string_field(body, "time");

    let fallback_ms = if configured_notice_ms > 0 {
        u64::from(configured_notice_ms)
    } else {
        DEFAULT_RECLAIM_FALLBACK_MS
    };

    let deadline_ms = raw_time
        .as_deref()
        .and_then(parse_rfc3339_utc_unix_ms)
        .and_then(|target_ms| {
            let now_ms = current_unix_ms();
            let delta = target_ms.checked_sub(now_ms)?;
            if delta == 0 {
                return None;
            }
            // Clamp to configured notice budget if the worker has an explicit bound.
            if configured_notice_ms > 0 {
                Some(delta.min(u64::from(configured_notice_ms)))
            } else {
                Some(delta)
            }
        })
        .unwrap_or(fallback_ms);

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
pub fn parse_rfc3339_utc_unix_ms(ts: &str) -> Option<u64> {
    let s = ts.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (hms, frac_ms) = match time.split_once('.') {
        Some((hms, frac)) => {
            let digits: String = frac.chars().take(3).collect();
            let mut ms = digits.parse::<u64>().ok()?;
            for _ in digits.len()..3 {
                ms *= 10;
            }
            (hms, ms)
        }
        None => (time, 0u64),
    };
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour >= 24 || min >= 60 || sec >= 60 {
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

/// Howard Hinnant's civil-from-days inverse (`1970-01-01` -> `0`).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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
}
