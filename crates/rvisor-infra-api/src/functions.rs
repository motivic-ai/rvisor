//! Function pool CRUD & admin discovery API (`/v1/functions*`, `/v1/internal/functions`).
//!
//! Roadmap Step 4 (Part of #216 / #210 / #538):
//! - Strictly tenant-scoped [`FunctionPoolStore`] keyed by `(TenantId, name)`.
//! - Scaling parameters mirror `rvisor_infra_autoscaler::PoolScalerConfig` so the autoscaler can
//!   poll `GET /v1/internal/functions` and feed every active function pool directly into its
//!   `PoolScaler`.
//! - Fail-closed authentication matching `service_auth.rs` and `routes.rs`: unauthenticated
//!   callers receive `401`, non-admin callers requesting `runtime: "bare"` receive `403`,
//!   cross-tenant `GET`/`PATCH`/`DELETE` returns `404` (zero existence oracle), and
//!   `GET /v1/internal/functions` is admin-only (`401` unauthenticated, `403` tenant key).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::RwLock;

use rvisor_protocol::{JobRuntime, JobTier, TenantId};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_MEMORY_MIB, OPERATOR_TENANT_ID, get_non_null,
    now_unix_ms, parse_json_u32,
};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::tenancy::AuthIdentity;

/// Maximum length of a function pool name (DNS-label style: `1..=63` ASCII chars).
pub const MAX_FUNCTION_NAME_LEN: usize = 63;
/// Maximum allowed `scaleup_window_ms` or `scaledown_window_ms` (1 hour, matching
/// `rvisor_infra_autoscaler::MAX_POOL_WINDOW`).
pub const MAX_SCALE_WINDOW_MS: u64 = 3_600_000;

/// Default scaling parameters mirroring `rvisor_infra_autoscaler::PoolScalerConfig::default()`.
pub const DEFAULT_TARGET_CONCURRENCY: u32 = 1;
pub const DEFAULT_MIN_REPLICAS: u32 = 0;
pub const DEFAULT_MAX_REPLICAS: u32 = 16;
pub const DEFAULT_BUFFER_REPLICAS: u32 = 0;
pub const DEFAULT_SCALEUP_WINDOW_MS: u64 = 0;
pub const DEFAULT_SCALEDOWN_WINDOW_MS: u64 = 60_000;
pub const DEFAULT_STALE_AFTER_MS: u64 = 10_000;

