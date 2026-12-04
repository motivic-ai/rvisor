//! Concrete AWS EC2 `CreateFleet` instant-mode [`CloudDriver`] adapter (`AwsEc2FleetDriver`).
//!
//! Implements:
//! - AWS Signature Version 4 (`AWS4-HMAC-SHA256`) request signing using `ring::hmac` and `sha2`
//! - RFC 3986 form percent-encoding for the EC2 Query API (`Version=2016-11-15`)
//! - EC2 Query API request builders and XML response parsers for `CreateFleet` (`Type=instant`),
//!   `DescribeInstances` (with `nextToken` pagination), and `TerminateInstances` (chunked by 1000)
//! - Injectable [`Ec2HttpTransport`] with a concrete [`StdHttpEc2Transport`] supporting both plain
//!   `http://` (loopback mocks / LocalStack) and `https://` via `rustls` + `webpki-roots`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ring::hmac;
use rustls_pki_types::ServerName;
use sha2::{Digest as _, Sha256};

use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, InsufficientCapacityError, MachineCatalogEntry, ProviderInstanceState,
};
use crate::json::parse_rfc3339_unix_ms;

/// EC2 Query API version used by [`AwsEc2FleetDriver`].
pub const EC2_API_VERSION: &str = "2016-11-15";

/// Default request timeout for [`Ec2FleetConfig`] and [`StdHttpEc2Transport`].
pub const DEFAULT_EC2_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default `LaunchTemplateSpecification.Version`.
pub const DEFAULT_LAUNCH_TEMPLATE_VERSION: &str = "$Default";

/// Default `SpotOptions.AllocationStrategy`.
pub const DEFAULT_SPOT_ALLOCATION_STRATEGY: &str = "price-capacity-optimized";

/// Default `OnDemandOptions.AllocationStrategy`.
pub const DEFAULT_ON_DEMAND_ALLOCATION_STRATEGY: &str = "lowest-price";

const EC2_FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=utf-8";
const MAX_HTTP_HEADER_LINES: usize = 256;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_DESCRIBE_PAGES: usize = 1000;
const TERMINATE_CHUNK_SIZE: usize = 1000;
const MAX_XML_DEPTH: usize = 64;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// AWS IAM / STS credentials used to sign EC2 Query API requests with SigV4.
///
/// [`fmt::Debug`] redacts `secret_access_key` and `session_token` so secrets are never leaked
/// into logs or error displays.
#[derive(Clone, Eq, PartialEq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl AwsCredentials {
    /// Construct static access-key credentials without a session token.
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<String>) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
        }
    }

    /// Attach an optional STS session token (`X-Amz-Security-Token`).
    pub fn with_session_token(mut self, session_token: impl Into<String>) -> Self {
        let token = session_token.into();
        self.session_token = if token.is_empty() { None } else { Some(token) };
        self
    }

    /// Load credentials from standard AWS environment variables:
    /// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`.
    pub fn from_env() -> Result<Self, CloudError> {
        let access_key_id = std::env::var("AWS_ACCESS_KEY_ID").map_err(|_| {
            CloudError::InvalidRequest("missing AWS_ACCESS_KEY_ID environment variable".to_owned())
        })?;
        let secret_access_key = std::env::var("AWS_SECRET_ACCESS_KEY").map_err(|_| {
            CloudError::InvalidRequest(
                "missing AWS_SECRET_ACCESS_KEY environment variable".to_owned(),
            )
        })?;
        if access_key_id.trim().is_empty() || secret_access_key.trim().is_empty() {
            return Err(CloudError::InvalidRequest(
                "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY must be non-empty".to_owned(),
            ));
        }
        let session_token = std::env::var("AWS_SESSION_TOKEN")
            .ok()
            .filter(|v| !v.is_empty());
        Ok(Self {
            access_key_id,
            secret_access_key,
            session_token,
        })
    }
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Configuration for [`AwsEc2FleetDriver`].
#[derive(Clone, Debug, PartialEq)]
pub struct Ec2FleetConfig {
    /// AWS region (e.g. `"us-west-2"`).
    pub region: String,
    /// Cluster tag value applied as `rvisor:cluster=<cluster_tag>` and used to filter
    /// `DescribeInstances`.
    pub cluster_tag: String,
    /// EC2 Launch Template ID (e.g. `"lt-0123456789abcdef0"`).
    pub launch_template_id: String,
    /// EC2 Launch Template version (default `"$Default"`).
    pub launch_template_version: String,
    /// Ordered subnets/AZs paired with candidate machine type overrides in `CreateFleet`.
    pub subnet_ids: Vec<String>,
    /// Optional endpoint URL override (default `https://ec2.<region>.amazonaws.com/`).
    pub endpoint_url: Option<String>,
    /// EC2 `SpotOptions.AllocationStrategy` (default `"price-capacity-optimized"`).
    pub spot_allocation_strategy: String,
    /// EC2 `OnDemandOptions.AllocationStrategy` (default `"lowest-price"`).
    pub on_demand_allocation_strategy: String,
    /// Per-request HTTP connect/read/write timeout (default 15s).
    pub request_timeout: Duration,
    /// Static/cached machine catalog supported in this region.
    pub catalog: Vec<MachineCatalogEntry>,
    /// Initial regional and per-family cloud quotas.
    pub quotas: CloudQuota,
}

impl Ec2FleetConfig {
    /// Construct a new [`Ec2FleetConfig`] with standard defaults.
    pub fn new(
        region: impl Into<String>,
        cluster_tag: impl Into<String>,
        launch_template_id: impl Into<String>,
        catalog: Vec<MachineCatalogEntry>,
        quotas: CloudQuota,
    ) -> Self {
        Self {
            region: region.into(),
            cluster_tag: cluster_tag.into(),
            launch_template_id: launch_template_id.into(),
            launch_template_version: DEFAULT_LAUNCH_TEMPLATE_VERSION.to_owned(),
            subnet_ids: Vec::new(),
            endpoint_url: None,
            spot_allocation_strategy: DEFAULT_SPOT_ALLOCATION_STRATEGY.to_owned(),
            on_demand_allocation_strategy: DEFAULT_ON_DEMAND_ALLOCATION_STRATEGY.to_owned(),
            request_timeout: DEFAULT_EC2_REQUEST_TIMEOUT,
            catalog,
            quotas,
        }
    }

    /// Resolve the effective EC2 endpoint URL (`endpoint_url` if set, otherwise
    /// `https://ec2.<region>.amazonaws.com/`).
    pub fn effective_endpoint(&self) -> String {
        self.endpoint_url
            .clone()
            .unwrap_or_else(|| format!("https://ec2.{}.amazonaws.com/", self.region))
    }
}

