//! HTTP API v1 request routing, payload parsing, authentication, and response formatting.
//!
//! Matches the locked Issue #4 API contract and `rvisor-sdk` JSON/plain-text schemas
//! while maintaining full compatibility with `acceptance_n2.rs`, `acceptance_i1.rs`,
//! and `rvisor-bench loadgen`.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::rpc::{JobSummary, WorkerSummary};
use rvisor_infra_log::{
    CreateOutcome, ExitOutcome, JobQueryStatus, JobReadyStatus, JobState, MAX_BATCH_WITHIN_MS,
    MIN_BATCH_WITHIN_MS, SHARD_SM_VERSION_V2, stage_trace,
};
use rvisor_infra_svid::{AttachTicketClaims, AttachTicketIssuer, AttachTicketKind};
use rvisor_protocol::constraints::{JobSchedulingConstraints, fields as constraint_fields};
use rvisor_protocol::{
    AffinityHint, Attempt, BINARY_VERSION, BINARY_VERSION_TAG, BlobClass, BlobId, BlobTag,
    CreateFlags, CreateMode, Digest, ExitReason, ExitRecord, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, PROTOCOL_VERSION, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId, ShardId, SnapshotMode,
    SnapshotParts, SnapshotRequest, SnapshotStatus, TerminateRequest, TerminateStatus, WorkerId,
    format_worker_id,
};

use crate::backend::{BackendError, LogBackend};
use crate::console;
use crate::constraints::{apply_constraints_selective, parse_scheduling_constraints_json};
use crate::cron::{self, CronTriggerStore};
use crate::directory::{CertificateKeySource, IngressDirectory, TenantAliasDirectory};
use crate::functions::{self, FunctionPoolStore};
use crate::http::{HttpRequest, HttpResponse, trim_ascii_ows};
use crate::internal_ingress::{
    self, IngressRemoteSigner, IngressWakeupHandler, SignRateLimiter, VersionWaiterSlots,
    WakeDemandTracker,
};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::membership_bridge::{MembershipApiBridge, MembershipApiError, MembershipWorkerView};
use crate::router_tokens::{RouterTokenStore, router_scope_forbidden};
use crate::routes_m5;
use crate::service_auth::{self, ServiceTokenStore};
use crate::spec::{ComposeError, InlineSpec, SpecStore, parse_argv, parse_env};
use crate::tenancy::{
    AuthIdentity, QuotaDenial, QuotaReservation, TenantRegistry, constant_time_eq, encode_hex,
    fill_random_bytes, salted_key_hash, scope_request_id_for_tenant,
};
use crate::tunnels;
use crate::worker_rpc::{send_snapshot_request, send_terminate_request};

pub(crate) const DEFAULT_TENANT_ID: u64 = 1;
/// Owner of every `bare` job: the fleet operator. `create_tenant` refuses 0, so no key holds it.
pub(crate) const OPERATOR_TENANT_ID: u64 = 0;
pub(crate) const DEFAULT_CPU_MILLIS: u32 = 1000;
pub(crate) const DEFAULT_MEMORY_MIB: u32 = 512;
const DEFAULT_MAX_PIDS: u32 = 256;
const DEFAULT_MAX_OPEN_FDS: u32 = 1024;
const DEFAULT_EGRESS_KBPS: u32 = 0;
pub(crate) const DEFAULT_DEADLINE_OFFSET_MS: u64 = 300_000;
pub(crate) const DEFAULT_WAIT_TIMEOUT_MS: u64 = 10_000;
/// Default wait-ready timeout for resuming/restoring a GPU sandbox from a snapshot
/// manifest when the caller omits `wait_timeout_ms` and the server uses the default
/// CPU wait timeout (Issue #1951; matches the warden's 180 s GPU resume stall limit).
const GPU_RESUME_WAIT_TIMEOUT_MS: u64 = 180_000;
pub(crate) const DEFAULT_TERMINATE_GRACE_MS: u32 = 5_000;
const TERMINATE_PLACE_SLICE_MS: u64 = 500;
const TERMINATE_NOT_FOUND_RETRY_MS: u64 = 2_000;

pub(crate) const VIVID_SANDBOX_ONLY: &str = "runtime `vivid` runs sandboxes only";
pub(crate) const VIVID_NO_CHECKPOINT: &str = "a `vivid` sandbox cannot be checkpointed yet";
pub(crate) const VIVID_NO_PORTS: &str =
    "runtime `vivid` does not support ports, tunnels, ingress routes or network aliases";
const VIVID_NO_POLICY: &str = "runtime `vivid` does not support network or egress policy";

pub(crate) const fn default_preemption(runtime: JobRuntime) -> PreemptionOutcome {
    match runtime {
        JobRuntime::Bare | JobRuntime::Vivid => PreemptionOutcome::Terminate,
        JobRuntime::Rvisor => PreemptionOutcome::Move,
    }
}

/// Salted SHA-256 hash of the legacy/admin `--api-key` so plaintext is never retained.
pub(crate) struct AdminKeyHash {
    salt: [u8; 16],
    hash: [u8; 32],
}

impl AdminKeyHash {
    pub(crate) fn from_plaintext(key: &str) -> Result<Self, String> {
        let mut salt = [0u8; 16];
        fill_random_bytes(&mut salt)?;
        let hash = salted_key_hash(&salt, key.as_bytes());
        Ok(Self { salt, hash })
    }

    pub(crate) fn verify(&self, candidate: &str) -> bool {
        let computed = salted_key_hash(&self.salt, candidate.as_bytes());
        constant_time_eq(&computed, &self.hash)
    }
}

/// Shared runtime state accessed by HTTP handler threads.
pub(crate) struct ApiState {
    pub(crate) backend: LogBackend,
    pub(crate) admin_key: Option<AdminKeyHash>,
    pub(crate) ingress_signer_key: Option<AdminKeyHash>,
    pub(crate) tenants: TenantRegistry,
    pub(crate) aliases: TenantAliasDirectory,
    pub(crate) ingress: IngressDirectory,
    pub(crate) certs: CertificateKeySource,
    pub(crate) service_tokens: ServiceTokenStore,
    pub(crate) router_tokens: RouterTokenStore,
    pub(crate) functions: std::sync::Arc<FunctionPoolStore>,
    pub(crate) workflows: crate::workflows::WorkflowStore,
    pub(crate) image_builds: crate::image_builds::ImageBuildStore,
    pub(crate) context_upload_limits: crate::image_build_contexts::ContextUploadLimits,
    pub(crate) context_upload_slots: crate::image_build_contexts::ContextUploadSlots,
    pub(crate) ingress_wakeup_handler: Option<std::sync::Arc<dyn IngressWakeupHandler>>,
    pub(crate) wake_demand: WakeDemandTracker,
    pub(crate) version_waiters: VersionWaiterSlots,
    pub(crate) ingress_remote_signer: Option<std::sync::Arc<dyn IngressRemoteSigner>>,
    pub(crate) ingress_sign_limiter: SignRateLimiter,
    pub(crate) cron_triggers: CronTriggerStore,
    pub(crate) membership: Option<MembershipApiBridge>,
    pub(crate) spec_store: Option<SpecStore>,
    pub(crate) worker_rpc_timeout: Duration,
    pub(crate) worker_mtls: Option<std::sync::Arc<crate::mtls::ApiMtlsConnector>>,
    pub(crate) terminate_wait_timeout: Duration,
    pub(crate) default_wait_timeout_ms: u64,
    pub(crate) enable_batch_tier: bool,
    pub(crate) stop: std::sync::Arc<AtomicBool>,
    pub(crate) attaches: console::AttachSlots,
    pub(crate) execs: crate::exec::ExecSlots,
    /// Key shared with workers that signs console requests (`rvisor_protocol::peer_auth`).
    pub(crate) peer_key: Option<ring::hmac::Key>,
    /// HMAC-SHA256 key deriving sandbox tunnel tokens (`--tunnel-token-key-file` or random).
    pub(crate) tunnel_token_key: ring::hmac::Key,
    /// Number of completed background tunnel reconciliation rounds.
    pub(crate) tunnel_watch_rounds: AtomicU64,
    /// Optional Ed25519 attach ticket issuer for `POST /v1/sandboxes/<id>/attach-ticket`.
    pub(crate) attach_ticket_issuer: Option<std::sync::Arc<AttachTicketIssuer>>,
    /// TTL (in ms) for issued attach tickets.
    pub(crate) attach_ticket_ttl_ms: u64,
    /// Optional edge address advertised in issued attach tickets.
    pub(crate) attach_ticket_edge_addr: Option<String>,
    /// Hold duration keeping a revision's desired count at least 1 after an admission.
    pub(crate) admission_hold: Duration,
    /// Warm admission validity window (`valid_for_ms`) returned when at least one replica is ready.
    pub(crate) admission_valid_ms: u64,
    /// Maximum age of an autoscaler queue sample before depth checks stop refusing admissions.
    pub(crate) admission_sample_stale: Duration,
    /// Optional wall-clock override (Unix ms) for deterministic admission hold/staleness tests.
    pub(crate) clock: Option<std::sync::Arc<dyn Fn() -> u64 + Send + Sync>>,
}

impl ApiState {
    pub(crate) fn now_unix_ms(&self) -> u64 {
        match &self.clock {
            Some(clock) => clock(),
            None => now_unix_ms(),
        }
    }
}

/// Dispatch one parsed HTTP request to its v1 route handler.
pub(crate) fn dispatch_request(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let is_frontend = req.path == "/v1/frontend" || req.path.starts_with("/v1/frontend/");
    let is_internal = req.path == "/v1/internal" || req.path.starts_with("/v1/internal/");
    let wants_json = is_frontend || is_internal || req.wants_json();

    if req.path == "/healthz" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET /healthz",
            );
        }
        return if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("status".into(), JsonValue::from("ok"));
            obj.insert("binary_version".into(), JsonValue::from(BINARY_VERSION));
            obj.insert(
                "binary_version_tag".into(),
                JsonValue::from(BINARY_VERSION_TAG),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        } else {
            HttpResponse::text(200, "OK", "ok\n".to_owned())
        };
    }

    if req.path == "/v1/version" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET /v1/version",
            );
        }
        return if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("binary_version".into(), JsonValue::from(BINARY_VERSION));
            obj.insert(
                "binary_version_tag".into(),
                JsonValue::from(BINARY_VERSION_TAG),
            );
            obj.insert(
                "protocol_version".into(),
                JsonValue::from(u64::from(PROTOCOL_VERSION)),
            );
            obj.insert(
                "record_version".into(),
                JsonValue::from(u64::from(RECORD_VERSION)),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        } else {
            HttpResponse::text(200, "OK", format!("{BINARY_VERSION_TAG}\n"))
        };
    }

    if internal_ingress::is_internal_signer_path(&req.path) {
        return internal_ingress::dispatch_internal_signer(req, state);
    }

    if req.path == "/v1/ingress/lookup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return routes_m5::dispatch_scoped_ingress_lookup(req, &scope, state);
    }

    if req.path == "/v1/internal/ingress/wakeup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return internal_ingress::dispatch_scoped_ingress_wakeup(req, &scope, state);
    }

    let auth = match authenticate_request(req, state, wants_json) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    if is_internal {
        return internal_ingress::dispatch_internal_admin(req, auth, state);
    }

    if is_frontend {
        return routes_m5::dispatch_frontend(req, auth, state);
    }

    if req.path == "/v1/tenants" || req.path.starts_with("/v1/tenants/") {
        return routes_m5::dispatch_tenants(req, auth, state, wants_json);
    }

    if req.path == "/v1/aliases" || req.path.starts_with("/v1/aliases/") {
        return routes_m5::dispatch_aliases(req, auth, state, wants_json);
    }

    if req.path == "/v1/triggers/cron" || req.path.starts_with("/v1/triggers/cron/") {
        return cron::dispatch_cron_triggers(req, auth, state);
    }

    if req.path == "/v1/ingress" || req.path.starts_with("/v1/ingress/") {
        return routes_m5::dispatch_ingress(req, auth, state);
    }
    if req.path.starts_with("/v1/services/")
        || req.path == "/v1/service-tokens"
        || req.path.starts_with("/v1/service-tokens/")
    {
        return service_auth::dispatch_services(req, auth, state);
    }
    if req.path == "/v1/functions" || req.path.starts_with("/v1/functions/") {
        return functions::dispatch_functions(req, auth, state);
    }

    if req.path == "/v1/workflows" || req.path.starts_with("/v1/workflows/") {
        return crate::workflows::dispatch_workflows(req, auth, state);
    }

    if req.path == "/v1/image-builds" || req.path.starts_with("/v1/image-builds/") {
        return crate::image_builds::dispatch_image_builds(req, auth, state);
    }

    if req.path == "/v1/sandboxes" {
        return match req.method.as_str() {
            "POST" => handle_create_sandbox(req, auth, state, wants_json),
            "GET" | "HEAD" => handle_list_sandboxes(auth, state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            ),
        };
    }

    if req.path == "/v1/workers" {
        if matches!(auth, AuthIdentity::Tenant(_)) {
            return HttpResponse::error(
                wants_json,
                403,
                "Forbidden",
                "forbidden",
                "tenant API keys cannot list cluster workers",
            );
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_list_workers(state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            ),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/snapshots/") {
        if rest.is_empty() || rest.contains('/') {
            return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
        }
        if req.method != "DELETE" {
            return HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use DELETE",
            );
        }
        return handle_delete_snapshot(rest, req, auth, state, wants_json);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/sandboxes/") {
        if rest.is_empty() {
            return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
        }
        if let Some((id_str, action)) = rest.split_once('/') {
            if action == "tunnels" || action.starts_with("tunnels/") {
                return tunnels::dispatch_sandbox_tunnels(
                    id_str, action, req, auth, state, wants_json,
                );
            }
            if action.contains('/') {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                );
            }
            return match action {
                "terminate" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_terminate(id_str, req, auth, state, wants_json)
                }
                "attach" | "output" => {
                    if req.method != "GET" {
                        return HttpResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use GET",
                        );
                    }
                    if action == "attach" {
                        console::handle_attach(id_str, req, auth, state, wants_json)
                    } else {
                        console::handle_output(id_str, req, auth, state, wants_json)
                    }
                }
                "attach-ticket" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_attach_ticket(id_str, req, auth, state, wants_json)
                }
                "snapshot" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_snapshot(id_str, req, auth, state, wants_json)
                }
                "exec" | "fork" => {
                    if req.method != "POST" {
                        return HttpResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    if action == "exec" {
                        return crate::exec::handle(id_str, req, auth, state, wants_json);
                    }
                    handle_fork(id_str, req, auth, state, wants_json)
                }
                _ => HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                ),
            };
        }

        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_sandbox(rest, auth, state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            ),
        };
    }

    HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route")
}

pub(crate) fn extract_bearer_token(req: &HttpRequest) -> Option<&str> {
    let mut auth_headers = req.headers_named("authorization");
    let raw = auth_headers.next()?;
    if auth_headers.next().is_some() {
        // Reject duplicate Authorization headers.
        return None;
    }
    let trimmed = trim_ascii_ows(raw);
    let (scheme, rest) = trimmed.split_once([' ', '\t'])?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = trim_ascii_ows(rest);
    if token.is_empty() || token.bytes().any(|b| b == b' ' || b == b'\t') {
        return None;
    }
    Some(token)
}

pub(crate) fn authenticate_request(
    req: &HttpRequest,
    state: &ApiState,
    wants_json: bool,
) -> Result<AuthIdentity, HttpResponse> {
    let has_admin = state.admin_key.is_some();
    let has_tenants = state.tenants.has_tenants();
    if !has_admin && !has_tenants {
        if let Some(token) = extract_bearer_token(req) {
            if let Some(ref signer_key) = state.ingress_signer_key
                && signer_key.verify(token)
            {
                return Err(HttpResponse::error(
                    wants_json,
                    403,
                    "Forbidden",
                    "forbidden",
                    "ingress signer token is restricted to internal cert fetch and signing endpoints",
                ));
            }
            if state.router_tokens.authenticate(token).is_some() {
                return Err(router_scope_forbidden(None));
            }
        }
        return Ok(AuthIdentity::Unauthenticated);
    }

    let unauthorized = || {
        HttpResponse::error(
            wants_json,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")
    };

    let Some(token) = extract_bearer_token(req) else {
        return Err(unauthorized());
    };

    if let Some(ref admin) = state.admin_key
        && admin.verify(token)
    {
        return Ok(AuthIdentity::Admin);
    }

    if let Some(tenant_id) = state.tenants.authenticate_token(token) {
        if let Some(rec) = state.tenants.get_tenant(tenant_id)
            && !rec.enabled
        {
            return Err(HttpResponse::error(
                wants_json,
                403,
                "Forbidden",
                "tenant_disabled",
                &format!("tenant {tenant_id} is disabled"),
            ));
        }
        return Ok(AuthIdentity::Tenant(tenant_id));
    }

    if let Some(ref signer_key) = state.ingress_signer_key
        && signer_key.verify(token)
    {
        return Err(HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "forbidden",
            "ingress signer token is restricted to internal cert fetch and signing endpoints",
        ));
    }

    if state.router_tokens.authenticate(token).is_some() {
        return Err(router_scope_forbidden(None));
    }

    Err(unauthorized())
}

#[cfg(test)]
fn is_authorized(req: &HttpRequest, expected_key: &str) -> bool {
    let Some(token) = extract_bearer_token(req) else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_key.as_bytes())
}

struct ParsedCreate {
    kind: JobKind,
    runtime: JobRuntime,
    request_id: Option<RequestId>,
    tenant_id: u64,
    explicit_tenant_id: bool,
    mode: CreateMode,
    clone: bool,
    job_id: Option<JobId>,
    spec_digest: Digest,
    manifest_digest: Digest,
    /// `image` is always kept; it names what to run when `inline_given` (for `rvisor` when
    /// `argv`, `env` or `tty` is present; for `vivid` whenever `image` is present).
    inline: InlineSpec,
    /// Inline spec composition is requested (`argv`/`env`/`tty` on `rvisor`, or `image` on `vivid`).
    inline_given: bool,
    tier: JobTier,
    within_ms: Option<Result<u64, String>>,
    preemption_outcome: PreemptionOutcome,
    explicit_preemption_outcome: bool,
    cpu_millis: u32,
    memory_mib: u32,
    shape_class: u32,
    policy_id: u32,
    egress_kbps: u32,
    deadline_unix_ms: Option<u64>,
    wait_ready: Option<bool>,
    wait_timeout_ms: Option<u64>,
    scheduling_constraints: Option<JobSchedulingConstraints>,
    explicit_vcpus: bool,
    explicit_ram_mib: bool,
}

