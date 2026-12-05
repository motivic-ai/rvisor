//! Sandbox-scoped job tunnels (`PUT`/`GET`/`DELETE /v1/sandboxes/<id>/tunnels/<port>`,
//! `GET /v1/sandboxes/<id>/tunnels`, `POST /v1/sandboxes/<id>/tunnels/<port>/rotate`) and the
//! background watcher reconciling tunnel routes against shard-log placement and exit state.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ring::{digest, hmac};
use rvisor_common::id::{ID_PREFIX_TOK, ID_PREFIX_TUNNEL, format_opaque_id_from_bytes};
use rvisor_infra_log::{JobQueryStatus, JobState};
use rvisor_protocol::{ExitReason, JobId, JobRuntime, ShardId};

use crate::directory::{
    JobTunnelCreateOutcome, JobTunnelError, JobTunnelRecord, JobTunnelRotateError,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, DEFAULT_TENANT_ID, VIVID_NO_PORTS, backend_unavailable_response, deleted_response,
    parse_job_id, parse_json_body_object,
};
use crate::service_auth::{ServiceAuthError, ServiceAuthMode, format_service_token};
use crate::tenancy::{AuthIdentity, encode_hex};

/// Default interval between background tunnel reconciliation rounds.
pub const TUNNEL_WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// Default maximum number of tunnel-owning jobs reconciled per watcher round.
pub const DEFAULT_TUNNEL_WATCH_BUDGET: usize = 256;

/// Domain separation prefix for derived tunnel tokens:
/// `HMAC-SHA256(key, TUNNEL_TOKEN_DOMAIN || tunnel_id || generation_le)`.
pub const TUNNEL_TOKEN_DOMAIN: &[u8] = b"rvisor-tunnel-token-v1\0";

/// Minimum byte length of the key supplied via `--tunnel-token-key-file` or `ApiConfig`.
pub const MIN_TUNNEL_TOKEN_KEY_LEN: usize = 32;

/// Format a 16-byte tunnel ID as canonical opaque `tunnel-<20 Crockford base32>`.
pub(crate) fn format_tunnel_id(tunnel_id: &[u8; 16]) -> String {
    format_opaque_id_from_bytes(ID_PREFIX_TUNNEL, tunnel_id)
}

/// Derive the `(token_id, token)` pair for `(tunnel_id, generation)` from `key`.
///
/// Pure function: `token_id` is deterministic `tok-<20 Crockford base32>`, and secret is
/// `HMAC-SHA256(key, TUNNEL_TOKEN_DOMAIN || tunnel_id[..16] || generation.to_le_bytes())`
/// rendered in the `rvst_<token_id>.<secret_hex>` service-token wire format.
pub(crate) fn derive_tunnel_token(
    key: &hmac::Key,
    tunnel_id: &[u8; 16],
    generation: u64,
) -> (String, String) {
    let mut input = Vec::with_capacity(TUNNEL_TOKEN_DOMAIN.len() + tunnel_id.len() + 8);
    input.extend_from_slice(TUNNEL_TOKEN_DOMAIN);
    input.extend_from_slice(tunnel_id);
    input.extend_from_slice(&generation.to_le_bytes());
    let tag = hmac::sign(key, &input);

    let mut id_ctx = digest::Context::new(&digest::SHA256);
    id_ctx.update(b"rvisor.tunnel-tok-id.v1\0");
    id_ctx.update(tunnel_id);
    id_ctx.update(&generation.to_le_bytes());
    let id_digest = id_ctx.finish();
    let mut id_bytes = [0u8; 16];
    id_bytes.copy_from_slice(&id_digest.as_ref()[..16]);
    let token_id = format_opaque_id_from_bytes(ID_PREFIX_TOK, &id_bytes);
    let token = format_service_token(&token_id, &encode_hex(tag.as_ref()));
    (token_id, token)
}

/// Spawn the background thread that reconciles job-owned tunnel routes against `query_job`.
pub(crate) fn spawn_tunnel_watcher(
    state: Arc<ApiState>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
    budget: usize,
) -> io::Result<JoinHandle<()>> {
    let interval = interval.max(Duration::from_millis(1));
    let budget = budget.max(1);
    thread::Builder::new()
        .name("rvisor-api-tunnel-watcher".to_owned())
        .spawn(move || {
            let mut pending: Vec<JobId> = Vec::new();
            loop {
                let (lock, cv) = &*wake;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout_while(guard, interval, |stopped| !*stopped)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                drop(guard);

                if state.tunnel_watcher_lease.is_leader() {
                    reconcile_tunnels_once(&state, budget, &mut pending);
                } else {
                    pending.clear();
                }
            }
        })
}