/// Output of [`sign_ec2_post_request`] containing AWS Signature Version 4 headers.
#[derive(Clone, Eq, PartialEq)]
pub struct AwsSigV4Headers {
    pub amz_date: String,
    pub authorization: String,
    pub content_sha256: String,
    pub security_token: Option<String>,
}

impl fmt::Debug for AwsSigV4Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsSigV4Headers")
            .field("amz_date", &self.amz_date)
            .field("authorization", &self.authorization)
            .field("content_sha256", &self.content_sha256)
            .field(
                "security_token",
                &self.security_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Pure RFC 3986 percent-encoding (`A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~` are unreserved).
pub fn percent_encode_rfc3986(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Encode `(key, value)` pairs as `application/x-www-form-urlencoded` using RFC 3986
/// percent-encoding.
pub fn encode_form_params(params: &[(String, String)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in params.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode_rfc3986(k));
        out.push('=');
        out.push_str(&percent_encode_rfc3986(v));
    }
    out
}

/// Sign an AWS EC2 `POST` form request with AWS Signature Version 4 (`AWS4-HMAC-SHA256`).
pub fn sign_ec2_post_request(
    creds: &AwsCredentials,
    region: &str,
    host: &str,
    path: &str,
    body: &[u8],
    unix_secs: u64,
) -> AwsSigV4Headers {
    let (date_stamp, amz_date) = format_amz_date_and_stamp(unix_secs);
    let content_sha256 = hex_encode_lower(&Sha256::digest(body));

    let canonical_uri = canonicalize_uri_path(path);
    let trimmed_host = host.trim();

    let (canonical_headers, signed_headers) = match &creds.session_token {
        Some(token) => (
            format!(
                "content-type:{EC2_FORM_CONTENT_TYPE}\n\
                 host:{trimmed_host}\n\
                 x-amz-content-sha256:{content_sha256}\n\
                 x-amz-date:{amz_date}\n\
                 x-amz-security-token:{}\n",
                token.trim()
            ),
            "content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token",
        ),
        None => (
            format!(
                "content-type:{EC2_FORM_CONTENT_TYPE}\n\
                 host:{trimmed_host}\n\
                 x-amz-content-sha256:{content_sha256}\n\
                 x-amz-date:{amz_date}\n"
            ),
            "content-type;host;x-amz-content-sha256;x-amz-date",
        ),
    };

    let canonical_request =
        format!("POST\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{content_sha256}");
    let canonical_request_hash = hex_encode_lower(&Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{region}/ec2/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_secret = format!("AWS4{}", creds.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(k_date.as_ref(), region.as_bytes());
    let k_service = hmac_sha256(k_region.as_ref(), b"ec2");
    let k_signing = hmac_sha256(k_service.as_ref(), b"aws4_request");
    let signature_tag = hmac_sha256(k_signing.as_ref(), string_to_sign.as_bytes());
    let signature = hex_encode_lower(signature_tag.as_ref());

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );

    AwsSigV4Headers {
        amz_date,
        authorization,
        content_sha256,
        security_token: creds.session_token.clone(),
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> hmac::Tag {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&signing_key, data)
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0F) as usize] as char);
    }
    out
}

fn canonicalize_uri_path(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/".to_owned();
    }
    let normalized = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let mut out = String::with_capacity(normalized.len());
    for (idx, seg) in normalized.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        out.push_str(&percent_encode_rfc3986(seg));
    }
    out
}

/// Format Unix epoch seconds into `(YYYYMMDD, YYYYMMDDTHHMMSSZ)`.
fn format_amz_date_and_stamp(unix_secs: u64) -> (String, String) {
    let total_secs = i64::try_from(unix_secs).unwrap_or(i64::MAX);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
    (date_stamp, amz_date)
}

/// Howard Hinnant's days-since-1970-01-01 to civil-date algorithm.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

/// HTTP response returned by an [`Ec2HttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ec2HttpResponse {
    pub status_code: u16,
    pub body: String,
}

