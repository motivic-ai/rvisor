//! Upstream target parsing, SSRF admission checks, DNS resolution, and
//! TCP / TLS upstream dialing for the egress secret-injection proxy.

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use http::Uri;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;

use crate::policy::is_special_protected_ip;
use crate::uplink::refused_range;

use super::types::{EgressProxyConfig, EgressProxyError};

/// Outcome error when resolving and admitting an upstream destination.
#[derive(Debug)]
pub(crate) enum UpstreamResolveError {
    /// One or more resolved IPs fell in a blocked private/link-local/loopback/protected range.
    BlockedIp,
    /// DNS resolution failed or returned no addresses.
    DnsFailed,
}

/// Returns `true` if `ip` is a special/protected or non-public address blocked
/// when [`EgressProxyConfig::allow_private_upstreams`] is `false`.
pub(crate) fn is_blocked_upstream_ip(ip: IpAddr) -> bool {
    is_special_protected_ip(ip) || refused_range(ip).is_some()
}

/// Parse an HTTPS `CONNECT` authority (`host:port` or `[ipv6]:port`).
///
/// Returns `(normalized_lowercase_host, port)` with `port` in `1..=65535`.
pub(crate) fn parse_connect_authority(raw: &str) -> Result<(String, u16), &'static str> {
    if raw.is_empty() || !raw.is_ascii() {
        return Err("empty or non-ASCII CONNECT authority");
    }
    if raw
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == b'\r' || b == b'\n' || b == b'@' || b == b'/')
    {
        return Err("CONNECT authority contains disallowed characters");
    }

    if let Some(rest) = raw.strip_prefix('[') {
        let Some((ip_str, port_str)) = rest.split_once("]:") else {
            return Err("malformed bracketed IPv6 CONNECT authority");
        };
        let ip: Ipv6Addr = ip_str
            .parse()
            .map_err(|_| "invalid IPv6 address in CONNECT authority")?;
        let port: u16 = port_str
            .parse()
            .map_err(|_| "invalid port in CONNECT authority")?;
        if port == 0 {
            return Err("port 0 is not permitted in CONNECT authority");
        }
        return Ok((ip.to_string(), port));
    }

    let Some((host_part, port_str)) = raw.split_once(':') else {
        return Err("missing port in CONNECT authority");
    };
    if port_str.contains(':') {
        return Err("unbracketed IPv6 address in CONNECT authority");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| "invalid port in CONNECT authority")?;
    if port == 0 {
        return Err("port 0 is not permitted in CONNECT authority");
    }
    let host = normalize_target_host(host_part)?;
    Ok((host, port))
}

/// Parse a plaintext HTTP proxy request URI (`http://host[:port]/path?query`).
///
/// Returns `(normalized_lowercase_host, port, origin_form_uri)`.
pub(crate) fn parse_http_target(uri: &Uri) -> Result<(String, u16, Uri), &'static str> {
    if let Some(scheme) = uri.scheme_str()
        && !scheme.eq_ignore_ascii_case("http")
    {
        return Err("only http:// scheme is supported on plaintext proxy requests");
    }
    let Some(auth) = uri.authority() else {
        return Err("missing authority in HTTP proxy request URI");
    };
    let port = auth.port_u16().unwrap_or(80);
    if port == 0 {
        return Err("port 0 is not permitted in HTTP proxy request");
    }
    let raw_host = auth.host();
    let stripped_host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let host = normalize_target_host(stripped_host)?;
    let pq = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let origin_uri: Uri = pq.parse().map_err(|_| "invalid origin-form request URI")?;
    Ok((host, port, origin_uri))
}

fn normalize_target_host(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > 253 || !raw.is_ascii() {
        return Err("invalid target host");
    }
    if raw
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b == b'\r' || b == b'\n' || b == b'@' || b == b'/')
    {
        return Err("target host contains disallowed characters");
    }
    let lower = raw.to_ascii_lowercase();
    let norm = lower.strip_suffix('.').unwrap_or(&lower);
    if norm.is_empty() {
        return Err("empty target host");
    }
    Ok(norm.to_owned())
}

/// Resolve `host:port` (honoring `config.host_overrides`) and enforce SSRF protection
/// when `config.allow_private_upstreams` is `false`.
pub(crate) async fn resolve_and_admit(
    host: &str,
    port: u16,
    config: &EgressProxyConfig,
) -> Result<SocketAddr, UpstreamResolveError> {
    if let Some(&override_addr) = config.host_overrides.get(host) {
        if !config.allow_private_upstreams && is_blocked_upstream_ip(override_addr.ip()) {
            return Err(UpstreamResolveError::BlockedIp);
        }
        return Ok(override_addr);
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if !config.allow_private_upstreams && is_blocked_upstream_ip(ip) {
            return Err(UpstreamResolveError::BlockedIp);
        }
        return Ok(SocketAddr::new(ip, port));
    }

    let resolved: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .map_err(|_| UpstreamResolveError::DnsFailed)?
        .collect();
    if resolved.is_empty() {
        return Err(UpstreamResolveError::DnsFailed);
    }

    if !config.allow_private_upstreams {
        // Fail closed if ANY resolved IP is in a blocked range (mitigates multi-record SSRF).
        for addr in &resolved {
            if is_blocked_upstream_ip(addr.ip()) {
                return Err(UpstreamResolveError::BlockedIp);
            }
        }
    }

    Ok(resolved[0])
}

/// Build the upstream [`TlsConnector`] trusting Mozilla's WebPKI root certificates plus
/// any caller-supplied `extra_roots_der`, using `rustls::crypto::ring::default_provider()`.
pub(crate) fn build_upstream_tls_connector(
    extra_roots_der: &[Vec<u8>],
) -> Result<TlsConnector, EgressProxyError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for (idx, der) in extra_roots_der.iter().enumerate() {
        roots.add(CertificateDer::from(der.clone())).map_err(|e| {
            EgressProxyError::Tls(format!("invalid extra upstream root #{idx}: {e}"))
        })?;
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| EgressProxyError::Tls(format!("upstream tls protocol versions: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(cfg)))
}

/// Connect a TCP stream to `addr` within `timeout`, setting `TCP_NODELAY`.
pub(crate) async fn connect_tcp(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream TCP connect timeout"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Connect TCP + TLS to `addr`, verifying the upstream server certificate against `host`.
pub(crate) async fn connect_tls(
    connector: &TlsConnector,
    host: &str,
    addr: SocketAddr,
    connect_timeout: Duration,
    handshake_timeout: Duration,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = connect_tcp(addr, connect_timeout).await?;
    let server_name = ServerName::try_from(host.to_owned()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid TLS server name: {e}"),
        )
    })?;
    tokio::time::timeout(handshake_timeout, connector.connect(server_name, tcp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream TLS handshake timeout"))?
}