impl Default for ParsedCreate {
    fn default() -> Self {
        Self {
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            request_id: None,
            tenant_id: DEFAULT_TENANT_ID,
            explicit_tenant_id: false,
            mode: CreateMode::Create,
            clone: false,
            job_id: None,
            spec_digest: [0u8; 32],
            manifest_digest: [0u8; 32],
            inline: InlineSpec::default(),
            inline_given: false,
            tier: JobTier::OnDemand,
            within_ms: None,
            preemption_outcome: PreemptionOutcome::Move,
            explicit_preemption_outcome: false,
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_mib: DEFAULT_MEMORY_MIB,
            shape_class: 0,
            policy_id: 0,
            egress_kbps: DEFAULT_EGRESS_KBPS,
            deadline_unix_ms: None,
            wait_ready: None,
            wait_timeout_ms: None,
            scheduling_constraints: None,
            explicit_vcpus: false,
            explicit_ram_mib: false,
        }
    }
}

enum CreateParseError {
    InvalidRequest(String),
    InvalidJobKind(String),
    UnsupportedJobKind(String),
    UnsupportedRuntime(String),
}

impl From<String> for CreateParseError {
    fn from(msg: String) -> Self {
        Self::InvalidRequest(msg)
    }
}

fn parse_create_request(req: &HttpRequest) -> Result<ParsedCreate, CreateParseError> {
    let mut out = ParsedCreate::default();

    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| {
            CreateParseError::InvalidRequest("request body must be valid UTF-8".to_owned())
        })?
        .trim();

    let content_is_json = req
        .headers_named("content-type")
        .any(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if !body_str.is_empty() {
        if body_str.starts_with('{') || content_is_json {
            parse_create_json(body_str, &mut out)?;
        } else {
            parse_create_kv(body_str, &mut out)?;
        }
    }

    if out.runtime == JobRuntime::Vivid {
        let mut seen = BTreeSet::new();
        for (key, _) in req.query_pairs() {
            if !matches!(key, "wait" | "wait_timeout_ms" | "stream_shell") {
                return Err(
                    format!("runtime `vivid` does not take the query parameter `{key}`").into(),
                );
            }
            if !seen.insert(key) {
                return Err(
                    format!("runtime `vivid` takes the query parameter `{key}` once").into(),
                );
            }
        }
        let policy =
            (out.policy_id != 0 || out.egress_kbps != 0).then_some(("network_policy", None));
        validate_sandbox_create(
            out.runtime,
            out.clone || out.mode == CreateMode::Resume || out.manifest_digest != [0; 32],
            out.explicit_preemption_outcome
                .then_some(out.preemption_outcome),
            policy.into_iter(),
        )?;
    }

    for hdr_key in req.headers_named("idempotency-key") {
        let trimmed = trim_ascii_ows(hdr_key);
        if !trimmed.is_empty() {
            let parsed_hdr = parse_request_id(trimmed)?;
            if let Some(existing) = out.request_id {
                if existing != parsed_hdr {
                    return Err(CreateParseError::InvalidRequest(
                        "conflicting `request_id` body field or duplicate `Idempotency-Key` headers"
                            .to_owned(),
                    ));
                }
            } else {
                out.request_id = Some(parsed_hdr);
            }
        }
    }

    if let Some(wait_q) = req.query_param("wait") {
        set_wait_option(
            out.runtime,
            &mut out.wait_ready,
            parse_bool_str(wait_q, "wait")?,
            "wait",
        )?;
    }
    if let Some(timeout_q) = req.query_param("wait_timeout_ms") {
        let timeout = timeout_q.trim().parse::<u64>().map_err(|_| {
            CreateParseError::InvalidRequest(format!("invalid wait_timeout_ms `{timeout_q}`"))
        })?;
        set_wait_option(
            out.runtime,
            &mut out.wait_timeout_ms,
            timeout,
            "wait_timeout_ms",
        )?;
    }

    if out.inline_given
        && (out.spec_digest != [0u8; 32]
            || out.manifest_digest != [0u8; 32]
            || out.mode == CreateMode::Resume
            || out.clone)
    {
        return Err(CreateParseError::InvalidRequest(
            "`argv`, `env` and `tty` cannot be combined with `spec_digest`, `manifest_digest` or `mode=resume`"
                .to_owned(),
        ));
    }

    if out.clone && out.manifest_digest == [0u8; 32] {
        return Err(CreateParseError::InvalidRequest(
            "manifest_digest is required when mode is `clone`".to_owned(),
        ));
    }
    match out.mode {
        CreateMode::Create => {
            if let Some(id) = out.job_id
                && !id.is_zero()
            {
                return Err(CreateParseError::InvalidRequest(
                    "job_id must be omitted when mode is `create`".to_owned(),
                ));
            }
        }
        CreateMode::Resume => {
            let Some(id) = out.job_id else {
                return Err(CreateParseError::InvalidRequest(
                    "job_id is required when mode is `resume`".to_owned(),
                ));
            };
            if id.is_zero() {
                return Err(CreateParseError::InvalidRequest(
                    "job_id must be non-zero when mode is `resume`".to_owned(),
                ));
            }
        }
    }

    Ok(out)
}

fn set_wait_option<T: PartialEq>(
    runtime: JobRuntime,
    slot: &mut Option<T>,
    value: T,
    key: &str,
) -> Result<(), String> {
    if runtime == JobRuntime::Vivid && slot.as_ref().is_some_and(|old| old != &value) {
        return Err(format!(
            "runtime `vivid` received conflicting values for `{key}`"
        ));
    }
    *slot = Some(value);
    Ok(())
}

fn validate_runtime_create(parsed: &mut ParsedCreate) -> Result<(), String> {
    match parsed.runtime {
        JobRuntime::Rvisor | JobRuntime::Vivid => {}
        JobRuntime::Bare => {
            if parsed.mode == CreateMode::Resume || parsed.manifest_digest != [0u8; 32] {
                return Err(
                    "a `bare` job has no snapshot: it cannot be resumed or start from a manifest"
                        .to_owned(),
                );
            }
            if parsed.spec_digest == [0u8; 32] {
                return Err("a `bare` job needs `spec_digest` naming its cold-boot spec".to_owned());
            }
            if parsed.explicit_tenant_id {
                return Err("a `bare` job belongs to the operator: omit `tenant_id`".to_owned());
            }
            if parsed.explicit_preemption_outcome
                && parsed.preemption_outcome != PreemptionOutcome::Terminate
            {
                return Err(
                    "a `bare` job cannot be moved or stopped: `preemption_outcome` is `terminate`"
                        .to_owned(),
                );
            }
        }
    }

    if !parsed.explicit_preemption_outcome {
        parsed.preemption_outcome = default_preemption(parsed.runtime);
    }
    Ok(())
}

/// `batch_start_deadline_unix_ms` for a create accepted at `now_ms`: `now_ms + within_ms` for
/// `JobTier::Batch`, `0` for every other tier.
pub(crate) fn batch_start_deadline(
    tier: JobTier,
    within_ms: Option<Result<u64, String>>,
    now_ms: u64,
) -> Result<u64, String> {
    match (tier, within_ms) {
        (JobTier::Batch, None) => Err("`within_ms` is required when tier is `batch`".to_owned()),
        (JobTier::Batch, Some(Err(msg))) => Err(msg),
        (JobTier::Batch, Some(Ok(ms)))
            if (MIN_BATCH_WITHIN_MS..=MAX_BATCH_WITHIN_MS).contains(&ms) =>
        {
            Ok(now_ms.saturating_add(ms))
        }
        (JobTier::Batch, Some(Ok(_))) => Err(format!(
            "`within_ms` must be between {MIN_BATCH_WITHIN_MS} and {MAX_BATCH_WITHIN_MS}"
        )),
        (JobTier::OnDemand | JobTier::Spot, Some(_)) => {
            Err("`within_ms` is only valid when tier is `batch`".to_owned())
        }
        (JobTier::OnDemand | JobTier::Spot, None) => Ok(0),
    }
}

/// `deadline_unix_ms` for a create accepted at `now_ms`.
///
/// Batch jobs may wait until `batch_start_deadline_unix_ms` before placement, so omitting
/// `deadline_unix_ms` gives them `DEFAULT_DEADLINE_OFFSET_MS` of start-up budget after that
/// start deadline rather than after `now_ms`. An explicit `deadline_unix_ms` earlier than
/// `batch_start_deadline_unix_ms` is rejected.
pub(crate) fn create_deadline(
    tier: JobTier,
    explicit_deadline_unix_ms: Option<u64>,
    batch_start_deadline_unix_ms: u64,
    now_ms: u64,
) -> Result<u64, String> {
    match tier {
        JobTier::Batch => match explicit_deadline_unix_ms {
            Some(d) if d < batch_start_deadline_unix_ms => {
                Err("`deadline_unix_ms` cannot precede `batch_start_deadline_unix_ms`".to_owned())
            }
            Some(d) => Ok(d),
            None => Ok(batch_start_deadline_unix_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS)),
        },
        JobTier::OnDemand | JobTier::Spot => Ok(explicit_deadline_unix_ms
            .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS))),
    }
}

impl ParsedCreate {
    fn parse_constraints(&mut self, obj: &JsonObject) -> Result<(), String> {
        if let Some(constraints) = parse_scheduling_constraints_json(obj)? {
            self.explicit_vcpus = get_non_null(obj, constraint_fields::VCPUS).is_some()
                || get_non_null(obj, constraint_fields::VCPUS_LIMIT).is_some();
            self.explicit_ram_mib = get_non_null(obj, constraint_fields::RAM_MIB).is_some()
                || get_non_null(obj, constraint_fields::RAM_MIB_LIMIT).is_some();
            self.scheduling_constraints = Some(constraints);
        }
        Ok(())
    }
}

pub(crate) fn validate_sandbox_create<'a>(
    runtime: JobRuntime,
    from_checkpoint: bool,
    preemption: Option<PreemptionOutcome>,
    fields: impl Iterator<Item = (&'a str, Option<&'a JsonObject>)>,
) -> Result<(), String> {
    if from_checkpoint {
        runtime_resumable(runtime)?;
    }
    if runtime == JobRuntime::Vivid {
        if matches!(
            preemption,
            Some(PreemptionOutcome::Stop | PreemptionOutcome::Move)
        ) {
            return Err(
                "runtime `vivid` cannot use preemption outcomes `stop` or `move`: a `vivid` sandbox cannot be checkpointed yet".to_owned(),
            );
        }
        for (key, object) in fields {
            let refusal = match key {
                "port" | "ports" | "exposed_ports" | "encrypted_ports" | "unencrypted_ports"
                | "h2_ports" | "tunnel" | "tunnels" | "ingress" | "ingress_routes" | "alias"
                | "name" | "hostname" => VIVID_NO_PORTS,
                "network_policy" | "net_policy" | "egress_policy" | "network_id" => VIVID_NO_POLICY,
                "mesh" | "meshes" | "mesh_ids" | "mesh_memberships" => {
                    "runtime `vivid` does not support mesh memberships"
                }
                "gpu" | "gpus" => "runtime `vivid` does not support gpu requests",
                "volumes" | "volume_mounts" => "runtime `vivid` does not support volumes",
                "spec" | "spec_digest" | "image_digest" | "argv" | "env" | "tty"
                | "stream_shell" => {
                    return Err(format!(
                        "runtime `vivid` selects its root only with `image` in this slice and does not take `{key}`"
                    ));
                }
                "manifest" | "snapshot_digest" | "preemption" => {
                    let canonical = if key == "preemption" {
                        "preemption_outcome"
                    } else {
                        "manifest_digest"
                    };
                    return Err(format!(
                        "runtime `vivid` does not take `{key}`; use `{canonical}`"
                    ));
                }
                "vcpus" | "ram_mib" => {
                    if let Some((member, _)) = object
                        .and_then(|obj| obj.iter().find(|(k, v)| *k != "requested" && !v.is_null()))
                    {
                        return Err(format!("runtime `vivid` does not take `{key}.{member}`"));
                    }
                    continue;
                }
                "runtime" | "kind" | "request_id" | "tenant_id" | "mode" | "job_id" | "image"
                | "manifest_digest" | "tier" | "within_ms" | "deadline_unix_ms"
                | "preemption_outcome" | "cpu_millis" | "memory_mib" | "shape_class"
                | "wait_ready" | "wait" | "wait_timeout_ms" | "sensitive" | "policy_id"
                | "egress_kbps" => continue,
                _ => return Err(format!("runtime `vivid` does not take `{key}`")),
            };
            return Err(refusal.to_owned());
        }
    }
    Ok(())
}

fn parse_create_json(body: &str, out: &mut ParsedCreate) -> Result<(), CreateParseError> {
    let val = parse_json(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "create body must be a JSON object".to_owned())?;

    if let Some(v) = get_non_null(obj, "runtime") {
        let s = v
            .as_str()
            .ok_or_else(|| "`runtime` must be a string (`rvisor`, `bare` or `vivid`)".to_owned())?;
        out.runtime = parse_job_runtime(s)?;
    }
    if get_non_null(obj, constraint_fields::GPU).is_some() {
        if out.runtime == JobRuntime::Vivid {
            return Err("runtime `vivid` does not support gpu requests"
                .to_owned()
                .into());
        }
        for (field, allowed) in [
            ("runtime", &["rvisor"][..]),
            ("kind", &["sandbox", "function"][..]),
        ] {
            if let Some(value) = get_non_null(obj, field).and_then(JsonValue::as_str)
                && !allowed.iter().any(|s| s.eq_ignore_ascii_case(value.trim()))
            {
                return Err(format!("gpu requires {field} to be {}", allowed.join(" or ")).into());
            }
        }
    }
    if let Some(v) = get_non_null(obj, "kind") {
        let Some(s) = v.as_str() else {
            return Err(CreateParseError::InvalidJobKind(
                "`kind` must be a string (`sandbox`)".to_owned(),
            ));
        };
        out.kind = parse_job_kind(s, out.runtime)?;
    }
    validate_sandbox_create(
        out.runtime,
        false,
        None,
        obj.iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.as_str(), v.as_object())),
    )?;
    if let Some(v) = get_non_null(obj, "request_id") {
        let s = v
            .as_str()
            .ok_or_else(|| "`request_id` must be a hex string".to_owned())?;
        out.request_id = Some(parse_request_id(s)?);
    }
    if let Some(v) = get_non_null(obj, "tenant_id") {
        out.tenant_id = v
            .as_u64()
            .ok_or_else(|| "`tenant_id` must be an unsigned integer".to_owned())?;
        out.explicit_tenant_id = true;
    }
    if let Some(v) = get_non_null(obj, "mode") {
        let s = v
            .as_str()
            .ok_or_else(|| "`mode` must be a string".to_owned())?;
        (out.mode, out.clone) = parse_create_mode(s)?;
    }
    if let Some(v) = get_non_null(obj, "job_id") {
        let s = v
            .as_str()
            .ok_or_else(|| "`job_id` must be a job id string (`job-...`)".to_owned())?;
        out.job_id = Some(parse_job_id(s)?);
    }
    if let Some(v) = get_non_null(obj, "spec_digest").or_else(|| get_non_null(obj, "spec")) {
        let s = v
            .as_str()
            .ok_or_else(|| "`spec_digest` must be a 64-char hex string".to_owned())?;
        out.spec_digest = parse_digest(s, "spec_digest")?;
    }
    if let Some(v) = get_non_null(obj, "manifest_digest")
        .or_else(|| get_non_null(obj, "manifest"))
        .or_else(|| get_non_null(obj, "snapshot_digest"))
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`manifest_digest` must be a 64-char hex string".to_owned())?;
        out.manifest_digest = parse_digest(s, "manifest_digest")?;
    }
    // `image_digest` is accepted and ignored; on `rvisor`, `image` without `argv`, `env` or `tty`
    // is also ignored. On `vivid`, `image` selects the job's root image.
    if let Some(v) = get_non_null(obj, "image") {
        let s = v
            .as_str()
            .ok_or_else(|| "`image` must be a string".to_owned())?;
        out.inline.image = Some(s.to_owned());
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(v) = get_non_null(obj, "argv") {
        out.inline.argv = parse_argv(v)?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "env") {
        out.inline.env = parse_env(v)?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "tty") {
        out.inline.tty = v
            .as_bool()
            .ok_or_else(|| "`tty` must be a boolean".to_owned())?;
        out.inline_given = true;
    }
    if let Some(v) = get_non_null(obj, "image_digest")
        && v.as_str().is_none()
    {
        return Err("`image_digest` must be a string".to_owned().into());
    }
    if let Some(v) = get_non_null(obj, "tier") {
        let s = v
            .as_str()
            .ok_or_else(|| "`tier` must be a string".to_owned())?;
        out.tier = parse_job_tier(s)?;
    }
    if let Some(v) = get_non_null(obj, "within_ms") {
        out.within_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`within_ms` must be an unsigned integer".to_owned()),
        );
    }
    if let Some(v) =
        get_non_null(obj, "preemption_outcome").or_else(|| get_non_null(obj, "preemption"))
    {
        let s = v
            .as_str()
            .ok_or_else(|| "`preemption_outcome` must be a string".to_owned())?;
        out.preemption_outcome = parse_preemption_outcome(s)?;
        out.explicit_preemption_outcome = true;
    }
    if let Some(v) = get_non_null(obj, "cpu_millis") {
        out.cpu_millis = parse_json_u32(v, "cpu_millis")?;
    }
    if let Some(v) = get_non_null(obj, "memory_mib") {
        out.memory_mib = parse_json_u32(v, "memory_mib")?;
    }
    if let Some(v) = get_non_null(obj, "max_pids") {
        let _ = parse_json_u32(v, "max_pids")?;
    }
    if let Some(v) = get_non_null(obj, "max_open_fds") {
        let _ = parse_json_u32(v, "max_open_fds")?;
    }
    if let Some(v) = get_non_null(obj, "egress_kbps") {
        out.egress_kbps = parse_json_u32(v, "egress_kbps")?;
    }
    if let Some(v) = get_non_null(obj, "shape_class") {
        out.shape_class = parse_json_u32(v, "shape_class")?;
    }
    if let Some(v) = get_non_null(obj, "policy_id") {
        out.policy_id = parse_json_u32(v, "policy_id")?;
    }
    if let Some(v) = get_non_null(obj, "deadline_unix_ms") {
        out.deadline_unix_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`deadline_unix_ms` must be an unsigned integer".to_owned())?,
        );
    }
    if let Some(v) = get_non_null(obj, "wait_ready").or_else(|| get_non_null(obj, "wait")) {
        out.wait_ready = Some(
            v.as_bool()
                .ok_or_else(|| "`wait_ready` must be a boolean".to_owned())?,
        );
    }
    if out.runtime == JobRuntime::Vivid
        && let Some(v) = get_non_null(obj, "wait")
    {
        let wait = v
            .as_bool()
            .ok_or_else(|| "`wait` must be a boolean".to_owned())?;
        set_wait_option(out.runtime, &mut out.wait_ready, wait, "wait")?;
    }
    if let Some(v) = get_non_null(obj, "wait_timeout_ms") {
        out.wait_timeout_ms = Some(
            v.as_u64()
                .ok_or_else(|| "`wait_timeout_ms` must be an unsigned integer".to_owned())?,
        );
    }
    out.parse_constraints(obj)?;
    Ok(())
}

