use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Maximum HTTP response header size accepted before failing the request.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Maximum HTTP response body size accepted before failing the request (16 MiB).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct ParsedTarget {
    pub(super) host_header: String,
    pub(super) path_prefix: String,
    pub(super) addr: SocketAddr,
}

pub(super) fn parse_target(raw: &str) -> Result<ParsedTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target URL must not be empty".to_owned());
    }
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed.starts_with("https://") {
        return Err(format!(
            "unsupported https:// target `{trimmed}` (loadgen uses plain HTTP/1.1)"
        ));
    } else {
        trimmed
    };

    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host in target `{trimmed}`"));
    }

    let path_prefix = path_raw.trim_end_matches('/').to_owned();
    let connect_str = if has_explicit_port(authority) {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };

    let addr = connect_str
        .to_socket_addrs()
        .map_err(|e| format!("resolve target `{connect_str}`: {e}"))?
        .next()
        .ok_or_else(|| format!("target `{connect_str}` resolved to no socket addresses"))?;

    Ok(ParsedTarget {
        host_header: authority.to_owned(),
        path_prefix,
        addr,
    })
}

fn has_explicit_port(authority: &str) -> bool {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .split_once(']')
            .is_some_and(|(_, rest)| rest.starts_with(':'))
    } else {
        authority.contains(':')
    }
}

