//! Function replica-pool actuation loop and HTTP client for `rvisor-infra-api`.
//!
//! Each round discovers retained function revisions via `GET /v1/internal/functions`,
//! reads authoritative replica counts via `GET /v1/functions/<name>/status`, polls queue
//! statistics via [`FunctionQueueSource`], computes desired counts with [`PoolAutoscaler`],
//! posts changes/refreshes to `POST /v1/internal/functions/scale`, and retires drained
//! non-current revisions via `DELETE /v1/functions/<name>/revisions/<rev>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};

use rvisor_protocol::TenantId;

use crate::function_discovery::{
    DiscoveredFunction, ExactJson, FUNCTIONS_DISCOVERY_PATH, FunctionDiscoveryClient,
    FunctionDiscoveryConfig, FunctionDiscoveryError, error_body_preview, http_request,
    parse_exact_json, parse_functions_snapshot,
};
use crate::json::json_quote;
use crate::pool_scaler::{
    FunctionQueueSource, PoolAutoscaler, PoolDecision, PoolLoad, PoolSignals,
};
use crate::signals::FleetSignals;

/// Internal API path for scaling a function revision's replica pool.
pub const FUNCTIONS_SCALE_PATH: &str = "/v1/internal/functions/scale";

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

/// Queue sample payload posted to `POST /v1/internal/functions/scale`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ScaleQueueSample {
    pub queued: u64,
    pub in_flight: u64,
    pub oldest_queued_age_ms: u64,
    pub sampled_at_unix_ms: u64,
}

/// Request payload for `POST /v1/internal/functions/scale`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleFunctionRequest {
    pub tenant_id: TenantId,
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

/// Control-plane API surface used by [`FunctionPoolActuator`].
pub trait FunctionApiClient {
    /// Fetch all retained function revisions (`GET /v1/internal/functions`).
    fn list_functions(&mut self) -> Result<Vec<DiscoveredFunction>, FunctionApiError>;

    /// Fetch per-revision replica counts for one function (`GET /v1/functions/<name>/status`).
    fn function_status(
        &mut self,
        tenant_id: TenantId,
        name: &str,
    ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError>;

    /// Scale one function revision (`POST /v1/internal/functions/scale`).
    fn scale_function(
        &mut self,
        req: &ScaleFunctionRequest,
    ) -> Result<RevisionReplicaStatus, FunctionApiError>;

    /// Retire a drained non-current revision (`DELETE /v1/functions/<name>/revisions/<rev>`).
    fn retire_revision(
        &mut self,
        tenant_id: TenantId,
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
        tenant_id: TenantId,
        name: &str,
    ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError> {
        validate_path_function_name(name)?;
        let path = format!("/v1/functions/{name}/status?tenant_id={tenant_id}");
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
        tenant_id: TenantId,
        name: &str,
        revision: u64,
    ) -> Result<(), FunctionApiError> {
        validate_path_function_name(name)?;
        let path = format!("/v1/functions/{name}/revisions/{revision}?tenant_id={tenant_id}");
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

fn parse_scale_response(body: &[u8]) -> Result<RevisionReplicaStatus, FunctionApiError> {
    let text = std::str::from_utf8(body)
        .map_err(|e| FunctionApiError::Transport(format!("scale response is not UTF-8: {e}")))?;
    let root = parse_exact_json(text)?;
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
    let root = parse_exact_json(text)?;
    let obj = root.as_object().ok_or_else(|| {
        FunctionApiError::Transport("status response must be a JSON object".to_owned())
    })?;
    let revs = obj
        .get("revisions")
        .and_then(ExactJson::as_array)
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
    obj: &BTreeMap<String, ExactJson>,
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
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    ctx: &str,
) -> Result<bool, FunctionApiError> {
    match obj.get(field) {
        None => Ok(false),
        Some(ExactJson::Bool(b)) => Ok(*b),
        Some(_) => Err(FunctionApiError::Transport(format!(
            "{ctx}.{field} must be a boolean"
        ))),
    }
}

fn exact_u64(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    ctx: &str,
) -> Result<u64, FunctionApiError> {
    match obj.get(field) {
        Some(ExactJson::Number(raw)) => raw.parse::<u64>().map_err(|_| {
            FunctionApiError::Transport(format!("{ctx}.{field} must be a u64, got `{raw}`"))
        }),
        Some(_) => Err(FunctionApiError::Transport(format!(
            "{ctx}.{field} must be a u64"
        ))),
        None => Err(FunctionApiError::Transport(format!(
            "{ctx}.{field} is required"
        ))),
    }
}

fn exact_u32(
    obj: &BTreeMap<String, ExactJson>,
    field: &str,
    ctx: &str,
) -> Result<u32, FunctionApiError> {
    let v = exact_u64(obj, field, ctx)?;
    u32::try_from(v).map_err(|_| {
        FunctionApiError::Transport(format!("{ctx}.{field} value {v} exceeds u32::MAX"))
    })
}

/// Last API outcome observed for one function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PoolApiStatus {
    Ok(u16),
    Refused(u16),
    Failed(u16),
    TransportError,
}

impl PoolApiStatus {
    fn from_error(err: &FunctionApiError) -> Self {
        match err {
            FunctionApiError::HttpStatus { status, .. } if err.is_refusal() => {
                Self::Refused(*status)
            }
            FunctionApiError::HttpStatus { status, .. } => Self::Failed(*status),
            FunctionApiError::Transport(_) => Self::TransportError,
        }
    }

    /// Canonical compact status string emitted in daemon `/status` JSON.
    pub fn to_status_string(&self) -> String {
        match self {
            Self::Ok(code) | Self::Refused(code) | Self::Failed(code) => code.to_string(),
            Self::TransportError => "transport_error".to_owned(),
        }
    }
}

/// Per-pool status summary exposed by the daemon `/status` endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolStatusEntry {
    pub pool_id: String,
    pub last_desired: Option<u32>,
    pub last_api_status: Option<PoolApiStatus>,
}

/// Point-in-time snapshot of function pool actuation metrics for daemon `/status`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionPoolsStatusSnapshot {
    pub pools_known: usize,
    pub last_round_duration_ms: u64,
    pub posts_sent: u64,
    pub posts_failed: u64,
    pub posts_refused: u64,
    pub samples_skipped: u64,
    pub revisions_retired: u64,
    pub pools: Vec<FunctionPoolStatusEntry>,
}

impl FunctionPoolsStatusSnapshot {
    /// Encode this snapshot as compact JSON matching the daemon `/status` format.
    pub fn to_json(&self) -> String {
        let mut pools_json = String::from("[");
        for (idx, entry) in self.pools.iter().enumerate() {
            if idx > 0 {
                pools_json.push(',');
            }
            let desired = match entry.last_desired {
                Some(d) => d.to_string(),
                None => "null".to_owned(),
            };
            let api_status = match &entry.last_api_status {
                Some(st) => json_quote(&st.to_status_string()),
                None => "null".to_owned(),
            };
            pools_json.push_str(&format!(
                "{{\"pool_id\":{},\"last_desired\":{},\"last_api_status\":{}}}",
                json_quote(&entry.pool_id),
                desired,
                api_status
            ));
        }
        pools_json.push(']');

        format!(
            "{{\"pools_known\":{},\"last_round_duration_ms\":{},\"posts_sent\":{},\"posts_failed\":{},\"posts_refused\":{},\"samples_skipped\":{},\"revisions_retired\":{},\"pools\":{}}}",
            self.pools_known,
            self.last_round_duration_ms,
            self.posts_sent,
            self.posts_failed,
            self.posts_refused,
            self.samples_skipped,
            self.revisions_retired,
            pools_json
        )
    }
}

/// Summary of one [`FunctionPoolActuator::run_round`] pass.
#[derive(Clone, Debug, Default)]
pub struct FunctionRoundReport {
    pub discovered: usize,
    pub discovery_failed: bool,
    pub samples_skipped: u64,
    pub posts_sent: u64,
    pub posts_failed: u64,
    pub posts_refused: u64,
    pub revisions_retired: u64,
    pub decisions: BTreeMap<String, PoolDecision>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct PoolActuatorState {
    last_desired: Option<u32>,
    last_acked_desired: Option<u32>,
    last_posted_at: Option<Instant>,
    last_post_failed: bool,
    last_admission_held: bool,
    refused_at: Option<Instant>,
    last_refusal: Option<(u16, String)>,
    last_api_status: Option<PoolApiStatus>,
    retired: bool,
    retire_refused_at: Option<Instant>,
    last_retire_refusal: Option<(u16, String)>,
}

/// Drives periodic discovery, queue sampling, scaling decisions, API scale posts,
/// and non-current revision retirement for Function pools.
#[derive(Clone, Debug)]
pub struct FunctionPoolActuator {
    discovery: FunctionDiscoveryClient,
    autoscaler: PoolAutoscaler,
    pools: BTreeMap<String, PoolActuatorState>,
    shadow: bool,
    refresh_interval: Duration,
    last_round_duration_ms: u64,
    posts_sent: u64,
    posts_failed: u64,
    posts_refused: u64,
    samples_skipped: u64,
    revisions_retired: u64,
    refusal_logs_emitted: u64,
    held_logs_emitted: u64,
    last_discovery_error: Option<String>,
}

impl FunctionPoolActuator {
    /// Create a new actuator using [`DEFAULT_FUNCTION_REFRESH_INTERVAL`].
    pub fn new(shadow: bool) -> Self {
        Self {
            discovery: FunctionDiscoveryClient::new_reconciler(),
            autoscaler: PoolAutoscaler::new(),
            pools: BTreeMap::new(),
            shadow,
            refresh_interval: DEFAULT_FUNCTION_REFRESH_INTERVAL,
            last_round_duration_ms: 0,
            posts_sent: 0,
            posts_failed: 0,
            posts_refused: 0,
            samples_skipped: 0,
            revisions_retired: 0,
            refusal_logs_emitted: 0,
            held_logs_emitted: 0,
            last_discovery_error: None,
        }
    }

