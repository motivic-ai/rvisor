//! Concrete Azure Virtual Machine Scale Sets (VMSS) Spot [`CloudDriver`] adapter
//! (`AzureSpotDriver`).
//!
//! Implements:
//! - [`AzureAuthConfig`] supporting static OAuth2 bearer tokens (redacted in `Debug`) and Azure
//!   IMDS Managed Identity token acquisition with deterministic [`Clock`]-based expiry caching
//! - [`AzureSpotConfig`] supporting Spot (`priority: "Spot"`, `evictionPolicy`,
//!   `billingProfile.maxPrice`) and On-Demand (`priority: "Regular"`), optional subnet/image
//!   resource IDs, availability zones, tags, and machine-type mapping
//! - Pluggable [`AzureHttpTransport`] with pure [`AzureHttpRequest`] / [`AzureHttpResponse`]
//!   types and a concrete [`StdHttpAzureTransport`] supporting both `http://` (loopback mocks and
//!   Azure IMDS) and `https://` (`rustls` + `webpki-roots`)
//! - Pure Azure ARM request builders and response parsers for VMSS creation, VM listing (with
//!   `nextLink` pagination), VM/VMSS instance deletion (with idempotent `404`), and Compute
//!   regional `usages` quota queries

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rustls_pki_types::ServerName;

use crate::ec2_fleet::percent_encode_rfc3986;
use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, InsufficientCapacityError, MachineCatalogEntry, ProviderInstanceState,
    QuotaLimit,
};
use crate::json::{JsonValue, json_quote, parse_json, parse_rfc3339_unix_ms};

/// Default Azure Resource Manager (ARM) API endpoint.
pub const DEFAULT_AZURE_API_ENDPOINT: &str = "https://management.azure.com";

/// Default Azure Compute ARM API version.
pub const DEFAULT_AZURE_API_VERSION: &str = "2024-07-01";

/// Default Azure Instance Metadata Service (IMDS) endpoint.
pub const DEFAULT_AZURE_IMDS_ENDPOINT: &str = "http://169.254.169.254";

/// Default Azure IMDS OAuth2 token API version.
pub const DEFAULT_AZURE_IMDS_API_VERSION: &str = "2018-02-01";

/// Default OAuth2 resource audience for Azure Resource Manager.
pub const DEFAULT_AZURE_RESOURCE: &str = "https://management.azure.com/";

/// Default per-request HTTP timeout for [`AzureSpotConfig`] and [`StdHttpAzureTransport`].
pub const DEFAULT_AZURE_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default safety margin before token expiration (60 seconds) at which Managed Identity tokens are
/// refreshed.
pub const DEFAULT_AZURE_TOKEN_SAFETY_MARGIN_MS: u64 = 60_000;

/// Default Azure Spot `billingProfile.maxPrice` (`-1.0` = pay up to on-demand price cap).
pub const DEFAULT_AZURE_MAX_PRICE_USD: f64 = -1.0;

/// Default VMSS name prefix.
pub const DEFAULT_AZURE_VMSS_PREFIX: &str = "rvisor";

const MAX_HTTP_HEADER_LINES: usize = 256;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_LIST_PAGES: usize = 1000;

/// Azure Spot VM eviction policy (`properties.virtualMachineProfile.evictionPolicy`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum AzureEvictionPolicy {
    #[default]
    Delete,
    Deallocate,
}

impl AzureEvictionPolicy {
    /// Wire representation expected by Azure Compute ARM API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "Delete",
            Self::Deallocate => "Deallocate",
        }
    }
}

/// Authentication configuration for [`AzureSpotDriver`].
///
/// [`fmt::Debug`] redacts static bearer tokens so secrets are never leaked into logs or errors.
#[derive(Clone, Eq, PartialEq)]
pub enum AzureAuthConfig {
    /// Pre-supplied OAuth2 bearer token (useful for tests and external token brokers).
    StaticBearerToken(String),
    /// Azure IMDS Managed Identity token acquisition with [`Clock`]-driven expiry caching.
    ManagedIdentity {
        imds_endpoint: String,
        client_id: Option<String>,
        resource: String,
    },
}

impl AzureAuthConfig {
    /// Construct a static bearer token auth configuration.
    pub fn static_bearer(token: impl Into<String>) -> Self {
        Self::StaticBearerToken(token.into())
    }

    /// Construct a system-assigned Managed Identity auth configuration using standard IMDS
    /// defaults.
    pub fn managed_identity() -> Self {
        Self::ManagedIdentity {
            imds_endpoint: DEFAULT_AZURE_IMDS_ENDPOINT.to_owned(),
            client_id: None,
            resource: DEFAULT_AZURE_RESOURCE.to_owned(),
        }
    }

    /// Construct a user-assigned Managed Identity auth configuration for `client_id`.
    pub fn user_assigned_managed_identity(client_id: impl Into<String>) -> Self {
        Self::ManagedIdentity {
            imds_endpoint: DEFAULT_AZURE_IMDS_ENDPOINT.to_owned(),
            client_id: Some(client_id.into()),
            resource: DEFAULT_AZURE_RESOURCE.to_owned(),
        }
    }
}

impl fmt::Debug for AzureAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaticBearerToken(_) => f
                .debug_tuple("StaticBearerToken")
                .field(&"[REDACTED]")
                .finish(),
            Self::ManagedIdentity {
                imds_endpoint,
                client_id,
                resource,
            } => f
                .debug_struct("ManagedIdentity")
                .field("imds_endpoint", imds_endpoint)
                .field("client_id", client_id)
                .field("resource", resource)
                .finish(),
        }
    }
}

/// Configuration for [`AzureSpotDriver`].
#[derive(Clone, Debug, PartialEq)]
pub struct AzureSpotConfig {
    /// Azure subscription ID (UUID).
    pub subscription_id: String,
    /// Azure resource group name.
    pub resource_group: String,
    /// Azure region / location (e.g. `"eastus"`, `"westus2"`).
    pub location: String,
    /// Cluster tag value applied as `rvisor-cluster=<cluster_tag>`.
    pub cluster_tag: String,
    /// Optional pool tag value applied as `rvisor-pool=<pool_tag>`.
    pub pool_tag: Option<String>,
    /// Optional worker class tag value applied as `rvisor-worker-class=<worker_class_tag>`.
    pub worker_class_tag: Option<String>,
    /// Prefix used when naming created VMSS resources (default `"rvisor"`).
    pub vmss_prefix: String,
    /// Optional Azure Virtual Network subnet ARM resource ID.
    pub subnet_id: Option<String>,
    /// Optional Azure Compute Gallery / custom image ARM resource ID.
    pub image_id: Option<String>,
    /// Maximum hourly Spot price in USD (`-1.0` default = up to on-demand cap).
    pub max_price_usd: Option<f64>,
    /// Spot eviction policy (`Delete` or `Deallocate`, default `Delete`).
    pub eviction_policy: AzureEvictionPolicy,
    /// Azure Compute ARM API version (default `"2024-07-01"`).
    pub api_version: String,
    /// Azure ARM base URL (default `"https://management.azure.com"`).
    pub api_endpoint: String,
    /// Per-request HTTP connect/read/write timeout (default 15s).
    pub request_timeout: Duration,
    /// Safety margin in milliseconds subtracted from IMDS token `expires_on` before refresh.
    pub token_safety_margin_ms: u64,
    /// Authentication mode (static bearer token or IMDS Managed Identity).
    pub auth: AzureAuthConfig,
    /// Optional Azure availability zones (e.g. `["1", "2"]`).
    pub availability_zones: Vec<String>,
    /// Optional mapping from logical machine type names to Azure VM SKUs.
    pub machine_type_map: BTreeMap<String, String>,
    /// Extra ARM resource tags applied to created VMSS/VMs.
    pub tags: BTreeMap<String, String>,
    /// Static/cached machine catalog supported in this region.
    pub catalog: Vec<MachineCatalogEntry>,
    /// Initial/fallback regional and per-family cloud quotas.
    pub quotas: CloudQuota,
}

