//! Function-pool discovery and [`PoolAutoscaler`] reconciliation.
//!
//! Fetches the control plane's internal function registry snapshot from
//! `GET /v1/internal/functions` on `rvisor-infra-api`, parses and validates every
//! function record, and reconciles the managed subset of pools in [`PoolAutoscaler`].
//!
//! # Fail-Safe Invariants
//!
//! - Any transport failure, timeout, non-`200` HTTP status, oversized response,
//!   malformed JSON, unknown `tier`/`runtime`, duplicate `(tenant_id, name, revision)`, or
//!   invalid [`PoolScalerConfig`] aborts the sync and leaves `PoolAutoscaler` and
//!   the client's managed-pool set completely untouched.
//! - Only pools created by this client (`fn:<tenant_id>:<name>:r<revision>`) are tracked and
//!   eligible for removal; unrelated service pools or manually registered pools in
//!   [`PoolAutoscaler`] are never modified or deleted.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobRuntime, JobTier, ShapeClassId, TenantId};

use crate::error::AutoscalerError;
use crate::pool_scaler::{PoolAutoscaler, PoolScalerConfig, PoolSpec};

/// Internal API path serving the active function registry snapshot.
pub const FUNCTIONS_DISCOVERY_PATH: &str = "/v1/internal/functions";

/// Default TCP connect timeout when contacting `rvisor-infra-api`.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-request read/write I/O timeout when contacting `rvisor-infra-api`.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Default upper bound on accepted HTTP response body size (4 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted HTTP response header block size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Maximum JSON nesting depth accepted by the function-snapshot parser.
const MAX_JSON_DEPTH: usize = 32;

/// Maximum length of the response-body preview included in `UnexpectedStatus` errors.
const ERROR_BODY_PREVIEW_BYTES: usize = 256;

/// Deterministically derive the [`PoolAutoscaler`] pool ID for one revision of a function.
///
/// `tenant_id` and `revision` format as ASCII decimal digits and function names are
/// restricted to `[a-z0-9-]`, so none contains `:` and the mapping
/// `(tenant_id, name, revision) -> "fn:{tenant_id}:{name}:r{revision}"` is injective and
/// disjoint from service pool identifiers.
pub fn function_pool_id(tenant_id: TenantId, name: &str, revision: u64) -> String {
    format!("fn:{tenant_id}:{name}:r{revision}")
}

/// Configuration for [`FunctionDiscoveryClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionDiscoveryConfig {
    /// Socket address of `rvisor-infra-api`.
    pub api_addr: SocketAddr,
    /// Optional bearer token sent in `Authorization: Bearer <token>`.
    pub admin_token: Option<String>,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// Socket read/write timeout and overall response deadline.
    pub io_timeout: Duration,
    /// Maximum HTTP response body size in bytes.
    pub max_response_bytes: usize,
}

