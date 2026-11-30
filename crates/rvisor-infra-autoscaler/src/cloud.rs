//! Cloud provider drivers (`CloudDriver`), `StaticDriver`, and `AwsDriver` with IMDSv2,
//! EventBridge parsing, injectable `AwsTransport`, and hardened HTTP/1.1 transport.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{ShapeClassId, WorkerId};

use crate::error::AutoscalerError;
use crate::json::{JsonValue, json_quote, parse_json, parse_rfc3339_unix_ms};
use crate::signals::{CapacityPool, Locality, ShapeClassSpec};

/// Default AWS Spot interruption notice window (2 minutes) when an EventBridge warning
/// provides emission time without an explicit override action timestamp.
pub const AWS_SPOT_DEFAULT_NOTICE_MS: u64 = 120_000;

/// Maximum HTTP response payload accepted by [`HttpAwsTransport`] (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Maximum single HTTP line length (status line, header line, chunk size line) (8 KiB).
const MAX_HTTP_LINE_BYTES: usize = 8 * 1024;

/// Maximum number of HTTP response headers accepted per response.
const MAX_HTTP_HEADERS: usize = 128;

/// Maximum cumulative HTTP header bytes accepted per response (64 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Maximum trailer lines accepted after a `0`-length HTTP chunk.
const MAX_HTTP_TRAILER_LINES: usize = 64;

/// Opaque cloud instance identifier (for example AWS EC2 `"i-0123456789abcdef0"`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct CloudInstanceId(pub String);

impl CloudInstanceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Provider lifecycle state of a compute instance.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum InstanceState {
    Pending,
    Running,
    Stopping,
    Stopped,
    ShuttingDown,
    Terminated,
}

impl InstanceState {
    pub fn parse_ec2(raw: &str) -> Result<Self, AutoscalerError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "stopping" => Ok(Self::Stopping),
            "stopped" => Ok(Self::Stopped),
            "shutting-down" | "shutting_down" => Ok(Self::ShuttingDown),
            "terminated" => Ok(Self::Terminated),
            other => Err(AutoscalerError::Parse(format!(
                "unrecognized EC2 instance state `{other}`"
            ))),
        }
    }
}

/// Compute instance managed by a [`CloudDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloudInstance {
    pub instance_id: CloudInstanceId,
    pub shape_class: ShapeClassId,
    pub pool: CapacityPool,
    pub locality: Locality,
    pub state: InstanceState,
    pub launched_at_ms: u64,
    pub private_ip: Option<String>,
}

/// Action AWS will perform on a spot instance at the interruption deadline.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SpotAction {
    Terminate,
    Stop,
    Hibernate,
}

impl SpotAction {
    pub fn parse_aws(raw: &str) -> Result<Self, AutoscalerError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "terminate" => Ok(Self::Terminate),
            "stop" => Ok(Self::Stop),
            "hibernate" => Ok(Self::Hibernate),
            other => Err(AutoscalerError::Parse(format!(
                "unrecognized AWS spot action `{other}`"
            ))),
        }
    }
}

/// Provenance of a reclaim notice or rebalance signal.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum NoticeSource {
    ImdsV2,
    EventBridge,
    OnDemandPreemption,
    GcpMetadata,
    AzureScheduledEvents,
    Manual,
}

/// Reclaim notice with a concrete deadline `T` (`deadline_unix_ms`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReclaimNotice {
    pub instance_id: CloudInstanceId,
    pub worker_id: Option<WorkerId>,
    pub action: SpotAction,
    pub deadline_unix_ms: u64,
    pub detected_at_unix_ms: u64,
    pub source: NoticeSource,
}

/// Early spot rebalance signal (advises cordoning and tightening passes without forcing drain).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RebalanceRecommendation {
    pub instance_id: CloudInstanceId,
    pub worker_id: Option<WorkerId>,
    pub notice_time_unix_ms: u64,
    pub source: NoticeSource,
}

/// Authoritative answer from [`CloudDriver::confirm_terminated`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminationConfirmation {
    pub instance_id: CloudInstanceId,
    /// `true` ONLY when the cloud provider affirmatively confirms the instance cannot still be running.
    pub confirmed_terminated: bool,
    pub state: InstanceState,
    pub checked_at_unix_ms: u64,
    pub reason: Option<String>,
}

/// Asynchronous fleet event surfaced by [`CloudDriver::poll_events`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CloudEvent {
    ReclaimNotice(ReclaimNotice),
    RebalanceRecommendation(RebalanceRecommendation),
    InstanceTerminated {
        instance_id: CloudInstanceId,
        worker_id: Option<WorkerId>,
        terminated_at_unix_ms: u64,
        reason: String,
    },
    InstanceStateChanged {
        instance_id: CloudInstanceId,
        worker_id: Option<WorkerId>,
        state: InstanceState,
        observed_at_unix_ms: u64,
    },
}

/// Abstraction over a cloud compute provider (or fixed fleet) consumed by the autoscaler.
pub trait CloudDriver: Send + Sync {
    /// Human-readable driver name (e.g. `"static"`, `"aws"`).
    fn name(&self) -> &str;

    /// Launch `count` instances matching `spec`, optionally preferring `locality_hint`.
    fn launch_instances(
        &self,
        spec: &ShapeClassSpec,
        count: u32,
        locality_hint: Option<&Locality>,
    ) -> Result<Vec<CloudInstance>, AutoscalerError>;

    /// Terminate the specified instances, returning the IDs accepted for termination.
    fn terminate_instances(
        &self,
        instance_ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError>;

    /// Return currently known instances tracked by this driver.
    fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError>;

    /// Poll pending provider events (reclaim notices, rebalance signals, terminations).
    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError>;

    /// Confirm with the cloud control plane whether `instance_id` is irreversibly terminated.
    ///
    /// Enables immediate safe recovery of spot jobs on hard-killed instances without waiting
    /// for worker lease expiration (`spot.md`).
    fn confirm_terminated(
        &self,
        instance_id: &CloudInstanceId,
    ) -> Result<TerminationConfirmation, AutoscalerError>;
}

/// No-op fixed-fleet cloud driver.
///
/// Never launches or terminates instances, never emits reclaim events, and never confirms
/// cloud termination.
#[derive(Clone, Debug, Default)]
pub struct StaticDriver {
    instances: Vec<CloudInstance>,
}

impl StaticDriver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_instances(instances: Vec<CloudInstance>) -> Self {
        Self { instances }
    }
}

impl CloudDriver for StaticDriver {
    fn name(&self) -> &str {
        "static"
    }

