//! HTTP/1.1 [`LocationFetch`] client for `GET /v1/internal/locations/<job_id>`.
//!
//! Pure-std, `#![forbid(unsafe_code)]`, zero external crate dependencies.
//!
//! [`ApiLocationFetch`] implements [`LocationFetch`] against `rvisor-infra-api`'s internal
//! locations endpoint, enforcing strict response size bounds, a total per-request I/O deadline
//! across read/write loops, prompt cancellation of in-flight sockets, and strict HTTP/1.1 +
//! RFC 8259 JSON validation.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{self, Write as _};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::location::{LocationEntry, MESH_ID_BIT, MeshSet};
use crate::location_resolver::{LocationFetch, LocationFetchError};

/// Default TCP connect timeout for [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default total I/O timeout for one HTTP request/response exchange in [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum HTTP response size (headers + body, 64 KiB) accepted by [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_MAX_RESPONSE_BYTES: usize = 65_536;

/// Maximum JSON nesting depth accepted while parsing a location response.
const MAX_JSON_DEPTH: usize = 64;

/// Configuration for [`ApiLocationFetch`].
///
/// `bearer_token` is redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct ApiLocationClientConfig {
    /// Socket address of the `rvisor-infra-api` server (e.g. `127.0.0.1:8080`).
    pub base_addr: SocketAddr,
    /// Optional bearer token sent in `Authorization: Bearer <token>`.
    pub bearer_token: Option<String>,
    /// Maximum time to establish the TCP connection.
    pub connect_timeout: Duration,
    /// Total deadline for writing the request and reading the full response.
    pub io_timeout: Duration,
    /// Maximum HTTP response size in bytes (header block and body).
    pub max_response_bytes: usize,
}

impl ApiLocationClientConfig {
    /// Construct a default configuration targeting `base_addr`.
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            bearer_token: None,
            connect_timeout: DEFAULT_API_LOCATION_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_API_LOCATION_IO_TIMEOUT,
            max_response_bytes: DEFAULT_API_LOCATION_MAX_RESPONSE_BYTES,
        }
    }

    /// Set the `Authorization: Bearer <token>` credential.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Override `connect_timeout` and `io_timeout`.
    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Override `max_response_bytes`.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Validate all configuration fields before constructing [`ApiLocationFetch`].
    pub fn validate(&self) -> Result<(), LocationFetchError> {
        if self.connect_timeout.is_zero() {
            return Err(LocationFetchError::new(
                "connect_timeout must be greater than zero",
            ));
        }
        if self.io_timeout.is_zero() {
            return Err(LocationFetchError::new(
                "io_timeout must be greater than zero",
            ));
        }
        if self.max_response_bytes == 0 {
            return Err(LocationFetchError::new(
                "max_response_bytes must be greater than zero",
            ));
        }
        validate_concrete_socket_addr(self.base_addr, "base_addr")?;
        if let Some(tok) = &self.bearer_token {
            if tok.is_empty() {
                return Err(LocationFetchError::new("bearer_token must not be empty"));
            }
            if tok.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(LocationFetchError::new(
                    "bearer_token must not contain ASCII control characters",
                ));
            }
        }
        Ok(())
    }
}

impl fmt::Debug for ApiLocationClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiLocationClientConfig")
            .field("base_addr", &self.base_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

#[derive(Default)]
struct ClientState {
    cancelled: bool,
    next_stream_id: u64,
    active_streams: HashMap<u64, TcpStream>,
}

/// Blocking HTTP/1.1 [`LocationFetch`] client for `GET /v1/internal/locations/<job_id>`.
pub struct ApiLocationFetch {
    config: ApiLocationClientConfig,
    state: Mutex<ClientState>,
}

impl fmt::Debug for ApiLocationFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiLocationFetch")
            .field("config", &self.config)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ApiLocationFetch {
    /// Validate `config` and construct a new [`ApiLocationFetch`] client.
    pub fn new(config: ApiLocationClientConfig) -> Result<Self, LocationFetchError> {
        config.validate()?;
        Ok(Self {
            config,
            state: Mutex::new(ClientState::default()),
        })
    }

    /// Return a reference to the client's validated configuration.
    pub fn config(&self) -> &ApiLocationClientConfig {
        &self.config
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    /// Mark the client cancelled and shut down every in-flight TCP stream so blocked
    /// [`LocationFetch::fetch`] calls unblock promptly.
    ///
    /// Subsequent [`LocationFetch::fetch`] calls fail immediately without opening a socket.
    pub fn cancel(&self) {
        let streams: Vec<TcpStream> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled = true;
            st.active_streams.drain().map(|(_, s)| s).collect()
        };
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn register_stream(
        &self,
        stream: &TcpStream,
    ) -> Result<ActiveStreamGuard<'_>, LocationFetchError> {
        let cloned = stream
            .try_clone()
            .map_err(|e| LocationFetchError::new(format!("clone location socket: {e}")))?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            drop(st);
            let _ = stream.shutdown(Shutdown::Both);
            return Err(LocationFetchError::new("location client cancelled"));
        }
        let id = st.next_stream_id;
        st.next_stream_id = st.next_stream_id.wrapping_add(1);
        st.active_streams.insert(id, cloned);
        Ok(ActiveStreamGuard {
            state: &self.state,
            id,
        })
    }

    fn build_request(&self, job_id: JobId) -> String {
        let mut req = String::with_capacity(256);
        let _ = write!(
            req,
            "GET /v1/internal/locations/{job_id} HTTP/1.1\r\n\
             Host: {}\r\n\
             Accept: application/json\r\n\
             Connection: close\r\n",
            self.config.base_addr
        );
        if let Some(tok) = &self.config.bearer_token {
            let _ = write!(req, "Authorization: Bearer {tok}\r\n");
        }
        req.push_str("\r\n");
        req
    }
}

