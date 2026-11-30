//! Concrete Google Compute Engine (GCE) Spot / Preemptible [`CloudDriver`] adapter
//! (`GcpSpotDriver`) and multi-cloud metadata preemption parsers (GCP & Azure).
//!
//! Implements:
//! - [`GcpCredentials`] with redacted `Debug` output for OAuth2 bearer tokens
//! - [`GcpSpotConfig`] supporting `SPOT` / `STANDARD` provisioning models, optional instance
//!   templates, machine-type mapping, termination actions, `maxRunDuration`, and labels
//! - Injectable [`GcpHttpTransport`] with a zero-dependency [`StdHttpGcpTransport`] for
//!   plaintext/loopback HTTP testing and clear diagnostics if HTTPS is requested without a TLS
//!   wrapper
//! - Pure GCE `instances.bulkInsert`, `instances.list`, and `instances.delete` request builders
//!   and JSON response parsers using [`crate::json`]
//! - Multi-cloud metadata preemption parsers: [`parse_gcp_preempted_metadata`] and
//!   [`parse_azure_scheduled_events`]

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::cloud::{CloudInstanceId, NoticeSource, ReclaimNotice, SpotAction};
use crate::ec2_fleet::percent_encode_rfc3986;
use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, MachineCatalogEntry, ProviderInstanceState,
};
use crate::json::{JsonValue, json_quote, parse_json, parse_rfc3339_unix_ms};

/// Default GCE Compute API endpoint.
pub const DEFAULT_GCP_ENDPOINT: &str = "https://compute.googleapis.com";

/// Default per-request HTTP timeout for [`GcpSpotConfig`] and [`StdHttpGcpTransport`].
pub const DEFAULT_GCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default GCE Spot/Preemptible preemption notice window (30 seconds).
pub const DEFAULT_GCP_PREEMPT_NOTICE_MS: u64 = 30_000;

/// Default Azure Spot Scheduled Events preemption notice window (30 seconds).
pub const DEFAULT_AZURE_PREEMPT_NOTICE_MS: u64 = 30_000;

/// Default GCE `bulkInsert` instance name pattern.
pub const DEFAULT_GCP_NAME_PATTERN: &str = "rvisor-########";

const MAX_HTTP_HEADER_LINES: usize = 256;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_LIST_PAGES: usize = 1000;

/// GCP OAuth2 credentials used to authenticate GCE REST API requests.
///
/// [`fmt::Debug`] redacts `access_token` so bearer tokens are never leaked into logs or errors.
#[derive(Clone, Eq, PartialEq)]
pub struct GcpCredentials {
    pub project_id: String,
    pub zone: String,
    pub access_token: String,
}

impl GcpCredentials {
    /// Construct [`GcpCredentials`] for `project_id` and `zone` with an OAuth2 bearer token.
    pub fn new(
        project_id: impl Into<String>,
        zone: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Self {
        Self {
            project_id: project_id.into(),
            zone: zone.into(),
            access_token: access_token.into(),
        }
    }
}

impl fmt::Debug for GcpCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcpCredentials")
            .field("project_id", &self.project_id)
            .field("zone", &self.zone)
            .field("access_token", &"[REDACTED]")
            .finish()
    }
}

/// GCE `scheduling.provisioningModel`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum GcpProvisioningModel {
    #[default]
    Spot,
    Standard,
}

impl GcpProvisioningModel {
    /// Wire representation expected by GCE Compute API v1.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spot => "SPOT",
            Self::Standard => "STANDARD",
        }
    }
}

/// GCE `scheduling.instanceTerminationAction`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum GcpTerminationAction {
    Delete,
    Stop,
}

impl GcpTerminationAction {
    /// Wire representation expected by GCE Compute API v1.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "DELETE",
            Self::Stop => "STOP",
        }
    }
}

/// Configuration for [`GcpSpotDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpSpotConfig {
    /// GCP project ID (e.g. `"rvisor-prod"`).
    pub project_id: String,
    /// GCE zone (e.g. `"us-central1-a"`).
    pub zone: String,
    /// GCE region (derived from `zone` by default, e.g. `"us-central1"`).
    pub region: String,
    /// Cluster label value applied as `rvisor-cluster=<cluster_tag>`.
    pub cluster_tag: String,
    /// Optional GCE instance template URI (e.g. `"global/instanceTemplates/rvisor-worker"`).
    pub source_instance_template: Option<String>,
    /// Optional mapping from logical machine type names to GCE machine types.
    pub machine_type_map: BTreeMap<String, String>,
    /// Default GCE provisioning model (`SPOT` or `STANDARD`).
    pub provisioning_model: GcpProvisioningModel,
    /// Optional GCE `instanceTerminationAction` (`DELETE` or `STOP`).
    pub instance_termination_action: Option<GcpTerminationAction>,
    /// Optional GCE `maxRunDuration` in seconds.
    pub max_run_duration_secs: Option<u64>,
    /// Extra labels applied to created instances (including cluster/pool tags).
    pub labels: BTreeMap<String, String>,
    /// GCE `bulkInsert` `namePattern` (default `"rvisor-########"`).
    pub name_pattern: String,
    /// Per-request HTTP connect/read/write timeout (default 15s).
    pub request_timeout: Duration,
    /// Optional endpoint URL override for testing (default `"https://compute.googleapis.com"`).
    pub endpoint_url: Option<String>,
    /// Static/cached machine catalog supported in this zone/region.
    pub catalog: Vec<MachineCatalogEntry>,
    /// Initial regional and per-family cloud quotas.
    pub quotas: CloudQuota,
}

