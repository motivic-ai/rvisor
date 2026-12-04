//! S3-compatible [`BlobStore`] backend (`S3Store`) and pluggable HTTP/1.1 [`HttpTransport`].
//!
//! Uses only `std::net::TcpStream` and [`crate::sigv4`] — zero additional external crates —
//! while keeping the transport behind [`HttpTransport`] so TLS or connection-pooling adapters
//! can be plugged in without changing S3 protocol logic.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{BlobClass, BlobId};

use crate::DEFAULT_LEAF_SIZE;
use crate::error::BlobError;
use crate::external::validate_key_within_prefix;
use crate::frame::{FRAMED_MAGIC, decode_framed_header};
use crate::hash::LeafManifest;
use crate::key::{format_key, hex_encode, parse_key};
use crate::sigv4::{
    S3Credentials, SigV4Request, canonical_query_string, canonical_uri, format_amz_date, md5,
    parse_http_date_ms, parse_iso8601_utc_ms, sign_request, uri_encode,
};
use crate::store::{BlobMeta, BlobStore};

const MAX_HEADER_LINES: usize = 256;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 256 * 1024 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Outgoing HTTP/1.1 request passed to an [`HttpTransport`].
///
/// [`fmt::Debug`] redacts the `Authorization` and `x-amz-security-token` header values.
#[derive(Clone, Eq, PartialEq)]
pub struct HttpRequest {
    /// URI scheme (`"http"` or `"https"`).
    pub scheme: String,
    /// HTTP method (`"GET"`, `"HEAD"`, `"PUT"`, `"DELETE"`, ...).
    pub method: String,
    /// TCP connection target `"host:port"` (IPv6 literals bracketed).
    pub url_host: String,
    /// Value for the `Host` header (exact value covered by SigV4).
    pub host_header: String,
    /// Percent-encoded request target (`"/path"` or `"/path?query"`).
    pub target: String,
    /// Request headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Request body bytes.
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let secret = k.eq_ignore_ascii_case("authorization")
                    || k.eq_ignore_ascii_case("x-amz-security-token");
                (k.as_str(), if secret { "[REDACTED]" } else { v.as_str() })
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("scheme", &self.scheme)
            .field("method", &self.method)
            .field("url_host", &self.url_host)
            .field("host_header", &self.host_header)
            .field("target", &self.target)
            .field("headers", &headers)
            .field("body", &self.body)
            .finish()
    }
}

/// Incoming HTTP/1.1 response returned by an [`HttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `204`, `206`, `404`, `412`, `416`).
    pub status: u16,
    /// HTTP status reason phrase (e.g. `"OK"`).
    pub reason: String,
    /// Response headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Decoded response body bytes (chunked transfer encoding already decoded).
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Look up the first response header matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Pluggable synchronous HTTP transport used by [`S3Store`] and [`crate::ExternalRangeStore`].
pub trait HttpTransport: Send + Sync {
    /// Send a single HTTP request and return the full decoded response.
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError>;
}

/// Built-in plain HTTP/1.1 transport over [`std::net::TcpStream`].
///
/// Supports `Content-Length`, `Transfer-Encoding: chunked`, and configurable connect and I/O
/// timeouts. Rejects `https://` URLs with [`BlobError::InvalidConfig`] so callers explicitly
/// plug in a TLS-capable [`HttpTransport`] when connecting over HTTPS.
#[derive(Clone, Debug)]
pub struct PlainHttpTransport {
    connect_timeout: Duration,
    io_timeout: Duration,
}

impl Default for PlainHttpTransport {
    fn default() -> Self {
        Self::new(DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT)
    }
}

impl PlainHttpTransport {
    /// Construct a plain HTTP/1.1 transport with explicit connect and read/write timeouts.
    pub fn new(connect_timeout: Duration, io_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            io_timeout,
        }
    }
}

impl HttpTransport for PlainHttpTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        if !req.scheme.eq_ignore_ascii_case("http") {
            return Err(BlobError::InvalidConfig(format!(
                "PlainHttpTransport only supports http:// (got {}://); supply a TLS HttpTransport",
                req.scheme
            )));
        }
        validate_request(&req)?;
        let stream = connect_tcp(&req.url_host, self.connect_timeout, self.io_timeout)?;
        execute_http_over_stream(stream, &req)
    }
}

pub(crate) fn validate_request(req: &HttpRequest) -> Result<(), BlobError> {
    validate_request_token("method", &req.method, false)?;
    validate_request_token("target", &req.target, false)?;
    validate_request_token("host", &req.host_header, false)?;
    for (k, v) in &req.headers {
        validate_request_token("header name", k, true)?;
        validate_no_crlf("header value", v)?;
    }
    Ok(())
}

pub(crate) fn connect_tcp(
    url_host: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<TcpStream, BlobError> {
    let mut addrs = url_host.to_socket_addrs()?;
    let mut last_err: Option<io::Error> = None;
    let mut stream_opt: Option<TcpStream> = None;
    for addr in addrs.by_ref() {
        match TcpStream::connect_timeout(&addr, connect_timeout) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = match stream_opt {
        Some(s) => s,
        None => {
            return Err(BlobError::Io(last_err.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("could not resolve host {url_host}"),
                )
            })));
        }
    };

    stream.set_read_timeout(Some(io_timeout))?;
    stream.set_write_timeout(Some(io_timeout))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

pub(crate) fn execute_http_over_stream<S: Read + Write>(
    stream: S,
    req: &HttpRequest,
) -> Result<HttpResponse, BlobError> {
    let mut reader = BufReader::new(stream);
    execute_http_over_buffered(&mut reader, req, false)
        .map(|(resp, _)| resp)
        .map_err(|(err, _)| err)
}

/// Execute one HTTP/1.1 request/response exchange over an existing buffered stream.
///
/// Returns `Ok((response, reusable))` where `reusable` is `true` only when:
/// - `keep_alive` was requested,
/// - the response is `HTTP/1.1` (or `HTTP/1.0` with explicit `Connection: keep-alive`),
/// - the response does not carry `Connection: close` and is not `101 Switching Protocols`,
/// - the body had a deterministic framing length (`Content-Length`, `Transfer-Encoding: chunked`,
///   or a no-body status/method such as `HEAD`, `204`, `304`, `1xx`) — never EOF-delimited, and
/// - no unread trailing bytes remain buffered in `reader`.
///
/// On error, returns `Err((err, before_response))` where `before_response` is `true` only when
/// the failure occurred while writing the request or waiting for the very first response byte
/// (zero response bytes received). Callers should only retry a pooled connection when
/// `before_response` is `true` and [`is_stale_close_error`] holds.
pub(crate) fn execute_http_over_buffered<S: Read + Write>(
    reader: &mut BufReader<S>,
    req: &HttpRequest,
    keep_alive: bool,
) -> Result<(HttpResponse, bool), (BlobError, bool)> {
    // Serialize HTTP/1.1 request head.
    let mut head_buf = Vec::with_capacity(512);
    write!(head_buf, "{} {} HTTP/1.1\r\n", req.method, req.target)
        .map_err(|e| (BlobError::Io(e), true))?;
    write!(head_buf, "Host: {}\r\n", req.host_header).map_err(|e| (BlobError::Io(e), true))?;
    if keep_alive {
        head_buf.extend_from_slice(b"Connection: keep-alive\r\n");
    } else {
        head_buf.extend_from_slice(b"Connection: close\r\n");
    }

    let include_cl =
        !req.body.is_empty() || matches!(req.method.as_str(), "PUT" | "POST" | "PATCH");
    if include_cl {
        write!(head_buf, "Content-Length: {}\r\n", req.body.len())
            .map_err(|e| (BlobError::Io(e), true))?;
    }
    for (name, val) in &req.headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        write!(head_buf, "{name}: {val}\r\n").map_err(|e| (BlobError::Io(e), true))?;
    }
    head_buf.extend_from_slice(b"\r\n");

    let stream = reader.get_mut();
    stream
        .write_all(&head_buf)
        .map_err(|e| (BlobError::Io(e), true))?;
    if !req.body.is_empty() {
        stream
            .write_all(&req.body)
            .map_err(|e| (BlobError::Io(e), true))?;
    }
    stream.flush().map_err(|e| (BlobError::Io(e), true))?;

    // Read HTTP/1.1 response, skipping any 1xx interim status blocks (e.g. 100 Continue).
    let mut interim_count = 0usize;
    let mut got_any_response_byte = false;
    let (version, status, reason, headers) = loop {
        let status_line = match read_crlf_line_tracking(reader, MAX_HEADER_BYTES) {
            Ok((line, _)) => {
                got_any_response_byte = true;
                line
            }
            Err((err, saw_bytes)) => {
                let before_resp = !got_any_response_byte && !saw_bytes;
                return Err((err, before_resp));
            }
        };
        let (version, status, reason) = parse_status_line(&status_line).map_err(|e| (e, false))?;

        let mut headers = Vec::new();
        let mut total_header_bytes = status_line.len();
        loop {
            let line = read_crlf_line(reader, MAX_HEADER_BYTES).map_err(|e| (e, false))?;
            if line.is_empty() {
                break;
            }
            total_header_bytes = total_header_bytes.saturating_add(line.len());
            if headers.len() >= MAX_HEADER_LINES || total_header_bytes > MAX_HEADER_BYTES {
                return Err((
                    BlobError::InvalidFormat("HTTP response headers exceeded safety limit".into()),
                    false,
                ));
            }
            let (name, val) = line.split_once(':').ok_or_else(|| {
                (
                    BlobError::InvalidFormat(format!(
                        "malformed HTTP response header line: {line:?}"
                    )),
                    false,
                )
            })?;
            headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
        }

        if (100..200).contains(&status) && status != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err((
                    BlobError::InvalidFormat("too many 1xx interim HTTP responses".into()),
                    false,
                ));
            }
            continue;
        }
        break (version, status, reason, headers);
    };

    let no_body = req.method.eq_ignore_ascii_case("HEAD")
        || status == 204
        || status == 304
        || (100..200).contains(&status);

    let mut eof_delimited = false;
    let body = if no_body {
        Vec::new()
    } else if is_chunked(&headers) {
        read_chunked_body(reader).map_err(|e| (e, false))?
    } else if let Some(cl_val) = find_header(&headers, "content-length") {
        let cl: usize = cl_val.parse().map_err(|e| {
            (
                BlobError::InvalidFormat(format!("invalid Content-Length {cl_val:?}: {e}")),
                false,
            )
        })?;
        if cl > MAX_RESPONSE_BODY_BYTES {
            return Err((
                BlobError::InvalidFormat(format!(
                    "HTTP response Content-Length {cl} exceeds safety limit {MAX_RESPONSE_BODY_BYTES}"
                )),
                false,
            ));
        }
        let mut buf = Vec::with_capacity(cl.min(1024 * 1024));
        let n = reader
            .by_ref()
            .take(cl as u64)
            .read_to_end(&mut buf)
            .map_err(|e| (BlobError::Io(e), false))?;
        if n != cl {
            return Err((
                BlobError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("HTTP response body truncated: expected {cl} bytes, got {n}"),
                )),
                false,
            ));
        }
        buf
    } else {
        eof_delimited = true;
        let mut buf = Vec::new();
        let mut limited = reader.by_ref().take((MAX_RESPONSE_BODY_BYTES as u64) + 1);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| (BlobError::Io(e), false))?;
        if buf.len() > MAX_RESPONSE_BODY_BYTES {
            return Err((
                BlobError::InvalidFormat(format!(
                    "HTTP response body exceeded safety limit {MAX_RESPONSE_BODY_BYTES}"
                )),
                false,
            ));
        }
        buf
    };

    let version_allows_keep_alive = match version {
        HttpVersion::Http11 => true,
        HttpVersion::Http10 => response_requests_keep_alive(&headers),
        HttpVersion::Other1x => false,
    };
    let reusable = keep_alive
        && version_allows_keep_alive
        && status != 101
        && !eof_delimited
        && !response_requests_close(&headers)
        && reader.buffer().is_empty();

    Ok((
        HttpResponse {
            status,
            reason,
            headers,
            body,
        },
        reusable,
    ))
}