impl Drop for ApiLocationFetch {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct ActiveStreamGuard<'a> {
    state: &'a Mutex<ClientState>,
    id: u64,
}

impl Drop for ActiveStreamGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_streams.remove(&self.id);
    }
}

impl LocationFetch for ApiLocationFetch {
    fn fetch(&self, job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
        if self.is_cancelled() {
            return Err(LocationFetchError::new("location client cancelled"));
        }

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                .map_err(|e| {
                    if self.is_cancelled() {
                        LocationFetchError::new("location client cancelled")
                    } else {
                        LocationFetchError::new(format!("connect {}: {e}", self.config.base_addr))
                    }
                })?;

        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(self.config.io_timeout))
            .map_err(|e| LocationFetchError::new(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(self.config.io_timeout))
            .map_err(|e| LocationFetchError::new(format!("set_write_timeout: {e}")))?;

        // Register before any I/O while checking `cancelled` under the same lock so `cancel()`
        // cannot race past registration.
        let _guard = self.register_stream(&stream)?;

        let deadline = Instant::now() + self.config.io_timeout;
        let req = self.build_request(job_id);

        write_all_with_deadline(&mut stream, req.as_bytes(), deadline, || {
            self.is_cancelled()
        })?;

        let resp = read_http_response(
            &mut stream,
            self.config.max_response_bytes,
            deadline,
            || self.is_cancelled(),
        )?;

        match resp.status {
            200 => parse_location_entry(job_id, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(LocationFetchError::new(format!(
                "location API returned HTTP {status}"
            ))),
        }
    }
}

// ===========================================================================
// HTTP/1.1 Transport & Framing
// ===========================================================================

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn remaining_before(
    deadline: Instant,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Duration, LocationFetchError> {
    if is_cancelled() {
        return Err(LocationFetchError::new("location client cancelled"));
    }
    match deadline.checked_duration_since(Instant::now()) {
        Some(rem) if !rem.is_zero() => Ok(rem),
        _ => Err(LocationFetchError::new("location fetch timed out")),
    }
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Instant,
    is_cancelled: impl Fn() -> bool,
) -> Result<(), LocationFetchError> {
    while !buf.is_empty() {
        let rem = remaining_before(deadline, &is_cancelled)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| LocationFetchError::new(format!("set_write_timeout: {e}")))?;
        match stream.write(buf) {
            Ok(0) => {
                return Err(if is_cancelled() {
                    LocationFetchError::new("location client cancelled")
                } else {
                    LocationFetchError::new("unexpected EOF while writing HTTP request")
                });
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout_error(&e) => {
                return Err(if is_cancelled() {
                    LocationFetchError::new("location client cancelled")
                } else {
                    LocationFetchError::new("location fetch timed out")
                });
            }
            Err(e) => {
                return Err(if is_cancelled() {
                    LocationFetchError::new("location client cancelled")
                } else {
                    LocationFetchError::new(format!("write HTTP request: {e}"))
                });
            }
        }
    }
    Ok(())
}

fn read_once_with_deadline(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
    is_cancelled: &impl Fn() -> bool,
) -> Result<usize, LocationFetchError> {
    loop {
        let rem = remaining_before(deadline, is_cancelled)?;
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| LocationFetchError::new(format!("set_read_timeout: {e}")))?;
        match stream.read(buf) {
            Ok(n) => {
                if n == 0 && is_cancelled() {
                    return Err(LocationFetchError::new("location client cancelled"));
                }
                return Ok(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout_error(&e) => {
                return Err(if is_cancelled() {
                    LocationFetchError::new("location client cancelled")
                } else {
                    LocationFetchError::new("location fetch timed out")
                });
            }
            Err(e) => {
                return Err(if is_cancelled() {
                    LocationFetchError::new("location client cancelled")
                } else {
                    LocationFetchError::new(format!("read HTTP response: {e}"))
                });
            }
        }
    }
}

fn is_timeout_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

fn read_http_response(
    stream: &mut TcpStream,
    max_response_bytes: usize,
    deadline: Instant,
    is_cancelled: impl Fn() -> bool,
) -> Result<HttpResponse, LocationFetchError> {
    let mut raw = Vec::with_capacity(max_response_bytes.min(4096));
    let mut tmp = [0u8; 4096];
    let mut total_wire_bytes: usize = 0;

    // 1. Read until `\r\n\r\n` header terminator, bounded by `max_response_bytes`.
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() >= max_response_bytes {
            return Err(LocationFetchError::new(
                "HTTP response headers exceed max_response_bytes",
            ));
        }
        let max_read = (max_response_bytes - raw.len()).min(tmp.len());
        let n = read_once_with_deadline(stream, &mut tmp[..max_read], deadline, &is_cancelled)?;
        if n == 0 {
            return Err(LocationFetchError::new(
                "unexpected EOF while reading HTTP response headers",
            ));
        }
        raw.extend_from_slice(&tmp[..n]);
        total_wire_bytes += n;
    };

    let header_block_len = header_end + 4;
    if header_block_len > max_response_bytes {
        return Err(LocationFetchError::new(
            "HTTP response headers exceed max_response_bytes",
        ));
    }

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| LocationFetchError::new("non-UTF-8 HTTP response headers"))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| LocationFetchError::new("missing HTTP status line"))?;
    let status = parse_http_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        if line.is_empty() {
            return Err(LocationFetchError::new("unexpected empty HTTP header line"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(LocationFetchError::new("malformed HTTP response header"));
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(LocationFetchError::new("invalid HTTP response header name"));
        }
        let value = value.trim_matches(|c| c == ' ' || c == '\t');
        if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(LocationFetchError::new("invalid Content-Length header"));
            }
            let parsed = value
                .parse::<usize>()
                .map_err(|_| LocationFetchError::new("Content-Length overflow"))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(LocationFetchError::new(
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            let mut saw_any = false;
            for coding in value.split(',') {
                let coding = coding.trim_matches(|c| c == ' ' || c == '\t');
                if coding.is_empty() {
                    continue;
                }
                saw_any = true;
                if coding.eq_ignore_ascii_case("chunked") {
                    if is_chunked {
                        return Err(LocationFetchError::new(
                            "duplicate chunked Transfer-Encoding",
                        ));
                    }
                    is_chunked = true;
                } else {
                    return Err(LocationFetchError::new("unsupported Transfer-Encoding"));
                }
            }
            if !saw_any {
                return Err(LocationFetchError::new("empty Transfer-Encoding header"));
            }
        }
    }

    if is_chunked && content_length.is_some() {
        return Err(LocationFetchError::new(
            "contradictory Content-Length and Transfer-Encoding headers",
        ));
    }

    let mut tail = raw[header_block_len..].to_vec();

    let body = if is_chunked {
        decode_chunked_body(
            stream,
            &mut tail,
            max_response_bytes,
            &mut total_wire_bytes,
            deadline,
            &is_cancelled,
        )?
    } else if let Some(expected) = content_length {
        if expected > max_response_bytes
            || header_block_len.saturating_add(expected) > max_response_bytes
        {
            return Err(LocationFetchError::new(
                "HTTP response Content-Length exceeds max_response_bytes",
            ));
        }
        if tail.len() > expected {
            tail.truncate(expected);
        } else {
            tail.reserve(expected - tail.len());
            while tail.len() < expected {
                let remaining = expected - tail.len();
                let to_read = remaining.min(tmp.len());
                let n =
                    read_once_with_deadline(stream, &mut tmp[..to_read], deadline, &is_cancelled)?;
                if n == 0 {
                    return Err(LocationFetchError::new(format!(
                        "truncated HTTP response body (got {} of {expected} bytes)",
                        tail.len()
                    )));
                }
                tail.extend_from_slice(&tmp[..n]);
            }
        }
        tail
    } else {
        // EOF-delimited `Connection: close` response.
        loop {
            if tail.len() > max_response_bytes || total_wire_bytes > max_response_bytes {
                return Err(LocationFetchError::new(
                    "HTTP response body exceeds max_response_bytes",
                ));
            }
            let n = read_once_with_deadline(stream, &mut tmp, deadline, &is_cancelled)?;
            if n == 0 {
                break;
            }
            total_wire_bytes = total_wire_bytes.saturating_add(n);
            if tail.len().saturating_add(n) > max_response_bytes
                || total_wire_bytes > max_response_bytes
            {
                return Err(LocationFetchError::new(
                    "HTTP response body exceeds max_response_bytes",
                ));
            }
            tail.extend_from_slice(&tmp[..n]);
        }
        tail
    };

    Ok(HttpResponse { status, body })
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_status_line(line: &str) -> Result<u16, LocationFetchError> {
    let Some((version, rest)) = line.split_once(' ') else {
        return Err(LocationFetchError::new("malformed HTTP status line"));
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(LocationFetchError::new("unsupported HTTP version"));
    }
    let code_str = rest.split_once(' ').map_or(rest, |(code, _)| code);
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LocationFetchError::new("invalid HTTP status code"));
    }
    let code = code_str
        .parse::<u16>()
        .map_err(|_| LocationFetchError::new("invalid HTTP status code"))?;
    if !(100..=599).contains(&code) {
        return Err(LocationFetchError::new("HTTP status code out of range"));
    }
    Ok(code)
}

