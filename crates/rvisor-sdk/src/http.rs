//! Zero-dependency HTTP/1.1 client with strict RFC 9112 framing and connection pooling.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

use crate::error::{Error, Result};

const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_LINE_BYTES: usize = 1024 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_POOL_SIZE: usize = 16;
const READ_BUF_CAPACITY: usize = 8 * 1024;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;

/// Parsed `http://` base URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ParsedBaseUrl {
    pub raw: String,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub base_path: String,
    pub direct_addr: Option<SocketAddr>,
}

impl ParsedBaseUrl {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidConfig("API URL must not be empty".into()));
        }
        if trimmed.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(Error::InvalidConfig(
                "API URL contains invalid control characters".into(),
            ));
        }

        let rest = if let Some(r) = trimmed.strip_prefix("http://") {
            r
        } else if trimmed.starts_with("https://") {
            return Err(Error::InvalidConfig(
                "https:// URLs are not supported by the zero-dependency HTTP/1.1 client; use http:// or an HTTP local proxy".into(),
            ));
        } else {
            return Err(Error::InvalidConfig(format!(
                "unsupported API URL scheme in `{trimmed}` (expected `http://`)"
            )));
        };

        let (authority, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "missing host in API URL `{trimmed}`"
            )));
        }
        if authority.contains('@') {
            return Err(Error::InvalidConfig(
                "userinfo in API URL is not supported; use RVISOR_API_KEY instead".into(),
            ));
        }

        let (host, port, is_ipv6) = if let Some(after_open) = authority.strip_prefix('[') {
            let close = after_open.find(']').ok_or_else(|| {
                Error::InvalidConfig(format!("unclosed IPv6 literal in API URL `{trimmed}`"))
            })?;
            let host_str = &after_open[..close];
            let tail = &after_open[close + 1..];
            let port = if tail.is_empty() {
                80
            } else if let Some(p_str) = tail.strip_prefix(':') {
                p_str.parse::<u16>().map_err(|_| {
                    Error::InvalidConfig(format!("invalid port `{p_str}` in API URL `{trimmed}`"))
                })?
            } else {
                return Err(Error::InvalidConfig(format!(
                    "invalid authority `{authority}` in API URL `{trimmed}`"
                )));
            };
            (host_str.to_owned(), port, true)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p_str)) if !h.contains(':') => {
                    let port = p_str.parse::<u16>().map_err(|_| {
                        Error::InvalidConfig(format!(
                            "invalid port `{p_str}` in API URL `{trimmed}`"
                        ))
                    })?;
                    (h.to_owned(), port, false)
                }
                _ => (authority.to_owned(), 80, false),
            }
        };

        if host.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "empty host in API URL `{trimmed}`"
            )));
        }
        if port == 0 {
            return Err(Error::InvalidConfig(format!(
                "port must be non-zero in API URL `{trimmed}`"
            )));
        }

        let host_header = match (is_ipv6, port) {
            (true, 80) => format!("[{host}]"),
            (true, p) => format!("[{host}]:{p}"),
            (false, 80) => host.clone(),
            (false, p) => format!("{host}:{p}"),
        };

        let base_path = raw_path.trim_end_matches('/').to_owned();
        if base_path.contains('?') || base_path.contains('#') {
            return Err(Error::InvalidConfig(format!(
                "API base URL must not contain query or fragment: `{trimmed}`"
            )));
        }

        let direct_addr = if is_ipv6 {
            format!("[{host}]:{port}").parse::<SocketAddr>().ok()
        } else {
            format!("{host}:{port}").parse::<SocketAddr>().ok()
        };

        Ok(Self {
            raw: trimmed.trim_end_matches('/').to_owned(),
            host,
            port,
            host_header,
            base_path,
            direct_addr,
        })
    }

    pub(crate) fn join_path(&self, path_and_query: &str) -> String {
        if self.base_path.is_empty() {
            path_and_query.to_owned()
        } else if path_and_query.starts_with('/') {
            format!("{}{}", self.base_path, path_and_query)
        } else {
            format!("{}/{}", self.base_path, path_and_query)
        }
    }
}

/// Raw HTTP/1.1 response returned by [`HttpTransport`].
#[derive(Clone, Debug)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn body_str(&self) -> Result<&str> {
        std::str::from_utf8(&self.body)
            .map_err(|e| Error::Protocol(format!("response body is not valid UTF-8: {e}")))
    }
}

/// HTTP/1.1 transport supporting pooled keep-alive reuse or fresh connections per request.
pub(crate) struct HttpTransport {
    base_url: ParsedBaseUrl,
    api_key: Option<String>,
    connect_timeout: Duration,
    request_timeout: Duration,
    keep_alive: bool,
    pool: Mutex<Vec<BufReader<TcpStream>>>,
}

