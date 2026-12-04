//! Bounded HTTP/1.1 client and response framing for cloud metadata endpoints.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use super::{ImdsEndpoint, ImdsError, MAX_HTTP_BODY_BYTES};

pub(super) const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_TRAILER_BYTES: usize = 4 * 1024;

pub(super) fn send_http_request(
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

pub(super) struct HttpResponse {
    pub(super) status: u16,
    pub(super) body: Vec<u8>,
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

pub(super) fn validate_path_safe(path: &str) -> Result<(), ImdsError> {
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

pub(super) fn validate_token_safe(value: &str, label: &str) -> Result<(), ImdsError> {
    if value.is_empty() || value.bytes().any(|b| !(0x21..0x7F).contains(&b)) {
        return Err(ImdsError::Protocol(format!(
            "{label} contains forbidden whitespace, control, or non-ASCII characters"
        )));
    }
    Ok(())
}

pub(super) fn validate_header_safe(value: &str, label: &str) -> Result<(), ImdsError> {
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
pub(super) fn read_bounded_http_response<R: Read>(
    reader: &mut R,
) -> Result<HttpResponse, ImdsError> {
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

pub(super) fn decode_utf8_body(body: &[u8]) -> Result<String, ImdsError> {
    std::str::from_utf8(body)
        .map(|s| s.to_owned())
        .map_err(|_| ImdsError::Protocol("HTTP body is not valid UTF-8".into()))
}
