//! Zero-dependency HTTP/1.1 server, request parser, and response serializer.
//!
//! Supports persistent `Connection: keep-alive` (including pipelined requests),
//! `Connection: close`, `Content-Length` and chunked request bodies, strict
//! header/body size limits (`431` / `413`), read/write timeouts, and prompt
//! shutdown without hanging on idle keep-alive sockets.

use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::json::{JsonObject, JsonValue};

pub(crate) const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
pub(crate) const MAX_HEADER_COUNT: usize = 128;
pub(crate) const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

const READ_BUF_CAPACITY: usize = 8 * 1024;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;
const IDLE_READ_POLL: Duration = Duration::from_millis(50);
const IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVE_IO_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// Case-insensitive header lookup (returns the first matching value).
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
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
    /// `Content-Type` contains `application/json`, trimmed body starts with `{`,
    /// OR `Accept` contains `application/json`.
    pub(crate) fn wants_json(&self) -> bool {
        if self
            .header("content-type")
            .is_some_and(contains_application_json)
        {
            return true;
        }
        if self.header("accept").is_some_and(contains_application_json) {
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
#[derive(Clone, Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
}

impl HttpResponse {
    pub(crate) fn json(status: u16, reason: &'static str, value: &JsonValue) -> Self {
        let mut s = value.to_json_string();
        s.push('\n');
        Self {
            status,
            reason,
            content_type: "application/json",
            body: s.into_bytes(),
        }
    }

    pub(crate) fn text(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: body.into_bytes(),
        }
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
/// parse error, idle timeout, or `stop` is signaled.
pub(crate) fn serve_connection<F>(stream: TcpStream, stop: &AtomicBool, mut handler: F)
where
    F: FnMut(&HttpRequest) -> HttpResponse,
{
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(ACTIVE_IO_TIMEOUT));
    let mut reader = BufReader::with_capacity(READ_BUF_CAPACITY, stream);

    loop {
        match read_next_request(&mut reader, stop) {
            ReadOutcome::Request(req) => {
                let is_head = req.method == "HEAD";
                let keep_alive = req.keep_alive && !stop.load(Ordering::Acquire);
                let resp = handler(&req);
                if write_response(reader.get_mut(), &resp, keep_alive, is_head).is_err() {
                    return;
                }
                if !keep_alive {
                    return;
                }
            }
            ReadOutcome::Reject(r) => {
                let resp =
                    HttpResponse::error(r.wants_json, r.status, r.reason, r.code, &r.message);
                let _ = write_response(reader.get_mut(), &resp, false, false);
                return;
            }
            ReadOutcome::Eof | ReadOutcome::Shutdown | ReadOutcome::Io => return,
        }
    }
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
    Io,
}

fn read_next_request(reader: &mut BufReader<TcpStream>, stop: &AtomicBool) -> ReadOutcome {
    // Wait for the first byte of the next request with a short poll timeout so
    // idle keep-alive connections exit promptly when shutdown is requested.
    // Note: if a pipelined request is already buffered inside `BufReader`,
    // `fill_buf()` returns those bytes immediately without issuing a syscall.
    if reader
        .get_ref()
        .set_read_timeout(Some(IDLE_READ_POLL))
        .is_err()
    {
        return ReadOutcome::Io;
    }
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

    if reader
        .get_ref()
        .set_read_timeout(Some(ACTIVE_IO_TIMEOUT))
        .is_err()
    {
        return ReadOutcome::Io;
    }

    let mut line = Vec::with_capacity(128);
    let first_len = match read_line_limited(reader, &mut line, MAX_REQUEST_LINE_BYTES) {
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
        Err(LineReadError::Io) => return ReadOutcome::Io,
    };

    let (method, path, query, http_minor) = match parse_request_line(trim_crlf(&line)) {
        Ok(parsed) => parsed,
        Err(reject) => return ReadOutcome::Reject(reject),
    };

    let mut headers = Vec::new();
    let mut total_header_bytes = first_len;
    loop {
        line.clear();
        let n = match read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES) {
            Ok(0) => {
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
        let trimmed = trim_crlf(&line);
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

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    format!("invalid Content-Length `{value}`"),
                    wants_json_from_hdrs,
                ));
            }
            let Ok(parsed) = trimmed.parse::<usize>() else {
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
            let codings: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if codings.len() == 1 && codings[0].eq_ignore_ascii_case("chunked") {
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
            for token in value.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("expect")
            && value.trim().eq_ignore_ascii_case("100-continue")
        {
            expect_continue = true;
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
        match read_chunked_body(reader, MAX_REQUEST_BODY_BYTES) {
            Ok(b) => b,
            Err(BodyReadError::TooLarge(msg)) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    413,
                    "Payload Too Large",
                    "payload_too_large",
                    msg,
                    wants_json_from_hdrs,
                ));
            }
            Err(BodyReadError::BadRequest(msg)) => {
                return ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    msg,
                    wants_json_from_hdrs,
                ));
            }
            Err(BodyReadError::Io) => return ReadOutcome::Io,
        }
    } else if let Some(len) = content_length {
        let mut buf = Vec::new();
        if let Err(err) = read_exact_incremental(reader, &mut buf, len) {
            return match err {
                BodyReadError::BadRequest(msg) => ReadOutcome::Reject(RejectInfo::new(
                    400,
                    "Bad Request",
                    "bad_request",
                    msg,
                    wants_json_from_hdrs,
                )),
                BodyReadError::TooLarge(msg) => ReadOutcome::Reject(RejectInfo::new(
                    413,
                    "Payload Too Large",
                    "payload_too_large",
                    msg,
                    wants_json_from_hdrs,
                )),
                BodyReadError::Io => ReadOutcome::Io,
            };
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
    let val = value.trim_matches(|c| c == ' ' || c == '\t');
    if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7F) {
        return Err(format!("invalid control character in header `{name}`"));
    }
    Ok((name.to_owned(), val.to_owned()))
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
    BadRequest(String),
    Io,
}