/// Run one bounded reconciliation round without holding the directory lock across `query_job`.
///
/// `pending` holds the jobs of the current sweep not yet examined. When it is empty a new sweep
/// starts from every job that owns a tunnel now, so a job present at the start of a sweep is
/// examined before any job is examined twice, whatever is created or removed meanwhile. After a
/// transport error from one shard, that shard's remaining jobs are skipped for the round and
/// examined again in the next sweep.
pub(crate) fn reconcile_tunnels_once(state: &ApiState, budget: usize, pending: &mut Vec<JobId>) {
    if pending.is_empty() {
        *pending = state.ingress.tunnel_owner_jobs();
        pending.reverse();
    }
    let mut examined = 0usize;
    let mut failed_shards: HashSet<ShardId> = HashSet::new();
    while examined < budget.max(1) {
        if state.stop.load(Ordering::Acquire) {
            return;
        }
        let Some(job_id) = pending.pop() else {
            break;
        };
        if failed_shards.contains(&job_id.shard) {
            continue;
        }
        examined += 1;
        let Ok(status) = state.backend.query_job(job_id) else {
            failed_shards.insert(job_id.shard);
            continue;
        };
        reconcile_job_status(state, job_id, &status);
    }

    state.tunnel_watch_rounds.fetch_add(1, Ordering::Release);
}

fn reconcile_job_status(state: &ApiState, job_id: JobId, status: &JobQueryStatus) {
    if !status.found || is_terminal_exit(status) {
        let _ = state.ingress.delete_all_job_tunnels(
            job_id,
            &state.service_tokens,
            &state.router_tokens,
        );
        state.idle_tracker.unregister(job_id);
        return;
    }
    let has_live_placement = status.state != JobState::Exited && status.placement.is_some();
    state
        .ingress
        .sync_job_tunnel_members(job_id, has_live_placement);
}

/// Dispatch `/v1/sandboxes/<id>/tunnels`, `/v1/sandboxes/<id>/tunnels/<port>`, and
/// `/v1/sandboxes/<id>/tunnels/<port>/rotate`.
pub(crate) fn dispatch_sandbox_tunnels(
    id_str: &str,
    action: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    if action == "tunnels" {
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_list_tunnels(id_str, auth, state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD",
            )
            .with_header("Allow", "GET, HEAD"),
        };
    }

    if let Some(rest) = action.strip_prefix("tunnels/") {
        if rest.is_empty() {
            return HttpResponse::error(
                wants_json,
                404,
                "Not Found",
                "not_found",
                "unknown sandbox action",
            );
        }
        if let Some((port_str, sub)) = rest.split_once('/') {
            if port_str.is_empty() || sub != "rotate" {
                return HttpResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                );
            }
            if req.method != "POST" {
                return HttpResponse::error(
                    wants_json,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "use POST",
                )
                .with_header("Allow", "POST");
            }
            return handle_rotate_tunnel(id_str, port_str, req, auth, state, wants_json);
        }

        return match req.method.as_str() {
            "PUT" => handle_put_tunnel(id_str, rest, req, auth, state, wants_json),
            "GET" | "HEAD" => handle_get_tunnel(id_str, rest, auth, state, wants_json),
            "DELETE" => handle_delete_tunnel(id_str, rest, req, auth, state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, PUT, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PUT, DELETE"),
        };
    }

    HttpResponse::error(
        wants_json,
        404,
        "Not Found",
        "not_found",
        "unknown sandbox action",
    )
}

/// Whether a queried job has terminally exited (any exit reason other than `Moved`).
pub(crate) fn is_terminal_exit(status: &JobQueryStatus) -> bool {
    status.state == JobState::Exited
        && !matches!(status.exit.map(|e| e.reason), Some(ExitReason::Moved))
}

fn load_authorized_job(
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> Result<(JobId, JobQueryStatus), HttpResponse> {
    let job_id = parse_job_id(id_str).map_err(|msg| {
        HttpResponse::error(wants_json, 400, "Bad Request", "invalid_job_id", &msg)
    })?;
    let status = state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, wants_json))?;
    if !status.found {
        return Err(HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {job_id} not found"),
        ));
    }
    if let AuthIdentity::Tenant(auth_tid) = auth
        && status
            .create_request
            .is_none_or(|r| r.tenant_id != auth_tid)
    {
        return Err(HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {job_id} not found"),
        ));
    }
    Ok((job_id, status))
}

fn tunnel_auth_str(mode: ServiceAuthMode) -> &'static str {
    match mode {
        ServiceAuthMode::BearerToken => "token",
        ServiceAuthMode::Public => "public",
    }
}

fn parse_tunnel_auth(raw: &str) -> Result<ServiceAuthMode, String> {
    match raw.trim() {
        "token" => Ok(ServiceAuthMode::BearerToken),
        "public" => Ok(ServiceAuthMode::Public),
        other => Err(format!(
            "invalid `auth` value `{other}`: expected `token` or `public`"
        )),
    }
}