impl FunctionDiscoveryConfig {
    /// Construct a configuration with default timeouts and the 4 MiB body limit.
    pub fn new(api_addr: SocketAddr) -> Self {
        Self {
            api_addr,
            admin_token: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    /// Validate configuration invariants before making any network call.
    pub fn validate(&self) -> Result<(), FunctionDiscoveryError> {
        if self.connect_timeout.is_zero() {
            return Err(FunctionDiscoveryError::InvalidConfig(
                "connect_timeout must be > 0".to_owned(),
            ));
        }
        if self.io_timeout.is_zero() {
            return Err(FunctionDiscoveryError::InvalidConfig(
                "io_timeout must be > 0".to_owned(),
            ));
        }
        if self.max_response_bytes == 0 {
            return Err(FunctionDiscoveryError::InvalidConfig(
                "max_response_bytes must be > 0".to_owned(),
            ));
        }
        if let Some(token) = &self.admin_token {
            if token.is_empty() {
                return Err(FunctionDiscoveryError::InvalidConfig(
                    "admin_token must not be empty when set".to_owned(),
                ));
            }
            if token
                .bytes()
                .any(|b| b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f)
            {
                return Err(FunctionDiscoveryError::InvalidConfig(
                    "admin_token must not contain CR, LF, or control characters".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Errors produced while configuring, fetching, parsing, or reconciling function pools.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionDiscoveryError {
    /// Invalid client configuration (such as CR/LF in `admin_token` or zero timeouts).
    InvalidConfig(String),
    /// TCP connection, write, read, or deadline failure.
    Transport(String),
    /// Malformed HTTP/1.1 framing, status line, headers, or chunked body.
    HttpProtocol(String),
    /// Non-`200` HTTP response from `rvisor-infra-api`.
    UnexpectedStatus { status: u16, body_preview: String },
    /// Response body exceeded `max_response_bytes`.
    ResponseTooLarge { limit: usize },
    /// Invalid UTF-8, malformed JSON, unknown enum discriminant, or duplicate function.
    Parse(String),
    /// A discovered function's scaling parameters failed [`PoolScalerConfig::validate`].
    InvalidPoolConfig { pool_id: String, message: String },
}

impl fmt::Display for FunctionDiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid function discovery config: {msg}"),
            Self::Transport(msg) => write!(f, "function discovery transport error: {msg}"),
            Self::HttpProtocol(msg) => write!(f, "function discovery HTTP protocol error: {msg}"),
            Self::UnexpectedStatus {
                status,
                body_preview,
            } => {
                if body_preview.is_empty() {
                    write!(f, "unexpected HTTP status {status} from function discovery")
                } else {
                    write!(
                        f,
                        "unexpected HTTP status {status} from function discovery: {body_preview}"
                    )
                }
            }
            Self::ResponseTooLarge { limit } => {
                write!(
                    f,
                    "function discovery response exceeded limit of {limit} bytes"
                )
            }
            Self::Parse(msg) => write!(f, "function discovery parse error: {msg}"),
            Self::InvalidPoolConfig { pool_id, message } => {
                write!(f, "invalid pool config for `{pool_id}`: {message}")
            }
        }
    }
}

impl std::error::Error for FunctionDiscoveryError {}

impl From<FunctionDiscoveryError> for AutoscalerError {
    fn from(err: FunctionDiscoveryError) -> Self {
        match err {
            FunctionDiscoveryError::InvalidConfig(msg) => AutoscalerError::InvalidInput(msg),
            FunctionDiscoveryError::InvalidPoolConfig { pool_id, message } => {
                AutoscalerError::InvalidInput(format!(
                    "invalid pool config for `{pool_id}`: {message}"
                ))
            }
            FunctionDiscoveryError::Transport(msg) | FunctionDiscoveryError::HttpProtocol(msg) => {
                AutoscalerError::Transport(msg)
            }
            FunctionDiscoveryError::UnexpectedStatus {
                status,
                body_preview,
            } => AutoscalerError::Transport(format!(
                "function discovery returned HTTP {status}: {body_preview}"
            )),
            FunctionDiscoveryError::ResponseTooLarge { limit } => AutoscalerError::Transport(
                format!("function discovery response exceeded {limit} bytes"),
            ),
            FunctionDiscoveryError::Parse(msg) => AutoscalerError::Parse(msg),
        }
    }
}

/// One function record returned by `GET /v1/internal/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredFunction {
    pub name: String,
    pub tenant_id: TenantId,
    pub revision: u64,
    pub current: bool,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub queue_object_id: u64,
    pub shape_class: ShapeClassId,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub target_concurrency: u32,
    pub max_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub buffer_replicas: u32,
    pub scaleup_window_ms: u64,
    pub scaledown_window_ms: u64,
    pub stale_after_ms: u64,
    pub queue_age_target_ms: Option<u64>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl DiscoveredFunction {
    /// Deterministic [`PoolAutoscaler`] pool identifier for this function revision.
    pub fn pool_id(&self) -> String {
        function_pool_id(self.tenant_id, &self.name, self.revision)
    }

    /// Build the [`PoolScalerConfig`] corresponding to this function's scaling parameters.
    pub fn to_pool_scaler_config(&self) -> PoolScalerConfig {
        PoolScalerConfig {
            target_concurrency: self.target_concurrency,
            min_replicas: self.min_replicas,
            max_replicas: self.max_replicas,
            buffer_replicas: self.buffer_replicas,
            scaleup_window: Duration::from_millis(self.scaleup_window_ms),
            scaledown_window: Duration::from_millis(self.scaledown_window_ms),
            stale_after: Duration::from_millis(self.stale_after_ms),
            queue_age_target: self.queue_age_target_ms.map(Duration::from_millis),
        }
    }

    /// Build the [`PoolSpec`] used by [`PoolAutoscaler::upsert_pool`].
    pub fn to_pool_spec(&self) -> PoolSpec {
        PoolSpec {
            config: self.to_pool_scaler_config(),
            shape_class: self.shape_class,
            replica_cpu_millis: self.cpu_millis,
            replica_memory_mib: self.memory_mib,
        }
    }
}

/// Queue polling binding derived from a managed discovered function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueBinding {
    pub pool_id: String,
    pub queue_object_id: u64,
    pub function: DiscoveredFunction,
}

/// Summary of one successful [`FunctionDiscoveryClient::reconcile`] pass.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionSyncReport {
    /// Total functions returned in the snapshot.
    pub discovered: usize,
    /// Managed function pools newly inserted into [`PoolAutoscaler`].
    pub added: usize,
    /// Existing managed function pools whose definition changed and was updated in place.
    pub updated: usize,
    /// Existing managed function pools whose definition was identical to the previous sync.
    pub unchanged: usize,
    /// Previously managed function pools removed because they disappeared from the snapshot.
    pub removed: usize,
}

/// Client that polls `GET /v1/internal/functions` and reconciles [`PoolAutoscaler`].
#[derive(Clone, Debug)]
pub struct FunctionDiscoveryClient {
    config: FunctionDiscoveryConfig,
    managed_pools: BTreeMap<String, DiscoveredFunction>,
}

impl FunctionDiscoveryClient {
    /// Create a new discovery client after validating `config`.
    pub fn new(config: FunctionDiscoveryConfig) -> Result<Self, FunctionDiscoveryError> {
        config.validate()?;
        Ok(Self {
            config,
            managed_pools: BTreeMap::new(),
        })
    }

    /// Create a client used solely for in-memory [`Self::reconcile_snapshot`] tracking.
    pub(crate) fn new_reconciler() -> Self {
        Self {
            config: FunctionDiscoveryConfig::new(SocketAddr::from(([127, 0, 0, 1], 1))),
            managed_pools: BTreeMap::new(),
        }
    }

    /// Return the client configuration.
    pub fn config(&self) -> &FunctionDiscoveryConfig {
        &self.config
    }

    /// Currently managed function pools keyed by deterministic `pool_id`.
    pub fn managed_functions(&self) -> &BTreeMap<String, DiscoveredFunction> {
        &self.managed_pools
    }

    /// Queue bindings (`pool_id -> QueueBinding`) for all currently managed functions,
    /// ready to feed a queue signal poller.
    pub fn queue_bindings(&self) -> BTreeMap<String, QueueBinding> {
        self.managed_pools
            .iter()
            .map(|(pool_id, func)| {
                (
                    pool_id.clone(),
                    QueueBinding {
                        pool_id: pool_id.clone(),
                        queue_object_id: func.queue_object_id,
                        function: func.clone(),
                    },
                )
            })
            .collect()
    }

    /// Fetch and parse a fresh snapshot from `GET /v1/internal/functions`.
    pub fn fetch(&self) -> Result<Vec<DiscoveredFunction>, FunctionDiscoveryError> {
        self.config.validate()?;
        let body = http_get_functions(&self.config)?;
        parse_functions_snapshot(&body)
    }

    /// Fetch the latest function snapshot and reconcile managed pools in `autoscaler`.
    ///
    /// Fail-safe and atomic: if fetching, parsing, or validating any pool config fails,
    /// returns `Err` without modifying `autoscaler` or this client's managed pool set.
    /// Never removes or modifies pools in `autoscaler` that are not managed by this client.
    pub fn reconcile(
        &mut self,
        autoscaler: &mut PoolAutoscaler,
    ) -> Result<FunctionSyncReport, FunctionDiscoveryError> {
        let functions = self.fetch()?;
        self.reconcile_snapshot(functions, autoscaler)
    }

    /// Reconcile an already-fetched function snapshot into `autoscaler`.
    ///
    /// Fail-safe and atomic: if validating any pool config fails or `functions` contains a
    /// duplicate `(tenant_id, name, revision)`, returns `Err` without modifying `autoscaler` or
    /// this client's managed pool set.
    pub fn reconcile_snapshot(
        &mut self,
        functions: Vec<DiscoveredFunction>,
        autoscaler: &mut PoolAutoscaler,
    ) -> Result<FunctionSyncReport, FunctionDiscoveryError> {
        // Validate every PoolSpec before mutating `autoscaler` or `self.managed_pools`
        // so a corrupt/invalid record never causes a partial update or pool wipe.
        let mut next_entries = Vec::with_capacity(functions.len());
        let mut seen_pool_ids = BTreeSet::new();
        for func in functions {
            let pool_id = func.pool_id();
            if !seen_pool_ids.insert(pool_id.clone()) {
                return Err(FunctionDiscoveryError::Parse(format!(
                    "duplicate pool_id `{pool_id}` in snapshot"
                )));
            }
            let spec = func.to_pool_spec();
            if let Err(err) = spec.config.validate() {
                return Err(FunctionDiscoveryError::InvalidPoolConfig {
                    pool_id,
                    message: err.to_string(),
                });
            }
            next_entries.push((pool_id, func, spec));
        }

        let mut report = FunctionSyncReport {
            discovered: next_entries.len(),
            ..FunctionSyncReport::default()
        };
        let mut next_managed = BTreeMap::new();

        for (pool_id, func, spec) in next_entries {
            match self.managed_pools.get(&pool_id) {
                None => {
                    autoscaler.upsert_pool(pool_id.clone(), spec).map_err(|e| {
                        FunctionDiscoveryError::InvalidPoolConfig {
                            pool_id: pool_id.clone(),
                            message: e.to_string(),
                        }
                    })?;
                    report.added += 1;
                }
                Some(prev) if prev == &func => {
                    // Definition is unchanged; still ensure the pool spec is present in place
                    // without disturbing any accumulated PoolScaler history.
                    autoscaler.upsert_pool(pool_id.clone(), spec).map_err(|e| {
                        FunctionDiscoveryError::InvalidPoolConfig {
                            pool_id: pool_id.clone(),
                            message: e.to_string(),
                        }
                    })?;
                    report.unchanged += 1;
                }
                Some(_) => {
                    autoscaler.upsert_pool(pool_id.clone(), spec).map_err(|e| {
                        FunctionDiscoveryError::InvalidPoolConfig {
                            pool_id: pool_id.clone(),
                            message: e.to_string(),
                        }
                    })?;
                    report.updated += 1;
                }
            }
            next_managed.insert(pool_id, func);
        }

        // Remove ONLY previously managed function pools absent from the new snapshot.
        for old_pool_id in self.managed_pools.keys() {
            if !next_managed.contains_key(old_pool_id) {
                autoscaler.remove_pool(old_pool_id);
                report.removed += 1;
            }
        }

        self.managed_pools = next_managed;
        Ok(report)
    }
}

/// Raw HTTP/1.1 response returned by [`http_request`].
pub(crate) struct RawHttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

/// Truncate and trim an HTTP error body for logging and error messages.
pub(crate) fn error_body_preview(body: &[u8]) -> String {
    let preview_len = body.len().min(ERROR_BODY_PREVIEW_BYTES);
    String::from_utf8_lossy(&body[..preview_len])
        .trim()
        .to_owned()
}

/// Perform a bounded HTTP/1.1 `GET /v1/internal/functions` request.
fn http_get_functions(config: &FunctionDiscoveryConfig) -> Result<Vec<u8>, FunctionDiscoveryError> {
    let resp = http_request(
        config,
        "GET",
        FUNCTIONS_DISCOVERY_PATH,
        None,
        config.io_timeout,
    )?;
    if resp.status != 200 {
        return Err(FunctionDiscoveryError::UnexpectedStatus {
            status: resp.status,
            body_preview: error_body_preview(&resp.body),
        });
    }
    Ok(resp.body)
}

/// Perform a bounded HTTP/1.1 request against `config.api_addr` with an overall deadline.
pub(crate) fn http_request(
    config: &FunctionDiscoveryConfig,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<RawHttpResponse, FunctionDiscoveryError> {
    if timeout.is_zero() {
        return Err(FunctionDiscoveryError::InvalidConfig(
            "request timeout must be > 0".to_owned(),
        ));
    }
    let deadline = Instant::now() + timeout;
    let connect_timeout = config.connect_timeout.min(timeout);
    let mut stream =
        TcpStream::connect_timeout(&config.api_addr, connect_timeout).map_err(|err| {
            FunctionDiscoveryError::Transport(format!(
                "connect to {} failed: {err}",
                config.api_addr
            ))
        })?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(FunctionDiscoveryError::Transport(
            "HTTP request timed out before write".to_owned(),
        ));
    }
    stream.set_read_timeout(Some(remaining)).map_err(|err| {
        FunctionDiscoveryError::Transport(format!("set_read_timeout failed: {err}"))
    })?;
    stream.set_write_timeout(Some(remaining)).map_err(|err| {
        FunctionDiscoveryError::Transport(format!("set_write_timeout failed: {err}"))
    })?;

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
        config.api_addr
    );
    if let Some(token) = &config.admin_token {
        req.push_str("Authorization: Bearer ");
        req.push_str(token);
        req.push_str("\r\n");
    }
    if let Some(payload) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|err| FunctionDiscoveryError::Transport(format!("write request failed: {err}")))?;
    if let Some(payload) = body {
        stream.write_all(payload).map_err(|err| {
            FunctionDiscoveryError::Transport(format!("write body failed: {err}"))
        })?;
    }
    stream
        .flush()
        .map_err(|err| FunctionDiscoveryError::Transport(format!("flush request failed: {err}")))?;

    let mut reader = DeadlineReader::new(stream, deadline);

    // 1. Read HTTP response header block up to `\r\n\r\n`.
    let mut raw = Vec::with_capacity(1024);
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err(FunctionDiscoveryError::HttpProtocol(format!(
                "response headers exceeded {MAX_HEADER_BYTES} bytes"
            )));
        }
        let remaining_header_budget = MAX_HEADER_BYTES - raw.len();
        let mut chunk = [0u8; 4096];
        let to_read = chunk.len().min(remaining_header_budget);
        let n = reader.read_chunk(&mut chunk[..to_read])?;
        if n == 0 {
            return Err(FunctionDiscoveryError::Transport(
                "connection closed before complete HTTP headers".to_owned(),
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &raw[..header_end];
    let leftover = &raw[header_end + 4..];

    let headers = parse_response_headers(header_bytes)?;

    // 2. Read response body according to framing mode, enforcing `max_response_bytes`.
    let body = match headers.framing {
        BodyFraming::Chunked => {
            read_chunked_body(&mut reader, leftover, config.max_response_bytes)?
        }
        BodyFraming::ContentLength(len) => {
            if len > config.max_response_bytes {
                return Err(FunctionDiscoveryError::ResponseTooLarge {
                    limit: config.max_response_bytes,
                });
            }
            read_exact_body(&mut reader, leftover, len)?
        }
        BodyFraming::CloseDelimited => {
            read_close_delimited_body(&mut reader, leftover, config.max_response_bytes)?
        }
    };

    Ok(RawHttpResponse {
        status: headers.status,
        body,
    })
}

struct DeadlineReader {
    stream: TcpStream,
    deadline: Instant,
}

impl DeadlineReader {
    fn new(stream: TcpStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, FunctionDiscoveryError> {
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(FunctionDiscoveryError::Transport(
                    "HTTP response read timed out".to_owned(),
                ));
            }
            let remaining = self.deadline.saturating_duration_since(now);
            let _ = self.stream.set_read_timeout(Some(remaining));
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(FunctionDiscoveryError::Transport(format!(
                        "read response failed: {err}"
                    )));
                }
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BodyFraming {
    ContentLength(usize),
    Chunked,
    CloseDelimited,
}

struct ParsedResponseHeaders {
    status: u16,
    framing: BodyFraming,
}

fn find_crlf_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|w| w == b"\r\n")
}

fn parse_response_headers(
    header_bytes: &[u8],
) -> Result<ParsedResponseHeaders, FunctionDiscoveryError> {
    let header_str = std::str::from_utf8(header_bytes).map_err(|_| {
        FunctionDiscoveryError::HttpProtocol("HTTP response headers are not valid UTF-8".to_owned())
    })?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        FunctionDiscoveryError::HttpProtocol("missing HTTP status line".to_owned())
    })?;