fn decode_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    max_response_bytes: usize,
    total_wire_bytes: &mut usize,
    deadline: Instant,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>, LocationFetchError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    let mut fill_until = |buf: &mut Vec<u8>,
                          total_wire_bytes: &mut usize,
                          needed_end: usize|
     -> Result<(), LocationFetchError> {
        while buf.len() < needed_end {
            let n = read_once_with_deadline(stream, &mut tmp, deadline, is_cancelled)?;
            if n == 0 {
                return Err(LocationFetchError::new(
                    "unexpected EOF in chunked HTTP response body",
                ));
            }
            *total_wire_bytes = total_wire_bytes.saturating_add(n);
            if *total_wire_bytes > max_response_bytes {
                return Err(LocationFetchError::new(
                    "chunked HTTP response exceeds max_response_bytes",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        Ok(())
    };

    loop {
        let line_end = loop {
            if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            fill_until(buf, total_wire_bytes, buf.len() + 1)?;
        };
        let size_line = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| LocationFetchError::new("non-UTF-8 chunk size line"))?;
        let hex_part = size_line
            .split(';')
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == ' ' || c == '\t');
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LocationFetchError::new("invalid HTTP chunk size"));
        }
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| LocationFetchError::new("HTTP chunk size overflow"))?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Consume optional trailer lines terminated by an empty `\r\n` line.
            loop {
                let trailer_end = loop {
                    if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                        break cursor + rel;
                    }
                    fill_until(buf, total_wire_bytes, buf.len() + 1)?;
                };
                if trailer_end == cursor {
                    // Reached the terminating empty line (`\r\n`).
                    break;
                }
                cursor = trailer_end + 2;
            }
            break;
        }

        if out.len().saturating_add(chunk_len) > max_response_bytes {
            return Err(LocationFetchError::new(
                "decoded chunked body exceeds max_response_bytes",
            ));
        }

        let Some(chunk_end) = cursor.checked_add(chunk_len) else {
            return Err(LocationFetchError::new("HTTP chunk length overflow"));
        };
        let Some(after_crlf) = chunk_end.checked_add(2) else {
            return Err(LocationFetchError::new("HTTP chunk length overflow"));
        };
        fill_until(buf, total_wire_bytes, after_crlf)?;
        if &buf[chunk_end..after_crlf] != b"\r\n" {
            return Err(LocationFetchError::new("missing CRLF after HTTP chunk"));
        }
        out.extend_from_slice(&buf[cursor..chunk_end]);
        cursor = after_crlf;

        if cursor > 8192 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

