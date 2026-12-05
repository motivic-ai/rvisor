//! HTTP/1.1 route dispatcher and domain handlers for `rvisor-infra-api`.

mod aliases;
mod attach_query;
mod auth;
mod create_fork;
mod create_parse;
mod ingress;
mod job_groups;
mod metrics;
mod parse_helpers;
mod snapshot;
mod tenants;
mod terminate;
mod view;

#[cfg(test)]
mod routes_domain_tests;
#[cfg(test)]
mod tests;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use rvisor_infra_svid::{AttachTicketIssuer, DataGrantIssuer};
use rvisor_protocol::{JobRuntime, PreemptionOutcome};

use crate::backend::LogBackend;
use crate::console;
use crate::cron::{self, CronTriggerStore};
use crate::directory::{CertificateKeySource, IngressDirectory, TenantAliasDirectory};
use crate::functions::{self, FunctionPoolStore};
use crate::http::{HttpRequest, HttpResponse};
use crate::internal::{
    self, IngressRemoteSigner, IngressWakeupHandler, SignRateLimiter, VersionWaiterSlots,
    WakeDemandTracker,
};
use crate::json::{JsonObject, JsonValue};
use crate::membership_bridge::MembershipApiBridge;
use crate::router_tokens::RouterTokenStore;
use crate::service_auth::{self, ServiceTokenStore};
use crate::spec::SpecStore;
use crate::tenancy::{TenantRegistry, constant_time_eq, fill_random_bytes, salted_key_hash};
use crate::tunnels;

pub(crate) use aliases::dispatch_aliases;
pub(crate) use attach_query::{
    WorkerLookupError, manifest_allowed, manifest_not_found, resolve_worker, resume_target,
    wait_for_placement_for_terminate,
};
use attach_query::{
    handle_attach_ticket, handle_get_sandbox, handle_list_sandboxes, handle_list_workers,
};
pub(crate) use auth::{
    authenticate_request, extract_bearer_token, require_admin, require_authenticated,
    resolve_tenant_context,
};
pub(crate) use create_fork::{
    RESUME_MISSING_SNAPSHOT_MSG, RoutedCreateError, compose_error_response,
    ensure_batch_tier_enabled, handle_resume, is_resume_missing_manifest_error,
    request_id_conflict, served_job_policy, spec_store_unavailable, submit_routed_create,
};
use create_fork::{handle_clone_snapshot, handle_create_sandbox, handle_fork};
pub(crate) use create_parse::{
    batch_start_deadline, create_deadline, get_non_null, parse_json_u32, validate_sandbox_create,
};
pub(crate) use ingress::{dispatch_ingress, dispatch_ingress_internal};
pub(crate) use parse_helpers::{
    deleted_response, derive_request_id_from_idempotency_key, exit_reason_str, generate_request_id,
    job_tier_str, now_unix_ms, parse_digest, parse_idempotency_key_header, parse_job_id,
    parse_job_tier, parse_json_body_object,
};
pub(crate) use snapshot::{
    SnapshotIdMap, SnapshotOpError, execute_snapshot, format_snapshot_id, quota_denial_response,
    snapshot_error_response, trigger_idle_stop,
};
use snapshot::{handle_delete_snapshot, handle_snapshot};
use tenants::handle_public_quotas;
pub(crate) use terminate::{
    TerminateOpError, TerminateWait, execute_terminate, execute_terminate_at_epoch,
    terminate_error_response,
};
use terminate::{handle_delete_sandbox, handle_terminate};
pub(crate) use view::{backend_unavailable_response, extract_placement_ids};

pub(crate) const DEFAULT_TENANT_ID: u64 = 1;
/// Owner of every `bare` job: the fleet operator. `create_tenant` refuses 0, so no key holds it.
pub(crate) const OPERATOR_TENANT_ID: u64 = 0;
pub(crate) const DEFAULT_CPU_MILLIS: u32 = 1000;
pub(crate) const DEFAULT_MEMORY_MIB: u32 = 512;
pub(super) const DEFAULT_EGRESS_KBPS: u32 = 0;
pub(crate) const DEFAULT_DEADLINE_OFFSET_MS: u64 = 300_000;
pub(crate) const DEFAULT_WAIT_TIMEOUT_MS: u64 = 10_000;
/// Default wait-ready timeout for resuming/restoring a GPU sandbox from a snapshot
/// manifest when the caller omits `wait_timeout_ms` and the server uses the default
/// CPU wait timeout (Issue #1951; matches the warden's 180 s GPU resume stall limit).
pub(super) const GPU_RESUME_WAIT_TIMEOUT_MS: u64 = 180_000;
pub(crate) const DEFAULT_TERMINATE_GRACE_MS: u32 = 5_000;
pub(super) const TERMINATE_PLACE_SLICE_MS: u64 = 500;
pub(super) const TERMINATE_NOT_FOUND_RETRY_MS: u64 = 2_000;

