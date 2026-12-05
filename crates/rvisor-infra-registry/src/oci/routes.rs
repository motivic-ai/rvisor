//! HTTP route dispatch for the standard OCI Distribution Specification v2 surface (`/v2/`).

use rvisor_blob::format_key;
use rvisor_common::http1::percent_decode;
use rvisor_common::json::{Value as JsonValue, to_string as json_to_string};

use crate::http::{HttpRequest, HttpResponse};

use super::auth::{
    OciAction, OciAuthError, OciPrincipal, extract_bearer_token, extract_exchange_credential,
};
use super::ingest::{oci_named_image_name, put_and_ingest_manifest};
use super::{
    OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE, OciBlobRecord, OciError, OciErrorCode,
    OciRegistry, parse_sha256_digest, validate_repo_name, validate_tag,
};

#[cfg(test)]
#[path = "routes_test.rs"]
mod tests;

/// Custom response header carrying the ingested `rvisor-blob` `ImageIndex` key (`i/<64-hex>`).
pub const X_RVISOR_IMAGE_BLOB_HEADER: &str = "X-Rvisor-Image-Blob";
/// Custom response header carrying the bound `ManifestRegistry` named-image key.
pub const X_RVISOR_NAMED_IMAGE_HEADER: &str = "X-Rvisor-Named-Image";

enum OciRoute<'a> {
    VersionCheck,
    TokenExchange,
    BlobUploadsStart { repo: &'a str },
    BlobUploadSession { repo: &'a str, uuid: &'a str },
    Blob { repo: &'a str, digest: &'a str },
    Manifest { repo: &'a str, reference: &'a str },
    TagsList { repo: &'a str },
}

/// Dispatch a `/v2` or `/v2/...` [`HttpRequest`] into an OCI Distribution v2 [`HttpResponse`].
pub(crate) fn handle_oci_request(registry: &OciRegistry, req: &HttpRequest) -> HttpResponse {
    let Some(route) = parse_oci_route(&req.path) else {
        return OciError::new(
            OciErrorCode::NameUnknown,
            format!("unrecognized OCI endpoint '{}'", req.path),
        )
        .into_http_response();
    };

    match route {
        OciRoute::VersionCheck => handle_version_check(registry, req),
        OciRoute::TokenExchange => handle_token_exchange(registry, req),
        OciRoute::BlobUploadsStart { repo } => handle_blob_uploads_start(registry, req, repo),
        OciRoute::BlobUploadSession { repo, uuid } => {
            handle_blob_upload_session(registry, req, repo, uuid)
        }
        OciRoute::Blob { repo, digest } => handle_blob(registry, req, repo, digest),
        OciRoute::Manifest { repo, reference } => handle_manifest(registry, req, repo, reference),
        OciRoute::TagsList { repo } => handle_tags_list(registry, req, repo),
    }
}

/// Parse an OCI Distribution v2 path, extracting multi-segment repository `<name>` from the right.
fn parse_oci_route(path: &str) -> Option<OciRoute<'_>> {
    if path == "/v2" || path == "/v2/" {
        return Some(OciRoute::VersionCheck);
    }
    let rest = path.strip_prefix("/v2/")?;
    if rest == "token" {
        return Some(OciRoute::TokenExchange);
    }
    if let Some(repo) = rest
        .strip_suffix("/blobs/uploads/")
        .or_else(|| rest.strip_suffix("/blobs/uploads"))
    {
        return Some(OciRoute::BlobUploadsStart { repo });
    }
    if let Some((repo, uuid)) = rest.rsplit_once("/blobs/uploads/")
        && !uuid.is_empty()
        && !uuid.contains('/')
    {
        return Some(OciRoute::BlobUploadSession { repo, uuid });
    }
    if let Some((repo, digest)) = rest.rsplit_once("/blobs/")
        && !digest.is_empty()
        && !digest.contains('/')
    {
        return Some(OciRoute::Blob { repo, digest });
    }
    if let Some((repo, reference)) = rest.rsplit_once("/manifests/")
        && !reference.is_empty()
        && !reference.contains('/')
    {
        return Some(OciRoute::Manifest { repo, reference });
    }
    if let Some(repo) = rest.strip_suffix("/tags/list") {
        return Some(OciRoute::TagsList { repo });
    }
    None
}