impl AzureSpotConfig {
    /// Construct an [`AzureSpotConfig`] with standard Azure Spot defaults.
    pub fn new(
        subscription_id: impl Into<String>,
        resource_group: impl Into<String>,
        location: impl Into<String>,
        cluster_tag: impl Into<String>,
        auth: AzureAuthConfig,
        catalog: Vec<MachineCatalogEntry>,
        quotas: CloudQuota,
    ) -> Self {
        Self {
            subscription_id: subscription_id.into(),
            resource_group: resource_group.into(),
            location: location.into(),
            cluster_tag: cluster_tag.into(),
            pool_tag: None,
            worker_class_tag: None,
            vmss_prefix: DEFAULT_AZURE_VMSS_PREFIX.to_owned(),
            subnet_id: None,
            image_id: None,
            max_price_usd: Some(DEFAULT_AZURE_MAX_PRICE_USD),
            eviction_policy: AzureEvictionPolicy::Delete,
            api_version: DEFAULT_AZURE_API_VERSION.to_owned(),
            api_endpoint: DEFAULT_AZURE_API_ENDPOINT.to_owned(),
            request_timeout: DEFAULT_AZURE_REQUEST_TIMEOUT,
            token_safety_margin_ms: DEFAULT_AZURE_TOKEN_SAFETY_MARGIN_MS,
            auth,
            availability_zones: Vec::new(),
            machine_type_map: BTreeMap::new(),
            tags: BTreeMap::new(),
            catalog,
            quotas,
        }
    }

    /// Resolve a requested machine type through `machine_type_map` if present.
    pub fn resolve_machine_type<'a>(&'a self, requested: &'a str) -> &'a str {
        self.machine_type_map
            .get(requested)
            .map(String::as_str)
            .unwrap_or(requested)
    }

    /// Effective `billingProfile.maxPrice` for Spot instances (`-1.0` default).
    pub fn effective_max_price_usd(&self) -> f64 {
        self.max_price_usd.unwrap_or(DEFAULT_AZURE_MAX_PRICE_USD)
    }
}

// ============================================================================
// Pluggable HTTP Transport
// ============================================================================

/// Pure HTTP request passed to [`AzureHttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AzureHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Pure HTTP response returned by [`AzureHttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AzureHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl AzureHttpResponse {
    /// Look up the first header matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Injectable synchronous HTTP transport used by [`AzureSpotDriver`] for both Azure ARM API calls
/// and IMDS Managed Identity token requests.
pub trait AzureHttpTransport: Send + Sync {
    /// Execute an HTTP request and return the raw status, headers, and body.
    fn send(&self, req: &AzureHttpRequest) -> Result<AzureHttpResponse, CloudError>;
}

/// Concrete HTTP/1.1 + HTTPS (`rustls` + `webpki-roots`) transport backed by `std::net::TcpStream`.
#[derive(Clone)]
pub struct StdHttpAzureTransport {
    timeout: Duration,
    tls_config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for StdHttpAzureTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdHttpAzureTransport")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for StdHttpAzureTransport {
    fn default() -> Self {
        Self::new(DEFAULT_AZURE_REQUEST_TIMEOUT)
    }
}

impl StdHttpAzureTransport {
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
struct ParsedAzureUrl {
    is_https: bool,
    host: String,
    host_header: String,
    connect_addr: String,
    request_target: String,
}

fn parse_azure_url(url: &str) -> Result<ParsedAzureUrl, CloudError> {
    let trimmed = url.trim();
    let (is_https, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r, 443u16)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r, 80u16)
    } else {
        return Err(CloudError::InvalidRequest(format!(
            "unsupported Azure endpoint scheme in `{url}` (expected http:// or https://)"
        )));
    };

    let (authority, request_target) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => match rest.find('?') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        },
    };
    let request_target = if request_target.starts_with('?') {
        format!("/{request_target}")
    } else if request_target.is_empty() {
        "/".to_owned()
    } else {
        request_target.to_owned()
    };

    if authority.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "missing host in Azure URL `{url}`"
        )));
    }

    let (host, port_opt) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_bracket) = after_bracket.find(']') else {
            return Err(CloudError::InvalidRequest(format!(
                "unterminated IPv6 host in Azure URL `{url}`"
            )));
        };
        let ipv6_host = &after_bracket[..end_bracket];
        let remainder = &after_bracket[end_bracket + 1..];
        let port_opt = if remainder.is_empty() {
            None
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            let p = port_str.parse::<u16>().map_err(|_| {
                CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{url}`"))
            })?;
            Some(p)
        } else {
            return Err(CloudError::InvalidRequest(format!(
                "malformed authority `{authority}` in `{url}`"
            )));
        };
        (ipv6_host.to_owned(), port_opt)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let p = port_str.parse::<u16>().map_err(|_| {
            CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{url}`"))
        })?;
        (h.to_owned(), Some(p))
    } else {
        (authority.to_owned(), None)
    };

    if host.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "empty host in Azure URL `{url}`"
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

    Ok(ParsedAzureUrl {
        is_https,
        host,
        host_header,
        connect_addr,
        request_target,
    })
}

enum AzureClientStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for AzureClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for AzureClientStream {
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

impl AzureHttpTransport for StdHttpAzureTransport {
    fn send(&self, req: &AzureHttpRequest) -> Result<AzureHttpResponse, CloudError> {
        let parsed = parse_azure_url(&req.url)?;

        if req.method.is_empty()
            || !req.method.bytes().all(|b| b.is_ascii_uppercase())
            || parsed.request_target.contains('\r')
            || parsed.request_target.contains('\n')
        {
            return Err(CloudError::InvalidRequest(
                "Azure HTTP request method or URL contains invalid characters".to_owned(),
            ));
        }

        for (k, v) in &req.headers {
            if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
                return Err(CloudError::InvalidRequest(
                    "Azure HTTP header contains CR/LF characters".to_owned(),
                ));
            }
        }

        let mut addrs = parsed.connect_addr.to_socket_addrs().map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed to resolve Azure endpoint `{}`: {e}",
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
                "failed to connect to Azure endpoint `{}`: {}",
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
            AzureClientStream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            AzureClientStream::Plain(tcp)
        };

        execute_http_request(stream, &parsed, req)
    }
}