/// Returns `true` when `err` is an I/O error indicating a peer-closed or broken idle connection
/// (excluding read/write timeouts and protocol/format errors).
pub(crate) fn is_stale_close_error(err: &BlobError) -> bool {
    let BlobError::Io(io_err) = err else {
        return false;
    };
    matches!(
        io_err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}

fn validate_request_token(field: &str, value: &str, forbid_colon: bool) -> Result<(), BlobError> {
    if value.is_empty() {
        return Err(BlobError::InvalidFormat(format!(
            "HTTP {field} must not be empty"
        )));
    }
    if value.bytes().any(|b| {
        b == b'\r' || b == b'\n' || b == 0 || b == b' ' || b == b'\t' || (forbid_colon && b == b':')
    }) {
        return Err(BlobError::InvalidFormat(format!(
            "HTTP {field} contains forbidden character"
        )));
    }
    Ok(())
}

fn validate_no_crlf(field: &str, value: &str) -> Result<(), BlobError> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(BlobError::InvalidFormat(format!(
            "HTTP {field} contains forbidden control character"
        )));
    }
    Ok(())
}

fn read_crlf_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, BlobError> {
    read_crlf_line_tracking(reader, max_len)
        .map(|(line, _)| line)
        .map_err(|(err, _)| err)
}

fn read_crlf_line_tracking<R: BufRead>(
    reader: &mut R,
    max_len: usize,
) -> Result<(String, bool), (BlobError, bool)> {
    let mut raw = Vec::new();
    let mut total = 0usize;
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|e| (BlobError::Io(e), !raw.is_empty()))?;
        if buf.is_empty() {
            if raw.is_empty() {
                return Err((
                    BlobError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading HTTP line",
                    )),
                    false,
                ));
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            total = total.saturating_add(pos + 1);
            if total > max_len {
                return Err((
                    BlobError::InvalidFormat("HTTP line exceeded maximum length".into()),
                    true,
                ));
            }
            raw.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = buf.len();
        total = total.saturating_add(len);
        if total > max_len {
            return Err((
                BlobError::InvalidFormat("HTTP line exceeded maximum length".into()),
                true,
            ));
        }
        raw.extend_from_slice(buf);
        reader.consume(len);
    }
    if raw.ends_with(b"\r") {
        raw.pop();
    }
    String::from_utf8(raw).map(|s| (s, true)).map_err(|e| {
        (
            BlobError::InvalidFormat(format!("HTTP header line is not valid UTF-8: {e}")),
            true,
        )
    })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum HttpVersion {
    Http10,
    Http11,
    Other1x,
}

fn parse_status_line(line: &str) -> Result<(HttpVersion, u16, String), BlobError> {
    let mut parts = line.splitn(3, ' ');
    let version_str = parts.next().unwrap_or("");
    if !version_str.starts_with("HTTP/1.") {
        return Err(BlobError::InvalidFormat(format!(
            "unsupported HTTP status line: {line:?}"
        )));
    }
    let version = match version_str {
        "HTTP/1.1" => HttpVersion::Http11,
        "HTTP/1.0" => HttpVersion::Http10,
        _ => HttpVersion::Other1x,
    };
    let code_str = parts
        .next()
        .ok_or_else(|| BlobError::InvalidFormat(format!("missing HTTP status code in {line:?}")))?;
    let status: u16 = code_str.parse().map_err(|e| {
        BlobError::InvalidFormat(format!("invalid HTTP status code {code_str:?}: {e}"))
    })?;
    let reason = parts.next().unwrap_or("").trim().to_owned();
    Ok((version, status, reason))
}

fn response_requests_close(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection")
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
    })
}

fn response_requests_keep_alive(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection")
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("keep-alive"))
    })
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn is_chunked(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding")
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
    })
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, BlobError> {
    let mut out = Vec::new();
    loop {
        let size_line = read_crlf_line(reader, 1024)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).map_err(|e| {
            BlobError::InvalidFormat(format!("invalid HTTP chunk size {size_hex:?}: {e}"))
        })?;
        if chunk_len == 0 {
            // Drain optional trailer headers until empty line.
            loop {
                let trailer = read_crlf_line(reader, MAX_HEADER_BYTES)?;
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }
        let start = out.len();
        let new_len = start.checked_add(chunk_len).ok_or_else(|| {
            BlobError::InvalidFormat("HTTP chunked response size overflowed usize".into())
        })?;
        if new_len > MAX_RESPONSE_BODY_BYTES {
            return Err(BlobError::InvalidFormat(format!(
                "HTTP chunked response exceeded safety limit {MAX_RESPONSE_BODY_BYTES}"
            )));
        }
        out.reserve(chunk_len.min(1024 * 1024));
        let n = reader
            .by_ref()
            .take(chunk_len as u64)
            .read_to_end(&mut out)?;
        if n != chunk_len {
            return Err(BlobError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("HTTP chunk truncated: expected {chunk_len} bytes, got {n}"),
            )));
        }
        // Consume mandatory CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(BlobError::InvalidFormat(
                "missing CRLF terminator after HTTP chunk data".into(),
            ));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Endpoint parsing and request building (shared with external.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct ParsedEndpoint {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub is_default_port: bool,
    pub base_path: String,
}

impl ParsedEndpoint {
    pub(crate) fn parse(url: &str) -> Result<Self, BlobError> {
        let trimmed = url.trim();
        let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
            ("http".to_owned(), r)
        } else if let Some(r) = trimmed.strip_prefix("https://") {
            ("https".to_owned(), r)
        } else {
            return Err(BlobError::InvalidConfig(format!(
                "S3 endpoint must start with http:// or https://, got {url:?}"
            )));
        };

        let (authority, path_part) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(BlobError::InvalidConfig(format!(
                "S3 endpoint is missing host: {url:?}"
            )));
        }
        if authority.contains('@') || authority.contains('?') || authority.contains('#') {
            return Err(BlobError::InvalidConfig(format!(
                "S3 endpoint authority contains forbidden characters: {url:?}"
            )));
        }

        let default_port: u16 = if scheme == "https" { 443 } else { 80 };
        let (host, port) = if let Some(bracket_rest) = authority.strip_prefix('[') {
            let end_bracket = bracket_rest.find(']').ok_or_else(|| {
                BlobError::InvalidConfig(format!("unclosed IPv6 literal in endpoint: {url:?}"))
            })?;
            let host_literal = format!("[{}]", &bracket_rest[..end_bracket]);
            let after = &bracket_rest[end_bracket + 1..];
            let port = if after.is_empty() {
                default_port
            } else if let Some(p_str) = after.strip_prefix(':') {
                p_str.parse::<u16>().map_err(|e| {
                    BlobError::InvalidConfig(format!("invalid port in endpoint {url:?}: {e}"))
                })?
            } else {
                return Err(BlobError::InvalidConfig(format!(
                    "malformed IPv6 authority in endpoint: {url:?}"
                )));
            };
            (host_literal, port)
        } else if let Some((h, p_str)) = authority.rsplit_once(':') {
            if h.is_empty() {
                return Err(BlobError::InvalidConfig(format!(
                    "empty host in endpoint: {url:?}"
                )));
            }
            let port = p_str.parse::<u16>().map_err(|e| {
                BlobError::InvalidConfig(format!("invalid port in endpoint {url:?}: {e}"))
            })?;
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };

        let base_path = path_part.trim_end_matches('/').to_owned();
        Ok(Self {
            is_default_port: port == default_port,
            scheme,
            host,
            port,
            base_path,
        })
    }

    /// Build a fully SigV4-signed [`HttpRequest`] for an S3 bucket/key operation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_signed_request(
        &self,
        bucket: &str,
        path_style: bool,
        key: &str,
        method: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
        region: &str,
        credentials: &S3Credentials,
    ) -> HttpRequest {
        let (url_host, host_header, raw_path) = if path_style {
            let url_host = format!("{}:{}", self.host, self.port);
            let host_header = if self.is_default_port {
                self.host.clone()
            } else {
                url_host.clone()
            };
            let raw_path = if key.is_empty() {
                format!("{}/{bucket}", self.base_path)
            } else {
                format!("{}/{bucket}/{key}", self.base_path)
            };
            (url_host, host_header, raw_path)
        } else {
            let vhost = format!("{bucket}.{}", self.host);
            let url_host = format!("{vhost}:{}", self.port);
            let host_header = if self.is_default_port {
                vhost
            } else {
                url_host.clone()
            };
            let raw_path = if key.is_empty() {
                if self.base_path.is_empty() {
                    "/".to_owned()
                } else {
                    self.base_path.clone()
                }
            } else {
                format!("{}/{key}", self.base_path)
            };
            (url_host, host_header, raw_path)
        };

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let amz_date = format_amz_date(now_secs);

        let signed = sign_request(&SigV4Request {
            method,
            canonical_path: &raw_path,
            query,
            host: &host_header,
            extra_headers,
            payload: &body,
            region,
            service: "s3",
            credentials,
            amz_date: &amz_date,
        });

        let encoded_path = canonical_uri(&raw_path);
        let encoded_query = canonical_query_string(query);
        let target = if encoded_query.is_empty() {
            encoded_path
        } else {
            format!("{encoded_path}?{encoded_query}")
        };

        let mut headers = Vec::with_capacity(extra_headers.len() + 4);
        for (k, v) in extra_headers {
            if k.eq_ignore_ascii_case("authorization")
                || k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("x-amz-date")
                || k.eq_ignore_ascii_case("x-amz-content-sha256")
                || k.eq_ignore_ascii_case("x-amz-security-token")
            {
                continue;
            }
            headers.push((k.clone(), v.clone()));
        }
        headers.push(("x-amz-date".into(), signed.x_amz_date));
        headers.push(("x-amz-content-sha256".into(), signed.x_amz_content_sha256));
        if let Some(tok) = signed.x_amz_security_token {
            headers.push(("x-amz-security-token".into(), tok));
        }
        headers.push(("Authorization".into(), signed.authorization));

        HttpRequest {
            scheme: self.scheme.clone(),
            method: method.to_owned(),
            url_host,
            host_header,
            target,
            headers,
            body,
        }
    }
}

