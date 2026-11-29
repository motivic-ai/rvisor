//! Pure-Rust TLS 1.2 / 1.3 [`HttpTransport`](crate::HttpTransport) backed by `rustls` (`ring`)
//! and `webpki-roots`, plus minimal pure-Rust PEM certificate decoding (`#![forbid(unsafe_code)]`).

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};

use crate::error::BlobError;
use crate::s3::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT, HttpRequest, HttpResponse, HttpTransport,
    connect_tcp, execute_http_over_stream, validate_request,
};

/// Synchronous HTTP/1.1 + HTTPS (`rustls` + `ring`) [`HttpTransport`] with strict X.509 peer
/// certificate verification.
///
/// Supports both `http://` (plain TCP) and `https://` (TLS over TCP). Certificate verification
/// is **never** disabled: callers either trust Mozilla's WebPKI roots ([`Self::new`]) or supply
/// explicit private CA root certificates ([`Self::with_custom_root_certs_pem`],
/// [`Self::with_custom_root_certs_der`], [`Self::with_tls_config`]).
#[derive(Clone)]
pub struct RustlsHttpTransport {
    connect_timeout: Duration,
    io_timeout: Duration,
    tls_config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for RustlsHttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsHttpTransport")
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .finish()
    }
}

impl Default for RustlsHttpTransport {
    fn default() -> Self {
        Self::new(DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT)
    }
}

impl RustlsHttpTransport {
    /// Construct a transport trusting Mozilla's WebPKI root certificates (`webpki-roots`) with
    /// `rustls`'s `ring` crypto provider.
    pub fn new(connect_timeout: Duration, io_timeout: Duration) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config = build_client_config(roots);
        Self {
            connect_timeout,
            io_timeout,
            tls_config: Arc::new(tls_config),
        }
    }

    /// Construct a transport with a caller-provided [`rustls::ClientConfig`].
    pub fn with_tls_config(
        connect_timeout: Duration,
        io_timeout: Duration,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Self {
        Self {
            connect_timeout,
            io_timeout,
            tls_config,
        }
    }

    /// Construct a transport trusting **only** the provided DER-encoded X.509 root CA
    /// certificates for strict peer verification (ideal for private/local S3 CAs).
    pub fn with_custom_root_certs_der(
        connect_timeout: Duration,
        io_timeout: Duration,
        der_certs: Vec<Vec<u8>>,
    ) -> Result<Self, BlobError> {
        if der_certs.is_empty() {
            return Err(BlobError::InvalidConfig(
                "with_custom_root_certs_der requires at least one root certificate".into(),
            ));
        }
        let mut roots = rustls::RootCertStore::empty();
        for (idx, der) in der_certs.into_iter().enumerate() {
            roots.add(CertificateDer::from(der)).map_err(|e| {
                BlobError::InvalidConfig(format!("invalid DER root certificate #{idx}: {e}"))
            })?;
        }
        let tls_config = build_client_config(roots);
        Ok(Self {
            connect_timeout,
            io_timeout,
            tls_config: Arc::new(tls_config),
        })
    }

    /// Construct a transport trusting **only** the PEM-encoded X.509 root CA certificates in
    /// `pem` (`-----BEGIN CERTIFICATE-----` blocks) for strict peer verification.
    pub fn with_custom_root_certs_pem(
        connect_timeout: Duration,
        io_timeout: Duration,
        pem: &[u8],
    ) -> Result<Self, BlobError> {
        let ders = decode_pem_certificates(pem)?;
        Self::with_custom_root_certs_der(connect_timeout, io_timeout, ders)
    }
}

fn build_client_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default safe TLS protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

enum ClientStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

impl HttpTransport for RustlsHttpTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        let use_tls = if req.scheme.eq_ignore_ascii_case("https") {
            true
        } else if req.scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return Err(BlobError::InvalidConfig(format!(
                "RustlsHttpTransport supports http:// and https:// (got {}://)",
                req.scheme
            )));
        };

        validate_request(&req)?;
        let tcp = connect_tcp(&req.url_host, self.connect_timeout, self.io_timeout)?;

        let stream = if use_tls {
            let host = extract_tls_host(&req.url_host)?;
            let server_name = ServerName::try_from(host.clone()).map_err(|e| {
                BlobError::InvalidConfig(format!("invalid TLS server name {host:?}: {e}"))
            })?;
            let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(|e| {
                    BlobError::Io(io::Error::other(format!(
                        "TLS client connection init failed: {e}"
                    )))
                })?;
            ClientStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            ClientStream::Plain(tcp)
        };

        execute_http_over_stream(stream, &req)
    }
}

