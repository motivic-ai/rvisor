//! Job-scoped [`DataGrant`] issuance bound to the hosting worker's persisted SPIFFE URI
//! (`#1606`, `#2116`).
//!
//! `POST /v1/sandboxes/<job_id>/data-grants` and `POST /internal/v1/sandboxes/<job_id>/data-grants`
//! resolve the job's current placement and hosting worker via a single `QueryJobLocation` RPC,
//! verify that the hosting worker has a persisted `spiffe://` URI extracted from its mTLS SVID at
//! scheduler join (failing closed if absent — never falling back to a numeric `worker_id` or
//! unverified identity string), and mint an Ed25519-signed binary [`DataGrant`] via
//! [`DataGrantIssuer`].

use rvisor_common::base64::encode_std;
use rvisor_infra_data::is_reserved_namespace;
use rvisor_infra_log::JobLocation;
use rvisor_infra_svid::DataGrantIssuer;
use rvisor_protocol::{
    DATA_GRANT_EPHEMERAL_KINDS_MASK, DATA_GRANT_HOLDER_SCHEME, DATA_GRANT_OP_DELETE,
    DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DATA_GRANT_OPS_MASK, DataGrant, DataGrantEntry,
    MAX_DATA_GRANT_AUDIENCE_LEN, MAX_DATA_GRANT_ENTRIES, MAX_DATA_GRANT_HOLDER_LEN,
    MAX_DATA_GRANT_NAMESPACE_LEN, ProjectId, is_valid_data_object_kind,
};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{ApiState, backend_unavailable_response, get_non_null, parse_job_id};
use crate::tenancy::AuthIdentity;

/// Default TTL (5 minutes) for issued job [`DataGrant`] tokens when the caller omits `ttl_ms`.
pub const DEFAULT_DATA_GRANT_TTL_MS: u64 = 300_000;

/// Maximum permitted TTL (1 hour) for issued job [`DataGrant`] tokens.
pub const MAX_DATA_GRANT_TTL_MS: u64 = 3_600_000;

/// Request parameters for minting a job-scoped [`DataGrant`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DataGrantIssueParams {
    /// Optional target data service audience override (for cross-region grants).
    /// When `None`, falls back to the API server's configured `data_grant_audience`.
    pub audience: Option<String>,
    /// Optional data namespace. Defaults to `tenant-<tenant_id>` when `None`.
    pub namespace: Option<String>,
    /// Optional grant lifetime in milliseconds (`1..=MAX_DATA_GRANT_TTL_MS`).
    /// Defaults to the API server's configured `data_grant_default_ttl_ms`.
    pub ttl_ms: Option<u64>,
    /// Bitmask of object kinds the job may create as ephemeral objects (bits `1..=8`).
    pub ephemeral_kinds: u16,
    /// Per-object capability entries (sorted and deduplication-checked during minting).
    pub entries: Vec<DataGrantEntry>,
}

/// Signed [`DataGrant`] together with its validated structured fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssuedDataGrant {
    /// Structured grant claims (with `kid` matching the active key used to sign `signed_bytes`).
    pub grant: DataGrant,
    /// Complete wire-encoded signed grant (`signed_bytes || 64-byte Ed25519 signature`).
    pub signed_bytes: Vec<u8>,
}

/// Structured refusal reasons returned by [`mint_job_data_grant_from_location`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataGrantIssueError {
    /// Grant issuance or default audience is not configured on this API server (`501`).
    NotConfigured(&'static str),
    /// Caller supplied invalid parameters (`400`).
    InvalidRequest(String),
    /// Caller requested a reserved or cross-tenant namespace (`403`).
    Forbidden(String),
    /// Job does not exist or is not owned by the caller's tenant (`404`).
    NotFound(String),
    /// Job is not currently placed on a worker or has an uninitialized incarnation (`409`).
    NotPlaced(String),
    /// Hosting worker is not registered in the shard's worker directory (`503`).
    WorkerNotFound(String),
    /// Hosting worker has no persisted `spiffe://` URI from mTLS join (`409`, fail closed).
    UnverifiedWorkerIdentity(String),
    /// Ed25519 signing or wire encoding failed (`500`).
    SigningFailed(String),
}

