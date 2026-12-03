//! `GET /v1/internal/locations/<job_id>`: where a placed job runs, for the switches and the
//! edge that send traffic to it. Answered from the job's create and placement records and the
//! worker's registration. Read with the ingress signer token or the admin key; a scoped router
//! token reads only a job of its own tenant that its own service's pool lists.

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::routes::{ApiState, backend_unavailable_response, parse_job_id};
use rvisor_protocol::JobCreateRequest;

pub(crate) const LOCATIONS_PREFIX: &str = "/v1/internal/locations/";

fn in_tenant(scope: &RouterTokenScope, create: Option<&JobCreateRequest>) -> bool {
    create.is_some_and(|create| create.tenant_id == scope.tenant_id)
}

pub(crate) fn handle_internal_location(
    req: &HttpRequest,
    raw_job_id: &str,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    if let Some(scope) = scope {
        // One answer for every request outside the scope, whatever its method. A pool can list
        // a job that is not its tenant's, so the job's own record decides, before its shard's
        // workers are read. A read that fails is refused the same way: its error can depend on
        // what the log holds for the job.
        let in_scope = parse_job_id(raw_job_id).is_ok_and(|job_id| {
            (req.method == "GET" || req.method == "HEAD")
                && state
                    .ingress
                    .pool_has_replica(scope.tenant_id, &scope.service_id, job_id)
                && state
                    .backend
                    .query_job(job_id)
                    .is_ok_and(|status| in_tenant(scope, status.create_request.as_ref()))
        });
        if !in_scope {
            return router_scope_forbidden(None);
        }
    }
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
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let (status, workers) = match state.backend.job_and_workers(job_id) {
        Ok(read) => read,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    // The answer is built from this read, so its record decides again.
    if let Some(scope) = scope
        && !in_tenant(scope, status.create_request.as_ref())
    {
        return router_scope_forbidden(None);
    }
    // The log holds a placement only while the job is on a worker: an exit and a resume clear it.
    let (Some(create), Some(placement)) = (status.create_request, status.placement) else {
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
    // have given the same number to another worker, so only that shard's registrations count.
    let Some(worker) = workers
        .into_iter()
        .find(|w| w.worker_id == placement.worker_id)
    else {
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
