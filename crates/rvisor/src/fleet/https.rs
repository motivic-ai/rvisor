//! Blocking HTTP/1.1 + HTTPS (`rustls` TLS 1.2/1.3 via `ring` + `webpki-roots`) client
//! shared by fleet enrollment (`fleet/enroll.rs`), pull-mode worker join (`worker_join`),
//! and SigV4 S3 release uploads (`release/s3.rs`).

use std::fs;
use std::io::{BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use rvisor_common::http1::{HttpLimits, HttpRequest, HttpResponse, read_response, write_request};

/// Default TCP connect and socket I/O timeout for fleet HTTP/HTTPS calls.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Default upper bound on HTTP response body bytes (256 KiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Environment variable specifying a custom trust-anchor CA PEM file path.
pub const ENV_CA_CERT: &str = "RVISOR_CA_CERT";

/// Supported URL schemes for fleet HTTP/HTTPS transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpScheme {
    Http,
    Https,
}

impl HttpScheme {
    /// Default TCP port for this scheme (`80` for HTTP, `443` for HTTPS).
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }

    /// Lowercase scheme name (`"http"` or `"https"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

/// Validated `http://` or `https://` base URL ready for TCP + optional TLS connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedHttpUrl {
    pub scheme: HttpScheme,
    /// Hostname or unbracketed IP literal (suitable for TLS SNI / IP verification).
    pub host: String,
    pub port: u16,
    /// Exact `Host` header value (`host` or `host:port`, preserving IPv6 brackets).
    pub host_header: String,
    /// Socket address string (`host:port` or `[ipv6]:port`).
    pub connect_addr: String,
    /// Normalized base path (`""` or `"/prefix"`, never ending with `'/'`).
    pub base_path: String,
}

impl ParsedHttpUrl {
    /// Parse and strictly validate an `http://` or `https://` base URL.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("URL must not be empty".to_owned());
        }
        if trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err("URL must not contain control characters or whitespace".to_owned());
        }
        if trimmed.contains('?') || trimmed.contains('#') {
            return Err("URL must not contain query strings or fragments".to_owned());
        }

        let trimmed = trimmed.trim_end_matches('/');
        let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
            (HttpScheme::Https, r)
        } else if let Some(r) = trimmed.strip_prefix("http://") {
            (HttpScheme::Http, r)
        } else {
            return Err(format!(
                "URL must use `https://` or `http://` scheme (got `{trimmed}`)"
            ));
        };
        if rest.is_empty() {
            return Err("URL must include a host".to_owned());
        }

        let (host_port, base_path) = match rest.split_once('/') {
            Some((h, p)) => {
                let p_trimmed = p.trim_end_matches('/');
                let bp = if p_trimmed.is_empty() {
                    String::new()
                } else {
                    format!("/{p_trimmed}")
                };
                (h, bp)
            }
            None => (rest, String::new()),
        };
        if host_port.is_empty() {
            return Err(format!("URL `{trimmed}` has empty host"));
        }
        if host_port.contains('@') {
            return Err("URL must not contain userinfo (`@`)".to_owned());
        }

        let default_port = scheme.default_port();
        let (host, port, connect_addr) = if let Some(after_open) = host_port.strip_prefix('[') {
            let Some((ipv6_host, tail)) = after_open.split_once(']') else {
                return Err(format!("URL `{trimmed}` has unclosed IPv6 bracket"));
            };
            if ipv6_host.is_empty() || ipv6_host.contains('[') || ipv6_host.contains(']') {
                return Err(format!("URL `{trimmed}` has invalid IPv6 host"));
            }
            let port = if tail.is_empty() {
                default_port
            } else if let Some(port_str) = tail.strip_prefix(':') {
                parse_nonzero_port(port_str, trimmed)?
            } else {
                return Err(format!(
                    "URL `{trimmed}` has malformed authority `{host_port}`"
                ));
            };
            (ipv6_host.to_owned(), port, format!("[{ipv6_host}]:{port}"))
        } else {
            if host_port.contains('[') || host_port.contains(']') {
                return Err(format!("URL `{trimmed}` has misplaced brackets in host"));
            }
            match host_port.rsplit_once(':') {
                Some((h, port_str)) => {
                    if h.is_empty() || h.contains(':') {
                        return Err(format!("URL `{trimmed}` has malformed host `{host_port}`"));
                    }
                    let port = parse_nonzero_port(port_str, trimmed)?;
                    (h.to_owned(), port, format!("{h}:{port}"))
                }
                None => (
                    host_port.to_owned(),
                    default_port,
                    format!("{host_port}:{default_port}"),
                ),
            }
        };

        // Validate host syntax as a valid DNS name or IP address early.
        ServerName::try_from(host.as_str())
            .map_err(|e| format!("URL `{trimmed}` has invalid host `{host}`: {e}"))?;

        Ok(Self {
            scheme,
            host,
            port,
            host_header: host_port.to_owned(),
            connect_addr,
            base_path,
        })
    }

    /// Convert `self.host` into a `rustls` [`ServerName`] for TLS SNI and peer verification.
    pub fn server_name(&self) -> Result<ServerName<'static>, String> {
        ServerName::try_from(self.host.clone())
            .map_err(|e| format!("invalid TLS server name `{}`: {e}", self.host))
    }
}