fn oci_ok_empty(status: u16, reason: &'static str) -> HttpResponse {
    HttpResponse::new(status, reason, "", Vec::new())
        .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
}

fn www_authenticate_header(registry: &OciRegistry, scope: Option<&str>) -> String {
    match scope {
        Some(s) => format!(
            "Bearer realm=\"{}\",service=\"{}\",scope=\"{s}\"",
            registry.realm_url, registry.service_name
        ),
        None => format!(
            "Bearer realm=\"{}\",service=\"{}\"",
            registry.realm_url, registry.service_name
        ),
    }
}

fn unauthorized_response(
    registry: &OciRegistry,
    message: impl Into<String>,
    scope: Option<&str>,
) -> HttpResponse {
    OciError::new(OciErrorCode::Unauthorized, message)
        .into_http_response()
        .with_header("WWW-Authenticate", www_authenticate_header(registry, scope))
}

#[allow(clippy::result_large_err)]
fn authenticate_bearer(
    registry: &OciRegistry,
    req: &HttpRequest,
    scope: Option<&str>,
) -> Result<OciPrincipal, HttpResponse> {
    let Some(auth_hdr) = req.header("authorization") else {
        return Err(unauthorized_response(
            registry,
            "authentication required",
            scope,
        ));
    };
    let Some(token) = extract_bearer_token(auth_hdr) else {
        return Err(unauthorized_response(
            registry,
            "Bearer authentication required",
            scope,
        ));
    };
    registry
        .authenticator
        .authenticate_bearer(token)
        .map_err(|err| match err {
            OciAuthError::Unauthorized(msg) => unauthorized_response(registry, msg, scope),
            OciAuthError::Denied(msg) => {
                OciError::new(OciErrorCode::Denied, msg).into_http_response()
            }
        })
}

#[allow(clippy::result_large_err)]
fn authenticate_repo_action(
    registry: &OciRegistry,
    req: &HttpRequest,
    repo: &str,
    action: OciAction,
) -> Result<OciPrincipal, HttpResponse> {
    let challenge_scope = validate_repo_name(repo)
        .ok()
        .map(|()| format!("repository:{repo}:{}", action.as_scope_str()));
    let principal = authenticate_bearer(registry, req, challenge_scope.as_deref())?;

    if let Err(err) = validate_repo_name(repo) {
        return Err(err.into_http_response());
    }

    if !principal.allows(repo, action) {
        return Err(OciError::new(
            OciErrorCode::Denied,
            format!(
                "requested access to repository '{repo}' ({}) is denied",
                action.as_scope_str()
            ),
        )
        .into_http_response());
    }

    Ok(principal)
}

fn handle_version_check(registry: &OciRegistry, req: &HttpRequest) -> HttpResponse {
    let is_head = match req.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            return OciError::new(OciErrorCode::Unsupported, "unsupported method for /v2/")
                .into_http_response();
        }
    };
    if let Err(resp) = authenticate_bearer(registry, req, None) {
        return resp;
    }
    HttpResponse::json(200, "OK", "{}\n")
        .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
        .with_suppress_body(is_head)
}