impl HttpTransport {
    pub(crate) fn new(
        base_url: ParsedBaseUrl,
        api_key: Option<String>,
        connect_timeout: Duration,
        request_timeout: Duration,
        keep_alive: bool,
    ) -> Result<Self> {
        if let Some(ref key) = api_key
            && key.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(Error::InvalidConfig(
                "API key contains invalid control characters".into(),
            ));
        }
        Ok(Self {
            base_url,
            api_key,
            connect_timeout,
            request_timeout,
            keep_alive,
            pool: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url.raw
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    fn is_idempotent(method: &str, extra_headers: &[(&str, &str)]) -> bool {
        matches!(method, "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS")
            || extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("idempotency-key"))
    }

    pub(crate) fn request(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse> {
        self.request_inner(
            method,
            path_and_query,
            extra_headers,
            body,
            Self::is_idempotent(method, extra_headers),
            self.request_timeout,
        )
    }

    pub(crate) fn request_with_idempotency(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        idempotent: bool,
    ) -> Result<HttpResponse> {
        self.request_inner(
            method,
            path_and_query,
            extra_headers,
            body,
            idempotent,
            self.request_timeout,
        )
    }

    pub(crate) fn request_with_read_timeout(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        read_timeout: Duration,
    ) -> Result<HttpResponse> {
        self.request_inner(
            method,
            path_and_query,
            extra_headers,
            body,
            Self::is_idempotent(method, extra_headers),
            read_timeout,
        )
    }

    fn request_inner(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        idempotent: bool,
        read_timeout: Duration,
    ) -> Result<HttpResponse> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(Error::InvalidInput(
                "request path contains invalid control characters".into(),
            ));
        }
        for &(k, v) in extra_headers {
            if k.bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == b':' || b == 0)
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(Error::InvalidInput(
                    "request header contains invalid characters".into(),
                ));
            }
        }

        let target = self.base_url.join_path(path_and_query);
        let connection = if self.keep_alive {
            "keep-alive"
        } else {
            "close"
        };
        let req_bytes = self.build_request_bytes(method, &target, extra_headers, body, connection);

        if self.keep_alive
            && let Some(pooled) = self.take_pooled(!idempotent)
        {
            match self.exchange(pooled, method, &req_bytes, idempotent, read_timeout) {
                Ok(resp) => return Ok(resp),
                Err(ExchangeError::RetryableStale) => {
                    // Server closed the idle keep-alive socket before processing this request.
                    // Fall through to open a fresh connection once.
                }
                Err(ExchangeError::Fatal(err)) => return Err(err),
            }
        }

        let fresh = self.connect_fresh()?;
        match self.exchange(fresh, method, &req_bytes, false, read_timeout) {
            Ok(resp) => Ok(resp),
            Err(ExchangeError::RetryableStale) => Err(Error::Transport(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed connection before sending response",
            ))),
            Err(ExchangeError::Fatal(err)) => Err(err),
        }
    }

    /// Send an end-to-end idempotent request that retries once on a fresh connection
    /// whenever the response is lost — whether attempt 0 used a pooled keep-alive socket
    /// or a fresh connection.
    pub(crate) fn request_retry_lost_response(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(Error::InvalidInput(
                "request path contains invalid control characters".into(),
            ));
        }
        for &(k, v) in extra_headers {
            if k.bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == b':' || b == 0)
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(Error::InvalidInput(
                    "request header contains invalid characters".into(),
                ));
            }
        }

        let target = self.base_url.join_path(path_and_query);
        let connection = if self.keep_alive {
            "keep-alive"
        } else {
            "close"
        };
        let req_bytes = self.build_request_bytes(method, &target, extra_headers, body, connection);

        let first = if self.keep_alive {
            match self.take_pooled(false) {
                Some(pooled) => pooled,
                None => self.connect_fresh()?,
            }
        } else {
            self.connect_fresh()?
        };

        match self.exchange(first, method, &req_bytes, true, self.request_timeout) {
            Ok(resp) => return Ok(resp),
            Err(ExchangeError::RetryableStale) => {}
            Err(ExchangeError::Fatal(Error::Transport(ref err))) if is_stale_socket_err(err) => {}
            Err(ExchangeError::Fatal(Error::Protocol(ref msg)))
                if msg.starts_with("unexpected EOF") || msg.starts_with("truncated ") => {}
            Err(ExchangeError::Fatal(err)) => return Err(err),
        }

        let fresh = self.connect_fresh()?;
        match self.exchange(fresh, method, &req_bytes, false, self.request_timeout) {
            Ok(resp) => Ok(resp),
            Err(ExchangeError::RetryableStale) => Err(Error::Transport(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed connection before sending response",
            ))),
            Err(ExchangeError::Fatal(err)) => Err(err),
        }
    }

    /// `GET` asking to switch to `protocol`, on a fresh connection that never joins the pool.
    /// Returns the connection after a `101`, or the server's ordinary answer.
    pub(crate) fn upgrade(
        &self,
        path_and_query: &str,
        protocol: &str,
    ) -> Result<std::result::Result<BufReader<TcpStream>, HttpResponse>> {
        self.upgrade_request(
            "GET",
            path_and_query,
            protocol,
            &[("Upgrade", protocol)],
            None,
        )
        .map(|result| result.map(|(reader, _)| reader))
    }

    pub(crate) fn upgrade_request(
        &self,
        method: &str,
        path: &str,
        protocol: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<std::result::Result<(BufReader<TcpStream>, HttpResponse), HttpResponse>> {
        let target = self.base_url.join_path(path);
        let req_bytes = self.build_request_bytes(method, &target, headers, body, "Upgrade");
        let mut reader = self.connect_fresh()?;
        reader.get_mut().write_all(&req_bytes)?;
        let (resp, _) = match read_http_response(&mut reader, method, false) {
            Ok(r) => r,
            Err(ExchangeError::Fatal(err)) => return Err(err),
            Err(ExchangeError::RetryableStale) => {
                return Err(Error::Transport(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed connection before sending response",
                )));
            }
        };
        if resp.status != 101 {
            return Ok(Err(resp));
        }
        if !resp
            .header("upgrade")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(protocol))
        {
            return Err(Error::Protocol(format!(
                "server switched to `{}`, not `{protocol}`",
                resp.header("upgrade").unwrap_or("")
            )));
        }
        Ok(Ok((reader, resp)))
    }

    /// Open a streaming HTTP/1.1 response on a fresh connection outside the pool.
    ///
    /// Returns `Ok(Ok(stream))` on HTTP 200, or `Ok(Err(resp))` for any non-200 response so
    /// callers can route structured API errors through `ensure_success`.
    pub(crate) fn request_stream(
        &self,
        method: &str,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<std::result::Result<HttpStreamReader, HttpResponse>> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(Error::InvalidInput(
                "request path contains invalid control characters".into(),
            ));
        }
        for &(k, v) in extra_headers {
            if k.bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == b':' || b == 0)
                || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(Error::InvalidInput(
                    "request header contains invalid characters".into(),
                ));
            }
        }

        let target = self.base_url.join_path(path_and_query);
        let req_bytes = self.build_request_bytes(method, &target, extra_headers, body, "close");
        let mut reader = self.connect_fresh()?;
        reader.get_mut().write_all(&req_bytes)?;
        let head = match read_http_head(&mut reader, false) {
            Ok(h) => h,
            Err(ExchangeError::Fatal(err)) => return Err(err),
            Err(ExchangeError::RetryableStale) => {
                return Err(Error::Transport(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed connection before sending response",
                )));
            }
        };

        if head.status != 200 {
            let body = read_http_body(&mut reader, method, &head).map_err(|e| match e {
                ExchangeError::Fatal(err) => err,
                ExchangeError::RetryableStale => Error::Transport(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed connection before sending response",
                )),
            })?;
            return Ok(Err(HttpResponse {
                status: head.status,
                headers: head.headers,
                body,
            }));
        }

        // Long-lived event streams (watch, exec/stream) may stay idle between events.
        reader.get_ref().set_read_timeout(None)?;
        let stream_body = if head.is_chunked {
            HttpStreamBody::Chunked {
                reader,
                remaining_in_chunk: 0,
                eof: false,
            }
        } else if let Some(len) = head.content_length {
            HttpStreamBody::ContentLength {
                reader,
                remaining: len,
            }
        } else {
            HttpStreamBody::CloseDelimited { reader }
        };
        Ok(Ok(HttpStreamReader::new(stream_body)))
    }

    fn build_request_bytes(
        &self,
        method: &str,
        target: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        connection: &str,
    ) -> Vec<u8> {
        let body_bytes = body.unwrap_or(&[]);
        let mut buf = Vec::with_capacity(256 + body_bytes.len());
        let mut has_accept = false;
        let mut has_content_type = false;
        let mut has_binary_version = false;
        for &(k, _) in extra_headers {
            if k.eq_ignore_ascii_case("accept") {
                has_accept = true;
            } else if k.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            } else if k
                .eq_ignore_ascii_case(rvisor_protocol::constraints::X_RVISOR_BINARY_VERSION_HEADER)
            {
                has_binary_version = true;
            }
        }
        let _ = write!(
            buf,
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rvisor-sdk/0.1.0\r\n",
            self.base_url.host_header
        );
        if !has_accept {
            buf.extend_from_slice(b"Accept: application/json\r\n");
        }
        if let Some(ref key) = self.api_key {
            let _ = write!(buf, "Authorization: Bearer {key}\r\n");
        }
        for &(k, v) in extra_headers {
            let _ = write!(buf, "{k}: {v}\r\n");
        }
        if !has_binary_version {
            let _ = write!(
                buf,
                "{}: {}\r\n",
                rvisor_protocol::constraints::X_RVISOR_BINARY_VERSION_HEADER,
                rvisor_protocol::BINARY_VERSION_TAG
            );
        }
        if !body_bytes.is_empty() && !has_content_type {
            buf.extend_from_slice(b"Content-Type: application/json\r\n");
        }
        if !body_bytes.is_empty() || method == "POST" || method == "PUT" || method == "PATCH" {
            let _ = write!(buf, "Content-Length: {}\r\n", body_bytes.len());
        }
        let _ = write!(buf, "Connection: {connection}\r\n\r\n");
        buf.extend_from_slice(body_bytes);
        buf
    }

    fn take_pooled(&self, skip_closed: bool) -> Option<BufReader<TcpStream>> {
        loop {
            let reader = self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
            if !skip_closed || !closed_by_peer(reader.get_ref()) {
                return Some(reader);
            }
        }
    }

    fn return_pooled(&self, reader: BufReader<TcpStream>) {
        if !self.keep_alive || !reader.buffer().is_empty() {
            return;
        }
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_POOL_SIZE {
            guard.push(reader);
        }
    }

    fn connect_fresh(&self) -> Result<BufReader<TcpStream>> {
        let stream = if let Some(addr) = self.base_url.direct_addr {
            TcpStream::connect_timeout(&addr, self.connect_timeout)?
        } else {
            let addrs: Vec<SocketAddr> = (self.base_url.host.as_str(), self.base_url.port)
                .to_socket_addrs()?
                .collect();
            if addrs.is_empty() {
                return Err(Error::Transport(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!(
                        "could not resolve host `{}:{}`",
                        self.base_url.host, self.base_url.port
                    ),
                )));
            }
            let mut last_err = None;
            let mut connected = None;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, self.connect_timeout) {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            match connected {
                Some(s) => s,
                None => {
                    return Err(Error::Transport(last_err.unwrap_or_else(|| {
                        io::Error::new(io::ErrorKind::ConnectionRefused, "connection failed")
                    })));
                }
            }
        };

        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(self.request_timeout))?;
        stream.set_write_timeout(Some(self.request_timeout))?;
        Ok(BufReader::with_capacity(READ_BUF_CAPACITY, stream))
    }

    fn exchange(
        &self,
        mut reader: BufReader<TcpStream>,
        method: &str,
        req_bytes: &[u8],
        retryable: bool,
        read_timeout: Duration,
    ) -> std::result::Result<HttpResponse, ExchangeError> {
        if let Err(err) = reader.get_mut().write_all(req_bytes) {
            if retryable && is_stale_socket_err(&err) {
                return Err(ExchangeError::RetryableStale);
            }
            return Err(ExchangeError::Fatal(Error::Transport(err)));
        }

        let restore_timeout = read_timeout != self.request_timeout;
        if restore_timeout && let Err(err) = reader.get_ref().set_read_timeout(Some(read_timeout)) {
            return Err(ExchangeError::Fatal(Error::Transport(err)));
        }

        let (resp, can_reuse) = read_http_response(&mut reader, method, retryable)?;
        if can_reuse
            && (!restore_timeout
                || reader
                    .get_ref()
                    .set_read_timeout(Some(self.request_timeout))
                    .is_ok())
        {
            self.return_pooled(reader);
        }
        Ok(resp)
    }
}