impl GcpSpotConfig {
    /// Construct a [`GcpSpotConfig`] with standard Spot defaults.
    pub fn new(
        project_id: impl Into<String>,
        zone: impl Into<String>,
        cluster_tag: impl Into<String>,
        catalog: Vec<MachineCatalogEntry>,
        quotas: CloudQuota,
    ) -> Self {
        let zone = zone.into();
        let region = derive_region_from_zone(&zone);
        Self {
            project_id: project_id.into(),
            zone,
            region,
            cluster_tag: cluster_tag.into(),
            source_instance_template: None,
            machine_type_map: BTreeMap::new(),
            provisioning_model: GcpProvisioningModel::Spot,
            instance_termination_action: Some(GcpTerminationAction::Delete),
            max_run_duration_secs: None,
            labels: BTreeMap::new(),
            name_pattern: DEFAULT_GCP_NAME_PATTERN.to_owned(),
            request_timeout: DEFAULT_GCP_REQUEST_TIMEOUT,
            endpoint_url: None,
            catalog,
            quotas,
        }
    }

    /// Resolve the effective GCE API base URL.
    pub fn effective_endpoint(&self) -> String {
        self.endpoint_url
            .clone()
            .unwrap_or_else(|| DEFAULT_GCP_ENDPOINT.to_owned())
    }

    /// Resolve a requested machine type through `machine_type_map` if present.
    pub fn resolve_machine_type<'a>(&'a self, requested: &'a str) -> &'a str {
        self.machine_type_map
            .get(requested)
            .map(String::as_str)
            .unwrap_or(requested)
    }
}

/// Derive a GCE region name from a zone string (e.g. `"us-central1-a"` -> `"us-central1"`).
pub fn derive_region_from_zone(zone: &str) -> String {
    let trimmed = zone.trim();
    if let Some((prefix, suffix)) = trimmed.rsplit_once('-')
        && !prefix.is_empty()
        && suffix.len() == 1
        && suffix.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return prefix.to_owned();
    }
    trimmed.to_owned()
}

// ============================================================================
// Pluggable HTTP Transport
// ============================================================================

/// HTTP response returned by a [`GcpHttpTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpHttpResponse {
    pub status_code: u16,
    pub body: String,
}

/// Injectable synchronous JSON HTTP transport used by [`GcpSpotDriver`].
pub trait GcpHttpTransport: Send + Sync {
    /// Send a JSON REST request (`GET`, `POST`, `DELETE`) with an OAuth2 bearer token.
    fn send_json(
        &self,
        method: &str,
        path: &str,
        auth_bearer: &str,
        body: Option<&str>,
    ) -> Result<GcpHttpResponse, CloudError>;
}

/// Zero-dependency HTTP/1.1 transport backed by `std::net::TcpStream` for loopback/plaintext
/// endpoints (mock GCE servers, local proxies).
///
/// Returns a clear [`CloudError::ProviderUnavailable`] error if an `https://` endpoint is
/// requested without a TLS-capable [`GcpHttpTransport`] wrapper.
#[derive(Clone, Debug)]
pub struct StdHttpGcpTransport {
    base_url: String,
    timeout: Duration,
}

impl StdHttpGcpTransport {
    /// Construct a [`StdHttpGcpTransport`] targeting `base_url` with `timeout`.
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            base_url: base_url.into(),
            timeout,
        }
    }

    /// Borrow the configured base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedGcpEndpoint {
    is_https: bool,
    host_header: String,
    connect_addr: String,
    base_path: String,
}