fn handle_token_exchange(registry: &OciRegistry, req: &HttpRequest) -> HttpResponse {
    if req.method != "GET" {
        return OciError::new(
            OciErrorCode::Unsupported,
            "unsupported method for /v2/token",
        )
        .into_http_response();
    }

    let Some(auth_hdr) = req.header("authorization") else {
        return OciError::new(OciErrorCode::Unauthorized, "missing Authorization header")
            .into_http_response()
            .with_header(
                "WWW-Authenticate",
                format!("Basic realm=\"{}\"", registry.service_name),
            );
    };
    let Some(cred) = extract_exchange_credential(auth_hdr) else {
        return OciError::new(
            OciErrorCode::Unauthorized,
            "expected Basic or Bearer workspace credentials",
        )
        .into_http_response()
        .with_header(
            "WWW-Authenticate",
            format!("Basic realm=\"{}\"", registry.service_name),
        );
    };

    let scope = match query_param(req.query.as_deref(), "scope") {
        Ok(val) => val,
        Err(err) => return err.into_http_response(),
    };

    match registry
        .authenticator
        .exchange_workspace_token(&cred, scope.as_deref())
    {
        Ok(issued) => {
            let tok_json = json_to_string(&JsonValue::String(issued.token));
            let body = format!(
                "{{\"token\":{tok_json},\"access_token\":{tok_json},\"expires_in\":{}}}\n",
                issued.expires_in_secs
            );
            HttpResponse::json(200, "OK", body)
                .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
        }
        Err(OciAuthError::Unauthorized(msg)) => {
            OciError::new(OciErrorCode::Unauthorized, msg).into_http_response()
        }
        Err(OciAuthError::Denied(msg)) => {
            OciError::new(OciErrorCode::Denied, msg).into_http_response()
        }
    }
}

fn handle_blob(
    registry: &OciRegistry,
    req: &HttpRequest,
    repo: &str,
    digest: &str,
) -> HttpResponse {
    let is_head = match req.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            return OciError::new(
                OciErrorCode::Unsupported,
                "unsupported method for /v2/<name>/blobs/<digest>",
            )
            .into_http_response();
        }
    };

    let principal = match authenticate_repo_action(registry, req, repo, OciAction::Pull) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Err(err) = parse_sha256_digest(digest) {
        return err.into_http_response();
    }

    let record = {
        let guard = registry.store.read().unwrap_or_else(|e| e.into_inner());
        if !guard
            .repo_blobs
            .contains(&(principal.tenant_id, repo.to_owned(), digest.to_owned()))
        {
            None
        } else {
            guard
                .blobs
                .get(&(principal.tenant_id, digest.to_owned()))
                .cloned()
        }
    };
    let Some(record) = record else {
        return OciError::new(
            OciErrorCode::BlobUnknown,
            format!("blob '{digest}' not found in repository '{repo}'"),
        )
        .into_http_response();
    };

    if is_head {
        return HttpResponse::new(200, "OK", "application/octet-stream", Vec::new())
            .with_header("Content-Length", record.size.to_string())
            .with_header("Docker-Content-Digest", digest)
            .with_header("Accept-Ranges", "bytes")
            .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
            .with_suppress_body(true);
    }

    if let Some(range_hdr) = req.header("range") {
        let (start, end) = match parse_http_byte_range(range_hdr, record.size) {
            Ok(r) => r,
            Err(err) => {
                return err
                    .into_http_response()
                    .with_header("Content-Range", format!("bytes */{}", record.size));
            }
        };
        let len = match usize::try_from(end - start + 1) {
            Ok(n) => n,
            Err(_) => {
                return OciError::new(
                    OciErrorCode::RangeNotSatisfiable,
                    "requested byte range exceeds platform limits",
                )
                .into_http_response();
            }
        };
        let bytes = match registry.blob_store.get_range(&record.blob_id, start, len) {
            Ok(b) => b,
            Err(err) => {
                return OciError::new(
                    OciErrorCode::Internal,
                    format!("failed to read blob range: {err}"),
                )
                .into_http_response();
            }
        };
        return HttpResponse::new(206, "Partial Content", "application/octet-stream", bytes)
            .with_header(
                "Content-Range",
                format!("bytes {start}-{end}/{}", record.size),
            )
            .with_header("Accept-Ranges", "bytes")
            .with_header("Docker-Content-Digest", digest)
            .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE);
    }

    let bytes = match registry.blob_store.get(&record.blob_id) {
        Ok(b) => b,
        Err(err) => {
            return OciError::new(
                OciErrorCode::Internal,
                format!("failed to read blob: {err}"),
            )
            .into_http_response();
        }
    };
    HttpResponse::new(200, "OK", "application/octet-stream", bytes)
        .with_header("Accept-Ranges", "bytes")
        .with_header("Docker-Content-Digest", digest)
        .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
}