fn execute_http_request<S: Read + Write>(
    stream: S,
    parsed: &ParsedAzureUrl,
    req: &AzureHttpRequest,
) -> Result<AzureHttpResponse, CloudError> {
    let mut reader = BufReader::new(stream);
    let body_bytes = req.body.as_deref().unwrap_or("").as_bytes();

    let mut head = Vec::with_capacity(512);
    let _ = write!(
        head,
        "{} {} HTTP/1.1\r\n",
        req.method, parsed.request_target
    );
    let _ = write!(head, "Host: {}\r\n", parsed.host_header);
    head.extend_from_slice(b"Connection: close\r\n");

    let mut has_accept = false;
    let mut has_content_type = false;
    let mut has_content_length = false;
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("connection") {
            continue;
        }
        if k.eq_ignore_ascii_case("accept") {
            has_accept = true;
        } else if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        } else if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        let _ = write!(head, "{k}: {v}\r\n");
    }
    if !has_accept {
        head.extend_from_slice(b"Accept: application/json\r\n");
    }
    if req.body.is_some() || !body_bytes.is_empty() {
        if !has_content_type {
            head.extend_from_slice(b"Content-Type: application/json; charset=utf-8\r\n");
        }
        if !has_content_length {
            let _ = write!(head, "Content-Length: {}\r\n", body_bytes.len());
        }
    }
    head.extend_from_slice(b"\r\n");

    let inner = reader.get_mut();
    inner.write_all(&head).map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed writing Azure HTTP request head: {e}"))
    })?;
    if !body_bytes.is_empty() {
        inner.write_all(body_bytes).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed writing Azure HTTP request body: {e}"))
        })?;
    }
    inner.flush().map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed flushing Azure HTTP request: {e}"))
    })?;

    let mut interim_count = 0usize;
    let (status, resp_headers) = loop {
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
                    "Azure HTTP response headers exceeded safety limit".to_owned(),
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
                    "too many 1xx interim HTTP responses from Azure endpoint".to_owned(),
                ));
            }
            continue;
        }
        break (status_code, resp_headers);
    };

    if status == 204 || status == 304 {
        return Ok(AzureHttpResponse {
            status,
            headers: resp_headers,
            body: String::new(),
        });
    }

    let is_chunked = resp_headers.iter().any(|(k, v)| {
        k == "transfer-encoding"
            && v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
    });

    let resp_body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some((_, cl_val)) = resp_headers.iter().find(|(k, _)| k == "content-length") {
        let content_length = cl_val.parse::<usize>().map_err(|_| {
            CloudError::Internal(format!("invalid Content-Length header `{cl_val}`"))
        })?;
        if content_length > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(format!(
                "Azure HTTP response Content-Length {content_length} exceeds limit"
            )));
        }
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed reading Azure HTTP response body: {e}"))
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        let mut limited = reader.take((MAX_HTTP_BODY_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed reading EOF-terminated Azure HTTP response body: {e}"
            ))
        })?;
        if buf.len() > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(
                "Azure HTTP response body exceeded safety limit".to_owned(),
            ));
        }
        buf
    };

    let body_str = String::from_utf8(resp_body).map_err(|e| {
        CloudError::Internal(format!("Azure HTTP response body is not valid UTF-8: {e}"))
    })?;

    Ok(AzureHttpResponse {
        status,
        headers: resp_headers,
        body: body_str,
    })
}

fn read_http_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, CloudError> {
    let mut raw = Vec::new();
    let n = reader.read_until(b'\n', &mut raw).map_err(|e| {
        CloudError::ProviderUnavailable(format!(
            "failed reading HTTP line from Azure endpoint: {e}"
        ))
    })?;
    if n == 0 {
        return Err(CloudError::ProviderUnavailable(
            "unexpected EOF while reading HTTP response from Azure endpoint".to_owned(),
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
        let size_line = read_http_line(reader, MAX_HTTP_HEADER_BYTES)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| CloudError::Internal(format!("invalid HTTP chunk size `{size_line}`")))?;
        if chunk_size == 0 {
            for _ in 0..MAX_HTTP_HEADER_LINES {
                let trailer = read_http_line(reader, MAX_HTTP_HEADER_BYTES)?;
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_size) > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(
                "Azure chunked HTTP response exceeded safety limit".to_owned(),
            ));
        }
        let start = out.len();
        out.resize(start + chunk_size, 0);
        reader.read_exact(&mut out[start..]).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed reading HTTP chunk data: {e}"))
        })?;
        let crlf = read_http_line(reader, 16)?;
        if !crlf.is_empty() {
            return Err(CloudError::Internal(
                "expected CRLF after HTTP chunk payload".to_owned(),
            ));
        }
    }
    Ok(out)
}

// ============================================================================
// Pure Azure ARM Request Builders & Response Parsers
// ============================================================================

/// Build the Azure IMDS Managed Identity OAuth2 token URL.
pub fn build_imds_token_url(
    imds_endpoint: &str,
    resource: &str,
    client_id: Option<&str>,
) -> String {
    let base = imds_endpoint.trim_end_matches('/');
    let mut url = format!(
        "{base}/metadata/identity/oauth2/token?api-version={DEFAULT_AZURE_IMDS_API_VERSION}&resource={}",
        percent_encode_rfc3986(resource)
    );
    if let Some(cid) = client_id
        && !cid.is_empty()
    {
        url.push_str("&client_id=");
        url.push_str(&percent_encode_rfc3986(cid));
    }
    url
}

/// Build the Azure ARM URL for creating or updating a Virtual Machine Scale Set (`PUT`).
pub fn build_vmss_create_url(config: &AzureSpotConfig, vmss_name: &str) -> String {
    let base = config.api_endpoint.trim_end_matches('/');
    format!(
        "{base}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachineScaleSets/{}?api-version={}",
        percent_encode_rfc3986(&config.subscription_id),
        percent_encode_rfc3986(&config.resource_group),
        percent_encode_rfc3986(vmss_name),
        percent_encode_rfc3986(&config.api_version),
    )
}

/// Build the Azure ARM URL for listing Virtual Machines in a resource group (`GET`).
pub fn build_list_vms_url(config: &AzureSpotConfig) -> String {
    let base = config.api_endpoint.trim_end_matches('/');
    format!(
        "{base}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachines?api-version={}",
        percent_encode_rfc3986(&config.subscription_id),
        percent_encode_rfc3986(&config.resource_group),
        percent_encode_rfc3986(&config.api_version),
    )
}

/// Build the Azure ARM URL for deleting a VM or VMSS instance (`DELETE`).
///
/// Accepts:
/// - Full ARM resource IDs starting with `/subscriptions/...`
/// - `<vmss_name>/<instance_id>` pairs (targets `virtualMachineScaleSets/<vmss>/virtualMachines/<id>`)
/// - Standalone VM names (targets `virtualMachines/<name>`)
pub fn build_delete_instance_url(config: &AzureSpotConfig, instance_id: &str) -> String {
    let base = config.api_endpoint.trim_end_matches('/');
    if instance_id.starts_with("/subscriptions/") {
        if instance_id.contains("api-version=") {
            return format!("{base}{instance_id}");
        }
        let sep = if instance_id.contains('?') { '&' } else { '?' };
        return format!(
            "{base}{instance_id}{sep}api-version={}",
            percent_encode_rfc3986(&config.api_version)
        );
    }
    if let Some((vmss_name, vm_instance_id)) = instance_id.split_once('/')
        && !vmss_name.is_empty()
        && !vm_instance_id.is_empty()
    {
        return format!(
            "{base}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachineScaleSets/{}/virtualMachines/{}?api-version={}",
            percent_encode_rfc3986(&config.subscription_id),
            percent_encode_rfc3986(&config.resource_group),
            percent_encode_rfc3986(vmss_name),
            percent_encode_rfc3986(vm_instance_id),
            percent_encode_rfc3986(&config.api_version),
        );
    }
    format!(
        "{base}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Compute/virtualMachines/{}?api-version={}",
        percent_encode_rfc3986(&config.subscription_id),
        percent_encode_rfc3986(&config.resource_group),
        percent_encode_rfc3986(instance_id),
        percent_encode_rfc3986(&config.api_version),
    )
}

