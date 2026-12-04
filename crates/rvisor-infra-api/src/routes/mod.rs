//! HTTP/1.1 route dispatcher and domain handlers for `rvisor-infra-api`.

mod aliases;
mod attach_query;
mod auth;
mod create_fork;
mod create_parse;
mod frontend;
mod ingress;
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

use rvisor_infra_svid::AttachTicketIssuer;
use rvisor_protocol::{
    BINARY_VERSION, BINARY_VERSION_TAG, JobRuntime, PROTOCOL_VERSION, PreemptionOutcome,
    RECORD_VERSION,
};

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
use crate::tenancy::{
    AuthIdentity, TenantRegistry, constant_time_eq, fill_random_bytes, salted_key_hash,
};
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
};
pub(crate) use create_fork::{
    RESUME_MISSING_SNAPSHOT_MSG, RoutedCreateError, compose_error_response,
    ensure_batch_tier_enabled, is_resume_missing_manifest_error, request_id_conflict,
    served_job_policy, spec_store_unavailable, submit_routed_create,
};
use create_fork::{handle_create_sandbox, handle_fork};
pub(crate) use create_parse::{
    batch_start_deadline, create_deadline, get_non_null, parse_json_u32, validate_sandbox_create,
};
pub(crate) use frontend::dispatch_frontend;
pub(crate) use ingress::{dispatch_ingress, dispatch_scoped_ingress_lookup};
pub(crate) use parse_helpers::{
    exit_reason_str, generate_request_id, job_tier_str, now_unix_ms, parse_digest, parse_job_id,
    parse_job_tier, parse_json_body_object, parse_request_id,
};
pub(crate) use snapshot::{
    SnapshotOpError, execute_snapshot, quota_denial_response, snapshot_error_response,
};
use snapshot::{handle_delete_snapshot, handle_snapshot};
pub(crate) use tenants::dispatch_tenants;
use terminate::handle_terminate;
pub(crate) use terminate::{
    TerminateOpError, TerminateWait, execute_terminate, execute_terminate_at_epoch,
    terminate_error_response,
};
pub(crate) use view::{backend_unavailable_response, extract_placement_ids};

pub(crate) const DEFAULT_TENANT_ID: u64 = 1;
/// Owner of every `bare` job: the fleet operator. `create_tenant` refuses 0, so no key holds it.
pub(crate) const OPERATOR_TENANT_ID: u64 = 0;
pub(crate) const DEFAULT_CPU_MILLIS: u32 = 1000;
pub(crate) const DEFAULT_MEMORY_MIB: u32 = 512;
pub(super) const DEFAULT_MAX_PIDS: u32 = 256;
pub(super) const DEFAULT_MAX_OPEN_FDS: u32 = 1024;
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
pub(crate) const VIVID_NO_CHECKPOINT: &str = "a `vivid` sandbox cannot be checkpointed yet";
pub(crate) const VIVID_NO_PORTS: &str =
    "runtime `vivid` does not support ports, tunnels, ingress routes or network aliases";