enum ExchangeError {
    RetryableStale,
    Fatal(Error),
}

fn closed_by_peer(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let pending =
        !matches!(stream.peek(&mut [0u8; 1]), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock);
    stream.set_nonblocking(false).is_err() || pending
}

fn is_stale_socket_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

fn map_line_io_err(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::InvalidData {
        Error::Protocol(err.to_string())
    } else {
        Error::Transport(err)
    }
}

fn read_exact_incremental<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    len: usize,
    truncated_label: &str,
) -> Result<()> {
    out.reserve(len.min(MAX_INITIAL_BODY_ALLOC));
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => {
                return Err(Error::Protocol(format!(
                    "truncated {truncated_label} (expected {len} bytes, {remaining} remaining)"
                )));
            }
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Transport(e)),
        }
    }
    Ok(())
}

enum HttpStreamBody {
    Chunked {
        reader: BufReader<TcpStream>,
        remaining_in_chunk: usize,
        eof: bool,
    },
    ContentLength {
        reader: BufReader<TcpStream>,
        remaining: usize,
    },
    CloseDelimited {
        reader: BufReader<TcpStream>,
    },
}

impl Read for HttpStreamBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Chunked {
                reader,
                remaining_in_chunk,
                eof,
            } => {
                if *eof {
                    return Ok(0);
                }
                if *remaining_in_chunk == 0 {
                    let mut line = Vec::with_capacity(64);
                    let n = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF while reading HTTP chunk size",
                        ));
                    }
                    let size_line = std::str::from_utf8(trim_crlf(&line)).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP chunk size line")
                    })?;
                    let hex_part = size_line
                        .split_once(';')
                        .map_or(size_line, |(h, _)| h)
                        .trim();
                    if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size `{hex_part}`"),
                        ));
                    }
                    let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size `{hex_part}`"),
                        )
                    })?;
                    if chunk_len == 0 {
                        let mut trailer_lines = 0usize;
                        loop {
                            line.clear();
                            let tn = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES)?;
                            if tn == 0 {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "unexpected EOF while reading chunked trailer terminator",
                                ));
                            }
                            if trim_crlf(&line).is_empty() {
                                break;
                            }
                            trailer_lines += 1;
                            if trailer_lines > MAX_HEADER_COUNT {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "too many HTTP chunk trailers",
                                ));
                            }
                        }
                        *eof = true;
                        return Ok(0);
                    }
                    *remaining_in_chunk = chunk_len;
                }

                let to_read = buf.len().min(*remaining_in_chunk);
                let n = reader.read(&mut buf[..to_read])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated HTTP chunk payload",
                    ));
                }
                *remaining_in_chunk -= n;
                if *remaining_in_chunk == 0 {
                    let mut crlf = [0u8; 2];
                    reader.read_exact(&mut crlf[..1]).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("missing line ending after HTTP chunk: {e}"),
                        )
                    })?;
                    if crlf[0] == b'\r' {
                        reader.read_exact(&mut crlf[1..2]).map_err(|e| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("missing LF after CR in HTTP chunk: {e}"),
                            )
                        })?;
                        if crlf[1] != b'\n' {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "malformed CRLF terminator after HTTP chunk",
                            ));
                        }
                    } else if crlf[0] != b'\n' {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "missing CRLF terminator after HTTP chunk payload",
                        ));
                    }
                }
                Ok(n)
            }
            Self::ContentLength { reader, remaining } => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let to_read = buf.len().min(*remaining);
                let n = reader.read(&mut buf[..to_read])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated HTTP response body",
                    ));
                }
                *remaining -= n;
                Ok(n)
            }
            Self::CloseDelimited { reader } => reader.read(buf),
        }
    }
}