/// Build the Azure ARM URL for querying regional Compute `usages` quotas (`GET`).
pub fn build_compute_usages_url(config: &AzureSpotConfig) -> String {
    let base = config.api_endpoint.trim_end_matches('/');
    format!(
        "{base}/subscriptions/{}/providers/Microsoft.Compute/locations/{}/usages?api-version={}",
        percent_encode_rfc3986(&config.subscription_id),
        percent_encode_rfc3986(&config.location),
        percent_encode_rfc3986(&config.api_version),
    )
}

/// Derive a deterministic, Azure-valid VMSS name (<= 64 chars, alphanumeric + `-`) from
/// `vmss_prefix`, `idempotency_token`, and candidate index.
pub fn derive_vmss_name(prefix: &str, idempotency_token: &str, candidate_idx: usize) -> String {
    let clean_prefix = sanitize_azure_name(if prefix.is_empty() {
        DEFAULT_AZURE_VMSS_PREFIX
    } else {
        prefix
    });
    let suffix = if idempotency_token.is_empty() {
        format!("c{candidate_idx}")
    } else {
        let clean_tok = sanitize_azure_name(idempotency_token);
        if candidate_idx == 0 {
            clean_tok
        } else {
            format!("{clean_tok}-c{candidate_idx}")
        }
    };
    let mut combined = if suffix.is_empty() {
        clean_prefix
    } else if clean_prefix.is_empty() {
        suffix
    } else {
        format!("{clean_prefix}-{suffix}")
    };
    if combined.len() > 64 {
        combined.truncate(64);
    }
    while combined.ends_with('-') {
        combined.pop();
    }
    if combined.is_empty() {
        "rvisor-vmss".to_owned()
    } else {
        combined
    }
}

fn sanitize_azure_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '-' {
            out.push(lower);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

/// Build the Azure VMSS `PUT` JSON payload for a [`FleetLaunchRequest`] and resolved SKU.
pub fn build_vmss_create_body(
    config: &AzureSpotConfig,
    req: &FleetLaunchRequest,
    sku_name: &str,
) -> String {
    let is_spot = matches!(req.capacity_type, CapacityType::Spot);
    let priority = if is_spot { "Spot" } else { "Regular" };

    let mut tags = config.tags.clone();
    if !config.cluster_tag.is_empty() {
        tags.entry("rvisor-cluster".to_owned())
            .or_insert_with(|| config.cluster_tag.clone());
    }
    if let Some(ref pool) = config.pool_tag
        && !pool.is_empty()
    {
        tags.entry("rvisor-pool".to_owned())
            .or_insert_with(|| pool.clone());
    }
    if let Some(ref worker_class) = config.worker_class_tag
        && !worker_class.is_empty()
    {
        tags.entry("rvisor-worker-class".to_owned())
            .or_insert_with(|| worker_class.clone());
    }
    tags.insert(
        "rvisor-capacity".to_owned(),
        if is_spot {
            "spot".to_owned()
        } else {
            "on-demand".to_owned()
        },
    );
    if !req.idempotency_token.is_empty() {
        tags.insert(
            "rvisor-idempotency-token".to_owned(),
            req.idempotency_token.clone(),
        );
    }

    let mut out = String::with_capacity(768);
    out.push('{');
    out.push_str(&format!("\"location\":{},", json_quote(&config.location)));

    if !config.availability_zones.is_empty() {
        out.push_str("\"zones\":[");
        for (i, z) in config.availability_zones.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_quote(z));
        }
        out.push_str("],");
    }

    // SKU
    out.push_str(&format!(
        "\"sku\":{{\"name\":{},\"tier\":\"Standard\",\"capacity\":{}}},",
        json_quote(sku_name),
        req.target_count
    ));

    // Tags
    out.push_str("\"tags\":{");
    for (idx, (k, v)) in tags.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_quote(k));
        out.push(':');
        out.push_str(&json_quote(v));
    }
    out.push_str("},");

    // Properties
    out.push_str("\"properties\":{\"orchestrationMode\":\"Flexible\",\"virtualMachineProfile\":{");
    out.push_str(&format!("\"priority\":{}", json_quote(priority)));

    if is_spot {
        out.push_str(&format!(
            ",\"evictionPolicy\":{}",
            json_quote(config.eviction_policy.as_str())
        ));
        let max_price = config.effective_max_price_usd();
        out.push_str(&format!(
            ",\"billingProfile\":{{\"maxPrice\":{}}}",
            format_json_f64(max_price)
        ));
    }

    if let Some(ref image_id) = config.image_id
        && !image_id.is_empty()
    {
        out.push_str(&format!(
            ",\"storageProfile\":{{\"imageReference\":{{\"id\":{}}}}}",
            json_quote(image_id)
        ));
    }

    if let Some(ref subnet_id) = config.subnet_id
        && !subnet_id.is_empty()
    {
        out.push_str(&format!(
            ",\"networkProfile\":{{\"networkInterfaceConfigurations\":[{{\"name\":\"nic\",\"properties\":{{\"primary\":true,\"ipConfigurations\":[{{\"name\":\"ipconfig\",\"properties\":{{\"subnet\":{{\"id\":{}}}}}}}]}}}}]}}",
            json_quote(subnet_id)
        ));
    }

    out.push_str("}}}");
    out
}