/// Extract the job ID from a key-value or JSON create response.
pub fn parse_job_id(body: &str) -> Option<String> {
    for line in body.lines() {
        if let Some(value) = line.trim().strip_prefix("job_id=") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    let (_, after_key) = body.split_once("\"job_id\"")?;
    let after_colon = after_key.trim_start().strip_prefix(':')?;
    let after_quote = after_colon.trim_start().strip_prefix('"')?;
    let (value, _) = after_quote.split_once('"')?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Reusable single-thread HTTP/1.1 client supporting persistent keep-alive and
/// clean `Connection: close` responses with zero per-request buffer allocations.
pub(super) struct HttpClient {
    addr: SocketAddr,
    timeout: Duration,
    pub(super) stream: Option<TcpStream>,
    read_buf: Vec<u8>,
    chunked_buf: Vec<u8>,
    scratch: [u8; 4096],
}

enum BodySlice {
    ReadBuf(std::ops::Range<usize>),
    ChunkedBuf,
}

impl HttpClient {
    pub(super) fn new(addr: SocketAddr, timeout: Duration) -> Self {
        Self {
            addr,
            timeout,
            stream: None,
            read_buf: Vec::with_capacity(4096),
            chunked_buf: Vec::new(),
            scratch: [0u8; 4096],
        }
    }

    fn connect(&mut self) -> io::Result<()> {
        let stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        self.stream = Some(stream);
        Ok(())
    }

    pub(super) fn send_request(&mut self, req: &[u8]) -> io::Result<(u16, &[u8])> {
        // Attempt reuse of an existing keep-alive connection; if the server
        // closed it while idle (0 response bytes read), transparently reconnect once.
        let outcome = if self.stream.is_some() {
            match self.exchange_once(req) {
                Ok(ok) => Ok(ok),
                Err((e, true)) if is_idle_close(&e) => {
                    self.stream = None;
                    self.connect()?;
                    self.exchange_once(req).map_err(|(err, _)| {
                        self.stream = None;
                        err
                    })
                }
                Err((e, _)) => {
                    self.stream = None;
                    Err(e)
                }
            }
        } else {
            self.connect()?;
            self.exchange_once(req).map_err(|(err, _)| {
                self.stream = None;
                err
            })
        };

        outcome.map(|(status, slice)| {
            let bytes = match slice {
                BodySlice::ReadBuf(range) => &self.read_buf[range],
                BodySlice::ChunkedBuf => &self.chunked_buf[..],
            };
            (status, bytes)
        })
    }

    /// Returns `Err((io_err, before_any_response_bytes))`.
    fn exchange_once(&mut self, req: &[u8]) -> Result<(u16, BodySlice), (io::Error, bool)> {
        let stream = self.stream.as_mut().unwrap();
        if let Err(e) = stream.write_all(req) {
            return Err((e, true));
        }

        self.read_buf.clear();

        // 1. Read until `\r\n\r\n` header terminator.
        let header_end = loop {
            if let Some(pos) = find_header_end(&self.read_buf) {
                break pos;
            }
            if self.read_buf.len() >= MAX_HEADER_BYTES {
                return Err((
                    io::Error::new(ErrorKind::InvalidData, "HTTP response headers too large"),
                    false,
                ));
            }
            match stream.read(&mut self.scratch) {
                Ok(0) => {
                    return Err((
                        io::Error::new(ErrorKind::UnexpectedEof, "EOF reading HTTP headers"),
                        self.read_buf.is_empty(),
                    ));
                }
                Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err((e, self.read_buf.is_empty())),
            }
        };

        let header_str = std::str::from_utf8(&self.read_buf[..header_end - 4]).map_err(|_| {
            (
                io::Error::new(ErrorKind::InvalidData, "non-UTF8 HTTP response headers"),
                false,
            )
        })?;

        let mut lines = header_str.split("\r\n");
        let status_line = lines.next().ok_or_else(|| {
            (
                io::Error::new(ErrorKind::InvalidData, "empty HTTP status line"),
                false,
            )
        })?;
        let mut status_parts = status_line.split_whitespace();
        let version = status_parts.next().unwrap_or("");
        let status: u16 = status_parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                (
                    io::Error::new(ErrorKind::InvalidData, "invalid HTTP status code"),
                    false,
                )
            })?;

        let mut content_length: Option<usize> = None;
        let mut invalid_content_length = false;
        let mut chunked = false;
        let mut keep_alive = !version.eq_ignore_ascii_case("HTTP/1.0");

        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let name = name.trim();
                let val = val.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    match val.parse::<usize>() {
                        Ok(len) => content_length = Some(len),
                        Err(_) => invalid_content_length = true,
                    }
                } else if name.eq_ignore_ascii_case("transfer-encoding") {
                    if contains_ascii_ignore_case(val, "chunked") {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("connection") {
                    if contains_ascii_ignore_case(val, "close") {
                        keep_alive = false;
                    } else if contains_ascii_ignore_case(val, "keep-alive") {
                        keep_alive = true;
                    }
                }
            }
        }

        // 2. Read body per RFC 9112 §6.3 precedence:
        //    bodyless (1xx/204/304) > Transfer-Encoding: chunked > Content-Length > EOF.
        let is_bodyless = (100..200).contains(&status) || status == 204 || status == 304;
        let body_slice = if is_bodyless {
            if self.read_buf.len() > header_end {
                keep_alive = false;
            }
            BodySlice::ReadBuf(header_end..header_end)
        } else if chunked {
            self.chunked_buf.clear();
            let end_cursor = read_chunked_body(
                stream,
                &mut self.read_buf,
                &mut self.scratch,
                &mut self.chunked_buf,
                header_end,
            )
            .map_err(|e| (e, false))?;
            if self.read_buf.len() > end_cursor {
                keep_alive = false;
            }
            BodySlice::ChunkedBuf
        } else if invalid_content_length {
            return Err((
                io::Error::new(ErrorKind::InvalidData, "invalid Content-Length header"),
                false,
            ));
        } else if let Some(cl) = content_length {
            if cl > MAX_BODY_BYTES {
                return Err((
                    io::Error::new(
                        ErrorKind::InvalidData,
                        format!("HTTP response body {cl} exceeds max {MAX_BODY_BYTES}"),
                    ),
                    false,
                ));
            }
            let total_needed = header_end.checked_add(cl).ok_or_else(|| {
                (
                    io::Error::new(ErrorKind::InvalidData, "HTTP Content-Length overflow"),
                    false,
                )
            })?;
            while self.read_buf.len() < total_needed {
                match stream.read(&mut self.scratch) {
                    Ok(0) => {
                        return Err((
                            io::Error::new(ErrorKind::UnexpectedEof, "truncated HTTP body"),
                            false,
                        ));
                    }
                    Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err((e, false)),
                }
            }
            if self.read_buf.len() > total_needed {
                // Unexpected trailing bytes; close connection so framing stays clean.
                keep_alive = false;
            }
            BodySlice::ReadBuf(header_end..total_needed)
        } else {
            keep_alive = false;
            loop {
                if self.read_buf.len().saturating_sub(header_end) > MAX_BODY_BYTES {
                    return Err((
                        io::Error::new(
                            ErrorKind::InvalidData,
                            format!("HTTP response body exceeds max {MAX_BODY_BYTES}"),
                        ),
                        false,
                    ));
                }
                match stream.read(&mut self.scratch) {
                    Ok(0) => break,
                    Ok(n) => self.read_buf.extend_from_slice(&self.scratch[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err((e, false)),
                }
            }
            BodySlice::ReadBuf(header_end..self.read_buf.len())
        };

        if !keep_alive {
            self.stream = None;
        }

        Ok((status, body_slice))
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

pub(super) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn read_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    scratch: &mut [u8; 4096],
    out: &mut Vec<u8>,
    mut cursor: usize,
) -> io::Result<usize> {
    loop {
        // Compact consumed prefix on large chunked streams so read_buf stays bounded.
        if cursor >= 64 * 1024 {
            buf.drain(..cursor);
            cursor = 0;
        }

        // Ensure we have the chunk-size line ending in `\r\n`.
        let line_end = loop {
            if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if buf.len().saturating_sub(cursor) >= MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "chunked size line too large",
                ));
            }
            match stream.read(scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF in chunked header",
                    ));
                }
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };

        let size_line = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid chunk size UTF-8"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid chunk size hex",
            ));
        }
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid chunk size hex"))?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Read optional trailer lines until the empty `\r\n` terminator.
            let trailer_start = cursor;
            loop {
                let trailer_line_end = loop {
                    if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                        break cursor + rel;
                    }
                    if buf.len().saturating_sub(trailer_start) >= MAX_HEADER_BYTES {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "chunked trailers too large",
                        ));
                    }
                    match stream.read(scratch) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                ErrorKind::UnexpectedEof,
                                "EOF in chunked trailers",
                            ));
                        }
                        Ok(n) => buf.extend_from_slice(&scratch[..n]),
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                };
                if trailer_line_end == cursor {
                    return Ok(cursor + 2);
                }
                cursor = trailer_line_end + 2;
            }
        }

        let next_out_len = out
            .len()
            .checked_add(chunk_len)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked body size overflow"))?;
        if next_out_len > MAX_BODY_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("chunked HTTP response body exceeds max {MAX_BODY_BYTES}"),
            ));
        }

        let data_end = cursor
            .checked_add(chunk_len)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked cursor overflow"))?;
        let needed = data_end
            .checked_add(2)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunked cursor overflow"))?;
        while buf.len() < needed {
            match stream.read(scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF in chunked data",
                    ));
                }
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if &buf[data_end..needed] != b"\r\n" {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid chunk terminator (expected CRLF)",
            ));
        }
        out.extend_from_slice(&buf[cursor..data_end]);
        cursor = needed;
    }
}

fn is_idle_close(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
    )
}