fn parse_create_kv(body: &str, out: &mut ParsedCreate) -> Result<(), CreateParseError> {
    let kv = parse_kv_lines(body)?;
    if let Some(s) = kv.get("runtime") {
        out.runtime = parse_job_runtime(s)?;
    }
    if let Some(s) = kv.get("kind") {
        out.kind = parse_job_kind(s, out.runtime)?;
    }
    if out.runtime == JobRuntime::Vivid {
        let mut resources = JsonObject::new();
        for (key, value) in &kv {
            let parsed = match key.as_str() {
                "vcpus" | "ram_mib" => {
                    let v = parse_json(value).map_err(|e| format!("invalid `{key}`: {e}"))?;
                    if v.is_null() {
                        return Err(format!("invalid `{key}`: expected a resource value").into());
                    }
                    v
                }
                "sensitive" => JsonValue::from(parse_bool_str(value, key)?),
                "cpu_millis" | "memory_mib" => JsonValue::from(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid {key} `{value}`"))?,
                ),
                _ => continue,
            };
            resources.insert(key.clone(), parsed);
        }
        validate_sandbox_create(
            out.runtime,
            false,
            None,
            kv.keys()
                .map(|k| (k.as_str(), resources.get(k).and_then(JsonValue::as_object))),
        )?;
        out.parse_constraints(&resources)?;
    }
    if let Some(s) = kv.get("request_id") {
        out.request_id = Some(parse_request_id(s)?);
    }
    if let Some(s) = kv.get("tenant_id") {
        out.tenant_id = s
            .parse::<u64>()
            .map_err(|_| format!("invalid tenant_id `{s}`"))?;
        out.explicit_tenant_id = true;
    }
    if let Some(s) = kv.get("mode") {
        (out.mode, out.clone) = parse_create_mode(s)?;
    }
    if let Some(s) = kv.get("job_id") {
        out.job_id = Some(parse_job_id(s)?);
    }
    if let Some(s) = kv.get("spec_digest").or_else(|| kv.get("spec")) {
        out.spec_digest = parse_digest(s, "spec_digest")?;
    }
    if let Some(s) = kv
        .get("manifest_digest")
        .or_else(|| kv.get("manifest"))
        .or_else(|| kv.get("snapshot_digest"))
    {
        out.manifest_digest = parse_digest(s, "manifest_digest")?;
    }
    // `image_digest` is accepted and ignored; on `rvisor`, `image` without `argv`, `env` or `tty`
    // is also ignored. On `vivid`, `image` selects the job's root image.
    // `argv` and `env` take the JSON forms: `argv=["/bin/sh","-c","true"]`, `env={"K":"V"}`.
    if let Some(s) = kv.get("image") {
        out.inline.image = Some(s.clone());
        if out.runtime == JobRuntime::Vivid {
            out.inline_given = true;
        }
    }
    if let Some(s) = kv.get("argv") {
        let v = parse_json(s).map_err(|e| format!("invalid `argv`: {e}"))?;
        out.inline.argv = parse_argv(&v)?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("env") {
        let v = parse_json(s).map_err(|e| format!("invalid `env`: {e}"))?;
        out.inline.env = parse_env(&v)?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("tty") {
        out.inline.tty = parse_bool_str(s, "tty")?;
        out.inline_given = true;
    }
    if let Some(s) = kv.get("tier") {
        out.tier = parse_job_tier(s)?;
    }
    if let Some(s) = kv.get("within_ms") {
        out.within_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid within_ms `{s}`")),
        );
    }
    if let Some(s) = kv
        .get("preemption_outcome")
        .or_else(|| kv.get("preemption"))
    {
        out.preemption_outcome = parse_preemption_outcome(s)?;
        out.explicit_preemption_outcome = true;
    }
    if let Some(s) = kv.get("cpu_millis") {
        out.cpu_millis = s
            .parse::<u32>()
            .map_err(|_| format!("invalid cpu_millis `{s}`"))?;
    }
    if let Some(s) = kv.get("memory_mib") {
        out.memory_mib = s
            .parse::<u32>()
            .map_err(|_| format!("invalid memory_mib `{s}`"))?;
    }
    let _ = parse_optional_kv_u32(&kv, "max_pids", DEFAULT_MAX_PIDS)?;
    let _ = parse_optional_kv_u32(&kv, "max_open_fds", DEFAULT_MAX_OPEN_FDS)?;
    out.egress_kbps = parse_optional_kv_u32(&kv, "egress_kbps", DEFAULT_EGRESS_KBPS)?;
    if let Some(s) = kv.get("shape_class") {
        out.shape_class = s
            .parse::<u32>()
            .map_err(|_| format!("invalid shape_class `{s}`"))?;
    }
    if let Some(s) = kv.get("policy_id") {
        out.policy_id = s
            .parse::<u32>()
            .map_err(|_| format!("invalid policy_id `{s}`"))?;
    }
    if let Some(s) = kv.get("deadline_unix_ms") {
        out.deadline_unix_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid deadline_unix_ms `{s}`"))?,
        );
    }
    if let Some(s) = kv.get("wait_ready").or_else(|| kv.get("wait")) {
        out.wait_ready = Some(parse_bool_str(s, "wait_ready")?);
    }
    if out.runtime == JobRuntime::Vivid
        && let Some(s) = kv.get("wait")
    {
        set_wait_option(
            out.runtime,
            &mut out.wait_ready,
            parse_bool_str(s, "wait")?,
            "wait",
        )?;
    }
    if let Some(s) = kv.get("wait_timeout_ms") {
        out.wait_timeout_ms = Some(
            s.parse::<u64>()
                .map_err(|_| format!("invalid wait_timeout_ms `{s}`"))?,
        );
    }
    Ok(())
}

fn parse_optional_kv_u32(
    kv: &BTreeMap<String, String>,
    key: &str,
    default: u32,
) -> Result<u32, String> {
    match kv.get(key) {
        Some(s) => s.parse::<u32>().map_err(|_| format!("invalid {key} `{s}`")),
        None => Ok(default),
    }
}

pub(crate) fn get_non_null<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a JsonValue> {
    obj.get(key).filter(|v| !v.is_null())
}

pub(crate) fn parse_json_u32(val: &JsonValue, field: &str) -> Result<u32, String> {
    val.as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| format!("`{field}` must be an unsigned 32-bit integer"))
}

pub(crate) struct RoutedCreateResult {
    pub(crate) outcome: CreateOutcome,
    pub(crate) verified_dedup_status: Option<JobQueryStatus>,
}

pub(crate) const RESUME_MISSING_SNAPSHOT_MSG: &str =
    "manifest_digest is required to resume a stopped sandbox with no current snapshot";

pub(crate) fn is_resume_missing_manifest_error(msg: &str) -> bool {
    msg.starts_with("resume precondition failed")
        && msg.ends_with("a resume must name its manifest")
}

pub(crate) enum RoutedCreateError {
    RequestExpired(HttpResponse),
    ResumeMissingManifest(HttpResponse),
    Response(HttpResponse),
}

impl RoutedCreateError {
    pub(crate) fn into_response(self) -> HttpResponse {
        match self {
            Self::RequestExpired(resp)
            | Self::ResumeMissingManifest(resp)
            | Self::Response(resp) => resp,
        }
    }
}

pub(crate) fn served_job_policy(
    state: &ApiState,
    flags: CreateFlags,
) -> Result<(JobTier, PreemptionOutcome), &'static str> {
    match (flags.tier(), flags.preemption_outcome()) {
        (Ok(tier), Ok(outcome)) if tier != JobTier::Batch || state.enable_batch_tier => {
            Ok((tier, outcome))
        }
        _ => Err("the resumed job's tier or preemption outcome is not served by this API"),
    }
}

pub(crate) fn ensure_batch_tier_enabled(
    state: &ApiState,
    tier: JobTier,
    wants_json: bool,
) -> Result<(), HttpResponse> {
    match tier {
        JobTier::OnDemand | JobTier::Spot => Ok(()),
        JobTier::Batch if state.enable_batch_tier => Ok(()),
        JobTier::Batch => Err(HttpResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "unsupported_job_tier",
            "JobTier::Batch is disabled on this API front (--enable-batch-tier)",
        )),
    }
}

/// Shared batch-tier gate, shard routing, tenant request-ID scoping, quota reservation,
/// idempotency verification, and log append path for sandbox and function-replica creates.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_routed_create<F>(
    state: &ApiState,
    auth: AuthIdentity,
    mut job_req: JobCreateRequest,
    now_ms: u64,
    wants_json: bool,
    accept_ns: Option<u64>,
    mut requested_spec_digest: Digest,
    before_append: F,
) -> Result<RoutedCreateResult, RoutedCreateError>
where
    F: FnOnce(
        ShardId,
        RequestId,
        &QuotaReservation,
        &mut JobCreateRequest,
        &mut Digest,
    ) -> Result<(), HttpResponse>,
{
    let tier = job_req.flags.tier().map_err(|_| {
        RoutedCreateError::Response(HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            "invalid job tier",
        ))
    })?;
    ensure_batch_tier_enabled(state, tier, wants_json).map_err(RoutedCreateError::Response)?;

    let effective_tenant_id = job_req.tenant_id;
    let quota_mode = state.tenants.quota_mode_for(effective_tenant_id);
    // Route on the caller's request_id before tenant domain separation so routing stays
    // predictable while ShardLog.dedup stays isolated per tenant.
    let target_shard = state.backend.resolve_request_shard(&job_req, quota_mode);
    let log_request_id = match auth {
        AuthIdentity::Tenant(auth_tid) => scope_request_id_for_tenant(auth_tid, job_req.request_id),
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => job_req.request_id,
    };
    job_req.request_id = log_request_id;
    let shard_count = state.backend.shard_count();

    let reservation = state
        .tenants
        .try_reserve_create(
            effective_tenant_id,
            target_shard,
            log_request_id,
            tier,
            job_req.memory_mib,
            job_req.deadline_unix_ms,
            shard_count,
            now_ms,
            || state.backend.list_jobs_for_shard(target_shard).ok(),
            |jid| state.backend.query_job(jid).ok(),
        )
        .map_err(|denial| {
            RoutedCreateError::Response(quota_denial_response(&denial, wants_json))
        })?;

    before_append(
        target_shard,
        log_request_id,
        &reservation,
        &mut job_req,
        &mut requested_spec_digest,
    )
    .map_err(RoutedCreateError::Response)?;

    match state
        .backend
        .append_create_to_shard(target_shard, job_req, now_ms)
    {
        Ok(Ok(out)) => {
            if !out.deduplicated
                && let Some(accept_ns) = accept_ns
            {
                let committed_ns = stage_trace::stamp();
                stage_trace::emit_at("api_accept", out.job_id, accept_ns);
                stage_trace::emit_at("create_committed", out.job_id, committed_ns);
            }
            // Verify fail-closed on dedup before committing known_requests or replying.
            let dedup_status = if out.deduplicated {
                let queried = state.backend.query_job(out.job_id).map_err(|err| {
                    RoutedCreateError::Response(backend_unavailable_response(&err, wants_json))
                })?;
                let other_tenant = matches!(auth, AuthIdentity::Tenant(auth_tid)
                    if !queried.found
                        || queried.create_request.is_none_or(|r| r.tenant_id != auth_tid));
                let other_create = queried.create_request.is_some_and(|r| {
                    r.runtime != job_req.runtime
                        || (r.request_id == log_request_id
                            && spec_conflicts(
                                job_req.runtime,
                                r.spec_digest,
                                requested_spec_digest,
                            ))
                });
                if other_tenant || other_create {
                    return Err(RoutedCreateError::Response(request_id_conflict(wants_json)));
                }
                Some(queried)
            } else {
                None
            };
            reservation.commit(out.job_id, out.deduplicated);
            Ok(RoutedCreateResult {
                outcome: out,
                verified_dedup_status: dedup_status,
            })
        }
        Ok(Err(log_msg)) => {
            let resp = map_log_create_error(&log_msg, wants_json);
            if log_msg.starts_with("request expired:") {
                Err(RoutedCreateError::RequestExpired(resp))
            } else if is_resume_missing_manifest_error(&log_msg) {
                Err(RoutedCreateError::ResumeMissingManifest(resp))
            } else {
                Err(RoutedCreateError::Response(resp))
            }
        }
        Err(err) => Err(RoutedCreateError::Response(backend_unavailable_response(
            &err, wants_json,
        ))),
    }
}

fn handle_create_sandbox(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    create_sandbox(req, auth, state, wants_json, None)
}

/// The fields of a fork's body; each means what it means in a create.
const FORK_FIELDS: [&str; 8] = [
    "request_id",
    "tier",
    "preemption_outcome",
    "wait_ready",
    "wait_timeout_ms",
    "cpu_millis",
    "memory_mib",
    "spec_digest",
];

/// `POST /v1/sandboxes/<id>/fork`: a new sandbox from a fork snapshot of a running one, in one
/// request. It is a clone create in the parent's tenant and runtime whose manifest
/// `create_sandbox` takes from the parent right before the append. The body is a JSON object or
/// empty: the `key=value` lines a create also takes are refused as invalid JSON.
fn handle_fork(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let parent = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let q = match state.backend.query_job(parent) {
        Ok(q) => q,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };
    let record = q.create_request.filter(|r| {
        q.found
            && match auth {
                AuthIdentity::Tenant(tid) => r.tenant_id == tid,
                AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
            }
    });
    let Some(record) = record else {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {parent} not found"),
        );
    };
    let invalid =
        |msg: &str| HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg);
    if record.runtime == JobRuntime::Vivid {
        return invalid(VIVID_NO_CHECKPOINT);
    }
    if record.runtime == JobRuntime::Bare {
        return invalid("a `bare` job has no snapshot to fork from");
    }
    let Ok(body) = std::str::from_utf8(&req.body) else {
        return invalid("request body must be valid UTF-8");
    };
    let mut obj = match body.trim() {
        "" => JsonObject::new(),
        text => match parse_json(text) {
            Ok(JsonValue::Object(obj)) => obj,
            Ok(_) => return invalid("fork body must be a JSON object"),
            Err(e) => return invalid(&format!("invalid JSON: {e}")),
        },
    };
    if let Some(key) = obj.keys().find(|k| !FORK_FIELDS.contains(&k.as_str())) {
        return invalid(&format!(
            "unknown fork field `{key}`: a fork takes {}",
            FORK_FIELDS.join(", ")
        ));
    }
    obj.insert("tenant_id".into(), JsonValue::from(record.tenant_id));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_str(record.runtime)),
    );
    // Inherit the parent's spec_digest when the fork declares none so the child cannot
    // shed the parent's per-job net_policy or ColdBootOptions (Issue #1374).
    if get_non_null(&obj, "spec_digest").is_none() && record.spec_digest != [0u8; 32] {
        obj.insert(
            "spec_digest".into(),
            JsonValue::from(encode_hex(&record.spec_digest)),
        );
    }
    let mut create = req.clone();
    create.body = JsonValue::Object(obj).to_json_string().into_bytes();
    create_sandbox(
        &create,
        auth,
        state,
        wants_json,
        Some((parent, record.spec_digest)),
    )
}

/// Whether the job whose latest record is `record` is the child the fork `request_id` made: its
/// create claimed its manifest, and was that request. A request that resumed the child, or made
/// any other job, is not it.
fn made_by_fork(record: &JobCreateRequest, request_id: RequestId) -> bool {
    record.flags.claims_manifest() && record.creating_request_id() == request_id
}