fn parse_put_tunnel_body(req: &HttpRequest) -> Result<ServiceAuthMode, String> {
    if req.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(ServiceAuthMode::BearerToken);
    }
    let obj = parse_json_body_object(req)?;
    for key in obj.keys() {
        if key != "auth" {
            return Err(format!("unknown field `{key}`"));
        }
    }
    match obj.get("auth") {
        None => Ok(ServiceAuthMode::BearerToken),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "`auth` must be `token` or `public`".to_owned())?;
            parse_tunnel_auth(s)
        }
    }
}

fn parse_rotate_tunnel_body(req: &HttpRequest) -> Result<(Option<String>, Option<u64>), String> {
    if req.body.iter().all(u8::is_ascii_whitespace) {
        return Ok((None, None));
    }
    let obj = parse_json_body_object(req)?;
    for key in obj.keys() {
        if key != "tunnel_id" && key != "from_generation" {
            return Err(format!("unknown field `{key}`"));
        }
    }
    let tunnel_id = match obj.get("tunnel_id") {
        None | Some(JsonValue::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "invalid `tunnel_id`".to_owned())?
                .to_owned(),
        ),
    };
    let from_generation = match obj.get("from_generation") {
        None | Some(JsonValue::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|&g| g >= 1)
                .ok_or_else(|| "`from_generation` must be a positive integer".to_owned())?,
        ),
    };
    Ok((tunnel_id, from_generation))
}

fn parse_port_segment(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("port must be an integer in 1..=65535".to_owned());
    }
    raw.parse::<u16>()
        .ok()
        .filter(|&p| p >= 1)
        .ok_or_else(|| "port must be an integer in 1..=65535".to_owned())
}

fn tunnel_to_json(rec: &JobTunnelRecord, key: &hmac::Key) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "tunnel_id".to_owned(),
        JsonValue::String(format_tunnel_id(&rec.tunnel_id)),
    );
    obj.insert("port".to_owned(), JsonValue::from(u64::from(rec.port)));
    obj.insert(
        "url".to_owned(),
        JsonValue::String(format!("https://{}", rec.hostname)),
    );
    obj.insert(
        "hostname".to_owned(),
        JsonValue::String(rec.hostname.clone()),
    );
    obj.insert(
        "auth".to_owned(),
        JsonValue::String(tunnel_auth_str(rec.auth_mode).to_owned()),
    );
    let token_val = match rec.auth_mode {
        ServiceAuthMode::BearerToken => {
            let (_, tok) = derive_tunnel_token(key, &rec.tunnel_id, rec.generation);
            JsonValue::String(tok)
        }
        ServiceAuthMode::Public => JsonValue::Null,
    };
    obj.insert("token".to_owned(), token_val);
    obj.insert("generation".to_owned(), JsonValue::from(rec.generation));
    obj.insert(
        "created_at_unix_ms".to_owned(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn tunnel_json_response(
    status: u16,
    reason: &'static str,
    rec: &JobTunnelRecord,
    key: &hmac::Key,
) -> HttpResponse {
    let resp = HttpResponse::json(status, reason, &tunnel_to_json(rec, key));
    if rec.auth_mode.requires_token() {
        resp.with_header("Cache-Control", "no-store")
    } else {
        resp
    }
}

fn map_service_auth_error(err: &ServiceAuthError, wants_json: bool) -> HttpResponse {
    match err {
        ServiceAuthError::InvalidInput(msg) => {
            HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", msg)
        }
        ServiceAuthError::TooManyTokens(_) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "too_many_tokens",
            &err.to_string(),
        ),
        ServiceAuthError::RngFailed(_) => HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "internal_error",
            "failed to generate random identifier",
        ),
    }
}