/// Injectable synchronous HTTP/HTTPS transport used by [`AwsEc2FleetDriver`].
pub trait Ec2HttpTransport: Send + Sync {
    /// Send a signed `POST` form request to `endpoint` and return the decoded HTTP response.
    fn post_form(
        &self,
        endpoint: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<Ec2HttpResponse, CloudError>;
}

/// Concrete HTTP/1.1 + HTTPS (`rustls` + `webpki-roots`) transport backed by `std::net::TcpStream`.
#[derive(Clone)]
pub struct StdHttpEc2Transport {
    timeout: Duration,
    tls_config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for StdHttpEc2Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdHttpEc2Transport")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for StdHttpEc2Transport {
    fn default() -> Self {
        Self::new(DEFAULT_EC2_REQUEST_TIMEOUT)
    }
}

impl StdHttpEc2Transport {
    /// Construct a transport trusting Mozilla's WebPKI root certificates (`webpki-roots`) with
    /// `rustls`'s `ring` crypto provider.
    pub fn new(timeout: Duration) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports default safe TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            timeout,
            tls_config: Arc::new(tls_config),
        }
    }

    /// Construct a transport with a caller-supplied [`rustls::ClientConfig`].
    pub fn with_tls_config(timeout: Duration, tls_config: Arc<rustls::ClientConfig>) -> Self {
        Self {
            timeout,
            tls_config,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedEndpoint {
    is_https: bool,
    host: String,
    port: u16,
    host_header: String,
    connect_addr: String,
    path: String,
}

fn parse_endpoint_url(endpoint: &str) -> Result<ParsedEndpoint, CloudError> {
    let trimmed = endpoint.trim();
    let (is_https, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r, 443u16)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r, 80u16)
    } else {
        return Err(CloudError::InvalidRequest(format!(
            "unsupported EC2 endpoint scheme in `{endpoint}` (expected http:// or https://)"
        )));
    };

    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let path = match raw_path.find('?') {
        Some(idx) => &raw_path[..idx],
        None => raw_path,
    };
    let path = if path.is_empty() { "/" } else { path };

    if authority.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "missing host in EC2 endpoint `{endpoint}`"
        )));
    }

    let (host, port_opt) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_bracket) = after_bracket.find(']') else {
            return Err(CloudError::InvalidRequest(format!(
                "unterminated IPv6 host in EC2 endpoint `{endpoint}`"
            )));
        };
        let ipv6_host = &after_bracket[..end_bracket];
        let remainder = &after_bracket[end_bracket + 1..];
        let port_opt = if remainder.is_empty() {
            None
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            let p = port_str.parse::<u16>().map_err(|_| {
                CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{endpoint}`"))
            })?;
            Some(p)
        } else {
            return Err(CloudError::InvalidRequest(format!(
                "malformed authority `{authority}` in `{endpoint}`"
            )));
        };
        (ipv6_host.to_owned(), port_opt)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let p = port_str.parse::<u16>().map_err(|_| {
            CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{endpoint}`"))
        })?;
        (h.to_owned(), Some(p))
    } else {
        (authority.to_owned(), None)
    };

    if host.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "empty host in EC2 endpoint `{endpoint}`"
        )));
    }

    let port = port_opt.unwrap_or(default_port);
    let is_ipv6 = host.contains(':');
    let connect_addr = if is_ipv6 {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let host_header = match port_opt {
        Some(p) if p != default_port => {
            if is_ipv6 {
                format!("[{host}]:{p}")
            } else {
                format!("{host}:{p}")
            }
        }
        _ => {
            if is_ipv6 {
                format!("[{host}]")
            } else {
                host.clone()
            }
        }
    };

    Ok(ParsedEndpoint {
        is_https,
        host,
        port,
        host_header,
        connect_addr,
        path: path.to_owned(),
    })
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

impl Ec2HttpTransport for StdHttpEc2Transport {
    fn post_form(
        &self,
        endpoint: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<Ec2HttpResponse, CloudError> {
        let parsed = parse_endpoint_url(endpoint)?;

        for (k, v) in headers {
            if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
                return Err(CloudError::InvalidRequest(
                    "HTTP header contains CR/LF characters".to_owned(),
                ));
            }
        }

        let mut addrs = parsed.connect_addr.to_socket_addrs().map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed to resolve EC2 endpoint `{}`: {e}",
                parsed.connect_addr
            ))
        })?;
        let mut last_err = None;
        let mut tcp_opt = None;
        for addr in addrs.by_ref() {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(stream) => {
                    tcp_opt = Some(stream);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp_opt.ok_or_else(|| {
            CloudError::ProviderUnavailable(format!(
                "failed to connect to EC2 endpoint `{}`: {}",
                parsed.connect_addr,
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no resolved addresses".to_owned())
            ))
        })?;
        let _ = tcp.set_read_timeout(Some(self.timeout));
        let _ = tcp.set_write_timeout(Some(self.timeout));
        let _ = tcp.set_nodelay(true);

        let stream = if parsed.is_https {
            let server_name = ServerName::try_from(parsed.host.clone()).map_err(|e| {
                CloudError::InvalidRequest(format!(
                    "invalid TLS server name `{}`: {e}",
                    parsed.host
                ))
            })?;
            let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_config), server_name)
                .map_err(|e| {
                    CloudError::ProviderUnavailable(format!(
                        "TLS client initialization failed: {e}"
                    ))
                })?;
            ClientStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            ClientStream::Plain(tcp)
        };

        execute_http_post(stream, &parsed, headers, body)
    }
}

fn execute_http_post<S: Read + Write>(
    stream: S,
    parsed: &ParsedEndpoint,
    headers: &[(String, String)],
    body: &str,
) -> Result<Ec2HttpResponse, CloudError> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::with_capacity(512);
    let _ = write!(head, "POST {} HTTP/1.1\r\n", parsed.path);
    let _ = write!(head, "Host: {}\r\n", parsed.host_header);
    head.extend_from_slice(b"Connection: close\r\n");
    let _ = write!(head, "Content-Length: {}\r\n", body.len());

    let mut has_content_type = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !has_content_type {
        let _ = write!(head, "Content-Type: {EC2_FORM_CONTENT_TYPE}\r\n");
    }
    head.extend_from_slice(b"\r\n");

    let inner = reader.get_mut();
    inner.write_all(&head).map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed writing EC2 HTTP request head: {e}"))
    })?;
    if !body.is_empty() {
        inner.write_all(body.as_bytes()).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed writing EC2 HTTP request body: {e}"))
        })?;
    }
    inner.flush().map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed flushing EC2 HTTP request: {e}"))
    })?;

    // Parse status line + headers, skipping any 1xx interim responses.
    let mut interim_count = 0usize;
    let (status_code, resp_headers) = loop {
        let status_line = read_http_line(&mut reader, MAX_HTTP_HEADER_BYTES)?;
        let status_code = parse_http_status_code(&status_line)?;

        let mut resp_headers = Vec::new();
        let mut total_bytes = status_line.len();
        loop {
            let line = read_http_line(&mut reader, MAX_HTTP_HEADER_BYTES)?;
            if line.is_empty() {
                break;
            }
            total_bytes = total_bytes.saturating_add(line.len());
            if resp_headers.len() >= MAX_HTTP_HEADER_LINES || total_bytes > MAX_HTTP_HEADER_BYTES {
                return Err(CloudError::Internal(
                    "EC2 HTTP response headers exceeded safety limit".to_owned(),
                ));
            }
            let (name, val) = line.split_once(':').ok_or_else(|| {
                CloudError::Internal(format!("malformed HTTP response header line: `{line}`"))
            })?;
            resp_headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
        }

        if (100..200).contains(&status_code) && status_code != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(CloudError::Internal(
                    "too many 1xx interim HTTP responses from EC2 endpoint".to_owned(),
                ));
            }
            continue;
        }
        break (status_code, resp_headers);
    };

    let is_chunked = resp_headers.iter().any(|(k, v)| {
        k == "transfer-encoding"
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
    });

    let body_bytes = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some((_, cl_val)) = resp_headers.iter().find(|(k, _)| k == "content-length") {
        let content_length = cl_val.parse::<usize>().map_err(|_| {
            CloudError::Internal(format!("invalid Content-Length header `{cl_val}`"))
        })?;
        if content_length > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(format!(
                "EC2 HTTP response Content-Length {content_length} exceeds limit"
            )));
        }
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed reading EC2 HTTP response body: {e}"))
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        let mut limited = reader.take((MAX_HTTP_BODY_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed reading EOF-terminated EC2 HTTP response body: {e}"
            ))
        })?;
        if buf.len() > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(
                "EC2 HTTP response body exceeded safety limit".to_owned(),
            ));
        }
        buf
    };

    let body_str = String::from_utf8(body_bytes).map_err(|e| {
        CloudError::Internal(format!("EC2 HTTP response body is not valid UTF-8: {e}"))
    })?;

    Ok(Ec2HttpResponse {
        status_code,
        body: body_str,
    })
}