/// Stored definition of one tenant-scoped function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolRecord {
    pub name: String,
    pub tenant_id: TenantId,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub queue_object_id: u64,
    pub shape_class: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub target_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub buffer_replicas: u32,
    pub scaleup_window_ms: u64,
    pub scaledown_window_ms: u64,
    pub stale_after_ms: u64,
    pub queue_age_target_ms: Option<u64>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl FunctionPoolRecord {
    /// Construct a record with default resource, tier (`JobTier::Spot`), runtime
    /// (`JobRuntime::Rvisor`), and `PoolScalerConfig` scaling fields.
    pub fn new(tenant_id: TenantId, name: impl Into<String>, queue_object_id: u64) -> Self {
        Self {
            name: name.into(),
            tenant_id,
            image: None,
            spec_digest: None,
            queue_object_id,
            shape_class: 0,
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_mib: DEFAULT_MEMORY_MIB,
            tier: JobTier::Spot,
            runtime: JobRuntime::Rvisor,
            target_concurrency: DEFAULT_TARGET_CONCURRENCY,
            min_replicas: DEFAULT_MIN_REPLICAS,
            max_replicas: DEFAULT_MAX_REPLICAS,
            buffer_replicas: DEFAULT_BUFFER_REPLICAS,
            scaleup_window_ms: DEFAULT_SCALEUP_WINDOW_MS,
            scaledown_window_ms: DEFAULT_SCALEDOWN_WINDOW_MS,
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            queue_age_target_ms: None,
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        }
    }

    /// Validate all record invariants.
    pub fn validate(&self) -> Result<(), FunctionPoolError> {
        validate_function_name(&self.name)?;
        validate_optional_non_empty(&self.image, "image")?;
        validate_optional_non_empty(&self.spec_digest, "spec_digest")?;
        if self.image.is_none() && self.spec_digest.is_none() {
            return Err(FunctionPoolError::InvalidInput(
                "at least one of `image` or `spec_digest` is required".to_owned(),
            ));
        }
        if self.queue_object_id == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`queue_object_id` must be > 0".to_owned(),
            ));
        }
        if self.cpu_millis == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`cpu_millis` must be > 0".to_owned(),
            ));
        }
        if self.memory_mib == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`memory_mib` must be > 0".to_owned(),
            ));
        }
        if self.target_concurrency == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`target_concurrency` must be >= 1".to_owned(),
            ));
        }
        if self.min_replicas > self.max_replicas {
            return Err(FunctionPoolError::InvalidInput(
                "`min_replicas` must be <= `max_replicas`".to_owned(),
            ));
        }
        if self.scaleup_window_ms > MAX_SCALE_WINDOW_MS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`scaleup_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if self.scaledown_window_ms > MAX_SCALE_WINDOW_MS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`scaledown_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if self.stale_after_ms == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`stale_after_ms` must be > 0".to_owned(),
            ));
        }
        if matches!(self.queue_age_target_ms, Some(0)) {
            return Err(FunctionPoolError::InvalidInput(
                "`queue_age_target_ms` must be > 0 when set".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Partial atomic update applied by `PATCH /v1/functions/<name>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionPoolUpdate {
    pub image: Option<Option<String>>,
    pub spec_digest: Option<Option<String>>,
    pub queue_object_id: Option<u64>,
    pub shape_class: Option<u32>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub tier: Option<JobTier>,
    pub target_concurrency: Option<u32>,
    pub min_replicas: Option<u32>,
    pub max_replicas: Option<u32>,
    pub buffer_replicas: Option<u32>,
    pub scaleup_window_ms: Option<u64>,
    pub scaledown_window_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub queue_age_target_ms: Option<Option<u64>>,
}

/// Errors returned by [`FunctionPoolStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionPoolError {
    InvalidInput(String),
    AlreadyExists { tenant_id: TenantId, name: String },
    NotFound,
}

impl fmt::Display for FunctionPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::AlreadyExists { tenant_id, name } => {
                write!(
                    f,
                    "function pool `{name}` already exists for tenant {tenant_id}"
                )
            }
            Self::NotFound => f.write_str("function pool not found"),
        }
    }
}

impl std::error::Error for FunctionPoolError {}

/// Thread-safe, strictly tenant-scoped store of function pool definitions keyed by
/// `(TenantId, name)`.
#[derive(Default)]
pub struct FunctionPoolStore {
    records: RwLock<BTreeMap<(TenantId, String), FunctionPoolRecord>>,
}

impl fmt::Debug for FunctionPoolStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.records.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("FunctionPoolStore")
            .field("pools", &count)
            .finish()
    }
}