pub(crate) fn validate_bucket_name(bucket: &str) -> Result<(), BlobError> {
    if bucket.is_empty()
        || bucket.contains('/')
        || bucket.contains('?')
        || bucket.contains('#')
        || bucket.bytes().any(|b| b <= 0x20 || b == 0x7F)
    {
        return Err(BlobError::InvalidConfig(format!(
            "invalid S3 bucket name: {bucket:?}"
        )));
    }
    Ok(())
}

pub(crate) fn normalize_etag(raw: &str) -> String {
    raw.trim().trim_matches('"').to_owned()
}

pub(crate) fn quote_etag(etag: &str) -> String {
    let trimmed = etag.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || trimmed.starts_with("W/\"")
    {
        trimmed.to_owned()
    } else {
        format!("\"{trimmed}\"")
    }
}

pub(crate) fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.trim().rsplit_once('/')?;
    if total_str == "*" {
        return None;
    }
    total_str.trim().parse().ok()
}

// ---------------------------------------------------------------------------
// S3Config, ObjectVersion, and S3Store
// ---------------------------------------------------------------------------

/// Configuration for [`S3Store`].
///
/// [`fmt::Debug`] redacts `access_key_id`, `secret_access_key` and `session_token`.
#[derive(Clone)]
pub struct S3Config {
    /// Endpoint base URL (e.g. `"http://127.0.0.1:9000"`).
    pub endpoint: String,
    /// Signing region (e.g. `"us-east-1"`).
    pub region: String,
    /// Target S3 bucket name.
    pub bucket: String,
    /// Optional object key prefix (normalized to end with `'/'` when non-empty).
    pub prefix: Option<String>,
    /// Access key ID for AWS SigV4 signing.
    pub access_key_id: String,
    /// Secret access key for AWS SigV4 signing.
    pub secret_access_key: String,
    /// Optional STS session token (`x-amz-security-token`).
    pub session_token: Option<String>,
    /// When `true`, address objects as `/<bucket>/<key>`; when `false`, use `<bucket>.<host>/<key>`.
    pub path_style: bool,
    /// When `true`, treat the bucket as versioned (`?versionId=` conditional GC deletes).
    pub versioned: bool,
    /// TCP connection timeout.
    pub connect_timeout: Duration,
    /// Socket read/write timeout.
    pub io_timeout: Duration,
    /// Extra attempts after the first for a request that failed transiently (a reset or
    /// dropped connection, HTTP `408`/`429`/`500`/`502`/`503`/`504`, or a `200` carrying a
    /// transient S3 `<Error>`). `0` disables retries. Default [`DEFAULT_S3_MAX_RETRIES`].
    pub max_retries: u32,
    /// Backoff before retry `n` (counted from 0) is drawn uniformly from
    /// `[0, min(retry_base_delay * 2^n, retry_max_delay)]` (full jitter). Zero, with no
    /// `Retry-After` from the server, retries at once. Default [`DEFAULT_S3_RETRY_BASE_DELAY`].
    pub retry_base_delay: Duration,
    /// Upper bound on any single backoff, including one asked for by `Retry-After`.
    /// Default [`DEFAULT_S3_RETRY_MAX_DELAY`].
    pub retry_max_delay: Duration,
}

/// Default [`S3Config::max_retries`]: up to six attempts per S3 request.
pub const DEFAULT_S3_MAX_RETRIES: u32 = 5;
/// Default [`S3Config::retry_base_delay`].
pub const DEFAULT_S3_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);
/// Default [`S3Config::retry_max_delay`].
pub const DEFAULT_S3_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("path_style", &self.path_style)
            .field("versioned", &self.versioned)
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay", &self.retry_base_delay)
            .field("retry_max_delay", &self.retry_max_delay)
            .finish()
    }
}

impl S3Config {
    /// Construct a path-style `S3Config` with sensible default timeouts (5s connect, 30s I/O).
    pub fn new(
        endpoint: impl Into<String>,
        region: impl Into<String>,
        bucket: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            region: region.into(),
            bucket: bucket.into(),
            prefix: None,
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
            path_style: true,
            versioned: true,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            max_retries: DEFAULT_S3_MAX_RETRIES,
            retry_base_delay: DEFAULT_S3_RETRY_BASE_DELAY,
            retry_max_delay: DEFAULT_S3_RETRY_MAX_DELAY,
        }
    }

    /// Set [`S3Config::max_retries`] (`0` disables retries).
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Set [`S3Config::retry_base_delay`].
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Set [`S3Config::retry_max_delay`].
    pub fn with_retry_max_delay(mut self, delay: Duration) -> Self {
        self.retry_max_delay = delay;
        self
    }

    /// AWS S3 in `region` at the regional endpoint `https://s3.<region>.amazonaws.com`,
    /// virtual-hosted-style (`<bucket>.s3.<region>.amazonaws.com`), falling back to path-style
    /// for bucket names containing `.` (which the `*.s3.<region>.amazonaws.com` TLS wildcard
    /// certificate does not cover). Needs an HTTPS [`HttpTransport`] such as
    /// [`crate::RustlsHttpTransport`].
    pub fn aws(
        region: impl Into<String>,
        bucket: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        let region = region.into();
        let bucket = bucket.into();
        let mut cfg = Self::new(
            format!("https://s3.{region}.amazonaws.com"),
            region,
            bucket,
            access_key_id,
            secret_access_key,
        );
        cfg.path_style = cfg.bucket.contains('.');
        cfg
    }

    fn credentials(&self) -> S3Credentials {
        S3Credentials {
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
            session_token: self.session_token.clone(),
        }
    }
}

/// Entry returned by [`S3Store::list_versions`] for versioned buckets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectVersion {
    /// Content-addressed [`BlobId`] parsed from the S3 key.
    pub id: BlobId,
    /// Size, write timestamp, and `version_id` for this specific object version.
    pub meta: BlobMeta,
    /// Whether S3 reports this version as the current latest version.
    pub is_latest: bool,
}

/// Response returned by [`S3Store::head_with_headers`], pairing [`BlobMeta`] with raw
/// lowercase HTTP response headers (e.g. `x-amz-expiration`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeadObjectResponse {
    pub meta: BlobMeta,
    pub headers: Vec<(String, String)>,
}

impl HeadObjectResponse {
    /// Look up the first response header matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Summary statistics returned by streaming paginated S3 listings
/// ([`S3Store::list_objects_v2_paginated`], [`S3Store::list_versions_paginated`]).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ListPageStats {
    /// Total HTTP listing pages fetched.
    pub pages: usize,
    /// Total object or `<Version>` records enumerated across all pages.
    pub objects: usize,
    /// Total `<DeleteMarker>` records enumerated across all pages (`0` for `ListObjectsV2`).
    pub delete_markers: usize,
    /// Total raw response XML bytes received across all pages.
    pub xml_bytes: u64,
}

/// Maximum keys per `DeleteObjects` request (AWS limit).
pub const DELETE_OBJECTS_MAX: usize = 1000;

/// Default S3 lifecycle rule ID for [`VersionedGcLifecycleConfig`].
pub const DEFAULT_VERSIONED_GC_LIFECYCLE_RULE_ID: &str = "rvisor-versioned-gc-cleanup";

const MAX_LIFECYCLE_RULE_ID_CHARS: usize = 255;

/// Configuration for the S3 bucket lifecycle rule that cleans up noncurrent object versions
/// and expired delete markers produced by versioned-bucket GC.
///
/// S3 rejects a single `<Rule>` that combines `<Expiration><Days>...</Days></Expiration>` with
/// `<ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker>`. This helper emits only
/// `<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>`
/// (when [`Self::expire_delete_markers`] is `true`) alongside
/// `<NoncurrentVersionExpiration><NoncurrentDays>...</NoncurrentDays></NoncurrentVersionExpiration>`,
/// scoped strictly to the store's configured key prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionedGcLifecycleConfig {
    /// S3 lifecycle rule identifier (non-empty, at most 255 characters).
    pub rule_id: String,
    /// Number of days after becoming noncurrent before old object versions expire (`>= 1`).
    pub noncurrent_days: u32,
    /// Optional S3 `NewerNoncurrentVersions` cap (`Some(0)` is rejected as invalid).
    pub newer_noncurrent_versions: Option<u32>,
    /// When `true`, emits `<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>`.
    pub expire_delete_markers: bool,
}

impl Default for VersionedGcLifecycleConfig {
    fn default() -> Self {
        Self {
            rule_id: DEFAULT_VERSIONED_GC_LIFECYCLE_RULE_ID.to_owned(),
            noncurrent_days: 1,
            newer_noncurrent_versions: None,
            expire_delete_markers: true,
        }
    }
}

impl VersionedGcLifecycleConfig {
    /// Create a [`VersionedGcLifecycleConfig`] with default settings (`noncurrent_days = 1`,
    /// `expire_delete_markers = true`, `newer_noncurrent_versions = None`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the S3 lifecycle rule `<ID>`.
    pub fn with_rule_id(mut self, rule_id: impl Into<String>) -> Self {
        self.rule_id = rule_id.into();
        self
    }

    /// Set `<NoncurrentDays>` (must be `>= 1`).
    pub fn with_noncurrent_days(mut self, noncurrent_days: u32) -> Self {
        self.noncurrent_days = noncurrent_days;
        self
    }

    /// Set optional `<NewerNoncurrentVersions>` (if `Some(n)`, `n` must be `>= 1`).
    pub fn with_newer_noncurrent_versions(mut self, count: Option<u32>) -> Self {
        self.newer_noncurrent_versions = count;
        self
    }

    /// Set whether to emit `<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>`.
    pub fn with_expire_delete_markers(mut self, expire_delete_markers: bool) -> Self {
        self.expire_delete_markers = expire_delete_markers;
        self
    }

    /// Validate all configuration invariants before generating lifecycle XML.
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.rule_id.is_empty() {
            return Err(BlobError::InvalidConfig(
                "versioned GC lifecycle rule_id must not be empty".into(),
            ));
        }
        if self.rule_id.chars().count() > MAX_LIFECYCLE_RULE_ID_CHARS {
            return Err(BlobError::InvalidConfig(format!(
                "versioned GC lifecycle rule_id exceeds {MAX_LIFECYCLE_RULE_ID_CHARS} characters"
            )));
        }
        if self.noncurrent_days == 0 {
            return Err(BlobError::InvalidConfig(
                "versioned GC lifecycle noncurrent_days must be >= 1".into(),
            ));
        }
        if self.newer_noncurrent_versions == Some(0) {
            return Err(BlobError::InvalidConfig(
                "versioned GC lifecycle newer_noncurrent_versions must be >= 1 when set".into(),
            ));
        }
        Ok(())
    }
}

