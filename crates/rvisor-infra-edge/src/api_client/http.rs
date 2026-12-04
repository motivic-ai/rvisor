use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

use rvisor_protocol::JobId;

use crate::router::SandboxLocation;

use super::config::ApiClientConfig;
use super::parsers::{api_error, parse_location};
use super::types::ApiClientError;
use super::watcher::WatcherShared;

/// Maximum HTTP response header section size accepted from the API server (64 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Maximum HTTP response body size accepted from the API server (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

// ===========================================================================
// 8. Pure-Std HTTP/1.1 Transport
// ===========================================================================

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    pub(super) retry_after_secs: Option<u64>,
}

pub(crate) struct HttpApiClient {
    config: ApiClientConfig,
}

impl HttpApiClient {
    pub(crate) fn new(config: ApiClientConfig) -> Self {
        Self { config }
    }

    pub(crate) fn fetch_location(
        &self,
        job_id: JobId,
        register_stream: impl FnOnce(&TcpStream) -> bool,
    ) -> Result<Option<SandboxLocation>, ApiClientError> {
        let resp = self.request_abortable(
            "GET",
            &format!("/v1/internal/locations/{job_id}"),
            None,
            self.config
                .bearer_token
                .as_deref()
                .or(self.config.signer_token.as_deref()),
            self.config.io_timeout,
            register_stream,
            || (),
        )?;
        match resp.status {
            200 => parse_location(job_id, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(api_error(status, "location_lookup".into(), None)),
        }
    }

    fn build_request_head(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
    ) -> Result<String, ApiClientError> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "request path contains CR/LF/NUL".into(),
            ));
        }
        if let Some(tok) = auth_token
            && tok.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "authorization token contains CR/LF/NUL".into(),
            ));
        }

        let mut req_head = String::with_capacity(256);
        let _ = write!(
            req_head,
            "{method} {path_and_query} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.config.base_addr
        );
        if let Some(tok) = auth_token {
            let _ = write!(req_head, "Authorization: Bearer {tok}\r\n");
        }
        if let Some(b) = body {
            let _ = write!(
                req_head,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            );
        }
        req_head.push_str("\r\n");
        Ok(req_head)
    }

    pub(super) fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
    ) -> Result<HttpResponse, ApiClientError> {
        let req_head = self.build_request_head(method, path_and_query, body, auth_token)?;

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls
                .connect(
                    self.config.base_addr,
                    self.config.connect_timeout,
                    io_timeout,
                )
                .map_err(|e| {
                    ApiClientError::Io(format!("mTLS connect {}: {e}", self.config.base_addr))
                })?;
            write_http_request(&mut tls_stream, &req_head, body)?;
            read_http_response(&mut tls_stream)
        } else {
            let mut stream =
                TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                    .map_err(|e| {
                        ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                    })?;
            let _ = stream.set_nodelay(true);
            stream
                .set_read_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
            stream
                .set_write_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;
            write_http_request(&mut stream, &req_head, body)?;
            read_http_response(&mut stream)
        }
    }

    pub(super) fn request_cancellable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        shared: &WatcherShared,
    ) -> Option<HttpResponse> {
        let req_head = self
            .build_request_head(method, path_and_query, body, auth_token)
            .ok()?;
        {
            let st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                return None;
            }
        }

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout).ok()?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(io_timeout)).ok()?;
        stream.set_write_timeout(Some(io_timeout)).ok()?;

        {
            let mut st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                let _ = stream.shutdown(Shutdown::Both);
                return None;
            }
            st.active_stream = stream.try_clone().ok();
        }

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).ok()?;
            write_http_request(&mut tls_stream, &req_head, body).ok()?;
            read_http_response(&mut tls_stream).ok()
        } else {
            write_http_request(&mut stream, &req_head, body).ok()?;
            read_http_response(&mut stream).ok()
        }
    }

    /// Execute one HTTP request, letting `register_stream` record a clone of the live socket so
    /// shutdown can abort it immediately; `clear_stream` always runs on return.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_abortable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        register_stream: impl FnOnce(&TcpStream) -> bool,
        clear_stream: impl FnOnce(),
    ) -> Result<HttpResponse, ApiClientError> {
        let req_head = self.build_request_head(method, path_and_query, body, auth_token)?;

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                .map_err(|e| {
                    ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                })?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;

        if !register_stream(&stream) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(ApiClientError::Io("request aborted".into()));
        }
        struct ClearGuard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for ClearGuard<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let _clear = ClearGuard(Some(clear_stream));

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).map_err(|e| {
                ApiClientError::Io(format!("mTLS handshake {}: {e}", self.config.base_addr))
            })?;
            write_http_request(&mut tls_stream, &req_head, body)?;
            read_http_response(&mut tls_stream)
        } else {
            write_http_request(&mut stream, &req_head, body)?;
            read_http_response(&mut stream)
        }
    }
}

fn write_http_request<W: Write>(
    stream: &mut W,
    req_head: &str,
    body: Option<&[u8]>,
) -> Result<(), ApiClientError> {
    stream
        .write_all(req_head.as_bytes())
        .map_err(|e| ApiClientError::Io(format!("write request headers: {e}")))?;
    if let Some(b) = body {
        stream
            .write_all(b)
            .map_err(|e| ApiClientError::Io(format!("write request body: {e}")))?;
    }
    stream
        .flush()
        .map_err(|e| ApiClientError::Io(format!("flush request: {e}")))?;
    Ok(())
}