/// A create, and with `fork_of` a fork of that job. A fork takes its snapshot after every check
/// made before the append, and the child's create record makes the manifest the tenant's as
/// the log applies it (`CreateFlags::claims_manifest`). A retry is deduplicated and applies
/// nothing: it returns the child, and a snapshot the tenant deleted in between stays deleted.
/// A request id the log finds on another job is a conflict only then, after a snapshot that
/// nobody comes to own.
fn create_sandbox(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
    fork_of: Option<(JobId, Digest)>,
) -> HttpResponse {
    let accept_ns = stage_trace::stamp();
    let parsed = parse_create_request(req);
    let wants_shell = req.query_param("stream_shell") == Some("1");
    if wants_shell
        && let Ok(p) = &parsed
        && let Err(msg) =
            validate_sandbox_create(p.runtime, false, None, [("stream_shell", None)].into_iter())
    {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }
    let stream_shell = wants_shell && console::console_upgrade_requested(req);
    if stream_shell && let Err(response) = console::attach_options(req, wants_json) {
        return response;
    }
    let mut parsed = match parsed {
        Ok(p) => p,
        Err(CreateParseError::InvalidRequest(msg)) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
        Err(CreateParseError::InvalidJobKind(msg)) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_kind", &msg);
        }
        Err(CreateParseError::UnsupportedJobKind(msg)) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_job_kind",
                &msg,
            );
        }
        Err(CreateParseError::UnsupportedRuntime(msg)) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_runtime",
                &msg,
            );
        }
    };
    // Rollout rule: every decoder of create records (log replicas, schedulers, API fronts) must run
    // a build that knows `Function`, `Workflow` and `Batch` before any such record is accepted, and
    // nothing may be downgraded once one is committed. An N-1 follower skips the record and its
    // sequence diverges; an N-1 scheduler stalls its poller; N-1 WAL replay refuses at startup.
    // Interim gate for `Batch`: `--enable-batch-tier`, off by default, turned on by the operator once
    // every log replica, scheduler and API front runs a build at or after `c468eec`.
    if let Err(resp) = ensure_batch_tier_enabled(state, parsed.tier, wants_json) {
        return resp;
    }
    let now_ms = now_unix_ms();
    let batch_start_deadline_unix_ms =
        match batch_start_deadline(parsed.tier, parsed.within_ms.take(), now_ms) {
            Ok(d) => d,
            Err(msg) => {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &msg,
                );
            }
        };
    let deadline_unix_ms = match create_deadline(
        parsed.tier,
        parsed.deadline_unix_ms,
        batch_start_deadline_unix_ms,
        now_ms,
    ) {
        Ok(d) => d,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    match (parsed.runtime, auth) {
        (JobRuntime::Rvisor | JobRuntime::Vivid, _) | (JobRuntime::Bare, AuthIdentity::Admin) => {}
        (JobRuntime::Bare, AuthIdentity::Tenant(_) | AuthIdentity::Unauthenticated) => {
            return HttpResponse::error(
                wants_json,
                403,
                "Forbidden",
                "forbidden_runtime",
                "runtime `bare` runs without isolation and is restricted to the admin API key",
            );
        }
    }
    if let Err(msg) = validate_runtime_create(&mut parsed) {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }

    let effective_tenant_id = match (parsed.runtime, auth) {
        (JobRuntime::Bare, _) => OPERATOR_TENANT_ID,
        (JobRuntime::Rvisor | JobRuntime::Vivid, AuthIdentity::Tenant(auth_tid)) => {
            if parsed.explicit_tenant_id && parsed.tenant_id != auth_tid {
                return HttpResponse::error(
                    wants_json,
                    403,
                    "Forbidden",
                    "tenant_mismatch",
                    "request tenant_id does not match authenticated API key tenant",
                );
            }
            auth_tid
        }
        (
            JobRuntime::Rvisor | JobRuntime::Vivid,
            AuthIdentity::Admin | AuthIdentity::Unauthenticated,
        ) => parsed.tenant_id,
    };

    // Fail-closed tenant isolation on resume before hitting the shard log (B5).
    let resumed = match (parsed.mode, parsed.job_id) {
        (CreateMode::Resume, Some(id)) => match resume_target(state, auth, id) {
            Ok(Some(t)) => Some(t),
            Ok(None) => {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    &format!("sandbox {} not found", id),
                );
            }
            Err(err) => return backend_unavailable_response(&err, wants_json),
        },
        _ => None,
    };

    let specs = match (parsed.inline_given, &state.spec_store) {
        (false, _) => None,
        (true, Some(specs)) => Some(specs),
        (true, None) => {
            let msg = if parsed.runtime == JobRuntime::Vivid {
                "this API has no blob store (`--blob-dir`): cannot resolve `image`"
            } else {
                "this API has no blob store (`--blob-dir`): create with `spec_digest`"
            };
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "inline_spec_unavailable",
                msg,
            );
        }
    };

    let raw_request_id = parsed.request_id.unwrap_or_else(generate_request_id);
    let mut job_req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: parsed.kind,
        runtime: parsed.runtime,
        shape_class: parsed.shape_class,
        tenant_id: effective_tenant_id,
        request_id: raw_request_id,
        manifest_digest: parsed.manifest_digest,
        spec_digest: parsed.spec_digest,
        cpu_millis: parsed.cpu_millis,
        memory_mib: parsed.memory_mib,
        deadline_unix_ms,
        flags: CreateFlags::new(parsed.mode, parsed.tier, parsed.preemption_outcome, false),
        policy_id: parsed.policy_id,
        affinity_hint: AffinityHint::default(),
        job_id: parsed.job_id.unwrap_or(JobId::ZERO),
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    if let Some(ref constraints) = parsed.scheduling_constraints
        && let Err(msg) = apply_constraints_selective(
            constraints,
            parsed.explicit_vcpus,
            parsed.explicit_ram_mib,
            &mut job_req,
        )
    {
        return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
    }
    let mut missing_snapshot = false;
    let mut source_spec_digest: Option<Digest> =
        fork_of.map(|(_, d)| d).filter(|&d| d != [0u8; 32]);
    if fork_of.is_some()
        && !parsed.inline_given
        && job_req.spec_digest == [0u8; 32]
        && let Some(parent_digest) = source_spec_digest
    {
        parsed.spec_digest = parent_digest;
        job_req.spec_digest = parent_digest;
    }
    if let Some(t) = resumed {
        if t.prev.spec_digest != [0u8; 32] {
            source_spec_digest = Some(t.prev.spec_digest);
        }
        missing_snapshot = t.missing_current_snapshot(&job_req);
        job_req = match t.apply(job_req) {
            Ok(req) => req,
            Err(refusal) => return not_resumable_response(refusal, wants_json),
        };
    }
    // Issue #1374: submit-time validation of ColdBootOptions::net_policy (8192-byte cap,
    // `RVNP` magic, version 1) and fail-closed policy inheritance on fork/resume when a
    // replacement spec declares no net_policy of its own.
    let mut inherited_policy_spec: Option<crate::spec::ComposedSpec> = None;
    if job_req.runtime == JobRuntime::Rvisor
        && let Some(spec_store) = &state.spec_store
    {
        let mut child_spec = if job_req.spec_digest != [0u8; 32] {
            match spec_store.validate_stored_net_policy(job_req.spec_digest) {
                Ok(spec) => spec,
                Err(err) => return compose_error_response(err, wants_json),
            }
        } else {
            None
        };
        if let Some(parent_digest) = source_spec_digest
            && parent_digest != job_req.spec_digest
        {
            let parent_policy = match spec_store.validate_stored_net_policy(parent_digest) {
                Ok(spec) => spec.and_then(|s| s.options.net_policy),
                Err(err) => return compose_error_response(err, wants_json),
            };
            if let Some(parent_policy) = parent_policy {
                if parsed.inline_given {
                    if parsed.inline.net_policy.is_none() {
                        parsed.inline.net_policy = Some(parent_policy);
                    }
                } else if job_req.spec_digest != [0u8; 32] {
                    match child_spec.take() {
                        Some(spec) if spec.options.net_policy.is_none() => {
                            let composed = match spec_store.with_net_policy(&spec, parent_policy) {
                                Ok(c) => c,
                                Err(err) => return compose_error_response(err, wants_json),
                            };
                            parsed.spec_digest = composed.id.digest;
                            job_req.spec_digest = composed.id.digest;
                            inherited_policy_spec = Some(composed);
                        }
                        Some(_) => {}
                        None => {
                            return HttpResponse::error(
                                wants_json,
                                400,
                                "Bad Request",
                                "invalid_request",
                                "cannot inherit parent `net_policy` into an unknown `spec_digest`",
                            );
                        }
                    }
                }
            }
        }
    }
    match manifest_allowed(state, &job_req) {
        Ok(true) => {}
        Ok(false) => {
            return HttpResponse::error(
                wants_json,
                404,
                "Not Found",
                "not_found",
                &manifest_not_found(&job_req.manifest_digest),
            );
        }
        Err(err) => return backend_unavailable_response(&err, wants_json),
    }
    let effective_tenant_id = job_req.tenant_id;
    let (tier, preemption) = match served_job_policy(state, job_req.flags) {
        Ok(policy) => policy,
        Err(msg) => {
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "unsupported_tier",
                msg,
            );
        }
    };

    let mut fork_request_id = None;
    let submitted = match submit_routed_create(
        state,
        auth,
        job_req,
        now_ms,
        wants_json,
        Some(accept_ns),
        parsed.spec_digest,
        |target_shard, log_request_id, reservation, job_req, requested_spec_digest| {
            if let Some((parent, _)) = fork_of {
                fork_request_id = Some(log_request_id);
                // A front that remembers the child names its manifest again and pauses nothing.
                // Only the request that took the snapshot claims it, so a retry the log does
                // not deduplicate cannot give a deleted snapshot back.
                job_req.manifest_digest = match state.tenants.known_request_job(
                    target_shard,
                    effective_tenant_id,
                    log_request_id,
                    now_ms,
                ) {
                    Some(child) => state
                        .backend
                        .query_job(child)
                        .map_err(|err| backend_unavailable_response(&err, wants_json))?
                        .create_request
                        .filter(|r| made_by_fork(r, log_request_id))
                        .map(|r| r.manifest_digest)
                        .ok_or_else(|| request_id_conflict(wants_json))?,
                    None => {
                        job_req.flags = job_req.flags.with_claims_manifest(true);
                        snapshot_job(parent, SnapshotMode::Fork, auth, state, false)
                            .map_err(|err| snapshot_error_response(parent, err, wants_json))?
                            .manifest
                            .digest
                    }
                };
            }
            if let (Some(spec_store), Some(composed)) =
                (&state.spec_store, inherited_policy_spec.take())
                && state
                    .tenants
                    .known_request_job(target_shard, effective_tenant_id, log_request_id, now_ms)
                    .is_none()
            {
                spec_store
                    .put(&composed)
                    .map_err(|err| spec_store_unavailable(&err, wants_json))?;
            }
            if let Some(specs) = specs {
                let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
                let spec = specs
                    .compose(std::mem::take(&mut parsed.inline), raw_id_allowed, |id| {
                        state
                            .image_builds
                            .tenant_owns_built_image(effective_tenant_id, id)
                    })
                    .map_err(|err| compose_error_response(err, wants_json))?;
                parsed.spec_digest = spec.id.digest;
                job_req.spec_digest = spec.id.digest;
                *requested_spec_digest = spec.id.digest;
                match state.tenants.known_request_job(
                    target_shard,
                    effective_tenant_id,
                    log_request_id,
                    now_ms,
                ) {
                    Some(job) => {
                        let recorded = state
                            .backend
                            .query_job(job)
                            .map_err(|err| backend_unavailable_response(&err, wants_json))?
                            .create_request
                            .map(|r| r.spec_digest);
                        if recorded
                            .is_some_and(|d| spec_conflicts(job_req.runtime, d, parsed.spec_digest))
                        {
                            return Err(request_id_conflict(wants_json));
                        }
                    }
                    None => {
                        if !reservation.is_charged()
                            && let Err(denial) = state
                                .tenants
                                .charge_create_rate(effective_tenant_id, parsed.tier)
                        {
                            return Err(quota_denial_response(&denial, wants_json));
                        }
                        specs
                            .put(&spec)
                            .map_err(|err| spec_store_unavailable(&err, wants_json))?;
                    }
                }
            }
            Ok(())
        },
    ) {
        Ok(res) => res,
        Err(RoutedCreateError::ResumeMissingManifest(_)) if missing_snapshot => {
            return not_resumable_response(RESUME_MISSING_SNAPSHOT_MSG, wants_json);
        }
        Err(err) => return err.into_response(),
    };
    let (outcome, verified_dedup_status) = (submitted.outcome, submitted.verified_dedup_status);

    if let Some(fork_request_id) = fork_request_id
        && outcome.deduplicated
    {
        // A retry applies nothing, so a snapshot the tenant deleted since stays deleted.
        let forked = verified_dedup_status
            .as_ref()
            .and_then(|q| q.create_request)
            .is_some_and(|r| made_by_fork(&r, fork_request_id));
        if !forked {
            return request_id_conflict(wants_json);
        }
    }

    let (status_code, reason) = if outcome.deduplicated {
        (200, "OK")
    } else {
        (201, "Created")
    };

    let spec_digest = verified_dedup_status
        .as_ref()
        .and_then(|q| q.create_request)
        .map_or(parsed.spec_digest, |r| r.spec_digest);

    let effective_gpu_count = verified_dedup_status
        .as_ref()
        .and_then(|q| q.create_request)
        .map_or(job_req.gpu_count, |r| r.gpu_count);
    let has_manifest = job_req.manifest_digest != [0; 32]
        || fork_of.is_some()
        || verified_dedup_status
            .as_ref()
            .and_then(|q| q.create_request)
            .is_some_and(|r| r.manifest_digest != [0; 32]);
    let wait_ready = stream_shell || parsed.wait_ready.unwrap_or(false);
    let wait_timeout_ms = parsed.wait_timeout_ms.unwrap_or_else(|| {
        default_wait_ready_timeout_ms(
            state.default_wait_timeout_ms,
            effective_gpu_count,
            has_manifest,
        )
    });

    if wait_ready {
        let ready_status =
            match state
                .backend
                .wait_ready(outcome.job_id, wait_timeout_ms, &state.stop)
            {
                Ok(st) => st,
                Err(err) => return backend_unavailable_response(&err, wants_json),
            };

        if !ready_status.ready
            && (ready_status.failed_code != 0 || !ready_status.failed_message.is_empty())
        {
            return spawn_failed_response(
                wants_json,
                outcome.job_id,
                ready_status.failed_code,
                &ready_status.failed_message,
            );
        }

        if stream_shell && ready_status.ready {
            let id = outcome.job_id.to_string();
            let response = console::handle_attach(&id, req, auth, state, wants_json);
            if response.upgrade.is_some() {
                return response.with_header("X-Rvisor-Job-Id", id);
            }
            // Creation succeeded. Return its ID so the client can retry attach or terminate it.
        }

        let (runtime, tier, preemption, batch_deadline) = if outcome.deduplicated {
            let dedup_create_req = verified_dedup_status
                .and_then(|q| q.create_request)
                .or_else(|| {
                    state
                        .backend
                        .query_job(outcome.job_id)
                        .ok()
                        .and_then(|q| q.create_request)
                });
            dedup_create_req.map_or((parsed.runtime, tier, preemption, 0), |r| {
                (
                    r.runtime,
                    r.flags.tier().unwrap_or(tier),
                    r.flags.preemption_outcome().unwrap_or(preemption),
                    r.batch_start_deadline_unix_ms,
                )
            })
        } else {
            (
                parsed.runtime,
                tier,
                preemption,
                job_req.batch_start_deadline_unix_ms,
            )
        };

        let view = SandboxView::from_ready_status(
            &ready_status,
            Some(runtime),
            Some(tier),
            Some(preemption),
        )
        .with_spec_digest(spec_digest)
        .with_batch_start_deadline(batch_deadline);
        return format_sandbox_response(&view, status_code, reason, wants_json, false);
    }

    let view = if outcome.deduplicated {
        if let Some(q) = verified_dedup_status {
            SandboxView::from_query_status(&q)
        } else {
            match state.backend.query_job(outcome.job_id) {
                Ok(q) if q.found => SandboxView::from_query_status(&q),
                Ok(_) => SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption)
                    .with_spec_digest(spec_digest),
                Err(err) => return backend_unavailable_response(&err, wants_json),
            }
        }
    } else {
        SandboxView::pending(outcome.job_id, parsed.runtime, tier, preemption)
            .with_spec_digest(spec_digest)
            .with_batch_start_deadline(job_req.batch_start_deadline_unix_ms)
    };

    format_sandbox_response(&view, status_code, reason, wants_json, false)
}

/// Both a recorded create and its retry name a spec, and not the same one.
pub(crate) fn names_other_spec(recorded: Digest, requested: Digest) -> bool {
    recorded != [0u8; 32] && requested != [0u8; 32] && recorded != requested
}

/// Whether a deduplicated retry conflicts with the recorded spec digest.
///
/// For `vivid`, zero-spec (worker-configured image) and named-image creates select different roots,
/// so any mismatch between `recorded` and `requested` is a conflict.
fn spec_conflicts(runtime: JobRuntime, recorded: Digest, requested: Digest) -> bool {
    if runtime == JobRuntime::Vivid {
        recorded != requested
    } else {
        names_other_spec(recorded, requested)
    }
}

pub(crate) fn request_id_conflict(wants_json: bool) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        409,
        "Conflict",
        "request_id_conflict",
        "request_id conflicts with an existing sandbox",
    )
}

pub(crate) fn compose_error_response(err: ComposeError, wants_json: bool) -> HttpResponse {
    match err {
        ComposeError::Invalid(msg) => {
            HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg)
        }
        ComposeError::UnknownImage => HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "unknown_image",
            "`image` is not an image alias or the 66-hex id of a stored blob",
        ),
        ComposeError::Store(err) => spec_store_unavailable(&err, wants_json),
    }
}

pub(crate) fn spec_store_unavailable(
    err: &rvisor_blob::BlobError,
    wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "spec_store_unavailable",
        &err.to_string(),
    )
}

fn handle_attach_ticket(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let Some(ref issuer) = state.attach_ticket_issuer else {
        return HttpResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "attach_tickets_disabled",
            "direct attach ticket issuance is not configured on this API server",
        );
    };

    let body = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "request body must be valid UTF-8",
            );
        }
    };
    let mut kind = AttachTicketKind::Pty;
    if !body.is_empty() {
        let val = match parse_json(body) {
            Ok(v) => v,
            Err(e) => {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("invalid JSON: {e}"),
                );
            }
        };
        let Some(obj) = val.as_object() else {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "attach-ticket body must be a JSON object",
            );
        };
        if let Some(v) = get_non_null(obj, "kind") {
            let Some(k) = v.as_str() else {
                return HttpResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`kind` must be a string (`pty` or `exec`)",
                );
            };
            kind = match k {
                "pty" => AttachTicketKind::Pty,
                "exec" => AttachTicketKind::Exec,
                other => {
                    return HttpResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &format!("invalid attach ticket kind `{other}`: expected `pty` or `exec`"),
                    );
                }
            };
        }
        if let Some(v) = get_non_null(obj, "offset")
            && v.as_u64().is_none()
        {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "`offset` must be a non-negative integer",
            );
        }
        if let Some(v) = get_non_null(obj, "kill_on_close")
            && v.as_bool().is_none()
        {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "`kill_on_close` must be a boolean",
            );
        }
    }

    let status = match state.backend.query_job(job_id) {
        Ok(st) => st,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };
    let owned = status.create_request.is_some_and(|r| match auth {
        AuthIdentity::Tenant(tid) => r.tenant_id == tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
    });
    if !status.found || !owned {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    let Some(placement) = (status.state == JobState::Placed)
        .then_some(status.placement)
        .flatten()
    else {
        return HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!(
                "sandbox {} is {}",
                job_id,
                sandbox_state_str(status.state, status.exit.map(|e| e.reason))
            ),
        );
    };

    let (target_addr, target_kind) = if let Some(ref edge_addr) = state.attach_ticket_edge_addr {
        (edge_addr.clone(), "edge")
    } else {
        let worker = match resolve_worker(job_id, &placement, state) {
            Ok(w) => w,
            Err(WorkerLookupError::Backend(err)) => {
                return backend_unavailable_response(&err, wants_json);
            }
            Err(WorkerLookupError::NotFound(msg)) => {
                return HttpResponse::error(
                    wants_json,
                    503,
                    "Service Unavailable",
                    "worker_not_found",
                    &msg,
                );
            }
        };
        (worker.listen_addr, "worker")
    };

    let mut session_bytes = [0u8; 16];
    if let Err(msg) = fill_random_bytes(&mut session_bytes) {
        return HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "internal_error",
            &msg,
        );
    }
    let session_id = u128::from_be_bytes(session_bytes);
    let session_id_hex = format!("{session_id:032x}");
    let tenant_id = status
        .create_request
        .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
    let now_ms = now_unix_ms();
    let exp_unix_ms = now_ms.saturating_add(state.attach_ticket_ttl_ms);

    let claims = AttachTicketClaims {
        job_id,
        tenant_id,
        epoch: placement.epoch,
        kind,
        session_id,
        target_addr: target_addr.clone(),
        issued_at_unix_ms: now_ms,
        exp_unix_ms,
    };
    let ticket = match issuer.issue(&claims) {
        Ok(t) => t,
        Err(err) => {
            return HttpResponse::error(
                wants_json,
                500,
                "Internal Server Error",
                "ticket_issue_failed",
                &err.to_string(),
            );
        }
    };

    let fallback_attach_url = format!("/v1/sandboxes/{}/attach", job_id);
    let mut obj = JsonObject::new();
    obj.insert("ticket".into(), JsonValue::from(ticket));
    obj.insert("target_addr".into(), JsonValue::from(target_addr));
    obj.insert("target_kind".into(), JsonValue::from(target_kind));
    obj.insert("session_id".into(), JsonValue::from(session_id_hex));
    obj.insert("expires_at_unix_ms".into(), JsonValue::from(exp_unix_ms));
    obj.insert(
        "fallback_attach_url".into(),
        JsonValue::from(fallback_attach_url),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_delete_snapshot(
    manifest_hex: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let digest = match parse_digest(manifest_hex, "manifest_digest") {
        Ok(d) if d != [0u8; 32] => d,
        Ok(_) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_manifest_digest",
                "manifest_digest must be non-zero",
            );
        }
        Err(msg) => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_manifest_digest",
                &msg,
            );
        }
    };

    let tenant_id = match auth {
        AuthIdentity::Tenant(tid) => tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => match req.query_param("tenant_id") {
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(tid) => tid,
                Err(_) => {
                    return HttpResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "query parameter `tenant_id` must be an unsigned integer",
                    );
                }
            },
            None => DEFAULT_TENANT_ID,
        },
    };

    match state.backend.remove_manifest_owner(tenant_id, digest) {
        Ok(Ok(true)) => {
            let hex = hex_string(&digest);
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("deleted".into(), JsonValue::from(true));
                obj.insert("manifest_digest".into(), JsonValue::from(hex));
                HttpResponse::json(200, "OK", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(200, "OK", format!("deleted {hex}\n"))
            }
        }
        Ok(Ok(false)) => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "snapshot_not_found",
            &manifest_not_found(&digest),
        ),
        Ok(Err(msg)) => {
            HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg)
        }
        Err(err) => backend_unavailable_response(&err, wants_json),
    }
}