pub(crate) const VIVID_SANDBOX_ONLY: &str = "runtime `vivid` runs sandboxes only";
pub(crate) const BARE_NO_CHECKPOINT: &str =
    "a `bare` job has no snapshot: it cannot be checkpointed";
pub(crate) const VIVID_NO_PORTS: &str =
    "runtime `vivid` does not support ports, tunnels, ingress routes or network aliases";
pub(super) const VIVID_NO_POLICY: &str =
    "runtime `vivid` does not support network or egress policy";

pub(crate) const fn default_preemption(runtime: JobRuntime) -> PreemptionOutcome {
    match runtime {
        JobRuntime::Bare | JobRuntime::Vivid => PreemptionOutcome::Terminate,
        JobRuntime::Warden => PreemptionOutcome::Move,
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
    pub(crate) secrets: crate::secrets::SecretStoreHandle,
    pub(crate) billing: crate::billing::BillingStoreHandle,
    pub(crate) image_builds: crate::image_builds::ImageBuildStore,
    pub(crate) named_registry: crate::named_registry::NamedRegistryHandle,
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
    /// Optional Ed25519 data grant issuer for job-scoped `DataGrant` issuance.
    pub(crate) data_grant_issuer: Option<std::sync::Arc<DataGrantIssuer>>,
    /// Default target data service audience for issued `DataGrant`s.
    pub(crate) data_grant_audience: Option<String>,
    /// Default TTL (in ms) for issued `DataGrant`s.
    pub(crate) data_grant_default_ttl_ms: u64,
    /// Hold duration keeping a revision's desired count at least 1 after an admission.
    pub(crate) admission_hold: Duration,
    /// Warm admission validity window (`valid_for_ms`) returned when at least one replica is ready.
    pub(crate) admission_valid_ms: u64,
    /// Maximum age of an autoscaler queue sample before depth checks stop refusing admissions.
    pub(crate) admission_sample_stale: Duration,
    /// Optional wall-clock override (Unix ms) for deterministic admission hold/staleness tests.
    pub(crate) clock: Option<std::sync::Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Deterministic opaque `snap-*` <-> `(ProjectId, Digest)` mapping for public snapshot routes.
    pub(crate) snapshots: SnapshotIdMap,
    /// Per-sandbox idle auto-pause policy & RAII in-flight activity coordinator.
    pub(crate) idle_tracker: std::sync::Arc<crate::idle_pause::IdleActivityTracker>,
    /// Validated per-sandbox cloud bucket mount descriptors surfaced on `GET /v1/sandboxes/<id>`.
    pub(crate) bucket_mounts: crate::bucket_mounts::BucketMountRegistry,
    /// Weak self-reference installed once in `ApiServer::start` for immediate background
    /// resume-ready tunnel push threads without introducing an `Arc` cycle.
    pub(crate) self_weak: std::sync::OnceLock<std::sync::Weak<ApiState>>,
    /// Deduplication set of jobs currently awaiting `Ready` for an immediate tunnel push.
    pub(crate) resume_ready_in_flight:
        std::sync::Mutex<std::collections::HashSet<rvisor_protocol::JobId>>,
    /// Optional unified `api`-role `ControlStore` over `rvisor-infra-data` (`rvisor.control`).
    pub(crate) control_store: Option<crate::control_store::ControlStore>,
    /// Bounded outbox -> Parquet history segments + bounded `Dict(capacity, ttl_ms)` hot cache.
    pub(crate) history: crate::control_store::HistoryStore,
    /// Singleton lease gate electing the active `idle_pause` sweeper across API fronts.
    pub(crate) idle_pause_lease: std::sync::Arc<crate::control_store::SingletonLeaseGate>,
    /// Singleton lease gate electing the active `tunnel_watcher` across API fronts.
    pub(crate) tunnel_watcher_lease: std::sync::Arc<crate::control_store::SingletonLeaseGate>,
    /// Optional multi-region fallback router for `POST /v1/sandboxes` (`#2902`).
    pub(crate) region_fallback:
        Option<std::sync::Arc<crate::region_fallback::RegionFallbackRouter>>,
    /// Durable tenant-scoped mesh ID registry (`#1479`).
    pub(crate) meshes: std::sync::Arc<crate::meshes::MeshStore>,
}

impl ApiState {
    pub(crate) fn now_unix_ms(&self) -> u64 {
        match &self.clock {
            Some(clock) => clock(),
            None => now_unix_ms(),
        }
    }
}

/// Dispatch one parsed HTTP request to its public JSON-only `/v1/*` route handler.
///
/// Internal routes (`/v1/internal/*`, `/v1/workers`, `/v1/tenants*`, `/v1/version`,
/// `/v1/ingress/lookup`, `GET /v1/ingress/acme/*`, `POST /v1/ingress/domains/<h>/verify`,
/// platform wildcard certs) and removed `/v1/frontend/*` routes are unconditionally rejected
/// with `404 not_found`.
pub(crate) fn dispatch_request(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.path == "/healthz" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET /healthz");
        }
        return if req.wants_json() {
            let mut obj = JsonObject::new();
            obj.insert("status".into(), JsonValue::from("ok"));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        } else {
            HttpResponse::text(200, "OK", "ok\n".to_owned())
        };
    }

    let auth = match authenticate_request(req, state, true) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    if req.path == "/v1/quotas" {
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_public_quotas(req, auth, state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        };
    }

    if req.path == "/v1/aliases" || req.path.starts_with("/v1/aliases/") {
        return dispatch_aliases(req, auth, state, false);
    }

    if req.path == "/v1/triggers/cron" || req.path.starts_with("/v1/triggers/cron/") {
        return cron::dispatch_cron_triggers(req, auth, state);
    }

    if req.path == "/v1/ingress" || req.path.starts_with("/v1/ingress/") {
        return dispatch_ingress(req, auth, state);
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

    if req.path == "/v1/server-templates" || req.path.starts_with("/v1/server-templates/") {
        return crate::variant_pools::dispatch_server_templates(req, auth, state);
    }

    if req.path == "/v1/workflows" || req.path.starts_with("/v1/workflows/") {
        return crate::workflows::dispatch_workflows(req, auth, state);
    }

    if req.path == "/v1/secrets" || req.path.starts_with("/v1/secrets/") {
        return crate::secrets::dispatch_secrets(req, auth, state);
    }

    if req.path == "/v1/billing" || req.path.starts_with("/v1/billing/") {
        return crate::billing::dispatch_billing(req, auth, state);
    }

    if req.path == "/v1/usage" {
        return crate::control_store::handlers::handle_get_usage(req, auth, state);
    }

    if let Some(job_id) = req.path.strip_prefix("/v1/history/jobs/")
        && !job_id.is_empty()
        && !job_id.contains('/')
    {
        return crate::control_store::handlers::handle_get_exited_job(job_id, req, auth, state);
    }

    if req.path == "/v1/image-builds" || req.path.starts_with("/v1/image-builds/") {
        return crate::image_builds::dispatch_image_builds(req, auth, state);
    }

    if req.path == "/v1/images" || req.path.starts_with("/v1/images/") {
        return crate::named_registry::dispatch_named_images(req, auth, state);
    }

    if req.path == "/v1/snapshots" {
        return match req.method.as_str() {
            "GET" | "HEAD" => crate::named_registry::handle_list_named_snapshots(req, auth, state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        };
    }

    if req.path == "/v1/job-groups" || req.path.starts_with("/v1/job-groups/") {
        return job_groups::dispatch_job_groups(req, auth, state);
    }

    if req.path == "/v1/data" || req.path.starts_with("/v1/data/") {
        return crate::data_browse::dispatch_data_browse(req, auth, state);
    }

    if req.path == "/v1/sandboxes" {
        return match req.method.as_str() {
            "POST" => handle_create_sandbox(req, auth, state),
            "GET" | "HEAD" => handle_list_sandboxes(req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, POST",
                "supported methods: GET, POST",
            ),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/snapshots/") {
        if rest.is_empty() {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        if let Some((snap_id, action)) = rest.split_once('/') {
            if action == "clone" {
                if req.method != "POST" {
                    return HttpResponse::method_not_allowed(true, "POST", "use POST");
                }
                return handle_clone_snapshot(snap_id, req, auth, state);
            }
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        if rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_SNAP, rest).is_ok() {
            if req.method != "DELETE" {
                return HttpResponse::method_not_allowed(true, "DELETE", "use DELETE");
            }
            return handle_delete_snapshot(rest, req, auth, state);
        }
        if req.method == "DELETE" && rest.starts_with(rvisor_common::id::ID_PREFIX_SNAP) {
            return handle_delete_snapshot(rest, req, auth, state);
        }
        return crate::named_registry::dispatch_named_snapshots(rest, req, auth, state);
    }

    if let Some(rest) = req.path.strip_prefix("/v1/sandboxes/") {
        if rest.is_empty() {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        if let Some((id_str, action)) = rest.split_once('/') {
            if action == "tunnels" || action.starts_with("tunnels/") {
                return tunnels::dispatch_sandbox_tunnels(id_str, action, req, auth, state, true);
            }
            if action.starts_with("exec/") {
                return crate::exec_handle::dispatch(id_str, action, req, auth, state);
            }
            if action == "fs" || action.starts_with("fs/") {
                return crate::sandbox_fs::dispatch_sandbox_fs(id_str, action, req, auth, state);
            }
            if action.contains('/') {
                return HttpResponse::error(
                    true,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                );
            }
            return match action {
                "terminate" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_terminate(id_str, req, auth, state)
                }
                "attach" => {
                    if req.method != "GET" {
                        return HttpResponse::method_not_allowed(true, "GET", "use GET");
                    }
                    console::handle_attach(id_str, req, auth, state, true)
                }
                "logs" => {
                    if req.method != "GET" {
                        return HttpResponse::method_not_allowed(true, "GET", "use GET");
                    }
                    console::handle_output(id_str, req, auth, state, true)
                }
                "metrics" => metrics::handle_get_sandbox_metrics(id_str, req, auth, state),
                "attach-ticket" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_attach_ticket(id_str, req, auth, state)
                }
                "data-grants" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    crate::data_grants::handle_issue_data_grant(id_str, req, auth, state)
                }
                "snapshot" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_snapshot(id_str, req, auth, state)
                }
                "resume" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_resume(id_str, req, auth, state)
                }
                "exec" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    crate::exec::handle(id_str, req, auth, state, true)
                }
                "fork" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(true, "POST", "use POST");
                    }
                    handle_fork(id_str, req, auth, state)
                }
                _ => HttpResponse::error(
                    true,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                ),
            };
        }

        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_sandbox(rest, auth, state),
            "DELETE" => handle_delete_sandbox(rest, req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, DELETE",
                "supported methods: GET, DELETE",
            ),
        };
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route")
}