    /// Override the refresh/refusal retry interval (defaults to 10 s).
    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval;
        self
    }

    /// Number of distinct refusal log lines emitted across rounds.
    pub fn refusal_logs_emitted(&self) -> u64 {
        self.refusal_logs_emitted
    }

    /// Number of distinct admission-hold log lines emitted across rounds.
    pub fn held_logs_emitted(&self) -> u64 {
        self.held_logs_emitted
    }

    /// Build a point-in-time status snapshot for the daemon `/status` endpoint.
    pub fn status_snapshot(&self) -> FunctionPoolsStatusSnapshot {
        let pools = self
            .pools
            .iter()
            .map(|(pool_id, st)| FunctionPoolStatusEntry {
                pool_id: pool_id.clone(),
                last_desired: st.last_desired,
                last_api_status: st.last_api_status.clone(),
            })
            .collect();
        FunctionPoolsStatusSnapshot {
            pools_known: self.pools.len(),
            last_round_duration_ms: self.last_round_duration_ms,
            posts_sent: self.posts_sent,
            posts_failed: self.posts_failed,
            posts_refused: self.posts_refused,
            samples_skipped: self.samples_skipped,
            revisions_retired: self.revisions_retired,
            pools,
        }
    }

    /// Execute one Discover -> Sample -> Decide -> Act -> Retire round, returning early
    /// before any network call once `should_stop` reports `true`.
    pub fn run_round<A, Q, F>(
        &mut self,
        api: &mut A,
        queue: &mut Q,
        now: Instant,
        now_unix_ms: u64,
        fleet: &mut FleetSignals,
        mut should_stop: F,
    ) -> FunctionRoundReport
    where
        A: FunctionApiClient,
        Q: FunctionQueueSource,
        F: FnMut() -> bool,
    {
        let wall_start = Instant::now();
        let mut report = FunctionRoundReport::default();

        // 1. Discover and reconcile managed function pools into PoolAutoscaler.
        if should_stop() {
            return self.finish_round(wall_start, report, BTreeMap::new());
        }
        match api.list_functions() {
            Ok(functions) => {
                match self
                    .discovery
                    .reconcile_snapshot(functions, &mut self.autoscaler)
                {
                    Ok(sync) => {
                        report.discovered = sync.discovered;
                        self.last_discovery_error = None;
                        let managed = self.discovery.managed_functions();
                        self.pools
                            .retain(|pool_id, _| managed.contains_key(pool_id));
                        for pool_id in managed.keys() {
                            self.pools.entry(pool_id.clone()).or_default();
                        }
                    }
                    Err(err) => {
                        report.discovery_failed = true;
                        self.log_discovery_error(err.to_string());
                    }
                }
            }
            Err(err) => {
                report.discovery_failed = true;
                self.log_discovery_error(err.to_string());
            }
        }

        // 2. Sample: fetch authoritative replica counts per (tenant_id, name) from status
        //    and poll queue statistics per pool. Failing pools are skipped this round.
        let managed: Vec<(String, DiscoveredFunction)> = self
            .discovery
            .managed_functions()
            .iter()
            .map(|(id, f)| (id.clone(), f.clone()))
            .collect();

        let mut unique_fns: BTreeSet<(TenantId, String)> = BTreeSet::new();
        for (_, func) in &managed {
            unique_fns.insert((func.tenant_id, func.name.clone()));
        }

        let mut status_by_fn: BTreeMap<(TenantId, String), BTreeMap<u64, RevisionReplicaStatus>> =
            BTreeMap::new();
        for (tenant_id, name) in unique_fns {
            if should_stop() {
                return self.finish_round(wall_start, report, BTreeMap::new());
            }
            if let Ok(revs) = api.function_status(tenant_id, &name) {
                status_by_fn.insert((tenant_id, name), revs);
            }
        }

        let mut signals: BTreeMap<String, PoolSignals> = BTreeMap::new();
        let mut sampled_queues: BTreeMap<String, ScaleQueueSample> = BTreeMap::new();
        let mut round_replicas: BTreeMap<String, RevisionReplicaStatus> = BTreeMap::new();

        for (pool_id, func) in &managed {
            if should_stop() {
                return self.finish_round(wall_start, report, BTreeMap::new());
            }
            let Some(replicas) = status_by_fn
                .get(&(func.tenant_id, func.name.clone()))
                .and_then(|revs| revs.get(&func.revision))
                .copied()
            else {
                self.samples_skipped = self.samples_skipped.saturating_add(1);
                report.samples_skipped = report.samples_skipped.saturating_add(1);
                continue;
            };

            let (load, sampled_at) = match queue.poll_queue(func.queue_object_id) {
                Ok(pair) => pair,
                Err(_) => {
                    self.samples_skipped = self.samples_skipped.saturating_add(1);
                    report.samples_skipped = report.samples_skipped.saturating_add(1);
                    continue;
                }
            };

            let PoolLoad::Function {
                queued,
                in_flight,
                oldest_queued_age,
            } = load
            else {
                self.samples_skipped = self.samples_skipped.saturating_add(1);
                report.samples_skipped = report.samples_skipped.saturating_add(1);
                continue;
            };

            round_replicas.insert(pool_id.clone(), replicas);

            let sample = ScaleQueueSample {
                queued,
                in_flight,
                oldest_queued_age_ms: oldest_queued_age
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                sampled_at_unix_ms: now_unix_ms,
            };
            sampled_queues.insert(pool_id.clone(), sample);
            signals.insert(
                pool_id.clone(),
                PoolSignals {
                    load,
                    ready_replicas: replicas.ready,
                    starting_replicas: replicas.starting,
                    draining_replicas: replicas.stopping,
                    sampled_at,
                },
            );
        }

        if should_stop() {
            return self.finish_round(wall_start, report, BTreeMap::new());
        }

        // 3. Decide via PoolAutoscaler::tick.
        let tick_now = signals
            .values()
            .map(|s| s.sampled_at)
            .fold(now, Instant::max);
        let decisions = self.autoscaler.tick(tick_now, &signals, fleet);
        for (pool_id, decision) in &decisions {
            if let Some(state) = self.pools.get_mut(pool_id) {
                state.last_desired = Some(decision.desired_replicas);
            }
        }

        // 4. Act: sequential scale POSTs (skipped in shadow mode).
        let mut scale_errored_this_round: BTreeSet<String> = BTreeSet::new();
        if !self.shadow {
            for (pool_id, func) in &managed {
                if should_stop() {
                    return self.finish_round(wall_start, report, decisions);
                }
                let Some(decision) = decisions.get(pool_id) else {
                    continue;
                };
                let Some(&sample) = sampled_queues.get(pool_id) else {
                    continue;
                };
                let Some(state) = self.pools.get_mut(pool_id) else {
                    continue;
                };
                if state.retired {
                    continue;
                }

                let should_post = if let Some(refused_at) = state.refused_at {
                    tick_now.saturating_duration_since(refused_at) >= self.refresh_interval
                } else {
                    let desired_changed =
                        state.last_acked_desired != Some(decision.desired_replicas);
                    let refresh_due = match state.last_posted_at {
                        None => true,
                        Some(prev) => {
                            tick_now.saturating_duration_since(prev) >= self.refresh_interval
                        }
                    };
                    desired_changed || state.last_post_failed || refresh_due
                };

                if !should_post {
                    continue;
                }

                let req = ScaleFunctionRequest {
                    tenant_id: func.tenant_id,
                    name: func.name.clone(),
                    revision: func.revision,
                    desired_replicas: decision.desired_replicas,
                    sample,
                };

                self.posts_sent = self.posts_sent.saturating_add(1);
                report.posts_sent = report.posts_sent.saturating_add(1);

                match api.scale_function(&req) {
                    Ok(resp) => {
                        state.last_acked_desired = Some(resp.desired);
                        state.last_posted_at = Some(tick_now);
                        state.last_post_failed = false;
                        state.refused_at = None;
                        state.last_refusal = None;
                        if resp.admission_held {
                            if !state.last_admission_held {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function scale held by admission for `{pool_id}`: requested={}, applied={}",
                                    req.desired_replicas, resp.desired
                                );
                                state.last_admission_held = true;
                                self.held_logs_emitted = self.held_logs_emitted.saturating_add(1);
                            }
                        } else {
                            state.last_admission_held = false;
                        }
                        round_replicas.insert(pool_id.clone(), resp);
                        state.last_api_status = Some(PoolApiStatus::Ok(200));
                    }
                    Err(err) if err.is_refusal() => {
                        self.posts_refused = self.posts_refused.saturating_add(1);
                        report.posts_refused = report.posts_refused.saturating_add(1);
                        state.last_post_failed = false;
                        state.refused_at = Some(tick_now);
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        if let FunctionApiError::HttpStatus { status, body } = err {
                            let key = (status, body);
                            if state.last_refusal.as_ref() != Some(&key) {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function scale refused for `{pool_id}`: HTTP {} {}",
                                    key.0, key.1
                                );
                                state.last_refusal = Some(key);
                                self.refusal_logs_emitted =
                                    self.refusal_logs_emitted.saturating_add(1);
                            }
                        }
                        scale_errored_this_round.insert(pool_id.clone());
                    }
                    Err(err) => {
                        self.posts_failed = self.posts_failed.saturating_add(1);
                        report.posts_failed = report.posts_failed.saturating_add(1);
                        state.last_post_failed = true;
                        state.refused_at = None;
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        scale_errored_this_round.insert(pool_id.clone());
                    }
                }
            }
        }