fn format_json_f64(v: f64) -> String {
    if !v.is_finite() {
        return "-1.0".to_owned();
    }
    if v.fract() == 0.0 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// Classify an Azure ARM HTTP error response into a [`CloudError`].
///
/// Maps:
/// - HTTP `429` or `TooManyRequests` / `RateLimitExceeded` -> [`CloudError::RateLimited`]
/// - `SkuNotAvailable`, `AllocationFailed`, `ZonalAllocationFailed`,
///   `OverconstrainedZonalAllocationRequest`, `OverconstrainedAllocationRequest` ->
///   [`CloudError::InsufficientCapacity`]
/// - `QuotaExceeded`, `OperationNotAllowed` (with quota message) -> [`CloudError::QuotaExceeded`]
/// - HTTP `401` / `403` or auth error codes -> [`CloudError::InvalidRequest`] (auth error)
/// - HTTP `500..=599` -> [`CloudError::ProviderUnavailable`]
pub fn classify_azure_error(
    resp: &AzureHttpResponse,
    capacity_type: CapacityType,
    requested: u32,
) -> CloudError {
    let retry_after = resp.header("retry-after");
    if resp.status == 429 {
        let suffix = retry_after
            .map(|ra| format!(" (Retry-After: {ra})"))
            .unwrap_or_default();
        return CloudError::RateLimited(format!(
            "Azure ARM API rate limited (HTTP 429){suffix}: {}",
            resp.body.trim()
        ));
    }

    let trimmed = resp.body.trim();
    if let Ok(doc) = parse_json(trimmed)
        && let Some(err) =
            extract_azure_arm_error(&doc, resp.status, retry_after, capacity_type, requested)
    {
        return err;
    }

    map_azure_http_status(resp.status, trimmed, retry_after)
}

fn map_azure_http_status(status: u16, body: &str, retry_after: Option<&str>) -> CloudError {
    match status {
        429 => {
            let suffix = retry_after
                .map(|ra| format!(" (Retry-After: {ra})"))
                .unwrap_or_default();
            CloudError::RateLimited(format!("Azure HTTP 429{suffix}: {body}"))
        }
        401 | 403 => CloudError::InvalidRequest(format!(
            "Azure authentication/authorization failed (HTTP {status}): {body}"
        )),
        500..=599 => {
            if let Some(ra) = retry_after {
                CloudError::RateLimited(format!(
                    "Azure HTTP {status} with Retry-After {ra}: {body}"
                ))
            } else {
                CloudError::ProviderUnavailable(format!("Azure HTTP {status}: {body}"))
            }
        }
        400..=499 => CloudError::InvalidRequest(format!("Azure HTTP {status}: {body}")),
        _ => CloudError::Internal(format!("Azure HTTP {status}: {body}")),
    }
}

fn extract_azure_arm_error(
    doc: &JsonValue,
    status: u16,
    retry_after: Option<&str>,
    capacity_type: CapacityType,
    requested: u32,
) -> Option<CloudError> {
    let err_obj = doc.get("error")?;
    let top_code = err_obj.get_str("code").unwrap_or("");
    let top_msg = err_obj.get_str("message").unwrap_or("");

    let mut entries: Vec<(String, String)> = Vec::new();
    if !top_code.is_empty() || !top_msg.is_empty() {
        entries.push((top_code.to_owned(), top_msg.to_owned()));
    }
    if let Some(details) = err_obj.get("details").and_then(JsonValue::as_array) {
        for item in details {
            let c = item.get_str("code").unwrap_or("");
            let m = item.get_str("message").unwrap_or(top_msg);
            entries.push((c.to_owned(), m.to_owned()));
        }
    }

    // 1. Capacity / stockout codes.
    for (code, msg) in &entries {
        if is_azure_capacity_error_code(code) {
            let detail = if msg.is_empty() {
                code.clone()
            } else {
                format!("{code}: {msg}")
            };
            return Some(CloudError::InsufficientCapacity(detail));
        }
    }

    // 2. Quota codes.
    for (code, msg) in &entries {
        let lower_msg = msg.to_ascii_lowercase();
        if code.eq_ignore_ascii_case("QuotaExceeded")
            || (code.eq_ignore_ascii_case("OperationNotAllowed")
                && (lower_msg.contains("quota")
                    || lower_msg.contains("exceed")
                    || lower_msg.contains("limit")))
        {
            return Some(CloudError::QuotaExceeded {
                capacity_type,
                requested,
                available: 0,
            });
        }
    }

    // 3. Rate limiting.
    for (code, msg) in &entries {
        if code.eq_ignore_ascii_case("TooManyRequests")
            || code.eq_ignore_ascii_case("RateLimitExceeded")
            || code.eq_ignore_ascii_case("Throttled")
        {
            let suffix = retry_after
                .map(|ra| format!(" (Retry-After: {ra})"))
                .unwrap_or_default();
            return Some(CloudError::RateLimited(format!("{code}{suffix}: {msg}")));
        }
    }

    // 4. Auth errors.
    for (code, msg) in &entries {
        if code.eq_ignore_ascii_case("AuthenticationFailed")
            || code.eq_ignore_ascii_case("InvalidAuthenticationToken")
            || code.eq_ignore_ascii_case("ExpiredAuthenticationToken")
            || code.eq_ignore_ascii_case("AuthorizationFailed")
        {
            return Some(CloudError::InvalidRequest(format!(
                "Azure authentication/authorization failed (HTTP {status}) {code}: {msg}"
            )));
        }
    }

    Some(map_azure_http_status(
        status,
        if top_msg.is_empty() {
            top_code
        } else {
            top_msg
        },
        retry_after,
    ))
}

fn is_azure_capacity_error_code(code: &str) -> bool {
    code.eq_ignore_ascii_case("SkuNotAvailable")
        || code.eq_ignore_ascii_case("AllocationFailed")
        || code.eq_ignore_ascii_case("ZonalAllocationFailed")
        || code.eq_ignore_ascii_case("OverconstrainedZonalAllocationRequest")
        || code.eq_ignore_ascii_case("OverconstrainedAllocationRequest")
}

/// Parse an Azure IMDS Managed Identity token response into `(access_token, expires_on_unix_ms)`.
pub fn parse_imds_token_response(
    resp: &AzureHttpResponse,
    now_unix_ms: u64,
) -> Result<(String, u64), CloudError> {
    if !(200..300).contains(&resp.status) {
        return Err(classify_azure_error(resp, CapacityType::Spot, 0));
    }

    let doc = parse_json(resp.body.trim()).map_err(|e| {
        CloudError::Internal(format!("invalid Azure IMDS token JSON response: {e}"))
    })?;
    let access_token = doc
        .get_str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CloudError::Internal("Azure IMDS token response missing `access_token`".to_owned())
        })?
        .to_owned();

    let expires_on_secs = doc
        .get("expires_on")
        .and_then(parse_json_u64_or_string)
        .or_else(|| {
            doc.get("expires_in")
                .and_then(parse_json_u64_or_string)
                .map(|ttl| (now_unix_ms / 1000).saturating_add(ttl))
        })
        .ok_or_else(|| {
            CloudError::Internal(
                "Azure IMDS token response missing valid `expires_on` or `expires_in`".to_owned(),
            )
        })?;

    let expires_on_unix_ms = expires_on_secs.saturating_mul(1000);
    Ok((access_token, expires_on_unix_ms))
}

fn parse_json_u64_or_string(v: &JsonValue) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