    let status = parse_status_line(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut transfer_encoding_chunked = false;
    let mut saw_transfer_encoding = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(FunctionDiscoveryError::HttpProtocol(format!(
                "malformed HTTP header line `{line}`"
            )));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(FunctionDiscoveryError::HttpProtocol(format!(
                    "invalid Content-Length header `{value}`"
                )));
            }
            let parsed = value.parse::<usize>().map_err(|_| {
                FunctionDiscoveryError::HttpProtocol(format!(
                    "invalid Content-Length header `{value}`"
                ))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "conflicting Content-Length headers".to_owned(),
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if saw_transfer_encoding {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "duplicate Transfer-Encoding header".to_owned(),
                ));
            }
            saw_transfer_encoding = true;
            if value.is_empty() {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "empty Transfer-Encoding header".to_owned(),
                ));
            }
            if value.eq_ignore_ascii_case("chunked") {
                transfer_encoding_chunked = true;
            } else {
                return Err(FunctionDiscoveryError::HttpProtocol(format!(
                    "unsupported Transfer-Encoding `{value}`"
                )));
            }
        }
    }

    if saw_transfer_encoding && content_length.is_some() {
        return Err(FunctionDiscoveryError::HttpProtocol(
            "response contains both Transfer-Encoding and Content-Length".to_owned(),
        ));
    }

    let framing = if transfer_encoding_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::CloseDelimited
    };

    Ok(ParsedResponseHeaders { status, framing })
}