        // 5. Retire: drained non-current revisions with empty queue and zero replicas.
        if !self.shadow {
            for (pool_id, func) in &managed {
                if should_stop() {
                    return self.finish_round(wall_start, report, decisions);
                }
                if func.current || scale_errored_this_round.contains(pool_id) {
                    continue;
                }
                let Some(decision) = decisions.get(pool_id) else {
                    continue;
                };
                let Some(&sample) = sampled_queues.get(pool_id) else {
                    continue;
                };
                let Some(state) = self.pools.get_mut(pool_id) else {
                    continue;
                };
                if state.retired {
                    continue;
                }
                if sample.queued != 0 || sample.in_flight != 0 || decision.desired_replicas != 0 {
                    continue;
                }
                if !round_replicas
                    .get(pool_id)
                    .is_some_and(RevisionReplicaStatus::is_empty)
                {
                    continue;
                }
                if let Some(refused_at) = state.retire_refused_at
                    && tick_now.saturating_duration_since(refused_at) < self.refresh_interval
                {
                    continue;
                }

                match api.retire_revision(func.tenant_id, &func.name, func.revision) {
                    Ok(()) => {
                        state.retired = true;
                        state.retire_refused_at = None;
                        state.last_retire_refusal = None;
                        state.last_api_status = Some(PoolApiStatus::Ok(200));
                        self.revisions_retired = self.revisions_retired.saturating_add(1);
                        report.revisions_retired = report.revisions_retired.saturating_add(1);
                    }
                    Err(err) if err.is_refusal() => {
                        state.retire_refused_at = Some(tick_now);
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        if let FunctionApiError::HttpStatus { status, body } = err {
                            let key = (status, body);
                            if state.last_retire_refusal.as_ref() != Some(&key) {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function revision retire refused for `{pool_id}`: HTTP {} {}",
                                    key.0, key.1
                                );
                                state.last_retire_refusal = Some(key);
                                self.refusal_logs_emitted =
                                    self.refusal_logs_emitted.saturating_add(1);
                            }
                        }
                    }
                    Err(err) => {
                        state.retire_refused_at = None;
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                    }
                }
            }
        }

        self.finish_round(wall_start, report, decisions)
    }

    fn finish_round(
        &mut self,
        wall_start: Instant,
        mut report: FunctionRoundReport,
        decisions: BTreeMap<String, PoolDecision>,
    ) -> FunctionRoundReport {
        let duration_ms = u64::try_from(wall_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_round_duration_ms = duration_ms;
        report.decisions = decisions;
        report.duration_ms = duration_ms;
        report
    }

    fn log_discovery_error(&mut self, msg: String) {
        if self.last_discovery_error.as_deref() != Some(msg.as_str()) {
            eprintln!("rvisor-infra-autoscaler: function discovery failed: {msg}");
            self.last_discovery_error = Some(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use rvisor_infra_data::DataError;
    use rvisor_protocol::{JobRuntime, JobTier};

    use crate::function_discovery::function_pool_id;
    use crate::pool_scaler::PoolReason;

    fn make_fn(
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        current: bool,
        queue_object_id: u64,
    ) -> DiscoveredFunction {
        DiscoveredFunction {
            name: name.to_owned(),
            tenant_id,
            revision,
            current,
            image: None,
            spec_digest: Some(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            ),
            queue_object_id,
            shape_class: 1,
            cpu_millis: 1_000,
            memory_mib: 512,
            tier: JobTier::Spot,
            runtime: JobRuntime::Rvisor,
            target_concurrency: 2,
            max_concurrency: 4,
            min_replicas: 0,
            max_replicas: 16,
            buffer_replicas: 0,
            scaleup_window_ms: 0,
            scaledown_window_ms: 0,
            stale_after_ms: 30_000,
            queue_age_target_ms: None,
            created_at_unix_ms: 1_700_000_000_000,
            updated_at_unix_ms: 1_700_000_000_000,
        }
    }

    struct FakeQueue {
        now: Instant,
        queues: BTreeMap<u64, Result<PoolLoad, DataError>>,
    }

    impl FakeQueue {
        fn new(now: Instant) -> Self {
            Self {
                now,
                queues: BTreeMap::new(),
            }
        }

        fn set(&mut self, queue_id: u64, queued: u64, in_flight: u64) {
            self.queues.insert(
                queue_id,
                Ok(PoolLoad::Function {
                    queued,
                    in_flight,
                    oldest_queued_age: None,
                }),
            );
        }

        fn set_err(&mut self, queue_id: u64, err: DataError) {
            self.queues.insert(queue_id, Err(err));
        }
    }

    impl FunctionQueueSource for FakeQueue {
        fn poll_queue(&mut self, queue_object_id: u64) -> Result<(PoolLoad, Instant), DataError> {
            match self.queues.get(&queue_object_id) {
                Some(Ok(load)) => Ok((*load, self.now)),
                Some(Err(err)) => Err(err.clone()),
                None => Err(DataError::NotFound(format!("queue {queue_object_id}"))),
            }
        }
    }

    #[derive(Default)]
    struct FakeApi {
        functions: Vec<DiscoveredFunction>,
        statuses: BTreeMap<(TenantId, String, u64), RevisionReplicaStatus>,
        status_errors: BTreeSet<(TenantId, String)>,
        scale_outcomes: BTreeMap<String, VecDeque<Result<RevisionReplicaStatus, FunctionApiError>>>,
        retire_outcomes: BTreeMap<String, VecDeque<Result<(), FunctionApiError>>>,
        scale_calls: Vec<ScaleFunctionRequest>,
        retire_calls: Vec<(TenantId, String, u64)>,
        /// When true, default scale responses set `ready = desired, starting = 0, stopping = 0`.
        instant_ready: bool,
    }

    impl FakeApi {
        fn add_fn(&mut self, func: DiscoveredFunction, status: RevisionReplicaStatus) {
            self.statuses
                .insert((func.tenant_id, func.name.clone(), func.revision), status);
            self.functions.push(func);
        }

        fn push_scale_outcome(
            &mut self,
            pool_id: &str,
            outcome: Result<RevisionReplicaStatus, FunctionApiError>,
        ) {
            self.scale_outcomes
                .entry(pool_id.to_owned())
                .or_default()
                .push_back(outcome);
        }

        fn push_retire_outcome(&mut self, pool_id: &str, outcome: Result<(), FunctionApiError>) {
            self.retire_outcomes
                .entry(pool_id.to_owned())
                .or_default()
                .push_back(outcome);
        }
    }

    impl FunctionApiClient for FakeApi {
        fn list_functions(&mut self) -> Result<Vec<DiscoveredFunction>, FunctionApiError> {
            Ok(self.functions.clone())
        }

        fn function_status(
            &mut self,
            tenant_id: TenantId,
            name: &str,
        ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError> {
            if self.status_errors.contains(&(tenant_id, name.to_owned())) {
                return Err(FunctionApiError::Transport("status failed".to_owned()));
            }
            let mut out = BTreeMap::new();
            for (&(tid, ref n, rev), &st) in &self.statuses {
                if tid == tenant_id && n == name {
                    out.insert(rev, st);
                }
            }
            Ok(out)
        }

        fn scale_function(
            &mut self,
            req: &ScaleFunctionRequest,
        ) -> Result<RevisionReplicaStatus, FunctionApiError> {
            self.scale_calls.push(req.clone());
            let pool_id = function_pool_id(req.tenant_id, &req.name, req.revision);
            if let Some(queue) = self.scale_outcomes.get_mut(&pool_id)
                && let Some(outcome) = queue.pop_front()
            {
                if let Ok(resp) = outcome {
                    self.statuses
                        .insert((req.tenant_id, req.name.clone(), req.revision), resp);
                }
                return outcome;
            }
            let resp = if self.instant_ready {
                RevisionReplicaStatus {
                    revision: req.revision,
                    desired: req.desired_replicas,
                    starting: 0,
                    ready: req.desired_replicas,
                    stopping: 0,
                    admission_held: false,
                }
            } else {
                RevisionReplicaStatus {
                    revision: req.revision,
                    desired: req.desired_replicas,
                    starting: req.desired_replicas,
                    ready: 0,
                    stopping: 0,
                    admission_held: false,
                }
            };
            self.statuses
                .insert((req.tenant_id, req.name.clone(), req.revision), resp);
            Ok(resp)
        }

        fn retire_revision(
            &mut self,
            tenant_id: TenantId,
            name: &str,
            revision: u64,
        ) -> Result<(), FunctionApiError> {
            self.retire_calls
                .push((tenant_id, name.to_owned(), revision));
            let pool_id = function_pool_id(tenant_id, name, revision);
            if let Some(queue) = self.retire_outcomes.get_mut(&pool_id)
                && let Some(outcome) = queue.pop_front()
            {
                if outcome.is_ok() {
                    self.functions.retain(|f| {
                        !(f.tenant_id == tenant_id && f.name == name && f.revision == revision)
                    });
                    self.statuses
                        .remove(&(tenant_id, name.to_owned(), revision));
                }
                return outcome;
            }
            self.functions.retain(|f| {
                !(f.tenant_id == tenant_id && f.name == name && f.revision == revision)
            });
            self.statuses
                .remove(&(tenant_id, name.to_owned(), revision));
            Ok(())
        }
    }

    #[test]
    fn scale_up_on_backlog() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let func = make_fn(7, "infer", 1, true, 100);
        let pool_id = func.pool_id();
        api.add_fn(
            func,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        let mut queue = FakeQueue::new(t0);
        queue.set(100, 6, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_700_000_000_000);
        let r1 = actuator.run_round(
            &mut api,
            &mut queue,
            t0,
            1_700_000_000_000,
            &mut fleet,
            || false,
        );

        assert_eq!(r1.discovered, 1);
        assert_eq!(r1.posts_sent, 1);
        assert_eq!(r1.decisions[&pool_id].desired_replicas, 3);
        assert_eq!(r1.decisions[&pool_id].reason, PoolReason::ScaleFromZero);
        assert_eq!(api.scale_calls.len(), 1);
        assert_eq!(api.scale_calls[0].desired_replicas, 3);
        assert_eq!(api.scale_calls[0].sample.queued, 6);
        assert_eq!(fleet.classes[&1].queue_depth, 3);

        // Next round with unchanged desired within refresh window does not re-post.
        let t1 = t0 + Duration::from_secs(1);
        queue.now = t1;
        let mut fleet2 = FleetSignals::new(1_700_000_001_000);
        let r2 = actuator.run_round(
            &mut api,
            &mut queue,
            t1,
            1_700_000_001_000,
            &mut fleet2,
            || false,
        );
        assert_eq!(r2.posts_sent, 0);
        assert_eq!(api.scale_calls.len(), 1);

        // After refresh period (10s), unchanged desired re-posts to refresh API sample.
        let t2 = t0 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t2;
        let mut fleet3 = FleetSignals::new(1_700_000_010_000);
        let r3 = actuator.run_round(
            &mut api,
            &mut queue,
            t2,
            1_700_000_010_000,
            &mut fleet3,
            || false,
        );
        assert_eq!(r3.posts_sent, 1);
        assert_eq!(api.scale_calls.len(), 2);
        assert_eq!(api.scale_calls[1].desired_replicas, 3);
    }

    #[test]
    fn hold_inside_stabilisation_window() {
        let t0 = Instant::now();
        let mut api = FakeApi {
            instant_ready: true,
            ..FakeApi::default()
        };
        let mut func = make_fn(1, "worker", 1, true, 200);
        func.scaleup_window_ms = 5_000;
        func.scaledown_window_ms = 10_000;
        let pool_id = func.pool_id();
        api.add_fn(
            func,
            RevisionReplicaStatus {
                revision: 1,
                desired: 1,
                starting: 0,
                ready: 1,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(200, 6, 0); // demand = 3 > current 1

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // At t0, demand > current is held by 5s scaleup_window.
        let r0 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r0.decisions[&pool_id].desired_replicas, 1);
        assert_eq!(
            r0.decisions[&pool_id].reason,
            PoolReason::HeldByScaleUpWindow
        );
        // Initial post acknowledges desired=1.
        assert_eq!(api.scale_calls.len(), 1);
        assert_eq!(api.scale_calls[0].desired_replicas, 1);

        // At t0 + 3s (still inside 5s scaleup window), still held and no new post.
        let t1 = t0 + Duration::from_secs(3);
        queue.now = t1;
        let r1 = actuator.run_round(&mut api, &mut queue, t1, 4_000, &mut fleet, || false);
        assert_eq!(r1.decisions[&pool_id].desired_replicas, 1);
        assert_eq!(
            r1.decisions[&pool_id].reason,
            PoolReason::HeldByScaleUpWindow
        );
        assert_eq!(api.scale_calls.len(), 1);

        // At t0 + 5s, scaleup window satisfied -> scales up to 3.
        let t2 = t0 + Duration::from_secs(5);
        queue.now = t2;
        let r2 = actuator.run_round(&mut api, &mut queue, t2, 6_000, &mut fleet, || false);
        assert_eq!(r2.decisions[&pool_id].desired_replicas, 3);
        assert_eq!(r2.decisions[&pool_id].reason, PoolReason::ScaleUp);
        assert_eq!(api.scale_calls.len(), 2);
        assert_eq!(api.scale_calls[1].desired_replicas, 3);

        // Backlog clears at t0 + 6s -> held by 10s scaledown window.
        let t3 = t0 + Duration::from_secs(6);
        queue.now = t3;
        queue.set(200, 0, 0);
        let r3 = actuator.run_round(&mut api, &mut queue, t3, 7_000, &mut fleet, || false);
        assert_eq!(r3.decisions[&pool_id].desired_replicas, 3);
        assert_eq!(
            r3.decisions[&pool_id].reason,
            PoolReason::HeldByScaleDownWindow
        );

        // At t0 + 16s (10s elapsed since idle began at t3) -> scales down to 0.
        let t4 = t0 + Duration::from_secs(16);
        queue.now = t4;
        let r4 = actuator.run_round(&mut api, &mut queue, t4, 17_000, &mut fleet, || false);
        assert_eq!(r4.decisions[&pool_id].desired_replicas, 0);
        assert_eq!(r4.decisions[&pool_id].reason, PoolReason::ScaleDown);
        assert_eq!(api.scale_calls.last().unwrap().desired_replicas, 0);
    }

    #[test]
    fn scale_to_minimum_when_idle() {
        let t0 = Instant::now();
        let mut api = FakeApi {
            instant_ready: true,
            ..FakeApi::default()
        };
        let mut func = make_fn(2, "warm", 1, true, 300);
        func.min_replicas = 2;
        func.scaledown_window_ms = 0;
        let pool_id = func.pool_id();
        api.add_fn(
            func,
            RevisionReplicaStatus {
                revision: 1,
                desired: 5,
                starting: 0,
                ready: 5,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(300, 0, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);
        let r = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r.decisions[&pool_id].desired_replicas, 2);
        assert_eq!(r.decisions[&pool_id].reason, PoolReason::ScaleDown);
        assert_eq!(api.scale_calls.len(), 1);
        assert_eq!(api.scale_calls[0].desired_replicas, 2);
        assert!(api.retire_calls.is_empty());
    }

    #[test]
    fn draining_revision_scaled_to_zero_and_retired_once() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let old_rev = make_fn(3, "infer", 1, false, 401);
        let old_id = old_rev.pool_id();
        let cur_rev = make_fn(3, "infer", 2, true, 402);
        api.add_fn(
            old_rev,
            RevisionReplicaStatus {
                revision: 1,
                desired: 2,
                starting: 0,
                ready: 2,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.add_fn(
            cur_rev,
            RevisionReplicaStatus {
                revision: 2,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        // Scale to 0 leaves 2 replicas stopping first.
        api.push_scale_outcome(
            &old_id,
            Ok(RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 2,
                ..RevisionReplicaStatus::default()
            }),
        );
        // First retire attempt gets refused (400), second succeeds.
        api.push_retire_outcome(
            &old_id,
            Err(FunctionApiError::HttpStatus {
                status: 400,
                body: "busy".to_owned(),
            }),
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(401, 0, 0);
        queue.set(402, 0, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // Round 1: scales old rev to 0, still 2 stopping -> must NOT retire yet.
        let r1 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r1.decisions[&old_id].desired_replicas, 0);
        assert_eq!(r1.revisions_retired, 0);
        assert!(api.retire_calls.is_empty());

        // Replicas finish exiting; status now reports 0/0/0.
        api.statuses.insert(
            (3, "infer".to_owned(), 1),
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );

        // Round 2 (t0 + 1s): retire is attempted and refused (400), logged once.
        let t1 = t0 + Duration::from_secs(1);
        queue.now = t1;
        let r2 = actuator.run_round(&mut api, &mut queue, t1, 2_000, &mut fleet, || false);
        assert_eq!(r2.revisions_retired, 0);
        assert_eq!(api.retire_calls.len(), 1);
        assert_eq!(actuator.refusal_logs_emitted(), 1);

        // Round 3 (t0 + 2s, before refresh interval): retire is NOT retried yet.
        let t2 = t0 + Duration::from_secs(2);
        queue.now = t2;
        let r3 = actuator.run_round(&mut api, &mut queue, t2, 3_000, &mut fleet, || false);
        assert_eq!(r3.revisions_retired, 0);
        assert_eq!(api.retire_calls.len(), 1);

        // Round 4 (t1 + 10s, refresh interval elapsed): retire succeeds once.
        let t3 = t1 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t3;
        let r4 = actuator.run_round(&mut api, &mut queue, t3, 12_000, &mut fleet, || false);
        assert_eq!(r4.revisions_retired, 1);
        assert_eq!(api.retire_calls.len(), 2);
        assert_eq!(api.retire_calls[1], (3, "infer".to_owned(), 1));

        // Round 5: revision is gone from discovery and never retired again.
        let t4 = t3 + Duration::from_secs(1);
        queue.now = t4;
        let r5 = actuator.run_round(&mut api, &mut queue, t4, 13_000, &mut fleet, || false);
        assert_eq!(r5.revisions_retired, 0);
        assert_eq!(api.retire_calls.len(), 2);
        assert_eq!(actuator.status_snapshot().revisions_retired, 1);
    }

    #[test]
    fn refused_pool_not_reposted_every_round_and_logged_once_per_distinct_error() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let func = make_fn(4, "nospec", 1, true, 500);
        let pool_id = func.pool_id();
        api.add_fn(
            func,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        // Same 409 twice, then a distinct 403, then 200.
        api.push_scale_outcome(
            &pool_id,
            Err(FunctionApiError::HttpStatus {
                status: 409,
                body: "missing_spec_digest".to_owned(),
            }),
        );
        api.push_scale_outcome(
            &pool_id,
            Err(FunctionApiError::HttpStatus {
                status: 409,
                body: "missing_spec_digest".to_owned(),
            }),
        );
        api.push_scale_outcome(
            &pool_id,
            Err(FunctionApiError::HttpStatus {
                status: 403,
                body: "quota_exceeded".to_owned(),
            }),
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(500, 4, 0);
        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // Round 1 (t0): 409 refused, logged once.
        let r1 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r1.posts_sent, 1);
        assert_eq!(r1.posts_refused, 1);
        assert_eq!(r1.posts_failed, 0);
        assert_eq!(actuator.refusal_logs_emitted(), 1);
        assert_eq!(
            actuator.status_snapshot().pools[0].last_api_status,
            Some(PoolApiStatus::Refused(409))
        );

        // Rounds at t0 + 1s and t0 + 5s: NOT re-posted!
        for secs in [1, 5] {
            let t = t0 + Duration::from_secs(secs);
            queue.now = t;
            let r = actuator.run_round(
                &mut api,
                &mut queue,
                t,
                1_000 + secs * 1_000,
                &mut fleet,
                || false,
            );
            assert_eq!(r.posts_sent, 0);
            assert_eq!(api.scale_calls.len(), 1);
        }

        // At t0 + 10s: retried, gets identical 409 -> NOT logged a second time.
        let t_ref1 = t0 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t_ref1;
        let r_ref1 = actuator.run_round(&mut api, &mut queue, t_ref1, 11_000, &mut fleet, || false);
        assert_eq!(r_ref1.posts_sent, 1);
        assert_eq!(r_ref1.posts_refused, 1);
        assert_eq!(actuator.refusal_logs_emitted(), 1);

        // At t0 + 20s: retried, gets distinct 403 -> logged once more (total 2).
        let t_ref2 = t_ref1 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t_ref2;
        let r_ref2 = actuator.run_round(&mut api, &mut queue, t_ref2, 21_000, &mut fleet, || false);
        assert_eq!(r_ref2.posts_sent, 1);
        assert_eq!(r_ref2.posts_refused, 1);
        assert_eq!(actuator.refusal_logs_emitted(), 2);
        assert_eq!(
            actuator.status_snapshot().pools[0].last_api_status,
            Some(PoolApiStatus::Refused(403))
        );

        // At t0 + 30s: retried, succeeds (200).
        let t_ref3 = t_ref2 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t_ref3;
        let r_ref3 = actuator.run_round(&mut api, &mut queue, t_ref3, 31_000, &mut fleet, || false);
        assert_eq!(r_ref3.posts_sent, 1);
        assert_eq!(r_ref3.posts_refused, 0);
        assert_eq!(
            actuator.status_snapshot().pools[0].last_api_status,
            Some(PoolApiStatus::Ok(200))
        );
    }

    #[test]
    fn failed_post_retried_next_round_without_blocking_other_pools() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let f_bad = make_fn(5, "alpha", 1, true, 601);
        let bad_id = f_bad.pool_id();
        let f_good = make_fn(5, "beta", 1, true, 602);
        let good_id = f_good.pool_id();
        api.add_fn(
            f_bad,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.add_fn(
            f_good,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        // Transient failures: 503, 429, transport error, then success.
        api.push_scale_outcome(
            &bad_id,
            Err(FunctionApiError::HttpStatus {
                status: 503,
                body: "replica_spawn_exhausted".to_owned(),
            }),
        );
        api.push_scale_outcome(
            &bad_id,
            Err(FunctionApiError::HttpStatus {
                status: 429,
                body: "rate_limited".to_owned(),
            }),
        );
        api.push_scale_outcome(
            &bad_id,
            Err(FunctionApiError::Transport("connection reset".to_owned())),
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(601, 4, 0);
        queue.set(602, 2, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // Round 1: alpha fails 503, beta still succeeds on the same round!
        let r1 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r1.posts_sent, 2);
        assert_eq!(r1.posts_failed, 1);
        assert_eq!(r1.posts_refused, 0);
        let snap1 = actuator.status_snapshot();
        assert_eq!(
            snap1
                .pools
                .iter()
                .find(|p| p.pool_id == bad_id)
                .unwrap()
                .last_api_status,
            Some(PoolApiStatus::Failed(503))
        );
        assert_eq!(
            snap1
                .pools
                .iter()
                .find(|p| p.pool_id == good_id)
                .unwrap()
                .last_api_status,
            Some(PoolApiStatus::Ok(200))
        );

        // Round 2 (next round, 1s later): alpha retries immediately -> 429, beta does not re-post.
        let t1 = t0 + Duration::from_secs(1);
        queue.now = t1;
        let r2 = actuator.run_round(&mut api, &mut queue, t1, 2_000, &mut fleet, || false);
        assert_eq!(r2.posts_sent, 1);
        assert_eq!(r2.posts_failed, 1);
        assert_eq!(
            actuator
                .status_snapshot()
                .pools
                .iter()
                .find(|p| p.pool_id == bad_id)
                .unwrap()
                .last_api_status,
            Some(PoolApiStatus::Failed(429))
        );

        // Round 3 (1s later): alpha retries -> transport error.
        let t2 = t1 + Duration::from_secs(1);
        queue.now = t2;
        let r3 = actuator.run_round(&mut api, &mut queue, t2, 3_000, &mut fleet, || false);
        assert_eq!(r3.posts_sent, 1);
        assert_eq!(r3.posts_failed, 1);
        assert_eq!(
            actuator
                .status_snapshot()
                .pools
                .iter()
                .find(|p| p.pool_id == bad_id)
                .unwrap()
                .last_api_status,
            Some(PoolApiStatus::TransportError)
        );

        // Round 4 (1s later): alpha retries -> 200 OK.
        let t3 = t2 + Duration::from_secs(1);
        queue.now = t3;
        let r4 = actuator.run_round(&mut api, &mut queue, t3, 4_000, &mut fleet, || false);
        assert_eq!(r4.posts_sent, 1);
        assert_eq!(r4.posts_failed, 0);
        assert_eq!(
            actuator
                .status_snapshot()
                .pools
                .iter()
                .find(|p| p.pool_id == bad_id)
                .unwrap()
                .last_api_status,
            Some(PoolApiStatus::Ok(200))
        );
    }

    #[test]
    fn shadow_mode_computes_decisions_and_posts_nothing() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let f_cur = make_fn(6, "infer", 2, true, 702);
        let cur_id = f_cur.pool_id();
        let f_old = make_fn(6, "infer", 1, false, 701);
        let old_id = f_old.pool_id();
        api.add_fn(
            f_cur,
            RevisionReplicaStatus {
                revision: 2,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.add_fn(
            f_old,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );

        let mut queue = FakeQueue::new(t0);
        queue.set(702, 4, 0);
        queue.set(701, 0, 0);

        let mut actuator = FunctionPoolActuator::new(true);
        let mut fleet = FleetSignals::new(1_000);
        let r = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);

        assert_eq!(r.decisions[&cur_id].desired_replicas, 2);
        assert_eq!(r.decisions[&old_id].desired_replicas, 0);
        assert_eq!(r.posts_sent, 0);
        assert_eq!(r.revisions_retired, 0);
        assert!(api.scale_calls.is_empty());
        assert!(api.retire_calls.is_empty());

        let snap = actuator.status_snapshot();
        assert_eq!(snap.pools_known, 2);
        assert_eq!(snap.posts_sent, 0);
        assert_eq!(
            snap.pools
                .iter()
                .find(|p| p.pool_id == cur_id)
                .unwrap()
                .last_desired,
            Some(2)
        );
        assert_eq!(
            snap.pools
                .iter()
                .find(|p| p.pool_id == cur_id)
                .unwrap()
                .last_api_status,
            None
        );
    }

    #[test]
    fn failed_sample_produces_no_post_and_is_counted() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let f_queue_err = make_fn(7, "qerr", 1, true, 801);
        let f_status_err = make_fn(7, "serr", 1, true, 802);
        let f_ok = make_fn(7, "good", 1, true, 803);
        let ok_id = f_ok.pool_id();
        api.add_fn(
            f_queue_err,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.add_fn(
            f_status_err,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.add_fn(
            f_ok,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );
        api.status_errors.insert((7, "serr".to_owned()));

        let mut queue = FakeQueue::new(t0);
        queue.set_err(801, DataError::Io("broken pipe".to_owned()));
        queue.set(802, 4, 0);
        queue.set(803, 4, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);
        let r = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);

        assert_eq!(r.samples_skipped, 2);
        assert_eq!(r.decisions.len(), 1);
        assert!(r.decisions.contains_key(&ok_id));
        assert_eq!(r.posts_sent, 1);
        assert_eq!(api.scale_calls.len(), 1);
        assert_eq!(api.scale_calls[0].name, "good");
        assert_eq!(actuator.status_snapshot().samples_skipped, 2);
    }

    #[test]
    fn http_client_debug_redacts_admin_token() {
        let addr: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut cfg = FunctionDiscoveryConfig::new(addr);
        cfg.admin_token = Some("super-secret-admin-key-xyz".to_owned());
        let client = HttpFunctionApiClient::new(cfg).expect("valid client");
        let rendered = format!("{client:?}");
        assert!(
            !rendered.contains("super-secret-admin-key-xyz"),
            "Debug output leaked admin_token: {rendered}"
        );
        assert!(
            rendered.contains("<redacted>"),
            "Debug output should redact admin_token: {rendered}"
        );

        let client_none = HttpFunctionApiClient::new(FunctionDiscoveryConfig::new(addr))
            .expect("valid unauthenticated client");
        let rendered_none = format!("{client_none:?}");
        assert!(!rendered_none.contains("<redacted>"));
    }

    #[test]
    fn non_current_revision_not_retired_while_queue_non_empty() {
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let mut old_rev = make_fn(8, "drain", 1, false, 901);
        old_rev.min_replicas = 0;
        old_rev.max_replicas = 0;
        let old_id = old_rev.pool_id();
        api.add_fn(
            old_rev,
            RevisionReplicaStatus {
                revision: 1,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                ..RevisionReplicaStatus::default()
            },
        );

        let mut queue = FakeQueue::new(t0);
        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // queued > 0 with 0 replicas and desired == 0 -> must NOT retire.
        queue.set(901, 3, 0);
        let r1 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r1.decisions[&old_id].desired_replicas, 0);
        assert_eq!(r1.revisions_retired, 0);
        assert!(api.retire_calls.is_empty());

        // in_flight > 0 with 0 replicas and desired == 0 -> must NOT retire.
        let t1 = t0 + Duration::from_secs(1);
        queue.now = t1;
        queue.set(901, 0, 2);
        let r2 = actuator.run_round(&mut api, &mut queue, t1, 2_000, &mut fleet, || false);
        assert_eq!(r2.decisions[&old_id].desired_replicas, 0);
        assert_eq!(r2.revisions_retired, 0);
        assert!(api.retire_calls.is_empty());

        // Both queued == 0 and in_flight == 0 -> retires exactly once.
        let t2 = t0 + Duration::from_secs(2);
        queue.now = t2;
        queue.set(901, 0, 0);
        let r3 = actuator.run_round(&mut api, &mut queue, t2, 3_000, &mut fleet, || false);
        assert_eq!(r3.decisions[&old_id].desired_replicas, 0);
        assert_eq!(r3.revisions_retired, 1);
        assert_eq!(api.retire_calls, vec![(8, "drain".to_owned(), 1)]);
    }

    #[derive(Copy, Clone, Eq, PartialEq)]
    enum BlockOn {
        None,
        Discovery,
        Status,
        Queue,
        Scale,
        Retire,
    }

    struct BlockingGate {
        started_tx: std::sync::mpsc::Sender<&'static str>,
        release: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl BlockingGate {
        fn block(&self, label: &'static str) {
            let _ = self.started_tx.send(label);
            let (lock, cvar) = &*self.release;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cvar.wait(released).unwrap();
            }
        }
    }

    struct BlockingApi {
        inner: FakeApi,
        block_on: BlockOn,
        gate: BlockingGate,
        list_calls: usize,
        status_calls: usize,
    }

    impl FunctionApiClient for BlockingApi {
        fn list_functions(&mut self) -> Result<Vec<DiscoveredFunction>, FunctionApiError> {
            self.list_calls += 1;
            if self.block_on == BlockOn::Discovery {
                self.gate.block("discovery");
            }
            self.inner.list_functions()
        }

        fn function_status(
            &mut self,
            tenant_id: TenantId,
            name: &str,
        ) -> Result<BTreeMap<u64, RevisionReplicaStatus>, FunctionApiError> {
            self.status_calls += 1;
            if self.block_on == BlockOn::Status {
                self.gate.block("status");
            }
            self.inner.function_status(tenant_id, name)
        }

        fn scale_function(
            &mut self,
            req: &ScaleFunctionRequest,
        ) -> Result<RevisionReplicaStatus, FunctionApiError> {
            if self.block_on == BlockOn::Scale {
                self.gate.block("scale");
            }
            self.inner.scale_function(req)
        }

        fn retire_revision(
            &mut self,
            tenant_id: TenantId,
            name: &str,
            revision: u64,
        ) -> Result<(), FunctionApiError> {
            if self.block_on == BlockOn::Retire {
                self.gate.block("retire");
            }
            self.inner.retire_revision(tenant_id, name, revision)
        }
    }

    struct BlockingQueue {
        inner: FakeQueue,
        block_on_queue: bool,
        gate: BlockingGate,
        poll_calls: usize,
    }

    impl FunctionQueueSource for BlockingQueue {
        fn poll_queue(&mut self, queue_object_id: u64) -> Result<(PoolLoad, Instant), DataError> {
            self.poll_calls += 1;
            if self.block_on_queue {
                self.gate.block("queue");
            }
            self.inner.poll_queue(queue_object_id)
        }
    }

    fn make_three_pool_fixtures(now: Instant, current: bool, queued: u64) -> (FakeApi, FakeQueue) {
        let mut api = FakeApi::default();
        let mut queue = FakeQueue::new(now);
        for (idx, name) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
            let qid = 1_000 + idx as u64;
            let mut func = make_fn(9, name, 1, current, qid);
            if !current {
                func.min_replicas = 0;
                func.max_replicas = 0;
            }
            api.add_fn(
                func,
                RevisionReplicaStatus {
                    revision: 1,
                    desired: 0,
                    starting: 0,
                    ready: 0,
                    stopping: 0,
                    ..RevisionReplicaStatus::default()
                },
            );
            queue.set(qid, queued, 0);
        }
        (api, queue)
    }

    fn run_blocked_round(
        mut actuator: FunctionPoolActuator,
        api_inner: FakeApi,
        queue_inner: FakeQueue,
        block_on: BlockOn,
        now: Instant,
    ) -> (
        FunctionPoolActuator,
        BlockingApi,
        BlockingQueue,
        FunctionRoundReport,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex, mpsc};

        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let (tx, rx) = mpsc::channel();

        let mut api = BlockingApi {
            inner: api_inner,
            block_on,
            gate: BlockingGate {
                started_tx: tx.clone(),
                release: Arc::clone(&release),
            },
            list_calls: 0,
            status_calls: 0,
        };
        let mut queue = BlockingQueue {
            inner: queue_inner,
            block_on_queue: block_on == BlockOn::Queue,
            gate: BlockingGate {
                started_tx: tx,
                release: Arc::clone(&release),
            },
            poll_calls: 0,
        };

        let stop_worker = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            let mut fleet = FleetSignals::new(1_000);
            let report = actuator.run_round(&mut api, &mut queue, now, 1_000, &mut fleet, || {
                stop_worker.load(Ordering::Acquire)
            });
            (actuator, api, queue, report)
        });

        let _stage = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("round did not reach blocked call");
        stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        worker.join().expect("round worker panicked")
    }

    #[test]
    fn shutdown_stop_aborts_round_after_in_flight_call() {
        let t0 = Instant::now();

        // Already stopped before discovery: zero network calls.
        {
            let (mut api, mut queue) = make_three_pool_fixtures(t0, true, 4);
            let mut actuator = FunctionPoolActuator::new(false);
            let mut fleet = FleetSignals::new(1_000);
            let r = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || true);
            assert_eq!(r.discovered, 0);
            assert_eq!(r.samples_skipped, 0);
            assert_eq!(r.posts_sent, 0);
            assert!(api.scale_calls.is_empty());
            assert!(api.retire_calls.is_empty());
        }

        // Stop set during discovery: returns after that one call, no status/queue/scale/retire.
        {
            let (api_inner, queue_inner) = make_three_pool_fixtures(t0, true, 4);
            let (_, api, queue, report) = run_blocked_round(
                FunctionPoolActuator::new(false),
                api_inner,
                queue_inner,
                BlockOn::Discovery,
                t0,
            );
            assert_eq!(api.list_calls, 1);
            assert_eq!(api.status_calls, 0);
            assert_eq!(queue.poll_calls, 0);
            assert!(api.inner.scale_calls.is_empty());
            assert!(api.inner.retire_calls.is_empty());
            assert_eq!(report.samples_skipped, 0);
        }

        // Stop set during first status fetch across 3 pools: no further status/queue/scale/retire.
        {
            let (api_inner, queue_inner) = make_three_pool_fixtures(t0, true, 4);
            let (_, api, queue, report) = run_blocked_round(
                FunctionPoolActuator::new(false),
                api_inner,
                queue_inner,
                BlockOn::Status,
                t0,
            );
            assert_eq!(api.list_calls, 1);
            assert_eq!(api.status_calls, 1);
            assert_eq!(queue.poll_calls, 0);
            assert!(api.inner.scale_calls.is_empty());
            assert!(api.inner.retire_calls.is_empty());
            assert_eq!(report.samples_skipped, 0);
        }

        // Stop set during first queue poll across 3 pools: no further polls or posts.
        {
            let (api_inner, queue_inner) = make_three_pool_fixtures(t0, true, 4);
            let (_, api, queue, report) = run_blocked_round(
                FunctionPoolActuator::new(false),
                api_inner,
                queue_inner,
                BlockOn::Queue,
                t0,
            );
            assert_eq!(api.list_calls, 1);
            assert_eq!(api.status_calls, 3);
            assert_eq!(queue.poll_calls, 1);
            assert!(api.inner.scale_calls.is_empty());
            assert!(api.inner.retire_calls.is_empty());
            assert_eq!(report.samples_skipped, 0);
        }

        // Stop set during first scale POST across 3 pools: only 1 POST sent, and state stays
        // consistent so a follow-up round posts only the remaining 2 pools.
        {
            let (api_inner, queue_inner) = make_three_pool_fixtures(t0, true, 4);
            let (mut actuator, mut api, mut queue, report) = run_blocked_round(
                FunctionPoolActuator::new(false),
                api_inner,
                queue_inner,
                BlockOn::Scale,
                t0,
            );
            assert_eq!(report.posts_sent, 1);
            assert_eq!(api.inner.scale_calls.len(), 1);
            assert!(api.inner.retire_calls.is_empty());

            api.block_on = BlockOn::None;
            let t1 = t0 + Duration::from_secs(1);
            queue.inner.now = t1;
            let mut fleet = FleetSignals::new(2_000);
            let r2 = actuator.run_round(
                &mut api.inner,
                &mut queue.inner,
                t1,
                2_000,
                &mut fleet,
                || false,
            );
            assert_eq!(r2.posts_sent, 2);
            assert_eq!(api.inner.scale_calls.len(), 3);
        }

        // Stop set during first retire DELETE across 3 drained non-current pools: only 1 retire.
        {
            let (api_inner, queue_inner) = make_three_pool_fixtures(t0, false, 0);
            let (_, api, _, report) = run_blocked_round(
                FunctionPoolActuator::new(false),
                api_inner,
                queue_inner,
                BlockOn::Retire,
                t0,
            );
            assert_eq!(report.revisions_retired, 1);
            assert_eq!(api.inner.retire_calls.len(), 1);
        }
    }

    #[test]
    fn admission_held_scale_response_parsed_and_logged_once_per_hold() {
        // Parser accepts admission_held true/false and tolerates its absence.
        let held = parse_scale_response(
            br#"{"revision":1,"desired":1,"starting":1,"ready":0,"stopping":0,"admission_held":true}"#,
        )
        .unwrap();
        assert!(held.admission_held);
        assert_eq!(held.desired, 1);

        let not_held = parse_scale_response(
            br#"{"revision":1,"desired":0,"starting":0,"ready":0,"stopping":0,"admission_held":false}"#,
        )
        .unwrap();
        assert!(!not_held.admission_held);

        let omitted = parse_scale_response(
            br#"{"revision":1,"desired":1,"starting":0,"ready":1,"stopping":0}"#,
        )
        .unwrap();
        assert!(!omitted.admission_held);

        // Actuator logs a held decision once across consecutive held rounds, then logs again if a
        // later hold episode starts after the first clears.
        let t0 = Instant::now();
        let mut api = FakeApi::default();
        let func = make_fn(10, "admit-hold", 1, true, 950);
        let pool_id = func.pool_id();
        api.add_fn(
            func,
            RevisionReplicaStatus {
                revision: 1,
                desired: 1,
                starting: 1,
                ready: 0,
                stopping: 0,
                admission_held: false,
            },
        );
        let held_resp = RevisionReplicaStatus {
            revision: 1,
            desired: 1,
            starting: 1,
            ready: 0,
            stopping: 0,
            admission_held: true,
        };
        let cleared_resp = RevisionReplicaStatus {
            revision: 1,
            desired: 0,
            starting: 0,
            ready: 0,
            stopping: 0,
            admission_held: false,
        };
        api.push_scale_outcome(&pool_id, Ok(held_resp));
        api.push_scale_outcome(&pool_id, Ok(held_resp));
        api.push_scale_outcome(&pool_id, Ok(cleared_resp));
        api.push_scale_outcome(&pool_id, Ok(held_resp));

        let mut queue = FakeQueue::new(t0);
        queue.set(950, 0, 0);

        let mut actuator = FunctionPoolActuator::new(false);
        let mut fleet = FleetSignals::new(1_000);

        // Round 1: held -> logged once.
        let r1 = actuator.run_round(&mut api, &mut queue, t0, 1_000, &mut fleet, || false);
        assert_eq!(r1.posts_sent, 1);
        assert_eq!(actuator.held_logs_emitted(), 1);

        // Round 2: still held -> NOT logged again.
        let t1 = t0 + Duration::from_secs(1);
        queue.now = t1;
        let r2 = actuator.run_round(&mut api, &mut queue, t1, 2_000, &mut fleet, || false);
        assert_eq!(r2.posts_sent, 1);
        assert_eq!(actuator.held_logs_emitted(), 1);

        // Round 3: hold expired -> cleared, no held log.
        let t2 = t0 + Duration::from_secs(2);
        queue.now = t2;
        let r3 = actuator.run_round(&mut api, &mut queue, t2, 3_000, &mut fleet, || false);
        assert_eq!(r3.posts_sent, 1);
        assert_eq!(actuator.held_logs_emitted(), 1);

        // Round 4 (after refresh): new hold episode -> logged once more.
        let t3 = t2 + DEFAULT_FUNCTION_REFRESH_INTERVAL;
        queue.now = t3;
        let r4 = actuator.run_round(&mut api, &mut queue, t3, 13_000, &mut fleet, || false);
        assert_eq!(r4.posts_sent, 1);
        assert_eq!(actuator.held_logs_emitted(), 2);
    }
}