/// Build an S3 `LifecycleConfiguration` XML document for versioned-GC noncurrent version
/// expiration and expired delete-marker cleanup scoped to `prefix`.
///
/// Validates `cfg` and XML-escapes both `cfg.rule_id` and `prefix`.
pub fn build_versioned_gc_lifecycle_xml(
    prefix: &str,
    cfg: &VersionedGcLifecycleConfig,
) -> Result<String, BlobError> {
    cfg.validate()?;
    let escaped_id = xml_escape(&cfg.rule_id);
    let escaped_prefix = xml_escape(prefix);

    let mut xml = String::with_capacity(320 + escaped_id.len() + escaped_prefix.len());
    xml.push_str(
        "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Rule><ID>",
    );
    xml.push_str(&escaped_id);
    xml.push_str("</ID><Filter><Prefix>");
    xml.push_str(&escaped_prefix);
    xml.push_str("</Prefix></Filter><Status>Enabled</Status>");
    if cfg.expire_delete_markers {
        xml.push_str(
            "<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>",
        );
    }
    xml.push_str("<NoncurrentVersionExpiration><NoncurrentDays>");
    xml.push_str(&cfg.noncurrent_days.to_string());
    xml.push_str("</NoncurrentDays>");
    if let Some(newer) = cfg.newer_noncurrent_versions {
        xml.push_str("<NewerNoncurrentVersions>");
        xml.push_str(&newer.to_string());
        xml.push_str("</NewerNoncurrentVersions>");
    }
    xml.push_str("</NoncurrentVersionExpiration></Rule></LifecycleConfiguration>");
    Ok(xml)
}

/// S3 API operation issued by [`S3Store`], for per-API request accounting.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum S3Api {
    PutObject,
    CopyObject,
    GetObject,
    HeadObject,
    DeleteObject,
    DeleteObjects,
    ListObjectsV2,
    ListObjectVersions,
    PutBucketLifecycle,
    GetBucketLifecycle,
    PutBucketVersioning,
    CreateBucket,
}

impl S3Api {
    /// Every variant, in declaration order.
    pub const ALL: [S3Api; 12] = [
        S3Api::PutObject,
        S3Api::CopyObject,
        S3Api::GetObject,
        S3Api::HeadObject,
        S3Api::DeleteObject,
        S3Api::DeleteObjects,
        S3Api::ListObjectsV2,
        S3Api::ListObjectVersions,
        S3Api::PutBucketLifecycle,
        S3Api::GetBucketLifecycle,
        S3Api::PutBucketVersioning,
        S3Api::CreateBucket,
    ];

    /// AWS API name (e.g. `"ListObjectsV2"`).
    pub fn name(self) -> &'static str {
        match self {
            S3Api::PutObject => "PutObject",
            S3Api::CopyObject => "CopyObject",
            S3Api::GetObject => "GetObject",
            S3Api::HeadObject => "HeadObject",
            S3Api::DeleteObject => "DeleteObject",
            S3Api::DeleteObjects => "DeleteObjects",
            S3Api::ListObjectsV2 => "ListObjectsV2",
            S3Api::ListObjectVersions => "ListObjectVersions",
            S3Api::PutBucketLifecycle => "PutBucketLifecycle",
            S3Api::GetBucketLifecycle => "GetBucketLifecycle",
            S3Api::PutBucketVersioning => "PutBucketVersioning",
            S3Api::CreateBucket => "CreateBucket",
        }
    }

    fn method(self) -> &'static str {
        match self {
            S3Api::GetObject
            | S3Api::ListObjectsV2
            | S3Api::ListObjectVersions
            | S3Api::GetBucketLifecycle => "GET",
            S3Api::HeadObject => "HEAD",
            S3Api::DeleteObject => "DELETE",
            S3Api::DeleteObjects => "POST",
            S3Api::PutObject
            | S3Api::CopyObject
            | S3Api::PutBucketLifecycle
            | S3Api::PutBucketVersioning
            | S3Api::CreateBucket => "PUT",
        }
    }
}

/// Lock-free per-[`S3Api`] count of requests sent, shareable across [`S3Store`]s.
///
/// Every attempt that goes to the transport counts, retries included, so the per-API counts
/// are what went on the wire (and what S3 bills); [`S3RequestCounts::retries`] says how many
/// of them were retries.
#[derive(Debug, Default)]
pub struct S3RequestCounter {
    counts: [AtomicU64; S3Api::ALL.len()],
    retries: AtomicU64,
}

impl S3RequestCounter {
    fn record(&self, api: S3Api) {
        self.counts[api as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn record_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    /// Current counts.
    pub fn snapshot(&self) -> S3RequestCounts {
        S3RequestCounts {
            counts: self.counts.each_ref().map(|c| c.load(Ordering::Relaxed)),
            retries: self.retries.load(Ordering::Relaxed),
        }
    }
}

/// Point-in-time copy of an [`S3RequestCounter`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct S3RequestCounts {
    counts: [u64; S3Api::ALL.len()],
    retries: u64,
}

impl S3RequestCounts {
    /// Requests sent for `api`, retries included.
    pub fn get(&self, api: S3Api) -> u64 {
        self.counts[api as usize]
    }

    /// Requests sent across every API, retries included.
    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// How many of the requests sent were retries of a transiently failed attempt.
    pub fn retries(&self) -> u64 {
        self.retries
    }

    /// Requests sent since the `earlier` snapshot.
    pub fn since(&self, earlier: &S3RequestCounts) -> S3RequestCounts {
        S3RequestCounts {
            counts: std::array::from_fn(|i| self.counts[i].saturating_sub(earlier.counts[i])),
            retries: self.retries.saturating_sub(earlier.retries),
        }
    }
}

impl std::ops::Add for S3RequestCounts {
    type Output = S3RequestCounts;

    fn add(self, other: S3RequestCounts) -> S3RequestCounts {
        S3RequestCounts {
            counts: std::array::from_fn(|i| self.counts[i] + other.counts[i]),
            retries: self.retries + other.retries,
        }
    }
}

/// S3-compatible [`BlobStore`] using AWS SigV4 signing and a pluggable [`HttpTransport`].
pub struct S3Store {
    config: S3Config,
    endpoint: ParsedEndpoint,
    normalized_prefix: String,
    transport: Arc<dyn HttpTransport>,
    requests: Arc<S3RequestCounter>,
}

impl fmt::Debug for S3Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Store")
            .field("config", &self.config)
            .field("normalized_prefix", &self.normalized_prefix)
            .finish()
    }
}

impl S3Store {
    /// Construct an [`S3Store`] backed by [`PlainHttpTransport`].
    pub fn new(config: S3Config) -> Result<Self, BlobError> {
        let transport = Arc::new(PlainHttpTransport::new(
            config.connect_timeout,
            config.io_timeout,
        ));
        Self::with_transport(config, transport)
    }