/// Dispatch requests arriving on the dedicated `--internal-listen` listener.
///
/// Serves `/healthz`, `/internal/v1/version`, and `/internal/v1/*` routes (mapping them onto
/// the internal control-plane handlers). Public `/v1/sandboxes/*` and `/v1/internal/*` paths
/// are rejected with `404 Not Found`.
pub(crate) fn dispatch_internal_listener_request(
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    dispatch_internal_listener_request_with_peer(req, state, None)
}

/// Dispatch requests arriving on the dedicated `--internal-listen` listener with optional
/// verified mTLS client peer identity (#2352).
pub(crate) fn dispatch_internal_listener_request_with_peer(
    req: &HttpRequest,
    state: &ApiState,
    peer: Option<&crate::mtls::VerifiedApiPeer>,
) -> HttpResponse {
    let wants_json = req.wants_json();
    let mut resp = dispatch_internal_listener_inner(req, state, wants_json, peer);
    resp.extra_headers.push((
        rvisor_protocol::X_RVISOR_BINARY_VERSION_HEADER,
        std::borrow::Cow::Borrowed(rvisor_protocol::BINARY_VERSION_TAG),
    ));
    resp
}

fn dispatch_internal_listener_inner(
    req: &HttpRequest,
    state: &ApiState,
    wants_json: bool,
    peer: Option<&crate::mtls::VerifiedApiPeer>,
) -> HttpResponse {
    if req.path == "/healthz" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(wants_json, "GET, HEAD", "use GET");
        }
        return if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("status".into(), JsonValue::from("ok"));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        } else {
            HttpResponse::text(200, "OK", "ok\n".to_owned())
        };
    }

    if req.path == "/internal/v1/version" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(wants_json, "GET, HEAD", "use GET");
        }
        return if wants_json {
            let mut obj = JsonObject::new();
            obj.insert(
                "binary_version".into(),
                JsonValue::from(rvisor_protocol::BINARY_VERSION),
            );
            obj.insert(
                "binary_version_tag".into(),
                JsonValue::from(rvisor_protocol::BINARY_VERSION_TAG),
            );
            obj.insert(
                "protocol_version".into(),
                JsonValue::from(u64::from(rvisor_protocol::PROTOCOL_VERSION)),
            );
            obj.insert(
                "record_version".into(),
                JsonValue::from(u64::from(rvisor_protocol::RECORD_VERSION)),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        } else {
            HttpResponse::text(
                200,
                "OK",
                format!("{}\n", rvisor_protocol::BINARY_VERSION_TAG),
            )
        };
    }

    let Some(rest) = req.path.strip_prefix("/internal/v1/") else {
        return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
    };

    // Build a rewritten request for `/v1/internal/<rest>` or `/v1/<rest>` handlers.
    let mut rewritten = req.clone();

    // 1. Dedicated internal signer / version / service-auth routes.
    rewritten.path = format!("/v1/internal/{rest}");
    if internal::is_internal_signer_path(&rewritten.path) {
        return internal::dispatch_internal_signer(&rewritten, state, peer);
    }

    // 2. Scoped router-token wakeup (`/internal/v1/ingress/wakeup`).
    if rest == "ingress/wakeup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return internal::dispatch_scoped_ingress_wakeup(&rewritten, &scope, state);
    }

    // 3. Scoped router-token ingress lookup (`/internal/v1/ingress/lookup`).
    if rest == "ingress/lookup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        rewritten.path = "/v1/ingress/lookup".to_owned();
        return ingress::dispatch_scoped_ingress_lookup(&rewritten, &scope, state);
    }

    // 3B. Scoped router-token internal sandbox resume (`/internal/v1/sandboxes/<job_id>/resume`).
    if let Some(sandbox_rest) = rest.strip_prefix("sandboxes/")
        && let Some((id_str, "resume")) = sandbox_rest.split_once('/')
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return internal::dispatch_scoped_sandbox_resume(id_str, req, &scope, state);
    }

    // Authenticate caller for all remaining `/internal/v1/*` routes.
    let auth = match authenticate_request(req, state, true) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    // 4. Direct `/v1/internal/*` admin routes: aliases, locations, triggers/cron,
    //    ingress/wakeup, services/<id>/router-tokens, functions, functions/scale, workflows,
    //    sandboxes/activity.
    if rest == "aliases"
        || rest == "triggers/cron"
        || rest == "ingress/wakeup"
        || rest == "functions"
        || rest == "functions/scale"
        || rest == "workflows"
        || rest == "secrets/resolve"
        || rest == "billing/credits"
        || rest == "billing/debits"
        || rest == "sandboxes/activity"
        || rest.starts_with("locations/")
        || rest.starts_with("services/")
    {
        return internal::dispatch_internal_admin(&rewritten, auth, state);
    }

    // 5. Additional internal control-plane routes hosted on `--internal-listen`:
    //    workers, tenants, aliases/*, ingress/* (lookup, acme, domains, certs, routes),
    //    functions/<name>/status.
    if rest == "workers" {
        if matches!(auth, crate::tenancy::AuthIdentity::Tenant(_)) {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "admin API key required for internal worker listing",
            );
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_list_workers(state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        };
    }

    if rest == "tenants" || rest.starts_with("tenants/") {
        rewritten.path = format!("/v1/{rest}");
        return tenants::dispatch_tenants(&rewritten, auth, state);
    }

    if rest.starts_with("aliases/") {
        rewritten.path = format!("/v1/{rest}");
        return aliases::dispatch_aliases(&rewritten, auth, state, true);
    }

    if rest == "ingress" || rest.starts_with("ingress/") {
        rewritten.path = format!("/v1/{rest}");
        return dispatch_ingress_internal(&rewritten, auth, state);
    }

    if let Some(sandbox_rest) = rest.strip_prefix("sandboxes/")
        && let Some((id_str, action)) = sandbox_rest.split_once('/')
    {
        if action == "resume" {
            if req.method != "POST" {
                return HttpResponse::method_not_allowed(true, "POST", "use POST");
            }
            return handle_resume(id_str, req, auth, state);
        }
        if action == "data-grants" {
            if req.method != "POST" {
                return HttpResponse::method_not_allowed(true, "POST", "use POST");
            }
            return crate::data_grants::handle_issue_data_grant(id_str, req, auth, state);
        }
        if action == "metrics" {
            return metrics::handle_get_sandbox_metrics(id_str, req, auth, state);
        }
    }

    if rest.starts_with("functions/") && (rest.ends_with("/status") || rest.contains("/revisions/"))
    {
        rewritten.path = format!("/v1/{rest}");
        return functions::dispatch_functions(&rewritten, auth, state);
    }

    if rest.starts_with("workflows/") && rest.contains("/runs/") {
        return crate::workflows::dispatch_workflow_runner_internal(req, auth, state);
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route")
}