/// Extract the bare DNS hostname or unbracketed IP literal from `"host:port"` or `"[::1]:port"`.
pub(crate) fn extract_tls_host(url_host: &str) -> Result<String, BlobError> {
    if let Some(rest) = url_host.strip_prefix('[') {
        let end = rest.find(']').ok_or_else(|| {
            BlobError::InvalidConfig(format!("unclosed IPv6 literal in url_host: {url_host:?}"))
        })?;
        let inner = &rest[..end];
        if inner.is_empty() {
            return Err(BlobError::InvalidConfig(format!(
                "empty IPv6 literal in url_host: {url_host:?}"
            )));
        }
        Ok(inner.to_owned())
    } else if let Some((h, _port)) = url_host.rsplit_once(':') {
        if h.is_empty() {
            return Err(BlobError::InvalidConfig(format!(
                "empty host in url_host: {url_host:?}"
            )));
        }
        Ok(h.to_owned())
    } else if !url_host.is_empty() {
        Ok(url_host.to_owned())
    } else {
        Err(BlobError::InvalidConfig("empty url_host".into()))
    }
}

/// Decode one or more `-----BEGIN CERTIFICATE-----` PEM blocks into DER byte vectors.
///
/// Pure-Rust implementation requiring zero external PEM crates.
pub fn decode_pem_certificates(pem: &[u8]) -> Result<Vec<Vec<u8>>, BlobError> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    let text = std::str::from_utf8(pem)
        .map_err(|e| BlobError::InvalidConfig(format!("PEM input is not valid UTF-8: {e}")))?;

    let mut certs = Vec::new();
    let mut cursor = text;
    while let Some(begin_pos) = cursor.find(BEGIN) {
        let after_begin = &cursor[begin_pos + BEGIN.len()..];
        let Some(end_pos) = after_begin.find(END) else {
            return Err(BlobError::InvalidConfig(
                "unterminated PEM CERTIFICATE block".into(),
            ));
        };
        let b64_block = &after_begin[..end_pos];
        let der = decode_base64_ignoring_ws(b64_block)?;
        if der.is_empty() {
            return Err(BlobError::InvalidConfig(
                "empty PEM CERTIFICATE block".into(),
            ));
        }
        certs.push(der);
        cursor = &after_begin[end_pos + END.len()..];
    }

    if certs.is_empty() {
        return Err(BlobError::InvalidConfig(
            "no -----BEGIN CERTIFICATE----- blocks found in PEM input".into(),
        ));
    }
    Ok(certs)
}

fn decode_base64_ignoring_ws(input: &str) -> Result<Vec<u8>, BlobError> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if !clean.len().is_multiple_of(4) {
        return Err(BlobError::InvalidConfig(format!(
            "invalid PEM base64 length {}",
            clean.len()
        )));
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for (idx, chunk) in clean.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == clean.len();
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(BlobError::InvalidConfig(
                    "invalid PEM base64 padding".into(),
                ));
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err(BlobError::InvalidConfig(
                    "invalid PEM base64 padding".into(),
                ));
            }
            let c = b64_val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64_val(chunk[2])?;
            let d = b64_val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u8, BlobError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(BlobError::InvalidConfig(format!(
            "invalid PEM base64 byte {b:#04x}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_tls_host_handles_dns_ipv4_and_ipv6() {
        assert_eq!(
            extract_tls_host("s3.us-east-1.amazonaws.com:443").unwrap(),
            "s3.us-east-1.amazonaws.com"
        );
        assert_eq!(extract_tls_host("127.0.0.1:9000").unwrap(), "127.0.0.1");
        assert_eq!(extract_tls_host("[::1]:9000").unwrap(), "::1");
        assert_eq!(extract_tls_host("localhost").unwrap(), "localhost");
        assert!(extract_tls_host("").is_err());
        assert!(extract_tls_host("[::1").is_err());

        // Verify ServerName::try_from accepts DNS, IPv4, and IPv6 extracted hosts.
        assert!(ServerName::try_from(extract_tls_host("localhost:9000").unwrap()).is_ok());
        assert!(ServerName::try_from(extract_tls_host("127.0.0.1:9000").unwrap()).is_ok());
        assert!(ServerName::try_from(extract_tls_host("[::1]:9000").unwrap()).is_ok());
    }

    #[test]
    fn decode_pem_certificates_parses_single_and_multi_blocks() {
        let pem = b"comment before\r\n\
-----BEGIN CERTIFICATE-----\r\n\
AQID\r\n\
BAUG\r\n\
-----END CERTIFICATE-----\n\
-----BEGIN CERTIFICATE-----\n\
//4=\n\
-----END CERTIFICATE-----\n";
        let certs = decode_pem_certificates(pem).expect("decode valid PEM");
        assert_eq!(certs.len(), 2);
        assert_eq!(certs[0], vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(certs[1], vec![0xff, 0xfe]);
    }

    #[test]
    fn decode_pem_certificates_rejects_malformed_inputs() {
        assert!(decode_pem_certificates(b"no pem here").is_err());
        assert!(decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\nAQID").is_err());
        assert!(
            decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\nAQ!\n-----END CERTIFICATE-----")
                .is_err()
        );
        assert!(
            decode_pem_certificates(b"-----BEGIN CERTIFICATE-----\n\n-----END CERTIFICATE-----")
                .is_err()
        );
    }
}