/// Line-oriented NDJSON / SSE stream reader over an HTTP/1.1 response body.
pub(crate) struct HttpStreamReader {
    reader: BufReader<HttpStreamBody>,
    line_buf: Vec<u8>,
    finished: bool,
}

impl HttpStreamReader {
    fn new(body: HttpStreamBody) -> Self {
        Self {
            reader: BufReader::with_capacity(READ_BUF_CAPACITY, body),
            line_buf: Vec::with_capacity(256),
            finished: false,
        }
    }

    /// Read the next non-empty JSON payload line from an NDJSON or SSE stream.
    ///
    /// Skips blank lines, SSE comments (`:...`), and SSE control fields (`event:`, `id:`,
    /// `retry:`), strips `data:` prefixes, and flushes any trailing line without `\n` at EOF.
    pub(crate) fn next_event_line(&mut self) -> Result<Option<String>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            self.line_buf.clear();
            let n = match read_line_limited(
                &mut self.reader,
                &mut self.line_buf,
                MAX_STREAM_LINE_BYTES,
            ) {
                Ok(n) => n,
                Err(err) => {
                    self.finished = true;
                    return Err(map_line_io_err(err));
                }
            };
            if n == 0 {
                self.finished = true;
                return Ok(None);
            }
            let raw = match std::str::from_utf8(trim_crlf(&self.line_buf)) {
                Ok(s) => s,
                Err(err) => {
                    self.finished = true;
                    return Err(Error::Protocol(format!(
                        "non-UTF-8 event stream line: {err}"
                    )));
                }
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("data:") {
                let payload = rest.trim();
                if payload.is_empty() {
                    continue;
                }
                return Ok(Some(payload.to_owned()));
            }
            if trimmed.starts_with("event:")
                || trimmed.starts_with("id:")
                || trimmed.starts_with("retry:")
            {
                continue;
            }
            return Ok(Some(trimmed.to_owned()));
        }
    }
}

