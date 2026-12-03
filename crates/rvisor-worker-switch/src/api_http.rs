//! Shared pure-std HTTP/1.1 client transport, active-stream cancellation,
//! concrete `SocketAddr` / bearer-token validation, and strict RFC 8259 JSON
//! parser used by internal `rvisor-infra-api` clients ([`crate::api_location`]
//! and [`crate::api_alias`]).
//!
//! Pure-std, `#![forbid(unsafe_code)]`, zero external crate dependencies.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Maximum JSON nesting depth accepted while parsing an API response.
pub(crate) const MAX_JSON_DEPTH: usize = 64;

/// Decoded HTTP/1.1 response returned by [`ActiveStreams::get`].
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

/// Validate shared HTTP client configuration parameters.
pub(crate) fn validate_http_client_config(
    base_addr: SocketAddr,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    io_timeout: Duration,
    max_response_bytes: usize,
) -> Result<(), String> {
    if connect_timeout.is_zero() {
        return Err("connect_timeout must be greater than zero".into());
    }
    if io_timeout.is_zero() {
        return Err("io_timeout must be greater than zero".into());
    }
    if max_response_bytes == 0 {
        return Err("max_response_bytes must be greater than zero".into());
    }
    validate_concrete_socket_addr(base_addr, "base_addr")?;
    if let Some(tok) = bearer_token {
        validate_bearer_token(tok)?;
    }
    Ok(())
}

/// Validate a bearer token is non-empty and contains no ASCII control characters.
pub(crate) fn validate_bearer_token(tok: &str) -> Result<(), String> {
    if tok.is_empty() {
        return Err("bearer_token must not be empty".into());
    }
    if tok.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("bearer_token must not contain ASCII control characters".into());
    }
    Ok(())
}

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

/// Reject port 0, unspecified, multicast, and broadcast socket addresses
/// (including IPv4-mapped IPv6 forms).
pub(crate) fn validate_concrete_socket_addr(addr: SocketAddr, label: &str) -> Result<(), String> {
    if addr.port() == 0 {
        return Err(format!("{label} port must not be 0"));
    }
    if is_unspecified_addr(addr.ip()) {
        return Err(format!("{label} IP must not be unspecified"));
    }
    if is_multicast_addr(addr.ip()) {
        return Err(format!("{label} IP must not be multicast"));
    }
    if is_ipv4_limited_broadcast(addr.ip()) {
        return Err(format!("{label} IP must not be broadcast"));
    }
    Ok(())
}

#[derive(Default)]
struct ClientState {
    cancelled: bool,
    next_stream_id: u64,
    active_streams: HashMap<u64, TcpStream>,
}

/// Tracks in-flight TCP streams for an HTTP client so [`Self::cancel`] can shut them down
/// promptly and prevent new requests from opening sockets.
pub(crate) struct ActiveStreams {
    label: &'static str,
    state: Mutex<ClientState>,
}

impl ActiveStreams {
    pub(crate) fn new(label: &'static str) -> Self {
        Self {
            label,
            state: Mutex::new(ClientState::default()),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    pub(crate) fn cancel(&self) {
        let streams: Vec<TcpStream> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled = true;
            st.active_streams.drain().map(|(_, s)| s).collect()
        };
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn register_stream(&self, stream: &TcpStream) -> Result<ActiveStreamGuard<'_>, String> {
        let cloned = stream
            .try_clone()
            .map_err(|e| format!("clone {} socket: {e}", self.label))?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            drop(st);
            let _ = stream.shutdown(Shutdown::Both);
            return Err(format!("{} client cancelled", self.label));
        }
        let id = st.next_stream_id;
        st.next_stream_id = st.next_stream_id.wrapping_add(1);
        st.active_streams.insert(id, cloned);
        Ok(ActiveStreamGuard {
            state: &self.state,
            id,
        })
    }