fn read_http_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, CloudError> {
    let mut raw = Vec::new();
    let n = reader.read_until(b'\n', &mut raw).map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed reading HTTP line from EC2 endpoint: {e}"))
    })?;
    if n == 0 {
        return Err(CloudError::ProviderUnavailable(
            "unexpected EOF while reading HTTP response from EC2 endpoint".to_owned(),
        ));
    }
    if raw.len() > max_len {
        return Err(CloudError::Internal(
            "HTTP response line exceeded safety limit".to_owned(),
        ));
    }
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    String::from_utf8(raw)
        .map_err(|e| CloudError::Internal(format!("non-UTF-8 HTTP response line: {e}")))
}

fn parse_http_status_code(status_line: &str) -> Result<u16, CloudError> {
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| CloudError::Internal(format!("empty HTTP status line: `{status_line}`")))?;
    if !version.starts_with("HTTP/1.") {
        return Err(CloudError::Internal(format!(
            "unsupported HTTP response version in `{status_line}`"
        )));
    }
    let code_str = parts.next().ok_or_else(|| {
        CloudError::Internal(format!("missing HTTP status code in `{status_line}`"))
    })?;
    code_str
        .parse::<u16>()
        .map_err(|_| CloudError::Internal(format!("invalid HTTP status code `{code_str}`")))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, CloudError> {
    let mut out = Vec::new();
    loop {
        let size_line = read_http_line(reader, 1024)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| CloudError::Internal(format!("invalid HTTP chunk size `{size_line}`")))?;
        if chunk_len == 0 {
            // Drain optional trailer headers until blank line.
            loop {
                let trailer = read_http_line(reader, MAX_HTTP_HEADER_BYTES)?;
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(
                "chunked EC2 HTTP response exceeded safety limit".to_owned(),
            ));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..]).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed reading HTTP chunk payload: {e}"))
        })?;
        // Consume trailing CRLF after chunk payload.
        let _ = read_http_line(reader, 16)?;
    }
    Ok(out)
}

// ============================================================================
// EC2 Query API (`2016-11-15`) Request Builders
// ============================================================================

/// Build EC2 Query API (`2016-11-15`) form parameters for `CreateFleet` (`Type=instant`).
pub fn build_create_fleet_params(
    cfg: &Ec2FleetConfig,
    req: &FleetLaunchRequest,
) -> Result<Vec<(String, String)>, CloudError> {
    if req.region != cfg.region {
        return Err(CloudError::RegionMismatch {
            expected: cfg.region.clone(),
            actual: req.region.clone(),
        });
    }
    if req.target_count == 0 {
        return Err(CloudError::InvalidRequest(
            "target_count must be > 0".to_owned(),
        ));
    }
    if req.candidate_machine_types.is_empty() {
        return Err(CloudError::InvalidRequest(
            "candidate_machine_types must not be empty".to_owned(),
        ));
    }
    if req.idempotency_token.trim().is_empty() {
        return Err(CloudError::InvalidRequest(
            "idempotency_token must not be empty".to_owned(),
        ));
    }
    if cfg.launch_template_id.trim().is_empty() {
        return Err(CloudError::InvalidRequest(
            "launch_template_id must not be empty".to_owned(),
        ));
    }

    let capacity_str = match req.capacity_type {
        CapacityType::OnDemand => "on-demand",
        CapacityType::Spot => "spot",
        CapacityType::ReservedBareMetal => {
            return Err(CloudError::InvalidRequest(
                "AwsEc2FleetDriver does not support ReservedBareMetal capacity type".to_owned(),
            ));
        }
    };

    for mt in &req.candidate_machine_types {
        let Some(entry) = cfg.catalog.iter().find(|e| e.machine_type() == *mt) else {
            return Err(CloudError::UnknownMachineType(mt.clone()));
        };
        if !entry.supports_capacity(req.capacity_type) {
            return Err(CloudError::InvalidRequest(format!(
                "machine type `{mt}` does not support {:?}",
                req.capacity_type
            )));
        }
    }

    let lt_version = if cfg.launch_template_version.trim().is_empty() {
        DEFAULT_LAUNCH_TEMPLATE_VERSION
    } else {
        cfg.launch_template_version.as_str()
    };

    let mut params = vec![
        ("Action".to_owned(), "CreateFleet".to_owned()),
        ("Version".to_owned(), EC2_API_VERSION.to_owned()),
        ("Type".to_owned(), "instant".to_owned()),
        ("ClientToken".to_owned(), req.idempotency_token.clone()),
        (
            "LaunchTemplateConfigs.1.LaunchTemplateSpecification.LaunchTemplateId".to_owned(),
            cfg.launch_template_id.clone(),
        ),
        (
            "LaunchTemplateConfigs.1.LaunchTemplateSpecification.Version".to_owned(),
            lt_version.to_owned(),
        ),
    ];

    let mut override_idx = 1usize;
    if cfg.subnet_ids.is_empty() {
        for mt in &req.candidate_machine_types {
            params.push((
                format!("LaunchTemplateConfigs.1.Overrides.{override_idx}.InstanceType"),
                mt.clone(),
            ));
            override_idx += 1;
        }
    } else {
        for mt in &req.candidate_machine_types {
            for subnet_id in &cfg.subnet_ids {
                params.push((
                    format!("LaunchTemplateConfigs.1.Overrides.{override_idx}.InstanceType"),
                    mt.clone(),
                ));
                params.push((
                    format!("LaunchTemplateConfigs.1.Overrides.{override_idx}.SubnetId"),
                    subnet_id.clone(),
                ));
                override_idx += 1;
            }
        }
    }

    params.push((
        "TargetCapacitySpecification.TotalTargetCapacity".to_owned(),
        req.target_count.to_string(),
    ));
    params.push((
        "TargetCapacitySpecification.DefaultTargetCapacityType".to_owned(),
        capacity_str.to_owned(),
    ));

    match req.capacity_type {
        CapacityType::Spot => {
            let strategy = if cfg.spot_allocation_strategy.trim().is_empty() {
                DEFAULT_SPOT_ALLOCATION_STRATEGY
            } else {
                cfg.spot_allocation_strategy.as_str()
            };
            params.push((
                "SpotOptions.AllocationStrategy".to_owned(),
                strategy.to_owned(),
            ));
        }
        CapacityType::OnDemand => {
            let strategy = if cfg.on_demand_allocation_strategy.trim().is_empty() {
                DEFAULT_ON_DEMAND_ALLOCATION_STRATEGY
            } else {
                cfg.on_demand_allocation_strategy.as_str()
            };
            params.push((
                "OnDemandOptions.AllocationStrategy".to_owned(),
                strategy.to_owned(),
            ));
        }
        CapacityType::ReservedBareMetal => unreachable!("rejected above"),
    }

    params.push((
        "TagSpecification.1.ResourceType".to_owned(),
        "instance".to_owned(),
    ));
    params.push((
        "TagSpecification.1.Tag.1.Key".to_owned(),
        "rvisor:cluster".to_owned(),
    ));
    params.push((
        "TagSpecification.1.Tag.1.Value".to_owned(),
        cfg.cluster_tag.clone(),
    ));
    params.push((
        "TagSpecification.1.Tag.2.Key".to_owned(),
        "rvisor:region".to_owned(),
    ));
    params.push((
        "TagSpecification.1.Tag.2.Value".to_owned(),
        cfg.region.clone(),
    ));

    Ok(params)
}

