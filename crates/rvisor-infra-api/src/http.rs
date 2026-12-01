//! Zero-dependency HTTP/1.1 server, request parser, and response serializer.
//!
//! Supports persistent `Connection: keep-alive` (including pipelined requests),
//! `Connection: close`, `Content-Length` and strict RFC 9112 chunked request
//! bodies, strict header/body size limits (`431` / `413`), per-request read
//! deadlines (`408`) against slowloris stalls, and prompt shutdown without
//! hanging on idle or partially-received sockets.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::console::ConsoleUpgrade;
use crate::json::{JsonObject, JsonValue};

pub(crate) const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
pub(crate) const MAX_HEADER_COUNT: usize = 128;
pub(crate) const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

pub(crate) const DEFAULT_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);

const READ_BUF_CAPACITY: usize = 8 * 1024;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;
const IDLE_READ_POLL: Duration = Duration::from_millis(50);
const IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed HTTP/1.x request.
#[derive(Clone, Debug)]
pub(crate) struct HttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) keep_alive: bool,
}

impl HttpRequest {
    /// Iterate over all header values matching `name` (ASCII case-insensitive).
    pub(crate) fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Look up a query parameter by exact key (returns the last occurrence if repeated).
    pub(crate) fn query_param(&self, key: &str) -> Option<&str> {
        let q = self.query.as_deref()?;
        let mut found = None;
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == key {
                found = Some(v);
            }
        }
        found
    }

    /// Determine whether the caller prefers a JSON response per Issue #4 content negotiation:
    /// any `Content-Type` header contains `application/json`, any `Accept` header contains
    /// `application/json`, OR the trimmed request body starts with `{`.
    pub(crate) fn wants_json(&self) -> bool {
        if self.headers.iter().any(|(k, v)| {
            (k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("accept"))
                && contains_application_json(v)
        }) {
            return true;
        }
        self.body
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|&b| b == b'{')
    }
}

fn contains_application_json(header_val: &str) -> bool {
    header_val.to_ascii_lowercase().contains("application/json")
}

/// Outbound HTTP/1.1 response.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) extra_headers: Vec<(&'static str, Cow<'static, str>)>,
    pub(crate) body: Vec<u8>,
    /// Set on a `101`: after the head the connection leaves HTTP and is handed back to
    /// the caller of [`serve_connection`] with this.
    pub(crate) upgrade: Option<Box<ConsoleUpgrade>>,
}

impl HttpResponse {
    pub(crate) fn json(status: u16, reason: &'static str, value: &JsonValue) -> Self {
        let mut s = value.to_json_string();
        s.push('\n');
        Self {
            status,
            reason,
            content_type: "application/json",
            extra_headers: Vec::new(),
            body: s.into_bytes(),
            upgrade: None,
        }
    }

    pub(crate) fn text(status: u16, reason: &'static str, body: String) -> Self {
        Self::bytes(
            status,
            reason,
            "text/plain; charset=utf-8",
            body.into_bytes(),
        )
    }

    pub(crate) fn bytes(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            extra_headers: Vec::new(),
            body,
            upgrade: None,
        }
    }

    pub(crate) fn no_content() -> Self {
        Self::bytes(204, "No Content", "", Vec::new())
    }

    pub(crate) fn switching_protocols(protocol: &'static str, upgrade: ConsoleUpgrade) -> Self {
        Self {
            upgrade: Some(Box::new(upgrade)),
            ..Self::bytes(101, "Switching Protocols", "", Vec::new())
        }
        .with_header("Connection", "Upgrade")
        .with_header("Upgrade", protocol)
    }

    pub(crate) fn with_header(
        mut self,
        name: &'static str,
        value: impl Into<Cow<'static, str>>,
    ) -> Self {
        self.extra_headers.push((name, value.into()));
        self
    }

    pub(crate) fn error(
        wants_json: bool,
        status: u16,
        reason: &'static str,
        code: &str,
        message: &str,
    ) -> Self {
        if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from(code));
            obj.insert("message".into(), JsonValue::from(message));
            Self::json(status, reason, &JsonValue::Object(obj))
        } else {
            Self::text(status, reason, format!("error={code}\nmessage={message}\n"))
        }
    }
}

