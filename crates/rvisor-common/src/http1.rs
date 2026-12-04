//! Strict blocking HTTP/1.1 framing, query parsing, and percent-encoding helpers.

use std::fmt;
use std::io::{self, BufRead, Write};

/// Framing limits for reading HTTP/1.1 requests and responses.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HttpLimits {
    /// Maximum byte length of the request or status line (including CRLF).
    pub max_start_line_bytes: usize,
    /// Maximum number of header lines permitted.
    pub max_headers: usize,
    /// Maximum total bytes across all header lines.
    pub max_header_bytes: usize,
    /// Maximum body size in bytes.
    pub max_body_bytes: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_start_line_bytes: 8 * 1024,
            max_headers: 128,
            max_header_bytes: 64 * 1024,
            max_body_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Error returned while reading, validating, or writing HTTP/1.1 messages.
#[derive(Debug)]
pub enum HttpError {
    /// Underlying I/O failure.
    Io(io::Error),
    /// Peer closed the connection cleanly before sending a start line.
    Eof,
    /// Malformed start line, header, or chunk framing.
    InvalidFraming(String),
    /// Conflicting `Content-Length` and `Transfer-Encoding` headers or duplicate `Content-Length`.
    ConflictingFraming(&'static str),
    /// Start line, header block, or body exceeded [`HttpLimits`].
    LimitExceeded(&'static str),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "HTTP I/O error: {e}"),
            Self::Eof => write!(f, "unexpected EOF reading HTTP message"),
            Self::InvalidFraming(msg) => write!(f, "invalid HTTP/1.1 framing: {msg}"),
            Self::ConflictingFraming(msg) => write!(f, "conflicting HTTP/1.1 framing: {msg}"),
            Self::LimitExceeded(what) => write!(f, "HTTP/1.1 limit exceeded: {what}"),
        }
    }
}

impl std::error::Error for HttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for HttpError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// A parsed or outbound HTTP/1.1 request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Construct an HTTP/1.1 request with empty headers and body.
    pub fn new(method: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            target: target.into(),
            version: "HTTP/1.1".to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Look up the first header value matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A parsed or outbound HTTP/1.1 response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Construct an HTTP/1.1 response with empty headers and body.
    pub fn new(status: u16, reason: impl Into<String>) -> Self {
        Self {
            version: "HTTP/1.1".to_owned(),
            status,
            reason: reason.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Look up the first header value matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_crlf_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
    limit_label: &'static str,
) -> Result<Option<String>, HttpError> {
    let mut raw = Vec::new();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            return Err(HttpError::InvalidFraming(
                "EOF before CRLF line terminator".to_owned(),
            ));
        }
        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if raw.len() + take > max_bytes {
                return Err(HttpError::LimitExceeded(limit_label));
            }
            raw.extend_from_slice(&buf[..take]);
            reader.consume(take);
            break;
        }
        if raw.len() + buf.len() > max_bytes {
            return Err(HttpError::LimitExceeded(limit_label));
        }
        let n = buf.len();
        raw.extend_from_slice(buf);
        reader.consume(n);
    }

    if !raw.ends_with(b"\r\n") {
        return Err(HttpError::InvalidFraming(
            "HTTP line missing CRLF terminator".to_owned(),
        ));
    }
    raw.truncate(raw.len() - 2);
    if raw.contains(&b'\r') {
        return Err(HttpError::InvalidFraming(
            "HTTP line contains bare CR".to_owned(),
        ));
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| HttpError::InvalidFraming("non-UTF-8 HTTP header line".to_owned()))
}

fn read_headers(
    reader: &mut impl BufRead,
    limits: &HttpLimits,
) -> Result<Vec<(String, String)>, HttpError> {
    let mut headers = Vec::new();
    let mut total_bytes = 0usize;
    loop {
        let Some(line) = read_crlf_line(reader, limits.max_header_bytes, "header line")? else {
            return Err(HttpError::InvalidFraming(
                "EOF while reading HTTP headers".to_owned(),
            ));
        };
        if line.is_empty() {
            break;
        }
        total_bytes = total_bytes.saturating_add(line.len() + 2);
        if total_bytes > limits.max_header_bytes {
            return Err(HttpError::LimitExceeded("total header bytes"));
        }
        if headers.len() >= limits.max_headers {
            return Err(HttpError::LimitExceeded("header count"));
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HttpError::InvalidFraming(format!(
                "malformed header line without colon: {line:?}"
            )));
        };
        if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return Err(HttpError::InvalidFraming(format!(
                "invalid header name: {name:?}"
            )));
        }
        headers.push((name.to_owned(), val.trim().to_owned()));
    }
    Ok(headers)
}