struct HttpHead {
    http_minor: u8,
    status: u16,
    headers: Vec<(String, String)>,
    is_chunked: bool,
    has_transfer_encoding: bool,
    content_length: Option<usize>,
    conn_close: bool,
    conn_keep_alive: bool,
}

fn read_http_head<R: BufRead>(
    reader: &mut R,
    retryable: bool,
) -> std::result::Result<HttpHead, ExchangeError> {
    let mut line = Vec::with_capacity(128);
    let mut first_read = true;
    let mut interim_count = 0usize;

    let (http_minor, status, headers) = loop {
        line.clear();
        let n = match read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES) {
            Ok(n) => n,
            Err(err) => {
                if first_read && retryable && is_stale_socket_err(&err) {
                    return Err(ExchangeError::RetryableStale);
                }
                return Err(ExchangeError::Fatal(map_line_io_err(err)));
            }
        };
        if n == 0 {
            if first_read && retryable {
                return Err(ExchangeError::RetryableStale);
            }
            return Err(ExchangeError::Fatal(Error::Transport(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading HTTP status line",
            ))));
        }
        first_read = false;

        let status_line = trim_crlf(&line);
        let (minor, status) = parse_status_line(status_line).map_err(ExchangeError::Fatal)?;

        let mut headers = Vec::new();
        let mut total_bytes = line.len();
        loop {
            line.clear();
            let hn = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES)
                .map_err(|e| ExchangeError::Fatal(map_line_io_err(e)))?;
            if hn == 0 {
                return Err(ExchangeError::Fatal(Error::Protocol(
                    "unexpected EOF while reading HTTP response headers".into(),
                )));
            }
            total_bytes += hn;
            if total_bytes > MAX_TOTAL_HEADER_BYTES {
                return Err(ExchangeError::Fatal(Error::Protocol(
                    "HTTP response headers exceeded maximum allowed size".into(),
                )));
            }
            let trimmed = trim_crlf(&line);
            if trimmed.is_empty() {
                break;
            }
            if headers.len() >= MAX_HEADER_COUNT {
                return Err(ExchangeError::Fatal(Error::Protocol(
                    "HTTP response exceeded maximum header count".into(),
                )));
            }
            let (name, value) = parse_header_line(trimmed).map_err(ExchangeError::Fatal)?;
            headers.push((name, value));
        }

        // Skip interim 1xx responses (e.g. 100 Continue) with a hard upper bound.
        if (100..200).contains(&status) && status != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(ExchangeError::Fatal(Error::Protocol(format!(
                    "too many interim 1xx HTTP responses (limit {MAX_INTERIM_RESPONSES})"
                ))));
            }
            continue;
        }
        break (minor, status, headers);
    };

    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut content_length: Option<usize> = None;
    let mut conn_close = false;
    let mut conn_keep_alive = false;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_transfer_encoding {
                return Err(ExchangeError::Fatal(Error::Protocol(
                    "duplicate Transfer-Encoding headers are not permitted".into(),
                )));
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
                return Err(ExchangeError::Fatal(Error::Protocol(format!(
                    "unsupported Transfer-Encoding `{value}`"
                ))));
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ExchangeError::Fatal(Error::Protocol(format!(
                    "invalid Content-Length header `{value}`"
                ))));
            }
            let parsed = trimmed.parse::<usize>().map_err(|_| {
                ExchangeError::Fatal(Error::Protocol(format!(
                    "invalid Content-Length header `{value}`"
                )))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ExchangeError::Fatal(Error::Protocol(format!(
                    "conflicting Content-Length headers ({prev} vs {parsed})"
                ))));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        }
    }

    Ok(HttpHead {
        http_minor,
        status,
        headers,
        is_chunked,
        has_transfer_encoding,
        content_length,
        conn_close,
        conn_keep_alive,
    })
}