/// Serve a single TCP connection over HTTP/1.1 until `Connection: close`, EOF,
/// parse/timeout error, idle timeout, or `stop` is signaled.
///
/// After a `101` response the connection is returned with its upgrade and the bytes
/// already read past the request head, which belong to the new protocol.
pub(crate) fn serve_connection<F>(
    stream: TcpStream,
    stop: &AtomicBool,
    request_read_timeout: Duration,
    mut handler: F,
) -> Option<(Box<ConsoleUpgrade>, TcpStream, Vec<u8>)>
where
    F: FnMut(&HttpRequest) -> HttpResponse,
{
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(ACTIVE_WRITE_TIMEOUT));
    // Keep socket read timeout permanently at `IDLE_READ_POLL` so both idle
    // keep-alive waits AND active header/body reads wake promptly for shutdown
    // and enforce a strict overall per-request deadline against slowloris stalls.
    if stream.set_read_timeout(Some(IDLE_READ_POLL)).is_err() {
        return None;
    }
    let mut reader = BufReader::with_capacity(READ_BUF_CAPACITY, stream);

    loop {
        match read_next_request(&mut reader, stop, request_read_timeout) {
            ReadOutcome::Request(req) => {
                let is_head = req.method == "HEAD";
                let keep_alive = req.keep_alive && !stop.load(Ordering::Acquire);
                let mut resp = handler(&req);
                if let Some(upgrade) = resp.upgrade.take() {
                    if write_upgrade_head(reader.get_mut(), &resp).is_err() {
                        // The relay owns kill_on_close and the slot even if the client
                        // disconnected while we were preparing the 101 response.
                        let _ = reader.get_mut().shutdown(std::net::Shutdown::Both);
                    }
                    let buffered = reader.buffer().to_vec();
                    return Some((upgrade, reader.into_inner(), buffered));
                }
                if write_response(reader.get_mut(), &resp, keep_alive, is_head).is_err() {
                    return None;
                }
                if !keep_alive {
                    return None;
                }
            }
            ReadOutcome::Reject(r) => {
                let resp =
                    HttpResponse::error(r.wants_json, r.status, r.reason, r.code, &r.message);
                let _ = write_response(reader.get_mut(), &resp, false, false);
                return None;
            }
            ReadOutcome::Eof | ReadOutcome::Shutdown | ReadOutcome::Io => return None,
        }
    }
}

fn write_upgrade_head<W: Write>(writer: &mut W, resp: &HttpResponse) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
    let mut has_binary_version = false;
    for (name, value) in &resp.extra_headers {
        if name.eq_ignore_ascii_case("x-rvisor-binary-version") {
            has_binary_version = true;
        }
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !has_binary_version {
        let _ = write!(
            head,
            "X-Rvisor-Binary-Version: {}\r\n",
            rvisor_protocol::BINARY_VERSION_TAG
        );
    }
    head.push_str("\r\n");
    write_all_retry(writer, head.as_bytes())?;
    writer.flush()
}

struct RejectInfo {
    status: u16,
    reason: &'static str,
    code: &'static str,
    message: String,
    wants_json: bool,
}

impl RejectInfo {
    fn new(
        status: u16,
        reason: &'static str,
        code: &'static str,
        message: impl Into<String>,
        wants_json: bool,
    ) -> Self {
        Self {
            status,
            reason,
            code,
            message: message.into(),
            wants_json,
        }
    }
}

enum ReadOutcome {
    Request(HttpRequest),
    Reject(RejectInfo),
    Eof,
    Shutdown,
    Io,
}

enum LineReadError {
    TooLong,
    UnexpectedEof,
    TimedOut,
    Shutdown,
    Io,
}