    /// Construct an [`S3Store`] with a custom [`HttpTransport`] (e.g. TLS or mock transport).
    pub fn with_transport(
        config: S3Config,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, BlobError> {
        validate_bucket_name(&config.bucket)?;
        if config.region.is_empty() {
            return Err(BlobError::InvalidConfig(
                "S3Config region must not be empty".into(),
            ));
        }
        let endpoint = ParsedEndpoint::parse(&config.endpoint)?;
        let normalized_prefix = match &config.prefix {
            Some(p) if !p.trim_matches('/').is_empty() => {
                format!("{}/", p.trim_matches('/'))
            }
            _ => String::new(),
        };
        Ok(Self {
            config,
            endpoint,
            normalized_prefix,
            transport,
            requests: Arc::default(),
        })
    }

    /// Count this store's requests in `counter` (e.g. one counter shared by several stores).
    pub fn with_request_counter(mut self, counter: Arc<S3RequestCounter>) -> Self {
        self.requests = counter;
        self
    }

    /// Per-API count of the requests this store has sent.
    pub fn request_counter(&self) -> &Arc<S3RequestCounter> {
        &self.requests
    }

    /// Return the store's configuration.
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Return the normalized key prefix (`""` or `"<prefix>/"`).
    pub fn prefix(&self) -> &str {
        &self.normalized_prefix
    }

    /// Create the configured bucket via `PUT /<bucket>`.
    ///
    /// Treats HTTP `200`, `201`, `204`, and `409` with S3 error code `BucketAlreadyOwnedByYou`
    /// as idempotent success.
    pub fn create_bucket(&self) -> Result<(), BlobError> {
        let resp = self.send_signed(S3Api::CreateBucket, "", &[], &[], Vec::new())?;
        if matches!(resp.status, 200 | 201 | 204) {
            return Ok(());
        }
        if resp.status == 409 {
            let xml = String::from_utf8_lossy(&resp.body);
            if parse_xml_tag(&xml, "Code").as_deref() == Some("BucketAlreadyOwnedByYou") {
                return Ok(());
            }
        }
        Err(http_status_err(&resp))
    }

    /// Enable or suspend bucket versioning via `PUT /<bucket>?versioning`.
    pub fn put_bucket_versioning(&self, enabled: bool) -> Result<(), BlobError> {
        let status = if enabled { "Enabled" } else { "Suspended" };
        let xml = format!(
            "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Status>{status}</Status></VersioningConfiguration>"
        );
        let query = vec![("versioning".into(), String::new())];
        let headers = vec![("content-type".into(), "application/xml".into())];
        let resp = self.send_signed(
            S3Api::PutBucketVersioning,
            "",
            &query,
            &headers,
            xml.into_bytes(),
        )?;
        if matches!(resp.status, 200 | 204) {
            Ok(())
        } else {
            Err(http_status_err(&resp))
        }
    }

    /// Install a bucket lifecycle XML configuration via `PUT /<bucket>?lifecycle`.
    ///
    /// Includes both SigV4 `x-amz-content-sha256` and RFC 1321 `Content-MD5` headers as
    /// required by AWS S3 and S3-compatible servers.
    pub fn put_bucket_lifecycle(&self, xml: &str) -> Result<(), BlobError> {
        let content_md5 = rvisor_common::base64::encode_std(&md5(xml.as_bytes()));
        let query = vec![("lifecycle".into(), String::new())];
        let headers = vec![
            ("content-type".into(), "application/xml".into()),
            ("content-md5".into(), content_md5),
        ];
        let resp = self.send_signed(
            S3Api::PutBucketLifecycle,
            "",
            &query,
            &headers,
            xml.as_bytes().to_vec(),
        )?;
        if matches!(resp.status, 200 | 204) {
            Ok(())
        } else {
            Err(http_status_err(&resp))
        }
    }

    /// Install a versioned-GC bucket lifecycle rule scoped strictly to this store's configured
    /// key prefix via `PUT /<bucket>?lifecycle`.
    ///
    /// Builds the XML with [`build_versioned_gc_lifecycle_xml`] using `self.prefix()` and
    /// submits it through [`Self::put_bucket_lifecycle`] (with SigV4 signing and `Content-MD5`).
    pub fn install_versioned_gc_lifecycle(
        &self,
        cfg: &VersionedGcLifecycleConfig,
    ) -> Result<(), BlobError> {
        let xml = build_versioned_gc_lifecycle_xml(&self.normalized_prefix, cfg)?;
        self.put_bucket_lifecycle(&xml)
    }

    /// Retrieve the bucket's lifecycle XML configuration via `GET /<bucket>?lifecycle`.
    ///
    /// Returns `Ok(None)` when the server responds with `404 NoSuchLifecycleConfiguration`
    /// (and propagates `404 NoSuchBucket` or other errors).
    pub fn get_bucket_lifecycle(&self) -> Result<Option<String>, BlobError> {
        let query = vec![("lifecycle".into(), String::new())];
        let resp = self.send_signed(S3Api::GetBucketLifecycle, "", &query, &[], Vec::new())?;
        match resp.status {
            200 => {
                let xml = String::from_utf8(resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!("BucketLifecycle XML is not UTF-8: {e}"))
                })?;
                Ok(Some(xml))
            }
            404 => {
                let xml = String::from_utf8_lossy(&resp.body);
                if parse_xml_tag(&xml, "Code").as_deref() == Some("NoSuchBucket") {
                    Err(http_status_err(&resp))
                } else {
                    Ok(None)
                }
            }
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Perform a server-side S3 `CopyObject` (`PUT /<dst_bucket>/<dst_key>` with
    /// `x-amz-copy-source: /<src_bucket>/<src_key>` and an empty HTTP request body).
    ///
    /// Zero object payload bytes traverse the client. Because S3 `<CopyObjectResult>` XML
    /// does not report object byte length, [`BlobMeta::size`] is set to `0` unless the caller
    /// already knows the size from `list`/`head`.
    pub fn copy_object(
        &self,
        src_bucket: &str,
        src_key: &str,
        dst_id: &BlobId,
    ) -> Result<BlobMeta, BlobError> {
        validate_bucket_name(src_bucket)?;
        let dst_key = self.object_key(dst_id)?;
        let copy_source = format!(
            "/{}/{}",
            uri_encode(src_bucket, true),
            uri_encode(src_key.trim_start_matches('/'), false)
        );
        let resp = self.send_signed(
            S3Api::CopyObject,
            &dst_key,
            &[],
            &[("x-amz-copy-source".into(), copy_source)],
            Vec::new(),
        )?;
        match resp.status {
            200 => {
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!("CopyObject XML is not UTF-8: {e}"))
                })?;
                if let Some(err_block) = iter_xml_blocks(xml, "Error").into_iter().next() {
                    return match parse_xml_tag(err_block, "Code").as_deref() {
                        Some("NoSuchKey" | "NoSuchVersion") => Err(BlobError::NotFound(*dst_id)),
                        _ => Err(http_status_err(&resp)),
                    };
                }
                let Some(result_block) =
                    iter_xml_blocks(xml, "CopyObjectResult").into_iter().next()
                else {
                    return Err(BlobError::InvalidFormat(
                        "CopyObject HTTP 200 response missing <CopyObjectResult> element".into(),
                    ));
                };
                let last_written_unix_ms = parse_xml_tag(result_block, "LastModified")
                    .and_then(|s| parse_iso8601_utc_ms(&s))
                    .or_else(|| resp.header("last-modified").and_then(parse_http_date_ms))
                    .or_else(|| resp.header("date").and_then(parse_http_date_ms))
                    .unwrap_or_else(now_unix_ms);

                let header_vid = resp
                    .header("x-amz-version-id")
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && *v != "null")
                    .map(str::to_owned);
                let xml_etag = parse_xml_tag(result_block, "ETag")
                    .map(|e| normalize_etag(&e))
                    .filter(|e| !e.is_empty());
                let header_etag = resp
                    .header("etag")
                    .map(normalize_etag)
                    .filter(|e| !e.is_empty());

                let version_id = if self.config.versioned {
                    header_vid.or(xml_etag).or(header_etag)
                } else {
                    xml_etag.or(header_etag)
                };

                Ok(BlobMeta {
                    size: 0,
                    last_written_unix_ms,
                    version_id,
                })
            }
            404 => {
                let xml = String::from_utf8_lossy(&resp.body);
                if parse_xml_tag(&xml, "Code").as_deref() == Some("NoSuchBucket") {
                    Err(http_status_err(&resp))
                } else {
                    Err(BlobError::NotFound(*dst_id))
                }
            }
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Perform a server-side S3 `CopyObject` of `id` from `src` into `self` with zero
    /// client-side payload transfer.
    pub fn copy_blob_from(&self, src: &S3Store, id: &BlobId) -> Result<BlobMeta, BlobError> {
        let src_key = src.object_key(id)?;
        self.copy_object(&src.config.bucket, &src_key, id)
    }

    /// Issue `HEAD` for `id`, returning both [`BlobMeta`] and the raw lowercase HTTP response
    /// headers (useful for inspecting S3 headers such as `x-amz-expiration`).
    pub fn head_with_headers(&self, id: &BlobId) -> Result<Option<HeadObjectResponse>, BlobError> {
        let key = self.object_key(id)?;
        let resp = self.send_signed(S3Api::HeadObject, &key, &[], &[], Vec::new())?;
        match resp.status {
            200 => {
                let size = resp
                    .header("content-length")
                    .ok_or_else(|| {
                        BlobError::InvalidFormat("HEAD response missing Content-Length".into())
                    })?
                    .parse::<u64>()
                    .map_err(|e| {
                        BlobError::InvalidFormat(format!("invalid HEAD Content-Length: {e}"))
                    })?;
                let last_written_unix_ms = resp
                    .header("last-modified")
                    .and_then(parse_http_date_ms)
                    .or_else(|| resp.header("date").and_then(parse_http_date_ms))
                    .unwrap_or(0);
                let version_id = self.extract_version_id(&resp);
                Ok(Some(HeadObjectResponse {
                    meta: BlobMeta {
                        size,
                        last_written_unix_ms,
                        version_id,
                    },
                    headers: resp.headers,
                }))
            }
            404 => Ok(None),
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Stream `ListObjectsV2` pages under `prefix` without accumulating every key in memory.
    ///
    /// Invokes `on_page` once per HTTP page with `(raw_key, BlobMeta)` entries and returns
    /// aggregate [`ListPageStats`].
    pub fn list_objects_v2_paginated(
        &self,
        prefix: &str,
        max_keys: Option<usize>,
        mut on_page: impl FnMut(&[(String, BlobMeta)]) -> Result<(), BlobError>,
    ) -> Result<ListPageStats, BlobError> {
        let mut stats = ListPageStats::default();
        let mut continuation_token: Option<String> = None;
        let mut page_entries = Vec::new();

        loop {
            let mut query = vec![
                ("list-type".into(), "2".into()),
                ("prefix".into(), prefix.to_owned()),
            ];
            if let Some(mk) = max_keys {
                query.push(("max-keys".into(), mk.max(1).to_string()));
            }
            if let Some(tok) = &continuation_token {
                query.push(("continuation-token".into(), tok.clone()));
            }

            let resp = self.send_signed(S3Api::ListObjectsV2, "", &query, &[], Vec::new())?;
            if resp.status != 200 {
                return Err(http_status_err(&resp));
            }
            stats.pages += 1;
            stats.xml_bytes = stats.xml_bytes.saturating_add(resp.body.len() as u64);

            let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                BlobError::InvalidFormat(format!("ListObjectsV2 XML is not UTF-8: {e}"))
            })?;

            page_entries.clear();
            for block in iter_xml_blocks(xml, "Contents") {
                let Some(raw_key) = parse_xml_tag(block, "Key") else {
                    continue;
                };
                let size = parse_xml_tag(block, "Size")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let last_written_unix_ms = parse_xml_tag(block, "LastModified")
                    .and_then(|s| parse_iso8601_utc_ms(&s))
                    .unwrap_or(0);
                let version_id = parse_xml_tag(block, "ETag")
                    .map(|e| normalize_etag(&e))
                    .filter(|e| !e.is_empty());
                page_entries.push((
                    raw_key,
                    BlobMeta {
                        size,
                        last_written_unix_ms,
                        version_id,
                    },
                ));
            }
            stats.objects += page_entries.len();
            on_page(&page_entries)?;

            let truncated =
                parse_xml_tag(xml, "IsTruncated").is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if !truncated {
                break;
            }
            let Some(next_token) =
                parse_xml_tag(xml, "NextContinuationToken").filter(|s| !s.is_empty())
            else {
                break;
            };
            if continuation_token.as_deref() == Some(next_token.as_str()) {
                return Err(BlobError::InvalidFormat(format!(
                    "ListObjectsV2 server repeated NextContinuationToken {next_token:?} with IsTruncated=true"
                )));
            }
            continuation_token = Some(next_token);
        }

        Ok(stats)
    }

    /// Stream `ListObjectVersions` pages under `prefix` without accumulating every version in
    /// memory.
    ///
    /// Invokes `on_page(versions, delete_marker_count)` once per HTTP page where each version
    /// entry is `(raw_key, BlobMeta, is_latest)`, and returns aggregate [`ListPageStats`].
    pub fn list_versions_paginated(
        &self,
        prefix: &str,
        max_keys: Option<usize>,
        mut on_page: impl FnMut(&[(String, BlobMeta, bool)], usize) -> Result<(), BlobError>,
    ) -> Result<ListPageStats, BlobError> {
        let mut stats = ListPageStats::default();
        let mut key_marker: Option<String> = None;
        let mut version_id_marker: Option<String> = None;
        let mut page_entries = Vec::new();

        loop {
            let mut query = vec![
                ("versions".into(), String::new()),
                ("prefix".into(), prefix.to_owned()),
            ];
            if let Some(mk) = max_keys {
                query.push(("max-keys".into(), mk.max(1).to_string()));
            }
            if let Some(km) = &key_marker {
                query.push(("key-marker".into(), km.clone()));
            }
            if let Some(vm) = &version_id_marker {
                query.push(("version-id-marker".into(), vm.clone()));
            }

            let resp = self.send_signed(S3Api::ListObjectVersions, "", &query, &[], Vec::new())?;
            if resp.status != 200 {
                return Err(http_status_err(&resp));
            }
            stats.pages += 1;
            stats.xml_bytes = stats.xml_bytes.saturating_add(resp.body.len() as u64);

            let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                BlobError::InvalidFormat(format!("ListObjectVersions XML is not UTF-8: {e}"))
            })?;