// ===========================================================================
// Location JSON Decoding & Validation
// ===========================================================================

fn is_unspecified_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
        }
    }
}

fn is_multicast_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_multicast(),
        IpAddr::V6(v6) => {
            v6.is_multicast() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_multicast())
        }
    }
}

fn is_ipv4_limited_broadcast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_broadcast(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| v4.is_broadcast()),
    }
}

fn validate_concrete_socket_addr(addr: SocketAddr, label: &str) -> Result<(), LocationFetchError> {
    if addr.port() == 0 {
        return Err(LocationFetchError::new(format!(
            "{label} port must not be 0"
        )));
    }
    if is_unspecified_addr(addr.ip()) {
        return Err(LocationFetchError::new(format!(
            "{label} IP must not be unspecified"
        )));
    }
    if is_multicast_addr(addr.ip()) {
        return Err(LocationFetchError::new(format!(
            "{label} IP must not be multicast"
        )));
    }
    if is_ipv4_limited_broadcast(addr.ip()) {
        return Err(LocationFetchError::new(format!(
            "{label} IP must not be broadcast"
        )));
    }
    Ok(())
}

fn validate_tunnel_addr(raw: &str) -> Result<SocketAddr, LocationFetchError> {
    let addr = raw
        .parse::<SocketAddr>()
        .map_err(|_| LocationFetchError::new("invalid tunnel_addr socket address"))?;
    validate_concrete_socket_addr(addr, "tunnel_addr")?;
    Ok(addr)
}