    fn launch_instances(
        &self,
        _spec: &ShapeClassSpec,
        _count: u32,
        _locality_hint: Option<&Locality>,
    ) -> Result<Vec<CloudInstance>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn terminate_instances(
        &self,
        _instance_ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError> {
        Ok(self.instances.clone())
    }

    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn confirm_terminated(
        &self,
        instance_id: &CloudInstanceId,
    ) -> Result<TerminationConfirmation, AutoscalerError> {
        Ok(TerminationConfirmation {
            instance_id: instance_id.clone(),
            confirmed_terminated: false,
            state: InstanceState::Running,
            checked_at_unix_ms: current_unix_ms(),
            reason: Some("static fixed fleet does not perform cloud termination".to_owned()),
        })
    }
}

/// HTTP method supported by [`AwsTransport`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HttpMethod {
    Get,
    Put,
    Post,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
            Self::Post => "POST",
        }
    }
}

/// Minimal HTTP request dispatched by [`AwsDriver`] through [`AwsTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Minimal HTTP response returned by [`AwsTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn ok_json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: body.into().into_bytes(),
        }
    }

    pub fn ok_text(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: body.into().into_bytes(),
        }
    }

    pub fn not_found() -> Self {
        Self {
            status: 404,
            headers: Vec::new(),
            body: b"Not Found".to_vec(),
        }
    }

    pub fn body_str(&self) -> Result<&str, AutoscalerError> {
        std::str::from_utf8(&self.body)
            .map_err(|_| AutoscalerError::Parse("HTTP response body is not valid UTF-8".to_owned()))
    }
}

/// Injectable HTTP transport trait used by [`AwsDriver`].
///
/// Allows testing against either an in-memory mock transport or [`HttpAwsTransport`] pointed
/// at a real loopback HTTP server.
pub trait AwsTransport: Send + Sync {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, AutoscalerError>;
}

/// Real zero-dependency HTTP/1.1 transport over `std::net::TcpStream`.
///
/// Supports `http://host[:port][/path[?query]]` endpoints (such as EC2 IMDSv2 at `169.254.169.254`,
/// local signing/TLS sidecar proxies, or loopback mock servers in tests), with strict request
/// header/URL validation, bounded line/header readers, and an overall wall-clock deadline.
#[derive(Clone, Debug)]
pub struct HttpAwsTransport {
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    /// Hard overall deadline for completing the entire HTTP request/response exchange (guards against slowloris).
    pub total_timeout: Duration,
}

impl Default for HttpAwsTransport {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(10),
        }
    }
}

impl HttpAwsTransport {
    pub fn new(connect_timeout: Duration, io_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            io_timeout,
            total_timeout: io_timeout.saturating_mul(2).max(Duration::from_millis(100)),
        }
    }

    pub fn with_total_timeout(mut self, total_timeout: Duration) -> Self {
        self.total_timeout = total_timeout;
        self
    }
}

impl AwsTransport for HttpAwsTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, AutoscalerError> {
        let parsed = parse_http_url(&request.url)?;
        validate_request_target(&parsed.path_and_query)?;
        validate_host_header(&parsed.host_header)?;
        for (k, v) in &request.headers {
            validate_http_header_name(k)?;
            validate_http_header_value(v)?;
        }

        let deadline = Instant::now() + self.total_timeout;
        let addr_str = format!("{}:{}", parsed.host, parsed.port);
        let addr = addr_str
            .to_socket_addrs()
            .map_err(|e| AutoscalerError::Transport(format!("resolve `{addr_str}`: {e}")))?
            .next()
            .ok_or_else(|| AutoscalerError::Transport(format!("no addresses for `{addr_str}`")))?;

        let remaining = remaining_before(deadline)?;
        let connect_to = self.connect_timeout.min(remaining);
        let mut stream = TcpStream::connect_timeout(&addr, connect_to)
            .map_err(|e| AutoscalerError::Transport(format!("connect `{addr_str}`: {e}")))?;

        let write_to = self.io_timeout.min(remaining_before(deadline)?);
        stream.set_write_timeout(Some(write_to))?;

        let mut raw = String::new();
        raw.push_str(&format!(
            "{} {} HTTP/1.1\r\n",
            request.method.as_str(),
            parsed.path_and_query
        ));
        let has_host = request
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("host"));
        if !has_host {
            raw.push_str(&format!("Host: {}\r\n", parsed.host_header));
        }
        raw.push_str("Connection: close\r\n");
        let has_content_length = request
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        if !has_content_length && (!request.body.is_empty() || request.method != HttpMethod::Get) {
            raw.push_str(&format!("Content-Length: {}\r\n", request.body.len()));
        }
        for (k, v) in &request.headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        raw.push_str("\r\n");

        stream.write_all(raw.as_bytes())?;
        if !request.body.is_empty() {
            stream.write_all(&request.body)?;
        }
        stream.flush()?;

        read_http_response(stream, self.io_timeout, deadline)
    }
}

struct ParsedHttpUrl {
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, AutoscalerError> {
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(AutoscalerError::Transport(format!(
            "HttpAwsTransport supports `http://` URLs only (inject a TLS-capable AwsTransport for `{url}`)"
        )));
    };
    if rest.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(AutoscalerError::InvalidInput(
            "HTTP URL contains whitespace or control characters".to_owned(),
        ));
    }

    // Split authority from path/query on earliest `/` or `?` (supporting `http://host:port?q=1`).
    let split_idx = rest.bytes().position(|b| b == b'/' || b == b'?');
    let (authority, path_and_query) = match split_idx {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (&rest[..idx], rest[idx..].to_owned()),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_owned()),
    };

    if authority.is_empty() {
        return Err(AutoscalerError::Transport(format!(
            "missing host in URL `{url}`"
        )));
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return Err(AutoscalerError::Transport(format!(
                "unterminated IPv6 host in URL `{url}`"
            )));
        };
        let host = &bracketed[..end];
        let after = &bracketed[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| AutoscalerError::Transport(format!("invalid port in URL `{url}`")))?
        } else if after.is_empty() {
            80
        } else {
            return Err(AutoscalerError::Transport(format!(
                "invalid authority in URL `{url}`"
            )));
        };
        (host.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| AutoscalerError::Transport(format!("invalid port in URL `{url}`")))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };

    if host.is_empty() {
        return Err(AutoscalerError::Transport(format!(
            "empty host in URL `{url}`"
        )));
    }

    Ok(ParsedHttpUrl {
        host,
        port,
        host_header: authority.to_owned(),
        path_and_query,
    })
}

fn validate_request_target(target: &str) -> Result<(), AutoscalerError> {
    if !target.starts_with('/') || target.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(AutoscalerError::InvalidInput(
            "invalid HTTP request target (contains whitespace or control bytes)".to_owned(),
        ));
    }
    Ok(())
}

fn validate_host_header(host: &str) -> Result<(), AutoscalerError> {
    if host.is_empty() || host.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err(AutoscalerError::InvalidInput(
            "invalid HTTP Host header".to_owned(),
        ));
    }
    Ok(())
}

/// RFC 9110 `token` characters allowed in HTTP header names (rejects empty names, `:`, spaces, CRLF, CTLs).
fn validate_http_header_name(name: &str) -> Result<(), AutoscalerError> {
    if name.is_empty()
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(AutoscalerError::InvalidInput(format!(
            "invalid HTTP header name `{name}`"
        )));
    }
    Ok(())
}