fn read_next_request(
    reader: &mut BufReader<TcpStream>,
    stop: &AtomicBool,
    request_read_timeout: Duration,
) -> ReadOutcome {
    // Wait for the first byte of the next request with `IDLE_READ_POLL` so
    // idle keep-alive connections exit promptly when shutdown is requested.
    // Note: if a pipelined request is already buffered inside `BufReader`,
    // `fill_buf()` returns those bytes immediately without issuing a syscall.
    let idle_start = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return ReadOutcome::Shutdown;
        }
        match reader.fill_buf() {
            Ok(buf) if !buf.is_empty() => break,
            Ok(_) => return ReadOutcome::Eof,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) || idle_start.elapsed() >= IDLE_KEEPALIVE_TIMEOUT {
                    return ReadOutcome::Shutdown;
                }
                continue;
            }
            Err(_) => return ReadOutcome::Io,
        }
    }

    // Overall deadline covering the entire request (request line + headers + body).
    let deadline = Instant::now() + request_read_timeout;

    let mut line = Vec::with_capacity(128);
    let first_len =
        match read_line_limited(reader, &mut line, MAX_REQUEST_LINE_BYTES, stop, deadline) {
            Ok(0) => return ReadOutcome::Eof,
            Ok(n) => n,
            Err(LineReadError::TooLong) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    431,
                    "Request Header Fields Too Large",
                    "headers_too_large",
                    format!("request line exceeded {MAX_REQUEST_LINE_BYTES} bytes"),
                    true,
                ));
            }
            Err(LineReadError::UnexpectedEof) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "unexpected EOF while reading HTTP request line",
                    false,
                ));
            }
            Err(LineReadError::TimedOut) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    408,
                    "Request Timeout",
                    "request_timeout",
                    "timed out waiting for HTTP request line",
                    false,
                ));
            }
            Err(LineReadError::Shutdown) => return ReadOutcome::Shutdown,
            Err(LineReadError::Io) => return ReadOutcome::Io,
        };

    let req_line = match strip_line_ending(&line) {
        Some(l) => l,
        None => {
            return ReadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "malformed HTTP request line ending",
                false,
            ));
        }
    };

    let (method, path, query, http_minor) = match parse_request_line(req_line) {
        Ok(parsed) => parsed,
        Err(reject) => return ReadOutcome::Reject(reject),
    };

    let mut headers = Vec::new();
    let mut total_header_bytes = first_len;
    loop {
        line.clear();
        let n = match read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline) {
            Ok(0) | Err(LineReadError::UnexpectedEof) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "unexpected EOF while reading HTTP headers",
                    false,
                ));
            }
            Ok(n) => n,
            Err(LineReadError::TooLong) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    431,
                    "Request Header Fields Too Large",
                    "headers_too_large",
                    format!("header line exceeded {MAX_HEADER_LINE_BYTES} bytes"),
                    true,
                ));
            }
            Err(LineReadError::TimedOut) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    408,
                    "Request Timeout",
                    "request_timeout",
                    "timed out waiting for HTTP headers",
                    false,
                ));
            }
            Err(LineReadError::Shutdown) => return ReadOutcome::Shutdown,
            Err(LineReadError::Io) => return ReadOutcome::Io,
        };
        total_header_bytes = total_header_bytes.saturating_add(n);
        if total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return ReadOutcome::Reject(RejectInfo::new(
                431,
                "Request Header Fields Too Large",
                "headers_too_large",
                format!("total headers exceeded {MAX_TOTAL_HEADER_BYTES} bytes"),
                true,
            ));
        }
        let Some(trimmed) = strip_line_ending(&line) else {
            return ReadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "malformed HTTP header line ending",
                false,
            ));
        };
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return ReadOutcome::Reject(RejectInfo::new(
                431,
                "Request Header Fields Too Large",
                "headers_too_large",
                format!("header count exceeded maximum of {MAX_HEADER_COUNT}"),
                true,
            ));
        }
        match parse_header_line(trimmed) {
            Ok((k, v)) => headers.push((k, v)),
            Err(msg) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    msg,
                    false,
                ));
            }
        }
    }

    let wants_json_from_hdrs = headers.iter().any(|(k, v)| {
        (k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("accept"))
            && contains_application_json(v)
    });

    let mut host_count = 0usize;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("host") {
            host_count += 1;
            if value.bytes().any(|b| b <= 0x20 || b == 0x7F) {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("invalid Host header `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            // `parse_header_line` already stripped ASCII OWS (SP/HTAB); do NOT call Unicode `.trim()`.
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("invalid Content-Length `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
            let Ok(parsed) = value.parse::<usize>() else {
                return ReadOutcome::Reject(RejectInfo::new(
                    413,
                    "Payload Too Large",
                    "payload_too_large",
                    "Content-Length overflows platform limit",
                    wants_json_from_hdrs,
                ));
            };
            if let Some(prev) = content_length
                && prev != parsed
            {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("conflicting Content-Length headers ({prev} vs {parsed})"),
                    wants_json_from_hdrs,
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if http_minor == 0 {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "Transfer-Encoding is not permitted in HTTP/1.0 requests",
                    wants_json_from_hdrs,
                ));
            }
            if has_transfer_encoding {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    "duplicate Transfer-Encoding headers are not permitted",
                    wants_json_from_hdrs,
                ));
            }
            has_transfer_encoding = true;
            let raw_parts: Vec<&str> = value.split(',').map(trim_ascii_ows).collect();
            if raw_parts.is_empty() || raw_parts.iter().any(|p| p.is_empty()) {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("malformed Transfer-Encoding header `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
            if raw_parts.len() == 1 && raw_parts[0].eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return ReadOutcome::Reject(RejectInfo::new(
                    501,
                    "Not Implemented",
                    "unsupported_transfer_encoding",
                    format!("unsupported Transfer-Encoding `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
        } else if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',').map(trim_ascii_ows) {
                if token.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("expect")
            && http_minor >= 1
            && value.eq_ignore_ascii_case("100-continue")
        {
            expect_continue = true;
        }
    }

    if http_minor >= 1 {
        if host_count == 0 {
            return ReadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "missing required Host header in HTTP/1.1 request",
                wants_json_from_hdrs,
            ));
        }
        if host_count > 1 {
            return ReadOutcome::Reject(RejectInfo::new(
                400,
                "Bad Request",
                "bad_request",
                "duplicate Host headers are not permitted",
                wants_json_from_hdrs,
            ));
        }
    }

    if has_transfer_encoding && content_length.is_some() {
        return ReadOutcome::Reject(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            "request must not contain both Transfer-Encoding and Content-Length",
            wants_json_from_hdrs,
        ));
    }

    if let Some(len) = content_length
        && len > MAX_REQUEST_BODY_BYTES
    {
        return ReadOutcome::Reject(RejectInfo::new(
            413,
            "Payload Too Large",
            "payload_too_large",
            format!("request body {len} exceeds maximum {MAX_REQUEST_BODY_BYTES} bytes"),
            wants_json_from_hdrs,
        ));
    }

    if expect_continue
        && write_all_retry(reader.get_mut(), b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
    {
        return ReadOutcome::Io;
    }

    let body = if is_chunked {
        match read_chunked_body(reader, MAX_REQUEST_BODY_BYTES, stop, deadline) {
            Ok(b) => b,
            Err(err) => return map_body_read_error(err, wants_json_from_hdrs),
        }
    } else if let Some(len) = content_length {
        let mut buf = Vec::new();
        if let Err(err) = read_exact_incremental(reader, &mut buf, len, stop, deadline) {
            return map_body_read_error(err, wants_json_from_hdrs);
        }
        buf
    } else {
        Vec::new()
    };

    let keep_alive = if http_minor >= 1 {
        !conn_close
    } else {
        conn_keep_alive && !conn_close
    };

    ReadOutcome::Request(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        keep_alive,
    })
}