pub(super) const VIVID_NO_POLICY: &str =
    "runtime `vivid` does not support network or egress policy";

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
    pub(crate) disable_internal_on_public_listener: bool,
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
    if is_internal && state.disable_internal_on_public_listener {
        return HttpResponse::error(
            req.wants_json(),
            404,
            "Not Found",
            "not_found",
            "unknown route",
        );
    }
    let wants_json = is_frontend || is_internal || req.wants_json();

    if req.path == "/healthz" {
        if req.method != "GET" && req.method != "HEAD" {
            return HttpResponse::method_not_allowed(wants_json, "GET, HEAD", "use GET /healthz");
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
            return HttpResponse::method_not_allowed(
                wants_json,
                "GET, HEAD",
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

    if internal::is_internal_signer_path(&req.path) {
        return internal::dispatch_internal_signer(req, state);
    }

    if req.path == "/v1/ingress/lookup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return dispatch_scoped_ingress_lookup(req, &scope, state);
    }

    if req.path == "/v1/internal/ingress/wakeup"
        && let Some(token) = extract_bearer_token(req)
        && let Some(scope) = state.router_tokens.authenticate(token)
    {
        return internal::dispatch_scoped_ingress_wakeup(req, &scope, state);
    }

    let auth = match authenticate_request(req, state, wants_json) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    if is_internal {
        return internal::dispatch_internal_admin(req, auth, state);
    }

    if is_frontend {
        return dispatch_frontend(req, auth, state);
    }

    if req.path == "/v1/tenants" || req.path.starts_with("/v1/tenants/") {
        return dispatch_tenants(req, auth, state, wants_json);
    }

    if req.path == "/v1/aliases" || req.path.starts_with("/v1/aliases/") {
        return dispatch_aliases(req, auth, state, wants_json);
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

    if req.path == "/v1/workflows" || req.path.starts_with("/v1/workflows/") {
        return crate::workflows::dispatch_workflows(req, auth, state);
    }

    if req.path == "/v1/image-builds" || req.path.starts_with("/v1/image-builds/") {
        return crate::image_builds::dispatch_image_builds(req, auth, state);
    }

    if req.path == "/v1/sandboxes" {
        return match req.method.as_str() {
            "POST" => handle_create_sandbox(req, auth, state, wants_json),
            "GET" | "HEAD" => handle_list_sandboxes(req, auth, state, wants_json),
            _ => HttpResponse::method_not_allowed(
                wants_json,
                "GET, HEAD, POST",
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
            _ => HttpResponse::method_not_allowed(wants_json, "GET, HEAD", "supported method: GET"),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/snapshots/") {
        if rest.is_empty() || rest.contains('/') {
            return HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
        }
        if req.method != "DELETE" {
            return HttpResponse::method_not_allowed(wants_json, "DELETE", "use DELETE");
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
                        return HttpResponse::method_not_allowed(wants_json, "POST", "use POST");
                    }
                    handle_terminate(id_str, req, auth, state, wants_json)
                }
                "attach" | "output" => {
                    if req.method != "GET" {
                        return HttpResponse::method_not_allowed(wants_json, "GET", "use GET");
                    }
                    if action == "attach" {
                        console::handle_attach(id_str, req, auth, state, wants_json)
                    } else {
                        console::handle_output(id_str, req, auth, state, wants_json)
                    }
                }
                "attach-ticket" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(wants_json, "POST", "use POST");
                    }
                    handle_attach_ticket(id_str, req, auth, state, wants_json)
                }
                "snapshot" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(wants_json, "POST", "use POST");
                    }
                    handle_snapshot(id_str, req, auth, state, wants_json)
                }
                "exec" | "fork" => {
                    if req.method != "POST" {
                        return HttpResponse::method_not_allowed(wants_json, "POST", "use POST");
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
            "DELETE" => handle_terminate(rest, req, auth, state, wants_json),
            _ => HttpResponse::method_not_allowed(
                wants_json,
                "GET, HEAD, DELETE",
                "supported methods: GET, DELETE",
            ),
        };
    }

    HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route")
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
    let wants_json = req.wants_json();
    let mut resp = dispatch_internal_listener_inner(req, state, wants_json);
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
        return internal::dispatch_internal_signer(&rewritten, state);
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

    // Authenticate caller for all remaining `/internal/v1/*` routes.
    let auth = match authenticate_request(req, state, true) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    // 4. Direct `/v1/internal/*` admin routes: aliases, locations, triggers/cron,
    //    ingress/wakeup, services/<id>/router-tokens, functions, functions/scale, workflows.
    if rest == "aliases"
        || rest == "triggers/cron"
        || rest == "ingress/wakeup"
        || rest == "functions"
        || rest == "functions/scale"
        || rest == "workflows"
        || rest.starts_with("locations/")
        || rest.starts_with("services/")
    {
        return internal::dispatch_internal_admin(&rewritten, auth, state);
    }

    // 5. Additional internal control-plane routes hosted on `--internal-listen`:
    //    workers, tenants, aliases/*, ingress/* (lookup, acme, domains, certs, routes),
    //    functions/<name>/status.
    if rest == "workers" {
        if let Err(resp) = require_admin(
            auth,
            true,
            "admin API key required for internal worker listing",
        ) {
            return resp;
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_list_workers(state, wants_json),
            _ => HttpResponse::method_not_allowed(wants_json, "GET, HEAD", "use GET"),
        };
    }

    if rest == "tenants" || rest.starts_with("tenants/") {
        rewritten.path = format!("/v1/{rest}");
        return tenants::dispatch_tenants(&rewritten, auth, state, wants_json);
    }

    if rest.starts_with("aliases/") {
        rewritten.path = format!("/v1/{rest}");
        return aliases::dispatch_aliases(&rewritten, auth, state, wants_json);
    }

    if rest == "ingress" || rest.starts_with("ingress/") {
        rewritten.path = format!("/v1/{rest}");
        return ingress::dispatch_ingress(&rewritten, auth, state);
    }

    if rest.starts_with("functions/") && rest.ends_with("/status") {
        rewritten.path = format!("/v1/{rest}");
        return functions::dispatch_functions(&rewritten, auth, state);
    }

    HttpResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route")
}