fn parse_status_line(line: &str) -> Result<u16, FunctionDiscoveryError> {
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().ok_or_else(|| {
        FunctionDiscoveryError::HttpProtocol(format!("malformed HTTP status line `{line}`"))
    })?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(FunctionDiscoveryError::HttpProtocol(format!(
            "unsupported HTTP version `{version}`"
        )));
    }
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FunctionDiscoveryError::HttpProtocol(format!(
            "invalid HTTP status code `{code_str}`"
        )));
    }
    code_str.parse::<u16>().map_err(|_| {
        FunctionDiscoveryError::HttpProtocol(format!("invalid HTTP status code `{code_str}`"))
    })
}

fn read_exact_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    len: usize,
) -> Result<Vec<u8>, FunctionDiscoveryError> {
    if leftover.len() > len {
        return Ok(leftover[..len].to_vec());
    }
    let mut body = Vec::with_capacity(len);
    body.extend_from_slice(leftover);
    let mut buf = [0u8; 8192];
    while body.len() < len {
        let need = (len - body.len()).min(buf.len());
        let n = reader.read_chunk(&mut buf[..need])?;
        if n == 0 {
            return Err(FunctionDiscoveryError::HttpProtocol(format!(
                "truncated HTTP body: expected {len} bytes, got {}",
                body.len()
            )));
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(body)
}

fn read_close_delimited_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, FunctionDiscoveryError> {
    if leftover.len() > max_bytes {
        return Err(FunctionDiscoveryError::ResponseTooLarge { limit: max_bytes });
    }
    let mut body = Vec::with_capacity(leftover.len().min(max_bytes));
    body.extend_from_slice(leftover);
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read_chunk(&mut buf)?;
        if n == 0 {
            return Ok(body);
        }
        if body.len().saturating_add(n) > max_bytes {
            return Err(FunctionDiscoveryError::ResponseTooLarge { limit: max_bytes });
        }
        body.extend_from_slice(&buf[..n]);
    }
}

fn read_chunked_body(
    reader: &mut DeadlineReader,
    leftover: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, FunctionDiscoveryError> {
    const MAX_CHUNK_LINE_BYTES: usize = 4096;
    let mut buf = leftover.to_vec();
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];

    loop {
        // Read chunk-size line terminated by CRLF.
        let line_end = loop {
            if let Some(pos) = find_crlf(&buf) {
                break pos;
            }
            if buf.len() > MAX_CHUNK_LINE_BYTES {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "chunk size line too long".to_owned(),
                ));
            }
            let n = reader.read_chunk(&mut scratch)?;
            if n == 0 {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "unexpected EOF while reading chunk size".to_owned(),
                ));
            }
            buf.extend_from_slice(&scratch[..n]);
        };

        let size_line = std::str::from_utf8(&buf[..line_end]).map_err(|_| {
            FunctionDiscoveryError::HttpProtocol("chunk size line is not valid UTF-8".to_owned())
        })?;
        // Strip optional chunk extensions (`;...`).
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FunctionDiscoveryError::HttpProtocol(format!(
                "invalid chunk size `{size_line}`"
            )));
        }
        let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
            FunctionDiscoveryError::HttpProtocol(format!("chunk size overflow `{size_hex}`"))
        })?;
        buf.drain(..line_end + 2);

        if chunk_size == 0 {
            // Consume trailing headers until empty CRLF line, enforcing a cumulative
            // byte cap across all trailer lines.
            let mut total_trailer_bytes: usize = 0;
            loop {
                let trailer_end = loop {
                    if let Some(pos) = find_crlf(&buf) {
                        break pos;
                    }
                    if total_trailer_bytes.saturating_add(buf.len()) > MAX_HEADER_BYTES {
                        return Err(FunctionDiscoveryError::HttpProtocol(
                            "chunked trailers exceeded limit".to_owned(),
                        ));
                    }
                    let n = reader.read_chunk(&mut scratch)?;
                    if n == 0 {
                        return Err(FunctionDiscoveryError::HttpProtocol(
                            "unexpected EOF in chunked trailers".to_owned(),
                        ));
                    }
                    buf.extend_from_slice(&scratch[..n]);
                };
                total_trailer_bytes = total_trailer_bytes.saturating_add(trailer_end + 2);
                if total_trailer_bytes > MAX_HEADER_BYTES {
                    return Err(FunctionDiscoveryError::HttpProtocol(
                        "chunked trailers exceeded limit".to_owned(),
                    ));
                }
                buf.drain(..trailer_end + 2);
                if trailer_end == 0 {
                    return Ok(out);
                }
            }
        }

        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err(FunctionDiscoveryError::ResponseTooLarge { limit: max_bytes });
        }

        let need_total = chunk_size.checked_add(2).ok_or_else(|| {
            FunctionDiscoveryError::HttpProtocol("chunk size overflow".to_owned())
        })?;
        while buf.len() < need_total {
            let n = reader.read_chunk(&mut scratch)?;
            if n == 0 {
                return Err(FunctionDiscoveryError::HttpProtocol(
                    "unexpected EOF inside chunk payload".to_owned(),
                ));
            }
            buf.extend_from_slice(&scratch[..n]);
        }

        if &buf[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err(FunctionDiscoveryError::HttpProtocol(
                "missing CRLF terminator after chunk payload".to_owned(),
            ));
        }

        out.extend_from_slice(&buf[..chunk_size]);
        buf.drain(..need_total);
    }
}

