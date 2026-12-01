//! Sandbox-scoped job tunnels (`POST`/`GET /v1/sandboxes/<id>/tunnels`,
//! `DELETE /v1/sandboxes/<id>/tunnels/<port>`) and the background watcher reconciling
//! tunnel routes against shard-log placement and exit state.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_log::{JobQueryStatus, JobState};
use rvisor_protocol::{ExitReason, JobId};

use crate::directory::{
    IngressRouteRecord, IngressTarget, JobTunnelCreateOutcome, JobTunnelError, JobTunnelRecord,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, DEFAULT_TENANT_ID, backend_unavailable_response, parse_job_id};
use crate::routes_m5::parse_json_body_object;
use crate::service_auth::{ServiceAuthError, ServiceAuthMode, ServiceTokenScope};
use crate::tenancy::AuthIdentity;

/// Default interval between background tunnel reconciliation rounds.
pub const TUNNEL_WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// Spawn the background thread that reconciles job-owned tunnel routes against `query_job`.
pub(crate) fn spawn_tunnel_watcher(
    state: Arc<ApiState>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
) -> io::Result<JoinHandle<()>> {
    let interval = interval.max(Duration::from_millis(1));
    thread::Builder::new()
        .name("rvisor-api-tunnel-watcher".to_owned())
        .spawn(move || {
            loop {
                let (lock, cv) = &*wake;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                drop(guard);

                reconcile_tunnels_once(&state);
            }
        })
}

/// Run one reconciliation pass over all jobs that currently own tunnel routes without
/// holding the directory lock across `query_job`.
pub(crate) fn reconcile_tunnels_once(state: &ApiState) {
    let jobs = state.ingress.tunnel_owner_jobs();
    for job_id in jobs {
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let Ok(status) = state.backend.query_job(job_id) else {
            continue;
        };
        if !status.found || is_terminal_exit(&status) {
            let removed = state.ingress.delete_all_job_tunnels(job_id);
            for rec in &removed {
                revoke_route_tokens(state, rec);
            }
            continue;
        }
        let live_network_id = if status.state != JobState::Exited {
            status.placement.map(|p| p.network_id)
        } else {
            None
        };
        state
            .ingress
            .sync_job_tunnel_members(job_id, live_network_id);
    }
}

/// Dispatch `/v1/sandboxes/<id>/tunnels` and `/v1/sandboxes/<id>/tunnels/<port>`.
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
            "POST" => handle_create_tunnel(id_str, req, auth, state, wants_json),
            "GET" | "HEAD" => handle_list_tunnels(id_str, auth, state, wants_json),
            _ => HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    if let Some(port_str) = action.strip_prefix("tunnels/") {
        if port_str.is_empty() || port_str.contains('/') {
            return HttpResponse::error(
                wants_json,
                404,
                "Not Found",
                "not_found",
                "unknown sandbox action",
            );
        }
        if req.method != "DELETE" {
            return HttpResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use DELETE",
            )
            .with_header("Allow", "DELETE");
        }
        return handle_delete_tunnel(id_str, port_str, auth, state, wants_json);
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

/// Revoke all service and router tokens bound to a removed tunnel route.
pub(crate) fn revoke_route_tokens(state: &ApiState, rec: &IngressRouteRecord) {
    if let IngressTarget::ReplicaPool { service_id, .. } = &rec.target {
        state
            .service_tokens
            .revoke_service(rec.tenant_id, service_id);
        state
            .router_tokens
            .revoke_all_for_service(rec.tenant_id, service_id);
    }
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
            &format!("sandbox {}:{} not found", job_id.shard, job_id.sequence),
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
            &format!("sandbox {}:{} not found", job_id.shard, job_id.sequence),
        ));
    }
    Ok((job_id, status))
}

fn parse_create_tunnel_body(req: &HttpRequest) -> Result<(u16, ServiceAuthMode), String> {
    let obj = parse_json_body_object(req)?;
    for key in obj.keys() {
        if key != "port" && key != "auth_mode" {
            return Err(format!("unknown field `{key}`"));
        }
    }
    let port_val = obj
        .get("port")
        .ok_or_else(|| "missing required field `port`".to_owned())?;
    let port_u64 = port_val
        .as_u64()
        .ok_or_else(|| "`port` must be an integer in 1..=65535".to_owned())?;
    let port = u16::try_from(port_u64)
        .ok()
        .filter(|&p| p >= 1)
        .ok_or_else(|| "`port` must be an integer in 1..=65535".to_owned())?;

    let auth_mode = match obj.get("auth_mode") {
        None => ServiceAuthMode::default(),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "`auth_mode` must be `bearer_token` or `public`".to_owned())?;
            ServiceAuthMode::parse(s)?
        }
    };

    Ok((port, auth_mode))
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