/// Mint a signed [`DataGrant`] from a [`JobLocation`] snapshot returned by `QueryJobLocation`.
///
/// Fails closed if:
/// - the job does not exist or does not belong to `auth_tenant_id` (when scoped to a tenant),
/// - the job is not currently placed or has `incarnation == 0`,
/// - the hosting worker is missing from the shard directory,
/// - the hosting worker has no persisted `spiffe://` URI (`worker.spiffe_uri`),
/// - the namespace is reserved or outside the caller's tenant prefix,
/// - the audience, TTL, ephemeral kinds mask, or object entries violate protocol bounds.
pub fn mint_job_data_grant_from_location(
    issuer: &DataGrantIssuer,
    default_audience: Option<&str>,
    default_ttl_ms: u64,
    now_unix_ms: u64,
    loc: &JobLocation,
    auth_tenant_id: Option<ProjectId>,
    params: &DataGrantIssueParams,
) -> Result<IssuedDataGrant, DataGrantIssueError> {
    let Some(create) = loc.create_request.filter(|_| loc.found) else {
        return Err(DataGrantIssueError::NotFound(format!(
            "sandbox {} not found",
            loc.job_id
        )));
    };
    if let Some(tid) = auth_tenant_id
        && create.tenant_id != tid
    {
        return Err(DataGrantIssueError::NotFound(format!(
            "sandbox {} not found",
            loc.job_id
        )));
    }

    let Some(placement) = loc.placement else {
        return Err(DataGrantIssueError::NotPlaced(format!(
            "sandbox {} is not currently placed on a worker",
            loc.job_id
        )));
    };
    if loc.incarnation == 0 {
        return Err(DataGrantIssueError::NotPlaced(format!(
            "sandbox {} has uninitialized incarnation",
            loc.job_id
        )));
    }

    let Some(worker) = loc.worker.as_ref() else {
        return Err(DataGrantIssueError::WorkerNotFound(format!(
            "sandbox {} is placed on worker {}, which is not registered with the job's shard",
            loc.job_id, placement.worker_id
        )));
    };

    let holder = worker.spiffe_uri.as_str();
    if holder.is_empty()
        || !holder.starts_with(DATA_GRANT_HOLDER_SCHEME)
        || holder.len() == DATA_GRANT_HOLDER_SCHEME.len()
        || holder.len() > MAX_DATA_GRANT_HOLDER_LEN
    {
        return Err(DataGrantIssueError::UnverifiedWorkerIdentity(format!(
            "hosting worker {} has no persisted SPIFFE URI; refusing to issue DataGrant",
            worker.worker_id
        )));
    }

    let audience = match params.audience.as_deref() {
        Some(aud) => aud,
        None => default_audience.ok_or(DataGrantIssueError::NotConfigured(
            "data grant audience is not configured on this API server",
        ))?,
    };
    if audience.is_empty() || audience.len() > MAX_DATA_GRANT_AUDIENCE_LEN {
        return Err(DataGrantIssueError::InvalidRequest(format!(
            "`audience` must be 1..={MAX_DATA_GRANT_AUDIENCE_LEN} UTF-8 bytes"
        )));
    }

    let tenant_default_ns = format!("tenant-{}", create.tenant_id);
    let namespace = match params.namespace.as_deref() {
        Some(ns) => ns.to_owned(),
        None => tenant_default_ns.clone(),
    };
    if namespace.is_empty() || namespace.len() > MAX_DATA_GRANT_NAMESPACE_LEN {
        return Err(DataGrantIssueError::InvalidRequest(format!(
            "`namespace` must be 1..={MAX_DATA_GRANT_NAMESPACE_LEN} UTF-8 bytes"
        )));
    }
    if is_reserved_namespace(&namespace) {
        return Err(DataGrantIssueError::Forbidden(
            "cannot issue a data grant for a reserved namespace".into(),
        ));
    }
    if auth_tenant_id.is_some()
        && namespace != tenant_default_ns
        && !namespace.starts_with(&format!("{tenant_default_ns}/"))
        && !namespace.starts_with(&format!("{tenant_default_ns}."))
    {
        return Err(DataGrantIssueError::Forbidden(format!(
            "tenant {} cannot request a data grant for namespace '{namespace}'",
            create.tenant_id
        )));
    }

    let ttl_ms = params.ttl_ms.unwrap_or(default_ttl_ms);
    if ttl_ms == 0 || ttl_ms > MAX_DATA_GRANT_TTL_MS {
        return Err(DataGrantIssueError::InvalidRequest(format!(
            "`ttl_ms` must be between 1 and {MAX_DATA_GRANT_TTL_MS}"
        )));
    }
    let not_after_unix_ms = now_unix_ms
        .checked_add(ttl_ms)
        .filter(|&ts| ts > 0)
        .ok_or_else(|| {
            DataGrantIssueError::InvalidRequest("`not_after_unix_ms` overflowed u64".into())
        })?;

    if (params.ephemeral_kinds & !DATA_GRANT_EPHEMERAL_KINDS_MASK) != 0 {
        return Err(DataGrantIssueError::InvalidRequest(
            "`ephemeral_kinds` contains unsupported object kind bits".into(),
        ));
    }
    if params.entries.len() > MAX_DATA_GRANT_ENTRIES {
        return Err(DataGrantIssueError::InvalidRequest(format!(
            "`entries` exceeds maximum of {MAX_DATA_GRANT_ENTRIES}"
        )));
    }

    let mut entries = Vec::with_capacity(params.entries.len());
    for &entry in &params.entries {
        entry
            .validate()
            .map_err(|err| DataGrantIssueError::InvalidRequest(err.to_string()))?;
        entries.push(entry);
    }
    entries.sort_unstable_by_key(|e| (e.object_id, e.kind));
    for pair in entries.windows(2) {
        if (pair[0].object_id, pair[0].kind) == (pair[1].object_id, pair[1].kind) {
            return Err(DataGrantIssueError::InvalidRequest(format!(
                "duplicate entry for (object_id={}, kind={})",
                pair[0].object_id, pair[0].kind
            )));
        }
    }

    let mut grant = DataGrant {
        kid: issuer.active_public_key().kid,
        job_id: loc.job_id,
        incarnation: loc.incarnation,
        attempt: placement.attempt,
        epoch: placement.epoch,
        worker_id: placement.worker_id,
        not_after_unix_ms,
        ephemeral_kinds: params.ephemeral_kinds,
        audience: audience.to_owned(),
        namespace,
        holder: holder.to_owned(),
        entries,
    };

    let signed_bytes = issuer
        .issue(&grant)
        .map_err(|err| DataGrantIssueError::SigningFailed(err.to_string()))?;
    // Keep `grant.kid` exact even if the active key rotated concurrently inside `issuer.issue`.
    if signed_bytes.len() >= 10 {
        grant.kid = u32::from_le_bytes(signed_bytes[6..10].try_into().expect("length checked"));
    }

    Ok(IssuedDataGrant {
        grant,
        signed_bytes,
    })
}