fn map_body_read_error(err: BodyReadError, wants_json: bool) -> ReadOutcome {
    match err {
        BodyReadError::TooLarge(msg) => ReadOutcome::Reject(RejectInfo::new(
            413,
            "Payload Too Large",
            "payload_too_large",
            msg,
            wants_json,
        )),
        BodyReadError::HeadersTooLarge(msg) => ReadOutcome::Reject(RejectInfo::new(
            431,
            "Request Header Fields Too Large",
            "headers_too_large",
            msg,
            wants_json,
        )),
        BodyReadError::BadRequest(msg) => ReadOutcome::Reject(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            msg,
            wants_json,
        )),
        BodyReadError::TimedOut => ReadOutcome::Reject(RejectInfo::new(
            408,
            "Request Timeout",
            "request_timeout",
            "timed out reading HTTP request body",
            wants_json,
        )),
        BodyReadError::Shutdown => ReadOutcome::Shutdown,
        BodyReadError::Io => ReadOutcome::Io,
    }
}

fn parse_request_line(line: &[u8]) -> Result<(String, String, Option<String>, u8), RejectInfo> {
    let Ok(s) = std::str::from_utf8(line) else {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            "non-UTF-8 HTTP request line",
            false,
        ));
    };

    let mut parts = s.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("malformed HTTP request line `{s}`"),
            false,
        ));
    };

    if method.is_empty() || !method.bytes().all(is_tchar) {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("invalid HTTP method `{method}`"),
            false,
        ));
    }

    if !target.starts_with('/') || target.bytes().any(|b| b < 0x21 || b == 0x7F) {
        return Err(RejectInfo::new(
            400,
            "Bad Request",
            "bad_request",
            format!("invalid request target `{target}`"),
            false,
        ));
    }

    let minor = match version {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        other => {
            return Err(RejectInfo::new(
                505,
                "HTTP Version Not Supported",
                "http_version_not_supported",
                format!("unsupported HTTP version `{other}`"),
                false,
            ));
        }
    };

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    Ok((method.to_owned(), path, query, minor))
}