fn parse_gcp_base_url(base_url: &str) -> Result<ParsedGcpEndpoint, CloudError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (is_https, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r, 443u16)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r, 80u16)
    } else {
        return Err(CloudError::InvalidRequest(format!(
            "unsupported GCP endpoint scheme in `{base_url}` (expected http:// or https://)"
        )));
    };

    let (authority, raw_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "missing host in GCP endpoint `{base_url}`"
        )));
    }

    let (host, port_opt) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_bracket) = after_bracket.find(']') else {
            return Err(CloudError::InvalidRequest(format!(
                "unterminated IPv6 host in GCP endpoint `{base_url}`"
            )));
        };
        let ipv6_host = &after_bracket[..end_bracket];
        let remainder = &after_bracket[end_bracket + 1..];
        let port_opt = if remainder.is_empty() {
            None
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            let p = port_str.parse::<u16>().map_err(|_| {
                CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{base_url}`"))
            })?;
            Some(p)
        } else {
            return Err(CloudError::InvalidRequest(format!(
                "malformed authority `{authority}` in `{base_url}`"
            )));
        };
        (ipv6_host.to_owned(), port_opt)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let p = port_str.parse::<u16>().map_err(|_| {
            CloudError::InvalidRequest(format!("invalid port `{port_str}` in `{base_url}`"))
        })?;
        (h.to_owned(), Some(p))
    } else {
        (authority.to_owned(), None)
    };

    if host.is_empty() {
        return Err(CloudError::InvalidRequest(format!(
            "empty host in GCP endpoint `{base_url}`"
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
                host
            }
        }
    };

    Ok(ParsedGcpEndpoint {
        is_https,
        host_header,
        connect_addr,
        base_path: raw_path.trim_end_matches('/').to_owned(),
    })
}

impl GcpHttpTransport for StdHttpGcpTransport {
    fn send_json(
        &self,
        method: &str,
        path: &str,
        auth_bearer: &str,
        body: Option<&str>,
    ) -> Result<GcpHttpResponse, CloudError> {
        let parsed = parse_gcp_base_url(&self.base_url)?;
        if parsed.is_https {
            return Err(CloudError::ProviderUnavailable(format!(
                "StdHttpGcpTransport does not support https:// without a TLS wrapper (endpoint `{}`)",
                self.base_url
            )));
        }

        if method.is_empty()
            || !method.bytes().all(|b| b.is_ascii_uppercase())
            || path.contains('\r')
            || path.contains('\n')
            || auth_bearer.contains('\r')
            || auth_bearer.contains('\n')
        {
            return Err(CloudError::InvalidRequest(
                "GCP HTTP request method, path, or bearer token contains invalid characters"
                    .to_owned(),
            ));
        }

        let target_path = if path.starts_with('/') {
            format!("{}{}", parsed.base_path, path)
        } else {
            format!("{}/{}", parsed.base_path, path)
        };

        let mut addrs = parsed.connect_addr.to_socket_addrs().map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed to resolve GCP endpoint `{}`: {e}",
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
                "failed to connect to GCP endpoint `{}`: {}",
                parsed.connect_addr,
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no resolved addresses".to_owned())
            ))
        })?;
        let _ = tcp.set_read_timeout(Some(self.timeout));
        let _ = tcp.set_write_timeout(Some(self.timeout));
        let _ = tcp.set_nodelay(true);

        execute_http_json(
            tcp,
            method,
            &target_path,
            &parsed.host_header,
            auth_bearer,
            body,
        )
    }
}

fn execute_http_json<S: Read + Write>(
    stream: S,
    method: &str,
    target_path: &str,
    host_header: &str,
    auth_bearer: &str,
    body: Option<&str>,
) -> Result<GcpHttpResponse, CloudError> {
    let mut reader = BufReader::new(stream);
    let body_bytes = body.unwrap_or("").as_bytes();

    let mut head = Vec::with_capacity(512);
    let _ = write!(head, "{method} {target_path} HTTP/1.1\r\n");
    let _ = write!(head, "Host: {host_header}\r\n");
    head.extend_from_slice(b"Connection: close\r\n");
    head.extend_from_slice(b"Accept: application/json\r\n");
    if !auth_bearer.is_empty() {
        let _ = write!(head, "Authorization: Bearer {auth_bearer}\r\n");
    }
    if body.is_some() || !body_bytes.is_empty() {
        head.extend_from_slice(b"Content-Type: application/json; charset=utf-8\r\n");
        let _ = write!(head, "Content-Length: {}\r\n", body_bytes.len());
    }
    head.extend_from_slice(b"\r\n");

    let inner = reader.get_mut();
    inner.write_all(&head).map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed writing GCP HTTP request head: {e}"))
    })?;
    if !body_bytes.is_empty() {
        inner.write_all(body_bytes).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed writing GCP HTTP request body: {e}"))
        })?;
    }
    inner.flush().map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed flushing GCP HTTP request: {e}"))
    })?;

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
                    "GCP HTTP response headers exceeded safety limit".to_owned(),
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
                    "too many 1xx interim HTTP responses from GCP endpoint".to_owned(),
                ));
            }
            continue;
        }
        break (status_code, resp_headers);
    };

    if status_code == 204 || status_code == 304 {
        return Ok(GcpHttpResponse {
            status_code,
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
                "GCP HTTP response Content-Length {content_length} exceeds limit"
            )));
        }
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!("failed reading GCP HTTP response body: {e}"))
        })?;
        buf
    } else {
        let mut buf = Vec::new();
        let mut limited = reader.take((MAX_HTTP_BODY_BYTES + 1) as u64);
        limited.read_to_end(&mut buf).map_err(|e| {
            CloudError::ProviderUnavailable(format!(
                "failed reading EOF-terminated GCP HTTP response body: {e}"
            ))
        })?;
        if buf.len() > MAX_HTTP_BODY_BYTES {
            return Err(CloudError::Internal(
                "GCP HTTP response body exceeded safety limit".to_owned(),
            ));
        }
        buf
    };

    let body_str = String::from_utf8(resp_body).map_err(|e| {
        CloudError::Internal(format!("GCP HTTP response body is not valid UTF-8: {e}"))
    })?;

    Ok(GcpHttpResponse {
        status_code,
        body: body_str,
    })
}

fn read_http_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, CloudError> {
    let mut raw = Vec::new();
    let n = reader.read_until(b'\n', &mut raw).map_err(|e| {
        CloudError::ProviderUnavailable(format!("failed reading HTTP line from GCP endpoint: {e}"))
    })?;
    if n == 0 {
        return Err(CloudError::ProviderUnavailable(
            "unexpected EOF while reading HTTP response from GCP endpoint".to_owned(),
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
                "GCP chunked HTTP response exceeded safety limit".to_owned(),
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
// Pure GCE Request Builders & Response Parsers
// ============================================================================

/// Build the GCE `instances.bulkInsert` REST path.
pub fn build_bulk_insert_path(project: &str, zone: &str) -> String {
    format!(
        "/compute/v1/projects/{}/zones/{}/instances/bulkInsert",
        percent_encode_rfc3986(project),
        percent_encode_rfc3986(zone)
    )
}

/// Build the GCE `instances.list` REST path with optional filter and pagination token.
pub fn build_list_instances_path(
    project: &str,
    zone: &str,
    filter: Option<&str>,
    page_token: Option<&str>,
) -> String {
    let mut path = format!(
        "/compute/v1/projects/{}/zones/{}/instances",
        percent_encode_rfc3986(project),
        percent_encode_rfc3986(zone)
    );
    let mut sep = '?';
    if let Some(f) = filter
        && !f.is_empty()
    {
        path.push(sep);
        path.push_str("filter=");
        path.push_str(&percent_encode_rfc3986(f));
        sep = '&';
    }
    if let Some(tok) = page_token
        && !tok.is_empty()
    {
        path.push(sep);
        path.push_str("pageToken=");
        path.push_str(&percent_encode_rfc3986(tok));
    }
    path
}

/// Build the GCE `instances.delete` REST path for a specific instance name.
pub fn build_delete_instance_path(project: &str, zone: &str, instance_name: &str) -> String {
    format!(
        "/compute/v1/projects/{}/zones/{}/instances/{}",
        percent_encode_rfc3986(project),
        percent_encode_rfc3986(zone),
        percent_encode_rfc3986(instance_name)
    )
}

/// Build the GCE `instances.bulkInsert` JSON request payload.
///
/// Sets `count`, `minCount`, `namePattern`, optional `sourceInstanceTemplate`, and
/// `instanceProperties` including `scheduling.provisioningModel` (`"SPOT"` for
/// [`CapacityType::Spot`], `"STANDARD"` for [`CapacityType::OnDemand`]),
/// `scheduling.onHostMaintenance = "TERMINATE"`, optional `instanceTerminationAction` and
/// `maxRunDuration`, and merged labels.
pub fn build_bulk_insert_body(config: &GcpSpotConfig, req: &FleetLaunchRequest) -> String {
    let raw_machine = req
        .candidate_machine_types
        .first()
        .map(String::as_str)
        .unwrap_or("n2-standard-4");
    let machine_type = config.resolve_machine_type(raw_machine);
    let provisioning_model = match req.capacity_type {
        CapacityType::Spot => GcpProvisioningModel::Spot,
        CapacityType::OnDemand | CapacityType::ReservedBareMetal => match config.provisioning_model
        {
            GcpProvisioningModel::Spot => GcpProvisioningModel::Standard,
            GcpProvisioningModel::Standard => GcpProvisioningModel::Standard,
        },
    };
    let min_count = u32::from(req.target_count > 0);

    let mut labels = config.labels.clone();
    if !config.cluster_tag.is_empty() {
        labels
            .entry("rvisor-cluster".to_owned())
            .or_insert_with(|| sanitize_gcp_label(&config.cluster_tag));
    }
    labels.insert(
        "rvisor-capacity".to_owned(),
        match provisioning_model {
            GcpProvisioningModel::Spot => "spot".to_owned(),
            GcpProvisioningModel::Standard => "on-demand".to_owned(),
        },
    );

    let mut out = String::with_capacity(512);
    out.push('{');
    out.push_str(&format!("\"count\":{},", req.target_count));
    out.push_str(&format!("\"minCount\":{min_count},"));
    out.push_str(&format!(
        "\"namePattern\":{},",
        json_quote(&config.name_pattern)
    ));
    if let Some(ref template) = config.source_instance_template
        && !template.is_empty()
    {
        out.push_str(&format!(
            "\"sourceInstanceTemplate\":{},",
            json_quote(template)
        ));
    }
    out.push_str("\"instanceProperties\":{");
    out.push_str(&format!("\"machineType\":{},", json_quote(machine_type)));

    // scheduling
    out.push_str("\"scheduling\":{");
    out.push_str(&format!(
        "\"provisioningModel\":{},",
        json_quote(provisioning_model.as_str())
    ));
    out.push_str("\"onHostMaintenance\":\"TERMINATE\"");
    if let Some(action) = config.instance_termination_action {
        out.push_str(&format!(
            ",\"instanceTerminationAction\":{}",
            json_quote(action.as_str())
        ));
    }
    if let Some(max_secs) = config.max_run_duration_secs {
        out.push_str(&format!(
            ",\"maxRunDuration\":{{\"seconds\":{}}}",
            json_quote(&max_secs.to_string())
        ));
    }
    out.push('}');

    // labels
    out.push_str(",\"labels\":{");
    for (idx, (k, v)) in labels.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&json_quote(k));
        out.push(':');
        out.push_str(&json_quote(v));
    }
    out.push('}');

    out.push_str("}}");
    out
}

fn sanitize_gcp_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(63));
    for ch in raw.chars() {
        if out.len() >= 63 {
            break;
        }
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' || lower == '_' {
            out.push(lower);
        } else {
            out.push('-');
        }
    }
    out
}

/// Parse a GCE `instances.bulkInsert` HTTP response into launched [`CloudInstance`]s or a
/// classified [`CloudError`].
///
/// Maps:
/// - HTTP `429` or `RATE_LIMIT_EXCEEDED` -> [`CloudError::RateLimited`]
/// - `ZONE_RESOURCE_POOL_EXHAUSTED` / `STOCKOUT` -> [`CloudError::InsufficientCapacity`]
/// - `QUOTA_EXCEEDED` -> [`CloudError::QuotaExceeded`]
pub fn parse_bulk_insert_response(
    status: u16,
    body: &str,
) -> Result<Vec<CloudInstance>, CloudError> {
    parse_bulk_insert_response_with_context(
        status,
        body,
        "",
        "",
        "unknown",
        CapacityType::Spot,
        0,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_bulk_insert_response_with_context(
    status: u16,
    body: &str,
    default_region: &str,
    default_zone: &str,
    default_machine_type: &str,
    default_capacity: CapacityType,
    requested_count: u32,
    now_unix_ms: u64,
) -> Result<Vec<CloudInstance>, CloudError> {
    if status == 429 {
        return Err(CloudError::RateLimited(format!(
            "GCE API rate limited (HTTP 429): {}",
            body.trim()
        )));
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        if (200..300).contains(&status) {
            return Ok(Vec::new());
        }
        return Err(map_gcp_http_status(status, ""));
    }

    let doc = match parse_json(trimmed) {
        Ok(v) => v,
        Err(e) => {
            if !(200..300).contains(&status) {
                return Err(map_gcp_http_status(status, trimmed));
            }
            return Err(CloudError::Internal(format!(
                "invalid GCE bulkInsert JSON response: {e}"
            )));
        }
    };

    if let Some(err) = extract_gcp_error(&doc, default_capacity, requested_count) {
        return Err(err);
    }

    if !(200..300).contains(&status) {
        return Err(map_gcp_http_status(status, trimmed));
    }

    // Extract created instances if returned inline (e.g. `instances` or `items` array).
    let mut launched = Vec::new();
    if let Some(arr) = doc
        .get("instances")
        .and_then(JsonValue::as_array)
        .or_else(|| doc.get("items").and_then(JsonValue::as_array))
    {
        for item in arr {
            if let Some(inst) = parse_gcp_instance_object(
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

    // Fallback: if the operation payload carries a single `targetLink` or `targetId`, record it.
    if let Some(target_link) = doc.get_str("targetLink").filter(|s| !s.is_empty()) {
        let name = last_path_segment(target_link);
        if !name.is_empty() {
            let zone = doc
                .get_str("zone")
                .map(last_path_segment)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_zone);
            let region = if default_region.is_empty() {
                derive_region_from_zone(zone)
            } else {
                default_region.to_owned()
            };
            launched.push(CloudInstance {
                instance_id: name.to_owned(),
                machine_type: default_machine_type.to_owned(),
                capacity_type: default_capacity,
                region,
                availability_zone: zone.to_owned(),
                provider_state: ProviderInstanceState::Pending,
                launched_at_unix_ms: now_unix_ms,
                worker_id: None,
                labels: BTreeMap::new(),
            });
        }
    }

    Ok(launched)
}

fn map_gcp_http_status(status: u16, body: &str) -> CloudError {
    let summary = format!("GCE HTTP {status}: {body}");
    match status {
        429 => CloudError::RateLimited(summary),
        500..=599 => CloudError::ProviderUnavailable(summary),
        400..=499 => CloudError::InvalidRequest(summary),
        _ => CloudError::Internal(summary),
    }
}

fn extract_gcp_error(
    doc: &JsonValue,
    capacity_type: CapacityType,
    requested: u32,
) -> Option<CloudError> {
    let err_obj = doc.get("error")?;
    let top_message = err_obj.get_str("message").unwrap_or("");
    let top_status = err_obj.get_str("status").unwrap_or("");

    let mut reasons: Vec<(String, String)> = Vec::new();
    if let Some(errors_arr) = err_obj.get("errors").and_then(JsonValue::as_array) {
        for item in errors_arr {
            let code_or_reason = item
                .get_str("reason")
                .or_else(|| item.get_str("code"))
                .unwrap_or("");
            let msg = item.get_str("message").unwrap_or(top_message);
            reasons.push((code_or_reason.to_owned(), msg.to_owned()));
        }
    }
    if !top_status.is_empty() || !top_message.is_empty() {
        reasons.push((top_status.to_owned(), top_message.to_owned()));
    }

    for (code, msg) in &reasons {
        let upper_code = code.to_ascii_uppercase();
        let upper_msg = msg.to_ascii_uppercase();
        if upper_code.contains("ZONE_RESOURCE_POOL_EXHAUSTED")
            || upper_code.contains("STOCKOUT")
            || upper_code.contains("RESOURCE_POOL_EXHAUSTED")
            || upper_msg.contains("ZONE_RESOURCE_POOL_EXHAUSTED")
            || upper_msg.contains("STOCKOUT")
        {
            let detail = if msg.is_empty() {
                code.clone()
            } else if code.is_empty() {
                msg.clone()
            } else {
                format!("{code}: {msg}")
            };
            return Some(CloudError::InsufficientCapacity(detail));
        }
    }

    for (code, msg) in &reasons {
        let upper_code = code.to_ascii_uppercase();
        let upper_msg = msg.to_ascii_uppercase();
        if upper_code.contains("QUOTA_EXCEEDED")
            || upper_code == "QUOTA"
            || upper_msg.contains("QUOTA_EXCEEDED")
        {
            return Some(CloudError::QuotaExceeded {
                capacity_type,
                requested,
                available: 0,
            });
        }
    }

    for (code, msg) in &reasons {
        let upper_code = code.to_ascii_uppercase();
        if upper_code.contains("RATE_LIMIT") || upper_code == "RESOURCE_EXHAUSTED" {
            let detail = if msg.is_empty() {
                code.clone()
            } else {
                format!("{code}: {msg}")
            };
            return Some(CloudError::RateLimited(detail));
        }
    }

    if let Some(http_code) = err_obj.get("code").and_then(JsonValue::as_u64) {
        return Some(map_gcp_http_status(http_code as u16, top_message));
    }

    Some(CloudError::Internal(format!(
        "GCE API error: {top_message}"
    )))
}

/// Parse a GCE `instances.list` JSON response body into [`CloudInstance`] descriptors.
pub fn parse_list_instances_response(body: &str) -> Result<Vec<CloudInstance>, CloudError> {
    parse_list_instances_page(body, "", "").map(|(instances, _)| instances)
}

fn parse_list_instances_page(
    body: &str,
    default_region: &str,
    default_zone: &str,
) -> Result<(Vec<CloudInstance>, Option<String>), CloudError> {
    let doc = parse_json(body.trim()).map_err(|e| {
        CloudError::Internal(format!("invalid GCE instances.list JSON response: {e}"))
    })?;
    if let Some(err) = extract_gcp_error(&doc, CapacityType::Spot, 0) {
        return Err(err);
    }

    let mut instances = Vec::new();
    if let Some(items) = doc.get("items").and_then(JsonValue::as_array) {
        for item in items {
            if let Some(inst) = parse_gcp_instance_object(
                item,
                default_region,
                default_zone,
                "unknown",
                CapacityType::OnDemand,
                0,
            ) {
                instances.push(inst);
            }
        }
    }

    let next_page_token = doc
        .get_str("nextPageToken")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok((instances, next_page_token))
}

fn parse_gcp_instance_object(
    item: &JsonValue,
    default_region: &str,
    default_zone: &str,
    default_machine_type: &str,
    default_capacity: CapacityType,
    default_launched_ms: u64,
) -> Option<CloudInstance> {
    let instance_id = item
        .get_str("name")
        .filter(|s| !s.is_empty())
        .or_else(|| item.get_str("id").filter(|s| !s.is_empty()))?
        .to_owned();

    let machine_type = item
        .get_str("machineType")
        .map(last_path_segment)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_machine_type)
        .to_owned();

    let zone = item
        .get_str("zone")
        .map(last_path_segment)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_zone)
        .to_owned();

    let region = if !zone.is_empty() {
        derive_region_from_zone(&zone)
    } else {
        default_region.to_owned()
    };

    let capacity_type = if let Some(sched) = item.get("scheduling") {
        if let Some(model) = sched.get_str("provisioningModel") {
            if model.eq_ignore_ascii_case("SPOT") {
                CapacityType::Spot
            } else {
                CapacityType::OnDemand
            }
        } else if sched.get("preemptible").and_then(JsonValue::as_bool) == Some(true) {
            CapacityType::Spot
        } else {
            default_capacity
        }
    } else {
        default_capacity
    };

    let provider_state = match item.get_str("status").unwrap_or("") {
        "PROVISIONING" | "STAGING" => ProviderInstanceState::Pending,
        "RUNNING" => ProviderInstanceState::Running,
        "STOPPING" | "SUSPENDING" => ProviderInstanceState::Stopping,
        "TERMINATED" | "STOPPED" | "SUSPENDED" => ProviderInstanceState::Terminated,
        _ => ProviderInstanceState::Pending,
    };

    let launched_at_unix_ms = item
        .get_str("creationTimestamp")
        .and_then(|s| parse_rfc3339_unix_ms(s).ok())
        .unwrap_or(default_launched_ms);

    let mut labels = BTreeMap::new();
    let mut worker_id = None;
    if let Some(lbl_map) = item.get("labels").and_then(JsonValue::as_object) {
        for (k, v) in lbl_map {
            if let Some(s) = v.as_str() {
                if (k == "rvisor-worker-id" || k == "rvisor_worker_id") && !s.is_empty() {
                    worker_id = Some(s.to_owned());
                }
                labels.insert(k.clone(), s.to_owned());
            }
        }
    }

    Some(CloudInstance {
        instance_id,
        machine_type,
        capacity_type,
        region,
        availability_zone: zone,
        provider_state,
        launched_at_unix_ms,
        worker_id,
        labels,
    })
}

fn last_path_segment(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

// ============================================================================
// GcpSpotDriver
// ============================================================================

/// Concrete GCP Compute Engine Spot/Preemptible [`CloudDriver`] implementation.
pub struct GcpSpotDriver<T: GcpHttpTransport = StdHttpGcpTransport> {
    config: GcpSpotConfig,
    credentials: GcpCredentials,
    clock: Arc<dyn Clock>,
    transport: T,
    quotas: Mutex<CloudQuota>,
    tracked_instances: Mutex<BTreeMap<String, (String, CapacityType)>>,
}

impl<T: GcpHttpTransport> fmt::Debug for GcpSpotDriver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcpSpotDriver")
            .field("project_id", &self.config.project_id)
            .field("zone", &self.config.zone)
            .field("region", &self.config.region)
            .field("endpoint", &self.config.effective_endpoint())
            .field("credentials", &self.credentials)
            .field("catalog_len", &self.config.catalog.len())
            .finish()
    }
}

impl GcpSpotDriver<StdHttpGcpTransport> {
    /// Construct a [`GcpSpotDriver`] backed by [`StdHttpGcpTransport`].
    pub fn new(config: GcpSpotConfig, credentials: GcpCredentials, clock: Arc<dyn Clock>) -> Self {
        let transport =
            StdHttpGcpTransport::new(config.effective_endpoint(), config.request_timeout);
        Self::with_transport(config, credentials, clock, transport)
    }
}

impl<T: GcpHttpTransport> GcpSpotDriver<T> {
    /// Construct a [`GcpSpotDriver`] with a custom [`GcpHttpTransport`].
    pub fn with_transport(
        config: GcpSpotConfig,
        credentials: GcpCredentials,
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

    /// Borrow the driver's [`GcpSpotConfig`].
    pub fn config(&self) -> &GcpSpotConfig {
        &self.config
    }

    /// Borrow the driver's [`GcpCredentials`].
    pub fn credentials(&self) -> &GcpCredentials {
        &self.credentials
    }

    /// Borrow the underlying [`GcpHttpTransport`].
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Update the local remaining [`CloudQuota`] snapshot.
    pub fn set_quotas(&self, quotas: CloudQuota) {
        *self.lock_quotas() = quotas;
    }

    /// Alias for [`CloudDriver::list_instances`].
    pub fn describe_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        self.list_instances()
    }

    /// Alias for [`CloudDriver::quotas`].
    pub fn check_quota(&self) -> Result<CloudQuota, CloudError> {
        self.quotas()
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
            .find(|e| e.machine_type == machine_type)
    }
}

impl<T: GcpHttpTransport> CloudDriver for GcpSpotDriver<T> {
    fn provider(&self) -> &str {
        "gcp"
    }

    fn region(&self) -> &str {
        &self.config.region
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        let filter = if self.config.cluster_tag.is_empty() {
            None
        } else {
            Some(format!(
                "labels.rvisor-cluster={}",
                sanitize_gcp_label(&self.config.cluster_tag)
            ))
        };

        let mut all_instances = Vec::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
            let path = build_list_instances_path(
                &self.config.project_id,
                &self.config.zone,
                filter.as_deref(),
                page_token.as_deref(),
            );
            let resp =
                self.transport
                    .send_json("GET", &path, &self.credentials.access_token, None)?;
            if !(200..300).contains(&resp.status_code) {
                if let Ok(doc) = parse_json(resp.body.trim())
                    && let Some(err) = extract_gcp_error(&doc, CapacityType::Spot, 0)
                {
                    return Err(err);
                }
                return Err(map_gcp_http_status(resp.status_code, resp.body.trim()));
            }
            let (page_instances, next_tok) =
                parse_list_instances_page(&resp.body, &self.config.region, &self.config.zone)?;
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
            match next_tok {
                Some(tok) if !tok.is_empty() => page_token = Some(tok),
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
        if req.region != self.config.region {
            return Err(CloudError::RegionMismatch {
                expected: self.config.region.clone(),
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

        let path = build_bulk_insert_path(&self.config.project_id, &self.config.zone);
        let body = build_bulk_insert_body(&self.config, req);
        let resp =
            self.transport
                .send_json("POST", &path, &self.credentials.access_token, Some(&body))?;

        let now_ms = self.clock.now_unix_ms();
        let fallback_machine = self
            .config
            .resolve_machine_type(&req.candidate_machine_types[0]);
        let launched = parse_bulk_insert_response_with_context(
            resp.status_code,
            &resp.body,
            &self.config.region,
            &self.config.zone,
            fallback_machine,
            req.capacity_type,
            req.target_count,
            now_ms,
        )?;

        if !launched.is_empty() {
            let mut quotas = self.lock_quotas();
            let mut tracked = self.lock_tracked();
            for inst in &launched {
                if let Some(entry) = self.catalog_entry(&inst.machine_type) {
                    quotas.consume(entry, inst.capacity_type, 1);
                }
                tracked.insert(
                    inst.instance_id.clone(),
                    (inst.machine_type.clone(), inst.capacity_type),
                );
            }
        }

        Ok(FleetLaunchResult {
            launched,
            insufficient_capacity: Vec::new(),
        })
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut terminated = Vec::with_capacity(ids.len());
        for id in ids {
            let path = build_delete_instance_path(&self.config.project_id, &self.config.zone, id);
            let resp =
                self.transport
                    .send_json("DELETE", &path, &self.credentials.access_token, None)?;
            if resp.status_code == 404 {
                continue;
            }
            if !(200..300).contains(&resp.status_code) {
                if let Ok(doc) = parse_json(resp.body.trim())
                    && let Some(err) = extract_gcp_error(&doc, CapacityType::Spot, 0)
                {
                    return Err(err);
                }
                return Err(map_gcp_http_status(resp.status_code, resp.body.trim()));
            }

            if let Some((machine_type, capacity_type)) = self.lock_tracked().remove(id)
                && let Some(entry) = self.catalog_entry(&machine_type)
            {
                self.lock_quotas().release(entry, capacity_type, 1);
            }
            terminated.push(id.clone());
        }

        Ok(terminated)
    }
}

// ============================================================================
// Multi-Cloud Metadata Preemption Parsers (GCP & Azure)
// ============================================================================

/// Parse the GCE instance metadata `instance/preempted` endpoint response.
///
/// When GCE returns `"TRUE"` (case-insensitive), emits a [`ReclaimNotice`] with a deadline of
/// `now_ms + notice_window_ms` (defaulting to [`DEFAULT_GCP_PREEMPT_NOTICE_MS`] = 30s when
/// `notice_window_ms == 0`). Returns `None` for `"FALSE"` or any other value.
pub fn parse_gcp_preempted_metadata(
    body: &str,
    now_ms: u64,
    notice_window_ms: u64,
) -> Option<ReclaimNotice> {
    if !body.trim().eq_ignore_ascii_case("true") {
        return None;
    }
    let window = if notice_window_ms == 0 {
        DEFAULT_GCP_PREEMPT_NOTICE_MS
    } else {
        notice_window_ms
    };
    Some(ReclaimNotice {
        instance_id: CloudInstanceId::new("gcp-local"),
        worker_id: None,
        action: SpotAction::Terminate,
        deadline_unix_ms: now_ms.saturating_add(window),
        detected_at_unix_ms: now_ms,
        source: NoticeSource::GcpMetadata,
    })
}

/// Parse an Azure IMDS Scheduled Events JSON payload (`Events[]`).
///
/// Extracts events whose `EventType` is `"Preempt"` or `"Terminate"` (case-insensitive),
/// ignoring non-termination events such as `"Freeze"`, `"Reboot"`, or `"Redeploy"`.
/// Parses `NotBefore` as either ISO-8601 / RFC-3339 or RFC-1123 (e.g.
/// `"Mon, 19 Sep 2016 18:29:47 GMT"`), falling back to `now_ms + 30_000` when omitted or
/// unparseable.
pub fn parse_azure_scheduled_events(body: &str, now_ms: u64) -> Vec<ReclaimNotice> {
    let Ok(doc) = parse_json(body.trim()) else {
        return Vec::new();
    };
    let Some(events) = doc.get("Events").and_then(JsonValue::as_array) else {
        return Vec::new();
    };

    let mut notices = Vec::new();
    for event in events {
        let Some(event_type) = event.get_str("EventType") else {
            continue;
        };
        if !event_type.eq_ignore_ascii_case("Preempt")
            && !event_type.eq_ignore_ascii_case("Terminate")
        {
            continue;
        }

        let deadline_unix_ms = event
            .get_str("NotBefore")
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| {
                parse_rfc3339_unix_ms(s.trim())
                    .ok()
                    .or_else(|| parse_rfc1123_unix_ms(s.trim()))
            })
            .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_AZURE_PREEMPT_NOTICE_MS));

        let resources: Vec<String> = event
            .get("Resources")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        if resources.is_empty() {
            let fallback_id = event
                .get_str("EventId")
                .filter(|s| !s.is_empty())
                .unwrap_or("azure-local");
            notices.push(ReclaimNotice {
                instance_id: CloudInstanceId::new(fallback_id),
                worker_id: None,
                action: SpotAction::Terminate,
                deadline_unix_ms,
                detected_at_unix_ms: now_ms,
                source: NoticeSource::AzureScheduledEvents,
            });
        } else {
            for res_id in resources {
                notices.push(ReclaimNotice {
                    instance_id: CloudInstanceId::new(res_id),
                    worker_id: None,
                    action: SpotAction::Terminate,
                    deadline_unix_ms,
                    detected_at_unix_ms: now_ms,
                    source: NoticeSource::AzureScheduledEvents,
                });
            }
        }
    }

    notices
}

/// Parse an RFC-1123 UTC/GMT date-time string (e.g. `"Mon, 19 Sep 2016 18:29:47 GMT"`) into Unix
/// epoch milliseconds.
fn parse_rfc1123_unix_ms(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    // Strip optional weekday prefix ("Mon, ").
    let rest = match trimmed.split_once(',') {
        Some((_, after)) => after.trim(),
        None => trimmed,
    };
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: i64 = time_parts[0].parse().ok()?;
    let minute: i64 = time_parts[1].parse().ok()?;
    let second: i64 = time_parts[2].parse().ok()?;

    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    if let Some(tz) = parts.get(4)
        && !tz.eq_ignore_ascii_case("GMT")
        && !tz.eq_ignore_ascii_case("UTC")
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second.min(59);
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1000)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_debug_redacts_access_token() {
        let creds = GcpCredentials::new("my-proj", "us-central1-a", "ya29.super-secret-token");
        let dbg = format!("{creds:?}");
        assert!(dbg.contains("my-proj"));
        assert!(dbg.contains("us-central1-a"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("super-secret-token"));
    }

    #[test]
    fn derive_region_from_zone_strips_zone_letter() {
        assert_eq!(derive_region_from_zone("us-central1-a"), "us-central1");
        assert_eq!(derive_region_from_zone("europe-west4-b"), "europe-west4");
        assert_eq!(derive_region_from_zone("us-central1"), "us-central1");
    }

    #[test]
    fn std_http_transport_rejects_https_cleanly() {
        let transport =
            StdHttpGcpTransport::new("https://compute.googleapis.com", Duration::from_secs(5));
        let err = transport
            .send_json(
                "GET",
                "/compute/v1/projects/p/zones/z/instances",
                "tok",
                None,
            )
            .unwrap_err();
        assert!(matches!(err, CloudError::ProviderUnavailable(_)));
    }

    #[test]
    fn rfc1123_timestamp_parses_azure_not_before() {
        // 2016-09-19T18:29:47Z = 1474309787000 ms
        assert_eq!(
            parse_rfc1123_unix_ms("Mon, 19 Sep 2016 18:29:47 GMT"),
            Some(1_474_309_787_000)
        );
        assert_eq!(
            parse_rfc1123_unix_ms("19 Sep 2016 18:29:47 UTC"),
            Some(1_474_309_787_000)
        );
        assert_eq!(parse_rfc1123_unix_ms("not a date"), None);
    }
}