fn handle_snapshot(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let mode = match parse_snapshot_mode(req) {
        Ok(Some(m)) => m,
        Ok(None) => {
            if let Err(err) = snapshot_target(job_id, auth, state) {
                return snapshot_error_response(job_id, err, wants_json);
            }
            return HttpResponse::error(
                wants_json,
                501,
                "Not Implemented",
                "not_implemented",
                "snapshot modes `template` and `pass` are not served by the API yet",
            );
        }
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    let ok = match execute_snapshot(job_id, mode, auth, state) {
        Ok(ok) => ok,
        Err(err) => return snapshot_error_response(job_id, err, wants_json),
    };
    let digest = hex_string(&ok.manifest.digest);
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("mode".into(), JsonValue::from(snapshot_mode_str(mode)));
        obj.insert("snapshot_id".into(), JsonValue::from(digest.as_str()));
        obj.insert("manifest_digest".into(), JsonValue::from(digest));
        obj.insert(
            "captured_parts".into(),
            JsonValue::from(u64::from(ok.captured_parts.0)),
        );
        HttpResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        HttpResponse::text(
            200,
            "OK",
            format!(
                "job_id={}\nmode={}\nsnapshot_id={digest}\nmanifest_digest={digest}\ncaptured_parts={}\n",
                job_id,
                snapshot_mode_str(mode),
                ok.captured_parts.0
            ),
        )
    }
}

/// `fork` (keep running, the default) or `stop`; `None` for the SDK's `template` and `pass`.
fn parse_snapshot_mode(req: &HttpRequest) -> Result<Option<SnapshotMode>, String> {
    let body = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    let raw = if body.is_empty() {
        None
    } else if body.starts_with('{') {
        let val = parse_json(body).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "snapshot body must be a JSON object".to_owned())?;
        match get_non_null(obj, "mode") {
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| "`mode` must be a string".to_owned())?
                    .to_owned(),
            ),
            None => None,
        }
    } else {
        parse_kv_lines(body)?.get("mode").cloned()
    };
    match raw
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("fork") => Ok(Some(SnapshotMode::Fork)),
        Some("stop") => Ok(Some(SnapshotMode::Stop)),
        Some("template" | "pass") => Ok(None),
        Some(other) => Err(format!(
            "invalid snapshot mode `{other}`: expected `fork` (keep running) or `stop`"
        )),
    }
}

pub(crate) const fn snapshot_mode_str(mode: SnapshotMode) -> &'static str {
    match mode {
        SnapshotMode::Fork => "fork",
        SnapshotMode::Stop => "stop",
        SnapshotMode::Pass => "pass",
        SnapshotMode::Move => "move",
    }
}

pub(crate) fn snapshot_error_response(
    job_id: JobId,
    err: SnapshotOpError,
    wants_json: bool,
) -> HttpResponse {
    let id = job_id.to_string();
    match err {
        SnapshotOpError::NotCheckpointable => {
            not_resumable_response(VIVID_NO_CHECKPOINT, wants_json)
        }
        SnapshotOpError::NotFound => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {id} not found"),
        ),
        SnapshotOpError::NotRunning(st) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {id} is {st}"),
        ),
        SnapshotOpError::Refused(status, msg) => {
            let (code, reason, error) = match status {
                SnapshotStatus::Committed | SnapshotStatus::Failed => {
                    (500, "Internal Server Error", "snapshot_failed")
                }
                SnapshotStatus::NotFound => (409, "Conflict", "worker_job_not_found"),
                SnapshotStatus::AlreadyExited => (409, "Conflict", "not_running"),
                SnapshotStatus::StaleTerm => (409, "Conflict", "stale_term"),
            };
            HttpResponse::error(wants_json, code, reason, error, &msg)
        }
        SnapshotOpError::StopNotRecorded(msg) => {
            HttpResponse::error(wants_json, 409, "Conflict", "stop_not_recorded", &msg)
        }
        SnapshotOpError::StopUnconfirmed(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "stop_unconfirmed",
            &msg,
        )
        .with_header("Retry-After", "1"),
        SnapshotOpError::WorkerNotFound(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_not_found",
            &msg,
        ),
        SnapshotOpError::WorkerUnreachable(msg) => {
            HttpResponse::error(wants_json, 502, "Bad Gateway", "worker_unreachable", &msg)
        }
        SnapshotOpError::BackendUnavailable(err) => backend_unavailable_response(&err, wants_json),
    }
}

/// Time a worker may take to answer a CPU-only snapshot: the warden's 30 s snapshot
/// timeout plus a stop's exit wait, with headroom.
const SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(45);

/// Time a worker may take to answer a GPU snapshot: the worker's 210 s maximum GPU
/// snapshot timeout plus 15 s stop/RPC headroom (Issue #1951).
const GPU_SNAPSHOT_RPC_TIMEOUT: Duration = Duration::from_secs(225);

fn snapshot_rpc_timeout(create_request: Option<&JobCreateRequest>) -> Duration {
    if create_request.is_some_and(|r| r.gpu_count > 0) {
        GPU_SNAPSHOT_RPC_TIMEOUT
    } else {
        SNAPSHOT_RPC_TIMEOUT
    }
}

fn default_wait_ready_timeout_ms(
    configured_default_ms: u64,
    gpu_count: u16,
    has_manifest: bool,
) -> u64 {
    if gpu_count > 0 && has_manifest && configured_default_ms == DEFAULT_WAIT_TIMEOUT_MS {
        GPU_RESUME_WAIT_TIMEOUT_MS
    } else {
        configured_default_ms
    }
}

pub(crate) struct SnapshotOk {
    pub(crate) manifest: BlobId,
    pub(crate) captured_parts: SnapshotParts,
}

pub(crate) enum SnapshotOpError {
    NotCheckpointable,
    NotFound,
    NotRunning(&'static str),
    Refused(SnapshotStatus, String),
    StopNotRecorded(String),
    StopUnconfirmed(String),
    WorkerNotFound(String),
    WorkerUnreachable(String),
    BackendUnavailable(BackendError),
}

fn is_stop_exit_for_placement(record: ExitRecord, placement: PlacementRecord) -> bool {
    record.reason == ExitReason::Moved
        && record.worker_id == placement.worker_id
        && record.epoch == placement.epoch
        && record.attempt == placement.attempt
}

/// The answer to a stop on a job the log already shows stopped: the manifest this incarnation's
/// stop recorded, or `StopNotRecorded` when it recorded none.
fn stopped_manifest(
    job_id: JobId,
    q: &JobQueryStatus,
    state: &ApiState,
) -> Result<SnapshotOk, SnapshotOpError> {
    if let Some(digest) = q.current_snapshot() {
        let tenant_id = q.create_request.map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
        let manifest_ok = state
            .backend
            .manifest_owned(tenant_id, digest)
            .map_err(SnapshotOpError::BackendUnavailable)?;
        if manifest_ok {
            return Ok(SnapshotOk {
                manifest: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    digest,
                ),
                captured_parts: SnapshotParts::FS_AND_MEMORY,
            });
        }
    }
    Err(SnapshotOpError::StopNotRecorded(format!(
        "sandbox {} is stopped, but the stop of this incarnation recorded no manifest",
        job_id,
    )))
}

/// Shared snapshot workflow for HTTP `POST /v1/sandboxes/<id>/snapshot` and `RVRP`
/// `METHOD_SNAPSHOT_SANDBOX`: ask the hosting worker for a memory+filesystem snapshot at the
/// job's current placement and return the committed manifest, recorded in the log as owned
/// by the job's tenant. A `Stop` snapshot answers after the sandbox exited; its `Moved` exit
/// is committed here, before returning, so a resume sent right after cannot find the job
/// still live.
pub(crate) fn execute_snapshot(
    job_id: JobId,
    mode: SnapshotMode,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<SnapshotOk, SnapshotOpError> {
    snapshot_job(job_id, mode, auth, state, true)
}

fn snapshot_target(
    job_id: JobId,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<JobQueryStatus, SnapshotOpError> {
    let q = state
        .backend
        .query_job(job_id)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    let owned = q.create_request.is_some_and(|r| match auth {
        AuthIdentity::Tenant(tid) => r.tenant_id == tid,
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
    });
    if !q.found || !owned {
        return Err(SnapshotOpError::NotFound);
    }
    if q.create_request
        .is_some_and(|r| r.runtime == JobRuntime::Vivid)
    {
        return Err(SnapshotOpError::NotCheckpointable);
    }
    Ok(q)
}

/// `record_owner` is false only for a fork, whose child's create record claims the manifest
/// (see `create_sandbox`).
fn snapshot_job(
    job_id: JobId,
    mode: SnapshotMode,
    auth: AuthIdentity,
    state: &ApiState,
    record_owner: bool,
) -> Result<SnapshotOk, SnapshotOpError> {
    let q = snapshot_target(job_id, auth, state)?;
    if mode == SnapshotMode::Stop
        && q.state == JobState::Exited
        && q.exit.is_some_and(|e| e.reason == ExitReason::Moved)
    {
        return stopped_manifest(job_id, &q, state);
    }
    let Some(placement) = q.placement else {
        return Err(SnapshotOpError::NotRunning(sandbox_state_str(
            q.state,
            q.exit.map(|e| e.reason),
        )));
    };
    // A log too old to record a manifest's owner (or a stop), or a mixed-version shard whose
    // effective state-machine version is below v2, fails this check: refuse before the worker
    // touches the sandbox.
    let caps = state
        .backend
        .shard_capabilities(job_id.shard)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    if caps.effective_version < SHARD_SM_VERSION_V2 {
        return Err(SnapshotOpError::BackendUnavailable(BackendError::new(
            format!(
                "shard {} effective state-machine version v{} does not support snapshots/stops (requires v{})",
                job_id.shard, caps.effective_version, SHARD_SM_VERSION_V2
            ),
        )));
    }
    let worker = match resolve_worker(job_id, &placement, state) {
        Ok(w) => w,
        Err(WorkerLookupError::Backend(err)) => {
            return Err(SnapshotOpError::BackendUnavailable(err));
        }
        Err(WorkerLookupError::NotFound(msg)) => {
            return Err(SnapshotOpError::WorkerNotFound(msg));
        }
    };
    let (_, leader_term, _) = state
        .backend
        .ping_shard(job_id.shard)
        .map_err(SnapshotOpError::BackendUnavailable)?;
    let req = SnapshotRequest {
        leader_term,
        lease_term: worker.lease_term,
        job_id,
        epoch: placement.epoch,
        mode,
        parts: SnapshotParts::FS_AND_MEMORY,
    };
    let rpc_timeout = snapshot_rpc_timeout(q.create_request.as_ref());
    let resp = send_snapshot_request(
        &worker.listen_addr,
        req,
        rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    )
    .map_err(|e| SnapshotOpError::WorkerUnreachable(e.to_string()))?;
    if resp.status != SnapshotStatus::Committed {
        if mode == SnapshotMode::Stop
            && resp.status == SnapshotStatus::AlreadyExited
            && resp.epoch == placement.epoch
        {
            let after = state
                .backend
                .query_job(job_id)
                .map_err(SnapshotOpError::BackendUnavailable)?;
            if after.found
                && after.state == JobState::Exited
                && after
                    .exit
                    .is_some_and(|e| is_stop_exit_for_placement(e, placement))
            {
                return stopped_manifest(job_id, &after, state);
            }
            if after.found
                && after.state.is_live()
                && after.placement == Some(placement)
                && let Some(digest) = after.last_snapshot
                && after.last_snapshot_incarnation == after.incarnation
            {
                // A plain snapshot of this incarnation followed by the sandbox's own exit also matches; the next call after the exit is recorded answers 409 not_running.
                return Err(SnapshotOpError::StopUnconfirmed(format!(
                    "sandbox {} stopped at manifest {} but the log has not confirmed the stop",
                    job_id,
                    hex_string(&digest)
                )));
            }
        }
        return Err(SnapshotOpError::Refused(resp.status, resp.message));
    }
    if resp.manifest.tag != BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index) {
        return Err(SnapshotOpError::Refused(
            SnapshotStatus::Failed,
            format!(
                "manifest {:?} is not a sha256 index blob",
                resp.manifest.tag
            ),
        ));
    }
    if record_owner {
        state
            .backend
            .record_manifest_owner(job_id, resp.manifest.digest, q.incarnation)
            .and_then(|recorded| recorded.map_err(BackendError::new))
            .map_err(SnapshotOpError::BackendUnavailable)?;
    }
    if mode == SnapshotMode::Stop {
        // Confirm the stop in the log before answering; on an unconfirmed outcome read the
        // job back in case the append or the worker's exit report already landed.
        let stop = state.backend.append_exit_with_result(
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: placement.worker_id,
                epoch: placement.epoch,
                attempt: placement.attempt,
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(resp.manifest),
        );
        let confirmed = match stop {
            Ok(Ok(ExitOutcome::Recorded { .. })) => true,
            Ok(Ok(ExitOutcome::Deduplicated { record, .. })) => {
                if !is_stop_exit_for_placement(record, placement) {
                    return Err(SnapshotOpError::StopNotRecorded(format!(
                        "sandbox {} exited ({:?}) before its stop at manifest {} was recorded",
                        job_id,
                        record.reason,
                        hex_string(&resp.manifest.digest)
                    )));
                }
                true
            }
            Ok(Ok(ExitOutcome::NonTerminalMoved { .. })) => {
                return Err(SnapshotOpError::StopNotRecorded(format!(
                    "sandbox {} stopped at manifest {} but the log did not record the stop \
                     (a move is open, or the log predates stops)",
                    job_id,
                    hex_string(&resp.manifest.digest)
                )));
            }
            Ok(Err(_)) | Err(_) => false,
        };
        if !confirmed {
            let confirmed_on_read = state.backend.query_job(job_id).is_ok_and(|after| {
                after.found
                    && after.state == JobState::Exited
                    && after
                        .exit
                        .is_some_and(|e| is_stop_exit_for_placement(e, placement))
                    && after.last_snapshot == Some(resp.manifest.digest)
                    && after.last_snapshot_incarnation == after.incarnation
            });
            if !confirmed_on_read {
                return Err(SnapshotOpError::StopUnconfirmed(format!(
                    "sandbox {} stopped at manifest {} but the log has not confirmed the stop",
                    job_id,
                    hex_string(&resp.manifest.digest)
                )));
            }
        }
    }
    Ok(SnapshotOk {
        manifest: resp.manifest,
        captured_parts: resp.captured_parts,
    })
}

/// API state label: a job whose last exit is `Moved` is `stopped` (resumable), not `exited`.
pub(crate) const fn sandbox_state_str(state: JobState, exit: Option<ExitReason>) -> &'static str {
    match (state, exit) {
        (JobState::Exited, Some(ExitReason::Moved)) => "stopped",
        _ => state.as_str(),
    }
}

pub(crate) fn hex_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn quota_denial_response(denial: &QuotaDenial, wants_json: bool) -> HttpResponse {
    match denial {
        QuotaDenial::TenantDisabled { tenant_id } => HttpResponse::error(
            wants_json,
            403,
            "Forbidden",
            "tenant_disabled",
            &format!("tenant {tenant_id} is disabled"),
        ),
        QuotaDenial::RateLimited {
            tenant_id,
            tier,
            retry_after_secs,
            retry_after_ms,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "create rate limit exceeded for tenant {tenant_id} tier `{tier_s}`; retry after {retry_after_secs}s"
            );
            let resp = if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("rate_limit_exceeded"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert(
                    "retry_after_secs".into(),
                    JsonValue::from(*retry_after_secs),
                );
                obj.insert("retry_after_ms".into(), JsonValue::from(*retry_after_ms));
                HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    429,
                    "Too Many Requests",
                    format!(
                        "error=rate_limit_exceeded\nmessage={msg}\ntier={tier_s}\nretry_after_secs={retry_after_secs}\n"
                    ),
                )
            };
            resp.with_header("Retry-After", retry_after_secs.to_string())
        }
        QuotaDenial::ConcurrentJobsExceeded {
            tenant_id,
            shard_id,
            tier,
            current,
            limit,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "concurrent jobs quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current}/{limit}"
            );
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("quota_exceeded"));
                obj.insert("quota".into(), JsonValue::from("concurrent_jobs"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert("shard_id".into(), JsonValue::from(u64::from(*shard_id)));
                obj.insert("current".into(), JsonValue::from(*current));
                obj.insert("limit".into(), JsonValue::from(*limit));
                HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    403,
                    "Forbidden",
                    format!(
                        "error=quota_exceeded\nquota=concurrent_jobs\ntier={tier_s}\ncurrent={current}\nlimit={limit}\nmessage={msg}\n"
                    ),
                )
            }
        }
        QuotaDenial::MemoryQuotaExceeded {
            tenant_id,
            shard_id,
            tier,
            current_mib,
            requested_mib,
            limit_mib,
        } => {
            let tier_s = job_tier_str(*tier);
            let msg = format!(
                "memory quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current_mib} + {requested_mib} > {limit_mib} MiB"
            );
            if wants_json {
                let mut obj = JsonObject::new();
                obj.insert("error".into(), JsonValue::from("quota_exceeded"));
                obj.insert("quota".into(), JsonValue::from("memory_mib"));
                obj.insert("message".into(), JsonValue::from(msg));
                obj.insert("tier".into(), JsonValue::from(tier_s));
                obj.insert("shard_id".into(), JsonValue::from(u64::from(*shard_id)));
                obj.insert("current_mib".into(), JsonValue::from(*current_mib));
                obj.insert("requested_mib".into(), JsonValue::from(*requested_mib));
                obj.insert("limit_mib".into(), JsonValue::from(*limit_mib));
                HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
            } else {
                HttpResponse::text(
                    403,
                    "Forbidden",
                    format!(
                        "error=quota_exceeded\nquota=memory_mib\ntier={tier_s}\ncurrent_mib={current_mib}\nrequested_mib={requested_mib}\nlimit_mib={limit_mib}\nmessage={msg}\n"
                    ),
                )
            }
        }
    }
}