fn validate_http_header_value(val: &str) -> Result<(), AutoscalerError> {
    if val.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7F) {
        return Err(AutoscalerError::InvalidInput(
            "HTTP header value contains CR, LF, or control bytes".to_owned(),
        ));
    }
    Ok(())
}

fn remaining_before(deadline: Instant) -> Result<Duration, AutoscalerError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            AutoscalerError::Transport("HTTP exchange exceeded total timeout".to_owned())
        })
}

struct BoundedHttpReader {
    reader: BufReader<TcpStream>,
    io_timeout: Duration,
    deadline: Instant,
}

impl BoundedHttpReader {
    fn new(stream: TcpStream, io_timeout: Duration, deadline: Instant) -> Self {
        Self {
            reader: BufReader::new(stream),
            io_timeout,
            deadline,
        }
    }

    fn arm_read_timeout(&mut self) -> Result<(), AutoscalerError> {
        let rem = remaining_before(self.deadline)?;
        let timeout = self.io_timeout.min(rem);
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        Ok(())
    }

    /// Read a single LF-terminated line bounded strictly by `max_bytes` and `self.deadline`.
    fn read_line_bounded(&mut self, max_bytes: usize) -> Result<Option<String>, AutoscalerError> {
        let mut buf = Vec::new();
        loop {
            self.arm_read_timeout()?;
            let avail = self
                .reader
                .fill_buf()
                .map_err(|e| AutoscalerError::Transport(format!("HTTP read error: {e}")))?;
            if avail.is_empty() {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(nl_idx) = avail.iter().position(|&b| b == b'\n') {
                let take = nl_idx + 1;
                if buf.len().saturating_add(take) > max_bytes {
                    return Err(AutoscalerError::Transport(format!(
                        "HTTP line exceeded max length {max_bytes} bytes"
                    )));
                }
                buf.extend_from_slice(&avail[..take]);
                self.reader.consume(take);
                break;
            }
            let take = avail.len();
            if buf.len().saturating_add(take) > max_bytes {
                return Err(AutoscalerError::Transport(format!(
                    "HTTP line exceeded max length {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(avail);
            self.reader.consume(take);
        }
        let s = String::from_utf8(buf).map_err(|_| {
            AutoscalerError::Transport("non-UTF-8 HTTP header/status line".to_owned())
        })?;
        Ok(Some(s))
    }

    fn read_exact_bounded(&mut self, mut dst: &mut [u8]) -> Result<(), AutoscalerError> {
        while !dst.is_empty() {
            self.arm_read_timeout()?;
            let n = self
                .reader
                .read(dst)
                .map_err(|e| AutoscalerError::Transport(format!("HTTP body read error: {e}")))?;
            if n == 0 {
                return Err(AutoscalerError::Transport(
                    "unexpected EOF reading HTTP response body".to_owned(),
                ));
            }
            dst = &mut dst[n..];
        }
        Ok(())
    }

    fn read_to_end_bounded(&mut self, max_bytes: usize) -> Result<Vec<u8>, AutoscalerError> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            self.arm_read_timeout()?;
            let n = self.reader.read(&mut chunk).map_err(|e| {
                AutoscalerError::Transport(format!("HTTP EOF-body read error: {e}"))
            })?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > max_bytes {
                return Err(AutoscalerError::Transport(format!(
                    "HTTP response body exceeded max {max_bytes} bytes"
                )));
            }
            out.extend_from_slice(&chunk[..n]);
        }
        Ok(out)
    }
}

fn read_http_response(
    stream: TcpStream,
    io_timeout: Duration,
    deadline: Instant,
) -> Result<HttpResponse, AutoscalerError> {
    let mut reader = BoundedHttpReader::new(stream, io_timeout, deadline);
    let Some(status_line) = reader.read_line_bounded(MAX_HTTP_LINE_BYTES)? else {
        return Err(AutoscalerError::Transport(
            "empty HTTP response (connection closed)".to_owned(),
        ));
    };
    let status_trimmed = status_line.trim_end_matches(['\r', '\n']);
    let mut parts = status_trimmed.split_whitespace();
    let http_ver = parts
        .next()
        .ok_or_else(|| AutoscalerError::Transport("missing HTTP version".to_owned()))?;
    if http_ver != "HTTP/1.1" && http_ver != "HTTP/1.0" {
        return Err(AutoscalerError::Transport(format!(
            "invalid HTTP version `{http_ver}`"
        )));
    }
    let status_str = parts
        .next()
        .ok_or_else(|| AutoscalerError::Transport("missing HTTP status code".to_owned()))?;
    if status_str.len() != 3 || !status_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AutoscalerError::Transport(format!(
            "invalid HTTP status `{status_str}`"
        )));
    }
    let status: u16 = status_str
        .parse()
        .map_err(|_| AutoscalerError::Transport(format!("invalid HTTP status `{status_str}`")))?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut total_header_bytes = 0usize;

    while let Some(line) = reader.read_line_bounded(MAX_HTTP_LINE_BYTES)? {
        if line == "\r\n" || line == "\n" {
            break;
        }
        total_header_bytes = total_header_bytes.saturating_add(line.len());
        if total_header_bytes > MAX_HTTP_HEADER_BYTES {
            return Err(AutoscalerError::Transport(format!(
                "HTTP response headers exceeded {MAX_HTTP_HEADER_BYTES} bytes"
            )));
        }
        if headers.len() >= MAX_HTTP_HEADERS {
            return Err(AutoscalerError::Transport(format!(
                "HTTP response exceeded max {MAX_HTTP_HEADERS} headers"
            )));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(AutoscalerError::Transport(
                "malformed HTTP response header line (missing ':')".to_owned(),
            ));
        };
        let key = k.trim().to_owned();
        let val = v.trim().to_owned();
        if key.eq_ignore_ascii_case("content-length") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(AutoscalerError::Transport(format!(
                    "invalid Content-Length `{val}`"
                )));
            }
            let parsed_len = val.parse::<usize>().map_err(|_| {
                AutoscalerError::Transport(format!("invalid Content-Length `{val}`"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed_len
            {
                return Err(AutoscalerError::Transport(format!(
                    "conflicting duplicate Content-Length headers ({prev} vs {parsed_len})"
                )));
            }
            content_length = Some(parsed_len);
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
        headers.push((key, val));
    }

    // RFC 9112: 1xx, 204 (No Content), and 304 (Not Modified) responses never carry a message body.
    if (100..=199).contains(&status) || status == 204 || status == 304 {
        return Ok(HttpResponse {
            status,
            headers,
            body: Vec::new(),
        });
    }

    if chunked && content_length.is_some() {
        return Err(AutoscalerError::Transport(
            "HTTP response contains both Transfer-Encoding: chunked and Content-Length".to_owned(),
        ));
    }

    let body = if chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_BODY_BYTES {
            return Err(AutoscalerError::Transport(format!(
                "HTTP response body length {len} exceeds max {MAX_HTTP_BODY_BYTES}"
            )));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact_bounded(&mut buf)?;
        buf
    } else {
        reader.read_to_end_bounded(MAX_HTTP_BODY_BYTES)?
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_chunked_body(reader: &mut BoundedHttpReader) -> Result<Vec<u8>, AutoscalerError> {
    let mut out = Vec::new();
    loop {
        let Some(size_line) = reader.read_line_bounded(MAX_HTTP_LINE_BYTES)? else {
            return Err(AutoscalerError::Transport(
                "unexpected EOF reading chunked HTTP body".to_owned(),
            ));
        };
        let trimmed = size_line.trim_end_matches(['\r', '\n']);
        let size_hex = trimmed
            .split(';')
            .next()
            .unwrap_or("")
            .trim_matches([' ', '\t']);
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AutoscalerError::Transport(format!(
                "invalid HTTP chunk size `{size_hex}`"
            )));
        }
        let chunk_len = usize::from_str_radix(size_hex, 16).map_err(|_| {
            AutoscalerError::Transport(format!("overflow in HTTP chunk size `{size_hex}`"))
        })?;
        if chunk_len == 0 {
            // Drain bounded optional trailer headers until the terminating blank line.
            let mut terminated = false;
            for _ in 0..=MAX_HTTP_TRAILER_LINES {
                let Some(trailer) = reader.read_line_bounded(MAX_HTTP_LINE_BYTES)? else {
                    terminated = true;
                    break;
                };
                if trailer == "\r\n" || trailer == "\n" {
                    terminated = true;
                    break;
                }
            }
            if !terminated {
                return Err(AutoscalerError::Transport(format!(
                    "chunked HTTP response exceeded max {MAX_HTTP_TRAILER_LINES} trailer lines"
                )));
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
            return Err(AutoscalerError::Transport(
                "chunked HTTP response exceeded max body size".to_owned(),
            ));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact_bounded(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact_bounded(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(AutoscalerError::Transport(
                "missing CRLF terminator after HTTP chunk payload".to_owned(),
            ));
        }
    }
    Ok(out)
}

/// Parse AWS IMDSv2 `latest/meta-data/spot/instance-action` JSON payload.
///
/// Expected schema: `{"action": "terminate" | "stop" | "hibernate", "time": "<RFC3339>"}`.
pub fn parse_imds_spot_action(
    instance_id: CloudInstanceId,
    body: &str,
    detected_at_unix_ms: u64,
) -> Result<ReclaimNotice, AutoscalerError> {
    let val = parse_json(body)?;
    let action_str = val.get_str("action").ok_or_else(|| {
        AutoscalerError::Parse("IMDS spot/instance-action missing `action`".to_owned())
    })?;
    let time_str = val.get_str("time").ok_or_else(|| {
        AutoscalerError::Parse("IMDS spot/instance-action missing `time`".to_owned())
    })?;
    let action = SpotAction::parse_aws(action_str)?;
    let deadline_unix_ms = parse_rfc3339_unix_ms(time_str)?;
    Ok(ReclaimNotice {
        instance_id,
        worker_id: None,
        action,
        deadline_unix_ms,
        detected_at_unix_ms,
        source: NoticeSource::ImdsV2,
    })
}

/// Parse AWS IMDSv2 `latest/meta-data/events/recommendations/rebalance` JSON payload.
///
/// Expected schema: `{"noticeTime": "<RFC3339>"}`.
pub fn parse_imds_rebalance(
    instance_id: CloudInstanceId,
    body: &str,
) -> Result<RebalanceRecommendation, AutoscalerError> {
    let val = parse_json(body)?;
    let notice_time_str = val.get_str("noticeTime").ok_or_else(|| {
        AutoscalerError::Parse("IMDS rebalance recommendation missing `noticeTime`".to_owned())
    })?;
    let notice_time_unix_ms = parse_rfc3339_unix_ms(notice_time_str)?;
    Ok(RebalanceRecommendation {
        instance_id,
        worker_id: None,
        notice_time_unix_ms,
        source: NoticeSource::ImdsV2,
    })
}

/// Parse an AWS EventBridge EC2 Spot interruption, rebalance recommendation, or instance
/// state-change event JSON string into a [`CloudEvent`].
pub fn parse_eventbridge_event(
    body: &str,
    detected_at_unix_ms: u64,
) -> Result<CloudEvent, AutoscalerError> {
    let val = parse_json(body)?;
    parse_eventbridge_value(&val, detected_at_unix_ms)
}

/// Parse a pre-parsed [`JsonValue`] EventBridge event object into a [`CloudEvent`].
pub fn parse_eventbridge_value(
    val: &JsonValue,
    detected_at_unix_ms: u64,
) -> Result<CloudEvent, AutoscalerError> {
    let source = val
        .get_str("source")
        .ok_or_else(|| AutoscalerError::Parse("EventBridge event missing `source`".to_owned()))?;
    if source != "aws.ec2" {
        return Err(AutoscalerError::Parse(format!(
            "unsupported EventBridge source `{source}` (expected `aws.ec2`)"
        )));
    }
    let detail_type = val.get_str("detail-type").ok_or_else(|| {
        AutoscalerError::Parse("EventBridge event missing `detail-type`".to_owned())
    })?;
    let event_time_str = val
        .get_str("time")
        .ok_or_else(|| AutoscalerError::Parse("EventBridge event missing `time`".to_owned()))?;
    let event_time_ms = parse_rfc3339_unix_ms(event_time_str)?;
    let detail = val
        .get("detail")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| {
            AutoscalerError::Parse("EventBridge event missing `detail` object".to_owned())
        })?;
    let instance_id_str = detail
        .get("instance-id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            AutoscalerError::Parse("EventBridge `detail` missing `instance-id`".to_owned())
        })?;
    let instance_id = CloudInstanceId::new(instance_id_str);

    match detail_type {
        "EC2 Spot Instance Interruption Warning" => {
            let action_str = detail
                .get("instance-action")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    AutoscalerError::Parse(
                        "EventBridge interruption warning missing `detail.instance-action`"
                            .to_owned(),
                    )
                })?;
            let action = SpotAction::parse_aws(action_str)?;
            let deadline_unix_ms = if let Some(explicit) = detail
                .get("action-time")
                .or_else(|| detail.get("time"))
                .and_then(JsonValue::as_str)
            {
                parse_rfc3339_unix_ms(explicit)?
            } else {
                event_time_ms.saturating_add(AWS_SPOT_DEFAULT_NOTICE_MS)
            };
            Ok(CloudEvent::ReclaimNotice(ReclaimNotice {
                instance_id,
                worker_id: None,
                action,
                deadline_unix_ms,
                detected_at_unix_ms,
                source: NoticeSource::EventBridge,
            }))
        }
        "EC2 Instance Rebalance Recommendation" => {
            let notice_time_unix_ms =
                if let Some(nt) = detail.get("noticeTime").and_then(JsonValue::as_str) {
                    parse_rfc3339_unix_ms(nt)?
                } else {
                    event_time_ms
                };
            Ok(CloudEvent::RebalanceRecommendation(
                RebalanceRecommendation {
                    instance_id,
                    worker_id: None,
                    notice_time_unix_ms,
                    source: NoticeSource::EventBridge,
                },
            ))
        }
        "EC2 Instance State-change Notification" => {
            let state_str = detail
                .get("state")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    AutoscalerError::Parse(
                        "EventBridge state-change notification missing `detail.state`".to_owned(),
                    )
                })?;
            let state = InstanceState::parse_ec2(state_str)?;
            if state == InstanceState::Terminated {
                Ok(CloudEvent::InstanceTerminated {
                    instance_id,
                    worker_id: None,
                    terminated_at_unix_ms: event_time_ms,
                    reason: "EC2 Instance State-change Notification: terminated".to_owned(),
                })
            } else {
                Ok(CloudEvent::InstanceStateChanged {
                    instance_id,
                    worker_id: None,
                    state,
                    observed_at_unix_ms: event_time_ms,
                })
            }
        }
        other => Err(AutoscalerError::Parse(format!(
            "unsupported EventBridge detail-type `{other}`"
        ))),
    }
}

/// Configuration for [`AwsDriver`].
#[derive(Clone, Debug)]
pub struct AwsDriverConfig {
    pub region: String,
    pub default_az: String,
    pub default_vpc: String,
    /// Base URL for EC2 control-plane operations (e.g. local signing proxy or mock server).
    pub ec2_endpoint: String,
    /// Optional base URL for IMDSv2 (`http://169.254.169.254` on EC2 instances).
    pub imds_endpoint: Option<String>,
    /// Optional base URL for polling EventBridge events (`GET {endpoint}/events`).
    pub eventbridge_endpoint: Option<String>,
    /// Local EC2 instance ID used to tag IMDSv2 spot/rebalance notices.
    pub local_instance_id: Option<CloudInstanceId>,
    /// Requested IMDSv2 session token TTL in seconds (AWS accepts `1..=21600`).
    pub imds_token_ttl_secs: u32,
}

impl AwsDriverConfig {
    pub fn new(
        region: impl Into<String>,
        default_az: impl Into<String>,
        default_vpc: impl Into<String>,
        ec2_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            region: region.into(),
            default_az: default_az.into(),
            default_vpc: default_vpc.into(),
            ec2_endpoint: ec2_endpoint.into(),
            imds_endpoint: None,
            eventbridge_endpoint: None,
            local_instance_id: None,
            imds_token_ttl_secs: 21_600,
        }
    }
}

