//! `GET /v1/internal/locations/<job_id>`: where a placed job runs, for the switches and the
//! edge that send traffic to it. Answered from the job's create and placement records and the
//! worker's registration.
//!
//! Authorization modes:
//! - Admin key or ingress signer token (`LocationAuth::Unscoped`): reads any job's location.
//! - Scoped router token (`LocationAuth::ScopedRouter`): reads only a job of its own tenant that
//!   its own service's pool lists; returns a uniform `403 Forbidden` for any out-of-scope,
//!   malformed, or unreadable target to avoid oracle leaks.
//! - Worker SVID mTLS peer (`LocationAuth::WorkerPeer`, #2352): reads only a placed job hosted on
//!   that worker itself or sharing a home network or mesh with at least one job currently placed
//!   on that worker; fails closed with a uniform `403 Forbidden` for any out-of-scope, unplaced,
//!   nonexistent, malformed, or unreadable target to avoid oracle leaks.

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::mtls::VerifiedApiPeer;
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::routes::{ApiState, backend_unavailable_response, parse_job_id};
use rvisor_protocol::{JobCreateRequest, format_worker_id};

pub(crate) const LOCATIONS_PREFIX: &str = "/v1/internal/locations/";

pub(crate) enum LocationAuth<'a> {
    Unscoped,
    ScopedRouter(&'a RouterTokenScope),
    WorkerPeer(&'a VerifiedApiPeer),
}

fn in_tenant(scope: &RouterTokenScope, create: Option<&JobCreateRequest>) -> bool {
    create.is_some_and(|create| create.tenant_id == scope.tenant_id)
}

fn worker_scope_forbidden() -> HttpResponse {
    HttpResponse::error(
        true,
        403,
        "Forbidden",
        "forbidden",
        "worker credential is not authorized for this resource",
    )
}

pub(crate) fn handle_internal_location(
    req: &HttpRequest,
    raw_job_id: &str,
    state: &ApiState,
    auth: LocationAuth<'_>,
) -> HttpResponse {
    let (job_id, loc) = match auth {
        LocationAuth::ScopedRouter(scope) => {
            // One answer for every request outside the scope, whatever its method. A pool can list
            // a job that is not its tenant's, so the job's own record decides. A read that fails is
            // refused the same way: its error can depend on what the log holds for the job.
            let Ok(job_id) = parse_job_id(raw_job_id) else {
                return router_scope_forbidden(None);
            };
            if (req.method != "GET" && req.method != "HEAD")
                || !state
                    .ingress
                    .pool_has_replica(scope.tenant_id, &scope.service_id, job_id)
            {
                return router_scope_forbidden(None);
            }
            let Ok(loc) = state.backend.job_location(job_id) else {
                return router_scope_forbidden(None);
            };
            if !in_tenant(scope, loc.create_request.as_ref()) {
                return router_scope_forbidden(None);
            }
            (job_id, loc)
        }
        LocationAuth::WorkerPeer(peer) => {
            // Fail closed with uniform 403 Forbidden for any malformed, wrong-method, absent,
            // unplaced, unreadable, or unshared target so workers cannot probe foreign job IDs.
            if req.method != "GET" && req.method != "HEAD" {
                return worker_scope_forbidden();
            }
            let Ok(job_id) = parse_job_id(raw_job_id) else {
                return worker_scope_forbidden();
            };
            let Ok(loc) = state.backend.job_location(job_id) else {
                return worker_scope_forbidden();
            };
            let (Some(create), Some(placement)) = (&loc.create_request, &loc.placement) else {
                return worker_scope_forbidden();
            };
            let hosted_on_requester = loc.worker.as_ref().is_some_and(|w| {
                w.identity == peer.peer_id || format_worker_id(w.worker_id).as_str() == peer.peer_id
            });
            if !hosted_on_requester {
                let Ok(worker_nets) = state.backend.worker_networks(&peer.peer_id) else {
                    return worker_scope_forbidden();
                };
                let shares_home = placement.network_id != 0
                    && worker_nets.network_ids.contains(&placement.network_id);
                let shares_mesh = create
                    .mesh_ids
                    .iter()
                    .any(|&mid| mid != 0 && worker_nets.mesh_ids.contains(&mid));
                if !shares_home && !shares_mesh {
                    return worker_scope_forbidden();
                }
            }
            (job_id, loc)
        }
        LocationAuth::Unscoped => {
            if req.method != "GET" && req.method != "HEAD" {
                return HttpResponse::error(
                    true,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "use GET",
                )
                .with_header("Allow", "GET, HEAD");
            }
            let job_id = match parse_job_id(raw_job_id) {
                Ok(id) => id,
                Err(msg) => {
                    return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
                }
            };
            let loc = match state.backend.job_location(job_id) {
                Ok(read) => read,
                Err(err) => return backend_unavailable_response(&err, true),
            };
            (job_id, loc)
        }
    };
    // The log holds a placement only while the job is on a worker: an exit and a resume clear it.
    let (Some(create), Some(placement)) = (loc.create_request, loc.placement) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_placed",
            &format!("job {job_id} is not placed on a worker"),
        );
    };
    // A worker registers a sandbox under the job's own home network. A placement that names
    // another one was written before that rule, and its traffic cannot be sent anywhere safely.
    if job_id.private_network_id() != Some(placement.network_id) {
        return HttpResponse::error(
            true,
            409,
            "Conflict",
            "incompatible_placement",
            &format!(
                "job {job_id}'s placement does not carry the job's own home network; it has to be placed again"
            ),
        );
    }
    // The placement's worker id was assigned by the job's shard; another shard's scheduler may
    // have given the same number to another worker, so only that shard's registration counts.
    let Some(worker) = loc.worker else {
        return HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "worker_not_found",
            &format!(
                "job {job_id} is placed on worker {}, which is not registered with the job's shard",
                placement.worker_id
            ),
        );
    };

    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    // A number, unlike the public routes: the switch compares it with the membership feed's id.
    obj.insert("worker_id".into(), JsonValue::from(worker.worker_id));
    if !worker.spiffe_uri.is_empty() {
        obj.insert(
            "worker_spiffe_uri".into(),
            JsonValue::from(worker.spiffe_uri),
        );
    }
    // A worker that announced no tunnel address cannot be reached by another worker's switch.
    if !worker.tunnel_addr.is_empty() {
        obj.insert("tunnel_addr".into(), JsonValue::from(worker.tunnel_addr));
    }
    obj.insert(
        "region_id".into(),
        JsonValue::from(u32::from(job_id.region_id())),
    );
    obj.insert("epoch".into(), JsonValue::from(placement.epoch.0));
    obj.insert("tenant_id".into(), JsonValue::from(create.tenant_id));
    obj.insert(
        "environment_id".into(),
        JsonValue::from(create.environment_id),
    );
    obj.insert("network_id".into(), JsonValue::from(placement.network_id));
    obj.insert(
        "mesh_ids".into(),
        JsonValue::Array(
            create
                .mesh_ids
                .into_iter()
                .filter(|&id| id != 0)
                .map(JsonValue::from)
                .collect(),
        ),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}