fn map_log_create_error(msg: &str, wants_json: bool) -> HttpResponse {
    // Match server-side storage/internal/consensus errors FIRST so OS error text
    // (for example, `io error: No such file or directory (not found)`) is never
    // misclassified as a client 4xx status.
    if msg.starts_with("io error:") {
        HttpResponse::error(wants_json, 503, "Service Unavailable", "log_io_error", msg)
    } else if msg.starts_with("log corruption:") || msg.starts_with("counter overflow:") {
        HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "log_internal_error",
            msg,
        )
    } else if crate::router::is_transient_leader_error(msg) {
        HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "leader_unavailable",
            msg,
        )
    } else if msg.starts_with("job ") && msg.ends_with(" not found") {
        HttpResponse::error(wants_json, 404, "Not Found", "not_found", msg)
    } else if msg.starts_with("resume precondition failed") {
        HttpResponse::error(wants_json, 409, "Conflict", "resume_conflict", msg)
    } else if (msg.starts_with("job ") && msg.ends_with(" is already live"))
        || msg.starts_with("request_id conflict:")
    {
        HttpResponse::error(wants_json, 409, "Conflict", "conflict", msg)
    } else {
        HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg)
    }
}

fn spawn_failed_response(
    wants_json: bool,
    job_id: JobId,
    code: i32,
    message: &str,
) -> HttpResponse {
    let msg = if message.is_empty() {
        "sandbox failed to become ready"
    } else {
        message
    };
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("error".into(), JsonValue::from("spawn_failed"));
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("code".into(), JsonValue::from(code));
        obj.insert("message".into(), JsonValue::from(msg));
        HttpResponse::json(502, "Bad Gateway", &JsonValue::Object(obj))
    } else {
        HttpResponse::text(
            502,
            "Bad Gateway",
            format!(
                "error=spawn_failed\njob_id={}\ncode={code}\nmessage={msg}\n",
                job_id
            ),
        )
    }
}

fn handle_get_sandbox(
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let status = match state.backend.query_job(job_id) {
        Ok(st) => st,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };

    if !status.found {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    if let AuthIdentity::Tenant(auth_tid) = auth
        && status
            .create_request
            .is_none_or(|r| r.tenant_id != auth_tid)
    {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    let view = SandboxView::from_query_status(&status);
    format_sandbox_response(&view, 200, "OK", wants_json, true)
}

fn handle_list_sandboxes(auth: AuthIdentity, state: &ApiState, wants_json: bool) -> HttpResponse {
    let mut jobs = match state.backend.list_jobs() {
        Ok(j) => j,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };

    if let AuthIdentity::Tenant(auth_tid) = auth {
        jobs.retain(|j| j.tenant_id == auth_tid);
    }

    if wants_json {
        let items: Vec<JsonValue> = jobs.iter().map(job_summary_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("sandboxes".into(), JsonValue::Array(items));
        HttpResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        let mut out = String::new();
        for job in &jobs {
            let _ = write!(
                out,
                "job_id={} state={} runtime={}",
                job.job_id,
                sandbox_state_str(job.state, job.exit_reason),
                job_runtime_str(job.runtime),
            );
            if job.worker_id != 0 {
                let _ = write!(out, " worker_id={}", format_worker_id(job.worker_id));
            }
            if !job.control_endpoint.is_empty() {
                let _ = write!(out, " control_endpoint={}", job.control_endpoint);
            }
            if let Some(code) = job.exit_code {
                let _ = write!(out, " exit_code={code}");
            }
            out.push('\n');
        }
        HttpResponse::text(200, "OK", out)
    }
}

fn handle_list_workers(state: &ApiState, wants_json: bool) -> HttpResponse {
    if let Some(ref membership) = state.membership {
        let workers = match membership.list_membership_workers() {
            Ok(w) => w,
            Err(err) => return membership_unavailable_response(&err, wants_json),
        };
        if wants_json {
            let items: Vec<JsonValue> = workers.iter().map(membership_worker_to_json).collect();
            let mut obj = JsonObject::new();
            obj.insert("workers".into(), JsonValue::Array(items));
            return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
        }
        let mut out = String::new();
        for w in &workers {
            let w_state = if w.draining { "draining" } else { "ready" };
            let _ = write!(
                out,
                "worker_id={} state={} endpoint={}",
                format_worker_id(w.worker_id),
                w_state,
                w.listen_addr
            );
            if !w.tunnel_addr.is_empty() {
                let _ = write!(out, " tunnel_addr={}", w.tunnel_addr);
            }
            let _ = writeln!(
                out,
                " arch={} active_jobs={} lease_term={} identity={} region_id={} az_id={} vpc_id={} cpus={} mem_mb={}",
                host_arch_str(w.arch),
                w.active_jobs,
                w.lease_term.0,
                w.identity,
                w.region_id,
                w.az_id,
                w.vpc_id,
                w.cpus,
                w.mem_mb
            );
        }
        return HttpResponse::text(200, "OK", out);
    }

    let workers = match state.backend.list_workers() {
        Ok(w) => w,
        Err(err) => return backend_unavailable_response(&err, wants_json),
    };

    if wants_json {
        let items: Vec<JsonValue> = workers.iter().map(worker_summary_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("workers".into(), JsonValue::Array(items));
        HttpResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        let mut out = String::new();
        for w in &workers {
            let w_state = if w.draining { "draining" } else { "ready" };
            let _ = write!(
                out,
                "worker_id={} state={} endpoint={}",
                format_worker_id(w.worker_id),
                w_state,
                w.listen_addr
            );
            if !w.tunnel_addr.is_empty() {
                let _ = write!(out, " tunnel_addr={}", w.tunnel_addr);
            }
            let _ = writeln!(
                out,
                " arch={} active_jobs={} lease_term={} identity={}",
                host_arch_str(w.arch),
                w.active_jobs,
                w.lease_term.0,
                w.identity
            );
        }
        HttpResponse::text(200, "OK", out)
    }
}

fn parse_terminate_grace_ms(req: &HttpRequest) -> Result<u32, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Ok(DEFAULT_TERMINATE_GRACE_MS);
    }

    let content_is_json = req
        .headers_named("content-type")
        .any(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if body_str.starts_with('{') || content_is_json {
        let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "terminate body must be a JSON object".to_owned())?;
        if let Some(v) = get_non_null(obj, "grace_ms") {
            let ms = v
                .as_u64()
                .ok_or_else(|| "`grace_ms` must be a non-negative integer".to_owned())?;
            return Ok(u32::try_from(ms).unwrap_or(u32::MAX));
        }
        Ok(DEFAULT_TERMINATE_GRACE_MS)
    } else {
        let kv = parse_kv_lines(body_str)?;
        if let Some(s) = kv.get("grace_ms") {
            let ms = s
                .parse::<u64>()
                .map_err(|_| format!("invalid grace_ms `{s}`"))?;
            return Ok(u32::try_from(ms).unwrap_or(u32::MAX));
        }
        Ok(DEFAULT_TERMINATE_GRACE_MS)
    }
}

pub(crate) struct TerminateOpSuccess {
    pub(crate) status: TerminateStatus,
    pub(crate) exit_code: i32,
}

pub(crate) enum TerminateOpError {
    NotFound,
    JobNotPlaced,
    WorkerNotFound(String),
    WorkerJobNotFound,
    StaleTerm,
    WorkerUnreachable(String),
    BackendUnavailable(BackendError),
    DeadlineExceeded,
}

fn handle_terminate(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let grace_ms = match parse_terminate_grace_ms(req) {
        Ok(ms) => ms,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    match execute_terminate(job_id, grace_ms, auth, state, None) {
        Ok(success) => {
            let status_str = match success.status {
                TerminateStatus::Delivered => "delivered",
                TerminateStatus::AlreadyExited => "already_exited",
                TerminateStatus::NotFound | TerminateStatus::StaleTerm => "delivered",
            };
            terminate_ok_response(job_id, status_str, wants_json)
        }
        Err(err) => terminate_error_response(err, job_id, wants_json),
    }
}

pub(crate) fn terminate_error_response(
    err: TerminateOpError,
    job_id: JobId,
    wants_json: bool,
) -> HttpResponse {
    match err {
        TerminateOpError::NotFound => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        ),
        TerminateOpError::JobNotPlaced | TerminateOpError::DeadlineExceeded => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "job_not_placed",
            "sandbox has not been placed on a worker yet",
        ),
        TerminateOpError::WorkerNotFound(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_not_found",
            &msg,
        ),
        TerminateOpError::WorkerJobNotFound => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "worker_job_not_found",
            "hosting worker reported sandbox not found",
        ),
        TerminateOpError::StaleTerm => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "stale_term",
            "worker rejected terminate due to stale leader_term, lease_term, or placement epoch",
        ),
        TerminateOpError::WorkerUnreachable(msg) => {
            HttpResponse::error(wants_json, 502, "Bad Gateway", "worker_unreachable", &msg)
        }
        TerminateOpError::BackendUnavailable(err) => backend_unavailable_response(&err, wants_json),
    }
}

/// Shared terminate workflow used by both HTTP `POST /v1/sandboxes/<id>/terminate`
/// and `RVRP` `METHOD_TERMINATE_SANDBOX`.
///
/// Enforces fail-closed tenant ownership, waits for placement up to
/// `min(state.terminate_wait_timeout, remaining_deadline)`, delivers direct
/// `WorkerMessage::TerminateRequest` to the hosting worker (with race-guard retry
/// if the worker has not yet processed `SpawnBatch`), and returns the authoritative
/// [`TerminateStatus`] and terminal `exit_code`.
pub(crate) fn execute_terminate(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    execute_terminate_inner(job_id, grace_ms, auth, state, deadline_at, None)
}

/// Like [`execute_terminate`], but skips terminating if the job's current
/// placement epoch no longer matches `expected_epoch` (e.g., `kill_on_close`
/// after a job has moved to a newer placement).
pub(crate) fn execute_terminate_at_epoch(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: PlacementEpoch,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    execute_terminate_inner(
        job_id,
        grace_ms,
        auth,
        state,
        deadline_at,
        Some(expected_epoch),
    )
}

fn execute_terminate_inner(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: Option<PlacementEpoch>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    if deadline_at.is_some_and(|d| Instant::now() >= d) {
        return Err(TerminateOpError::DeadlineExceeded);
    }

    let initial = state
        .backend
        .query_job(job_id)
        .map_err(TerminateOpError::BackendUnavailable)?;

    if !initial.found {
        return Err(TerminateOpError::NotFound);
    }

    if let AuthIdentity::Tenant(auth_tid) = auth
        && initial
            .create_request
            .is_none_or(|r| r.tenant_id != auth_tid)
    {
        return Err(TerminateOpError::NotFound);
    }

    let call = TerminateCall {
        job_id,
        grace_ms,
        auth,
        state,
        deadline_at,
        expected_epoch,
    };
    if initial.state == JobState::Exited {
        return call.already_exited(initial.exit);
    }

    let (placement, was_running) = if let Some(p) = initial.placement {
        (p, initial.state == JobState::Running || initial.ready)
    } else {
        match wait_for_placement_for_terminate(job_id, state, deadline_at)
            .map_err(TerminateOpError::BackendUnavailable)?
        {
            TerminateWait::Placed(p, ready) => (p, ready),
            TerminateWait::AlreadyExited(exit) => {
                return Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: exit.map_or(0, |e| e.exit_code),
                });
            }
            TerminateWait::NotFound => return Err(TerminateOpError::NotFound),
            TerminateWait::TimedOut => return Err(TerminateOpError::JobNotPlaced),
            TerminateWait::DeadlineExceeded => return Err(TerminateOpError::DeadlineExceeded),
        }
    };

    if expected_epoch.is_some_and(|expected| placement.epoch != expected) {
        return Ok(TerminateOpSuccess {
            status: TerminateStatus::AlreadyExited,
            exit_code: 0,
        });
    }

    let outcome = deliver_terminate_to_worker(job_id, placement, grace_ms, state, deadline_at);
    if let TerminateDeliveryOutcome::WorkerNotFound = outcome
        && !was_running
    {
        // Race guard: the scheduler committed PlacementRecord in the log moments
        // before SpawnBatch reached the worker. Wait briefly for readiness/exit
        // and retry once with the refreshed placement.
        let base_retry_ms =
            (state.terminate_wait_timeout.as_millis() as u64).min(TERMINATE_NOT_FOUND_RETRY_MS);
        let retry_wait_ms = match deadline_at {
            Some(d) => {
                let rem = d.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(TerminateOpError::DeadlineExceeded);
                }
                base_retry_ms.min(u64::try_from(rem.as_millis()).unwrap_or(u64::MAX))
            }
            None => base_retry_ms,
        };
        let st = state
            .backend
            .wait_ready(job_id, retry_wait_ms, &state.stop)
            .map_err(TerminateOpError::BackendUnavailable)?;
        if st.state == JobState::Exited {
            return call.already_exited(st.exit);
        }
        if let Some(refreshed) = st.placement {
            if expected_epoch.is_some_and(|expected| refreshed.epoch != expected) {
                return Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                });
            }
            let retried =
                deliver_terminate_to_worker(job_id, refreshed, grace_ms, state, deadline_at);
            return call.finalize(retried);
        }
    }

    call.finalize(outcome)
}

#[derive(Copy, Clone)]
struct TerminateCall<'a> {
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &'a ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: Option<PlacementEpoch>,
}

impl TerminateCall<'_> {
    /// The job is seen exited: a stop (also one that raced this terminate) is cancelled so it
    /// cannot be resumed, any other exit is already terminal. An epoch-fenced terminate
    /// (`kill_on_close`) never cancels a `Moved` exit because the placement it was attached to
    /// has already ended (stopped or in-flight move to a newer epoch).
    fn already_exited(
        self,
        exit: Option<ExitRecord>,
    ) -> Result<TerminateOpSuccess, TerminateOpError> {
        if self.expected_epoch.is_some() {
            return Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                exit_code: exit.map_or(0, |e| e.exit_code),
            });
        }
        match exit.filter(|e| e.reason == ExitReason::Moved) {
            Some(stop) => cancel_stopped(
                self.job_id,
                stop,
                self.grace_ms,
                self.auth,
                self.state,
                self.deadline_at,
            ),
            None => Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                exit_code: exit.map_or(0, |e| e.exit_code),
            }),
        }
    }

    fn finalize(
        self,
        outcome: TerminateDeliveryOutcome,
    ) -> Result<TerminateOpSuccess, TerminateOpError> {
        let exited = || {
            self.state
                .backend
                .query_job(self.job_id)
                .ok()
                .filter(|q| q.found && q.state == JobState::Exited)
        };
        match outcome {
            TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                ..
            })) => match exited() {
                Some(q) => self.already_exited(q.exit),
                None => Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                }),
            },
            TerminateDeliveryOutcome::Done(res) => res,
            TerminateDeliveryOutcome::WorkerNotFound => match exited() {
                Some(q) => self.already_exited(q.exit),
                None => Err(TerminateOpError::WorkerJobNotFound),
            },
        }
    }
}

/// Cancel a stopped job: no warden is left, so a terminal `Killed` exit for the stopped
/// placement is committed directly and the job will not be resumed for it. A resume that
/// won the race makes the exit stale; the job is then live and terminated as usual.
fn cancel_stopped(
    job_id: JobId,
    stop: ExitRecord,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    let cancel = ExitRecord {
        reason: ExitReason::Killed,
        exited_at_unix_ms: now_unix_ms(),
        ..stop
    };
    match state
        .backend
        .append_exit(cancel)
        .map_err(TerminateOpError::BackendUnavailable)?
    {
        Ok(ExitOutcome::Recorded { .. }) => Ok(TerminateOpSuccess {
            status: TerminateStatus::Delivered,
            exit_code: cancel.exit_code,
        }),
        Ok(ExitOutcome::Deduplicated { record, .. }) => Ok(TerminateOpSuccess {
            status: TerminateStatus::AlreadyExited,
            exit_code: record.exit_code,
        }),
        Ok(ExitOutcome::NonTerminalMoved { .. }) => Err(TerminateOpError::StaleTerm),
        Err(msg) if msg.starts_with("stale exit") => {
            let now = state
                .backend
                .query_job(job_id)
                .map_err(TerminateOpError::BackendUnavailable)?;
            if now.state == JobState::Exited {
                return Err(TerminateOpError::StaleTerm);
            }
            execute_terminate(job_id, grace_ms, auth, state, deadline_at)
        }
        Err(msg) => Err(TerminateOpError::BackendUnavailable(BackendError::new(msg))),
    }
}

pub(crate) enum TerminateWait {
    Placed(PlacementRecord, bool),
    AlreadyExited(Option<ExitRecord>),
    NotFound,
    TimedOut,
    DeadlineExceeded,
}

pub(crate) fn wait_for_placement_for_terminate(
    job_id: JobId,
    state: &ApiState,
    call_deadline: Option<Instant>,
) -> Result<TerminateWait, BackendError> {
    let now = Instant::now();
    if call_deadline.is_some_and(|d| now >= d) {
        return Ok(TerminateWait::DeadlineExceeded);
    }
    let service_deadline = now + state.terminate_wait_timeout;
    let deadline = match call_deadline {
        Some(d) => service_deadline.min(d),
        None => service_deadline,
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        let slice_ms = if state.terminate_wait_timeout.is_zero() {
            0
        } else {
            remaining_ms.clamp(1, TERMINATE_PLACE_SLICE_MS)
        };
        let st = state.backend.wait_ready_once(job_id, slice_ms)?;
        if !st.found {
            return Ok(TerminateWait::NotFound);
        }
        if st.state == JobState::Exited {
            return Ok(TerminateWait::AlreadyExited(st.exit));
        }
        if let Some(placement) = st.placement {
            return Ok(TerminateWait::Placed(
                placement,
                st.ready || st.state == JobState::Running,
            ));
        }
        let now = Instant::now();
        if state.stop.load(Ordering::Acquire) || now >= deadline {
            if call_deadline.is_some_and(|d| now >= d) {
                return Ok(TerminateWait::DeadlineExceeded);
            }
            return Ok(TerminateWait::TimedOut);
        }
    }
}