/// Build EC2 Query API (`2016-11-15`) form parameters for `DescribeInstances` filtered by
/// `tag:rvisor:cluster=<cluster_tag>` and active/transitional instance states.
pub fn build_describe_instances_params(cfg: &Ec2FleetConfig) -> Vec<(String, String)> {
    build_describe_instances_params_with_token(cfg, None)
}

fn build_describe_instances_params_with_token(
    cfg: &Ec2FleetConfig,
    next_token: Option<&str>,
) -> Vec<(String, String)> {
    let mut params = vec![
        ("Action".to_owned(), "DescribeInstances".to_owned()),
        ("Version".to_owned(), EC2_API_VERSION.to_owned()),
        ("Filter.1.Name".to_owned(), "tag:rvisor:cluster".to_owned()),
        ("Filter.1.Value.1".to_owned(), cfg.cluster_tag.clone()),
        ("Filter.2.Name".to_owned(), "instance-state-name".to_owned()),
        ("Filter.2.Value.1".to_owned(), "pending".to_owned()),
        ("Filter.2.Value.2".to_owned(), "running".to_owned()),
        ("Filter.2.Value.3".to_owned(), "stopping".to_owned()),
        ("Filter.2.Value.4".to_owned(), "shutting-down".to_owned()),
    ];
    if let Some(token) = next_token
        && !token.is_empty()
    {
        params.push(("NextToken".to_owned(), token.to_owned()));
    }
    params
}

/// Build EC2 Query API (`2016-11-15`) form parameters for `TerminateInstances`.
pub fn build_terminate_instances_params(ids: &[String]) -> Vec<(String, String)> {
    let mut params = Vec::with_capacity(2 + ids.len());
    params.push(("Action".to_owned(), "TerminateInstances".to_owned()));
    params.push(("Version".to_owned(), EC2_API_VERSION.to_owned()));
    for (idx, id) in ids.iter().enumerate() {
        params.push((format!("InstanceId.{}", idx + 1), id.clone()));
    }
    params
}

// ============================================================================
// Minimal Zero-Dependency XML Parser & EC2 Response Parsers
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
struct XmlElement {
    name: String,
    text: String,
    children: Vec<XmlElement>,
}

impl XmlElement {
    fn child(&self, name: &str) -> Option<&XmlElement> {
        self.children.iter().find(|c| c.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlElement> {
        self.children.iter().filter(move |c| c.name == name)
    }

    fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|c| c.text.trim())
    }

    fn path_text(&self, path: &[&str]) -> Option<&str> {
        let mut cur = self;
        for &seg in path {
            cur = cur.child(seg)?;
        }
        Some(cur.text.trim())
    }
}