fn parse_header_line(line: &[u8]) -> Result<(String, String), String> {
    let s = std::str::from_utf8(line).map_err(|_| "non-UTF-8 HTTP header line".to_owned())?;
    let (name, value) = s
        .split_once(':')
        .ok_or_else(|| format!("malformed HTTP header line `{s}`"))?;
    if name.is_empty() || !name.bytes().all(is_tchar) {
        return Err(format!("invalid HTTP header name `{name}`"));
    }
    let val = trim_ascii_ows(value);
    if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7F) {
        return Err(format!("invalid control character in header `{name}`"));
    }
    Ok((name.to_owned(), val.to_owned()))
}

pub(crate) fn trim_ascii_ows(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t')
}

fn is_tchar(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

enum BodyReadError {
    TooLarge(String),
    HeadersTooLarge(String),
    BadRequest(String),
    TimedOut,
    Shutdown,
    Io,
}

fn read_exact_incremental<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    len: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<(), BodyReadError> {
    out.reserve(len.min(MAX_INITIAL_BODY_ALLOC));
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        if stop.load(Ordering::Acquire) {
            return Err(BodyReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(BodyReadError::TimedOut);
        }
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => {
                return Err(BodyReadError::BadRequest(format!(
                    "truncated HTTP request body (expected {len} bytes, {remaining} remaining)"
                )));
            }
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(BodyReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(BodyReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(BodyReadError::Io),
        }
    }
    Ok(())
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>, BodyReadError> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline)
            .map_err(|e| match e {
                LineReadError::TooLong => {
                    BodyReadError::BadRequest("chunk size line exceeded maximum length".into())
                }
                LineReadError::UnexpectedEof => {
                    BodyReadError::BadRequest("unexpected EOF while reading chunk size".into())
                }
                LineReadError::TimedOut => BodyReadError::TimedOut,
                LineReadError::Shutdown => BodyReadError::Shutdown,
                LineReadError::Io => BodyReadError::Io,
            })?;
        if n == 0 {
            return Err(BodyReadError::BadRequest(
                "unexpected EOF while reading chunk size".into(),
            ));
        }

        // Strict RFC 9112 §7.1: chunk size line MUST end with `\r\n` and contain no embedded CR.
        let Some(raw_size_line) = strip_strict_crlf(&line) else {
            return Err(BodyReadError::BadRequest(
                "chunk size line must be terminated by CRLF without embedded CR".into(),
            ));
        };
        let size_line = std::str::from_utf8(raw_size_line)
            .map_err(|_| BodyReadError::BadRequest("non-UTF-8 chunk size line".into()))?;

        let (hex_part, ext_opt) = match size_line.split_once(';') {
            Some((h, ext)) => (h, Some(ext)),
            None => (size_line, None),
        };
        // Reject leading/trailing whitespace, tabs, Unicode whitespace, or empty size.
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BodyReadError::BadRequest(format!(
                "invalid chunk size `{hex_part}`"
            )));
        }
        if let Some(ext) = ext_opt {
            validate_chunk_extension(ext)?;
        }

        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| BodyReadError::TooLarge("chunk size overflow".into()))?;

        if chunk_len == 0 {
            let mut trailers = 0usize;
            let mut trailer_bytes = 0usize;
            loop {
                line.clear();
                let tn =
                    read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES, stop, deadline)
                        .map_err(|e| match e {
                            LineReadError::TooLong => BodyReadError::HeadersTooLarge(
                                "chunk trailer line exceeded maximum length".into(),
                            ),
                            LineReadError::UnexpectedEof => BodyReadError::BadRequest(
                                "unexpected EOF while reading chunk trailer terminator".into(),
                            ),
                            LineReadError::TimedOut => BodyReadError::TimedOut,
                            LineReadError::Shutdown => BodyReadError::Shutdown,
                            LineReadError::Io => BodyReadError::Io,
                        })?;
                if tn == 0 {
                    return Err(BodyReadError::BadRequest(
                        "unexpected EOF while reading chunk trailer terminator".into(),
                    ));
                }
                trailer_bytes = trailer_bytes.saturating_add(tn);
                if trailer_bytes > MAX_TOTAL_HEADER_BYTES {
                    return Err(BodyReadError::HeadersTooLarge(format!(
                        "chunk trailers exceeded maximum {MAX_TOTAL_HEADER_BYTES} bytes"
                    )));
                }
                let Some(trimmed) = strip_strict_crlf(&line) else {
                    return Err(BodyReadError::BadRequest(
                        "chunk trailer line must be terminated by CRLF without embedded CR".into(),
                    ));
                };
                if trimmed.is_empty() {
                    break;
                }
                trailers += 1;
                if trailers > MAX_HEADER_COUNT {
                    return Err(BodyReadError::HeadersTooLarge(format!(
                        "chunk trailer count exceeded maximum of {MAX_HEADER_COUNT}"
                    )));
                }
                parse_header_line(trimmed).map_err(BodyReadError::BadRequest)?;
            }
            break;
        }

        let new_len = body
            .len()
            .checked_add(chunk_len)
            .ok_or_else(|| BodyReadError::TooLarge("chunked body size overflow".into()))?;
        if new_len > max_bytes {
            return Err(BodyReadError::TooLarge(format!(
                "chunked request body exceeded maximum {max_bytes} bytes"
            )));
        }

        read_exact_incremental(reader, &mut body, chunk_len, stop, deadline)?;

        // Strict RFC 9112 §7.1: chunk payload MUST be followed by exact `\r\n`.
        let mut crlf = [0u8; 2];
        read_exact_byte(reader, &mut crlf[0], stop, deadline)?;
        read_exact_byte(reader, &mut crlf[1], stop, deadline)?;
        if crlf != *b"\r\n" {
            return Err(BodyReadError::BadRequest(
                "chunk payload must be terminated by CRLF".into(),
            ));
        }
    }
    Ok(body)
}