    /// Perform a single HTTP/1.1 `GET <request_target>` request against `base_addr`,
    /// enforcing `connect_timeout`, total `io_timeout`, `max_response_bytes`, and
    /// prompt cancellation via [`Self::cancel`].
    pub(crate) fn get(
        &self,
        base_addr: SocketAddr,
        bearer_token: Option<&str>,
        connect_timeout: Duration,
        io_timeout: Duration,
        max_response_bytes: usize,
        request_target: &str,
    ) -> Result<HttpResponse, String> {
        if self.is_cancelled() {
            return Err(format!("{} client cancelled", self.label));
        }

        let mut stream = TcpStream::connect_timeout(&base_addr, connect_timeout).map_err(|e| {
            if self.is_cancelled() {
                format!("{} client cancelled", self.label)
            } else {
                format!("connect {base_addr}: {e}")
            }
        })?;

        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(io_timeout))
            .map_err(|e| format!("set_read_timeout: {e}"))?;
        stream
            .set_write_timeout(Some(io_timeout))
            .map_err(|e| format!("set_write_timeout: {e}"))?;

        // Register before any I/O while checking `cancelled` under the same lock so `cancel()`
        // cannot race past registration.
        let _guard = self.register_stream(&stream)?;

        let deadline = Instant::now() + io_timeout;
        let req = build_get_request(base_addr, bearer_token, request_target);

        write_all_with_deadline(&mut stream, req.as_bytes(), deadline, self.label, || {
            self.is_cancelled()
        })?;

        read_http_response(
            &mut stream,
            max_response_bytes,
            deadline,
            self.label,
            || self.is_cancelled(),
        )
    }
}