fn parse_location_entry(job_id: JobId, body: &[u8]) -> Result<LocationEntry, LocationFetchError> {
    let value = json::parse_bytes(body)?;
    let obj = value
        .as_object()
        .ok_or_else(|| LocationFetchError::new("location response must be a JSON object"))?;

    let worker_id = required_u64(obj, "worker_id")?;
    let tunnel_addr_str = required_str(obj, "tunnel_addr")?;
    let worker_addr = validate_tunnel_addr(tunnel_addr_str)?;

    let region_id_u64 = required_u64(obj, "region_id")?;
    let region_id = u16::try_from(region_id_u64)
        .map_err(|_| LocationFetchError::new("region_id exceeds u16"))?;

    let epoch = PlacementEpoch(required_u64(obj, "epoch")?);
    let tenant_id = required_u64(obj, "tenant_id")?;

    let env_id_u64 = required_u64(obj, "environment_id")?;
    let environment_id = u32::try_from(env_id_u64)
        .map_err(|_| LocationFetchError::new("environment_id exceeds u32"))?;

    let network_id = required_u64(obj, "network_id")?;
    if (network_id & MESH_ID_BIT) != 0 {
        return Err(LocationFetchError::new(
            "network_id must not have MESH_ID_BIT set",
        ));
    }

    let raw_mesh_ids = obj
        .get("mesh_ids")
        .and_then(json::JsonValue::as_array)
        .ok_or_else(|| LocationFetchError::new("missing array field `mesh_ids`"))?;
    let mut mesh_vec = Vec::with_capacity(raw_mesh_ids.len());
    for item in raw_mesh_ids {
        let id = item.as_u64().ok_or_else(|| {
            LocationFetchError::new("mesh_ids elements must be unsigned integers")
        })?;
        mesh_vec.push(id);
    }
    let mesh_ids = MeshSet::new(&mesh_vec)
        .map_err(|e| LocationFetchError::new(format!("invalid mesh_ids: {e}")))?;

    Ok(LocationEntry {
        job_id,
        worker_id,
        worker_addr,
        region_id,
        epoch,
        tenant_id,
        environment_id,
        network_id,
        mesh_ids,
    })
}

fn required_str<'a>(
    obj: &'a BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<&'a str, LocationFetchError> {
    obj.get(key)
        .and_then(json::JsonValue::as_str)
        .ok_or_else(|| LocationFetchError::new(format!("missing string field `{key}`")))
}

fn required_u64(
    obj: &BTreeMap<String, json::JsonValue>,
    key: &str,
) -> Result<u64, LocationFetchError> {
    obj.get(key)
        .and_then(json::JsonValue::as_u64)
        .ok_or_else(|| LocationFetchError::new(format!("missing u64 field `{key}`")))
}

// ===========================================================================
// Strict Pure-Std RFC 8259 JSON Parser
// ===========================================================================

mod json {
    use std::collections::BTreeMap;

    use super::{LocationFetchError, MAX_JSON_DEPTH};

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum JsonNumber {
        Uint(u64),
        Other,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum JsonValue {
        Null,
        Bool(bool),
        Number(JsonNumber),
        String(String),
        Array(Vec<JsonValue>),
        Object(BTreeMap<String, JsonValue>),
    }

    impl JsonValue {
        pub(super) fn as_u64(&self) -> Option<u64> {
            match self {
                Self::Number(JsonNumber::Uint(v)) => Some(*v),
                _ => None,
            }
        }

        pub(super) fn as_str(&self) -> Option<&str> {
            match self {
                Self::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub(super) fn as_array(&self) -> Option<&[JsonValue]> {
            match self {
                Self::Array(arr) => Some(arr.as_slice()),
                _ => None,
            }
        }

        pub(super) fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
            match self {
                Self::Object(obj) => Some(obj),
                _ => None,
            }
        }
    }

    pub(super) fn parse_bytes(bytes: &[u8]) -> Result<JsonValue, LocationFetchError> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| LocationFetchError::new("JSON payload is not valid UTF-8"))?;
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let val = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(parser.err("trailing bytes after JSON value"));
        }
        Ok(val)
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl Parser<'_> {
        fn err(&self, msg: &str) -> LocationFetchError {
            LocationFetchError::new(format!("JSON error at byte {}: {msg}", self.pos))
        }

        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn skip_ws(&mut self) {
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }

