//! HTTP/1.1 client and wire types for `rvisor-infra-api` function pool actuation.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use rvisor_protocol::ProjectId;

use crate::function_discovery::{
    DiscoveredFunction, FUNCTIONS_DISCOVERY_PATH, FunctionDiscoveryConfig, FunctionDiscoveryError,
    error_body_preview, http_request, parse_functions_snapshot,
};
use crate::json::{JsonValue, json_quote, parse_json};

/// Internal API path for scaling a function revision's replica pool.
pub const FUNCTIONS_SCALE_PATH: &str = "/internal/v1/functions/scale";

/// Refresh interval for re-posting unchanged decisions (so API status samples stay fresh)
/// and for retrying refused pools/retirements.
pub const DEFAULT_FUNCTION_REFRESH_INTERVAL: Duration = Duration::from_secs(10);

/// Per-request timeout for function scale, status, and retire API calls.
pub const DEFAULT_FUNCTION_API_TIMEOUT: Duration = Duration::from_secs(5);

/// Default interval between function pool actuation rounds in the daemon (`1000` ms).
pub const DEFAULT_FUNCTION_INTERVAL_MS: u64 = 1_000;

/// Replica counts reported by `rvisor-infra-api` for one function revision.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RevisionReplicaStatus {
    pub revision: u64,
    pub desired: u32,
    pub starting: u32,
    pub ready: u32,
    pub stopping: u32,
    /// True on scale responses when an active admission hold kept `desired` at `1`.
    pub admission_held: bool,
}

impl RevisionReplicaStatus {
    /// True when the API reports zero starting, ready, and stopping replicas.
    pub const fn is_empty(&self) -> bool {
        self.starting == 0 && self.ready == 0 && self.stopping == 0
    }
}

/// Queue sample payload posted to `POST /internal/v1/functions/scale`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ScaleQueueSample {
    pub queued: u64,
    pub in_flight: u64,
    pub oldest_queued_age_ms: u64,
    pub sampled_at_unix_ms: u64,
}

/// Request payload for `POST /internal/v1/functions/scale`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleFunctionRequest {
    pub tenant_id: ProjectId,
    pub name: String,
    pub revision: u64,
    pub desired_replicas: u32,
    pub sample: ScaleQueueSample,
}

/// Error returned by [`FunctionApiClient`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionApiError {
    /// Non-`200` HTTP status returned by `rvisor-infra-api`.
    HttpStatus { status: u16, body: String },
    /// Transport, timeout, framing, or response-parsing failure.
    Transport(String),
}

impl FunctionApiError {
    /// True for `4xx` responses other than `429`, which mark a pool as refused until the
    /// next refresh interval instead of retrying every round.
    pub const fn is_refusal(&self) -> bool {
        matches!(self, Self::HttpStatus { status, .. } if *status >= 400 && *status < 500 && *status != 429)
    }
}

impl fmt::Display for FunctionApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpStatus { status, body } => {
                if body.is_empty() {
                    write!(f, "HTTP {status}")
                } else {
                    write!(f, "HTTP {status}: {body}")
                }
            }
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
        }
    }
}

impl std::error::Error for FunctionApiError {}

impl From<FunctionDiscoveryError> for FunctionApiError {
    fn from(err: FunctionDiscoveryError) -> Self {
        match err {
            FunctionDiscoveryError::UnexpectedStatus {
                status,
                body_preview,
            } => Self::HttpStatus {
                status,
                body: body_preview,
            },
            other => Self::Transport(other.to_string()),
        }
    }
}

/// Control-plane API surface used by [`crate::function_actuator::FunctionPoolActuator`].
pub trait FunctionApiClient {
    /// Fetch all retained function revisions (`GET /internal/v1/functions`).
    fn list_functions(&mut self) -> Result<Vec<DiscoveredFunction>, FunctionApiError>;