fn validate_chunk_extension(ext: &str) -> Result<(), BodyReadError> {
    for ch in ext.chars() {
        let code = ch as u32;
        if (code < 0x20 && ch != '\t') || code == 0x7F {
            return Err(BodyReadError::BadRequest(
                "invalid control character in chunk extension".into(),
            ));
        }
        if ch.is_whitespace() && !matches!(ch, ' ' | '\t') {
            return Err(BodyReadError::BadRequest(
                "invalid Unicode whitespace in chunk extension".into(),
            ));
        }
    }
    Ok(())
}

fn read_exact_byte<R: BufRead>(
    reader: &mut R,
    dst: &mut u8,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<(), BodyReadError> {
    let mut b = [0u8; 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(BodyReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(BodyReadError::TimedOut);
        }
        match reader.read(&mut b) {
            Ok(0) => {
                return Err(BodyReadError::BadRequest(
                    "unexpected EOF after chunk payload".into(),
                ));
            }
            Ok(_) => {
                *dst = b[0];
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(BodyReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(BodyReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(BodyReadError::Io),
        }
    }
}

/// Read a single `\n`-terminated line up to `max_len` bytes, checking `stop`
/// and `deadline` on every poll iteration.
///
/// Returns `Ok(0)` only on clean EOF at a line boundary (0 bytes read). If EOF
/// occurs after reading >= 1 byte without a trailing `\n`, returns
/// `Err(LineReadError::UnexpectedEof)` so truncated lines (such as `\r`+EOF)
/// are never misinterpreted as empty lines.
fn read_line_limited<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<usize, LineReadError> {
    let mut total = 0usize;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(LineReadError::Shutdown);
        }
        if Instant::now() >= deadline {
            return Err(LineReadError::TimedOut);
        }
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Err(LineReadError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(LineReadError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(LineReadError::Io),
        };
        if buf.is_empty() {
            if total == 0 {
                return Ok(0);
            }
            return Err(LineReadError::UnexpectedEof);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(LineReadError::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = buf.len();
        if total + take > max_len {
            return Err(LineReadError::TooLong);
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        total += take;
    }
}

/// Strip a `\r\n` (or bare `\n`) terminator from a `\n`-terminated line and
/// reject any embedded `\r` remaining in the line body.
fn strip_line_ending(line: &[u8]) -> Option<&[u8]> {
    let without_lf = line.strip_suffix(b"\n")?;
    let body = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
    if body.contains(&b'\r') {
        return None;
    }
    Some(body)
}

/// Strip a strict `\r\n` terminator and reject bare `\n` or embedded `\r`.
fn strip_strict_crlf(line: &[u8]) -> Option<&[u8]> {
    let body = line.strip_suffix(b"\r\n")?;
    if body.contains(&b'\r') {
        return None;
    }
    Some(body)
}

fn write_response<W: Write>(
    writer: &mut W,
    resp: &HttpResponse,
    keep_alive: bool,
    head_only: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = String::with_capacity(192);
    if resp.status == 204 {
        let _ = write!(head, "HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
    } else {
        let _ = write!(
            head,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            resp.status,
            resp.reason,
            resp.content_type,
            resp.body.len(),
        );
    }
    let mut has_binary_version = false;
    for (name, value) in &resp.extra_headers {
        if name.eq_ignore_ascii_case("x-rvisor-binary-version") {
            has_binary_version = true;
        }
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !has_binary_version {
        let _ = write!(
            head,
            "X-Rvisor-Binary-Version: {}\r\n",
            rvisor_protocol::BINARY_VERSION_TAG
        );
    }
    let _ = write!(head, "Connection: {conn}\r\n\r\n");
    write_all_retry(writer, head.as_bytes())?;
    if resp.status != 204 && !head_only && !resp.body.is_empty() {
        write_all_retry(writer, &resp.body)?;
    }
    writer.flush()
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write HTTP response",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