            page_entries.clear();
            for block in iter_xml_blocks(xml, "Version") {
                let Some(raw_key) = parse_xml_tag(block, "Key") else {
                    continue;
                };
                let size = parse_xml_tag(block, "Size")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let last_written_unix_ms = parse_xml_tag(block, "LastModified")
                    .and_then(|s| parse_iso8601_utc_ms(&s))
                    .unwrap_or(0);
                let version_id = parse_xml_tag(block, "VersionId")
                    .filter(|v| !v.is_empty() && v != "null")
                    .or_else(|| parse_xml_tag(block, "ETag").map(|e| normalize_etag(&e)));
                let is_latest = parse_xml_tag(block, "IsLatest")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                page_entries.push((
                    raw_key,
                    BlobMeta {
                        size,
                        last_written_unix_ms,
                        version_id,
                    },
                    is_latest,
                ));
            }
            let dm_count = iter_xml_blocks(xml, "DeleteMarker").len();
            stats.objects += page_entries.len();
            stats.delete_markers += dm_count;
            on_page(&page_entries, dm_count)?;

            let truncated =
                parse_xml_tag(xml, "IsTruncated").is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if !truncated {
                break;
            }
            let next_key_marker = parse_xml_tag(xml, "NextKeyMarker").filter(|s| !s.is_empty());
            let next_version_id_marker =
                parse_xml_tag(xml, "NextVersionIdMarker").filter(|s| !s.is_empty());
            if next_key_marker.is_none() {
                break;
            }
            if next_key_marker == key_marker && next_version_id_marker == version_id_marker {
                return Err(BlobError::InvalidFormat(format!(
                    "ListObjectVersions server repeated markers ({next_key_marker:?}, {next_version_id_marker:?}) with IsTruncated=true"
                )));
            }
            key_marker = next_key_marker;
            version_id_marker = next_version_id_marker;
        }

        Ok(stats)
    }

    /// Compute the full S3 object key (`<prefix><d|i>/<64-hex>`) for `id`.
    pub fn object_key(&self, id: &BlobId) -> Result<String, BlobError> {
        let rel = format_key(id)?;
        Ok(format!("{}{rel}", self.normalized_prefix))
    }

    /// Compute the full S3 sidecar key (`<prefix>lm/<class>-<64-hex>.lm`) for `id`.
    pub fn leaf_manifest_key(&self, id: &BlobId) -> Result<String, BlobError> {
        let _alg = id.tag.algorithm()?;
        Ok(format!(
            "{}lm/{}-{}.lm",
            self.normalized_prefix,
            id.tag.class().key_prefix(),
            hex_encode(&id.digest)
        ))
    }

    /// Store a cryptographically verified [`LeafManifest`] sidecar at `<prefix>lm/<class>-<hex>.lm`.
    pub fn put_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        manifest.verify_id(id)?;
        let key = self.leaf_manifest_key(id)?;
        let encoded = manifest.encode();
        let resp = self.send_signed(
            S3Api::PutObject,
            &key,
            &[],
            &[("content-type".into(), "application/octet-stream".into())],
            encoded,
        )?;
        if matches!(resp.status, 200 | 201 | 204) {
            Ok(())
        } else {
            Err(http_status_err(&resp))
        }
    }

    /// Fetch and cryptographically verify the [`LeafManifest`] for `id`.
    ///
    /// Reads `<prefix>lm/<class>-<hex>.lm` when present; otherwise falls back to fetching the
    /// blob and deriving the manifest (handling both raw [`DEFAULT_LEAF_SIZE`] blobs and `RVFB`
    /// framed blobs) and verifying it against `id`.
    pub fn get_leaf_manifest(&self, id: &BlobId) -> Result<LeafManifest, BlobError> {
        let _alg = id.tag.algorithm()?;
        let key = self.leaf_manifest_key(id)?;
        let resp = self.send_signed(S3Api::GetObject, &key, &[], &[], Vec::new())?;
        if resp.status == 200 {
            let manifest = LeafManifest::decode(&resp.body)?;
            manifest.verify_id(id)?;
            return Ok(manifest);
        } else if resp.status != 404 {
            return Err(http_status_err(&resp));
        }

        let raw = self.get(id)?;
        let (computed_id, manifest) =
            LeafManifest::compute(id.tag.class(), &raw, DEFAULT_LEAF_SIZE)?;
        if computed_id == *id {
            return Ok(manifest);
        }
        if raw.starts_with(&FRAMED_MAGIC)
            && let Ok(header) = decode_framed_header(&raw)
            && header.manifest.verify_id(id).is_ok()
        {
            return Ok(header.manifest);
        }
        Err(BlobError::BlobIdMismatch {
            expected: *id,
            actual: computed_id,
        })
    }

    /// List all object versions stored in a versioned bucket using `GET /<bucket>?versions`.
    pub fn list_versions(&self, class: Option<BlobClass>) -> Result<Vec<ObjectVersion>, BlobError> {
        let classes: &[BlobClass] = match class {
            Some(BlobClass::Data) => &[BlobClass::Data],
            Some(BlobClass::Index) => &[BlobClass::Index],
            None => &[BlobClass::Data, BlobClass::Index],
        };

        let mut out = Vec::new();
        for &cls in classes {
            let list_prefix = format!("{}{}/", self.normalized_prefix, cls.key_prefix());
            let mut key_marker: Option<String> = None;
            let mut version_id_marker: Option<String> = None;

            loop {
                let mut query = vec![
                    ("versions".into(), String::new()),
                    ("prefix".into(), list_prefix.clone()),
                ];
                if let Some(km) = &key_marker {
                    query.push(("key-marker".into(), km.clone()));
                }
                if let Some(vm) = &version_id_marker {
                    query.push(("version-id-marker".into(), vm.clone()));
                }

                let resp =
                    self.send_signed(S3Api::ListObjectVersions, "", &query, &[], Vec::new())?;
                if resp.status != 200 {
                    return Err(http_status_err(&resp));
                }
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!("ListObjectVersions XML is not UTF-8: {e}"))
                })?;

                for block in iter_xml_blocks(xml, "Version") {
                    let Some(raw_key) = parse_xml_tag(block, "Key") else {
                        continue;
                    };
                    let Some(rel_key) = raw_key.strip_prefix(&self.normalized_prefix) else {
                        continue;
                    };
                    let Ok(id) = parse_key(rel_key) else {
                        continue;
                    };
                    let size = parse_xml_tag(block, "Size")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let last_written_unix_ms = parse_xml_tag(block, "LastModified")
                        .and_then(|s| parse_iso8601_utc_ms(&s))
                        .unwrap_or(0);
                    let version_id = parse_xml_tag(block, "VersionId")
                        .filter(|v| !v.is_empty() && v != "null")
                        .or_else(|| parse_xml_tag(block, "ETag").map(|e| normalize_etag(&e)));
                    let is_latest = parse_xml_tag(block, "IsLatest")
                        .is_some_and(|v| v.eq_ignore_ascii_case("true"));

                    out.push(ObjectVersion {
                        id,
                        meta: BlobMeta {
                            size,
                            last_written_unix_ms,
                            version_id,
                        },
                        is_latest,
                    });
                }

                let truncated = parse_xml_tag(xml, "IsTruncated")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                if !truncated {
                    break;
                }
                let next_key_marker = parse_xml_tag(xml, "NextKeyMarker").filter(|s| !s.is_empty());
                let next_version_id_marker =
                    parse_xml_tag(xml, "NextVersionIdMarker").filter(|s| !s.is_empty());
                if next_key_marker.is_none() {
                    break;
                }
                if next_key_marker == key_marker && next_version_id_marker == version_id_marker {
                    return Err(BlobError::InvalidFormat(format!(
                        "ListObjectVersions server repeated markers ({next_key_marker:?}, {next_version_id_marker:?}) with IsTruncated=true"
                    )));
                }
                key_marker = next_key_marker;
                version_id_marker = next_version_id_marker;
            }
        }

        out.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| a.meta.version_id.cmp(&b.meta.version_id))
        });
        Ok(out)
    }

    /// Batch-delete `(key, version_id)` objects with `DeleteObjects` (`POST /?delete`, quiet
    /// mode, `Content-MD5`), at most 1000 per request. Keys are relative to the store prefix,
    /// as in [`BlobStore::put`]; a key with an empty, `.` or `..` segment is refused before
    /// anything is sent. A `Some(version_id)` removes that exact version (or delete marker)
    /// permanently. Fails if S3 reports any per-key error.
    pub fn delete_objects(&self, objects: &[(String, Option<String>)]) -> Result<(), BlobError> {
        let full = objects
            .iter()
            .map(|(k, v)| Ok((self.scoped_key(k)?, v.clone())))
            .collect::<Result<Vec<_>, BlobError>>()?;
        self.delete_full_keys(&full)
    }

    fn scoped_key(&self, relative: &str) -> Result<String, BlobError> {
        let full = format!("{}{relative}", self.normalized_prefix);
        validate_key_within_prefix(&self.normalized_prefix, &full)?;
        Ok(full)
    }

    fn delete_full_keys(&self, objects: &[(String, Option<String>)]) -> Result<(), BlobError> {
        for batch in objects.chunks(DELETE_OBJECTS_MAX) {
            let mut xml = String::from(
                "<Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Quiet>true</Quiet>",
            );
            for (key, version_id) in batch {
                xml.push_str("<Object><Key>");
                xml.push_str(&xml_escape(key));
                xml.push_str("</Key>");
                if let Some(v) = version_id {
                    xml.push_str("<VersionId>");
                    xml.push_str(&xml_escape(v));
                    xml.push_str("</VersionId>");
                }
                xml.push_str("</Object>");
            }
            xml.push_str("</Delete>");
            let headers = vec![
                ("content-type".into(), "application/xml".into()),
                (
                    "content-md5".into(),
                    rvisor_common::base64::encode_std(&md5(xml.as_bytes())),
                ),
            ];
            let query = vec![("delete".into(), String::new())];
            let resp =
                self.send_signed(S3Api::DeleteObjects, "", &query, &headers, xml.into_bytes())?;
            if resp.status != 200 {
                return Err(http_status_err(&resp));
            }
            let body = String::from_utf8_lossy(&resp.body);
            let errors = iter_xml_blocks(&body, "Error");
            if let Some(first) = errors.first() {
                return Err(BlobError::HttpStatus {
                    status: resp.status,
                    message: format!(
                        "DeleteObjects failed for {} of {} objects ({})",
                        errors.len(),
                        batch.len(),
                        parse_xml_tag(first, "Code").unwrap_or_default()
                    ),
                });
            }
        }
        Ok(())
    }

    /// Permanently delete every object version and delete marker under `prefix`, which is
    /// relative to the store prefix (`""` purges the whole store prefix). `prefix` is a plain
    /// string prefix: `"x1"` also matches `x10/...`, so end it in `/` to purge one directory
    /// (the match never leaves the store prefix). A store without a
    /// prefix is refused, so a purge can never reach outside a configured prefix. Lists via
    /// `ListObjectVersions` even on an unversioned bucket (versions there are `null`), so a
    /// bucket that turns out to be versioned is still emptied. Lists one page of up to 1000,
    /// `DeleteObjects` it, repeats until empty; returns how many entries were deleted.
    pub fn purge_prefix(&self, prefix: &str) -> Result<u64, BlobError> {
        if self.normalized_prefix.is_empty() {
            return Err(BlobError::InvalidConfig(
                "purge_prefix needs a store with a key prefix".into(),
            ));
        }
        if !prefix.is_empty() {
            self.scoped_key(prefix.strip_suffix('/').unwrap_or(prefix))?;
        }
        let full_prefix = format!("{}{prefix}", self.normalized_prefix);
        let mut purged = 0u64;
        let mut previous_first: Option<(String, Option<String>)> = None;
        loop {
            let batch = self.first_versions_page(&full_prefix)?;
            let Some(first) = batch.first() else {
                return Ok(purged);
            };
            if previous_first.as_ref() == Some(first) {
                return Err(BlobError::InvalidFormat(
                    "purge_prefix: listing did not shrink after DeleteObjects".into(),
                ));
            }
            previous_first = Some(first.clone());
            if batch.iter().any(|(key, _)| !key.starts_with(&full_prefix)) {
                return Err(BlobError::InvalidFormat(
                    "purge_prefix: listing returned a key outside the prefix".into(),
                ));
            }
            self.delete_full_keys(&batch)?;
            purged += batch.len() as u64;
        }
    }

    fn first_versions_page(
        &self,
        full_prefix: &str,
    ) -> Result<Vec<(String, Option<String>)>, BlobError> {
        let query = vec![
            ("versions".into(), String::new()),
            ("prefix".into(), full_prefix.to_owned()),
            ("max-keys".into(), DELETE_OBJECTS_MAX.to_string()),
        ];
        let resp = self.send_signed(S3Api::ListObjectVersions, "", &query, &[], Vec::new())?;
        if resp.status != 200 {
            return Err(http_status_err(&resp));
        }
        let xml = String::from_utf8_lossy(&resp.body);
        let mut out = Vec::new();
        for tag in ["Version", "DeleteMarker"] {
            for block in iter_xml_blocks(&xml, tag) {
                if let Some(key) = parse_xml_tag(block, "Key") {
                    out.push((key, parse_xml_tag(block, "VersionId")));
                }
            }
        }
        Ok(out)
    }

    /// Sign and send one S3 request, retrying transient failures (see [`S3Config::max_retries`]).
    fn send_signed(
        &self,
        api: S3Api,
        key: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<HttpResponse, BlobError> {
        self.send_signed_attempts(api, key, query, extra_headers, body)
            .0
    }

    /// [`Self::send_signed`], also returning how many attempts went to the transport.
    ///
    /// # What is retried
    ///
    /// - Transport errors that mean the connection died under the request
    ///   ([`is_transient_io`]): reset, aborted, broken pipe, unexpected EOF, not connected,
    ///   interrupted. Not `ConnectionRefused` (nothing listening: fail fast), and not
    ///   `TimedOut`/`WouldBlock` (the I/O timeout already spent its whole budget once).
    /// - HTTP `408`, `429`, `500`, `502`, `503`, `504`.
    /// - HTTP `200` to `CopyObject` or `DeleteObjects` whose root element is an `<Error>` with
    ///   a transient `<Code>` ([`TRANSIENT_S3_ERROR_CODES`]): S3 sends the status line of
    ///   a long copy before it knows the outcome, so `InternalError` can arrive under `200`.
    ///
    /// Every other status (`400`, `403`, `404`, `409`, `412`, `416`, ...) and every other error
    /// is returned at once. Once attempts run out the last response or error is returned
    /// unchanged, so callers map it exactly as they would a single attempt.
    ///
    /// Each attempt is signed afresh (new `x-amz-date`), so a long backoff can never send an
    /// expired signature.
    ///
    /// # Why every caller may be retried
    ///
    /// A retry is only dangerous where an attempt that S3 *did* apply (its response was lost)
    /// followed by a second application gives a different end state or a different answer.
    /// Audit of every caller:
    ///
    /// - `GetObject` (`get`, `get_range`, `get_leaf_manifest`), `HeadObject`, `ListObjectsV2`,
    ///   `ListObjectVersions` (`list*`, `purge_prefix`), `GetBucketLifecycle`: read-only.
    /// - `PutObject` (`put`, `put_leaf_manifest`): keys are content addresses, so a repeat
    ///   writes identical bytes. On a versioned bucket it leaves one extra noncurrent version
    ///   with the same bytes, exactly as a dedupe re-put of the same blob already does; the
    ///   returned `version_id` is the current one.
    /// - `CopyObject`: overwrites the content-addressed destination with the same source; same
    ///   extra-version note as `PutObject`. A source deleted between attempts yields
    ///   `NoSuchKey`, which is not retried.
    /// - `DeleteObject` without `versionId`: deleting an absent key is `204`; on a versioned
    ///   bucket a repeat adds a second delete marker, which changes nothing readable.
    /// - `DeleteObject?versionId=`: removes only that version, so a repeat can never remove
    ///   anything else. The *answer* can change (the version is already gone on the repeat);
    ///   [`BlobStore::delete`] resolves that using the attempt count returned here.
    /// - `DeleteObjects`: per-version deletes are idempotent and absent keys are reported as
    ///   deleted; key-only entries on a versioned bucket may gain a second delete marker.
    /// - `CreateBucket`: a repeat answers `409 BucketAlreadyOwnedByYou` (or `200` in
    ///   `us-east-1`), both already treated as success. `PutBucketVersioning` and
    ///   `PutBucketLifecycle` replace a whole configuration with the same document.
    fn send_signed_attempts(
        &self,
        api: S3Api,
        key: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        mut body: Vec<u8>,
    ) -> (Result<HttpResponse, BlobError>, u32) {
        let creds = self.config.credentials();
        let max_retries = self.config.max_retries;
        let mut attempt: u32 = 0;
        loop {
            let last = attempt >= max_retries;
            // The transport consumes the request, so keep a copy only while a retry may follow
            // (cloning an empty body does not allocate).
            let attempt_body = if last {
                std::mem::take(&mut body)
            } else {
                body.clone()
            };
            let req = self.endpoint.build_signed_request(
                &self.config.bucket,
                self.config.path_style,
                key,
                api.method(),
                query,
                extra_headers,
                attempt_body,
                &self.config.region,
                &creds,
            );
            self.requests.record(api);
            if attempt > 0 {
                self.requests.record_retry();
            }
            let result = self.transport.send(req);
            if last {
                return (result, attempt + 1);
            }
            let server_delay = match &result {
                Ok(resp) if is_transient_response(api, resp) => retry_after(resp),
                Err(BlobError::Io(e)) if is_transient_io(e.kind()) => None,
                _ => return (result, attempt + 1),
            };
            let delay = retry_delay(&self.config, attempt, server_delay);
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            attempt += 1;
        }
    }

    fn extract_version_id(&self, resp: &HttpResponse) -> Option<String> {
        let header_vid = resp
            .header("x-amz-version-id")
            .map(str::trim)
            .filter(|v| !v.is_empty() && *v != "null")
            .map(str::to_owned);
        let etag = resp
            .header("etag")
            .map(normalize_etag)
            .filter(|e| !e.is_empty());

        if self.config.versioned {
            header_vid.or(etag)
        } else {
            etag
        }
    }
}