    /// Fetch per-revision replica counts for one function (`GET /internal/v1/functions/<name>/status`).
    fn function_status(
        &mut self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError>;

    /// Scale one function revision (`POST /internal/v1/functions/scale`).
    fn scale_function(
        &mut self,
        req: &ScaleFunctionRequest,
    ) -> Result<RevisionReplicaStatus, FunctionApiError>;

    /// Retire a drained non-current revision (`DELETE /internal/v1/functions/<name>/revisions/<rev>`).
    fn retire_revision(
        &mut self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<(), FunctionApiError>;
}

/// Pure-`std` HTTP/1.1 [`FunctionApiClient`] reusing [`crate::function_discovery`] transport.
#[derive(Clone)]
pub struct HttpFunctionApiClient {
    config: FunctionDiscoveryConfig,
    api_timeout: Duration,
}

impl fmt::Debug for HttpFunctionApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFunctionApiClient")
            .field("api_addr", &self.config.api_addr)
            .field(
                "admin_token",
                &self.config.admin_token.as_ref().map(|_| "<redacted>"),
            )
            .field("connect_timeout", &self.config.connect_timeout)
            .field("io_timeout", &self.config.io_timeout)
            .field("max_response_bytes", &self.config.max_response_bytes)
            .field("api_timeout", &self.api_timeout)
            .finish()
    }
}

impl HttpFunctionApiClient {
    /// Construct an HTTP client after validating `config`, using [`DEFAULT_FUNCTION_API_TIMEOUT`].
    pub fn new(config: FunctionDiscoveryConfig) -> Result<Self, FunctionDiscoveryError> {
        config.validate()?;
        Ok(Self {
            config,
            api_timeout: DEFAULT_FUNCTION_API_TIMEOUT,
        })
    }

    /// Override the per-request timeout for status, scale, and retire calls.
    pub fn with_api_timeout(mut self, timeout: Duration) -> Result<Self, FunctionDiscoveryError> {
        if timeout.is_zero() {
            return Err(FunctionDiscoveryError::InvalidConfig(
                "api_timeout must be > 0".to_owned(),
            ));
        }
        self.api_timeout = timeout;
        Ok(self)
    }
}

impl FunctionApiClient for HttpFunctionApiClient {
    fn list_functions(&mut self) -> Result<Vec<DiscoveredFunction>, FunctionApiError> {
        let resp = http_request(
            &self.config,
            "GET",
            FUNCTIONS_DISCOVERY_PATH,
            None,
            self.config.io_timeout,
        )?;
        if resp.status != 200 {
            return Err(FunctionApiError::HttpStatus {
                status: resp.status,
                body: error_body_preview(&resp.body),
            });
        }
        Ok(parse_functions_snapshot(&resp.body)?)
    }

    fn function_status(
        &mut self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError> {
        validate_path_function_name(name)?;
        let path = format!("/internal/v1/functions/{name}/status?tenant_id={tenant_id}");
        let resp = http_request(&self.config, "GET", &path, None, self.api_timeout)?;
        if resp.status != 200 {
            return Err(FunctionApiError::HttpStatus {
                status: resp.status,
                body: error_body_preview(&resp.body),
            });
        }
        parse_function_status_response(&resp.body)
    }

    fn scale_function(
        &mut self,
        req: &ScaleFunctionRequest,
    ) -> Result<RevisionReplicaStatus, FunctionApiError> {
        let body = format!(
            "{{\"tenant_id\":{},\"name\":{},\"revision\":{},\"desired_replicas\":{},\"sample\":{{\"queued\":{},\"in_flight\":{},\"oldest_queued_age_ms\":{},\"sampled_at_unix_ms\":{}}}}}",
            req.tenant_id,
            json_quote(&req.name),
            req.revision,
            req.desired_replicas,
            req.sample.queued,
            req.sample.in_flight,
            req.sample.oldest_queued_age_ms,
            req.sample.sampled_at_unix_ms
        );
        let resp = http_request(
            &self.config,
            "POST",
            FUNCTIONS_SCALE_PATH,
            Some(body.as_bytes()),
            self.api_timeout,
        )?;
        if resp.status != 200 {
            return Err(FunctionApiError::HttpStatus {
                status: resp.status,
                body: error_body_preview(&resp.body),
            });
        }
        let parsed = parse_scale_response(&resp.body)?;
        if parsed.revision != req.revision {
            return Err(FunctionApiError::Transport(format!(
                "scale response revision {} did not match requested revision {}",
                parsed.revision, req.revision
            )));
        }
        Ok(parsed)
    }

    fn retire_revision(
        &mut self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<(), FunctionApiError> {
        validate_path_function_name(name)?;
        let path =
            format!("/internal/v1/functions/{name}/revisions/{revision}?tenant_id={tenant_id}");
        let resp = http_request(&self.config, "DELETE", &path, None, self.api_timeout)?;
        if resp.status != 200 {
            return Err(FunctionApiError::HttpStatus {
                status: resp.status,
                body: error_body_preview(&resp.body),
            });
        }
        Ok(())
    }
}

fn validate_path_function_name(name: &str) -> Result<(), FunctionApiError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(FunctionApiError::Transport(format!(
            "invalid function name `{name}` for API path"
        )));
    }
    Ok(())
}