struct XmlParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn parse_document(&mut self) -> Result<XmlElement, CloudError> {
        // Strip optional UTF-8 BOM.
        if self.bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.pos = 3;
        }
        self.skip_misc()?;
        let root = self.parse_element(0)?;
        Ok(root)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_misc(&mut self) -> Result<(), CloudError> {
        loop {
            self.skip_ws();
            if self.starts_with("<?") {
                self.advance_past("?>")?;
            } else if self.starts_with("<!--") {
                self.advance_past("-->")?;
            } else if self.starts_with("<!DOCTYPE") {
                self.advance_past(">")?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    fn advance_past(&mut self, marker: &str) -> Result<(), CloudError> {
        let Some(rel) = self.src[self.pos..].find(marker) else {
            return Err(CloudError::Internal(format!(
                "unterminated XML construct (expected `{marker}`)"
            )));
        };
        self.pos += rel + marker.len();
        Ok(())
    }

    fn parse_element(&mut self, depth: usize) -> Result<XmlElement, CloudError> {
        if depth > MAX_XML_DEPTH {
            return Err(CloudError::Internal(
                "XML nesting depth limit exceeded".to_owned(),
            ));
        }
        if !self.starts_with("<") {
            return Err(CloudError::Internal(format!(
                "expected `<` at XML byte offset {}",
                self.pos
            )));
        }
        self.pos += 1;
        let raw_name = self.parse_name()?;
        let name = strip_xml_namespace_prefix(raw_name).to_owned();

        // Skip attributes until `>` or `/>`.
        let self_closing = loop {
            self.skip_ws();
            if self.starts_with("/>") {
                self.pos += 2;
                break true;
            }
            if self.starts_with(">") {
                self.pos += 1;
                break false;
            }
            // Parse attribute name = "value" or 'value'.
            let _attr_name = self.parse_name()?;
            self.skip_ws();
            if !self.starts_with("=") {
                return Err(CloudError::Internal(format!(
                    "expected `=` in XML attribute at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            self.skip_ws();
            let quote = match self.bytes.get(self.pos) {
                Some(&b'"') => b'"',
                Some(&b'\'') => b'\'',
                _ => {
                    return Err(CloudError::Internal(format!(
                        "expected quoted XML attribute value at offset {}",
                        self.pos
                    )));
                }
            };
            self.pos += 1;
            while let Some(&b) = self.bytes.get(self.pos) {
                self.pos += 1;
                if b == quote {
                    break;
                }
            }
        };

        if self_closing {
            return Ok(XmlElement {
                name,
                text: String::new(),
                children: Vec::new(),
            });
        }

        let mut text = String::new();
        let mut children = Vec::new();

        loop {
            if self.pos >= self.bytes.len() {
                return Err(CloudError::Internal(format!(
                    "unexpected EOF inside XML element `<{name}>`"
                )));
            }
            if self.starts_with("</") {
                self.pos += 2;
                let close_raw = self.parse_name()?;
                let close_name = strip_xml_namespace_prefix(close_raw);
                self.skip_ws();
                if !self.starts_with(">") {
                    return Err(CloudError::Internal(format!(
                        "expected `>` closing `</{close_name}>` at offset {}",
                        self.pos
                    )));
                }
                self.pos += 1;
                if close_name != name {
                    return Err(CloudError::Internal(format!(
                        "mismatched XML closing tag: expected `</{name}>`, got `</{close_name}>`"
                    )));
                }
                break;
            } else if self.starts_with("<!--") {
                self.advance_past("-->")?;
            } else if self.starts_with("<![CDATA[") {
                self.pos += 9;
                let Some(rel) = self.src[self.pos..].find("]]>") else {
                    return Err(CloudError::Internal("unterminated XML CDATA".to_owned()));
                };
                text.push_str(&self.src[self.pos..self.pos + rel]);
                self.pos += rel + 3;
            } else if self.starts_with("<?") {
                self.advance_past("?>")?;
            } else if self.starts_with("<") {
                children.push(self.parse_element(depth + 1)?);
            } else {
                let start = self.pos;
                while let Some(&b) = self.bytes.get(self.pos) {
                    if b == b'<' {
                        break;
                    }
                    self.pos += 1;
                }
                let raw_chunk = &self.src[start..self.pos];
                text.push_str(&decode_xml_entities(raw_chunk));
            }
        }

        Ok(XmlElement {
            name,
            text,
            children,
        })
    }

    fn parse_name(&mut self) -> Result<&'a str, CloudError> {
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(CloudError::Internal(format!(
                "expected XML identifier at offset {}",
                self.pos
            )));
        }
        Ok(&self.src[start..self.pos])
    }
}

fn strip_xml_namespace_prefix(name: &str) -> &str {
    match name.rsplit_once(':') {
        Some((_, local)) => local,
        None => name,
    }
}

fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn parse_xml(xml: &str) -> Result<XmlElement, CloudError> {
    XmlParser::new(xml).parse_document()
}

fn map_ec2_error_code(
    code: &str,
    message: &str,
    capacity_hint: CapacityType,
    requested_hint: u32,
) -> CloudError {
    match code {
        "VcpuLimitExceeded" | "InstanceLimitExceeded" | "MaxSpotInstanceCountExceeded" => {
            CloudError::QuotaExceeded {
                capacity_type: capacity_hint,
                requested: requested_hint,
                available: 0,
            }
        }
        "RequestLimitExceeded" | "ServiceUnavailable" | "InternalError" => {
            CloudError::ProviderUnavailable(format!("{code}: {message}"))
        }
        "InvalidParameterValue"
        | "InvalidParameterCombination"
        | "MissingParameter"
        | "InvalidLaunchTemplateId.NotFound"
        | "InvalidLaunchTemplateId.Malformed"
        | "InvalidSubnetID.NotFound"
        | "InvalidInstanceID.Malformed"
        | "InvalidInstanceID.NotFound"
        | "AuthFailure"
        | "UnauthorizedOperation" => CloudError::InvalidRequest(format!("{code}: {message}")),
        _ => CloudError::Internal(format!("{code}: {message}")),
    }
}

fn try_extract_ec2_response_error(
    root: &XmlElement,
    capacity_hint: CapacityType,
    requested_hint: u32,
) -> Option<CloudError> {
    if root.name != "Response" {
        return None;
    }
    let err_elem = root.child("Errors")?.child("Error")?;
    let code = err_elem.child_text("Code").unwrap_or("UnknownError");
    let message = err_elem.child_text("Message").unwrap_or("");
    Some(map_ec2_error_code(
        code,
        message,
        capacity_hint,
        requested_hint,
    ))
}

fn parse_capacity_lifecycle(raw: Option<&str>, fallback: CapacityType) -> CapacityType {
    match raw.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("spot") => CapacityType::Spot,
        Some(s) if s.eq_ignore_ascii_case("on-demand") => CapacityType::OnDemand,
        _ => fallback,
    }
}

fn is_capacity_error_code(code: &str) -> bool {
    matches!(
        code,
        "InsufficientInstanceCapacity"
            | "SpotMaxPriceTooLow"
            | "UnfulfillableCapacity"
            | "MaxSpotInstanceCountExceeded"
            | "InstanceLimitExceeded"
    )
}

/// Parse an EC2 `CreateFleetResponse` (or top-level `<Response><Errors>` XML error) into a
/// [`FleetLaunchResult`].
pub fn parse_create_fleet_xml(
    xml: &str,
    region: &str,
    fallback_capacity: CapacityType,
    now_unix_ms: u64,
) -> Result<FleetLaunchResult, CloudError> {
    let root = parse_xml(xml)?;
    if let Some(err) = try_extract_ec2_response_error(&root, fallback_capacity, 0) {
        return Err(err);
    }

    let mut launched = Vec::new();
    if let Some(instances_set) = root
        .child("fleetInstanceSet")
        .or_else(|| root.child("instancesSet"))
    {
        for item in instances_set.children_named("item") {
            let machine_type = item
                .child_text("instanceType")
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.path_text(&["launchTemplateAndOverrides", "overrides", "instanceType"])
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("unknown")
                .to_owned();
            let capacity_type =
                parse_capacity_lifecycle(item.child_text("lifecycle"), fallback_capacity);
            let availability_zone = item
                .child_text("availabilityZone")
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.path_text(&[
                        "launchTemplateAndOverrides",
                        "overrides",
                        "availabilityZone",
                    ])
                    .filter(|s| !s.is_empty())
                })
                .or_else(|| item.child_text("subnetId").filter(|s| !s.is_empty()))
                .or_else(|| {
                    item.path_text(&["launchTemplateAndOverrides", "overrides", "subnetId"])
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("")
                .to_owned();

            if let Some(ids_elem) = item.child("instanceIds") {
                for id_item in ids_elem.children_named("item") {
                    let instance_id = id_item.text.trim();
                    if instance_id.is_empty() {
                        continue;
                    }
                    launched.push(CloudInstance {
                        instance_id: instance_id.to_owned(),
                        machine_type: machine_type.clone(),
                        capacity_type,
                        region: region.to_owned(),
                        availability_zone: availability_zone.clone(),
                        provider_state: ProviderInstanceState::Pending,
                        launched_at_unix_ms: now_unix_ms,
                        worker_id: None,
                        labels: BTreeMap::new(),
                    });
                }
            }
        }
    }

    let mut insufficient_capacity = Vec::new();
    let mut non_capacity_error: Option<CloudError> = None;
    if let Some(error_set) = root.child("errorSet") {
        for item in error_set.children_named("item") {
            let error_code = item.child_text("errorCode").unwrap_or("UnknownError");
            let error_message = item.child_text("errorMessage").unwrap_or("");
            let machine_type = item
                .path_text(&["launchTemplateAndOverrides", "overrides", "instanceType"])
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            let capacity_type =
                parse_capacity_lifecycle(item.child_text("lifecycle"), fallback_capacity);

            if is_capacity_error_code(error_code) {
                let reason = if error_message.is_empty() {
                    error_code.to_owned()
                } else {
                    format!("{error_code}: {error_message}")
                };
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type,
                    capacity_type,
                    reason,
                });
            } else if non_capacity_error.is_none() {
                non_capacity_error = Some(map_ec2_error_code(
                    error_code,
                    error_message,
                    capacity_type,
                    0,
                ));
            }
        }
    }

    if launched.is_empty()
        && insufficient_capacity.is_empty()
        && let Some(err) = non_capacity_error
    {
        return Err(err);
    }

    Ok(FleetLaunchResult {
        launched,
        insufficient_capacity,
    })
}

/// Parse an EC2 `DescribeInstancesResponse` XML document into a list of [`CloudInstance`]s.
pub fn parse_describe_instances_xml(
    xml: &str,
    region: &str,
) -> Result<Vec<CloudInstance>, CloudError> {
    parse_describe_instances_page_xml(xml, region).map(|(instances, _)| instances)
}

fn parse_describe_instances_page_xml(
    xml: &str,
    region: &str,
) -> Result<(Vec<CloudInstance>, Option<String>), CloudError> {
    let root = parse_xml(xml)?;
    if let Some(err) = try_extract_ec2_response_error(&root, CapacityType::OnDemand, 0) {
        return Err(err);
    }

    let mut instances = Vec::new();
    if let Some(res_set) = root.child("reservationSet") {
        for reservation in res_set.children_named("item") {
            let Some(inst_set) = reservation.child("instancesSet") else {
                continue;
            };
            for item in inst_set.children_named("item") {
                let Some(instance_id) = item.child_text("instanceId").filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let machine_type = item
                    .child_text("instanceType")
                    .unwrap_or("unknown")
                    .to_owned();
                let capacity_type = parse_capacity_lifecycle(
                    item.child_text("instanceLifecycle"),
                    CapacityType::OnDemand,
                );
                let provider_state = match item.path_text(&["instanceState", "name"]).unwrap_or("")
                {
                    "pending" => ProviderInstanceState::Pending,
                    "running" => ProviderInstanceState::Running,
                    "stopping" | "shutting-down" => ProviderInstanceState::Stopping,
                    "stopped" | "terminated" => ProviderInstanceState::Terminated,
                    _ => ProviderInstanceState::Pending,
                };
                let availability_zone = item
                    .path_text(&["placement", "availabilityZone"])
                    .unwrap_or("")
                    .to_owned();
                let launched_at_unix_ms = item
                    .child_text("launchTime")
                    .filter(|s| !s.is_empty())
                    .and_then(|s| parse_rfc3339_unix_ms(s).ok())
                    .unwrap_or(0);

                let mut labels = BTreeMap::new();
                let mut worker_id = None;
                if let Some(tag_set) = item.child("tagSet") {
                    for tag in tag_set.children_named("item") {
                        if let Some(k) = tag.child_text("key").filter(|s| !s.is_empty()) {
                            let v = tag.child_text("value").unwrap_or("").to_owned();
                            if k == "rvisor:worker_id" && !v.is_empty() {
                                worker_id = Some(v.clone());
                            }
                            labels.insert(k.to_owned(), v);
                        }
                    }
                }

                instances.push(CloudInstance {
                    instance_id: instance_id.to_owned(),
                    machine_type,
                    capacity_type,
                    region: region.to_owned(),
                    availability_zone,
                    provider_state,
                    launched_at_unix_ms,
                    worker_id,
                    labels,
                });
            }
        }
    }

    let next_token = root
        .child_text("nextToken")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok((instances, next_token))
}

/// Parse an EC2 `TerminateInstancesResponse` XML document into accepted instance IDs.
pub fn parse_terminate_instances_xml(xml: &str) -> Result<Vec<String>, CloudError> {
    let root = parse_xml(xml)?;
    if let Some(err) = try_extract_ec2_response_error(&root, CapacityType::OnDemand, 0) {
        return Err(err);
    }

    let mut terminated = Vec::new();
    if let Some(inst_set) = root.child("instancesSet") {
        for item in inst_set.children_named("item") {
            if let Some(id) = item.child_text("instanceId").filter(|s| !s.is_empty()) {
                terminated.push(id.to_owned());
            }
        }
    }
    Ok(terminated)
}

// ============================================================================
// AwsEc2FleetDriver
// ============================================================================

/// Concrete AWS EC2 `CreateFleet` instant-mode [`CloudDriver`] implementation.
pub struct AwsEc2FleetDriver<T = StdHttpEc2Transport> {
    config: Ec2FleetConfig,
    credentials: AwsCredentials,
    clock: Arc<dyn Clock>,
    transport: T,
    quotas: Mutex<CloudQuota>,
    tracked_instances: Mutex<BTreeMap<String, (String, CapacityType)>>,
}

impl<T> fmt::Debug for AwsEc2FleetDriver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsEc2FleetDriver")
            .field("region", &self.config.region)
            .field("cluster_tag", &self.config.cluster_tag)
            .field("launch_template_id", &self.config.launch_template_id)
            .field("endpoint", &self.config.effective_endpoint())
            .field("catalog_len", &self.config.catalog.len())
            .finish()
    }
}

