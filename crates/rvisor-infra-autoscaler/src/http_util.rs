//! Shared internal pure-`std` HTTP/1.1 request/response framing helpers for
//! `rvisor-infra-autoscaler`.
//!
//! Unifies server-side request reading & JSON response writing (for both plaintext TCP and mTLS
//! streams) and client-side HTTP/1.1 response header/body framing across `daemon/`,
//! `function_discovery`, and `cloud`.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(test)]
use std::net::Shutdown;
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Maximum length of an HTTP error body preview included in diagnostics.
pub(crate) const ERROR_BODY_PREVIEW_BYTES: usize = 256;

/// Locate the first occurrence of `needle` inside `haystack`.
pub(crate) fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Locate the HTTP header/body separator `\r\n\r\n`.
pub(crate) fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    find_subsequence(buf, b"\r\n\r\n")
}

/// Truncate and trim an HTTP error body for logging and error messages.
pub(crate) fn error_body_preview(body: &[u8]) -> String {
    let preview_len = body.len().min(ERROR_BODY_PREVIEW_BYTES);
    String::from_utf8_lossy(&body[..preview_len])
        .trim()
        .to_owned()
}

// ============================================================================
// Server-Side HTTP/1.1 Helpers (generic over Read/Write for TCP + mTLS)
// ============================================================================

/// Parsed HTTP/1.1 request received by a daemon listener.
pub(crate) struct HttpRequestParsed {
    pub(crate) method: String,
    pub(crate) path: String,
    /// Lowercased header names mapped to trimmed values.
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Vec<u8>,
}

impl HttpRequestParsed {
    /// Look up a header value case-insensitively.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Error returned while reading or parsing an inbound HTTP/1.1 request.
pub(crate) enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
}

/// Read and parse a single bounded HTTP/1.1 request from any `Read` stream (TCP or mTLS).
pub(crate) fn read_http_request<R: Read>(
    stream: &mut R,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> Result<HttpRequestParsed, HttpParseError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Err(HttpParseError::BadRequest("unexpected EOF")),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_crlf_crlf(&buf) {
                    if pos > max_header_bytes {
                        return Err(HttpParseError::BadRequest("headers too large"));
                    }
                    break pos;
                }
                if buf.len() > max_header_bytes {
                    return Err(HttpParseError::BadRequest("headers too large"));
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpParseError::BadRequest("read failed")),
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpParseError::BadRequest("non-utf8 headers"))?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or(HttpParseError::BadRequest("missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing method"))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut headers = BTreeMap::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HttpParseError::BadRequest("malformed header line"));
        };
        let key = name.trim().to_ascii_lowercase();
        let trimmed = val.trim();
        if key == "transfer-encoding" {
            return Err(HttpParseError::BadRequest(
                "transfer-encoding not supported",
            ));
        }
        if key == "content-length" {
            if content_length.is_some() {
                return Err(HttpParseError::BadRequest("duplicate content-length"));
            }
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpParseError::BadRequest("invalid content-length"));
            }
            let parsed = trimmed
                .parse::<usize>()
                .map_err(|_| HttpParseError::BadRequest("invalid content-length"))?;
            content_length = Some(parsed);
        }
        if key == "authorization" && headers.contains_key("authorization") {
            return Err(HttpParseError::BadRequest("duplicate authorization header"));
        }
        headers.insert(key, trimmed.to_owned());
    }
    let content_length = content_length.unwrap_or(0);

    if content_length > max_body_bytes {
        return Err(HttpParseError::PayloadTooLarge);
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let already = &buf[body_start..];
        let take = already.len().min(content_length);
        body.extend_from_slice(&already[..take]);
    }

    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return Err(HttpParseError::BadRequest("truncated body")),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpParseError::BadRequest("body read failed")),
        }
    }

    Ok(HttpRequestParsed {
        method,
        path,
        headers,
        body,
    })
}