pub(crate) fn handle_issue_data_grant(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };
    let Some(ref issuer) = state.data_grant_issuer else {
        return HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "data_grants_disabled",
            "data grant issuance is not configured on this API server",
        );
    };

    let params = match parse_issue_body(&req.body) {
        Ok(p) => p,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let loc = match state.backend.job_location(job_id) {
        Ok(loc) => loc,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let auth_tenant_id = match auth {
        AuthIdentity::Tenant(tid) => Some(tid),
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => None,
    };

    let issued = match mint_job_data_grant_from_location(
        issuer,
        state.data_grant_audience.as_deref(),
        state.data_grant_default_ttl_ms,
        state.now_unix_ms(),
        &loc,
        auth_tenant_id,
        &params,
    ) {
        Ok(issued) => issued,
        Err(err) => return issue_error_response(err),
    };

    let mut obj = JsonObject::new();
    obj.insert(
        "grant_b64".into(),
        JsonValue::from(encode_std(&issued.signed_bytes)),
    );
    obj.insert("kid".into(), JsonValue::from(issued.grant.kid));
    obj.insert(
        "job_id".into(),
        JsonValue::from(issued.grant.job_id.to_string()),
    );
    obj.insert(
        "incarnation".into(),
        JsonValue::from(issued.grant.incarnation),
    );
    obj.insert("attempt".into(), JsonValue::from(issued.grant.attempt.0));
    obj.insert("epoch".into(), JsonValue::from(issued.grant.epoch.0));
    obj.insert("worker_id".into(), JsonValue::from(issued.grant.worker_id));
    obj.insert("holder".into(), JsonValue::from(issued.grant.holder));
    obj.insert("audience".into(), JsonValue::from(issued.grant.audience));
    obj.insert("namespace".into(), JsonValue::from(issued.grant.namespace));
    obj.insert(
        "not_after_unix_ms".into(),
        JsonValue::from(issued.grant.not_after_unix_ms),
    );
    obj.insert(
        "ephemeral_kinds".into(),
        JsonValue::from(u64::from(issued.grant.ephemeral_kinds)),
    );
    obj.insert(
        "entry_count".into(),
        JsonValue::from(issued.grant.entries.len() as u64),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn issue_error_response(err: DataGrantIssueError) -> HttpResponse {
    match err {
        DataGrantIssueError::NotConfigured(msg) => {
            HttpResponse::error(true, 501, "Not Implemented", "data_grants_disabled", msg)
        }
        DataGrantIssueError::InvalidRequest(msg) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
        }
        DataGrantIssueError::Forbidden(msg) => {
            HttpResponse::error(true, 403, "Forbidden", "forbidden", &msg)
        }
        DataGrantIssueError::NotFound(msg) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &msg)
        }
        DataGrantIssueError::NotPlaced(msg) => {
            HttpResponse::error(true, 409, "Conflict", "not_running", &msg)
        }
        DataGrantIssueError::WorkerNotFound(msg) => {
            HttpResponse::error(true, 503, "Service Unavailable", "worker_not_found", &msg)
        }
        DataGrantIssueError::UnverifiedWorkerIdentity(msg) => {
            HttpResponse::error(true, 409, "Conflict", "worker_spiffe_uri_missing", &msg)
        }
        DataGrantIssueError::SigningFailed(msg) => HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "data_grant_issue_failed",
            &msg,
        ),
    }
}