enum BodyFraming {
    None,
    ContentLength(usize),
    Chunked,
}

fn determine_body_framing(
    headers: &[(String, String)],
    limits: &HttpLimits,
) -> Result<BodyFraming, HttpError> {
    let mut content_length: Option<usize> = None;
    let mut has_chunked = false;

    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpError::InvalidFraming(format!(
                    "invalid Content-Length value: {value:?}"
                )));
            }
            let parsed = value.parse::<usize>().map_err(|_| {
                HttpError::InvalidFraming(format!("invalid Content-Length value: {value:?}"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpError::ConflictingFraming(
                    "multiple differing Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_chunked {
                return Err(HttpError::ConflictingFraming(
                    "duplicate Transfer-Encoding header",
                ));
            }
            let lower = value.to_ascii_lowercase();
            let encodings: Vec<&str> = lower.split(',').map(str::trim).collect();
            if encodings.as_slice() == ["chunked"] {
                has_chunked = true;
            } else {
                return Err(HttpError::InvalidFraming(format!(
                    "unsupported Transfer-Encoding: {value:?}"
                )));
            }
        }
    }

    if has_chunked && content_length.is_some() {
        return Err(HttpError::ConflictingFraming(
            "both Transfer-Encoding and Content-Length present",
        ));
    }
    if has_chunked {
        return Ok(BodyFraming::Chunked);
    }
    if let Some(len) = content_length {
        if len > limits.max_body_bytes {
            return Err(HttpError::LimitExceeded(
                "Content-Length exceeds max_body_bytes",
            ));
        }
        return Ok(BodyFraming::ContentLength(len));
    }
    Ok(BodyFraming::None)
}

fn read_chunked_body(reader: &mut impl BufRead, limits: &HttpLimits) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    loop {
        let Some(size_line) = read_crlf_line(reader, 1024, "chunk size line")? else {
            return Err(HttpError::InvalidFraming(
                "EOF while reading chunk size".to_owned(),
            ));
        };
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HttpError::InvalidFraming(format!(
                "invalid chunk size: {size_hex:?}"
            )));
        }
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| HttpError::InvalidFraming(format!("invalid chunk size: {size_hex:?}")))?;
        if chunk_len == 0 {
            // Consume optional trailer headers until empty line, enforcing header limits.
            let mut trailer_count = 0usize;
            let mut trailer_bytes = 0usize;
            loop {
                let Some(trailer) = read_crlf_line(reader, limits.max_header_bytes, "trailer")?
                else {
                    return Err(HttpError::InvalidFraming(
                        "EOF while reading chunked trailers".to_owned(),
                    ));
                };
                if trailer.is_empty() {
                    break;
                }
                trailer_count += 1;
                if trailer_count > limits.max_headers {
                    return Err(HttpError::LimitExceeded("chunked trailer count"));
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > limits.max_header_bytes {
                    return Err(HttpError::LimitExceeded("chunked trailer bytes"));
                }
            }
            break;
        }
        let start = body.len();
        let new_len = start
            .checked_add(chunk_len)
            .ok_or(HttpError::LimitExceeded("chunked body size overflow"))?;
        if new_len > limits.max_body_bytes {
            return Err(HttpError::LimitExceeded(
                "chunked body exceeds max_body_bytes",
            ));
        }
        body.resize(new_len, 0);
        reader.read_exact(&mut body[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(HttpError::InvalidFraming(
                "missing CRLF after chunk payload".to_owned(),
            ));
        }
    }
    Ok(body)
}

fn read_body(
    reader: &mut impl BufRead,
    framing: BodyFraming,
    limits: &HttpLimits,
) -> Result<Vec<u8>, HttpError> {
    match framing {
        BodyFraming::None => Ok(Vec::new()),
        BodyFraming::ContentLength(len) => {
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body)?;
            Ok(body)
        }
        BodyFraming::Chunked => read_chunked_body(reader, limits),
    }
}