        fn parse_value(&mut self, depth: usize) -> Result<JsonValue, LocationFetchError> {
            if depth > MAX_JSON_DEPTH {
                return Err(self.err("JSON nesting depth exceeded"));
            }
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Err(self.err("unexpected end of JSON input"));
            };
            match b {
                b'n' => {
                    self.expect_bytes(b"null")?;
                    Ok(JsonValue::Null)
                }
                b't' => {
                    self.expect_bytes(b"true")?;
                    Ok(JsonValue::Bool(true))
                }
                b'f' => {
                    self.expect_bytes(b"false")?;
                    Ok(JsonValue::Bool(false))
                }
                b'"' => self.parse_string().map(JsonValue::String),
                b'[' => self.parse_array(depth + 1),
                b'{' => self.parse_object(depth + 1),
                b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
                _ => Err(self.err("unexpected byte in JSON value")),
            }
        }

        fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), LocationFetchError> {
            if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
                self.pos += expected.len();
                Ok(())
            } else {
                Err(self.err("unexpected literal token"))
            }
        }

        fn parse_array(&mut self, depth: usize) -> Result<JsonValue, LocationFetchError> {
            self.pos += 1; // '['
            self.skip_ws();
            let mut items = Vec::new();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(JsonValue::Array(items));
            }
            loop {
                items.push(self.parse_value(depth)?);
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(JsonValue::Array(items));
                    }
                    _ => return Err(self.err("expected `,` or `]` in array")),
                }
            }
        }

        fn parse_object(&mut self, depth: usize) -> Result<JsonValue, LocationFetchError> {
            self.pos += 1; // '{'
            self.skip_ws();
            let mut map = BTreeMap::new();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(JsonValue::Object(map));
            }
            loop {
                self.skip_ws();
                if self.peek() != Some(b'"') {
                    return Err(self.err("expected string key in object"));
                }
                let key = self.parse_string()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(self.err("expected `:` after object key"));
                }
                self.pos += 1;
                let value = self.parse_value(depth)?;
                if map.insert(key, value).is_some() {
                    return Err(self.err("duplicate key in JSON object"));
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(JsonValue::Object(map));
                    }
                    _ => return Err(self.err("expected `,` or `}` in object")),
                }
            }
        }

        fn parse_string(&mut self) -> Result<String, LocationFetchError> {
            self.pos += 1; // opening '"'
            let mut out = String::new();
            while let Some(b) = self.peek() {
                match b {
                    b'"' => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let Some(esc) = self.peek() else {
                            return Err(self.err("unterminated string escape"));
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
                                let code_unit = self.parse_hex4()?;
                                if (0xD800..=0xDBFF).contains(&code_unit) {
                                    self.expect_bytes(b"\\u")?;
                                    let low = self.parse_hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return Err(self.err("invalid UTF-16 low surrogate"));
                                    }
                                    let scalar = 0x10000
                                        + ((u32::from(code_unit - 0xD800)) << 10)
                                        + u32::from(low - 0xDC00);
                                    let ch = char::from_u32(scalar)
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                    return Err(self.err("unpaired UTF-16 low surrogate"));
                                } else {
                                    let ch = char::from_u32(u32::from(code_unit))
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                }
                            }
                            _ => return Err(self.err("invalid escape sequence in JSON string")),
                        }
                    }
                    0x00..=0x1F => {
                        return Err(self.err("unescaped control character in JSON string"));
                    }
                    _ => {
                        let start = self.pos;
                        while let Some(c) = self.peek() {
                            if c == b'"' || c == b'\\' || c < 0x20 {
                                break;
                            }
                            self.pos += 1;
                        }
                        let s = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| self.err("invalid UTF-8 in JSON string"))?;
                        out.push_str(s);
                    }
                }
            }
            Err(self.err("unterminated JSON string"))
        }

        fn parse_hex4(&mut self) -> Result<u16, LocationFetchError> {
            let slice = self
                .bytes
                .get(self.pos..self.pos + 4)
                .ok_or_else(|| self.err("truncated \\uXXXX escape"))?;
            if !slice.iter().all(u8::is_ascii_hexdigit) {
                return Err(self.err("invalid hex in \\uXXXX escape"));
            }
            let hex =
                std::str::from_utf8(slice).map_err(|_| self.err("non-ASCII \\uXXXX escape"))?;
            let v = u16::from_str_radix(hex, 16)
                .map_err(|_| self.err("invalid hex in \\uXXXX escape"))?;
            self.pos += 4;
            Ok(v)
        }

        fn parse_number(&mut self) -> Result<JsonNumber, LocationFetchError> {
            let start = self.pos;
            let negative = if self.peek() == Some(b'-') {
                self.pos += 1;
                true
            } else {
                false
            };

            match self.peek() {
                Some(b'0') => {
                    self.pos += 1;
                    if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        return Err(self.err("leading zeros not allowed in JSON numbers"));
                    }
                }
                Some(b'1'..=b'9') => {
                    self.pos += 1;
                    while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        self.pos += 1;
                    }
                }
                _ => return Err(self.err("invalid JSON number")),
            }

            let mut is_float = false;
            if self.peek() == Some(b'.') {
                is_float = true;
                self.pos += 1;
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing fractional digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                is_float = true;
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing exponent digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }

            let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| self.err("invalid UTF-8 in JSON number"))?;

            if negative || is_float {
                Ok(JsonNumber::Other)
            } else if let Ok(v) = slice.parse::<u64>() {
                Ok(JsonNumber::Uint(v))
            } else {
                Ok(JsonNumber::Other)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_json_body() -> String {
        let m1 = MESH_ID_BIT | 11;
        let m2 = MESH_ID_BIT | 22;
        format!(
            r#"{{"job_id":"1-5","worker_id":42,"tunnel_addr":"127.0.0.1:9001","region_id":7,"epoch":9,"tenant_id":100,"environment_id":200,"network_id":300,"mesh_ids":[{m1},{m2}]}}"#
        )
    }

    #[test]
    fn config_validation_and_debug_redaction() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let secret = "super-secret-token-xyz-987654";
        let cfg = ApiLocationClientConfig::new(loopback).with_bearer_token(secret);
        assert!(cfg.validate().is_ok());

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "bearer token leaked in Debug: {dbg}");
        assert!(
            dbg.contains("<redacted>"),
            "expected redaction marker: {dbg}"
        );

        let client = ApiLocationFetch::new(cfg.clone()).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(
            !client_dbg.contains(secret),
            "bearer token leaked in client Debug: {client_dbg}"
        );

        // IPv6 loopback is allowed.
        let v6_loopback: SocketAddr = "[::1]:8080".parse().unwrap();
        assert!(ApiLocationClientConfig::new(v6_loopback).validate().is_ok());

        // Zero timeouts and max_response_bytes rejected.
        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.connect_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.io_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.max_response_bytes = 0;
        assert!(bad.validate().is_err());

        // Invalid base_addr rejected.
        for addr_str in [
            "127.0.0.1:0",
            "0.0.0.0:8080",
            "[::]:8080",
            "[::ffff:0.0.0.0]:8080",
            "224.0.0.1:8080",
            "[ff02::1]:8080",
            "[::ffff:224.0.0.1]:8080",
            "255.255.255.255:8080",
            "[::ffff:255.255.255.255]:8080",
        ] {
            let addr: SocketAddr = addr_str.parse().unwrap();
            assert!(
                ApiLocationClientConfig::new(addr).validate().is_err(),
                "expected invalid base_addr: {addr_str}"
            );
        }

        // Empty and ASCII control-character bearer tokens rejected without leaking the token.
        for bad_tok in [
            "",
            "tok\r\nX-Inject: 1",
            "tok\nline",
            "tok\0nul",
            "tok\r",
            "tok\ttab",
            "tok\x7fdel",
        ] {
            let err = ApiLocationClientConfig::new(loopback)
                .with_bearer_token(bad_tok)
                .validate()
                .unwrap_err();
            if !bad_tok.is_empty() {
                assert!(
                    !err.message().contains(bad_tok),
                    "error leaked token: {}",
                    err.message()
                );
            }
        }
    }

    #[test]
    fn parse_valid_location_ipv4_ipv6_and_extra_fields() {
        let job_id = JobId::new(1, 5);
        let entry = parse_location_entry(job_id, valid_json_body().as_bytes()).unwrap();
        assert_eq!(entry.job_id, job_id);
        assert_eq!(entry.worker_id, 42);
        assert_eq!(entry.worker_addr, "127.0.0.1:9001".parse().unwrap());
        assert_eq!(entry.region_id, 7);
        assert_eq!(entry.epoch, PlacementEpoch(9));
        assert_eq!(entry.tenant_id, 100);
        assert_eq!(entry.environment_id, 200);
        assert_eq!(entry.network_id, 300);
        assert_eq!(
            entry.mesh_ids,
            MeshSet::new(&[MESH_ID_BIT | 11, MESH_ID_BIT | 22]).unwrap()
        );

        // IPv6 tunnel_addr, empty mesh_ids, and extra unknown fields including nested/floats/negatives.
        let body = r#"{
            "job_id": "ignored-mismatched-id",
            "worker_id": 1,
            "tunnel_addr": "[2001:db8::1]:4500",
            "region_id": 65535,
            "epoch": 0,
            "tenant_id": 18446744073709551615,
            "environment_id": 4294967295,
            "network_id": 0,
            "mesh_ids": [],
            "extra_nested": {"a": [1, -2, 3.14, 1e-5, true, false, null, "hi\n\u0041\uD83D\uDE00"]}
        }"#;
        let entry = parse_location_entry(job_id, body.as_bytes()).unwrap();
        assert_eq!(entry.job_id, job_id);
        assert_eq!(entry.worker_addr, "[2001:db8::1]:4500".parse().unwrap());
        assert_eq!(entry.region_id, u16::MAX);
        assert_eq!(entry.tenant_id, u64::MAX);
        assert_eq!(entry.environment_id, u32::MAX);
        assert_eq!(entry.mesh_ids, MeshSet::EMPTY);
    }

    #[test]
    fn parse_rejects_malformed_and_invalid_fields() {
        let job_id = JobId::new(2, 9);

        // Non-object top-level and trailing garbage.
        for bad in [
            "[]",
            "null",
            "42",
            r#""str""#,
            &format!("{} trailing", valid_json_body()),
        ] {
            assert!(
                parse_location_entry(job_id, bad.as_bytes()).is_err(),
                "expected error for: {bad}"
            );
        }

        // Duplicate key on an otherwise complete, valid location object.
        let dup_body = format!(
            "{},\"worker_id\":99}}",
            valid_json_body().trim_end_matches('}')
        );
        let dup_err = parse_location_entry(job_id, dup_body.as_bytes()).unwrap_err();
        assert!(
            dup_err.message().contains("duplicate key"),
            "expected duplicate key error, got: {}",
            dup_err.message()
        );

        // Unescaped control character in an otherwise complete, valid location object.
        let ctrl_body = format!(
            "{},\"extra\":\"line1\nline2\"}}",
            valid_json_body().trim_end_matches('}')
        );
        let ctrl_err = parse_location_entry(job_id, ctrl_body.as_bytes()).unwrap_err();
        assert!(
            ctrl_err.message().contains("control character"),
            "expected control character error, got: {}",
            ctrl_err.message()
        );

        // Deeply nested JSON rejected cleanly without stack overflow.
        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_JSON_DEPTH + 10),
            "]".repeat(MAX_JSON_DEPTH + 10)
        );
        assert!(parse_location_entry(job_id, deep.as_bytes()).is_err());

        // Tunnel address validation.
        for bad_addr in [
            "",
            "not-a-socket-addr",
            "127.0.0.1:0",
            "0.0.0.0:9000",
            "[::]:9000",
            "[::ffff:0.0.0.0]:9000",
            "224.0.0.1:9000",
            "[ff02::1]:9000",
            "[::ffff:224.0.0.1]:9000",
            "255.255.255.255:9000",
            "[::ffff:255.255.255.255]:9000",
        ] {
            let body = format!(
                r#"{{"worker_id":1,"tunnel_addr":"{bad_addr}","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}}"#
            );
            assert!(
                parse_location_entry(job_id, body.as_bytes()).is_err(),
                "expected invalid tunnel_addr: {bad_addr}"
            );
        }

        // Overflow, negative, float, string, MESH_ID_BIT in network_id, invalid mesh_ids.
        let m1 = MESH_ID_BIT | 1;
        let m2 = MESH_ID_BIT | 2;
        let m3 = MESH_ID_BIT | 3;
        let m4 = MESH_ID_BIT | 4;
        let m5 = MESH_ID_BIT | 5;
        for bad in [
            // region_id > u16::MAX
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":65536,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // environment_id > u32::MAX
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":4294967296,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // float for integer
            r#"{"worker_id":1.0,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // negative for integer
            r#"{"worker_id":-1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // string for integer
            r#"{"worker_id":"1","tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // network_id with MESH_ID_BIT set
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":{m1},"mesh_ids":[]}}"#),
            // mesh_ids missing MESH_ID_BIT
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[42]}"#.to_owned(),
            // mesh_ids duplicate
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m1}]}}"#),
            // mesh_ids > 4
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m2},{m3},{m4},{m5}]}}"#),
        ] {
            assert!(
                parse_location_entry(job_id, bad.as_bytes()).is_err(),
                "expected error for: {bad}"
            );
        }
    }

    #[test]
    fn parse_http_status_line_validation() {
        assert_eq!(parse_http_status_line("HTTP/1.1 200 OK").unwrap(), 200);
        assert_eq!(
            parse_http_status_line("HTTP/1.0 404 Not Found").unwrap(),
            404
        );
        assert_eq!(parse_http_status_line("HTTP/1.1 503").unwrap(), 503);

        for bad in [
            "",
            "HTTP/2 200 OK",
            "HTTP/1.9 200 OK",
            "HTTP/1.1 99 Low",
            "HTTP/1.1 600 High",
            "HTTP/1.1 20 OK",
            "HTTP/1.1 +200 OK",
            "HTTP/1.1 abc OK",
            " HTTP/1.1 200 OK",
        ] {
            assert!(
                parse_http_status_line(bad).is_err(),
                "expected invalid status line: {bad:?}"
            );
        }
    }
}