fn handle_blob_uploads_start(
    registry: &OciRegistry,
    req: &HttpRequest,
    repo: &str,
) -> HttpResponse {
    if req.method != "POST" {
        return OciError::new(
            OciErrorCode::Unsupported,
            "unsupported method for /v2/<name>/blobs/uploads/",
        )
        .into_http_response();
    }

    let principal = match authenticate_repo_action(registry, req, repo, OciAction::Push) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let digest_param = match query_param(req.query.as_deref(), "digest") {
        Ok(v) => v,
        Err(err) => return err.into_http_response(),
    };
    let mount_param = match query_param(req.query.as_deref(), "mount") {
        Ok(v) => v,
        Err(err) => return err.into_http_response(),
    };
    let from_param = match query_param(req.query.as_deref(), "from") {
        Ok(v) => v,
        Err(err) => return err.into_http_response(),
    };

    // Same-tenant cross-repo blob mount: `?mount=<digest>&from=<other_repo>`.
    if let (Some(mount_digest), Some(from_repo)) = (mount_param.as_deref(), from_param.as_deref()) {
        if let Err(err) = parse_sha256_digest(mount_digest) {
            return err.into_http_response();
        }
        if let Err(err) = validate_repo_name(from_repo) {
            return err.into_http_response();
        }
        if principal.allows(from_repo, OciAction::Pull) {
            let mut guard = registry.store.write().unwrap_or_else(|e| e.into_inner());
            let source_exists = guard.repo_blobs.contains(&(
                principal.tenant_id,
                from_repo.to_owned(),
                mount_digest.to_owned(),
            )) && guard
                .blobs
                .contains_key(&(principal.tenant_id, mount_digest.to_owned()));
            if source_exists {
                guard.repo_blobs.insert((
                    principal.tenant_id,
                    repo.to_owned(),
                    mount_digest.to_owned(),
                ));
                return oci_ok_empty(201, "Created")
                    .with_header("Location", format!("/v2/{repo}/blobs/{mount_digest}"))
                    .with_header("Docker-Content-Digest", mount_digest);
            }
        }
        // Per OCI spec, when a mount cannot be satisfied (e.g. missing in source repo, different
        // tenant, or no pull access on `from`), fall back to starting a new upload session (202).
    }

    // Monolithic blob upload: `POST /v2/<name>/blobs/uploads/?digest=<digest>`.
    if let Some(digest) = digest_param.as_deref() {
        let completed =
            match registry
                .uploads
                .store_monolithic(digest, &req.body, registry.blob_store.as_ref())
            {
                Ok(c) => c,
                Err(err) => return err.into_http_response(),
            };
        record_tenant_blob(
            registry,
            principal.tenant_id,
            repo,
            completed.digest.clone(),
            OciBlobRecord {
                blob_id: completed.blob_id,
                size: completed.size,
                media_type: None,
            },
        );
        return oci_ok_empty(201, "Created")
            .with_header("Location", format!("/v2/{repo}/blobs/{}", completed.digest))
            .with_header("Docker-Content-Digest", completed.digest);
    }

    // Start a new chunked upload session.
    let session = match registry.uploads.start(principal.tenant_id, repo) {
        Ok(s) => s,
        Err(err) => return err.into_http_response(),
    };
    oci_ok_empty(202, "Accepted")
        .with_header(
            "Location",
            format!("/v2/{repo}/blobs/uploads/{}", session.uuid),
        )
        .with_header("Range", session.range_header())
        .with_header("Docker-Upload-UUID", session.uuid)
}