fn read_http_body<R: BufRead>(
    reader: &mut R,
    method: &str,
    head: &HttpHead,
) -> std::result::Result<Vec<u8>, ExchangeError> {
    if method.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&head.status)
        || head.status == 204
        || head.status == 304
    {
        Ok(Vec::new())
    } else if head.is_chunked {
        read_chunked_body(reader, MAX_RESPONSE_BODY_BYTES).map_err(ExchangeError::Fatal)
    } else if let Some(len) = head.content_length {
        if len > MAX_RESPONSE_BODY_BYTES {
            return Err(ExchangeError::Fatal(Error::Protocol(format!(
                "HTTP response body length {len} exceeds maximum {MAX_RESPONSE_BODY_BYTES}"
            ))));
        }
        let mut body = Vec::new();
        read_exact_incremental(reader, &mut body, len, "HTTP response body")
            .map_err(ExchangeError::Fatal)?;
        Ok(body)
    } else {
        let mut body = Vec::new();
        let mut limited = reader.take((MAX_RESPONSE_BODY_BYTES + 1) as u64);
        limited
            .read_to_end(&mut body)
            .map_err(|e| ExchangeError::Fatal(Error::Transport(e)))?;
        if body.len() > MAX_RESPONSE_BODY_BYTES {
            return Err(ExchangeError::Fatal(Error::Protocol(format!(
                "close-delimited HTTP response body exceeded maximum {MAX_RESPONSE_BODY_BYTES} bytes"
            ))));
        }
        Ok(body)
    }
}