impl AwsEc2FleetDriver<StdHttpEc2Transport> {
    /// Construct an [`AwsEc2FleetDriver`] using the default [`StdHttpEc2Transport`].
    pub fn new(config: Ec2FleetConfig, credentials: AwsCredentials, clock: Arc<dyn Clock>) -> Self {
        let transport = StdHttpEc2Transport::new(config.request_timeout);
        Self::with_transport(config, credentials, clock, transport)
    }
}

impl<T> AwsEc2FleetDriver<T> {
    /// Construct an [`AwsEc2FleetDriver`] with a custom [`Ec2HttpTransport`].
    pub fn with_transport(
        config: Ec2FleetConfig,
        credentials: AwsCredentials,
        clock: Arc<dyn Clock>,
        transport: T,
    ) -> Self {
        let quotas = Mutex::new(config.quotas.clone());
        Self {
            config,
            credentials,
            clock,
            transport,
            quotas,
            tracked_instances: Mutex::new(BTreeMap::new()),
        }
    }

    /// Borrow the driver's [`Ec2FleetConfig`].
    pub fn config(&self) -> &Ec2FleetConfig {
        &self.config
    }

    /// Borrow the underlying [`Ec2HttpTransport`].
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Refresh the driver's local remaining [`CloudQuota`] snapshot.
    pub fn set_quotas(&self, quotas: CloudQuota) {
        *self.lock_quotas() = quotas;
    }

    fn lock_quotas(&self) -> MutexGuard<'_, CloudQuota> {
        self.quotas
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_tracked(&self) -> MutexGuard<'_, BTreeMap<String, (String, CapacityType)>> {
        self.tracked_instances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn catalog_entry(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.config
            .catalog
            .iter()
            .find(|e| e.machine_type() == machine_type)
    }
}