struct CachedImdsToken {
    token: String,
    refresh_after_ms: u64,
}

struct AwsDriverState {
    instances: BTreeMap<CloudInstanceId, CloudInstance>,
    worker_map: BTreeMap<CloudInstanceId, WorkerId>,
    pending_events: VecDeque<CloudEvent>,
    imds_token: Option<CachedImdsToken>,
    /// Deduplication state for sticky IMDSv2 spot interruption notices `(action, deadline_unix_ms)`.
    seen_imds_spot_actions: BTreeMap<CloudInstanceId, (SpotAction, u64)>,
    /// Deduplication state for sticky IMDSv2 rebalance recommendations `notice_time_unix_ms`.
    seen_imds_rebalances: BTreeMap<CloudInstanceId, u64>,
}

/// Clock source returning Unix epoch milliseconds (injectable for deterministic tests).
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Production-shaped AWS EC2 Spot / On-Demand [`CloudDriver`].
///
/// Supports launching and terminating instances by shape class and capacity pool, polling
/// IMDSv2 spot interruption notices and rebalance recommendations (with sticky deduplication),
/// consuming EventBridge events, and verifying cloud-confirmed termination via EC2 `DescribeInstances`.
pub struct AwsDriver<T: AwsTransport = HttpAwsTransport> {
    config: AwsDriverConfig,
    transport: T,
    clock: ClockFn,
    state: Mutex<AwsDriverState>,
}