/// Write an HTTP/1.1 JSON response to any `Write` stream.
pub(crate) fn write_json_response<W: Write>(stream: &mut W, status: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Write an HTTP/1.1 JSON response on a raw [`TcpStream`] and half-close the write side.
#[cfg(test)]
pub(crate) fn write_json_response_tcp(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) {
    write_json_response(stream, status, reason, body);
    let _ = stream.shutdown(Shutdown::Write);
}

/// Best-effort drain of unread bytes on a [`TcpStream`] before closing (avoids RST after 413).
pub(crate) fn drain_before_close_tcp(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut scratch = [0u8; 4096];
    let mut drained = 0usize;
    while drained < 256 * 1024 {
        match stream.read(&mut scratch) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

// ============================================================================
// Client-Side HTTP/1.1 Framing Helpers
// ============================================================================

/// Error returned by client-side HTTP/1.1 framing helpers.
#[derive(Debug)]
pub(crate) enum HttpClientError {
    Transport(String),
    Protocol(String),
    ResponseTooLarge { limit: usize },
}

/// Response body framing selected from HTTP/1.1 response headers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum BodyFraming {
    ContentLength(usize),
    Chunked,
    CloseDelimited,
}

/// Parsed HTTP/1.1 response status code and body framing.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ParsedResponseHeaders {
    pub(crate) status: u16,
    pub(crate) framing: BodyFraming,
}

/// Deadline-enforcing reader over a [`TcpStream`].
pub(crate) struct DeadlineReader {
    stream: TcpStream,
    deadline: Instant,
}

impl DeadlineReader {
    pub(crate) fn new(stream: TcpStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    pub(crate) fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, HttpClientError> {
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(HttpClientError::Transport(
                    "HTTP response read timed out".to_owned(),
                ));
            }
            let remaining = self.deadline.saturating_duration_since(now);
            let _ = self.stream.set_read_timeout(Some(remaining));
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(HttpClientError::Transport(format!(
                        "read response failed: {err}"
                    )));
                }
            }
        }
    }
}

/// Parse an HTTP/1.1 response header block (everything before `\r\n\r\n`).
pub(crate) fn parse_response_headers(
    header_bytes: &[u8],
) -> Result<ParsedResponseHeaders, HttpClientError> {
    let header_str = std::str::from_utf8(header_bytes).map_err(|_| {
        HttpClientError::Protocol("response headers are not valid UTF-8".to_owned())
    })?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HttpClientError::Protocol("missing HTTP status line".to_owned()))?;

    let mut status_parts = status_line.split_whitespace();
    let http_ver = status_parts
        .next()
        .ok_or_else(|| HttpClientError::Protocol("empty HTTP status line".to_owned()))?;
    if !http_ver.starts_with("HTTP/1.") {
        return Err(HttpClientError::Protocol(format!(
            "unsupported HTTP version `{http_ver}`"
        )));
    }
    let status_code_str = status_parts
        .next()
        .ok_or_else(|| HttpClientError::Protocol("missing HTTP status code".to_owned()))?;
    let status: u16 = status_code_str.parse().map_err(|_| {
        HttpClientError::Protocol(format!("invalid HTTP status code `{status_code_str}`"))
    })?;

    let mut content_length: Option<usize> = None;
    let mut saw_transfer_encoding = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HttpClientError::Protocol(format!(
                "malformed HTTP header line `{line}`"
            )));
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if saw_transfer_encoding {
                return Err(HttpClientError::Protocol(
                    "duplicate Transfer-Encoding header".to_owned(),
                ));
            }
            if !val.eq_ignore_ascii_case("chunked") {
                return Err(HttpClientError::Protocol(format!(
                    "unsupported Transfer-Encoding `{val}`"
                )));
            }
            saw_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpClientError::Protocol(format!(
                    "invalid Content-Length `{val}`"
                )));
            }
            let parsed = val.parse::<usize>().map_err(|_| {
                HttpClientError::Protocol(format!("invalid Content-Length `{val}`"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpClientError::Protocol(
                    "conflicting duplicate Content-Length headers".to_owned(),
                ));
            }
            content_length = Some(parsed);
        }
    }

    if saw_transfer_encoding && content_length.is_some() {
        return Err(HttpClientError::Protocol(
            "response contains both Transfer-Encoding and Content-Length".to_owned(),
        ));
    }

    let framing = if saw_transfer_encoding {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::CloseDelimited
    };

    Ok(ParsedResponseHeaders { status, framing })
}