fn handle_put_tunnel(
    id_str: &str,
    port_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let port = match parse_port_segment(port_str) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let auth_mode = match parse_put_tunnel_body(req) {
        Ok(mode) => mode,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    if status
        .create_request
        .is_some_and(|r| r.runtime == JobRuntime::Vivid)
    {
        return HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            VIVID_NO_PORTS,
        );
    }

    if is_terminal_exit(&status) {
        return HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {job_id} has exited"),
        );
    }

    let tenant_id = status
        .create_request
        .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
    let has_placement = status.state != JobState::Exited && status.placement.is_some();

    match state.ingress.put_job_tunnel(
        job_id,
        tenant_id,
        port,
        auth_mode,
        has_placement,
        &state.tunnel_token_key,
        &state.service_tokens,
    ) {
        Ok(JobTunnelCreateOutcome::Created(rec)) => {
            tunnel_json_response(201, "Created", &rec, &state.tunnel_token_key)
        }
        Ok(JobTunnelCreateOutcome::Existing(rec)) => {
            tunnel_json_response(200, "OK", &rec, &state.tunnel_token_key)
        }
        Err(JobTunnelError::AuthModeConflict {
            auth_mode: existing_mode,
            ..
        }) => HttpResponse::error(
            true,
            409,
            "Conflict",
            "tunnel_conflict",
            &format!(
                "tunnel on port {port} already exists with auth `{}`",
                tunnel_auth_str(existing_mode)
            ),
        ),
        Err(JobTunnelError::TooManyTunnelsPerJob) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "too_many_tunnels",
            &format!(
                "sandbox {job_id} already has the maximum of {} tunnels",
                crate::directory::MAX_TUNNELS_PER_JOB
            ),
        ),
        Err(JobTunnelError::TooManyTunnelsTotal(limit)) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "too_many_tunnels",
            &format!("server-wide tunnel limit of {limit} reached"),
        ),
        Err(JobTunnelError::RngFailed(_)) => HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "internal_error",
            "failed to generate random identifier",
        ),
        Err(JobTunnelError::ServiceAuth(err)) => map_service_auth_error(&err, wants_json),
    }
}

fn handle_list_tunnels(
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, _status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let tunnels = state.ingress.list_job_tunnels(job_id);
    let mut has_token = false;
    let mut items = Vec::with_capacity(tunnels.len());
    for rec in &tunnels {
        if rec.auth_mode.requires_token() {
            has_token = true;
        }
        items.push(tunnel_to_json(rec, &state.tunnel_token_key));
    }

    let mut body = JsonObject::new();
    body.insert("tunnels".to_owned(), JsonValue::Array(items));
    let resp = HttpResponse::json(200, "OK", &JsonValue::Object(body));
    if has_token {
        resp.with_header("Cache-Control", "no-store")
    } else {
        resp
    }
}

fn handle_get_tunnel(
    id_str: &str,
    port_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, _status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let port = match parse_port_segment(port_str) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let Some(rec) = state.ingress.get_job_tunnel(job_id, port) else {
        return HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("tunnel on port {port} not found"),
        );
    };

    tunnel_json_response(200, "OK", &rec, &state.tunnel_token_key)
}

fn handle_delete_tunnel(
    id_str: &str,
    port_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, _status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let port = match parse_port_segment(port_str) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let expected_tunnel_id = match req.query_param("tunnel_id") {
        Some("") => {
            return HttpResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "`tunnel_id` query parameter must not be empty",
            );
        }
        other => other,
    };

    match state.ingress.delete_job_tunnel(
        job_id,
        port,
        expected_tunnel_id,
        &state.service_tokens,
        &state.router_tokens,
    ) {
        Some(tid) => deleted_response(&format_tunnel_id(&tid)),
        None => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("tunnel on port {port} not found"),
        ),
    }
}

fn handle_rotate_tunnel(
    id_str: &str,
    port_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let port = match parse_port_segment(port_str) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let (tunnel_id, from_generation) = match parse_rotate_tunnel_body(req) {
        Ok(v) => v,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    if is_terminal_exit(&status) {
        let live_matches = state.ingress.get_job_tunnel(job_id, port).is_some_and(|r| {
            tunnel_id
                .as_deref()
                .is_none_or(|want| format_tunnel_id(&r.tunnel_id) == want)
        });
        if !live_matches {
            return HttpResponse::error(
                wants_json,
                404,
                "Not Found",
                "not_found",
                &format!("tunnel on port {port} not found"),
            );
        }
        return HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {job_id} has exited"),
        );
    }

    match state.ingress.rotate_job_tunnel(
        job_id,
        port,
        tunnel_id.as_deref(),
        from_generation,
        &state.tunnel_token_key,
        &state.service_tokens,
    ) {
        Ok(rec) => tunnel_json_response(200, "OK", &rec, &state.tunnel_token_key),
        Err(JobTunnelRotateError::NotFound) => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("tunnel on port {port} not found"),
        ),
        Err(JobTunnelRotateError::NotTokenAuth) => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "tunnel_not_token_auth",
            "cannot rotate a public tunnel",
        ),
        Err(JobTunnelRotateError::GenerationConflict {
            current_generation, ..
        }) => HttpResponse::error(
            true,
            409,
            "Conflict",
            "tunnel_generation_conflict",
            &format!(
                "tunnel generation is {current_generation}, expected {}",
                from_generation.unwrap_or(current_generation)
            ),
        ),
        Err(JobTunnelRotateError::ServiceAuth(err)) => map_service_auth_error(&err, wants_json),
    }
}

#[cfg(test)]
#[path = "tunnels_test.rs"]
mod tests;