impl AwsDriver<HttpAwsTransport> {
    /// Construct an [`AwsDriver`] backed by the real HTTP/1.1 [`HttpAwsTransport`].
    pub fn with_http_transport(config: AwsDriverConfig) -> Self {
        Self::new(config, HttpAwsTransport::default())
    }
}

impl<T: AwsTransport> AwsDriver<T> {
    /// Construct an [`AwsDriver`] with a custom [`AwsTransport`].
    pub fn new(config: AwsDriverConfig, transport: T) -> Self {
        Self::with_clock(config, transport, Arc::new(current_unix_ms))
    }

    /// Construct an [`AwsDriver`] with a custom [`AwsTransport`] and deterministic clock.
    pub fn with_clock(config: AwsDriverConfig, transport: T, clock: ClockFn) -> Self {
        Self {
            config,
            transport,
            clock,
            state: Mutex::new(AwsDriverState {
                instances: BTreeMap::new(),
                worker_map: BTreeMap::new(),
                pending_events: VecDeque::new(),
                imds_token: None,
                seen_imds_spot_actions: BTreeMap::new(),
                seen_imds_rebalances: BTreeMap::new(),
            }),
        }
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, AwsDriverState>, AutoscalerError> {
        self.state
            .lock()
            .map_err(|_| AutoscalerError::CloudDriver("AwsDriver state lock poisoned".to_owned()))
    }

    pub fn config(&self) -> &AwsDriverConfig {
        &self.config
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Associate a joined `worker_id` with its cloud `instance_id` so polled events carry `worker_id`.
    pub fn register_worker_instance(
        &self,
        instance_id: CloudInstanceId,
        worker_id: WorkerId,
    ) -> Result<(), AutoscalerError> {
        let mut st = self.lock_state()?;
        st.worker_map.insert(instance_id, worker_id);
        Ok(())
    }

    /// Seed an already-running instance into the local tracking table (e.g. on controller restart).
    pub fn track_existing_instance(&self, instance: CloudInstance) -> Result<(), AutoscalerError> {
        let mut st = self.lock_state()?;
        st.instances.insert(instance.instance_id.clone(), instance);
        Ok(())
    }

    /// Parse and enqueue a raw AWS EventBridge JSON payload into this driver's event stream.
    pub fn ingest_eventbridge_payload(&self, payload: &str) -> Result<CloudEvent, AutoscalerError> {
        let now = (self.clock)();
        let mut event = parse_eventbridge_event(payload, now)?;
        let mut st = self.lock_state()?;
        enrich_event_worker_id(&mut event, &st.worker_map);
        if let CloudEvent::InstanceTerminated {
            ref instance_id, ..
        } = event
            && let Some(inst) = st.instances.get_mut(instance_id)
        {
            inst.state = InstanceState::Terminated;
        }
        st.pending_events.push_back(event.clone());
        Ok(event)
    }

    /// Poll IMDSv2 `latest/meta-data/spot/instance-action`.
    ///
    /// Returns `Ok(None)` on HTTP 404 (no active interruption notice).
    pub fn poll_imds_spot_action(&self) -> Result<Option<ReclaimNotice>, AutoscalerError> {
        let Some(ref imds_base) = self.config.imds_endpoint else {
            return Ok(None);
        };
        let instance_id = self.local_instance_id();
        let resp = self.imds_get(imds_base, "/latest/meta-data/spot/instance-action")?;
        if resp.status == 404 {
            return Ok(None);
        }
        if resp.status != 200 {
            return Err(AutoscalerError::Transport(format!(
                "IMDSv2 spot/instance-action returned HTTP {}",
                resp.status
            )));
        }
        let now = (self.clock)();
        let mut notice = parse_imds_spot_action(instance_id, resp.body_str()?, now)?;
        let st = self.lock_state()?;
        notice.worker_id = st.worker_map.get(&notice.instance_id).copied();
        Ok(Some(notice))
    }

    /// Poll IMDSv2 `latest/meta-data/events/recommendations/rebalance`.
    ///
    /// Returns `Ok(None)` on HTTP 404 (no rebalance recommendation).
    pub fn poll_imds_rebalance(&self) -> Result<Option<RebalanceRecommendation>, AutoscalerError> {
        let Some(ref imds_base) = self.config.imds_endpoint else {
            return Ok(None);
        };
        let instance_id = self.local_instance_id();
        let resp = self.imds_get(
            imds_base,
            "/latest/meta-data/events/recommendations/rebalance",
        )?;
        if resp.status == 404 {
            return Ok(None);
        }
        if resp.status != 200 {
            return Err(AutoscalerError::Transport(format!(
                "IMDSv2 rebalance recommendation returned HTTP {}",
                resp.status
            )));
        }
        let mut rec = parse_imds_rebalance(instance_id, resp.body_str()?)?;
        let st = self.lock_state()?;
        rec.worker_id = st.worker_map.get(&rec.instance_id).copied();
        Ok(Some(rec))
    }

    fn local_instance_id(&self) -> CloudInstanceId {
        self.config
            .local_instance_id
            .clone()
            .unwrap_or_else(|| CloudInstanceId::new("i-local"))
    }

    fn imds_get(&self, base: &str, path: &str) -> Result<HttpResponse, AutoscalerError> {
        let token = self.get_or_refresh_imds_token(base, false)?;
        let url = format!("{}{}", base.trim_end_matches('/'), path);
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Get,
            url: url.clone(),
            headers: vec![("X-aws-ec2-metadata-token".to_owned(), token)],
            body: Vec::new(),
        })?;
        if resp.status == 401 {
            // Invalidate cached token immediately before attempting refresh (M8).
            self.lock_state()?.imds_token = None;
            let fresh_token = self.get_or_refresh_imds_token(base, true)?;
            return self.transport.send(&HttpRequest {
                method: HttpMethod::Get,
                url,
                headers: vec![("X-aws-ec2-metadata-token".to_owned(), fresh_token)],
                body: Vec::new(),
            });
        }
        Ok(resp)
    }