/// Parse an Azure VMSS creation response into launched [`CloudInstance`] descriptors.
#[allow(clippy::too_many_arguments)]
pub fn parse_vmss_launch_response(
    resp: &AzureHttpResponse,
    default_region: &str,
    default_zone: &str,
    default_machine_type: &str,
    default_capacity: CapacityType,
    requested_count: u32,
    vmss_name: &str,
    now_unix_ms: u64,
) -> Result<Vec<CloudInstance>, CloudError> {
    if !(200..300).contains(&resp.status) {
        return Err(classify_azure_error(
            resp,
            default_capacity,
            requested_count,
        ));
    }

    let trimmed = resp.body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let doc = parse_json(trimmed)
        .map_err(|e| CloudError::Internal(format!("invalid Azure VMSS JSON response: {e}")))?;

    if doc.get("error").is_some() {
        return Err(classify_azure_error(
            resp,
            default_capacity,
            requested_count,
        ));
    }

    // If the response explicitly lists created instances (`instances` or `value`), parse them.
    if let Some(arr) = doc
        .get("instances")
        .and_then(JsonValue::as_array)
        .or_else(|| doc.get("value").and_then(JsonValue::as_array))
    {
        let mut launched = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(inst) = parse_azure_vm_object(
                item,
                default_region,
                default_zone,
                default_machine_type,
                default_capacity,
                now_unix_ms,
            ) {
                launched.push(inst);
            }
        }
        return Ok(launched);
    }

    // Otherwise, synthesize instances from the returned VMSS resource descriptor.
    let resolved_name = doc
        .get_str("name")
        .filter(|s| !s.is_empty())
        .unwrap_or(vmss_name);
    let capacity = doc
        .get("sku")
        .and_then(|s| s.get("capacity"))
        .and_then(JsonValue::as_u64)
        .and_then(|c| u32::try_from(c).ok())
        .unwrap_or(requested_count);
    let machine_type = doc
        .get("sku")
        .and_then(|s| s.get_str("name"))
        .filter(|s| !s.is_empty())
        .unwrap_or(default_machine_type)
        .to_owned();
    let region = doc
        .get_str("location")
        .filter(|s| !s.is_empty())
        .unwrap_or(default_region)
        .to_owned();
    let zones: Vec<String> = doc
        .get("zones")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(|z| format_azure_zone(&region, z))
                .collect()
        })
        .unwrap_or_default();

    let capacity_type = doc
        .get("properties")
        .and_then(|p| p.get("virtualMachineProfile"))
        .and_then(|vmp| vmp.get_str("priority"))
        .map(parse_azure_priority)
        .unwrap_or(default_capacity);

    let provider_state = doc
        .get("properties")
        .and_then(|p| p.get_str("provisioningState"))
        .map(map_azure_provisioning_state)
        .unwrap_or(ProviderInstanceState::Pending);

    let (labels, worker_id) = extract_azure_tags(doc.get("tags"));

    let mut launched = Vec::with_capacity(capacity as usize);
    for idx in 0..capacity {
        let az = if zones.is_empty() {
            if default_zone.is_empty() {
                format!("{region}-1")
            } else {
                default_zone.to_owned()
            }
        } else {
            zones[(idx as usize) % zones.len()].clone()
        };
        launched.push(CloudInstance {
            instance_id: format!("{resolved_name}/{idx}"),
            machine_type: machine_type.clone(),
            capacity_type,
            region: region.clone(),
            availability_zone: az,
            provider_state,
            launched_at_unix_ms: now_unix_ms,
            worker_id: worker_id.clone(),
            labels: labels.clone(),
        });
    }

    Ok(launched)
}

/// Parse an Azure ARM list-VMs page (`value[]` + optional `nextLink`).
pub fn parse_list_vms_page(
    body: &str,
    default_region: &str,
) -> Result<(Vec<CloudInstance>, Option<String>), CloudError> {
    let doc = parse_json(body.trim())
        .map_err(|e| CloudError::Internal(format!("invalid Azure list VMs JSON response: {e}")))?;
    if doc.get("error").is_some() {
        let fake_resp = AzureHttpResponse {
            status: 400,
            headers: Vec::new(),
            body: body.to_owned(),
        };
        return Err(classify_azure_error(&fake_resp, CapacityType::Spot, 0));
    }

    let mut instances = Vec::new();
    if let Some(items) = doc.get("value").and_then(JsonValue::as_array) {
        for item in items {
            if let Some(inst) = parse_azure_vm_object(
                item,
                default_region,
                "",
                "unknown",
                CapacityType::OnDemand,
                0,
            ) {
                instances.push(inst);
            }
        }
    }

    let next_link = doc
        .get_str("nextLink")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok((instances, next_link))
}