fn handle_blob_upload_session(
    registry: &OciRegistry,
    req: &HttpRequest,
    repo: &str,
    uuid: &str,
) -> HttpResponse {
    if !matches!(req.method.as_str(), "GET" | "PATCH" | "PUT" | "DELETE") {
        return OciError::new(
            OciErrorCode::Unsupported,
            "unsupported method for /v2/<name>/blobs/uploads/<uuid>",
        )
        .into_http_response();
    }

    let principal = match authenticate_repo_action(registry, req, repo, OciAction::Push) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match req.method.as_str() {
        "GET" => match registry.uploads.status(uuid, principal.tenant_id, repo) {
            Ok(info) => oci_ok_empty(204, "No Content")
                .with_header(
                    "Location",
                    format!("/v2/{repo}/blobs/uploads/{}", info.uuid),
                )
                .with_header("Range", info.range_header())
                .with_header("Docker-Upload-UUID", info.uuid),
            Err(err) => err.into_http_response(),
        },
        "PATCH" => {
            let content_range = req.header("content-range");
            match registry.uploads.append_chunk(
                uuid,
                principal.tenant_id,
                repo,
                content_range,
                &req.body,
            ) {
                Ok(info) => oci_ok_empty(202, "Accepted")
                    .with_header(
                        "Location",
                        format!("/v2/{repo}/blobs/uploads/{}", info.uuid),
                    )
                    .with_header("Range", info.range_header())
                    .with_header("Docker-Upload-UUID", info.uuid),
                Err(err) => err.into_http_response(),
            }
        }
        "PUT" => {
            let digest = match query_param(req.query.as_deref(), "digest") {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return OciError::new(
                        OciErrorCode::DigestInvalid,
                        "missing required 'digest' query parameter",
                    )
                    .into_http_response();
                }
                Err(err) => return err.into_http_response(),
            };
            let content_range = req.header("content-range");
            let completed = match registry.uploads.finish(
                uuid,
                principal.tenant_id,
                repo,
                &digest,
                content_range,
                &req.body,
                registry.blob_store.as_ref(),
            ) {
                Ok(c) => c,
                Err(err) => return err.into_http_response(),
            };
            record_tenant_blob(
                registry,
                principal.tenant_id,
                repo,
                completed.digest.clone(),
                OciBlobRecord {
                    blob_id: completed.blob_id,
                    size: completed.size,
                    media_type: None,
                },
            );
            oci_ok_empty(201, "Created")
                .with_header("Location", format!("/v2/{repo}/blobs/{}", completed.digest))
                .with_header("Docker-Content-Digest", completed.digest)
        }
        "DELETE" => match registry.uploads.cancel(uuid, principal.tenant_id, repo) {
            Ok(()) => oci_ok_empty(204, "No Content"),
            Err(err) => err.into_http_response(),
        },
        _ => unreachable!(),
    }
}