    fn get_or_refresh_imds_token(
        &self,
        base: &str,
        force_refresh: bool,
    ) -> Result<String, AutoscalerError> {
        let now = (self.clock)();
        if !force_refresh {
            let st = self.lock_state()?;
            if let Some(ref cached) = st.imds_token
                && now < cached.refresh_after_ms
            {
                return Ok(cached.token.clone());
            }
        }

        let ttl_secs = self.config.imds_token_ttl_secs.clamp(1, 21_600);
        let url = format!("{}/latest/api/token", base.trim_end_matches('/'));
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Put,
            url,
            headers: vec![(
                "X-aws-ec2-metadata-token-ttl-seconds".to_owned(),
                ttl_secs.to_string(),
            )],
            body: Vec::new(),
        })?;
        if resp.status != 200 {
            return Err(AutoscalerError::Transport(format!(
                "IMDSv2 token acquisition failed with HTTP {}",
                resp.status
            )));
        }
        let token = resp.body_str()?.trim().to_owned();
        if token.is_empty() || token.bytes().any(|b| b < 0x20 || b == 0x7F) {
            return Err(AutoscalerError::Parse(
                "IMDSv2 returned empty or invalid session token".to_owned(),
            ));
        }

        // Proportional refresh margin so short TTLs (1..=5s) still cache effectively (M8).
        let ttl_ms = u64::from(ttl_secs) * 1000;
        let margin_ms = 5_000u64.min(ttl_ms / 2);
        let refresh_after_ms = now.saturating_add(ttl_ms.saturating_sub(margin_ms));

        let mut st = self.lock_state()?;
        st.imds_token = Some(CachedImdsToken {
            token: token.clone(),
            refresh_after_ms,
        });
        Ok(token)
    }

    fn poll_eventbridge_http(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        let Some(ref eb_base) = self.config.eventbridge_endpoint else {
            return Ok(Vec::new());
        };
        let url = format!("{}/events", eb_base.trim_end_matches('/'));
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Get,
            url,
            headers: vec![("Accept".to_owned(), "application/json".to_owned())],
            body: Vec::new(),
        })?;
        if resp.status == 204 || resp.status == 404 {
            return Ok(Vec::new());
        }
        if resp.status != 200 {
            return Err(AutoscalerError::Transport(format!(
                "EventBridge poll returned HTTP {}",
                resp.status
            )));
        }
        let parsed = parse_json(resp.body_str()?)?;
        let raw_events = parsed
            .get("events")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                AutoscalerError::Parse(
                    "EventBridge poll response missing `events` array".to_owned(),
                )
            })?;
        let now = (self.clock)();
        let mut out = Vec::with_capacity(raw_events.len());
        for ev in raw_events {
            match ev {
                JsonValue::String(s) => out.push(parse_eventbridge_event(s, now)?),
                JsonValue::Object(_) => out.push(parse_eventbridge_value(ev, now)?),
                _ => {
                    return Err(AutoscalerError::Parse(
                        "EventBridge `events` entries must be JSON event objects or JSON strings"
                            .to_owned(),
                    ));
                }
            }
        }
        Ok(out)
    }
}

impl<T: AwsTransport> CloudDriver for AwsDriver<T> {
    fn name(&self) -> &str {
        "aws"
    }