fn parse_azure_vm_object(
    item: &JsonValue,
    default_region: &str,
    default_zone: &str,
    default_machine_type: &str,
    default_capacity: CapacityType,
    default_launched_ms: u64,
) -> Option<CloudInstance> {
    let instance_id = item
        .get_str("instanceId")
        .filter(|s| !s.is_empty())
        .or_else(|| item.get_str("name").filter(|s| !s.is_empty()))
        .or_else(|| item.get_str("id").filter(|s| !s.is_empty()))?
        .to_owned();

    let props = item.get("properties");

    let machine_type = item
        .get("sku")
        .and_then(|s| s.get_str("name"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            props
                .and_then(|p| p.get("hardwareProfile"))
                .and_then(|hp| hp.get_str("vmSize"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(default_machine_type)
        .to_owned();

    let region = item
        .get_str("location")
        .filter(|s| !s.is_empty())
        .unwrap_or(default_region)
        .to_owned();

    let availability_zone = item
        .get("zones")
        .and_then(JsonValue::as_array)
        .and_then(|arr| arr.first())
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(|z| format_azure_zone(&region, z))
        .or_else(|| {
            item.get_str("zone")
                .filter(|s| !s.is_empty())
                .map(|z| format_azure_zone(&region, z))
        })
        .unwrap_or_else(|| {
            if default_zone.is_empty() {
                format!("{region}-1")
            } else {
                default_zone.to_owned()
            }
        });

    let capacity_type = props
        .and_then(|p| p.get_str("priority"))
        .map(parse_azure_priority)
        .unwrap_or(default_capacity);

    let provider_state = extract_azure_instance_state(props);

    let launched_at_unix_ms = props
        .and_then(|p| p.get_str("timeCreated"))
        .and_then(|s| parse_rfc3339_unix_ms(s).ok())
        .unwrap_or(default_launched_ms);

    let (mut labels, worker_id) = extract_azure_tags(item.get("tags"));

    if let Some(private_ip) = extract_azure_private_ip(item, props) {
        labels.insert("private_ip".to_owned(), private_ip);
    }

    Some(CloudInstance {
        instance_id,
        machine_type,
        capacity_type,
        region,
        availability_zone,
        provider_state,
        launched_at_unix_ms,
        worker_id,
        labels,
    })
}

fn format_azure_zone(region: &str, zone: &str) -> String {
    if zone.contains('-') || region.is_empty() {
        zone.to_owned()
    } else {
        format!("{region}-{zone}")
    }
}

fn parse_azure_priority(priority: &str) -> CapacityType {
    if priority.eq_ignore_ascii_case("Spot") || priority.eq_ignore_ascii_case("Low") {
        CapacityType::Spot
    } else {
        CapacityType::OnDemand
    }
}

fn extract_azure_instance_state(props: Option<&JsonValue>) -> ProviderInstanceState {
    let Some(props) = props else {
        return ProviderInstanceState::Pending;
    };

    // Prefer explicit `powerState` or `instanceView.statuses` ("PowerState/running", etc.).
    if let Some(power) = props.get_str("powerState")
        && let Some(state) = map_azure_power_state(power)
    {
        return state;
    }

    if let Some(statuses) = props
        .get("instanceView")
        .and_then(|iv| iv.get("statuses"))
        .and_then(JsonValue::as_array)
    {
        for st in statuses {
            if let Some(code) = st.get_str("code")
                && let Some(state) = map_azure_power_state(code)
            {
                return state;
            }
        }
    }

    if let Some(prov) = props.get_str("provisioningState") {
        return map_azure_provisioning_state(prov);
    }

    ProviderInstanceState::Pending
}

fn map_azure_power_state(code: &str) -> Option<ProviderInstanceState> {
    let lower = code.to_ascii_lowercase();
    let suffix = lower.strip_prefix("powerstate/").unwrap_or(lower.as_str());
    match suffix {
        "running" => Some(ProviderInstanceState::Running),
        "starting" => Some(ProviderInstanceState::Pending),
        "stopping" | "deallocating" => Some(ProviderInstanceState::Stopping),
        "stopped" | "deallocated" => Some(ProviderInstanceState::Terminated),
        _ => None,
    }
}

fn map_azure_provisioning_state(state: &str) -> ProviderInstanceState {
    match state.to_ascii_lowercase().as_str() {
        "creating" | "updating" | "accepted" => ProviderInstanceState::Pending,
        "succeeded" => ProviderInstanceState::Running,
        "deleting" => ProviderInstanceState::Stopping,
        "failed" | "canceled" | "cancelled" | "deleted" => ProviderInstanceState::Terminated,
        _ => ProviderInstanceState::Pending,
    }
}

fn extract_azure_tags(tags_val: Option<&JsonValue>) -> (BTreeMap<String, String>, Option<String>) {
    let mut labels = BTreeMap::new();
    let mut worker_id = None;
    if let Some(obj) = tags_val.and_then(JsonValue::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if (k == "rvisor-worker-id" || k == "rvisor_worker_id") && !s.is_empty() {
                    worker_id = Some(s.to_owned());
                }
                labels.insert(k.clone(), s.to_owned());
            }
        }
    }
    (labels, worker_id)
}

fn extract_azure_private_ip(item: &JsonValue, props: Option<&JsonValue>) -> Option<String> {
    item.get_str("privateIp")
        .or_else(|| item.get_str("privateIpAddress"))
        .or_else(|| props.and_then(|p| p.get_str("privateIpAddress")))
        .or_else(|| props.and_then(|p| p.get_str("privateIp")))
        .or_else(|| {
            props
                .and_then(|p| p.get("networkProfile"))
                .and_then(|np| np.get("networkInterfaces"))
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(|nic| nic.get("properties"))
                .and_then(|np| np.get_str("privateIPAddress"))
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Parse an Azure Compute regional `usages` response into a [`CloudQuota`].
///
/// Maps:
/// - `cores` / `totalRegionalCores` -> `on_demand.remaining_vcpus`
/// - `lowPriorityCores` / `spotCores` -> `spot.remaining_vcpus`
/// - `virtualMachines` -> `remaining_instances` (falls back to `remaining_vcpus` if omitted)
/// - `*Family` entries -> `per_family_on_demand` / `per_family_spot`
pub fn parse_compute_usages_response(body: &str) -> Result<CloudQuota, CloudError> {
    let doc = parse_json(body.trim()).map_err(|e| {
        CloudError::Internal(format!("invalid Azure Compute usages JSON response: {e}"))
    })?;
    if doc.get("error").is_some() {
        let fake_resp = AzureHttpResponse {
            status: 400,
            headers: Vec::new(),
            body: body.to_owned(),
        };
        return Err(classify_azure_error(&fake_resp, CapacityType::Spot, 0));
    }

    let mut quota = CloudQuota::default();
    let mut vm_limit_remaining: Option<u32> = None;

    if let Some(items) = doc.get("value").and_then(JsonValue::as_array) {
        for item in items {
            let Some(name_val) = item.get("name").and_then(|n| n.get_str("value")) else {
                continue;
            };
            let current = item
                .get("currentValue")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0);
            let limit = item.get("limit").and_then(JsonValue::as_u64).unwrap_or(0);
            let remaining = u32::try_from(limit.saturating_sub(current)).unwrap_or(u32::MAX);

            let lower = name_val.to_ascii_lowercase();
            if lower == "cores" || lower == "totalregionalcores" {
                quota.on_demand.remaining_vcpus = remaining;
            } else if lower == "lowprioritycores" || lower == "spotcores" {
                quota.spot.remaining_vcpus = remaining;
            } else if lower == "virtualmachines" {
                vm_limit_remaining = Some(remaining);
            } else if lower.ends_with("family") {
                let lim = QuotaLimit::new(remaining, remaining);
                if lower.contains("spot") || lower.contains("lowpriority") {
                    quota.per_family_spot.insert(name_val.to_owned(), lim);
                } else {
                    quota.per_family_on_demand.insert(name_val.to_owned(), lim);
                }
            }
        }
    }

    quota.on_demand.remaining_instances =
        vm_limit_remaining.unwrap_or(quota.on_demand.remaining_vcpus);
    quota.spot.remaining_instances = vm_limit_remaining.unwrap_or(quota.spot.remaining_vcpus);

    Ok(quota)
}

// ============================================================================
// AzureSpotDriver
// ============================================================================

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_on_unix_ms: u64,
}

/// Concrete Azure VMSS Spot [`CloudDriver`] implementation.
pub struct AzureSpotDriver<T: AzureHttpTransport = StdHttpAzureTransport> {
    config: AzureSpotConfig,
    clock: Arc<dyn Clock>,
    transport: T,
    cached_token: Mutex<Option<CachedToken>>,
    tracked_instances: Mutex<BTreeMap<String, (String, CapacityType)>>,
}

impl<T: AzureHttpTransport> fmt::Debug for AzureSpotDriver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureSpotDriver")
            .field("subscription_id", &self.config.subscription_id)
            .field("resource_group", &self.config.resource_group)
            .field("location", &self.config.location)
            .field("api_endpoint", &self.config.api_endpoint)
            .field("auth", &self.config.auth)
            .field("catalog_len", &self.config.catalog.len())
            .finish()
    }
}

impl AzureSpotDriver<StdHttpAzureTransport> {
    /// Construct an [`AzureSpotDriver`] backed by [`StdHttpAzureTransport`].
    pub fn new(config: AzureSpotConfig, clock: Arc<dyn Clock>) -> Self {
        let transport = StdHttpAzureTransport::new(config.request_timeout);
        Self::with_transport(config, clock, transport)
    }
}

impl<T: AzureHttpTransport> AzureSpotDriver<T> {
    /// Construct an [`AzureSpotDriver`] with a custom [`AzureHttpTransport`].
    pub fn with_transport(config: AzureSpotConfig, clock: Arc<dyn Clock>, transport: T) -> Self {
        Self {
            config,
            clock,
            transport,
            cached_token: Mutex::new(None),
            tracked_instances: Mutex::new(BTreeMap::new()),
        }
    }

    /// Borrow the driver's [`AzureSpotConfig`].
    pub fn config(&self) -> &AzureSpotConfig {
        &self.config
    }

    /// Borrow the underlying [`AzureHttpTransport`].
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Obtain a valid OAuth2 bearer token, refreshing from Azure IMDS if configured and expired
    /// (within `token_safety_margin_ms` of `expires_on`).
    pub fn acquire_bearer_token(&self) -> Result<String, CloudError> {
        match &self.config.auth {
            AzureAuthConfig::StaticBearerToken(tok) => Ok(tok.clone()),
            AzureAuthConfig::ManagedIdentity {
                imds_endpoint,
                client_id,
                resource,
            } => {
                let now_ms = self.clock.now_unix_ms();
                {
                    let guard = self.lock_token();
                    if let Some(ref cached) = *guard {
                        let refresh_at = cached
                            .expires_on_unix_ms
                            .saturating_sub(self.config.token_safety_margin_ms);
                        if now_ms < refresh_at {
                            return Ok(cached.access_token.clone());
                        }
                    }
                }

                let url = build_imds_token_url(imds_endpoint, resource, client_id.as_deref());
                let req = AzureHttpRequest {
                    method: "GET".to_owned(),
                    url,
                    headers: vec![("Metadata".to_owned(), "true".to_owned())],
                    body: None,
                };
                let resp = self.transport.send(&req)?;
                let (token, expires_on_unix_ms) = parse_imds_token_response(&resp, now_ms)?;
                *self.lock_token() = Some(CachedToken {
                    access_token: token.clone(),
                    expires_on_unix_ms,
                });
                Ok(token)
            }
        }
    }

    /// Query Azure Compute regional `usages` quotas via ARM API.
    pub fn query_quotas(&self) -> Result<CloudQuota, CloudError> {
        let token = self.acquire_bearer_token()?;
        let url = build_compute_usages_url(&self.config);
        let req = AzureHttpRequest {
            method: "GET".to_owned(),
            url,
            headers: vec![("Authorization".to_owned(), format!("Bearer {token}"))],
            body: None,
        };
        let resp = self.transport.send(&req)?;
        if !(200..300).contains(&resp.status) {
            return Err(classify_azure_error(&resp, CapacityType::Spot, 0));
        }
        parse_compute_usages_response(&resp.body)
    }

    /// List instances in the configured resource group, optionally requiring additional ARM tags.
    pub fn list_instances_filtered(
        &self,
        required_tags: &BTreeMap<String, String>,
    ) -> Result<Vec<CloudInstance>, CloudError> {
        let token = self.acquire_bearer_token()?;
        let mut all_instances = Vec::new();
        let mut next_url = Some(build_list_vms_url(&self.config));

        for _ in 0..MAX_LIST_PAGES {
            let Some(url) = next_url.take() else {
                break;
            };
            let req = AzureHttpRequest {
                method: "GET".to_owned(),
                url,
                headers: vec![("Authorization".to_owned(), format!("Bearer {token}"))],
                body: None,
            };
            let resp = self.transport.send(&req)?;
            if !(200..300).contains(&resp.status) {
                return Err(classify_azure_error(&resp, CapacityType::Spot, 0));
            }
            let (page, next_link) = parse_list_vms_page(&resp.body, &self.config.location)?;
            for inst in page {
                if self.matches_filters(&inst, required_tags) {
                    self.lock_tracked().insert(
                        inst.instance_id.clone(),
                        (inst.machine_type.clone(), inst.capacity_type),
                    );
                    all_instances.push(inst);
                }
            }
            next_url = next_link;
        }

        Ok(all_instances)
    }

    fn matches_filters(
        &self,
        inst: &CloudInstance,
        required_tags: &BTreeMap<String, String>,
    ) -> bool {
        if !self.config.cluster_tag.is_empty() {
            match inst.labels.get("rvisor-cluster") {
                Some(v) if v == &self.config.cluster_tag => {}
                _ => return false,
            }
        } else if !self.config.vmss_prefix.is_empty()
            && !inst.instance_id.starts_with(&self.config.vmss_prefix)
        {
            return false;
        }

        for (k, v) in required_tags {
            match inst.labels.get(k) {
                Some(actual) if actual == v => {}
                _ => return false,
            }
        }
        true
    }

    fn lock_token(&self) -> MutexGuard<'_, Option<CachedToken>> {
        self.cached_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_tracked(&self) -> MutexGuard<'_, BTreeMap<String, (String, CapacityType)>> {
        self.tracked_instances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<T: AzureHttpTransport> CloudDriver for AzureSpotDriver<T> {
    fn provider(&self) -> &str {
        "azure"
    }

    fn region(&self) -> &str {
        &self.config.location
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        self.list_instances_filtered(&BTreeMap::new())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.config.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        self.query_quotas()
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        if req.region != self.config.location {
            return Err(CloudError::RegionMismatch {
                expected: self.config.location.clone(),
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

        let token = self.acquire_bearer_token()?;
        let default_zone = self
            .config
            .availability_zones
            .first()
            .map(|z| format_azure_zone(&self.config.location, z))
            .unwrap_or_else(|| format!("{}-1", self.config.location));

        let mut ice_errors = Vec::new();
        let mut last_ice: Option<CloudError> = None;

        for (candidate_idx, raw_machine) in req.candidate_machine_types.iter().enumerate() {
            let sku_name = self.config.resolve_machine_type(raw_machine);
            let vmss_name = derive_vmss_name(
                &self.config.vmss_prefix,
                &req.idempotency_token,
                candidate_idx,
            );
            let url = build_vmss_create_url(&self.config, &vmss_name);
            let body = build_vmss_create_body(&self.config, req, sku_name);

            let mut headers = vec![("Authorization".to_owned(), format!("Bearer {token}"))];
            if !req.idempotency_token.is_empty() {
                headers.push((
                    "x-ms-client-request-id".to_owned(),
                    req.idempotency_token.clone(),
                ));
            }

            let http_req = AzureHttpRequest {
                method: "PUT".to_owned(),
                url,
                headers,
                body: Some(body),
            };
            let resp = self.transport.send(&http_req)?;
            let now_ms = self.clock.now_unix_ms();

            match parse_vmss_launch_response(
                &resp,
                &self.config.location,
                &default_zone,
                sku_name,
                req.capacity_type,
                req.target_count,
                &vmss_name,
                now_ms,
            ) {
                Ok(launched) => {
                    if !launched.is_empty() {
                        let mut tracked = self.lock_tracked();
                        for inst in &launched {
                            tracked.insert(
                                inst.instance_id.clone(),
                                (inst.machine_type.clone(), inst.capacity_type),
                            );
                        }
                    }
                    return Ok(FleetLaunchResult {
                        launched,
                        insufficient_capacity: ice_errors,
                    });
                }
                Err(CloudError::InsufficientCapacity(reason)) => {
                    ice_errors.push(InsufficientCapacityError {
                        machine_type: sku_name.to_owned(),
                        capacity_type: req.capacity_type,
                        reason: reason.clone(),
                    });
                    last_ice = Some(CloudError::InsufficientCapacity(reason));
                }
                Err(other) => return Err(other),
            }
        }

        Err(last_ice.unwrap_or_else(|| {
            CloudError::InsufficientCapacity("no Azure candidate SKU could be allocated".to_owned())
        }))
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let token = self.acquire_bearer_token()?;
        let mut terminated = Vec::with_capacity(ids.len());

        for id in ids {
            let url = build_delete_instance_url(&self.config, id);
            let http_req = AzureHttpRequest {
                method: "DELETE".to_owned(),
                url,
                headers: vec![("Authorization".to_owned(), format!("Bearer {token}"))],
                body: None,
            };
            let resp = self.transport.send(&http_req)?;
            if resp.status == 404 {
                self.lock_tracked().remove(id);
                continue;
            }
            if !(200..300).contains(&resp.status) {
                return Err(classify_azure_error(&resp, CapacityType::Spot, 0));
            }
            self.lock_tracked().remove(id);
            terminated.push(id.clone());
        }

        Ok(terminated)
    }
}