/// Read an exact `Content-Length` body starting from `leftover` bytes already buffered.
pub(crate) fn read_exact_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    len: usize,
) -> Result<Vec<u8>, HttpClientError> {
    let mut body = Vec::with_capacity(len);
    let take = leftover.len().min(len);
    body.extend_from_slice(&leftover[..take]);
    let mut buf = [0u8; 4096];
    while body.len() < len {
        let want = (len - body.len()).min(buf.len());
        let n = reader.read_chunk(&mut buf[..want])?;
        if n == 0 {
            return Err(HttpClientError::Transport(format!(
                "truncated HTTP body: got {} of {len} bytes",
                body.len()
            )));
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(body)
}

/// Read a close-delimited body bounded by `max_bytes`.
pub(crate) fn read_close_delimited_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, HttpClientError> {
    if leftover.len() > max_bytes {
        return Err(HttpClientError::ResponseTooLarge { limit: max_bytes });
    }
    let mut body = Vec::with_capacity(leftover.len());
    body.extend_from_slice(leftover);
    let mut buf = [0u8; 4096];
    loop {
        let n = reader.read_chunk(&mut buf)?;
        if n == 0 {
            break;
        }
        if body.len().saturating_add(n) > max_bytes {
            return Err(HttpClientError::ResponseTooLarge { limit: max_bytes });
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(body)
}

/// Read an HTTP/1.1 `Transfer-Encoding: chunked` body bounded by `max_bytes`.
pub(crate) fn read_chunked_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, HttpClientError> {
    let mut pending = leftover.to_vec();
    let mut out = Vec::new();
    let mut scratch = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(pos) = find_subsequence(&pending, b"\r\n") {
                break pos;
            }
            if pending.len() > 1024 {
                return Err(HttpClientError::Protocol(
                    "chunk size line exceeded 1024 bytes".to_owned(),
                ));
            }
            let n = reader.read_chunk(&mut scratch)?;
            if n == 0 {
                return Err(HttpClientError::Transport(
                    "unexpected EOF while reading chunk size".to_owned(),
                ));
            }
            pending.extend_from_slice(&scratch[..n]);
        };

        let size_line = std::str::from_utf8(&pending[..line_end])
            .map_err(|_| HttpClientError::Protocol("non-UTF-8 chunk size line".to_owned()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| HttpClientError::Protocol(format!("invalid chunk size `{size_hex}`")))?;

        pending.drain(..line_end + 2);

        if chunk_size == 0 {
            // Consume optional trailer section up to the terminating empty line (`\r\n`),
            // enforcing a strict cumulative 64 KiB cap.
            const MAX_TRAILER_BYTES: usize = 64 * 1024;
            let mut trailer_bytes_seen: usize = 0;
            loop {
                let trailer_line_end = loop {
                    if let Some(pos) = find_subsequence(&pending, b"\r\n") {
                        break pos;
                    }
                    if trailer_bytes_seen.saturating_add(pending.len()) > MAX_TRAILER_BYTES {
                        return Err(HttpClientError::Protocol(format!(
                            "chunked trailers exceeded {MAX_TRAILER_BYTES} bytes"
                        )));
                    }
                    let n = reader.read_chunk(&mut scratch)?;
                    if n == 0 {
                        return Err(HttpClientError::Transport(
                            "unexpected EOF while reading chunked trailers".to_owned(),
                        ));
                    }
                    pending.extend_from_slice(&scratch[..n]);
                };
                trailer_bytes_seen = trailer_bytes_seen.saturating_add(trailer_line_end + 2);
                if trailer_bytes_seen > MAX_TRAILER_BYTES {
                    return Err(HttpClientError::Protocol(format!(
                        "chunked trailers exceeded {MAX_TRAILER_BYTES} bytes"
                    )));
                }
                pending.drain(..trailer_line_end + 2);
                if trailer_line_end == 0 {
                    return Ok(out);
                }
            }
        }

        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err(HttpClientError::ResponseTooLarge { limit: max_bytes });
        }

        let need = chunk_size + 2;
        while pending.len() < need {
            let n = reader.read_chunk(&mut scratch)?;
            if n == 0 {
                return Err(HttpClientError::Transport(
                    "unexpected EOF inside HTTP chunk payload".to_owned(),
                ));
            }
            pending.extend_from_slice(&scratch[..n]);
        }

        if &pending[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err(HttpClientError::Protocol(
                "missing CRLF after HTTP chunk payload".to_owned(),
            ));
        }

        out.extend_from_slice(&pending[..chunk_size]);
        pending.drain(..need);
    }
}

/// Write an HTTP/1.1 request and read back `(status, body)` with a total deadline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_http_request(
    addr: std::net::SocketAddr,
    connect_timeout: Duration,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&[u8]>,
    timeout: Duration,
    max_header_bytes: usize,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>), HttpClientError> {
    let deadline = Instant::now() + timeout;
    let connect_timeout = connect_timeout.min(timeout);
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|err| HttpClientError::Transport(format!("connect to {addr} failed: {err}")))?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpClientError::Transport(
            "HTTP request timed out before write".to_owned(),
        ));
    }
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|err| HttpClientError::Transport(format!("set_read_timeout failed: {err}")))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|err| HttpClientError::Transport(format!("set_write_timeout failed: {err}")))?;

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(token) = bearer_token {
        req.push_str("Authorization: Bearer ");
        req.push_str(token);
        req.push_str("\r\n");
    }
    if let Some(payload) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|err| HttpClientError::Transport(format!("write request failed: {err}")))?;
    if let Some(payload) = body {
        stream
            .write_all(payload)
            .map_err(|err| HttpClientError::Transport(format!("write body failed: {err}")))?;
    }
    stream
        .flush()
        .map_err(|err| HttpClientError::Transport(format!("flush request failed: {err}")))?;

    let mut reader = DeadlineReader::new(stream, deadline);

    let mut raw = Vec::with_capacity(1024);
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&raw) {
            break pos;
        }
        if raw.len() >= max_header_bytes {
            return Err(HttpClientError::Protocol(format!(
                "response headers exceeded {max_header_bytes} bytes"
            )));
        }
        let remaining_header_budget = max_header_bytes - raw.len();
        let mut chunk = [0u8; 4096];
        let to_read = chunk.len().min(remaining_header_budget);
        let n = reader.read_chunk(&mut chunk[..to_read])?;
        if n == 0 {
            return Err(HttpClientError::Transport(
                "connection closed before complete HTTP headers".to_owned(),
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &raw[..header_end];
    let leftover = &raw[header_end + 4..];

    let headers = parse_response_headers(header_bytes)?;
    let resp_body = match headers.framing {
        BodyFraming::Chunked => read_chunked_body(&mut reader, leftover, max_response_bytes)?,
        BodyFraming::ContentLength(len) => {
            if len > max_response_bytes {
                return Err(HttpClientError::ResponseTooLarge {
                    limit: max_response_bytes,
                });
            }
            read_exact_body(&mut reader, leftover, len)?
        }
        BodyFraming::CloseDelimited => {
            read_close_delimited_body(&mut reader, leftover, max_response_bytes)?
        }
    };

    Ok((headers.status, resp_body))
}

/// Best-effort io::Error helper for server accept loops.
pub(crate) fn is_would_block(err: &io::Error) -> bool {
    err.kind() == ErrorKind::WouldBlock
}