enum TerminateDeliveryOutcome {
    Done(Result<TerminateOpSuccess, TerminateOpError>),
    WorkerNotFound,
}

fn deliver_terminate_to_worker(
    job_id: JobId,
    placement: PlacementRecord,
    grace_ms: u32,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> TerminateDeliveryOutcome {
    if deadline_at.is_some_and(|d| Instant::now() >= d) {
        return TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded));
    }

    let (_, leader_term, _) = match state.backend.ping_shard(job_id.shard) {
        Ok(p) => p,
        Err(err) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::BackendUnavailable(err)));
        }
    };

    let worker = match resolve_worker(job_id, &placement, state) {
        Ok(w) => w,
        Err(WorkerLookupError::Backend(err)) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::BackendUnavailable(err)));
        }
        Err(WorkerLookupError::NotFound(msg)) => {
            return TerminateDeliveryOutcome::Done(Err(TerminateOpError::WorkerNotFound(msg)));
        }
    };

    let rpc_timeout = match deadline_at {
        Some(d) => {
            let rem = d.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded));
            }
            state.worker_rpc_timeout.min(rem)
        }
        None => state.worker_rpc_timeout,
    };

    let term_req = TerminateRequest {
        leader_term,
        lease_term: worker.lease_term,
        job_id,
        epoch: placement.epoch,
        grace_ms,
    };

    match send_terminate_request(
        &worker.listen_addr,
        term_req,
        rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    ) {
        Ok(reply) => match reply.status {
            TerminateStatus::Delivered => TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                status: TerminateStatus::Delivered,
                exit_code: 0,
            })),
            TerminateStatus::AlreadyExited => {
                TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                }))
            }
            TerminateStatus::StaleTerm => {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::StaleTerm))
            }
            TerminateStatus::NotFound => TerminateDeliveryOutcome::WorkerNotFound,
        },
        Err(err) => {
            if deadline_at.is_some_and(|d| Instant::now() >= d) {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::DeadlineExceeded))
            } else {
                TerminateDeliveryOutcome::Done(Err(TerminateOpError::WorkerUnreachable(
                    err.to_string(),
                )))
            }
        }
    }
}

pub(crate) enum WorkerLookupError {
    Backend(BackendError),
    NotFound(String),
}

/// The worker hosting `placement`, among the registrations of the job's shard, with a non-empty
/// `listen_addr`. A worker id is assigned by a shard's scheduler, so the same number elsewhere
/// is another worker.
pub(crate) fn resolve_worker(
    job_id: JobId,
    placement: &PlacementRecord,
    state: &ApiState,
) -> Result<WorkerSummary, WorkerLookupError> {
    let worker = state
        .backend
        .list_workers_for_shard(job_id.shard)
        .map_err(WorkerLookupError::Backend)?
        .into_iter()
        .find(|w| w.worker_id == placement.worker_id);

    let Some(worker) = worker else {
        return Err(WorkerLookupError::NotFound(format!(
            "hosting worker {} for sandbox {} is not registered",
            format_worker_id(placement.worker_id),
            job_id
        )));
    };

    if worker.listen_addr.trim().is_empty() {
        return Err(WorkerLookupError::NotFound(format!(
            "worker {} has no listen_addr registered",
            format_worker_id(worker.worker_id)
        )));
    }
    Ok(worker)
}

/// The job a resume names, as the log has it.
pub(crate) struct ResumeTarget {
    prev: JobCreateRequest,
    remembered_worker: WorkerId,
    /// Incarnation observed in the log when this resume was prepared (`0` if an older log did not
    /// report it).
    incarnation: u64,
    /// Its last exit is a stop: only a snapshot manifest brings its state back.
    stopped: bool,
    /// The manifest the job's current incarnation recorded, if any: what a resume of a stopped
    /// job defaults to. An earlier incarnation's manifest is never a default.
    last_snapshot: Option<Digest>,
}

/// Only a job that ran under a warden has a snapshot to come back from.
const fn runtime_resumable(runtime: JobRuntime) -> Result<(), &'static str> {
    match runtime {
        JobRuntime::Rvisor => Ok(()),
        JobRuntime::Bare => Err("a `bare` job has no snapshot: it cannot be resumed"),
        JobRuntime::Vivid => Err(VIVID_NO_CHECKPOINT),
    }
}

fn not_resumable_response(msg: &str, wants_json: bool) -> HttpResponse {
    HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg)
}

impl ResumeTarget {
    /// True when the job was observed stopped with no current-incarnation snapshot and the
    /// caller omitted `manifest_digest`. Letting the create reach the log with a zero digest
    /// allows an accepted retry to replay from dedup while a fresh request is refused by the
    /// log and mapped back to `RESUME_MISSING_SNAPSHOT_MSG`.
    pub(crate) fn missing_current_snapshot(&self, req: &JobCreateRequest) -> bool {
        self.stopped && self.last_snapshot.is_none() && req.manifest_digest == [0; 32]
    }

    /// A resume keeps the job's owner, kind, tier, limits, environment and mesh memberships,
    /// and asks the scheduler for the worker it last ran on first (then that worker's AZ, then
    /// its region).
    pub(crate) fn apply(
        &self,
        mut req: JobCreateRequest,
    ) -> Result<JobCreateRequest, &'static str> {
        let prev = self.prev;
        runtime_resumable(prev.runtime)?;
        if self.stopped
            && req.manifest_digest == [0; 32]
            && let Some(digest) = self.last_snapshot
        {
            req.manifest_digest = digest;
        }
        Ok(JobCreateRequest {
            kind: prev.kind,
            runtime: prev.runtime,
            shape_class: prev.shape_class,
            gpu_count: prev.gpu_count,
            gpu_kind: prev.gpu_kind,
            tenant_id: prev.tenant_id,
            spec_digest: if req.spec_digest == [0u8; 32] {
                prev.spec_digest
            } else {
                req.spec_digest
            },
            cpu_millis: prev.cpu_millis,
            memory_mib: prev.memory_mib,
            flags: prev.flags.for_resume(),
            policy_id: prev.policy_id,
            affinity_hint: AffinityHint {
                worker_id: self.remembered_worker,
                ..prev.affinity_hint
            },
            batch_start_deadline_unix_ms: prev.batch_start_deadline_unix_ms,
            expected_incarnation: self.incarnation,
            environment_id: prev.environment_id,
            mesh_ids: prev.mesh_ids,
            ..req
        })
    }
}

/// Look up the job a resume names; `None` when it does not exist or belongs to another tenant.
pub(crate) fn resume_target(
    state: &ApiState,
    auth: AuthIdentity,
    job_id: JobId,
) -> Result<Option<ResumeTarget>, BackendError> {
    let q = state.backend.query_job(job_id)?;
    let prev = q.create_request.filter(|r| {
        q.found
            && match auth {
                AuthIdentity::Tenant(tid) => r.tenant_id == tid,
                AuthIdentity::Admin | AuthIdentity::Unauthenticated => true,
            }
    });
    Ok(prev.map(|prev| ResumeTarget {
        prev,
        remembered_worker: q
            .placement
            .map(|p| p.worker_id)
            .or(q.exit.map(|e| e.worker_id))
            .unwrap_or(0),
        incarnation: q.incarnation,
        stopped: q.state == JobState::Exited
            && q.exit.is_some_and(|e| e.reason == ExitReason::Moved),
        last_snapshot: q.current_snapshot(),
    }))
}

/// A job starts from a snapshot manifest only when the log records the manifest as owned by
/// the job's own tenant, whoever asks (an admin key included). `Ok(false)` is an unknown
/// manifest and another tenant's alike: one lookup, one answer.
pub(crate) fn manifest_allowed(
    state: &ApiState,
    req: &JobCreateRequest,
) -> Result<bool, BackendError> {
    if req.manifest_digest == [0u8; 32] {
        return Ok(true);
    }
    state
        .backend
        .manifest_owned(req.tenant_id, req.manifest_digest)
}

pub(crate) fn manifest_not_found(manifest: &Digest) -> String {
    format!("snapshot manifest {} not found", hex_string(manifest))
}

fn terminate_ok_response(job_id: JobId, status: &str, wants_json: bool) -> HttpResponse {
    let id_str = job_id.to_string();
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(id_str));
        obj.insert("status".into(), JsonValue::from(status));
        HttpResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        HttpResponse::text(200, "OK", format!("job_id={id_str}\nstatus={status}\n"))
    }
}

pub(crate) fn backend_unavailable_response(err: &BackendError, wants_json: bool) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "log_unavailable",
        &err.message,
    )
}

pub(crate) fn membership_unavailable_response(
    err: &MembershipApiError,
    wants_json: bool,
) -> HttpResponse {
    HttpResponse::error(
        wants_json,
        503,
        "Service Unavailable",
        "membership_unavailable",
        &err.to_string(),
    )
}

pub(crate) struct SandboxView {
    job_id: JobId,
    state: JobState,
    runtime: Option<JobRuntime>,
    worker_id: Option<WorkerId>,
    attempt: Option<Attempt>,
    epoch: Option<PlacementEpoch>,
    control_endpoint: Option<String>,
    tier: Option<JobTier>,
    preemption_outcome: Option<PreemptionOutcome>,
    /// All zero: the job has no spec.
    spec_digest: Digest,
    last_snapshot: Option<Digest>,
    exit: Option<ExitRecord>,
    exit_count: u64,
    batch_start_deadline_unix_ms: u64,
}

impl SandboxView {
    fn with_spec_digest(mut self, spec_digest: Digest) -> Self {
        self.spec_digest = spec_digest;
        self
    }

    fn with_batch_start_deadline(mut self, batch_start_deadline_unix_ms: u64) -> Self {
        self.batch_start_deadline_unix_ms = batch_start_deadline_unix_ms;
        self
    }

    fn pending(
        job_id: JobId,
        runtime: JobRuntime,
        tier: JobTier,
        preemption_outcome: PreemptionOutcome,
    ) -> Self {
        Self {
            job_id,
            state: JobState::Pending,
            runtime: Some(runtime),
            worker_id: None,
            attempt: None,
            epoch: None,
            control_endpoint: None,
            tier: Some(tier),
            preemption_outcome: Some(preemption_outcome),
            spec_digest: [0u8; 32],
            last_snapshot: None,
            exit: None,
            exit_count: 0,
            batch_start_deadline_unix_ms: 0,
        }
    }

    fn from_ready_status(
        st: &JobReadyStatus,
        runtime: Option<JobRuntime>,
        tier: Option<JobTier>,
        preemption_outcome: Option<PreemptionOutcome>,
    ) -> Self {
        let (worker_id, attempt, epoch) = extract_placement_ids(st.placement, st.exit);
        let control_endpoint =
            (!st.control_endpoint.is_empty()).then(|| st.control_endpoint.clone());
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            spec_digest: [0u8; 32],
            last_snapshot: None,
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: 0,
        }
    }

    pub(crate) fn from_query_status(st: &JobQueryStatus) -> Self {
        let (worker_id, attempt, epoch) = extract_placement_ids(st.placement, st.exit);
        let control_endpoint =
            (!st.control_endpoint.is_empty()).then(|| st.control_endpoint.clone());
        let runtime = st.create_request.map(|r| r.runtime);
        let tier = st.create_request.and_then(|r| r.flags.tier().ok());
        let preemption_outcome = st
            .create_request
            .and_then(|r| r.flags.preemption_outcome().ok());
        Self {
            job_id: st.job_id,
            state: st.state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            spec_digest: st.create_request.map_or([0u8; 32], |r| r.spec_digest),
            last_snapshot: st.current_snapshot(),
            exit: st.exit,
            exit_count: st.exit_count,
            batch_start_deadline_unix_ms: st
                .create_request
                .map_or(0, |r| r.batch_start_deadline_unix_ms),
        }
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert(
            "state".into(),
            JsonValue::from(sandbox_state_str(self.state, self.exit.map(|e| e.reason))),
        );
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(w) = self.worker_id {
            obj.insert(
                "worker_id".into(),
                JsonValue::from(format_worker_id(w).to_string()),
            );
        }
        if let Some(a) = self.attempt {
            obj.insert("attempt".into(), JsonValue::from(a.0));
        }
        if let Some(e) = self.epoch {
            obj.insert("epoch".into(), JsonValue::from(e.0));
        }
        if let Some(ref ep) = self.control_endpoint {
            obj.insert("control_endpoint".into(), JsonValue::from(ep.as_str()));
        }
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if self.batch_start_deadline_unix_ms != 0 {
            obj.insert(
                "batch_start_deadline_unix_ms".into(),
                JsonValue::from(self.batch_start_deadline_unix_ms),
            );
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if self.spec_digest != [0u8; 32] {
            obj.insert(
                "spec_digest".into(),
                JsonValue::from(encode_hex(&self.spec_digest)),
            );
        }
        if let Some(snap) = self.last_snapshot {
            obj.insert("last_snapshot".into(), JsonValue::from(encode_hex(&snap)));
        }
        if let Some(exit) = self.exit {
            let mut exit_obj = JsonObject::new();
            exit_obj.insert(
                "reason".into(),
                JsonValue::from(exit_reason_str(exit.reason)),
            );
            exit_obj.insert("exit_code".into(), JsonValue::from(exit.exit_code));
            exit_obj.insert(
                "exited_at_unix_ms".into(),
                JsonValue::from(exit.exited_at_unix_ms),
            );
            exit_obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
            obj.insert("exit".into(), JsonValue::Object(exit_obj));
        }
        JsonValue::Object(obj)
    }

    fn to_kv_text(&self, always_include_exit_count: bool) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "job_id={}", self.job_id);
        let _ = writeln!(
            out,
            "state={}",
            sandbox_state_str(self.state, self.exit.map(|e| e.reason))
        );
        if let Some(rt) = self.runtime {
            let _ = writeln!(out, "runtime={}", job_runtime_str(rt));
        }
        if let Some(w) = self.worker_id {
            let _ = writeln!(out, "worker_id={}", format_worker_id(w));
        }
        if let Some(a) = self.attempt {
            let _ = writeln!(out, "attempt={}", a.0);
        }
        if let Some(e) = self.epoch {
            let _ = writeln!(out, "epoch={}", e.0);
        }
        if let Some(ref ep) = self.control_endpoint {
            let _ = writeln!(out, "control_endpoint={ep}");
        }
        if let Some(t) = self.tier {
            let _ = writeln!(out, "tier={}", job_tier_str(t));
        }
        if self.batch_start_deadline_unix_ms != 0 {
            let _ = writeln!(
                out,
                "batch_start_deadline_unix_ms={}",
                self.batch_start_deadline_unix_ms
            );
        }
        if let Some(p) = self.preemption_outcome {
            let _ = writeln!(out, "preemption_outcome={}", preemption_outcome_str(p));
        }
        if self.spec_digest != [0u8; 32] {
            let _ = writeln!(out, "spec_digest={}", encode_hex(&self.spec_digest));
        }
        if let Some(snap) = self.last_snapshot {
            let _ = writeln!(out, "last_snapshot={}", encode_hex(&snap));
        }
        if let Some(exit) = self.exit {
            let _ = writeln!(out, "exit_reason={}", exit_reason_str(exit.reason));
            let _ = writeln!(out, "exit_code={}", exit.exit_code);
            let _ = writeln!(out, "exited_at_unix_ms={}", exit.exited_at_unix_ms);
            let _ = writeln!(out, "exit_count={}", self.exit_count);
        } else if always_include_exit_count {
            let _ = writeln!(out, "exit_count={}", self.exit_count);
        }
        out
    }
}

pub(crate) fn extract_placement_ids(
    placement: Option<PlacementRecord>,
    exit: Option<ExitRecord>,
) -> (Option<WorkerId>, Option<Attempt>, Option<PlacementEpoch>) {
    if let Some(p) = placement {
        (Some(p.worker_id), Some(p.attempt), Some(p.epoch))
    } else if let Some(e) = exit {
        (Some(e.worker_id), Some(e.attempt), Some(e.epoch))
    } else {
        (None, None, None)
    }
}

fn format_sandbox_response(
    view: &SandboxView,
    status: u16,
    reason: &'static str,
    wants_json: bool,
    always_include_exit_count: bool,
) -> HttpResponse {
    if wants_json {
        HttpResponse::json(status, reason, &view.to_json_value())
    } else {
        HttpResponse::text(status, reason, view.to_kv_text(always_include_exit_count))
    }
}

pub(crate) fn job_summary_to_json(job: &JobSummary) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(job.job_id.to_string()));
    obj.insert(
        "state".into(),
        JsonValue::from(sandbox_state_str(job.state, job.exit_reason)),
    );
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_str(job.runtime)),
    );
    if job.worker_id != 0 {
        obj.insert(
            "worker_id".into(),
            JsonValue::from(format_worker_id(job.worker_id).to_string()),
        );
    }
    if job.attempt.0 != 0 {
        obj.insert("attempt".into(), JsonValue::from(job.attempt.0));
    }
    if job.epoch.0 != 0 {
        obj.insert("epoch".into(), JsonValue::from(job.epoch.0));
    }
    if !job.control_endpoint.is_empty() {
        obj.insert(
            "control_endpoint".into(),
            JsonValue::from(job.control_endpoint.as_str()),
        );
    }
    if let Some(code) = job.exit_code {
        let reason = job.exit_reason.unwrap_or(ExitReason::Exited);
        let mut exit_obj = JsonObject::new();
        exit_obj.insert("reason".into(), JsonValue::from(exit_reason_str(reason)));
        exit_obj.insert("exit_code".into(), JsonValue::from(code));
        exit_obj.insert("exited_at_unix_ms".into(), JsonValue::from(0u64));
        exit_obj.insert("exit_count".into(), JsonValue::from(1u64));
        obj.insert("exit".into(), JsonValue::Object(exit_obj));
    }
    JsonValue::Object(obj)
}

pub(crate) fn membership_worker_to_json(w: &MembershipWorkerView) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "worker_id".into(),
        JsonValue::from(format_worker_id(w.worker_id).to_string()),
    );
    obj.insert(
        "state".into(),
        JsonValue::from(if w.draining { "draining" } else { "ready" }),
    );
    if !w.listen_addr.is_empty() {
        obj.insert("endpoint".into(), JsonValue::from(w.listen_addr.as_str()));
    }
    if !w.tunnel_addr.is_empty() {
        obj.insert(
            "tunnel_addr".into(),
            JsonValue::from(w.tunnel_addr.as_str()),
        );
    }
    obj.insert("arch".into(), JsonValue::from(host_arch_str(w.arch)));
    obj.insert("lease_term".into(), JsonValue::from(w.lease_term.0));
    obj.insert("draining".into(), JsonValue::from(w.draining));
    obj.insert("reclaimable".into(), JsonValue::from(w.reclaimable));
    obj.insert("region_id".into(), JsonValue::from(w.region_id.as_str()));
    obj.insert("az_id".into(), JsonValue::from(w.az_id.as_str()));
    obj.insert("vpc_id".into(), JsonValue::from(w.vpc_id.as_str()));
    obj.insert("cpus".into(), JsonValue::from(w.cpus));
    obj.insert("mem_mb".into(), JsonValue::from(w.mem_mb));
    obj.insert(
        "cpu_millis_total".into(),
        JsonValue::from(w.total_cpu_millis),
    );
    obj.insert(
        "cpu_millis_available".into(),
        JsonValue::from(w.free_cpu_millis),
    );
    obj.insert(
        "memory_mib_total".into(),
        JsonValue::from(w.total_memory_mib),
    );
    obj.insert(
        "memory_mib_available".into(),
        JsonValue::from(w.free_memory_mib),
    );
    obj.insert("active_jobs".into(), JsonValue::from(w.active_jobs));
    if !w.identity.is_empty() {
        obj.insert("identity".into(), JsonValue::from(w.identity.as_str()));
    }
    JsonValue::Object(obj)
}