fn parse_issue_body(body: &[u8]) -> Result<DataGrantIssueParams, String> {
    let text = std::str::from_utf8(body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if text.is_empty() {
        return Ok(DataGrantIssueParams::default());
    }
    let val = parse_json(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "data-grants body must be a JSON object".to_owned())?;

    let mut params = DataGrantIssueParams::default();

    if let Some(v) = get_non_null(obj, "audience") {
        let s = v
            .as_str()
            .ok_or_else(|| "`audience` must be a string".to_owned())?;
        params.audience = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(obj, "namespace") {
        let s = v
            .as_str()
            .ok_or_else(|| "`namespace` must be a string".to_owned())?;
        params.namespace = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(obj, "ttl_ms") {
        let ttl = v
            .as_u64()
            .ok_or_else(|| "`ttl_ms` must be a positive integer".to_owned())?;
        params.ttl_ms = Some(ttl);
    }
    if let Some(v) = get_non_null(obj, "ephemeral_kinds") {
        let raw = v
            .as_u64()
            .ok_or_else(|| "`ephemeral_kinds` must be a non-negative integer bitmask".to_owned())?;
        params.ephemeral_kinds =
            u16::try_from(raw).map_err(|_| "`ephemeral_kinds` exceeds u16 range".to_owned())?;
    }
    if let Some(v) = get_non_null(obj, "entries") {
        let arr = v
            .as_array()
            .ok_or_else(|| "`entries` must be a JSON array".to_owned())?;
        if arr.len() > MAX_DATA_GRANT_ENTRIES {
            return Err(format!(
                "`entries` exceeds maximum of {MAX_DATA_GRANT_ENTRIES}"
            ));
        }
        let mut entries = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let item_obj = item
                .as_object()
                .ok_or_else(|| format!("entries[{idx}] must be a JSON object"))?;
            let object_id = get_non_null(item_obj, "object_id")
                .and_then(JsonValue::as_u64)
                .filter(|&id| id != 0)
                .ok_or_else(|| format!("entries[{idx}].object_id must be a positive integer"))?;
            let kind_val = get_non_null(item_obj, "kind")
                .ok_or_else(|| format!("entries[{idx}].kind is required"))?;
            let kind = parse_object_kind(kind_val, idx)?;
            let ops_val = get_non_null(item_obj, "ops")
                .ok_or_else(|| format!("entries[{idx}].ops is required"))?;
            let ops = parse_ops(ops_val, idx)?;
            entries.push(DataGrantEntry::new(object_id, kind, ops));
        }
        params.entries = entries;
    }

    Ok(params)
}

fn parse_object_kind(val: &JsonValue, idx: usize) -> Result<u8, String> {
    if let Some(n) = val.as_u64() {
        let k = u8::try_from(n).map_err(|_| format!("entries[{idx}].kind out of range"))?;
        if !is_valid_data_object_kind(k) {
            return Err(format!(
                "entries[{idx}].kind `{k}` is not a valid object kind"
            ));
        }
        return Ok(k);
    }
    if let Some(s) = val.as_str() {
        return match s {
            "ring" => Ok(1),
            "queue" => Ok(2),
            "dict" => Ok(3),
            "counter" => Ok(4),
            "lock" => Ok(5),
            "rlock" => Ok(6),
            "rwlock" => Ok(7),
            "future" => Ok(8),
            other => Err(format!(
                "entries[{idx}].kind `{other}` is unknown; expected ring|queue|dict|counter|lock|rlock|rwlock|future or 1..=8"
            )),
        };
    }
    Err(format!(
        "entries[{idx}].kind must be an object kind name or integer 1..=8"
    ))
}

fn parse_ops(val: &JsonValue, idx: usize) -> Result<u8, String> {
    if let Some(n) = val.as_u64() {
        let ops = u8::try_from(n).map_err(|_| format!("entries[{idx}].ops out of range"))?;
        if ops == 0 || (ops & !DATA_GRANT_OPS_MASK) != 0 {
            return Err(format!(
                "entries[{idx}].ops must be a non-zero subset of 0x{DATA_GRANT_OPS_MASK:02x}"
            ));
        }
        return Ok(ops);
    }
    if let Some(arr) = val.as_array() {
        let mut mask = 0u8;
        for op in arr {
            let s = op
                .as_str()
                .ok_or_else(|| format!("entries[{idx}].ops elements must be strings"))?;
            match s {
                "read" => mask |= DATA_GRANT_OP_READ,
                "write" => mask |= DATA_GRANT_OP_WRITE,
                "delete" => mask |= DATA_GRANT_OP_DELETE,
                other => {
                    return Err(format!(
                        "entries[{idx}].ops contains unknown op `{other}`; expected read|write|delete"
                    ));
                }
            }
        }
        if mask == 0 {
            return Err(format!("entries[{idx}].ops must not be empty"));
        }
        return Ok(mask);
    }
    Err(format!(
        "entries[{idx}].ops must be an integer bitmask or array of read|write|delete"
    ))
}

#[cfg(test)]
#[path = "data_grants_test.rs"]
mod tests;
