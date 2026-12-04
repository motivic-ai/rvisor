//! Synchronous TLS 1.3 mTLS HTTP/1.1 client for `rvisor-infra-registry`.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls_pki_types::{CertificateDer, ServerName};

use crate::error::RegistryError;

use super::wire::find_header_end;
use super::{MAX_BODY_BYTES, MAX_HEADER_BYTES};

/// Parsed HTTP/1.1 response received over mTLS by [`RegistryMtlsClient`].
#[derive(Clone, Debug)]
pub struct MtlsHttpResponse {
    pub status: u16,
    pub reason: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub peer_certificates: Vec<CertificateDer<'static>>,
}

impl MtlsHttpResponse {
    /// Returns the server's peer certificate chain presented during the TLS 1.3 handshake.
    pub fn peer_certificates(&self) -> &[CertificateDer<'static>] {
        &self.peer_certificates
    }
}

/// Synchronous mTLS 1.3 HTTP/1.1 client for [`super::RegistryHttpServer`].
#[derive(Clone)]
pub struct RegistryMtlsClient {
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tls_config: Arc<rustls::ClientConfig>,
    timeout: Duration,
}

impl RegistryMtlsClient {
    /// Construct a new synchronous mTLS HTTP/1.1 client targeting `addr`.
    pub fn new(
        addr: SocketAddr,
        server_name: ServerName<'static>,
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> Result<Self, RegistryError> {
        if timeout.is_zero() {
            return Err(RegistryError::InvalidInput(
                "mTLS HTTP client timeout must be non-zero".into(),
            ));
        }
        Ok(Self {
            addr,
            server_name,
            tls_config,
            timeout,
        })
    }

    /// Execute a single HTTP/1.1 request over a fresh TLS 1.3 mTLS connection.
    pub fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> Result<MtlsHttpResponse, RegistryError> {
        send_mtls_http_request(
            self.addr,
            self.server_name.clone(),
            Arc::clone(&self.tls_config),
            method,
            path_and_query,
            body,
            self.timeout,
        )
    }
}

/// Execute a single synchronous HTTP/1.1 request over TLS 1.3 mTLS against
/// [`super::RegistryHttpServer`].
pub fn send_mtls_http_request(
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tls_config: Arc<rustls::ClientConfig>,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<MtlsHttpResponse, RegistryError> {
    if timeout.is_zero() {
        return Err(RegistryError::InvalidInput(
            "mTLS HTTP client timeout must be non-zero".into(),
        ));
    }
    if method.is_empty()
        || method
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(RegistryError::InvalidInput(format!(
            "invalid HTTP method {method:?}"
        )));
    }
    if !path_and_query.starts_with('/')
        || path_and_query
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(RegistryError::InvalidInput(format!(
            "invalid HTTP request target {path_and_query:?}"
        )));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(RegistryError::InvalidInput(format!(
            "HTTP request body exceeds {MAX_BODY_BYTES} bytes"
        )));
    }

    let deadline = Instant::now() + timeout;
    let stream = TcpStream::connect_timeout(&addr, timeout)?;

    let conn = rustls::ClientConnection::new(tls_config, server_name)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);

    while tls_stream.conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "registry mTLS client handshake timed out",
            )
            .into());
        }
        tls_stream.sock.set_read_timeout(Some(rem))?;
        tls_stream.sock.set_write_timeout(Some(rem))?;
        match tls_stream.conn.complete_io(&mut tls_stream.sock) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during registry mTLS client handshake",
                )
                .into());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("registry mTLS client handshake timed out: {err}"),
                )
                .into());
            }
            Err(err) => return Err(err.into()),
        }
    }

    let io_rem = deadline.saturating_duration_since(Instant::now());
    if io_rem.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "registry mTLS request timed out after handshake",
        )
        .into());
    }
    tls_stream.sock.set_read_timeout(Some(io_rem))?;
    tls_stream.sock.set_write_timeout(Some(io_rem))?;

    let header = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    tls_stream.write_all(header.as_bytes())?;
    if !body.is_empty() {
        tls_stream.write_all(body)?;
    }
    tls_stream.flush()?;

    let (status, reason, content_type, resp_body) = read_http_response(&mut tls_stream)?;
    let peer_certificates = tls_stream
        .conn
        .peer_certificates()
        .map(|certs| certs.iter().map(|c| c.clone().into_owned()).collect())
        .unwrap_or_default();

    tls_stream.conn.send_close_notify();
    let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);

    Ok(MtlsHttpResponse {
        status,
        reason,
        content_type,
        body: resp_body,
        peer_certificates,
    })
}

pub(crate) fn read_http_response<R: Read>(
    stream: &mut R,
) -> Result<(u16, String, String, Vec<u8>), RegistryError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            if pos > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceed limit",
                )
                .into());
            }
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES + 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceed limit",
            )
            .into());
        }
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF before HTTP response headers",
            )
            .into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response headers are not valid UTF-8",
        )
    })?;

    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "empty HTTP response status line",
        )
    })?;
    let mut status_parts = status_line.splitn(3, ' ');
    let version = status_parts.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing HTTP response version")
    })?;
    if !version.starts_with("HTTP/1.") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported HTTP response version {version:?}"),
        )
        .into());
    }
    let status_str = status_parts.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing HTTP response status")
    })?;
    let status: u16 = status_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid HTTP response status {status_str:?}"),
        )
    })?;
    let reason = status_parts.next().unwrap_or("").to_owned();

    let mut content_length: Option<usize> = None;
    let mut content_type = String::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed HTTP response header line",
            )
            .into());
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported Transfer-Encoding in registry HTTP response",
            )
            .into());
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed = val.parse::<usize>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid Content-Length in HTTP response",
                )
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting Content-Length headers in HTTP response",
                )
                .into());
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        }
    }

    let body_start = header_end + 4;
    let body = match content_length {
        Some(len) => {
            if len > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                )
                .into());
            }
            let mut body = Vec::with_capacity(len);
            if buf.len() > body_start {
                let already = &buf[body_start..];
                let take = already.len().min(len);
                body.extend_from_slice(&already[..take]);
            }
            while body.len() < len {
                let remaining = len - body.len();
                let to_read = remaining.min(chunk.len());
                let n = match stream.read(&mut chunk[..to_read]) {
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err.into()),
                };
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading HTTP response body",
                    )
                    .into());
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body
        }
        None => {
            let mut body = Vec::new();
            if buf.len() > body_start {
                body.extend_from_slice(&buf[body_start..]);
            }
            if body.len() > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                )
                .into());
            }
            loop {
                let n = match stream.read(&mut chunk) {
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err.into()),
                };
                if n == 0 {
                    break;
                }
                if body.len().saturating_add(n) > MAX_BODY_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                    )
                    .into());
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body
        }
    };

    Ok((status, reason, content_type, body))
}