fn read_http_response<R: Read>(stream: &mut R) -> Result<HttpResponse, ApiClientError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // 1. Read until `\r\n\r\n` header terminator.
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(ApiClientError::InvalidResponse(
                "HTTP response headers exceed limit".into(),
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(ApiClientError::InvalidResponse(
                    "unexpected EOF while reading HTTP response headers".into(),
                ));
            }
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ApiClientError::Io(format!("read response headers: {e}"))),
        }
    };

    let header_text = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| ApiClientError::InvalidResponse("non-UTF-8 HTTP response headers".into()))?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("missing HTTP status line".into()))?;
    let status = parse_http_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut retry_after_secs: Option<u64> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ApiClientError::InvalidResponse(format!(
                "malformed HTTP response header line `{line}`"
            )));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value.parse::<usize>().map_err(|_| {
                ApiClientError::InvalidResponse(format!("invalid Content-Length `{value}`"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ApiClientError::InvalidResponse(
                    "conflicting Content-Length headers".into(),
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("retry-after")
            && let Ok(secs) = value.parse::<u64>()
        {
            retry_after_secs = Some(secs);
        }
    }

    let mut tail = raw[header_end + 4..].to_vec();

    let body = if is_chunked {
        decode_chunked_body(stream, &mut tail)?
    } else if let Some(expected) = content_length {
        if expected > MAX_HTTP_BODY_BYTES {
            return Err(ApiClientError::InvalidResponse(format!(
                "response Content-Length {expected} exceeds max {MAX_HTTP_BODY_BYTES}"
            )));
        }
        if tail.len() > expected {
            tail.truncate(expected);
        } else {
            tail.reserve(expected - tail.len());
            while tail.len() < expected {
                let remaining = expected - tail.len();
                let to_read = remaining.min(chunk.len());
                match stream.read(&mut chunk[..to_read]) {
                    Ok(0) => {
                        return Err(ApiClientError::InvalidResponse(format!(
                            "unexpected EOF reading body (got {} of {expected} bytes)",
                            tail.len()
                        )));
                    }
                    Ok(n) => tail.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(ApiClientError::Io(format!("read response body: {e}"))),
                }
            }
        }
        tail
    } else {
        // Read to EOF (safe because we always send `Connection: close`).
        loop {
            if tail.len() > MAX_HTTP_BODY_BYTES {
                return Err(ApiClientError::InvalidResponse(
                    "response body exceeded maximum size".into(),
                ));
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if tail.len() + n > MAX_HTTP_BODY_BYTES {
                        return Err(ApiClientError::InvalidResponse(
                            "response body exceeded maximum size".into(),
                        ));
                    }
                    tail.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ApiClientError::Io(format!("read response body: {e}"))),
            }
        }
        tail
    };

    Ok(HttpResponse {
        status,
        body,
        retry_after_secs,
    })
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_status_line(line: &str) -> Result<u16, ApiClientError> {
    let mut parts = line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("empty HTTP status line".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ApiClientError::InvalidResponse(format!(
            "unsupported HTTP version `{version}`"
        )));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| ApiClientError::InvalidResponse("missing HTTP status code".into()))?;
    let code: u16 = code_str.parse().map_err(|_| {
        ApiClientError::InvalidResponse(format!("invalid HTTP status code `{code_str}`"))
    })?;
    if !(100..=599).contains(&code) {
        return Err(ApiClientError::InvalidResponse(format!(
            "HTTP status code out of range: {code}"
        )));
    }
    Ok(code)
}

fn decode_chunked_body<R: Read>(
    stream: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>, ApiClientError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    let mut fill_until = |stream: &mut R,
                          buf: &mut Vec<u8>,
                          cursor: usize,
                          needed_end: usize|
     -> Result<(), ApiClientError> {
        while buf.len() < needed_end {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(ApiClientError::InvalidResponse(
                        "unexpected EOF in chunked HTTP body".into(),
                    ));
                }
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len().saturating_sub(cursor) > MAX_HTTP_BODY_BYTES + 64 * 1024 {
                        return Err(ApiClientError::InvalidResponse(
                            "chunked response exceeded limit".into(),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ApiClientError::Io(format!("read chunked body: {e}"))),
            }
        }
        Ok(())
    };

    loop {
        // Find `\r\n` ending chunk size line.
        let line_end = loop {
            if let Some(rel) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            fill_until(stream, buf, cursor, buf.len() + 1)?;
        };
        let size_line = std::str::from_utf8(&buf[cursor..line_end])
            .map_err(|_| ApiClientError::InvalidResponse("non-UTF-8 chunk size line".into()))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            ApiClientError::InvalidResponse(format!("invalid chunk size `{hex_part}`"))
        })?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Consume optional trailers ending with `\r\n`.
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(ApiClientError::InvalidResponse(
                "decoded chunked body exceeds max size".into(),
            ));
        }

        let chunk_end = cursor + chunk_len;
        fill_until(stream, buf, cursor, chunk_end + 2)?;
        if &buf[chunk_end..chunk_end + 2] != b"\r\n" {
            return Err(ApiClientError::InvalidResponse(
                "missing CRLF after chunk payload".into(),
            ));
        }
        out.extend_from_slice(&buf[cursor..chunk_end]);
        cursor = chunk_end + 2;

        // Compact already-consumed prefix periodically.
        if cursor > 8192 {
            buf.drain(..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

pub(super) fn percent_encode_query(input: &str) -> String {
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