pub(crate) fn worker_summary_to_json(w: &WorkerSummary) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "worker_id".into(),
        JsonValue::from(format_worker_id(w.worker_id).to_string()),
    );
    obj.insert(
        "state".into(),
        JsonValue::from(if w.draining { "draining" } else { "ready" }),
    );
    if !w.listen_addr.is_empty() {
        obj.insert("endpoint".into(), JsonValue::from(w.listen_addr.as_str()));
    }
    if !w.tunnel_addr.is_empty() {
        obj.insert(
            "tunnel_addr".into(),
            JsonValue::from(w.tunnel_addr.as_str()),
        );
    }
    obj.insert("arch".into(), JsonValue::from(host_arch_str(w.arch)));
    obj.insert("reclaimable".into(), JsonValue::from(w.reclaimable));
    obj.insert("draining".into(), JsonValue::from(w.draining));
    obj.insert(
        "cpu_millis_total".into(),
        JsonValue::from(w.total_cpu_millis),
    );
    obj.insert(
        "cpu_millis_available".into(),
        JsonValue::from(w.free_cpu_millis),
    );
    obj.insert(
        "memory_mib_total".into(),
        JsonValue::from(w.total_memory_mib),
    );
    obj.insert(
        "memory_mib_available".into(),
        JsonValue::from(w.free_memory_mib),
    );
    obj.insert("active_jobs".into(), JsonValue::from(w.active_jobs));
    obj.insert("lease_term".into(), JsonValue::from(w.lease_term.0));
    if !w.identity.is_empty() {
        obj.insert("identity".into(), JsonValue::from(w.identity.as_str()));
    }
    JsonValue::Object(obj)
}

/// The codec's refusal as this crate's bad-request message.
pub(crate) fn parse_job_id(input: &str) -> Result<JobId, String> {
    input
        .parse::<JobId>()
        .map_err(|err| format!("invalid job_id: {err}"))
}

pub(crate) fn parse_request_id(input: &str) -> Result<RequestId, String> {
    decode_hex::<16>(input, "request_id")
}

pub(crate) fn parse_digest(input: &str, field: &str) -> Result<Digest, String> {
    decode_hex::<32>(input, field)
}

fn decode_hex<const N: usize>(input: &str, field: &str) -> Result<[u8; N], String> {
    let trimmed = input.trim();
    let expected = N * 2;
    if trimmed.len() != expected {
        return Err(format!(
            "{field} must be {expected} hex characters, got {}",
            trimmed.len()
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2])
            .ok_or_else(|| format!("{field} contains non-hex character"))?;
        let lo = hex_nibble(bytes[i * 2 + 1])
            .ok_or_else(|| format!("{field} contains non-hex character"))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_kv_lines(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("malformed key=value line `{line}`"))?;
        let key = k.trim();
        if key.is_empty() {
            return Err("empty key in key=value payload".to_owned());
        }
        if map.insert(key.to_owned(), v.trim().to_owned()).is_some() {
            return Err(format!("duplicate key `{key}` in key=value payload"));
        }
    }
    Ok(map)
}

fn parse_bool_str(input: &str, field: &str) -> Result<bool, String> {
    match input.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!(
            "invalid boolean `{other}` for `{field}`: expected `true` or `false`"
        )),
    }
}

fn parse_job_kind(s: &str, runtime: JobRuntime) -> Result<JobKind, CreateParseError> {
    let kind = match s.trim().to_ascii_lowercase().as_str() {
        "sandbox" => JobKind::Sandbox,
        "image-build" | "image_build" => JobKind::ImageBuild,
        "function" => JobKind::Function,
        "workflow" => JobKind::Workflow,
        other => {
            return Err(CreateParseError::InvalidJobKind(format!(
                "invalid job kind `{other}`: expected `sandbox`"
            )));
        }
    };
    match kind {
        JobKind::Sandbox => Ok(kind),
        _ if runtime == JobRuntime::Vivid => Err(CreateParseError::UnsupportedJobKind(format!(
            "JobKind::{kind:?}: {VIVID_SANDBOX_ONLY}"
        ))),
        JobKind::ImageBuild | JobKind::Function | JobKind::Workflow => {
            Err(CreateParseError::UnsupportedJobKind(format!(
                "JobKind::{kind:?} execution is not yet enabled on workers"
            )))
        }
    }
}

fn parse_job_runtime(s: &str) -> Result<JobRuntime, CreateParseError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        "rustvm" => Err(CreateParseError::UnsupportedRuntime(
            "runtime `rustvm` is reserved and not yet implemented".to_owned(),
        )),
        "vivid" => Ok(JobRuntime::Vivid),
        other => Err(CreateParseError::InvalidRequest(format!(
            "invalid runtime `{other}`: expected `rvisor`, `bare` or `vivid`"
        ))),
    }
}

/// `clone` is a create (new job id) that must name a snapshot manifest.
fn parse_create_mode(s: &str) -> Result<(CreateMode, bool), String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "create" => Ok((CreateMode::Create, false)),
        "clone" => Ok((CreateMode::Create, true)),
        "resume" => Ok((CreateMode::Resume, false)),
        other => Err(format!(
            "invalid mode `{other}`: expected `create`, `clone` or `resume`"
        )),
    }
}

pub(crate) fn parse_job_tier(s: &str) -> Result<JobTier, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid tier `{other}`: expected `on-demand`, `spot` or `batch`"
        )),
    }
}

fn parse_preemption_outcome(s: &str) -> Result<PreemptionOutcome, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "move" => Ok(PreemptionOutcome::Move),
        "stop" => Ok(PreemptionOutcome::Stop),
        "terminate" => Ok(PreemptionOutcome::Terminate),
        other => Err(format!(
            "invalid preemption_outcome `{other}`: expected `move`, `stop`, or `terminate`"
        )),
    }
}

pub(crate) const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

pub(crate) const fn job_tier_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

const fn preemption_outcome_str(outcome: PreemptionOutcome) -> &'static str {
    match outcome {
        PreemptionOutcome::Move => "move",
        PreemptionOutcome::Stop => "stop",
        PreemptionOutcome::Terminate => "terminate",
    }
}

pub(crate) const fn exit_reason_str(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::Exited => "exited",
        ExitReason::Signaled => "signaled",
        ExitReason::Moved => "moved",
        ExitReason::Killed => "killed",
        ExitReason::Failed => "failed",
    }
}

const fn host_arch_str(arch: HostArch) -> &'static str {
    match arch {
        HostArch::Arm64 => "arm64",
        HostArch::X86_64 => "x86_64",
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn generate_request_id() -> RequestId {
    #[cfg(unix)]
    {
        use std::fs::File;
        use std::io::Read;
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut buf = [0u8; 16];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u64(pid);
    let a = splitmix64(h1.finish() ^ (nanos as u64));

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = splitmix64(h2.finish() ^ ((nanos >> 64) as u64));

    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&a.to_le_bytes());
    out[8..16].copy_from_slice(&b.to_le_bytes());
    out
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vivid_and_bare_jobs_have_no_checkpoint_to_resume() {
        assert_eq!(runtime_resumable(JobRuntime::Rvisor), Ok(()));

        let bare = runtime_resumable(JobRuntime::Bare).unwrap_err();
        assert!(bare.contains("`bare`"));
        let resp = not_resumable_response(bare, true);
        assert_eq!(resp.status, 400);
        assert!(String::from_utf8_lossy(&resp.body).contains(r#""error":"invalid_request""#));

        let vivid = runtime_resumable(JobRuntime::Vivid).unwrap_err();
        let resp = not_resumable_response(vivid, true);
        assert_eq!(resp.status, 400);
        let body = String::from_utf8_lossy(&resp.body);
        assert!(body.contains(r#""error":"invalid_request""#), "{body}");
        assert!(
            body.contains("a `vivid` sandbox cannot be checkpointed yet"),
            "{body}"
        );
    }

    #[test]
    fn map_log_create_error_classifies_storage_failures_as_5xx_not_4xx() {
        let io_not_found =
            map_log_create_error("io error: No such file or directory (not found)", true);
        assert_eq!(io_not_found.status, 503);
        assert!(String::from_utf8_lossy(&io_not_found.body).contains(r#""error":"log_io_error""#));

        let corruption =
            map_log_create_error("log corruption: snapshot file not found or bad CRC", true);
        assert_eq!(corruption.status, 500);
        assert!(
            String::from_utf8_lossy(&corruption.body).contains(r#""error":"log_internal_error""#)
        );

        let overflow = map_log_create_error("counter overflow: job_sequence", true);
        assert_eq!(overflow.status, 500);

        let stale_leader = map_log_create_error("stale leader term: current=2, got=1", true);
        assert_eq!(stale_leader.status, 503);

        let future_leader = map_log_create_error("future leader term: current=1, got=3", true);
        assert_eq!(future_leader.status, 503);

        let not_leader = map_log_create_error("not leader: leader=127.0.0.1:9001", true);
        assert_eq!(not_leader.status, 503);
        assert!(
            String::from_utf8_lossy(&not_leader.body).contains(r#""error":"leader_unavailable""#)
        );

        let election_in_progress = map_log_create_error("no leader elected yet", true);
        assert_eq!(election_in_progress.status, 503);

        let missing_job = map_log_create_error("job job-0000000000000033 not found", true);
        assert_eq!(missing_job.status, 404);

        let live_job = map_log_create_error("job job-0000000000000003 is already live", true);
        assert_eq!(live_job.status, 409);

        let req_conflict = map_log_create_error(
            "request_id conflict: existing=job-0000000000000001, requested=job-0000000000000002",
            true,
        );
        assert_eq!(req_conflict.status, 409);

        let expired = map_log_create_error("request expired: now=200 > deadline=100", true);
        assert_eq!(expired.status, 400);
    }

    #[test]
    fn is_authorized_rejects_duplicates_and_unicode_whitespace() {
        let make_req = |headers: Vec<(&str, &str)>| HttpRequest {
            method: "GET".into(),
            path: "/v1/sandboxes".into(),
            query: None,
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
            body: Vec::new(),
            keep_alive: false,
        };

        assert!(is_authorized(
            &make_req(vec![("Authorization", "Bearer secret-key")]),
            "secret-key"
        ));
        assert!(is_authorized(
            &make_req(vec![("Authorization", "bearer\tsecret-key")]),
            "secret-key"
        ));
        // Duplicate Authorization headers must be rejected even if both carry the right token.
        assert!(!is_authorized(
            &make_req(vec![
                ("Authorization", "Bearer secret-key"),
                ("Authorization", "Bearer secret-key"),
            ]),
            "secret-key"
        ));
        // Non-ASCII Unicode whitespace must not split scheme and token.
        assert!(!is_authorized(
            &make_req(vec![("Authorization", "Bearer\u{00A0}secret-key")]),
            "secret-key"
        ));
        // Trailing garbage token must be rejected.
        assert!(!is_authorized(
            &make_req(vec![("Authorization", "Bearer secret-key extra")]),
            "secret-key"
        ));
    }

    #[test]
    fn gpu_create_rejects_incompatible_fields_before_generic_route_errors() {
        for field in [
            r#""runtime":"bare""#,
            r#""runtime":"vivid""#,
            r#""kind":"workflow""#,
            r#""kind":"image-build""#,
        ] {
            let body = format!(r#"{{{field},"gpu":{{"kind":"L40s","count":1}}}}"#);
            assert!(
                matches!(parse_create_json(&body, &mut ParsedCreate::default()),
                Err(CreateParseError::InvalidRequest(message)) if message.contains("gpu"))
            );
        }
    }

    #[test]
    fn parse_create_request_validates_explicit_job_kind() {
        let make_json_req = |body: &str| HttpRequest {
            method: "POST".into(),
            path: "/v1/sandboxes".into(),
            query: None,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
            keep_alive: false,
        };

        // Omitted and explicit `"sandbox"` both resolve to `JobKind::Sandbox`.
        let omitted = parse_create_request(&make_json_req(r#"{"tier":"on-demand"}"#))
            .ok()
            .expect("omitted kind should succeed");
        assert_eq!(omitted.kind, JobKind::Sandbox);

        let explicit = parse_create_request(&make_json_req(r#"{"kind":"sandbox"}"#))
            .ok()
            .expect("sandbox kind should succeed");
        assert_eq!(explicit.kind, JobKind::Sandbox);

        // `"image-build"` and `"image_build"` return `UnsupportedJobKind` (501).
        for raw in [
            r#"{"kind":"image-build"}"#,
            r#"{"kind":"image_build"}"#,
            r#"{"kind":"Image-Build"}"#,
        ] {
            match parse_create_request(&make_json_req(raw)) {
                Err(CreateParseError::UnsupportedJobKind(msg)) => {
                    assert!(
                        msg.contains("JobKind::ImageBuild"),
                        "expected JobKind::ImageBuild in `{msg}`"
                    );
                }
                Ok(_) => panic!("expected UnsupportedJobKind for {raw}"),
                Err(CreateParseError::InvalidRequest(m))
                | Err(CreateParseError::InvalidJobKind(m))
                | Err(CreateParseError::UnsupportedRuntime(m)) => {
                    panic!("expected UnsupportedJobKind for {raw}, got {m}");
                }
            }
        }

        for (raw, name) in [
            (r#"{"kind":"function"}"#, "JobKind::Function"),
            (r#"{"kind":"Workflow"}"#, "JobKind::Workflow"),
        ] {
            match parse_create_request(&make_json_req(raw)) {
                Err(CreateParseError::UnsupportedJobKind(msg)) => {
                    assert!(msg.contains(name), "expected {name} in `{msg}`");
                }
                _ => panic!("expected UnsupportedJobKind for {raw}"),
            }
        }

        let batch = parse_create_request(&make_json_req(r#"{"tier":"batch","within_ms":5}"#))
            .ok()
            .expect("batch tier should parse");
        assert_eq!(batch.tier, JobTier::Batch);
        assert_eq!(batch.within_ms, Some(Ok(5)));
        assert_eq!(job_tier_str(JobTier::Batch), "batch");

        // Unknown strings and non-strings return `InvalidJobKind` (400).
        for raw in [
            r#"{"kind":"bogus"}"#,
            r#"{"kind":""}"#,
            r#"{"kind":123}"#,
            r#"{"kind":true}"#,
            r#"{"kind":[]}"#,
        ] {
            match parse_create_request(&make_json_req(raw)) {
                Err(CreateParseError::InvalidJobKind(_)) => {}
                Ok(_) => panic!("expected InvalidJobKind for {raw}"),
                Err(CreateParseError::InvalidRequest(m))
                | Err(CreateParseError::UnsupportedJobKind(m))
                | Err(CreateParseError::UnsupportedRuntime(m)) => {
                    panic!("expected InvalidJobKind for {raw}, got {m}");
                }
            }
        }
    }

    #[test]
    fn resume_target_apply_preserves_environment_and_mesh_ids() {
        let mesh_a = rvisor_protocol::MESH_ID_BIT | 11;
        let mesh_b = rvisor_protocol::MESH_ID_BIT | 42;
        let prev = JobCreateRequest {
            record_version: rvisor_protocol::RECORD_VERSION,
            blob_tag: rvisor_protocol::BlobTag::default(),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            shape_class: 0,
            tenant_id: 77,
            request_id: [0x11; 16],
            manifest_digest: [0; 32],
            spec_digest: [0xAA; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: 60_000,
            flags: rvisor_protocol::CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                rvisor_protocol::PreemptionOutcome::Move,
                false,
            ),
            policy_id: 3,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 19,
            mesh_ids: [mesh_a, mesh_b, 0, 0],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        let target = ResumeTarget {
            prev,
            remembered_worker: 5,
            incarnation: 1,
            stopped: true,
            last_snapshot: Some([0xBB; 32]),
        };
        let incoming = JobCreateRequest {
            request_id: [0x22; 16],
            job_id: JobId::new(0, 9),
            environment_id: 0,
            mesh_ids: [0; 4],
            ..prev
        };
        let applied = target.apply(incoming).expect("apply resume");
        assert_eq!(applied.environment_id, 19);
        assert_eq!(applied.mesh_ids, [mesh_a, mesh_b, 0, 0]);
        assert_eq!(applied.manifest_digest, [0xBB; 32]);
        assert_eq!(applied.affinity_hint.worker_id, 5);
        assert_eq!(applied.expected_incarnation, 1);
    }

    #[test]
    fn gpu_snapshot_and_resume_wait_timeouts_scale_while_cpu_defaults_stay_unchanged() {
        let mut cpu_req = JobCreateRequest {
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id: 1,
            request_id: [1; 16],
            manifest_digest: [0; 32],
            spec_digest: [0; 32],
            cpu_millis: 1000,
            memory_mib: 512,
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            deadline_unix_ms: u64::MAX,
            flags: CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                PreemptionOutcome::Move,
                false,
            ),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        assert_eq!(snapshot_rpc_timeout(None), SNAPSHOT_RPC_TIMEOUT);
        assert_eq!(snapshot_rpc_timeout(Some(&cpu_req)), SNAPSHOT_RPC_TIMEOUT);

        cpu_req.gpu_count = 1;
        assert_eq!(
            snapshot_rpc_timeout(Some(&cpu_req)),
            GPU_SNAPSHOT_RPC_TIMEOUT
        );

        // CPU create/resume and fresh GPU create keep the 10 s default wait.
        assert_eq!(
            default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 0, true),
            DEFAULT_WAIT_TIMEOUT_MS
        );
        assert_eq!(
            default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 1, false),
            DEFAULT_WAIT_TIMEOUT_MS
        );
        // GPU manifest restore/resume raises the default wait to 180 s when un-overridden.
        assert_eq!(
            default_wait_ready_timeout_ms(DEFAULT_WAIT_TIMEOUT_MS, 1, true),
            GPU_RESUME_WAIT_TIMEOUT_MS
        );
        // An explicit server override (e.g. test config) is respected.
        assert_eq!(default_wait_ready_timeout_ms(500, 1, true), 500);
    }
}