fn handle_manifest(
    registry: &OciRegistry,
    req: &HttpRequest,
    repo: &str,
    reference: &str,
) -> HttpResponse {
    let action = match req.method.as_str() {
        "GET" | "HEAD" => OciAction::Pull,
        "PUT" => OciAction::Push,
        "DELETE" => OciAction::Delete,
        _ => {
            return OciError::new(
                OciErrorCode::Unsupported,
                "unsupported method for /v2/<name>/manifests/<reference>",
            )
            .into_http_response();
        }
    };

    let principal = match authenticate_repo_action(registry, req, repo, action) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match req.method.as_str() {
        "GET" | "HEAD" => {
            if reference.starts_with("sha256:") {
                if let Err(err) = parse_sha256_digest(reference) {
                    return err.into_http_response();
                }
            } else if let Err(err) = validate_tag(reference) {
                return err.into_http_response();
            }

            let Some(record) = registry.lookup_manifest(principal.tenant_id, repo, reference)
            else {
                return OciError::new(
                    OciErrorCode::ManifestUnknown,
                    format!("manifest '{repo}:{reference}' not found"),
                )
                .into_http_response();
            };

            let is_head = req.method == "HEAD";
            let mut resp = if is_head {
                HttpResponse::new(200, "OK", "", Vec::new())
                    .with_header("Content-Type", record.media_type)
                    .with_header("Content-Length", record.size.to_string())
                    .with_suppress_body(true)
            } else {
                let bytes = match registry.blob_store.get(&record.manifest_blob_id) {
                    Ok(b) => b,
                    Err(err) => {
                        return OciError::new(
                            OciErrorCode::Internal,
                            format!("failed to read stored manifest blob: {err}"),
                        )
                        .into_http_response();
                    }
                };
                HttpResponse::new(200, "OK", "", bytes)
                    .with_header("Content-Type", record.media_type)
            };
            resp = resp
                .with_header("Docker-Content-Digest", record.digest)
                .with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE);
            if let Some(img_id) = record.image_blob_id
                && let Ok(key) = format_key(&img_id)
            {
                resp = resp.with_header(X_RVISOR_IMAGE_BLOB_HEADER, key);
            }
            if let Some(named) = record.named_image_name {
                resp = resp.with_header(X_RVISOR_NAMED_IMAGE_HEADER, named);
            }
            resp
        }
        "PUT" => {
            let outcome = match put_and_ingest_manifest(
                registry,
                principal.tenant_id,
                repo,
                reference,
                req.header("content-type"),
                &req.body,
            ) {
                Ok(out) => out,
                Err(err) => return err.into_http_response(),
            };
            let mut resp = oci_ok_empty(201, "Created")
                .with_header(
                    "Location",
                    format!("/v2/{repo}/manifests/{}", outcome.manifest_digest),
                )
                .with_header("Docker-Content-Digest", outcome.manifest_digest);
            if let Some(img_id) = outcome.image_blob_id
                && let Ok(key) = format_key(&img_id)
            {
                resp = resp.with_header(X_RVISOR_IMAGE_BLOB_HEADER, key);
            }
            if let Some(named) = outcome.named_image_name {
                resp = resp.with_header(X_RVISOR_NAMED_IMAGE_HEADER, named);
            }
            resp
        }
        "DELETE" => handle_delete_manifest(registry, principal.tenant_id, repo, reference),
        _ => unreachable!(),
    }
}