/// Read a single strict HTTP/1.1 request from `reader`.
pub fn read_request(
    reader: &mut impl BufRead,
    limits: &HttpLimits,
) -> Result<HttpRequest, HttpError> {
    let Some(start) = read_crlf_line(reader, limits.max_start_line_bytes, "request line")? else {
        return Err(HttpError::Eof);
    };
    let mut parts = start.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpError::InvalidFraming("missing HTTP method".to_owned()))?;
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpError::InvalidFraming("missing HTTP request target".to_owned()))?;
    let version = parts
        .next()
        .filter(|s| *s == "HTTP/1.1" || *s == "HTTP/1.0")
        .ok_or_else(|| {
            HttpError::InvalidFraming(format!("unsupported HTTP version in {start:?}"))
        })?;
    if parts.next().is_some() {
        return Err(HttpError::InvalidFraming(format!(
            "extra tokens in request line: {start:?}"
        )));
    }

    let headers = read_headers(reader, limits)?;
    let framing = determine_body_framing(&headers, limits)?;
    let body = read_body(reader, framing, limits)?;

    Ok(HttpRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        version: version.to_owned(),
        headers,
        body,
    })
}

/// Write an HTTP/1.1 request to `writer`, adding `Content-Length` if not already present.
pub fn write_request(writer: &mut impl Write, req: &HttpRequest) -> Result<(), HttpError> {
    validate_no_crlf(&req.method, "method")?;
    validate_no_crlf(&req.target, "target")?;
    validate_no_crlf(&req.version, "version")?;
    write!(writer, "{} {} {}\r\n", req.method, req.target, req.version)?;
    let mut has_cl = false;
    for (name, val) in &req.headers {
        validate_no_crlf(name, "header name")?;
        validate_no_crlf(val, "header value")?;
        if name.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        }
        write!(writer, "{name}: {val}\r\n")?;
    }
    if !has_cl && !req.body.is_empty() {
        write!(writer, "Content-Length: {}\r\n", req.body.len())?;
    }
    writer.write_all(b"\r\n")?;
    if !req.body.is_empty() {
        writer.write_all(&req.body)?;
    }
    writer.flush()?;
    Ok(())
}

/// Read a single strict HTTP/1.1 response from `reader`.
pub fn read_response(
    reader: &mut impl BufRead,
    limits: &HttpLimits,
) -> Result<HttpResponse, HttpError> {
    let Some(start) = read_crlf_line(reader, limits.max_start_line_bytes, "status line")? else {
        return Err(HttpError::Eof);
    };
    let Some((version, rest)) = start.split_once(' ') else {
        return Err(HttpError::InvalidFraming(format!(
            "malformed status line: {start:?}"
        )));
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::InvalidFraming(format!(
            "unsupported HTTP version: {version:?}"
        )));
    }
    let (status_str, reason) = match rest.split_once(' ') {
        Some((code, r)) => (code, r),
        None => (rest, ""),
    };
    if status_str.len() != 3 || !status_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HttpError::InvalidFraming(format!(
            "invalid HTTP status code: {status_str:?}"
        )));
    }
    let status = status_str.parse::<u16>().map_err(|_| {
        HttpError::InvalidFraming(format!("invalid HTTP status code: {status_str:?}"))
    })?;

    let headers = read_headers(reader, limits)?;
    let framing = determine_body_framing(&headers, limits)?;
    let body = read_body(reader, framing, limits)?;

    Ok(HttpResponse {
        version: version.to_owned(),
        status,
        reason: reason.to_owned(),
        headers,
        body,
    })
}