pub(crate) fn parse_scale_response(body: &[u8]) -> Result<RevisionReplicaStatus, FunctionApiError> {
    let text = std::str::from_utf8(body)
        .map_err(|e| FunctionApiError::Transport(format!("scale response is not UTF-8: {e}")))?;
    let root = parse_json(text).map_err(|e| FunctionApiError::Transport(e.to_string()))?;
    let obj = root.as_object().ok_or_else(|| {
        FunctionApiError::Transport("scale response must be a JSON object".to_owned())
    })?;
    parse_replica_status_obj(obj, "scale")
}

fn parse_function_status_response(
    body: &[u8],
) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError> {
    let text = std::str::from_utf8(body)
        .map_err(|e| FunctionApiError::Transport(format!("status response is not UTF-8: {e}")))?;
    let root = parse_json(text).map_err(|e| FunctionApiError::Transport(e.to_string()))?;
    let obj = root.as_object().ok_or_else(|| {
        FunctionApiError::Transport("status response must be a JSON object".to_owned())
    })?;
    let revs = obj
        .get("revisions")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            FunctionApiError::Transport(
                "status response missing required `revisions` array".to_owned(),
            )
        })?;
    let mut out = BTreeMap::new();
    for item in revs {
        let rev_obj = item.as_object().ok_or_else(|| {
            FunctionApiError::Transport("status revision entry must be a JSON object".to_owned())
        })?;
        let status = parse_replica_status_obj(rev_obj, "status.revisions[]")?;
        out.insert(status.revision, status);
    }
    Ok(out)
}

fn parse_replica_status_obj(
    obj: &BTreeMap<String, JsonValue>,
    ctx: &str,
) -> Result<RevisionReplicaStatus, FunctionApiError> {
    Ok(RevisionReplicaStatus {
        revision: exact_u64(obj, "revision", ctx)?,
        desired: exact_u32(obj, "desired", ctx)?,
        starting: exact_u32(obj, "starting", ctx)?,
        ready: exact_u32(obj, "ready", ctx)?,
        stopping: exact_u32(obj, "stopping", ctx)?,
        admission_held: opt_bool(obj, "admission_held", ctx)?,
    })
}

fn opt_bool(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    ctx: &str,
) -> Result<bool, FunctionApiError> {
    match obj.get(field) {
        None => Ok(false),
        Some(JsonValue::Bool(b)) => Ok(*b),
        Some(_) => Err(FunctionApiError::Transport(format!(
            "{ctx}.{field} must be a boolean"
        ))),
    }
}

fn exact_u64(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    ctx: &str,
) -> Result<u64, FunctionApiError> {
    match obj.get(field) {
        Some(val) => val
            .as_u64_exact()
            .ok_or_else(|| FunctionApiError::Transport(format!("{ctx}.{field} must be a u64"))),
        None => Err(FunctionApiError::Transport(format!(
            "{ctx}.{field} is required"
        ))),
    }
}

fn exact_u32(
    obj: &BTreeMap<String, JsonValue>,
    field: &str,
    ctx: &str,
) -> Result<u32, FunctionApiError> {
    let v = exact_u64(obj, field, ctx)?;
    u32::try_from(v).map_err(|_| {
        FunctionApiError::Transport(format!("{ctx}.{field} value {v} exceeds u32::MAX"))
    })
}