fn handle_delete_manifest(
    registry: &OciRegistry,
    tenant_id: rvisor_protocol::ProjectId,
    repo: &str,
    reference: &str,
) -> HttpResponse {
    let is_digest = reference.starts_with("sha256:");
    if is_digest {
        if let Err(err) = parse_sha256_digest(reference) {
            return err.into_http_response();
        }
    } else if let Err(err) = validate_tag(reference) {
        return err.into_http_response();
    }

    let removed_tags: Vec<String> = {
        let mut guard = registry.store.write().unwrap_or_else(|e| e.into_inner());
        if is_digest {
            let key = (tenant_id, repo.to_owned(), reference.to_owned());
            if guard.manifests_by_digest.remove(&key).is_none() {
                return OciError::new(
                    OciErrorCode::ManifestUnknown,
                    format!("manifest '{repo}@{reference}' not found"),
                )
                .into_http_response();
            }
            let mut tags_to_remove = Vec::new();
            if let Some(tag_map) = guard.tags.get_mut(&(tenant_id, repo.to_owned())) {
                tag_map.retain(|tag, dig| {
                    if dig == reference {
                        tags_to_remove.push(tag.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            tags_to_remove
        } else {
            let Some(tag_map) = guard.tags.get_mut(&(tenant_id, repo.to_owned())) else {
                return OciError::new(
                    OciErrorCode::ManifestUnknown,
                    format!("tag '{repo}:{reference}' not found"),
                )
                .into_http_response();
            };
            if tag_map.remove(reference).is_none() {
                return OciError::new(
                    OciErrorCode::ManifestUnknown,
                    format!("tag '{repo}:{reference}' not found"),
                )
                .into_http_response();
            }
            vec![reference.to_owned()]
        }
    };

    for tag in removed_tags {
        let bound = oci_named_image_name(repo, &tag);
        let _ = registry
            .manifest_registry
            .delete_named_image(tenant_id, &bound);
    }

    oci_ok_empty(202, "Accepted")
}

fn handle_tags_list(registry: &OciRegistry, req: &HttpRequest, repo: &str) -> HttpResponse {
    if req.method != "GET" {
        return OciError::new(
            OciErrorCode::Unsupported,
            "unsupported method for /v2/<name>/tags/list",
        )
        .into_http_response();
    }

    let principal = match authenticate_repo_action(registry, req, repo, OciAction::Pull) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let last = match query_param(req.query.as_deref(), "last") {
        Ok(v) => v,
        Err(err) => return err.into_http_response(),
    };
    let limit = match query_param(req.query.as_deref(), "n") {
        Ok(Some(raw)) => match raw.parse::<usize>() {
            Ok(n) => Some(n),
            Err(_) => {
                return OciError::new(
                    OciErrorCode::NameInvalid,
                    format!("invalid pagination parameter n='{raw}'"),
                )
                .into_http_response();
            }
        },
        Ok(None) => None,
        Err(err) => return err.into_http_response(),
    };

    let tags: Vec<String> = {
        let guard = registry.store.read().unwrap_or_else(|e| e.into_inner());
        let mut iter = guard
            .tags
            .get(&(principal.tenant_id, repo.to_owned()))
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|t| last.as_deref().is_none_or(|l| t.as_str() > l))
            .cloned();
        match limit {
            Some(n) => iter.by_ref().take(n).collect(),
            None => iter.collect(),
        }
    };

    let repo_json = json_to_string(&JsonValue::String(repo.to_owned()));
    let mut tags_json = String::from("[");
    for (idx, tag) in tags.iter().enumerate() {
        if idx > 0 {
            tags_json.push(',');
        }
        tags_json.push_str(&json_to_string(&JsonValue::String(tag.clone())));
    }
    tags_json.push(']');

    let body = format!("{{\"name\":{repo_json},\"tags\":{tags_json}}}\n");
    HttpResponse::json(200, "OK", body).with_header(OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE)
}

fn record_tenant_blob(
    registry: &OciRegistry,
    tenant_id: rvisor_protocol::ProjectId,
    repo: &str,
    digest: String,
    record: OciBlobRecord,
) {
    let mut guard = registry.store.write().unwrap_or_else(|e| e.into_inner());
    guard.blobs.insert((tenant_id, digest.clone()), record);
    guard
        .repo_blobs
        .insert((tenant_id, repo.to_owned(), digest));
}

fn query_param(query: Option<&str>, key: &str) -> Result<Option<String>, OciError> {
    let Some(q) = query.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            let decoded = percent_decode(v).map_err(|err| {
                OciError::new(
                    OciErrorCode::BlobUploadInvalid,
                    format!("invalid percent-encoding in query parameter '{key}': {err}"),
                )
            })?;
            return Ok(Some(decoded));
        }
    }
    Ok(None)
}

/// Parse an HTTP `Range: bytes=<start>-<end>` header against a resource of `total_size` bytes.
pub(crate) fn parse_http_byte_range(raw: &str, total_size: u64) -> Result<(u64, u64), OciError> {
    if total_size == 0 {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            "cannot serve byte range for empty blob",
        ));
    }
    let trimmed = raw.trim();
    let Some(spec) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("unsupported Range unit '{raw}'"),
        ));
    };
    if spec.contains(',') {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            "multi-range requests are not supported",
        ));
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("malformed Range header '{raw}'"),
        ));
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        // Suffix range: `bytes=-<suffix_len>`
        let suffix = end_str.parse::<u64>().map_err(|_| {
            OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                format!("invalid suffix range '{raw}'"),
            )
        })?;
        if suffix == 0 {
            return Err(OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                "zero-length suffix range",
            ));
        }
        let start = total_size.saturating_sub(suffix);
        return Ok((start, total_size - 1));
    }

    let start = start_str.parse::<u64>().map_err(|_| {
        OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("invalid range start '{start_str}'"),
        )
    })?;
    if start >= total_size {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("range start {start} >= blob size {total_size}"),
        ));
    }

    let end = if end_str.is_empty() {
        total_size - 1
    } else {
        let parsed = end_str.parse::<u64>().map_err(|_| {
            OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                format!("invalid range end '{end_str}'"),
            )
        })?;
        if parsed < start {
            return Err(OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                format!("range end {parsed} precedes start {start}"),
            ));
        }
        parsed.min(total_size - 1)
    };

    Ok((start, end))
}