/// Write an HTTP/1.1 response to `writer`, adding `Content-Length` if not already present.
pub fn write_response(writer: &mut impl Write, resp: &HttpResponse) -> Result<(), HttpError> {
    validate_no_crlf(&resp.version, "version")?;
    validate_no_crlf(&resp.reason, "reason")?;
    write!(
        writer,
        "{} {} {}\r\n",
        resp.version, resp.status, resp.reason
    )?;
    let mut has_cl = false;
    for (name, val) in &resp.headers {
        validate_no_crlf(name, "header name")?;
        validate_no_crlf(val, "header value")?;
        if name.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        }
        write!(writer, "{name}: {val}\r\n")?;
    }
    if !has_cl {
        write!(writer, "Content-Length: {}\r\n", resp.body.len())?;
    }
    writer.write_all(b"\r\n")?;
    if !resp.body.is_empty() {
        writer.write_all(&resp.body)?;
    }
    writer.flush()?;
    Ok(())
}

fn validate_no_crlf(value: &str, field: &'static str) -> Result<(), HttpError> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(HttpError::InvalidFraming(format!(
            "CR/LF not permitted in {field}"
        )));
    }
    Ok(())
}

/// Parse a URL query string (`a=1&b=hello%20world`) into decoded `(key, value)` pairs.
pub fn parse_query(query: &str) -> Result<Vec<(String, String)>, HttpError> {
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (percent_decode(k)?, percent_decode(v)?),
            None => (percent_decode(part)?, String::new()),
        };
        pairs.push((k, v));
    }
    Ok(pairs)
}

/// Percent-encode `input` leaving RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) intact.
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-decode `input` into a UTF-8 string.
pub fn percent_decode(input: &str) -> Result<String, HttpError> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            if i + 2 >= raw.len() {
                return Err(HttpError::InvalidFraming(
                    "truncated percent-escape".to_owned(),
                ));
            }
            let hi = hex_val(raw[i + 1])?;
            let lo = hex_val(raw[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| HttpError::InvalidFraming("percent-decoded bytes are not UTF-8".to_owned()))
}