/// Transport options for [`send_http_request`].
#[derive(Clone, Debug)]
pub struct HttpClientOptions<'a> {
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    pub max_response_bytes: usize,
    /// Optional custom trust-anchor CA PEM bytes (when `None`, uses Mozilla `webpki-roots`).
    pub ca_cert_pem: Option<&'a [u8]>,
}

impl Default for HttpClientOptions<'_> {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_HTTP_TIMEOUT,
            io_timeout: DEFAULT_HTTP_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            ca_cert_pem: None,
        }
    }
}

/// Load optional CA certificate PEM bytes from an explicit `--ca-cert <path>` flag or
/// the `RVISOR_CA_CERT` environment variable.
pub fn load_ca_cert_pem(explicit_path: Option<&Path>) -> Result<Option<Vec<u8>>, String> {
    if let Some(path) = explicit_path {
        let bytes = fs::read(path).map_err(|e| {
            format!(
                "failed to read CA certificate file `{}`: {e}",
                path.display()
            )
        })?;
        return Ok(Some(bytes));
    }
    if let Ok(env_path) = std::env::var(ENV_CA_CERT) {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let bytes = fs::read(trimmed)
                .map_err(|e| format!("failed to read `{ENV_CA_CERT}` file `{trimmed}`: {e}"))?;
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// Build a `rustls` [`rustls::ClientConfig`] using the `ring` crypto provider explicitly
/// (never relying on a process-global default provider).
///
/// When `ca_cert_pem` is `Some`, trusts ONLY the PEM root certificate(s) parsed from it;
/// when `None`, trusts Mozilla's `webpki-roots`.
pub fn build_tls_client_config(
    ca_cert_pem: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    match ca_cert_pem {
        Some(pem) => {
            let mut count = 0usize;
            for item in CertificateDer::pem_slice_iter(pem) {
                let cert = item.map_err(|e| format!("failed to parse CA certificate PEM: {e}"))?;
                roots
                    .add(cert)
                    .map_err(|e| format!("invalid CA root certificate #{count}: {e}"))?;
                count += 1;
            }
            if count == 0 {
                return Err("CA certificate PEM contained no certificates".to_owned());
            }
        }
        None => {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Send a single blocking HTTP/1.1 request over plain TCP (`http://`) or TLS 1.2/1.3 (`https://`).
pub fn send_http_request(
    url: &ParsedHttpUrl,
    req: &HttpRequest,
    opts: &HttpClientOptions<'_>,
) -> Result<HttpResponse, String> {
    let addrs: Vec<_> = url
        .connect_addr
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve `{}`: {e}", url.connect_addr))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("`{}` resolved to no addresses", url.connect_addr));
    }

    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, opts.connect_timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = connected.ok_or_else(|| {
        let detail = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no reachable address".to_owned());
        format!("failed to connect to `{}`: {detail}", url.connect_addr)
    })?;
    let _ = stream.set_read_timeout(Some(opts.io_timeout));
    let _ = stream.set_write_timeout(Some(opts.io_timeout));

    let limits = HttpLimits {
        max_body_bytes: opts.max_response_bytes,
        ..HttpLimits::default()
    };

    match url.scheme {
        HttpScheme::Http => {
            write_request(&mut stream, req)
                .map_err(|e| format!("failed to write HTTP request: {e}"))?;
            let mut reader = BufReader::new(stream);
            read_response(&mut reader, &limits)
                .map_err(|e| format!("failed to read HTTP response: {e}"))
        }
        HttpScheme::Https => {
            let tls_cfg = build_tls_client_config(opts.ca_cert_pem)?;
            let server_name = url.server_name()?;
            let conn = rustls::ClientConnection::new(tls_cfg, server_name)
                .map_err(|e| format!("TLS client connection init failed: {e}"))?;
            let mut tls = rustls::StreamOwned::new(conn, stream);
            write_request(&mut tls, req)
                .map_err(|e| format!("failed to write HTTPS request: {e}"))?;
            tls.flush()
                .map_err(|e| format!("failed to flush HTTPS request: {e}"))?;
            let mut reader = BufReader::new(tls);
            read_response(&mut reader, &limits)
                .map_err(|e| format!("failed to read HTTPS response: {e}"))
        }
    }
}

fn parse_nonzero_port(port_str: &str, full_url: &str) -> Result<u16, String> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("URL `{full_url}` has invalid port `{port_str}`"))?;
    if port == 0 {
        return Err(format!("URL `{full_url}` has invalid port `0`"));
    }
    Ok(port)
}

#[cfg(test)]
#[path = "https_test.rs"]
mod tests;