fn read_http_response<R: BufRead>(
    reader: &mut R,
    method: &str,
    retryable: bool,
) -> std::result::Result<(HttpResponse, bool), ExchangeError> {
    let head = read_http_head(reader, retryable)?;
    let mut can_reuse = if head.http_minor >= 1 {
        !head.conn_close
    } else {
        head.conn_keep_alive && !head.conn_close
    };

    // Never reuse a connection where both Transfer-Encoding and Content-Length appeared,
    // or where protocol switching (101) occurred.
    if (head.has_transfer_encoding && head.content_length.is_some()) || head.status == 101 {
        can_reuse = false;
    }

    let is_close_delimited = !method.eq_ignore_ascii_case("HEAD")
        && !(100..200).contains(&head.status)
        && head.status != 204
        && head.status != 304
        && !head.is_chunked
        && head.content_length.is_none();
    if is_close_delimited {
        can_reuse = false;
    }

    let body = read_http_body(reader, method, &head)?;

    Ok((
        HttpResponse {
            status: head.status,
            headers: head.headers,
            body,
        },
        can_reuse,
    ))
}

fn parse_status_line(line: &[u8]) -> Result<(u8, u16)> {
    let s = std::str::from_utf8(line)
        .map_err(|_| Error::Protocol("non-UTF-8 HTTP status line".into()))?;
    let mut parts = s.splitn(3, ' ');
    let version = parts
        .next()
        .ok_or_else(|| Error::Protocol(format!("malformed HTTP status line `{s}`")))?;
    let code_str = parts
        .next()
        .ok_or_else(|| Error::Protocol(format!("missing status code in HTTP line `{s}`")))?;

    let minor = match version {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        other => {
            return Err(Error::Protocol(format!(
                "unsupported HTTP version `{other}`"
            )));
        }
    };

    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Protocol(format!(
            "invalid HTTP status code `{code_str}`"
        )));
    }
    let status = code_str
        .parse::<u16>()
        .map_err(|_| Error::Protocol(format!("invalid HTTP status code `{code_str}`")))?;
    Ok((minor, status))
}