impl FunctionPoolStore {
    /// Create an empty function pool store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate and insert a new function pool record for `(record.tenant_id, record.name)`.
    pub fn create(
        &self,
        mut record: FunctionPoolRecord,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        normalize_optional_string(&mut record.image);
        normalize_optional_string(&mut record.spec_digest);
        record.validate()?;

        let now = now_unix_ms();
        if record.created_at_unix_ms == 0 {
            record.created_at_unix_ms = now;
        }
        if record.updated_at_unix_ms == 0 {
            record.updated_at_unix_ms = record.created_at_unix_ms;
        }

        let key = (record.tenant_id, record.name.clone());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&key) {
            return Err(FunctionPoolError::AlreadyExists {
                tenant_id: record.tenant_id,
                name: record.name,
            });
        }
        guard.insert(key, record.clone());
        Ok(record)
    }

    /// Look up one function pool owned by `tenant_id`.
    pub fn get(&self, tenant_id: TenantId, name: &str) -> Option<FunctionPoolRecord> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&(tenant_id, name.to_owned())).cloned()
    }

    /// List all function pools owned by `tenant_id`, sorted deterministically by name.
    pub fn list_for_tenant(&self, tenant_id: TenantId) -> Vec<FunctionPoolRecord> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, rec)| rec.clone())
            .collect()
    }

    /// List all function pools across every tenant, sorted deterministically by
    /// `(tenant_id, name)`.
    pub fn list_all(&self) -> Vec<FunctionPoolRecord> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard.values().cloned().collect()
    }

    /// Atomically apply `patch` to `(tenant_id, name)`, re-validate all invariants, and bump
    /// `updated_at_unix_ms`. Leaves the existing record untouched if validation fails.
    pub fn update(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: FunctionPoolUpdate,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        let key = (tenant_id, name.to_owned());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.get(&key) else {
            return Err(FunctionPoolError::NotFound);
        };

        let mut candidate = existing.clone();
        if let Some(image) = patch.image {
            candidate.image = image;
            normalize_optional_string(&mut candidate.image);
        }
        if let Some(spec_digest) = patch.spec_digest {
            candidate.spec_digest = spec_digest;
            normalize_optional_string(&mut candidate.spec_digest);
        }
        if let Some(v) = patch.queue_object_id {
            candidate.queue_object_id = v;
        }
        if let Some(v) = patch.shape_class {
            candidate.shape_class = v;
        }
        if let Some(v) = patch.cpu_millis {
            candidate.cpu_millis = v;
        }
        if let Some(v) = patch.memory_mib {
            candidate.memory_mib = v;
        }
        if let Some(v) = patch.tier {
            candidate.tier = v;
        }
        if let Some(v) = patch.target_concurrency {
            candidate.target_concurrency = v;
        }
        if let Some(v) = patch.min_replicas {
            candidate.min_replicas = v;
        }
        if let Some(v) = patch.max_replicas {
            candidate.max_replicas = v;
        }
        if let Some(v) = patch.buffer_replicas {
            candidate.buffer_replicas = v;
        }
        if let Some(v) = patch.scaleup_window_ms {
            candidate.scaleup_window_ms = v;
        }
        if let Some(v) = patch.scaledown_window_ms {
            candidate.scaledown_window_ms = v;
        }
        if let Some(v) = patch.stale_after_ms {
            candidate.stale_after_ms = v;
        }
        if let Some(v) = patch.queue_age_target_ms {
            candidate.queue_age_target_ms = v;
        }

        candidate.validate()?;
        candidate.updated_at_unix_ms = now_unix_ms().max(existing.updated_at_unix_ms);
        guard.insert(key, candidate.clone());
        Ok(candidate)
    }

    /// Delete `(tenant_id, name)`. Returns `true` if a pool was removed.
    pub fn delete(&self, tenant_id: TenantId, name: &str) -> bool {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(tenant_id, name.to_owned())).is_some()
    }
}

/// Validate a function pool name: `1..=63` ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn validate_function_name(name: &str) -> Result<(), FunctionPoolError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_FUNCTION_NAME_LEN {
        return Err(FunctionPoolError::InvalidInput(format!(
            "`name` must be 1..={MAX_FUNCTION_NAME_LEN} characters"
        )));
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(FunctionPoolError::InvalidInput(
            "`name` must start and end with `[a-z0-9]`".to_owned(),
        ));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(FunctionPoolError::InvalidInput(
            "`name` may only contain `[a-z0-9-]`".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_optional_string(opt: &mut Option<String>) {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.len() != s.len() {
            *s = trimmed.to_owned();
        }
    }
}

fn validate_optional_non_empty(opt: &Option<String>, field: &str) -> Result<(), FunctionPoolError> {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`{field}` must be a non-empty string without control characters"
            )));
        }
    }
    Ok(())
}

fn parse_job_tier(raw: &str) -> Result<JobTier, String> {
    match raw.trim() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid `tier` `{other}`: expected `on-demand`, `spot`, or `batch`"
        )),
    }
}

const fn job_tier_as_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

fn parse_job_runtime(raw: &str) -> Result<JobRuntime, String> {
    match raw.trim() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        other => Err(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        )),
    }
}

const fn job_runtime_as_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
    }
}

// ============================================================================
// HTTP Handlers: `/v1/functions`, `/v1/functions/<name>`, `/v1/internal/functions`
// ============================================================================