    fn launch_instances(
        &self,
        spec: &ShapeClassSpec,
        count: u32,
        locality_hint: Option<&Locality>,
    ) -> Result<Vec<CloudInstance>, AutoscalerError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let locality = locality_hint.cloned().unwrap_or_else(|| {
            Locality::new(
                &self.config.region,
                &self.config.default_az,
                &self.config.default_vpc,
            )
        });
        let market_type = match spec.pool {
            CapacityPool::Spot => "spot",
            CapacityPool::OnDemand => "on-demand",
        };
        let body = format!(
            "{{\"action\":\"RunInstances\",\"shapeClass\":{},\"shapeName\":{},\"instanceType\":{},\"marketType\":{},\"count\":{},\"region\":{},\"availabilityZone\":{},\"vpcId\":{}}}",
            spec.id,
            json_quote(&spec.name),
            json_quote(&spec.instance_type),
            json_quote(market_type),
            count,
            json_quote(&locality.region),
            json_quote(&locality.az),
            json_quote(&locality.vpc),
        );
        let url = format!(
            "{}/ec2/run-instances",
            self.config.ec2_endpoint.trim_end_matches('/')
        );
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Post,
            url,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into_bytes(),
        })?;
        if resp.status != 200 {
            return Err(AutoscalerError::CloudDriver(format!(
                "EC2 RunInstances failed with HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }

        let parsed = parse_json(resp.body_str()?)?;
        let items = parsed
            .get("instances")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                AutoscalerError::Parse("EC2 RunInstances response missing `instances`".to_owned())
            })?;

        let now = (self.clock)();
        let mut launched = Vec::with_capacity(items.len());
        for item in items {
            let id_str = item.get_str("instanceId").ok_or_else(|| {
                AutoscalerError::Parse("EC2 instance missing `instanceId`".to_owned())
            })?;
            let state = match item.get_str("state") {
                Some(s) => InstanceState::parse_ec2(s)?,
                None => InstanceState::Pending,
            };
            let inst_region = item.get_str("region").unwrap_or(&locality.region);
            let inst_az = item.get_str("availabilityZone").unwrap_or(&locality.az);
            let inst_vpc = item.get_str("vpcId").unwrap_or(&locality.vpc);
            let private_ip = item.get_str("privateIp").map(str::to_owned);

            launched.push(CloudInstance {
                instance_id: CloudInstanceId::new(id_str),
                shape_class: spec.id,
                pool: spec.pool,
                locality: Locality::new(inst_region, inst_az, inst_vpc),
                state,
                launched_at_ms: now,
                private_ip,
            });
        }

        let mut st = self.lock_state()?;
        for inst in &launched {
            st.instances.insert(inst.instance_id.clone(), inst.clone());
        }
        Ok(launched)
    }

    fn terminate_instances(
        &self,
        instance_ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
        if instance_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids_json: Vec<String> = instance_ids
            .iter()
            .map(|id| json_quote(id.as_str()))
            .collect();
        let body = format!(
            "{{\"action\":\"TerminateInstances\",\"instanceIds\":[{}]}}",
            ids_json.join(",")
        );
        let url = format!(
            "{}/ec2/terminate-instances",
            self.config.ec2_endpoint.trim_end_matches('/')
        );
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Post,
            url,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into_bytes(),
        })?;
        if resp.status != 200 {
            return Err(AutoscalerError::CloudDriver(format!(
                "EC2 TerminateInstances failed with HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }

        let parsed = parse_json(resp.body_str()?)?;
        let terminated_arr = parsed
            .get("terminatedInstanceIds")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                AutoscalerError::Parse(
                    "EC2 TerminateInstances response missing `terminatedInstanceIds`".to_owned(),
                )
            })?;

        let mut terminated = Vec::with_capacity(terminated_arr.len());
        for v in terminated_arr {
            let id = v.as_str().ok_or_else(|| {
                AutoscalerError::Parse("non-string ID in `terminatedInstanceIds`".to_owned())
            })?;
            terminated.push(CloudInstanceId::new(id));
        }

        let mut st = self.lock_state()?;
        for id in &terminated {
            if let Some(inst) = st.instances.get_mut(id) {
                inst.state = InstanceState::Terminated;
            }
        }
        Ok(terminated)
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError> {
        let st = self.lock_state()?;
        Ok(st
            .instances
            .values()
            .filter(|i| i.state != InstanceState::Terminated)
            .cloned()
            .collect())
    }

    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        let mut events = Vec::new();
        let local_id = self.local_instance_id();

        let imds_notice = self.poll_imds_spot_action()?;
        let imds_rebalance = self.poll_imds_rebalance()?;
        let mut eb_http = self.poll_eventbridge_http()?;

        let mut st = self.lock_state()?;

        // Deduplicate sticky IMDSv2 spot interruption notices per `(instance_id, action, deadline)` (B2).
        match imds_notice {
            Some(notice) => {
                let sig = (notice.action, notice.deadline_unix_ms);
                if st.seen_imds_spot_actions.get(&notice.instance_id) != Some(&sig) {
                    st.seen_imds_spot_actions
                        .insert(notice.instance_id.clone(), sig);
                    events.push(CloudEvent::ReclaimNotice(notice));
                }
            }
            None if self.config.imds_endpoint.is_some() => {
                st.seen_imds_spot_actions.remove(&local_id);
            }
            None => {}
        }

        // Deduplicate sticky IMDSv2 rebalance recommendations per `(instance_id, notice_time)` (B2).
        match imds_rebalance {
            Some(rec) => {
                if st.seen_imds_rebalances.get(&rec.instance_id) != Some(&rec.notice_time_unix_ms) {
                    st.seen_imds_rebalances
                        .insert(rec.instance_id.clone(), rec.notice_time_unix_ms);
                    events.push(CloudEvent::RebalanceRecommendation(rec));
                }
            }
            None if self.config.imds_endpoint.is_some() => {
                st.seen_imds_rebalances.remove(&local_id);
            }
            None => {}
        }

        for ev in &mut eb_http {
            enrich_event_worker_id(ev, &st.worker_map);
            if let CloudEvent::InstanceTerminated {
                ref instance_id, ..
            } = *ev
                && let Some(inst) = st.instances.get_mut(instance_id)
            {
                inst.state = InstanceState::Terminated;
            }
        }
        events.extend(eb_http);
        while let Some(ev) = st.pending_events.pop_front() {
            events.push(ev);
        }
        Ok(events)
    }

    fn confirm_terminated(
        &self,
        instance_id: &CloudInstanceId,
    ) -> Result<TerminationConfirmation, AutoscalerError> {
        let body = format!(
            "{{\"action\":\"DescribeInstances\",\"instanceIds\":[{}]}}",
            json_quote(instance_id.as_str())
        );
        let url = format!(
            "{}/ec2/describe-instances",
            self.config.ec2_endpoint.trim_end_matches('/')
        );
        let resp = self.transport.send(&HttpRequest {
            method: HttpMethod::Post,
            url,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.into_bytes(),
        })?;
        let now = (self.clock)();

        // Only treat EC2 `InvalidInstanceID.NotFound` in a parsed JSON body as confirmed
        // terminated (never blindly trust bare HTTP 404 from an unknown endpoint/proxy; B3).
        if matches!(resp.status, 200 | 400 | 404) {
            if let Ok(body_str) = resp.body_str()
                && let Ok(parsed) = parse_json(body_str)
            {
                if parsed.get_str("errorCode") == Some("InvalidInstanceID.NotFound") {
                    let mut st = self.lock_state()?;
                    if let Some(inst) = st.instances.get_mut(instance_id) {
                        inst.state = InstanceState::Terminated;
                    }
                    return Ok(TerminationConfirmation {
                        instance_id: instance_id.clone(),
                        confirmed_terminated: true,
                        state: InstanceState::Terminated,
                        checked_at_unix_ms: now,
                        reason: Some("InvalidInstanceID.NotFound".to_owned()),
                    });
                }
                if resp.status == 200 {
                    let items = parsed
                        .get("instances")
                        .and_then(JsonValue::as_array)
                        .ok_or_else(|| {
                            AutoscalerError::Parse(
                                "EC2 DescribeInstances response missing `instances`".to_owned(),
                            )
                        })?;
                    let Some(entry) = items
                        .iter()
                        .find(|item| item.get_str("instanceId") == Some(instance_id.as_str()))
                    else {
                        return Err(AutoscalerError::CloudDriver(format!(
                            "EC2 DescribeInstances response omitted instance `{}`",
                            instance_id.as_str()
                        )));
                    };

                    let state_str = entry.get_str("state").ok_or_else(|| {
                        AutoscalerError::Parse(
                            "EC2 DescribeInstances entry missing `state`".to_owned(),
                        )
                    })?;
                    let state = InstanceState::parse_ec2(state_str)?;
                    let reason = entry.get_str("reason").map(str::to_owned);
                    let confirmed_terminated = state == InstanceState::Terminated;

                    let mut st = self.lock_state()?;
                    if let Some(inst) = st.instances.get_mut(instance_id) {
                        inst.state = state;
                    }

                    return Ok(TerminationConfirmation {
                        instance_id: instance_id.clone(),
                        confirmed_terminated,
                        state,
                        checked_at_unix_ms: now,
                        reason,
                    });
                }
            } else if resp.status == 200 {
                return Err(AutoscalerError::Parse(
                    "EC2 DescribeInstances HTTP 200 response was not valid JSON".to_owned(),
                ));
            }
        }

        // Bare 404, non-NotFound 400, 5xx, throttling, or proxy errors NEVER claim terminated.
        Err(AutoscalerError::Transport(format!(
            "EC2 DescribeInstances failed with HTTP {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        )))
    }
}

fn enrich_event_worker_id(event: &mut CloudEvent, map: &BTreeMap<CloudInstanceId, WorkerId>) {
    match event {
        CloudEvent::ReclaimNotice(n) => {
            if n.worker_id.is_none() {
                n.worker_id = map.get(&n.instance_id).copied();
            }
        }
        CloudEvent::RebalanceRecommendation(r) => {
            if r.worker_id.is_none() {
                r.worker_id = map.get(&r.instance_id).copied();
            }
        }
        CloudEvent::InstanceTerminated {
            instance_id,
            worker_id,
            ..
        }
        | CloudEvent::InstanceStateChanged {
            instance_id,
            worker_id,
            ..
        } => {
            if worker_id.is_none() {
                *worker_id = map.get(instance_id).copied();
            }
        }
    }
}

pub(crate) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_aws_imds_and_eventbridge_payloads() {
        let imds_action = r#"{"action": "terminate", "time": "2026-11-29T03:05:00Z"}"#;
        let notice = parse_imds_spot_action(
            CloudInstanceId::new("i-0123456789abcdef0"),
            imds_action,
            1_795_921_380_000,
        )
        .unwrap();
        assert_eq!(notice.action, SpotAction::Terminate);
        assert_eq!(notice.source, NoticeSource::ImdsV2);
        assert_eq!(
            notice.deadline_unix_ms,
            parse_rfc3339_unix_ms("2026-11-29T03:05:00Z").unwrap()
        );

        let imds_rebalance = r#"{"noticeTime": "2026-11-29T03:00:00Z"}"#;
        let rec = parse_imds_rebalance(CloudInstanceId::new("i-0123456789abcdef0"), imds_rebalance)
            .unwrap();
        assert_eq!(rec.source, NoticeSource::ImdsV2);

        let eb_interrupt = r#"{
            "version": "0",
            "id": "1e5527d7-bb36-4607-3370-4164db56a40e",
            "detail-type": "EC2 Spot Instance Interruption Warning",
            "source": "aws.ec2",
            "account": "123456789012",
            "time": "2026-11-29T03:03:00Z",
            "region": "us-east-1",
            "resources": ["arn:aws:ec2:us-east-1:123456789012:instance/i-0abc123"],
            "detail": {
                "instance-id": "i-0abc123",
                "instance-action": "terminate"
            }
        }"#;
        let ev = parse_eventbridge_event(eb_interrupt, 1_795_921_380_000).unwrap();
        match ev {
            CloudEvent::ReclaimNotice(n) => {
                assert_eq!(n.instance_id.as_str(), "i-0abc123");
                assert_eq!(n.action, SpotAction::Terminate);
                assert_eq!(n.source, NoticeSource::EventBridge);
                assert_eq!(
                    n.deadline_unix_ms,
                    parse_rfc3339_unix_ms("2026-11-29T03:03:00Z").unwrap()
                        + AWS_SPOT_DEFAULT_NOTICE_MS
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parse_http_url_supports_query_without_slash_and_rejects_crlf() {
        let parsed = parse_http_url("http://127.0.0.1:8080?a=1&b=2").unwrap();
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8080);
        assert_eq!(parsed.path_and_query, "/?a=1&b=2");

        assert!(parse_http_url("http://127.0.0.1:8080/foo HTTP/1.1\r\nX-Injected: 1").is_err());
        assert!(validate_http_header_name("").is_err());
        assert!(validate_http_header_name("Bad:Name").is_err());
        assert!(validate_http_header_name("Bad Name").is_err());
        assert!(validate_http_header_value("ok\r\nInjected: 1").is_err());
    }

    #[test]
    fn static_driver_is_strictly_noop() {
        let driver = StaticDriver::new();
        let spec = ShapeClassSpec {
            id: 1,
            name: "static-arm64".to_owned(),
            arch: rvisor_protocol::HostArch::Arm64,
            requires_kvm: true,
            gpu: None,
            pool: CapacityPool::OnDemand,
            worker_cpu_millis: 4000,
            worker_memory_mib: 8192,
            default_notice_ms: 0,
            instance_type: "bare-metal".to_owned(),
            min_workers: 1,
            max_workers: 1,
        };
        assert!(driver.launch_instances(&spec, 3, None).unwrap().is_empty());
        assert!(
            driver
                .terminate_instances(&[CloudInstanceId::new("static-1")])
                .unwrap()
                .is_empty()
        );
        assert!(driver.poll_events().unwrap().is_empty());
        assert!(
            !driver
                .confirm_terminated(&CloudInstanceId::new("static-1"))
                .unwrap()
                .confirmed_terminated
        );
    }
}
