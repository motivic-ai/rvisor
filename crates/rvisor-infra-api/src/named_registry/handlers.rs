//! HTTP route handlers for tenant-scoped Named Images (`/v1/images/*`)
//! and Named Snapshots (`/v1/snapshots/*`).

use rvisor_common::id::ID_PREFIX_SNAP;
use rvisor_infra_registry::{NamedImageEntry, NamedSnapshotEntry, RegistryError};

use crate::http::{HttpRequest, HttpResponse};
use crate::routes::{ApiState, format_snapshot_id, parse_json_body_object, resolve_tenant_context};
use crate::tenancy::AuthIdentity;

use super::json_codec::{
    ImageRefInput, META_LABEL_DESCRIPTION, META_LABEL_SOURCE_JOB_ID, SnapshotExpiryInput,
    SnapshotRefInput, deleted_named_response, index_blob_from_digest, parse_put_named_image,
    parse_put_named_snapshot, render_named_image, render_named_image_list, render_named_snapshot,
    render_named_snapshot_list, validate_named_object_name,
};

/// Dispatch `/v1/images` and `/v1/images/<name>`.
pub(crate) fn dispatch_named_images(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.path == "/v1/images" {
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_list_named_images(req, auth, state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        };
    }

    if let Some(rest) = req.path.strip_prefix("/v1/images/") {
        if rest.is_empty() || rest.contains('/') {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_named_image(rest, req, auth, state),
            "PUT" => handle_put_named_image(rest, req, auth, state),
            "DELETE" => handle_delete_named_image(rest, req, auth, state),
            _ => HttpResponse::method_not_allowed(
                true,
                "GET, HEAD, PUT, DELETE",
                "supported methods: GET, PUT, DELETE",
            ),
        };
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route")
}

/// Handle `GET /v1/snapshots` (list non-expired tenant-scoped named snapshots).
pub(crate) fn handle_list_named_snapshots(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let now_ms = state.now_unix_ms();
    let entries: Vec<NamedSnapshotEntry> = state
        .named_registry
        .registry()
        .list_named_snapshots(tenant_id)
        .into_iter()
        .filter(|e| !e.is_expired(now_ms))
        .collect();
    HttpResponse::json(200, "OK", &render_named_snapshot_list(&entries))
}

/// Dispatch 2-segment `/v1/snapshots/<name>` for named snapshots (`GET`, `PUT`, `DELETE`).
///
/// Callers in `routes/mod.rs` route 3-segment `/v1/snapshots/<snap_id>/clone` and opaque
/// `snap-*` IDs before calling this dispatcher.
pub(crate) fn dispatch_named_snapshots(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    match req.method.as_str() {
        "GET" | "HEAD" => handle_get_named_snapshot(name, req, auth, state),
        "PUT" => handle_put_named_snapshot(name, req, auth, state),
        "DELETE" => handle_delete_named_snapshot(name, req, auth, state),
        _ => HttpResponse::method_not_allowed(
            true,
            "GET, HEAD, PUT, DELETE",
            "supported methods: GET, PUT, DELETE",
        ),
    }
}

fn handle_list_named_images(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let entries = state.named_registry.registry().list_named_images(tenant_id);
    HttpResponse::json(200, "OK", &render_named_image_list(&entries))
}

fn handle_get_named_image(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "image") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .named_registry
        .registry()
        .get_named_image(tenant_id, name)
    {
        Some(entry) => HttpResponse::json(200, "OK", &render_named_image(&entry)),
        None => HttpResponse::error(
            true,
            404,
            "Not Found",
            "named_image_not_found",
            &format!("named image `{name}` not found"),
        ),
    }
}

fn handle_put_named_image(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "image") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    let obj = match parse_json_body_object(req) {
        Ok(obj) => obj,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let parsed = match parse_put_named_image(&obj) {
        Ok(p) => p,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let tenant_id = match resolve_tenant_context(auth, req, parsed.tenant_id) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let image_blob = match parsed.image_ref {
        ImageRefInput::Blob(id) => {
            if matches!(auth, AuthIdentity::Tenant(_)) {
                return HttpResponse::error(
                    true,
                    403,
                    "Forbidden",
                    "forbidden",
                    "raw `image_blob` registration requires admin authorization; use a tenant-owned `image_id`",
                );
            }
            id
        }
        ImageRefInput::OpaqueId(opaque) => {
            let resolved = match auth {
                AuthIdentity::Tenant(_) => {
                    state.image_builds.resolve_built_image(tenant_id, &opaque)
                }
                AuthIdentity::Admin | AuthIdentity::Unauthenticated => state
                    .image_builds
                    .resolve_built_image(tenant_id, &opaque)
                    .or_else(|| state.image_builds.resolve_built_image_any(&opaque)),
            };
            match resolved {
                Some(id) => id,
                None => {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "image_not_found",
                        &format!("image `{opaque}` not found"),
                    );
                }
            }
        }
    };

    let now_ms = state.now_unix_ms();
    let registry = state.named_registry.registry();
    let existing = registry.get_named_image(tenant_id, name);
    let created_unix_ms = existing.as_ref().map_or(now_ms, |e| e.created_unix_ms);

    let entry = NamedImageEntry {
        tenant_id,
        name: name.to_owned(),
        image_blob,
        created_unix_ms,
        updated_unix_ms: now_ms,
        description: parsed.description,
        labels: parsed.labels,
    };

    match registry.put_named_image(entry) {
        Ok(saved) => HttpResponse::json(200, "OK", &render_named_image(&saved)),
        Err(err) => map_registry_error(err),
    }
}