fn tunnel_to_json(
    rec: &JobTunnelRecord,
    token_id: Option<String>,
    token: Option<String>,
) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "hostname".to_owned(),
        JsonValue::String(rec.hostname.clone()),
    );
    obj.insert(
        "url".to_owned(),
        JsonValue::String(format!("https://{}", rec.hostname)),
    );
    obj.insert("port".to_owned(), JsonValue::from(u64::from(rec.port)));
    obj.insert(
        "auth_mode".to_owned(),
        JsonValue::String(rec.auth_mode.as_str().to_owned()),
    );
    if let Some(tid) = token_id {
        obj.insert("token_id".to_owned(), JsonValue::String(tid));
    }
    if let Some(tok) = token {
        obj.insert("token".to_owned(), JsonValue::String(tok));
    }
    JsonValue::Object(obj)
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
        ServiceAuthError::RngFailed(msg) => HttpResponse::error(
            wants_json,
            500,
            "Internal Server Error",
            "internal_error",
            msg,
        ),
    }
}

fn handle_create_tunnel(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (job_id, status) = match load_authorized_job(id_str, auth, state, wants_json) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let (port, auth_mode) = match parse_create_tunnel_body(req) {
        Ok(v) => v,
        Err(msg) => {
            return HttpResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    if is_terminal_exit(&status) {
        return HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {}:{} has exited", job_id.shard, job_id.sequence),
        );
    }

    let tenant_id = status
        .create_request
        .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
    let network_id = status
        .placement
        .map(|p| p.network_id)
        .filter(|&nid| nid != 0)
        .unwrap_or(tenant_id);
    let has_placement = status.state != JobState::Exited && status.placement.is_some();

    let (created, rec) = match state.ingress.create_or_get_job_tunnel(
        job_id,
        tenant_id,
        network_id,
        port,
        auth_mode,
        has_placement,
    ) {
        Ok(JobTunnelCreateOutcome::Created(r)) => (true, r),
        Ok(JobTunnelCreateOutcome::Existing(r)) => (false, r),
        Err(JobTunnelError::AuthModeConflict) => {
            return HttpResponse::error(
                wants_json,
                409,
                "Conflict",
                "tunnel_auth_mode_conflict",
                &format!("tunnel on port {port} already exists with a different auth_mode"),
            );
        }
        Err(JobTunnelError::TooManyTunnels) => {
            return HttpResponse::error(
                wants_json,
                409,
                "Conflict",
                "too_many_tunnels",
                &format!(
                    "sandbox {}:{} already has the maximum of {} tunnels",
                    job_id.shard,
                    job_id.sequence,
                    crate::directory::MAX_TUNNELS_PER_JOB
                ),
            );
        }
        Err(JobTunnelError::RngFailed(msg)) => {
            return HttpResponse::error(
                wants_json,
                500,
                "Internal Server Error",
                "internal_error",
                &msg,
            );
        }
    };

    match rec.auth_mode {
        ServiceAuthMode::BearerToken => {
            match state.service_tokens.replace_service_token(
                rec.tenant_id,
                &rec.service_id,
                "tunnel",
            ) {
                Ok(issued) => HttpResponse::json(
                    200,
                    "OK",
                    &tunnel_to_json(&rec, Some(issued.metadata.token_id), Some(issued.token)),
                )
                .with_header("Cache-Control", "no-store"),
                Err(err) => {
                    if created {
                        let _ = state.ingress.delete_job_tunnel(job_id, port);
                    }
                    map_service_auth_error(&err, wants_json)
                }
            }
        }
        ServiceAuthMode::Public => HttpResponse::json(200, "OK", &tunnel_to_json(&rec, None, None)),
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
    let mut items = Vec::with_capacity(tunnels.len());
    for rec in &tunnels {
        let token_id = if rec.auth_mode == ServiceAuthMode::BearerToken {
            state
                .service_tokens
                .list(
                    rec.tenant_id,
                    &ServiceTokenScope::Service(rec.service_id.clone()),
                )
                .pop()
                .map(|m| m.token_id)
        } else {
            None
        };
        items.push(tunnel_to_json(rec, token_id, None));
    }

    let mut body = JsonObject::new();
    body.insert("tunnels".to_owned(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(body))
}

fn handle_delete_tunnel(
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

    if let Some(removed) = state.ingress.delete_job_tunnel(job_id, port) {
        revoke_route_tokens(state, &removed);
    }
    HttpResponse::no_content()
}