fn hex_val(b: u8) -> Result<u8, HttpError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(HttpError::InvalidFraming(format!(
            "invalid hex digit in percent-escape: {:?}",
            b as char
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    #[test]
    fn request_and_response_roundtrip() {
        let mut req = HttpRequest::new("POST", "/v1/jobs?limit=10");
        req.headers
            .push(("Host".to_owned(), "localhost".to_owned()));
        req.headers.push(("X-Custom".to_owned(), "val".to_owned()));
        req.body = b"{\"ok\":true}".to_vec();

        let mut wire = Vec::new();
        write_request(&mut wire, &req).unwrap();

        let mut reader = BufReader::new(wire.as_slice());
        let parsed = read_request(&mut reader, &HttpLimits::default()).unwrap();
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.target, "/v1/jobs?limit=10");
        assert_eq!(parsed.header("x-custom"), Some("val"));
        assert_eq!(parsed.body, b"{\"ok\":true}");

        let mut resp = HttpResponse::new(201, "Created");
        resp.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        resp.body = b"{\"id\":1}".to_vec();

        let mut rwire = Vec::new();
        write_response(&mut rwire, &resp).unwrap();
        let mut rreader = BufReader::new(rwire.as_slice());
        let parsed_resp = read_response(&mut rreader, &HttpLimits::default()).unwrap();
        assert_eq!(parsed_resp.status, 201);
        assert_eq!(parsed_resp.reason, "Created");
        assert_eq!(parsed_resp.header("content-type"), Some("application/json"));
        assert_eq!(parsed_resp.body, b"{\"id\":1}");
    }

    #[test]
    fn chunked_response_and_conflict_rejection() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let mut reader = BufReader::new(&raw[..]);
        let resp = read_response(&mut reader, &HttpLimits::default()).unwrap();
        assert_eq!(resp.body, b"hello world");

        let conflict =
            b"POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut creader = BufReader::new(&conflict[..]);
        assert!(matches!(
            read_request(&mut creader, &HttpLimits::default()),
            Err(HttpError::ConflictingFraming(_))
        ));

        let oversized = b"POST / HTTP/1.1\r\nContent-Length: 100\r\n\r\n";
        let mut oreader = BufReader::new(&oversized[..]);
        let limits = HttpLimits {
            max_body_bytes: 16,
            ..HttpLimits::default()
        };
        assert!(matches!(
            read_request(&mut oreader, &limits),
            Err(HttpError::LimitExceeded(_))
        ));
    }

    #[test]
    fn query_and_percent_encoding_roundtrip() {
        let enc = percent_encode("a b/c?d=1&e~f");
        assert_eq!(enc, "a%20b%2Fc%3Fd%3D1%26e~f");
        assert_eq!(percent_decode(&enc).unwrap(), "a b/c?d=1&e~f");
        let pairs = parse_query("?foo=bar%20baz&flag&k=1%2B2").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("foo".to_owned(), "bar baz".to_owned()),
                ("flag".to_owned(), String::new()),
                ("k".to_owned(), "1+2".to_owned()),
            ]
        );
    }

    #[test]
    fn rejects_rfc9112_smuggling_and_trailer_dos() {
        // 1. Bare LF line ending and embedded bare CR.
        let bare_lf = b"GET / HTTP/1.1\nHost: localhost\r\n\r\n";
        assert!(matches!(
            read_request(&mut BufReader::new(&bare_lf[..]), &HttpLimits::default()),
            Err(HttpError::InvalidFraming(_))
        ));
        let bare_cr = b"GET / HTTP/1.1\r\nX-Test: a\rb\r\n\r\n";
        assert!(matches!(
            read_request(&mut BufReader::new(&bare_cr[..]), &HttpLimits::default()),
            Err(HttpError::InvalidFraming(_))
        ));

        // 2. Whitespace before colon in header name.
        let space_before_colon = b"POST / HTTP/1.1\r\nContent-Length : 0\r\n\r\n";
        assert!(matches!(
            read_request(
                &mut BufReader::new(&space_before_colon[..]),
                &HttpLimits::default()
            ),
            Err(HttpError::InvalidFraming(_))
        ));

        // 3. Signed Content-Length, signed chunk size, signed or 2-digit status code.
        let signed_cl = b"POST / HTTP/1.1\r\nContent-Length: +2\r\n\r\nhi";
        assert!(matches!(
            read_request(&mut BufReader::new(&signed_cl[..]), &HttpLimits::default()),
            Err(HttpError::InvalidFraming(_))
        ));
        let signed_chunk =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+2\r\nhi\r\n0\r\n\r\n";
        assert!(matches!(
            read_response(
                &mut BufReader::new(&signed_chunk[..]),
                &HttpLimits::default()
            ),
            Err(HttpError::InvalidFraming(_))
        ));
        let signed_status = b"HTTP/1.1 +200 OK\r\nContent-Length: 0\r\n\r\n";
        assert!(matches!(
            read_response(
                &mut BufReader::new(&signed_status[..]),
                &HttpLimits::default()
            ),
            Err(HttpError::InvalidFraming(_))
        ));
        let short_status = b"HTTP/1.1 20 OK\r\nContent-Length: 0\r\n\r\n";
        assert!(matches!(
            read_response(
                &mut BufReader::new(&short_status[..]),
                &HttpLimits::default()
            ),
            Err(HttpError::InvalidFraming(_))
        ));

        // 4. Unsupported Transfer-Encoding chain and duplicate Transfer-Encoding.
        let gzip_chunked = b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n";
        assert!(matches!(
            read_request(
                &mut BufReader::new(&gzip_chunked[..]),
                &HttpLimits::default()
            ),
            Err(HttpError::InvalidFraming(_))
        ));
        let dup_te = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        assert!(matches!(
            read_request(&mut BufReader::new(&dup_te[..]), &HttpLimits::default()),
            Err(HttpError::ConflictingFraming(_))
        ));

        // 5. Chunked trailer count / byte cap and size overflow.
        let many_trailers =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nA: 1\r\nB: 2\r\nC: 3\r\n\r\n";
        let tight = HttpLimits {
            max_headers: 2,
            ..HttpLimits::default()
        };
        assert!(matches!(
            read_response(&mut BufReader::new(&many_trailers[..]), &tight),
            Err(HttpError::LimitExceeded("chunked trailer count"))
        ));
        let overflow_chunk =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\nffffffffffffffff\r\n";
        let huge = HttpLimits {
            max_body_bytes: usize::MAX,
            ..HttpLimits::default()
        };
        assert!(matches!(
            read_response(&mut BufReader::new(&overflow_chunk[..]), &huge),
            Err(HttpError::LimitExceeded(_))
        ));
    }
}