impl BlobStore for S3Store {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let key = self.object_key(id)?;
        let resp = self.send_signed(
            S3Api::PutObject,
            &key,
            &[],
            &[("content-type".into(), "application/octet-stream".into())],
            data.to_vec(),
        )?;
        if !matches!(resp.status, 200 | 201 | 204) {
            return Err(http_status_err(&resp));
        }

        let last_written_unix_ms = resp
            .header("last-modified")
            .and_then(parse_http_date_ms)
            .or_else(|| resp.header("date").and_then(parse_http_date_ms))
            .unwrap_or_else(now_unix_ms);

        let version_id = self.extract_version_id(&resp);
        Ok(BlobMeta {
            size: data.len() as u64,
            last_written_unix_ms,
            version_id,
        })
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let key = self.object_key(id)?;
        let resp = self.send_signed(S3Api::GetObject, &key, &[], &[], Vec::new())?;
        match resp.status {
            200 => Ok(resp.body),
            404 => Err(BlobError::NotFound(*id)),
            _ => Err(http_status_err(&resp)),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let key = self.object_key(id)?;
        let len_u64 = len as u64;

        // HTTP Range header is inclusive and cannot represent a zero-length slice directly;
        // verify existence and bounds via HEAD instead.
        if len == 0 {
            let Some(meta) = self.head(id)? else {
                return Err(BlobError::NotFound(*id));
            };
            if offset > meta.size {
                return Err(BlobError::OutOfBounds {
                    offset,
                    len: 0,
                    total: meta.size,
                });
            }
            return Ok(Vec::new());
        }

        let end_inclusive = match offset.checked_add(len_u64 - 1) {
            Some(e) => e,
            None => {
                let Some(meta) = self.head(id)? else {
                    return Err(BlobError::NotFound(*id));
                };
                return Err(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total: meta.size,
                });
            }
        };

        let range_val = format!("bytes={offset}-{end_inclusive}");
        let resp = self.send_signed(
            S3Api::GetObject,
            &key,
            &[],
            &[("range".into(), range_val)],
            Vec::new(),
        )?;
        match resp.status {
            206 => {
                if resp.body.len() != len {
                    let total = resp
                        .header("content-range")
                        .and_then(parse_content_range_total)
                        .unwrap_or_else(|| offset.saturating_add(resp.body.len() as u64));
                    return Err(BlobError::OutOfBounds {
                        offset,
                        len: len_u64,
                        total,
                    });
                }
                Ok(resp.body)
            }
            200 => {
                let total = resp.body.len() as u64;
                let end = offset.checked_add(len_u64).ok_or(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })?;
                if end > total {
                    return Err(BlobError::OutOfBounds {
                        offset,
                        len: len_u64,
                        total,
                    });
                }
                Ok(resp.body[offset as usize..end as usize].to_vec())
            }
            416 => {
                let total = resp
                    .header("content-range")
                    .and_then(parse_content_range_total)
                    .or_else(|| self.head(id).ok().flatten().map(|m| m.size))
                    .unwrap_or(0);
                Err(BlobError::OutOfBounds {
                    offset,
                    len: len_u64,
                    total,
                })
            }
            404 => Err(BlobError::NotFound(*id)),
            _ => Err(http_status_err(&resp)),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        Ok(self.head_with_headers(id)?.map(|r| r.meta))
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let key = self.object_key(id)?;