/// Parse the JSON body of `GET /v1/internal/functions` into validated [`DiscoveredFunction`]s.
///
/// Uses an exact-integer JSON parser so full 64-bit identifiers (`tenant_id`,
/// `queue_object_id`, timestamps) never lose precision through `f64`.
pub fn parse_functions_snapshot(
    body: &[u8],
) -> Result<Vec<DiscoveredFunction>, FunctionDiscoveryError> {
    let text = std::str::from_utf8(body).map_err(|err| {
        FunctionDiscoveryError::Parse(format!("response is not valid UTF-8: {err}"))
    })?;
    let root = parse_exact_json(text)?;
    let root_obj = root.as_object().ok_or_else(|| {
        FunctionDiscoveryError::Parse("top-level JSON value must be an object".to_owned())
    })?;
    let functions_val = root_obj.get("functions").ok_or_else(|| {
        FunctionDiscoveryError::Parse("missing required top-level `functions` field".to_owned())
    })?;
    let functions_arr = functions_val.as_array().ok_or_else(|| {
        FunctionDiscoveryError::Parse("`functions` field must be a JSON array".to_owned())
    })?;

    let mut out = Vec::with_capacity(functions_arr.len());
    let mut seen_pool_ids: BTreeSet<String> = BTreeSet::new();

    for (idx, item) in functions_arr.iter().enumerate() {
        let func = parse_discovered_function(item, idx)?;
        let pool_id = func.pool_id();
        if !seen_pool_ids.insert(pool_id.clone()) {
            return Err(FunctionDiscoveryError::Parse(format!(
                "duplicate pool_id `{pool_id}` in snapshot"
            )));
        }
        out.push(func);
    }

    Ok(out)
}

