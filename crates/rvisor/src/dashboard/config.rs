use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use super::has_control_chars;

/// Default maximum upstream response body size in bytes (64 MiB).
pub const DEFAULT_MAX_UPSTREAM_BYTES: usize = 64 * 1024 * 1024;
/// Default total upstream request deadline in seconds.
pub const DEFAULT_UPSTREAM_DEADLINE_SECS: u64 = 30;

/// Parsed `http://` upstream API base URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedApiUrl {
    pub raw: String,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub base_path: String,
    pub direct_addr: Option<SocketAddr>,
}

/// Parse and validate an upstream `http://` API URL.
///
/// Explicitly rejects `https://` URLs with a clear diagnostic since the zero-dependency
/// HTTP/1.1 client does not speak TLS directly.
pub fn parse_api_url(input: &str) -> Result<ParsedApiUrl, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("API URL must not be empty".to_owned());
    }
    if has_control_chars(trimmed) {
        return Err("API URL contains invalid control characters".to_owned());
    }

    let rest = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        return Err(
            "https:// URLs are not supported by the zero-dependency HTTP/1.1 client; use http:// or a local TLS proxy"
                .to_owned(),
        );
    } else {
        return Err(format!(
            "unsupported API URL scheme in `{trimmed}` (expected `http://`)"
        ));
    };

    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host in API URL `{trimmed}`"));
    }
    if authority.contains('@') {
        return Err("userinfo in API URL is not supported; use RVISOR_API_KEY instead".to_owned());
    }
    if authority.contains('?') || authority.contains('#') {
        return Err(format!(
            "API base URL must not contain query or fragment: `{trimmed}`"
        ));
    }

    let (host, port, is_ipv6) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 literal in API URL `{trimmed}`"))?;
        let host_str = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            80
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port `{p_str}` in API URL `{trimmed}`"))?
        } else {
            return Err(format!(
                "invalid authority `{authority}` in API URL `{trimmed}`"
            ));
        };
        (host_str.to_owned(), port, true)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p_str)) if !h.contains(':') => {
                let port = p_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port `{p_str}` in API URL `{trimmed}`"))?;
                (h.to_owned(), port, false)
            }
            _ => (authority.to_owned(), 80, false),
        }
    };

    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("invalid host in API URL `{trimmed}`"));
    }
    if port == 0 {
        return Err(format!("port must be non-zero in API URL `{trimmed}`"));
    }

    let host_header = match (is_ipv6, port) {
        (true, 80) => format!("[{host}]"),
        (true, p) => format!("[{host}]:{p}"),
        (false, 80) => host.clone(),
        (false, p) => format!("{host}:{p}"),
    };

    let base_path = raw_path.trim_end_matches('/').to_owned();
    if base_path.contains('?') || base_path.contains('#') {
        return Err(format!(
            "API base URL must not contain query or fragment: `{trimmed}`"
        ));
    }

    let direct_addr = if is_ipv6 {
        format!("[{host}]:{port}").parse::<SocketAddr>().ok()
    } else {
        format!("{host}:{port}").parse::<SocketAddr>().ok()
    };

    Ok(ParsedApiUrl {
        raw: trimmed.trim_end_matches('/').to_owned(),
        host,
        port,
        host_header,
        base_path,
        direct_addr,
    })
}

/// Configuration for [`super::DashboardServer`].
#[derive(Clone)]
pub struct DashboardConfig {
    pub bind_host: IpAddr,
    pub port: u16,
    pub dist_dir: PathBuf,
    pub api_url: String,
    pub api_key: Option<String>,
    pub max_upstream_bytes: usize,
    pub upstream_deadline: Duration,
}

impl DashboardConfig {
    /// Create a configuration with defaults (`127.0.0.1:0`, `dashboard/dist`, 64 MiB, 30s).
    pub fn new(api_url: impl Into<String>) -> Self {
        Self {
            bind_host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            dist_dir: PathBuf::from("dashboard/dist"),
            api_url: api_url.into(),
            api_key: None,
            max_upstream_bytes: DEFAULT_MAX_UPSTREAM_BYTES,
            upstream_deadline: Duration::from_secs(DEFAULT_UPSTREAM_DEADLINE_SECS),
        }
    }

    /// Validate configuration and return the parsed upstream API URL.
    pub fn validate(&self) -> Result<ParsedApiUrl, String> {
        if self.max_upstream_bytes == 0 {
            return Err("--max-upstream-bytes must be > 0".to_owned());
        }
        if self.upstream_deadline.is_zero() {
            return Err("--upstream-deadline-secs must be > 0".to_owned());
        }
        if let Some(ref key) = self.api_key
            && has_control_chars(key)
        {
            return Err("API key contains invalid control characters".to_owned());
        }
        parse_api_url(&self.api_url)
    }
}

impl fmt::Debug for DashboardConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashboardConfig")
            .field("bind_host", &self.bind_host)
            .field("port", &self.port)
            .field("dist_dir", &self.dist_dir)
            .field("api_url", &self.api_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_upstream_bytes", &self.max_upstream_bytes)
            .field("upstream_deadline", &self.upstream_deadline)
            .finish()
    }
}