fn handle_delete_named_image(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "image") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .named_registry
        .registry()
        .delete_named_image(tenant_id, name)
    {
        Ok(true) => deleted_named_response(name),
        Ok(false) => HttpResponse::error(
            true,
            404,
            "Not Found",
            "named_image_not_found",
            &format!("named image `{name}` not found"),
        ),
        Err(err) => map_registry_error(err),
    }
}

fn handle_get_named_snapshot(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "snapshot") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let now_ms = state.now_unix_ms();
    match state
        .named_registry
        .registry()
        .get_named_snapshot(tenant_id, name)
    {
        Some(entry) if !entry.is_expired(now_ms) => {
            HttpResponse::json(200, "OK", &render_named_snapshot(&entry))
        }
        _ => HttpResponse::error(
            true,
            404,
            "Not Found",
            "named_snapshot_not_found",
            &format!("named snapshot `{name}` not found"),
        ),
    }
}

fn handle_put_named_snapshot(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "snapshot") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    if name.starts_with(ID_PREFIX_SNAP) {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "named snapshot name must not start with the reserved `snap-` prefix",
        );
    }
    let obj = match parse_json_body_object(req) {
        Ok(obj) => obj,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let parsed = match parse_put_named_snapshot(&obj) {
        Ok(p) => p,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg),
    };
    let tenant_id = match resolve_tenant_context(auth, req, parsed.tenant_id) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let (manifest, snapshot_id) = match parsed.snapshot_ref {
        SnapshotRefInput::Blob(blob) => {
            if matches!(auth, AuthIdentity::Tenant(_)) {
                return HttpResponse::error(
                    true,
                    403,
                    "Forbidden",
                    "forbidden",
                    "raw `manifest_blob` registration requires admin authorization; use a tenant-owned `snapshot_id`",
                );
            }
            let sid = format_snapshot_id(&blob.digest);
            (blob, Some(sid))
        }
        SnapshotRefInput::OpaqueId {
            snapshot_id,
            manifest,
        } => {
            if let Some(digest) = state.snapshots.resolve(tenant_id, &snapshot_id) {
                let resolved_blob = index_blob_from_digest(digest);
                if let Some(explicit) = manifest
                    && explicit != resolved_blob
                {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`manifest_blob` does not match the digest of `snapshot_id`",
                    );
                }
                (resolved_blob, Some(snapshot_id))
            } else if !matches!(auth, AuthIdentity::Tenant(_))
                && let Some(explicit) = manifest
            {
                (explicit, Some(snapshot_id))
            } else {
                return HttpResponse::error(
                    true,
                    404,
                    "Not Found",
                    "snapshot_not_found",
                    &format!("snapshot `{snapshot_id}` not found"),
                );
            }
        }
    };

    let now_ms = state.now_unix_ms();
    let expires_unix_ms = match parsed.expiry {
        Some(SnapshotExpiryInput::TtlMs(ttl)) => Some(now_ms.saturating_add(ttl)),
        Some(SnapshotExpiryInput::ExpiresAtUnixMs(exp)) => Some(exp),
        None => None,
    };

    let mut labels = parsed.labels;
    if let Some(desc) = parsed.description {
        labels.insert(META_LABEL_DESCRIPTION.to_owned(), desc);
    }
    if let Some(job_id) = parsed.source_job_id {
        labels.insert(META_LABEL_SOURCE_JOB_ID.to_owned(), job_id);
    }

    let registry = state.named_registry.registry();
    let existing = registry
        .get_named_snapshot(tenant_id, name)
        .filter(|e| !e.is_expired(now_ms));
    let created_unix_ms = existing.as_ref().map_or(now_ms, |e| e.created_unix_ms);

    let entry = NamedSnapshotEntry {
        tenant_id,
        name: name.to_owned(),
        manifest,
        snapshot_id,
        created_unix_ms,
        updated_unix_ms: now_ms,
        expires_unix_ms,
        labels,
    };

    match registry.put_named_snapshot(entry) {
        Ok(saved) => HttpResponse::json(200, "OK", &render_named_snapshot(&saved)),
        Err(err) => map_registry_error(err),
    }
}

fn handle_delete_named_snapshot(
    name: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(msg) = validate_named_object_name(name, "snapshot") {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state
        .named_registry
        .registry()
        .delete_named_snapshot(tenant_id, name)
    {
        Ok(true) => deleted_named_response(name),
        Ok(false) => HttpResponse::error(
            true,
            404,
            "Not Found",
            "named_snapshot_not_found",
            &format!("named snapshot `{name}` not found"),
        ),
        Err(err) => map_registry_error(err),
    }
}

fn map_registry_error(err: RegistryError) -> HttpResponse {
    match err {
        RegistryError::InvalidInput(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
        }
        RegistryError::NotFound(msg) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &msg)
        }
        other => HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "registry_error",
            &other.to_string(),
        ),
    }
}