fn parse_discovered_function(
    value: &ExactJson,
    index: usize,
) -> Result<DiscoveredFunction, FunctionDiscoveryError> {
    let obj = value.as_object().ok_or_else(|| {
        FunctionDiscoveryError::Parse(format!("functions[{index}] must be a JSON object"))
    })?;

    let name = req_string(obj, "name", index)?;
    if name.is_empty() {
        return Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].name must not be empty"
        )));
    }
    let tenant_id = req_u64(obj, "tenant_id", index)?;
    let revision = req_u64(obj, "revision", index)?;
    if revision == 0 {
        return Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].revision must be >= 1"
        )));
    }
    let current = req_bool(obj, "current", index)?;
    let image = opt_string(obj, "image", index)?;
    let spec_digest = opt_string(obj, "spec_digest", index)?;
    if let Some(digest) = &spec_digest
        && digest.trim().is_empty()
    {
        return Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].spec_digest must not be empty or whitespace-only"
        )));
    }

    let queue_object_id = req_u64(obj, "queue_object_id", index)?;
    let shape_class = req_u32(obj, "shape_class", index)?;
    let cpu_millis = req_u32(obj, "cpu_millis", index)?;
    let memory_mib = req_u32(obj, "memory_mib", index)?;

    let tier_str = req_string(obj, "tier", index)?;
    let tier = parse_job_tier(&tier_str, index)?;

    let runtime_str = req_string(obj, "runtime", index)?;
    let runtime = parse_job_runtime(&runtime_str, index)?;

    let target_concurrency = req_u32(obj, "target_concurrency", index)?;
    let max_concurrency = req_u32(obj, "max_concurrency", index)?;
    if max_concurrency < target_concurrency {
        return Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].max_concurrency ({max_concurrency}) must be >= target_concurrency ({target_concurrency})"
        )));
    }
    let min_replicas = req_u32(obj, "min_replicas", index)?;
    let max_replicas = req_u32(obj, "max_replicas", index)?;
    let buffer_replicas = req_u32(obj, "buffer_replicas", index)?;
    let scaleup_window_ms = req_u64(obj, "scaleup_window_ms", index)?;
    let scaledown_window_ms = req_u64(obj, "scaledown_window_ms", index)?;
    let stale_after_ms = req_u64(obj, "stale_after_ms", index)?;
    let queue_age_target_ms = opt_u64(obj, "queue_age_target_ms", index)?;
    let created_at_unix_ms = req_u64(obj, "created_at_unix_ms", index)?;
    let updated_at_unix_ms = req_u64(obj, "updated_at_unix_ms", index)?;

    Ok(DiscoveredFunction {
        name,
        tenant_id,
        revision,
        current,
        image,
        spec_digest,
        queue_object_id,
        shape_class,
        cpu_millis,
        memory_mib,
        tier,
        runtime,
        target_concurrency,
        max_concurrency,
        min_replicas,
        max_replicas,
        buffer_replicas,
        scaleup_window_ms,
        scaledown_window_ms,
        stale_after_ms,
        queue_age_target_ms,
        created_at_unix_ms,
        updated_at_unix_ms,
    })
}