impl Drop for ActiveStreams {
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

fn build_get_request(
    base_addr: SocketAddr,
    bearer_token: Option<&str>,
    request_target: &str,
) -> String {
    let mut req = String::with_capacity(256);
    let _ = write!(
        req,
        "GET {request_target} HTTP/1.1\r\n\
         Host: {base_addr}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n",
    );
    if let Some(tok) = bearer_token {
        let _ = write!(req, "Authorization: Bearer {tok}\r\n");
    }
    req.push_str("\r\n");
    req
}

// ===========================================================================
// HTTP/1.1 Transport & Framing
// ===========================================================================

fn remaining_before(
    deadline: Instant,
    label: &str,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Duration, String> {
    if is_cancelled() {
        return Err(format!("{label} client cancelled"));
    }
    match deadline.checked_duration_since(Instant::now()) {
        Some(rem) if !rem.is_zero() => Ok(rem),
        _ => Err(format!("{label} fetch timed out")),
    }
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Instant,
    label: &str,
    is_cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    while !buf.is_empty() {
        let rem = remaining_before(deadline, label, &is_cancelled)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| format!("set_write_timeout: {e}"))?;
        match stream.write(buf) {
            Ok(0) => {
                return Err(if is_cancelled() {
                    format!("{label} client cancelled")
                } else {
                    "unexpected EOF while writing HTTP request".into()
                });
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout_error(&e) => {
                return Err(if is_cancelled() {
                    format!("{label} client cancelled")
                } else {
                    format!("{label} fetch timed out")
                });
            }
            Err(e) => {
                return Err(if is_cancelled() {
                    format!("{label} client cancelled")
                } else {
                    format!("write HTTP request: {e}")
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
    label: &str,
    is_cancelled: &impl Fn() -> bool,
) -> Result<usize, String> {
    loop {
        let rem = remaining_before(deadline, label, is_cancelled)?;
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| format!("set_read_timeout: {e}"))?;
        match stream.read(buf) {
            Ok(n) => {
                if n == 0 && is_cancelled() {
                    return Err(format!("{label} client cancelled"));
                }
                return Ok(n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout_error(&e) => {
                return Err(if is_cancelled() {
                    format!("{label} client cancelled")
                } else {
                    format!("{label} fetch timed out")
                });
            }
            Err(e) => {
                return Err(if is_cancelled() {
                    format!("{label} client cancelled")
                } else {
                    format!("read HTTP response: {e}")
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
    label: &str,
    is_cancelled: impl Fn() -> bool,
) -> Result<HttpResponse, String> {
    let mut raw = Vec::with_capacity(max_response_bytes.min(4096));
    let mut tmp = [0u8; 4096];
    let mut total_wire_bytes: usize = 0;

    // 1. Read until `\r\n\r\n` header terminator, bounded by `max_response_bytes`.
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() >= max_response_bytes {
            return Err("HTTP response headers exceed max_response_bytes".into());
        }
        let max_read = (max_response_bytes - raw.len()).min(tmp.len());
        let n =
            read_once_with_deadline(stream, &mut tmp[..max_read], deadline, label, &is_cancelled)?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP response headers".into());
        }
        raw.extend_from_slice(&tmp[..n]);
        total_wire_bytes += n;
    };

    let header_block_len = header_end + 4;
    if header_block_len > max_response_bytes {
        return Err("HTTP response headers exceed max_response_bytes".into());
    }

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "non-UTF-8 HTTP response headers".to_owned())?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_owned())?;
    let status = parse_http_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        if line.is_empty() {
            return Err("unexpected empty HTTP header line".into());
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("malformed HTTP response header".into());
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err("invalid HTTP response header name".into());
        }
        let value = value.trim_matches(|c| c == ' ' || c == '\t');
        if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid Content-Length header".into());
            }
            let parsed = value
                .parse::<usize>()
                .map_err(|_| "Content-Length overflow".to_owned())?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err("conflicting Content-Length headers".into());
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
                        return Err("duplicate chunked Transfer-Encoding".into());
                    }
                    is_chunked = true;
                } else {
                    return Err("unsupported Transfer-Encoding".into());
                }
            }
            if !saw_any {
                return Err("empty Transfer-Encoding header".into());
            }
        }
    }

    if is_chunked && content_length.is_some() {
        return Err("contradictory Content-Length and Transfer-Encoding headers".into());
    }

    let mut tail = raw[header_block_len..].to_vec();

    let body = if is_chunked {
        decode_chunked_body(
            stream,
            &mut tail,
            max_response_bytes,
            &mut total_wire_bytes,
            deadline,
            label,
            &is_cancelled,
        )?
    } else if let Some(expected) = content_length {
        if expected > max_response_bytes
            || header_block_len.saturating_add(expected) > max_response_bytes
        {
            return Err("HTTP response Content-Length exceeds max_response_bytes".into());
        }
        if tail.len() > expected {
            tail.truncate(expected);
        } else {
            tail.reserve(expected - tail.len());
            while tail.len() < expected {
                let remaining = expected - tail.len();
                let to_read = remaining.min(tmp.len());
                let n = read_once_with_deadline(
                    stream,
                    &mut tmp[..to_read],
                    deadline,
                    label,
                    &is_cancelled,
                )?;
                if n == 0 {
                    return Err(format!(
                        "truncated HTTP response body (got {} of {expected} bytes)",
                        tail.len()
                    ));
                }
                tail.extend_from_slice(&tmp[..n]);
            }
        }
        tail
    } else {
        // EOF-delimited `Connection: close` response.
        loop {
            if tail.len() > max_response_bytes || total_wire_bytes > max_response_bytes {
                return Err("HTTP response body exceeds max_response_bytes".into());
            }
            let n = read_once_with_deadline(stream, &mut tmp, deadline, label, &is_cancelled)?;
            if n == 0 {
                break;
            }
            total_wire_bytes = total_wire_bytes.saturating_add(n);
            if tail.len().saturating_add(n) > max_response_bytes
                || total_wire_bytes > max_response_bytes
            {
                return Err("HTTP response body exceeds max_response_bytes".into());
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

pub(crate) fn parse_http_status_line(line: &str) -> Result<u16, String> {
    let Some((version, rest)) = line.split_once(' ') else {
        return Err("malformed HTTP status line".into());
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err("unsupported HTTP version".into());
    }
    let code_str = rest.split_once(' ').map_or(rest, |(code, _)| code);
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid HTTP status code".into());
    }
    let code = code_str
        .parse::<u16>()
        .map_err(|_| "invalid HTTP status code".to_owned())?;
    if !(100..=599).contains(&code) {
        return Err("HTTP status code out of range".into());
    }
    Ok(code)
}

fn decode_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    max_response_bytes: usize,
    total_wire_bytes: &mut usize,
    deadline: Instant,
    label: &str,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    let mut fill_until = |buf: &mut Vec<u8>,
                          total_wire_bytes: &mut usize,
                          needed_end: usize|
     -> Result<(), String> {
        while buf.len() < needed_end {
            let n = read_once_with_deadline(stream, &mut tmp, deadline, label, is_cancelled)?;
            if n == 0 {
                return Err("unexpected EOF in chunked HTTP response body".into());
            }
            *total_wire_bytes = total_wire_bytes.saturating_add(n);
            if *total_wire_bytes > max_response_bytes {
                return Err("chunked HTTP response exceeds max_response_bytes".into());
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
            .map_err(|_| "non-UTF-8 chunk size line".to_owned())?;
        let hex_part = size_line
            .split(';')
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == ' ' || c == '\t');
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid HTTP chunk size".into());
        }
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| "HTTP chunk size overflow".to_owned())?;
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
            return Err("decoded chunked body exceeds max_response_bytes".into());
        }

        let Some(chunk_end) = cursor.checked_add(chunk_len) else {
            return Err("HTTP chunk length overflow".into());
        };
        let Some(after_crlf) = chunk_end.checked_add(2) else {
            return Err("HTTP chunk length overflow".into());
        };
        fill_until(buf, total_wire_bytes, after_crlf)?;
        if &buf[chunk_end..after_crlf] != b"\r\n" {
            return Err("missing CRLF after HTTP chunk".into());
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
// Strict Pure-Std RFC 8259 JSON Parser
// ===========================================================================

pub(crate) mod json {
    use std::collections::BTreeMap;

    use super::MAX_JSON_DEPTH;

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonNumber {
        Uint(u64),
        Other,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonValue {
        Null,
        Bool(bool),
        Number(JsonNumber),
        String(String),
        Array(Vec<JsonValue>),
        Object(BTreeMap<String, JsonValue>),
    }

    impl JsonValue {
        pub(crate) fn as_u64(&self) -> Option<u64> {
            match self {
                Self::Number(JsonNumber::Uint(v)) => Some(*v),
                _ => None,
            }
        }

        pub(crate) fn as_str(&self) -> Option<&str> {
            match self {
                Self::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub(crate) fn as_array(&self) -> Option<&[JsonValue]> {
            match self {
                Self::Array(arr) => Some(arr.as_slice()),
                _ => None,
            }
        }

        pub(crate) fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
            match self {
                Self::Object(obj) => Some(obj),
                _ => None,
            }
        }
    }

    pub(crate) fn required_str<'a>(
        obj: &'a BTreeMap<String, JsonValue>,
        key: &str,
    ) -> Result<&'a str, String> {
        obj.get(key)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("missing string field `{key}`"))
    }

    pub(crate) fn required_u64(
        obj: &BTreeMap<String, JsonValue>,
        key: &str,
    ) -> Result<u64, String> {
        obj.get(key)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| format!("missing u64 field `{key}`"))
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Result<JsonValue, String> {
        let text =
            std::str::from_utf8(bytes).map_err(|_| "JSON payload is not valid UTF-8".to_owned())?;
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
        fn err(&self, msg: &str) -> String {
            format!("JSON error at byte {}: {msg}", self.pos)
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

        fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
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

        fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), String> {
            if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
                self.pos += expected.len();
                Ok(())
            } else {
                Err(self.err("unexpected literal token"))
            }
        }

        fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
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

        fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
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

        fn parse_string(&mut self) -> Result<String, String> {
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

        fn parse_hex4(&mut self) -> Result<u16, String> {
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

        fn parse_number(&mut self) -> Result<JsonNumber, String> {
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