fn read_exact_incremental<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    len: usize,
) -> Result<(), BodyReadError> {
    out.reserve(len.min(MAX_INITIAL_BODY_ALLOC));
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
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
            Err(_) => return Err(BodyReadError::Io),
        }
    }
    Ok(())
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n =
            read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES).map_err(|e| match e {
                LineReadError::TooLong => {
                    BodyReadError::BadRequest("chunk size line exceeded maximum length".into())
                }
                LineReadError::Io => BodyReadError::Io,
            })?;
        if n == 0 {
            return Err(BodyReadError::BadRequest(
                "unexpected EOF while reading chunk size".into(),
            ));
        }
        let size_line = std::str::from_utf8(trim_crlf(&line))
            .map_err(|_| BodyReadError::BadRequest("non-UTF-8 chunk size line".into()))?;
        let hex_part = size_line
            .split_once(';')
            .map_or(size_line, |(h, _)| h)
            .trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BodyReadError::BadRequest(format!(
                "invalid chunk size `{hex_part}`"
            )));
        }
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| BodyReadError::TooLarge("chunk size overflow".into()))?;

        if chunk_len == 0 {
            let mut trailers = 0usize;
            loop {
                line.clear();
                let tn = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES).map_err(
                    |e| match e {
                        LineReadError::TooLong => BodyReadError::BadRequest(
                            "chunk trailer exceeded maximum length".into(),
                        ),
                        LineReadError::Io => BodyReadError::Io,
                    },
                )?;
                if tn == 0 {
                    return Err(BodyReadError::BadRequest(
                        "unexpected EOF while reading chunk trailer terminator".into(),
                    ));
                }
                if trim_crlf(&line).is_empty() {
                    break;
                }
                trailers += 1;
                if trailers > MAX_HEADER_COUNT {
                    return Err(BodyReadError::BadRequest("too many chunk trailers".into()));
                }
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

        read_exact_incremental(reader, &mut body, chunk_len)?;

        let mut crlf = [0u8; 2];
        read_exact_byte(reader, &mut crlf[0])?;
        if crlf[0] == b'\r' {
            read_exact_byte(reader, &mut crlf[1])?;
            if crlf[1] != b'\n' {
                return Err(BodyReadError::BadRequest(
                    "malformed CRLF after chunk payload".into(),
                ));
            }
        } else if crlf[0] != b'\n' {
            return Err(BodyReadError::BadRequest(
                "missing CRLF after chunk payload".into(),
            ));
        }
    }
    Ok(body)
}

fn read_exact_byte<R: BufRead>(reader: &mut R, dst: &mut u8) -> Result<(), BodyReadError> {
    let mut b = [0u8; 1];
    loop {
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
            Err(_) => return Err(BodyReadError::Io),
        }
    }
}

fn read_line_limited<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
) -> Result<usize, LineReadError> {
    let mut total = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(LineReadError::Io),
        };
        if buf.is_empty() {
            return Ok(total);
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

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn write_response<W: Write>(
    writer: &mut W,
    resp: &HttpResponse,
    keep_alive: bool,
    head_only: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = String::with_capacity(160);
    let _ = write!(
        head,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len(),
        conn
    );
    write_all_retry(writer, head.as_bytes())?;
    if !head_only && !resp.body.is_empty() {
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