        match (expected_version, self.config.versioned) {
            (Some(expected), true) => {
                // Versioned bucket GC serialisation point: DELETE ?versionId=<v> removes ONLY
                // that exact version; a concurrent rewrite creating a newer version stays intact.
                let query = vec![("versionId".into(), expected.to_owned())];
                let (resp, attempts) =
                    self.send_signed_attempts(S3Api::DeleteObject, &key, &query, &[], Vec::new());
                let resp = resp?;
                // After a retry, an earlier attempt may have deleted the version and lost its
                // response, so "the version is not there" no longer means it never was. If the
                // object is now gone entirely, report the delete as ours (what the lost response
                // would have said). If another version is current, VersionMismatch still holds:
                // it is the answer that preserves data either way. The retried request names
                // one exact version, so it can never remove anything else.
                let absent = if attempts > 1 { Ok(true) } else { Ok(false) };
                match resp.status {
                    200 | 204 => {
                        // Real S3 / RustFS returns 204 with `x-amz-version-id` when the target
                        // version existed and was deleted, and idempotent 204 WITHOUT
                        // `x-amz-version-id` when the target version did not exist.
                        if resp.header("x-amz-version-id").is_none() {
                            return match self.head(id)? {
                                Some(current) => Err(BlobError::VersionMismatch {
                                    id: *id,
                                    expected: expected.to_owned(),
                                    actual: current.version_id,
                                }),
                                None => absent,
                            };
                        }
                        Ok(true)
                    }
                    404 => match self.head(id)? {
                        Some(current) => Err(BlobError::VersionMismatch {
                            id: *id,
                            expected: expected.to_owned(),
                            actual: current.version_id,
                        }),
                        None => absent,
                    },
                    _ => Err(http_status_err(&resp)),
                }
            }
            (Some(expected), false) => {
                let Some(meta) = self.head(id)? else {
                    return Ok(false);
                };
                if meta.version_id.as_deref() != Some(expected) {
                    return Err(BlobError::VersionMismatch {
                        id: *id,
                        expected: expected.to_owned(),
                        actual: meta.version_id,
                    });
                }
                let resp = self.send_signed(S3Api::DeleteObject, &key, &[], &[], Vec::new())?;
                match resp.status {
                    200 | 204 => {
                        if let Ok(lm_key) = self.leaf_manifest_key(id) {
                            let _ = self.send_signed(
                                S3Api::DeleteObject,
                                &lm_key,
                                &[],
                                &[],
                                Vec::new(),
                            );
                        }
                        Ok(true)
                    }
                    404 => Ok(false),
                    _ => Err(http_status_err(&resp)),
                }
            }
            (None, _) => {
                if self.head(id)?.is_none() {
                    return Ok(false);
                }
                let resp = self.send_signed(S3Api::DeleteObject, &key, &[], &[], Vec::new())?;
                match resp.status {
                    200 | 204 => {
                        if let Ok(lm_key) = self.leaf_manifest_key(id) {
                            let _ = self.send_signed(
                                S3Api::DeleteObject,
                                &lm_key,
                                &[],
                                &[],
                                Vec::new(),
                            );
                        }
                        Ok(true)
                    }
                    404 => Ok(false),
                    _ => Err(http_status_err(&resp)),
                }
            }
        }
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        // On versioned buckets, `ListObjectsV2` only returns ETags rather than real
        // `x-amz-version-id` tokens. Delegate to `list_versions` and project the latest
        // version of each blob so callers (including GC sweep) receive real `version_id`s
        // compatible with conditional `delete(id, meta.version_id.as_deref())`.
        if self.config.versioned {
            let mut out: Vec<(BlobId, BlobMeta)> = self
                .list_versions(class)?
                .into_iter()
                .filter(|v| v.is_latest)
                .map(|v| (v.id, v.meta))
                .collect();
            out.sort_by_key(|(id, _)| *id);
            return Ok(out);
        }

        let classes: &[BlobClass] = match class {
            Some(BlobClass::Data) => &[BlobClass::Data],
            Some(BlobClass::Index) => &[BlobClass::Index],
            None => &[BlobClass::Data, BlobClass::Index],
        };

        let mut out = Vec::new();
        for &cls in classes {
            let list_prefix = format!("{}{}/", self.normalized_prefix, cls.key_prefix());
            let mut continuation_token: Option<String> = None;

            loop {
                let mut query = vec![
                    ("list-type".into(), "2".into()),
                    ("prefix".into(), list_prefix.clone()),
                ];
                if let Some(tok) = &continuation_token {
                    query.push(("continuation-token".into(), tok.clone()));
                }

                let resp = self.send_signed(S3Api::ListObjectsV2, "", &query, &[], Vec::new())?;
                if resp.status != 200 {
                    return Err(http_status_err(&resp));
                }
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!("ListObjectsV2 XML is not UTF-8: {e}"))
                })?;

                for block in iter_xml_blocks(xml, "Contents") {
                    let Some(raw_key) = parse_xml_tag(block, "Key") else {
                        continue;
                    };
                    let Some(rel_key) = raw_key.strip_prefix(&self.normalized_prefix) else {
                        continue;
                    };
                    let Ok(id) = parse_key(rel_key) else {
                        continue;
                    };
                    let size = parse_xml_tag(block, "Size")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    let last_written_unix_ms = parse_xml_tag(block, "LastModified")
                        .and_then(|s| parse_iso8601_utc_ms(&s))
                        .unwrap_or(0);
                    let version_id = parse_xml_tag(block, "ETag")
                        .map(|e| normalize_etag(&e))
                        .filter(|e| !e.is_empty());

                    out.push((
                        id,
                        BlobMeta {
                            size,
                            last_written_unix_ms,
                            version_id,
                        },
                    ));
                }

                let truncated = parse_xml_tag(xml, "IsTruncated")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
                if !truncated {
                    break;
                }
                let Some(next_token) =
                    parse_xml_tag(xml, "NextContinuationToken").filter(|s| !s.is_empty())
                else {
                    break;
                };
                if continuation_token.as_deref() == Some(next_token.as_str()) {
                    return Err(BlobError::InvalidFormat(format!(
                        "ListObjectsV2 server repeated NextContinuationToken {next_token:?} with IsTruncated=true"
                    )));
                }
                continuation_token = Some(next_token);
            }
        }

        out.sort_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Transient-failure classification and backoff for `S3Store::send_signed_attempts`
// ---------------------------------------------------------------------------

/// S3 error codes that mean "try again" rather than "this request is wrong".
pub(crate) const TRANSIENT_S3_ERROR_CODES: [&str; 4] = [
    "InternalError",
    "SlowDown",
    "ServiceUnavailable",
    "RequestTimeout",
];

/// The connection died under the request; a fresh connection may well succeed.
pub(crate) fn is_transient_io(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::Interrupted
    )
}

fn is_transient_response(api: S3Api, resp: &HttpResponse) -> bool {
    match resp.status {
        408 | 429 | 500 | 502 | 503 | 504 => true,
        200 if matches!(api, S3Api::CopyObject | S3Api::DeleteObjects) => {
            root_error_code(&resp.body)
                .is_some_and(|c| TRANSIENT_S3_ERROR_CODES.contains(&c.as_str()))
        }
        _ => false,
    }
}

/// The `<Code>` of an XML document whose root element is `<Error>`, if it is one. A
/// `<DeleteResult>` listing per-key `<Error>`s is not a whole-request error.
fn root_error_code(body: &[u8]) -> Option<String> {
    let mut rest = std::str::from_utf8(body).ok()?;
    rest = rest.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start();
        if rest.starts_with("<?") || rest.starts_with("<!--") {
            let close = if rest.starts_with("<?") { "?>" } else { "-->" };
            rest = &rest[rest.find(close)? + close.len()..];
        } else {
            break;
        }
    }
    let after = rest.strip_prefix("<Error")?;
    if !after.starts_with(['>', ' ', '\t', '\r', '\n']) {
        return None;
    }
    parse_xml_tag(after, "Code").map(|c| c.trim().to_owned())
}

/// Whole seconds from a `Retry-After` header (the HTTP-date form is ignored).
fn retry_after(resp: &HttpResponse) -> Option<Duration> {
    resp.header("retry-after")?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// Backoff before the retry that follows failed attempt `attempt` (0-based): the server's
/// `Retry-After` if it gave one, else full jitter over `[0, min(base * 2^attempt, max)]`.
/// Both are clamped to `retry_max_delay`.
fn retry_delay(cfg: &S3Config, attempt: u32, server_delay: Option<Duration>) -> Duration {
    if let Some(d) = server_delay {
        return d.min(cfg.retry_max_delay);
    }
    if cfg.retry_base_delay.is_zero() {
        return Duration::ZERO;
    }
    let cap = cfg
        .retry_base_delay
        .saturating_mul(2u32.saturating_pow(attempt))
        .min(cfg.retry_max_delay);
    let cap_ns = u64::try_from(cap.as_nanos()).unwrap_or(u64::MAX);
    if cap_ns == 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos(jitter_u64() % cap_ns.saturating_add(1))
}

/// Cheap per-call pseudo-random value (splitmix64 over a process-wide sequence mixed with the
/// clock), so threads that failed together do not retry in lockstep. Not cryptographic.
fn jitter_u64() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) ^ d.as_secs().rotate_left(32))
        .unwrap_or(0);
    let mut z = clock ^ SEQ.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Keeps only the reason phrase and the S3 `<Code>`: the rest of an S3 error body can carry the
/// bucket, key, access key id, endpoint and request ids.
pub(crate) fn http_status_err(resp: &HttpResponse) -> BlobError {
    let body = String::from_utf8_lossy(&resp.body);
    let message = match parse_xml_tag(&body, "Code") {
        Some(code) => format!("{} ({})", resp.reason, code.trim()),
        None => resp.reason.clone(),
    };
    BlobError::HttpStatus {
        status: resp.status,
        message,
    }
}

// ---------------------------------------------------------------------------
// Minimal, zero-dependency XML tag extraction for S3 ListObjectsV2/Versions
// ---------------------------------------------------------------------------

pub(crate) fn iter_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open_prefix = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut cursor = xml;

    while let Some(start_idx) = cursor.find(&open_prefix) {
        let after_name = &cursor[start_idx + open_prefix.len()..];
        let Some(first_ch) = after_name.chars().next() else {
            break;
        };
        if first_ch != '>' && !first_ch.is_ascii_whitespace() {
            cursor = after_name;
            continue;
        }
        let Some(open_end) = after_name.find('>') else {
            break;
        };
        if after_name[..open_end].trim_end().ends_with('/') {
            cursor = &after_name[open_end + 1..];
            continue;
        }
        let content_start = &after_name[open_end + 1..];
        let Some(close_idx) = content_start.find(&close) else {
            break;
        };
        blocks.push(&content_start[..close_idx]);
        cursor = &content_start[close_idx + close.len()..];
    }
    blocks
}

pub(crate) fn parse_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let raw = iter_xml_blocks(xml, tag).into_iter().next()?;
    Some(xml_unescape(raw))
}

pub(crate) fn xml_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                num if num.starts_with("#x") || num.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&num[2..], 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    } else {
                        out.push('&');
                        out.push_str(entity);
                        out.push(';');
                    }
                }
                num if let Some(dec) = num.strip_prefix('#') => {
                    if let Ok(code) = dec.parse::<u32>()
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    } else {
                        out.push('&');
                        out.push_str(entity);
                        out.push(';');
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}