fn parse_header_line(line: &[u8]) -> Result<(String, String)> {
    let s = std::str::from_utf8(line)
        .map_err(|_| Error::Protocol("non-UTF-8 HTTP header line".into()))?;
    let (name, value) = s
        .split_once(':')
        .ok_or_else(|| Error::Protocol(format!("malformed HTTP header line `{s}`")))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Protocol("empty HTTP header name".into()));
    }
    Ok((name.to_owned(), value.trim().to_owned()))
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n =
            read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES).map_err(map_line_io_err)?;
        if n == 0 {
            return Err(Error::Protocol(
                "unexpected EOF while reading HTTP chunk size".into(),
            ));
        }
        let size_line = std::str::from_utf8(trim_crlf(&line))
            .map_err(|_| Error::Protocol("non-UTF-8 HTTP chunk size line".into()))?;
        let hex_part = size_line
            .split_once(';')
            .map_or(size_line, |(h, _)| h)
            .trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Protocol(format!(
                "invalid HTTP chunk size `{hex_part}`"
            )));
        }
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| Error::Protocol(format!("invalid HTTP chunk size `{hex_part}`")))?;

        if chunk_len == 0 {
            // Drain trailer headers until terminating blank line.
            let mut trailer_lines = 0usize;
            loop {
                line.clear();
                let tn = read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES)
                    .map_err(map_line_io_err)?;
                if tn == 0 {
                    return Err(Error::Protocol(
                        "unexpected EOF while reading chunked trailer terminator".into(),
                    ));
                }
                if trim_crlf(&line).is_empty() {
                    break;
                }
                trailer_lines += 1;
                if trailer_lines > MAX_HEADER_COUNT {
                    return Err(Error::Protocol("too many HTTP chunk trailers".into()));
                }
            }
            break;
        }

        let new_len = body
            .len()
            .checked_add(chunk_len)
            .ok_or_else(|| Error::Protocol("HTTP chunked body size overflow".into()))?;
        if new_len > max_bytes {
            return Err(Error::Protocol(format!(
                "HTTP chunked body exceeded maximum {max_bytes} bytes"
            )));
        }

        read_exact_incremental(reader, &mut body, chunk_len, "HTTP chunk payload")?;

        // Expect terminating CRLF (or LF) after chunk data.
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf[..1])
            .map_err(|e| Error::Protocol(format!("missing line ending after HTTP chunk: {e}")))?;
        if crlf[0] == b'\r' {
            reader
                .read_exact(&mut crlf[1..2])
                .map_err(|e| Error::Protocol(format!("missing LF after CR in HTTP chunk: {e}")))?;
            if crlf[1] != b'\n' {
                return Err(Error::Protocol(
                    "malformed CRLF terminator after HTTP chunk".into(),
                ));
            }
        } else if crlf[0] != b'\n' {
            return Err(Error::Protocol(
                "missing CRLF terminator after HTTP chunk payload".into(),
            ));
        }
    }
    Ok(body)
}

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Read up to `max_len` bytes ending at `\n` (inclusive).
pub(crate) fn read_line_limited<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP line exceeded maximum allowed length",
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = buf.len();
        if total + take > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP line exceeded maximum allowed length",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        total += take;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn non_idempotent_request_skips_a_pooled_socket_the_peer_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut body_len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        body_len = v.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; body_len]).unwrap();
                reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                    )
                    .unwrap();
            }
        });

        let url = ParsedBaseUrl::parse(&format!("http://{addr}")).unwrap();
        let timeout = Duration::from_secs(10);
        let transport = HttpTransport::new(url, None, timeout, timeout, true).unwrap();
        assert_eq!(
            transport
                .request("GET", "/healthz", &[], None)
                .unwrap()
                .status,
            200
        );
        {
            let pool = transport.pool.lock().unwrap();
            assert_eq!(pool.len(), 1);
            assert_eq!(pool[0].get_ref().peek(&mut [0u8; 1]).unwrap(), 0);
        }
        let resp = transport.request(
            "POST",
            "/v1/sandboxes/job-0000000000000001/exec",
            &[],
            Some(b"{}"),
        );
        assert_eq!(resp.unwrap().status, 200);
        server.join().unwrap();
    }

    #[test]
    fn request_with_read_timeout_restores_pooled_socket_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut body_len = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    body_len = v.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; body_len]).unwrap();
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n{}",
                )
                .unwrap();
        });

        let url = ParsedBaseUrl::parse(&format!("http://{addr}")).unwrap();
        let connect_timeout = Duration::from_secs(2);
        let request_timeout = Duration::from_secs(5);
        let transport =
            HttpTransport::new(url, None, connect_timeout, request_timeout, true).unwrap();
        let resp = transport
            .request_with_read_timeout(
                "POST",
                "/v1/sandboxes/job-0000000000000001/exec",
                &[],
                Some(b"{}"),
                Duration::from_secs(120),
            )
            .unwrap();
        assert_eq!(resp.status, 200);
        {
            let pool = transport.pool.lock().unwrap();
            assert_eq!(pool.len(), 1);
            assert_eq!(
                pool[0].get_ref().read_timeout().unwrap(),
                Some(request_timeout)
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn stream_reader_marks_finished_after_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for payload in [
                &b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZ\r\n"[..],
                &b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: 3\r\nConnection: close\r\n\r\n\xff\xfe\n"[..],
            ] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                reader.get_mut().write_all(payload).unwrap();
            }
        });

        let url = ParsedBaseUrl::parse(&format!("http://{addr}")).unwrap();
        let timeout = Duration::from_secs(5);
        let transport = HttpTransport::new(url, None, timeout, timeout, false).unwrap();

        for _ in 0..2 {
            let mut stream = transport
                .request_stream("GET", "/events", &[], None)
                .unwrap()
                .expect("expected 200 stream");
            assert!(matches!(stream.next_event_line(), Err(Error::Protocol(_))));
            assert!(matches!(stream.next_event_line(), Ok(None)));
        }

        server.join().unwrap();
    }
}