impl<T: Ec2HttpTransport> AwsEc2FleetDriver<T> {
    fn execute_signed_post(
        &self,
        params: &[(String, String)],
        capacity_hint: CapacityType,
        requested_hint: u32,
    ) -> Result<Ec2HttpResponse, CloudError> {
        let endpoint = self.config.effective_endpoint();
        let parsed = parse_endpoint_url(&endpoint)?;
        let body = encode_form_params(params);
        let unix_secs = self.clock.now_unix_ms() / 1000;

        let sig = sign_ec2_post_request(
            &self.credentials,
            &self.config.region,
            &parsed.host_header,
            &parsed.path,
            body.as_bytes(),
            unix_secs,
        );

        let mut headers = Vec::with_capacity(5);
        headers.push(("Content-Type".to_owned(), EC2_FORM_CONTENT_TYPE.to_owned()));
        headers.push(("X-Amz-Date".to_owned(), sig.amz_date));
        headers.push(("X-Amz-Content-Sha256".to_owned(), sig.content_sha256));
        headers.push(("Authorization".to_owned(), sig.authorization));
        if let Some(tok) = sig.security_token {
            headers.push(("X-Amz-Security-Token".to_owned(), tok));
        }

        let resp = self.transport.post_form(&endpoint, &headers, &body)?;
        if !(200..300).contains(&resp.status_code) {
            if let Ok(root) = parse_xml(&resp.body)
                && let Some(err) =
                    try_extract_ec2_response_error(&root, capacity_hint, requested_hint)
            {
                return Err(err);
            }
            let summary = format!("EC2 HTTP {}: {}", resp.status_code, resp.body.trim());
            return Err(match resp.status_code {
                429 | 500..=599 => CloudError::ProviderUnavailable(summary),
                400..=499 => CloudError::InvalidRequest(summary),
                _ => CloudError::Internal(summary),
            });
        }

        Ok(resp)
    }
}

impl<T: Ec2HttpTransport> CloudDriver for AwsEc2FleetDriver<T> {
    fn provider(&self) -> &str {
        "aws"
    }

    fn region(&self) -> &str {
        &self.config.region
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        let mut all_instances = Vec::new();
        let mut next_token: Option<String> = None;

        for _ in 0..MAX_DESCRIBE_PAGES {
            let params =
                build_describe_instances_params_with_token(&self.config, next_token.as_deref());
            let resp = self.execute_signed_post(&params, CapacityType::OnDemand, 0)?;
            let (page_instances, token) =
                parse_describe_instances_page_xml(&resp.body, &self.config.region)?;
            {
                let mut tracked = self.lock_tracked();
                for inst in &page_instances {
                    tracked.insert(
                        inst.instance_id.clone(),
                        (inst.machine_type.clone(), inst.capacity_type),
                    );
                }
            }
            all_instances.extend(page_instances);
            match token {
                Some(t) if !t.is_empty() => next_token = Some(t),
                _ => break,
            }
        }

        Ok(all_instances)
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.config.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        Ok(self.lock_quotas().clone())
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        let params = build_create_fleet_params(&self.config, req)?;
        let resp = self.execute_signed_post(&params, req.capacity_type, req.target_count)?;
        let now_ms = self.clock.now_unix_ms();
        let result =
            parse_create_fleet_xml(&resp.body, &self.config.region, req.capacity_type, now_ms)?;

        if !result.launched.is_empty() {
            let mut quotas = self.lock_quotas();
            let mut tracked = self.lock_tracked();
            for inst in &result.launched {
                if let Some(entry) = self.catalog_entry(&inst.machine_type) {
                    quotas.consume(entry, inst.capacity_type, 1);
                }
                tracked.insert(
                    inst.instance_id.clone(),
                    (inst.machine_type.clone(), inst.capacity_type),
                );
            }
        }

        Ok(result)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut terminated = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(TERMINATE_CHUNK_SIZE) {
            let params = build_terminate_instances_params(chunk);
            let resp = self.execute_signed_post(&params, CapacityType::OnDemand, 0)?;
            let accepted = parse_terminate_instances_xml(&resp.body)?;
            if !accepted.is_empty() {
                let mut quotas = self.lock_quotas();
                let mut tracked = self.lock_tracked();
                for id in &accepted {
                    if let Some((machine_type, capacity_type)) = tracked.remove(id)
                        && let Some(entry) = self.catalog_entry(&machine_type)
                    {
                        quotas.release(entry, capacity_type, 1);
                    }
                }
            }
            terminated.extend(accepted);
        }

        Ok(terminated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encode_and_form_params() {
        assert_eq!(
            percent_encode_rfc3986("abc-123_456.789~"),
            "abc-123_456.789~"
        );
        assert_eq!(percent_encode_rfc3986("$Default"), "%24Default");
        assert_eq!(percent_encode_rfc3986("rvisor:cluster"), "rvisor%3Acluster");
        let encoded = encode_form_params(&[
            ("Action".to_owned(), "CreateFleet".to_owned()),
            ("Tag.1.Key".to_owned(), "rvisor:cluster".to_owned()),
        ]);
        assert_eq!(encoded, "Action=CreateFleet&Tag.1.Key=rvisor%3Acluster");
    }

    #[test]
    fn endpoint_parser_handles_http_https_ports_and_ipv6() {
        let p1 = parse_endpoint_url("https://ec2.us-west-2.amazonaws.com/").unwrap();
        assert!(p1.is_https);
        assert_eq!(p1.host, "ec2.us-west-2.amazonaws.com");
        assert_eq!(p1.port, 443);
        assert_eq!(p1.host_header, "ec2.us-west-2.amazonaws.com");
        assert_eq!(p1.connect_addr, "ec2.us-west-2.amazonaws.com:443");
        assert_eq!(p1.path, "/");

        let p2 = parse_endpoint_url("http://127.0.0.1:4566/ec2").unwrap();
        assert!(!p2.is_https);
        assert_eq!(p2.host, "127.0.0.1");
        assert_eq!(p2.port, 4566);
        assert_eq!(p2.host_header, "127.0.0.1:4566");
        assert_eq!(p2.connect_addr, "127.0.0.1:4566");
        assert_eq!(p2.path, "/ec2");

        let p3 = parse_endpoint_url("http://[::1]:8080").unwrap();
        assert_eq!(p3.host, "::1");
        assert_eq!(p3.port, 8080);
        assert_eq!(p3.host_header, "[::1]:8080");
        assert_eq!(p3.connect_addr, "[::1]:8080");
        assert_eq!(p3.path, "/");
    }
}