fn parse_job_tier(raw: &str, index: usize) -> Result<JobTier, FunctionDiscoveryError> {
    match raw {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].tier has unknown value `{other}`"
        ))),
    }
}

fn parse_job_runtime(raw: &str, index: usize) -> Result<JobRuntime, FunctionDiscoveryError> {
    match raw {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        other => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].runtime has unknown value `{other}`"
        ))),
    }
}

fn req_string(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<String, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(ExactJson::String(s)) => Ok(s.clone()),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a string"
        ))),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn opt_string(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<Option<String>, FunctionDiscoveryError> {
    match obj.get(field) {
        None | Some(ExactJson::Null) => Ok(None),
        Some(ExactJson::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a string or null"
        ))),
    }
}

fn req_u64(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<u64, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(ExactJson::Number(raw)) => raw.parse::<u64>().map_err(|_| {
            FunctionDiscoveryError::Parse(format!(
                "functions[{index}].{field} must be a valid u64 integer, got `{raw}`"
            ))
        }),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a u64 integer"
        ))),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn opt_u64(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<Option<u64>, FunctionDiscoveryError> {
    match obj.get(field) {
        None | Some(ExactJson::Null) => Ok(None),
        Some(ExactJson::Number(raw)) => raw.parse::<u64>().map(Some).map_err(|_| {
            FunctionDiscoveryError::Parse(format!(
                "functions[{index}].{field} must be a valid u64 integer or null, got `{raw}`"
            ))
        }),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a u64 integer or null"
        ))),
    }
}

fn req_bool(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<bool, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(ExactJson::Bool(b)) => Ok(*b),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a boolean"
        ))),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn req_u32(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    index: usize,
) -> Result<u32, FunctionDiscoveryError> {
    let val = req_u64(obj, field, index)?;
    u32::try_from(val).map_err(|_| {
        FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} value {val} exceeds u32::MAX"
        ))
    })
}

/// Minimal RFC 8259 JSON AST that keeps raw number lexemes for exact 64-bit integer parsing.
#[derive(Debug)]
pub(crate) enum ExactJson {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<ExactJson>),
    Object(BTreeMap<String, ExactJson>),
}