/// Dispatch `/v1/functions` and `/v1/functions/<name>`.
pub(crate) fn dispatch_functions(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/functions" {
        return match req.method.as_str() {
            "POST" => handle_create_function(req, auth, state),
            "GET" | "HEAD" => handle_list_functions(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    let Some(name) = req.path.strip_prefix("/v1/functions/") else {
        return not_found("unknown route");
    };
    if name.is_empty() || name.contains('/') {
        return not_found("unknown function path");
    }

    match req.method.as_str() {
        "GET" | "HEAD" => handle_get_function(req, auth, state, name),
        "PATCH" => handle_patch_function(req, auth, state, name),
        "DELETE" => handle_delete_function(req, auth, state, name),
        _ => HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "supported methods: GET, HEAD, PATCH, DELETE",
        )
        .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
    }
}

/// Admin-only `GET /v1/internal/functions` discovery handler for `rvisor-infra-autoscaler`.
///
/// Caller has already been verified as `AuthIdentity::Admin` by
/// `internal_ingress::dispatch_internal_admin`.
pub(crate) fn handle_internal_list_functions(req: &HttpRequest, state: &ApiState) -> HttpResponse {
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
    let items: Vec<JsonValue> = state
        .functions
        .list_all()
        .iter()
        .map(record_to_json)
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_function(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let runtime = match get_non_null(&obj, "runtime") {
        None => JobRuntime::Rvisor,
        Some(v) => match v
            .as_str()
            .ok_or_else(|| "`runtime` must be a string".to_owned())
        {
            Ok(s) => match parse_job_runtime(s) {
                Ok(rt) => rt,
                Err(msg) => return bad_request(&msg),
            },
            Err(msg) => return bad_request(&msg),
        },
    };

    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden_runtime",
            "runtime `bare` runs without isolation and is restricted to the admin API key",
        );
    }

    let body_tenant_id = match get_non_null(&obj, "tenant_id") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(tid) => Some(tid),
            None => return bad_request("`tenant_id` must be a non-negative integer"),
        },
    };

    let tenant_id = match auth {
        AuthIdentity::Tenant(caller_tid) => {
            if let Some(requested) = body_tenant_id
                && requested != caller_tid
            {
                return HttpResponse::error(
                    true,
                    403,
                    "Forbidden",
                    "tenant_mismatch",
                    "request tenant_id does not match authenticated API key tenant",
                );
            }
            caller_tid
        }
        AuthIdentity::Admin => body_tenant_id.unwrap_or(OPERATOR_TENANT_ID),
        AuthIdentity::Unauthenticated => {
            return HttpResponse::error(
                true,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            )
            .with_header("WWW-Authenticate", "Bearer");
        }
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("`name` is required and must be a string");
    };

    let Some(queue_object_id) = get_non_null(&obj, "queue_object_id").and_then(JsonValue::as_u64)
    else {
        return bad_request("`queue_object_id` is required and must be a positive integer");
    };

    let mut rec = FunctionPoolRecord::new(tenant_id, name, queue_object_id);
    rec.runtime = runtime;

    if let Some(v) = get_non_null(&obj, "image") {
        let Some(s) = v.as_str() else {
            return bad_request("`image` must be a string");
        };
        rec.image = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(&obj, "spec_digest") {
        let Some(s) = v.as_str() else {
            return bad_request("`spec_digest` must be a string");
        };
        rec.spec_digest = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(&obj, "shape_class") {
        match parse_json_u32(v, "shape_class") {
            Ok(n) => rec.shape_class = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "cpu_millis") {
        match parse_json_u32(v, "cpu_millis") {
            Ok(n) => rec.cpu_millis = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "memory_mib") {
        match parse_json_u32(v, "memory_mib") {
            Ok(n) => rec.memory_mib = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => rec.tier = t,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => rec.target_concurrency = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => rec.min_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => rec.max_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => rec.buffer_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        rec.scaleup_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        rec.scaledown_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        rec.stale_after_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "queue_age_target_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`queue_age_target_ms` must be a positive integer");
        };
        rec.queue_age_target_ms = Some(n);
    }

    match state.functions.create(rec) {
        Ok(created) => HttpResponse::json(201, "Created", &record_to_json(&created)),
        Err(FunctionPoolError::InvalidInput(msg)) => bad_request(&msg),
        Err(err @ FunctionPoolError::AlreadyExists { .. }) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
        Err(FunctionPoolError::NotFound) => not_found("function pool not found"),
    }
}

fn handle_list_functions(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let records = match auth {
        AuthIdentity::Tenant(tid) => state.functions.list_for_tenant(tid),
        AuthIdentity::Admin => match parse_optional_query_tenant_id(req) {
            Ok(Some(tid)) => state.functions.list_for_tenant(tid),
            Ok(None) => state.functions.list_all(),
            Err(resp) => return resp,
        },
        AuthIdentity::Unauthenticated => {
            return HttpResponse::error(
                true,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            )
            .with_header("WWW-Authenticate", "Bearer");
        }
    };

    let items: Vec<JsonValue> = records.iter().map(record_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    match state.functions.get(tenant_id, name) {
        Some(rec) => HttpResponse::json(200, "OK", &record_to_json(&rec)),
        None => not_found("function pool not found"),
    }
}

fn handle_patch_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("name") {
        return bad_request("`name` is immutable and cannot be patched");
    }
    if obj.contains_key("runtime") {
        return bad_request("`runtime` is immutable and cannot be patched");
    }
    if obj.contains_key("tenant_id") {
        return bad_request("`tenant_id` is immutable and cannot be patched");
    }

    let mut patch = FunctionPoolUpdate::default();

    if let Some(v) = obj.get("image") {
        if v.is_null() {
            patch.image = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.image = Some(Some(s.to_owned()));
        } else {
            return bad_request("`image` must be a string or null");
        }
    }
    if let Some(v) = obj.get("spec_digest") {
        if v.is_null() {
            patch.spec_digest = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.spec_digest = Some(Some(s.to_owned()));
        } else {
            return bad_request("`spec_digest` must be a string or null");
        }
    }
    if let Some(v) = get_non_null(&obj, "queue_object_id") {
        let Some(n) = v.as_u64() else {
            return bad_request("`queue_object_id` must be a positive integer");
        };
        patch.queue_object_id = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "shape_class") {
        match parse_json_u32(v, "shape_class") {
            Ok(n) => patch.shape_class = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "cpu_millis") {
        match parse_json_u32(v, "cpu_millis") {
            Ok(n) => patch.cpu_millis = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "memory_mib") {
        match parse_json_u32(v, "memory_mib") {
            Ok(n) => patch.memory_mib = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => patch.tier = Some(t),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => patch.target_concurrency = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => patch.min_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => patch.max_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => patch.buffer_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        patch.scaleup_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        patch.scaledown_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        patch.stale_after_ms = Some(n);
    }
    if let Some(v) = obj.get("queue_age_target_ms") {
        if v.is_null() {
            patch.queue_age_target_ms = Some(None);
        } else if let Some(n) = v.as_u64() {
            patch.queue_age_target_ms = Some(Some(n));
        } else {
            return bad_request("`queue_age_target_ms` must be a positive integer or null");
        }
    }

    match state.functions.update(tenant_id, name, patch) {
        Ok(updated) => HttpResponse::json(200, "OK", &record_to_json(&updated)),
        Err(FunctionPoolError::NotFound) => not_found("function pool not found"),
        Err(FunctionPoolError::InvalidInput(msg)) => bad_request(&msg),
        Err(err @ FunctionPoolError::AlreadyExists { .. }) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
    }
}

fn handle_delete_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if !state.functions.delete(tenant_id, name) {
        return not_found("function pool not found");
    }
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("name".into(), JsonValue::from(name));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn resolve_target_tenant(req: &HttpRequest, auth: AuthIdentity) -> Result<TenantId, HttpResponse> {
    match auth {
        AuthIdentity::Tenant(tid) => Ok(tid),
        AuthIdentity::Admin => {
            Ok(parse_optional_query_tenant_id(req)?.unwrap_or(OPERATOR_TENANT_ID))
        }
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            true,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")),
    }
}

fn parse_optional_query_tenant_id(req: &HttpRequest) -> Result<Option<TenantId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    raw.trim()
        .parse::<TenantId>()
        .map(Some)
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))
}

fn record_to_json(rec: &FunctionPoolRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(rec.name.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    if let Some(ref image) = rec.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    if let Some(ref spec_digest) = rec.spec_digest {
        obj.insert("spec_digest".into(), JsonValue::from(spec_digest.as_str()));
    }
    obj.insert(
        "queue_object_id".into(),
        JsonValue::from(rec.queue_object_id),
    );
    obj.insert("shape_class".into(), JsonValue::from(rec.shape_class));
    obj.insert("cpu_millis".into(), JsonValue::from(rec.cpu_millis));
    obj.insert("memory_mib".into(), JsonValue::from(rec.memory_mib));
    obj.insert("tier".into(), JsonValue::from(job_tier_as_str(rec.tier)));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_as_str(rec.runtime)),
    );
    obj.insert(
        "target_concurrency".into(),
        JsonValue::from(rec.target_concurrency),
    );
    obj.insert("min_replicas".into(), JsonValue::from(rec.min_replicas));
    obj.insert("max_replicas".into(), JsonValue::from(rec.max_replicas));
    obj.insert(
        "buffer_replicas".into(),
        JsonValue::from(rec.buffer_replicas),
    );
    obj.insert(
        "scaleup_window_ms".into(),
        JsonValue::from(rec.scaleup_window_ms),
    );
    obj.insert(
        "scaledown_window_ms".into(),
        JsonValue::from(rec.scaledown_window_ms),
    );
    obj.insert("stale_after_ms".into(), JsonValue::from(rec.stale_after_ms));
    if let Some(ms) = rec.queue_age_target_ms {
        obj.insert("queue_age_target_ms".into(), JsonValue::from(ms));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_enforces_dns_label_rules() {
        for good in ["a", "0", "infer", "my-func-1", &"a".repeat(63)] {
            assert!(validate_function_name(good).is_ok(), "expected ok: {good}");
        }
        for bad in [
            "",
            "-abc",
            "abc-",
            "Upper",
            "under_score",
            "has space",
            "has.dot",
            &"a".repeat(64),
        ] {
            assert!(
                validate_function_name(bad).is_err(),
                "expected err: {bad:?}"
            );
        }
    }

    #[test]
    fn store_crud_and_atomic_validation() {
        let store = FunctionPoolStore::new();
        let mut rec = FunctionPoolRecord::new(1, "infer", 42);
        rec.image = Some("registry.local/infer:v1".into());
        let created = store.create(rec).unwrap();
        assert_eq!(created.tier, JobTier::Spot);
        assert_eq!(created.runtime, JobRuntime::Rvisor);
        assert_eq!(created.min_replicas, 0);
        assert_eq!(created.max_replicas, 16);
        assert!(created.created_at_unix_ms > 0);

        // Duplicate rejected.
        let mut dup = FunctionPoolRecord::new(1, "infer", 42);
        dup.image = Some("registry.local/infer:v1".into());
        assert!(matches!(
            store.create(dup),
            Err(FunctionPoolError::AlreadyExists { tenant_id: 1, .. })
        ));

        // Invalid PATCH leaves stored record untouched.
        let err = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    min_replicas: Some(20),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, FunctionPoolError::InvalidInput(_)));
        assert_eq!(store.get(1, "infer").unwrap().min_replicas, 0);

        // Valid PATCH updates atomically.
        let updated = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    min_replicas: Some(2),
                    max_replicas: Some(32),
                    queue_age_target_ms: Some(Some(500)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.min_replicas, 2);
        assert_eq!(updated.max_replicas, 32);
        assert_eq!(updated.queue_age_target_ms, Some(500));
        assert!(updated.updated_at_unix_ms >= updated.created_at_unix_ms);

        // Clearing queue_age_target_ms works.
        let cleared = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    queue_age_target_ms: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cleared.queue_age_target_ms, None);

        // Delete.
        assert!(store.delete(1, "infer"));
        assert!(!store.delete(1, "infer"));
        assert!(store.get(1, "infer").is_none());
    }
}
