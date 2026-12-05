//! Function-pool discovery and [`PoolAutoscaler`] reconciliation.
//!
//! Fetches the control plane's internal function registry snapshot from
//! `GET /internal/v1/functions` on `rvisor-infra-api`, parses and validates every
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
use std::net::SocketAddr;
use std::time::Duration;

use rvisor_protocol::{JobRuntime, JobTier, ProjectId, ShapeClassId};

use crate::error::AutoscalerError;
use crate::http_util::{self, HttpClientError};
use crate::json::{JsonValue, parse_json_with_max_depth};
use crate::pool_scaler::{PoolAutoscaler, PoolScalerConfig, PoolSpec};

/// Internal API path serving the active function registry snapshot.
pub const FUNCTIONS_DISCOVERY_PATH: &str = "/internal/v1/functions";

/// Default TCP connect timeout when contacting `rvisor-infra-api`.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-request read/write I/O timeout when contacting `rvisor-infra-api`.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Default upper bound on accepted HTTP response body size (4 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted HTTP response header block size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Deterministically derive the [`PoolAutoscaler`] pool ID for one revision of a function.
///
/// `tenant_id` and `revision` format as ASCII decimal digits and function names are
/// restricted to `[a-z0-9-]`, so none contains `:` and the mapping
/// `(tenant_id, name, revision) -> "fn:{tenant_id}:{name}:r{revision}"` is injective and
/// disjoint from service pool identifiers.
pub fn function_pool_id(tenant_id: ProjectId, name: &str, revision: u64) -> String {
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

/// One function record returned by `GET /internal/v1/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredFunction {
    pub name: String,
    pub tenant_id: ProjectId,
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

/// Client that polls `GET /internal/v1/functions` and reconciles [`PoolAutoscaler`].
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

    /// Fetch and parse a fresh snapshot from `GET /internal/v1/functions`.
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
    http_util::error_body_preview(body)
}

/// Perform a bounded HTTP/1.1 `GET /internal/v1/functions` request.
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
    let (status, resp_body) = http_util::send_http_request(
        config.api_addr,
        config.connect_timeout,
        method,
        path,
        config.admin_token.as_deref(),
        body,
        timeout,
        MAX_HEADER_BYTES,
        config.max_response_bytes,
    )
    .map_err(|err| match err {
        HttpClientError::Transport(msg) => FunctionDiscoveryError::Transport(msg),
        HttpClientError::Protocol(msg) => FunctionDiscoveryError::HttpProtocol(msg),
        HttpClientError::ResponseTooLarge { limit } => {
            FunctionDiscoveryError::ResponseTooLarge { limit }
        }
    })?;
    Ok(RawHttpResponse {
        status,
        body: resp_body,
    })
}

/// Parse the JSON body of `GET /internal/v1/functions` into validated [`DiscoveredFunction`]s.
///
/// Uses [`crate::json::parse_json`] with exact 64-bit integer preservation so full 64-bit
/// identifiers (`tenant_id`, `queue_object_id`, timestamps) never lose precision through `f64`.
pub fn parse_functions_snapshot(
    body: &[u8],
) -> Result<Vec<DiscoveredFunction>, FunctionDiscoveryError> {
    let text = std::str::from_utf8(body).map_err(|err| {
        FunctionDiscoveryError::Parse(format!("response is not valid UTF-8: {err}"))
    })?;
    let root = parse_json_with_max_depth(text, 32)
        .map_err(|err| FunctionDiscoveryError::Parse(err.to_string()))?;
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
    value: &JsonValue,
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
        "warden" => Ok(JobRuntime::Warden),
        "bare" => Ok(JobRuntime::Bare),
        other => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].runtime has unknown value `{other}`"
        ))),
    }
}

fn req_string(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    index: usize,
) -> Result<String, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(JsonValue::String(s)) => Ok(s.clone()),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a string"
        ))),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn opt_string(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    index: usize,
) -> Result<Option<String>, FunctionDiscoveryError> {
    match obj.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a string or null"
        ))),
    }
}

fn req_u64(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    index: usize,
) -> Result<u64, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(val) => val.as_u64_exact().ok_or_else(|| {
            FunctionDiscoveryError::Parse(format!(
                "functions[{index}].{field} must be a valid u64 integer"
            ))
        }),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn opt_u64(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    index: usize,
) -> Result<Option<u64>, FunctionDiscoveryError> {
    match obj.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(val) => val.as_u64_exact().map(Some).ok_or_else(|| {
            FunctionDiscoveryError::Parse(format!(
                "functions[{index}].{field} must be a valid u64 integer or null"
            ))
        }),
    }
}

fn req_bool(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    index: usize,
) -> Result<bool, FunctionDiscoveryError> {
    match obj.get(field) {
        Some(JsonValue::Bool(b)) => Ok(*b),
        Some(_) => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} must be a boolean"
        ))),
        None => Err(FunctionDiscoveryError::Parse(format!(
            "functions[{index}].{field} is required"
        ))),
    }
}

fn req_u32(
    obj: &BTreeMap<String, JsonValue>,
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