impl ExactJson {
    pub(crate) fn as_object(&self) -> Option<&BTreeMap<String, ExactJson>> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[ExactJson]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

pub(crate) fn parse_exact_json(input: &str) -> Result<ExactJson, FunctionDiscoveryError> {
    let mut parser = ExactJsonParser {
        src: input,
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(FunctionDiscoveryError::Parse(format!(
            "unexpected trailing JSON bytes at offset {}",
            parser.pos
        )));
    }
    Ok(value)
}

struct ExactJsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ExactJsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<ExactJson, FunctionDiscoveryError> {
        if depth > MAX_JSON_DEPTH {
            return Err(FunctionDiscoveryError::Parse(
                "JSON nesting depth limit exceeded".to_owned(),
            ));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(FunctionDiscoveryError::Parse(
                "unexpected end of JSON input".to_owned(),
            ));
        };
        match b {
            b'n' => self.parse_literal(b"null", ExactJson::Null),
            b't' => self.parse_literal(b"true", ExactJson::Bool(true)),
            b'f' => self.parse_literal(b"false", ExactJson::Bool(false)),
            b'"' => self.parse_string().map(ExactJson::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(FunctionDiscoveryError::Parse(format!(
                "unexpected JSON byte 0x{other:02x} at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_literal(
        &mut self,
        lit: &[u8],
        val: ExactJson,
    ) -> Result<ExactJson, FunctionDiscoveryError> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(FunctionDiscoveryError::Parse(format!(
                "invalid JSON literal at offset {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String, FunctionDiscoveryError> {
        if self.peek() != Some(b'"') {
            return Err(FunctionDiscoveryError::Parse(format!(
                "expected '\"' at offset {}",
                self.pos
            )));
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let run_start = self.pos;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > run_start {
                out.push_str(&self.src[run_start..self.pos]);
            }

            let Some(b) = self.peek() else {
                return Err(FunctionDiscoveryError::Parse(
                    "unterminated JSON string".to_owned(),
                ));
            };
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(FunctionDiscoveryError::Parse(
                            "unterminated JSON string escape".to_owned(),
                        ));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(FunctionDiscoveryError::Parse(
                                        "missing low surrogate in JSON string".to_owned(),
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(FunctionDiscoveryError::Parse(
                                        "invalid low surrogate in JSON string".to_owned(),
                                    ));
                                }
                                let scalar = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                let ch = char::from_u32(scalar).ok_or_else(|| {
                                    FunctionDiscoveryError::Parse(
                                        "invalid Unicode scalar in JSON string".to_owned(),
                                    )
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(FunctionDiscoveryError::Parse(
                                    "unexpected lone low surrogate in JSON string".to_owned(),
                                ));
                            } else {
                                let ch = char::from_u32(code as u32).ok_or_else(|| {
                                    FunctionDiscoveryError::Parse(
                                        "invalid Unicode escape in JSON string".to_owned(),
                                    )
                                })?;
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(FunctionDiscoveryError::Parse(format!(
                                "invalid JSON escape '\\{}' at offset {}",
                                other as char, self.pos
                            )));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(FunctionDiscoveryError::Parse(format!(
                        "unescaped control character in JSON string at offset {}",
                        self.pos
                    )));
                }
                _ => unreachable!("bulk run stops only on '\"', '\\\\', or 0x00..=0x1F"),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, FunctionDiscoveryError> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or_else(|| {
            FunctionDiscoveryError::Parse("truncated \\uXXXX escape in JSON string".to_owned())
        })?;
        self.pos += 4;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return Err(FunctionDiscoveryError::Parse(
                "invalid hex digits in \\uXXXX escape".to_owned(),
            ));
        }
        let mut val = 0u16;
        for &b in slice {
            let nibble = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a') + 10,
                b'A'..=b'F' => u16::from(b - b'A') + 10,
                _ => unreachable!("verified ascii hexdigit"),
            };
            val = (val << 4) | nibble;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<ExactJson, FunctionDiscoveryError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(FunctionDiscoveryError::Parse(format!(
                    "invalid JSON number at offset {start}"
                )));
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(FunctionDiscoveryError::Parse(format!(
                    "missing fractional digits in JSON number at offset {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(FunctionDiscoveryError::Parse(format!(
                    "missing exponent digits in JSON number at offset {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(ExactJson::Number(self.src[start..self.pos].to_owned()))
    }

    fn parse_array(&mut self, depth: usize) -> Result<ExactJson, FunctionDiscoveryError> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(ExactJson::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(ExactJson::Array(items));
                }
                _ => {
                    return Err(FunctionDiscoveryError::Parse(format!(
                        "expected ',' or ']' in JSON array at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<ExactJson, FunctionDiscoveryError> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(ExactJson::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(FunctionDiscoveryError::Parse(format!(
                    "expected ':' after JSON object key at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(ExactJson::Object(map));
                }
                _ => {
                    return Err(FunctionDiscoveryError::Parse(format!(
                        "expected ',' or '}}' in JSON object at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }
}
