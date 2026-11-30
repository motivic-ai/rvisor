use rvisor_protocol::{JobRuntime, JobTier};

use crate::client::{Client, append_tenant_query, ensure_success};
use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::types::{job_tier_str, parse_job_tier, validate_path_segment};

/// Maximum length of a function pool name (DNS-label style: `1..=63` ASCII chars).
pub const MAX_FUNCTION_NAME_LEN: usize = 63;

/// Maximum allowed `scaleup_window_ms` or `scaledown_window_ms` (1 hour).
pub const MAX_SCALE_WINDOW_MS: u64 = 3_600_000;

/// Validate a function pool name: `1..=63` ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn validate_function_name(name: &str) -> Result<String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_FUNCTION_NAME_LEN {
        return Err(Error::InvalidInput(format!(
            "`name` must be 1..={MAX_FUNCTION_NAME_LEN} characters"
        )));
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(Error::InvalidInput(
            "`name` must start and end with `[a-z0-9]`".into(),
        ));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(Error::InvalidInput(
            "`name` may only contain `[a-z0-9-]`".into(),
        ));
    }
    Ok(name.to_owned())
}

/// Format a [`JobRuntime`] as its canonical API string (`"rvisor"` or `"bare"`).
pub const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
    }
}

/// Parse a [`JobRuntime`] from its canonical API string (`"rvisor"` or `"bare"`).
pub fn parse_job_runtime(raw: &str) -> Result<JobRuntime> {
    match raw.trim() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        other => Err(Error::InvalidInput(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        ))),
    }
}

fn validate_optional_non_empty(opt: &Option<String>, field: &str) -> Result<()> {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
            return Err(Error::InvalidInput(format!(
                "`{field}` must be a non-empty string without control characters"
            )));
        }
    }
    Ok(())
}

fn parse_u32_field(obj: &JsonObject, key: &str) -> Result<u32> {
    let raw = obj
        .get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in function pool")))?;
    u32::try_from(raw)
        .map_err(|_| Error::Protocol(format!("`{key}` value {raw} exceeds u32 range")))
}

/// Function pool record returned by `/v1/functions*` and `/v1/internal/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPool {
    pub name: String,
    pub tenant_id: u64,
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

impl FunctionPool {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        if let Some(ref image) = self.image {
            obj.insert("image".into(), JsonValue::from(image.as_str()));
        }
        if let Some(ref spec_digest) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(spec_digest.as_str()));
        }
        obj.insert(
            "queue_object_id".into(),
            JsonValue::from(self.queue_object_id),
        );
        obj.insert("shape_class".into(), JsonValue::from(self.shape_class));
        obj.insert("cpu_millis".into(), JsonValue::from(self.cpu_millis));
        obj.insert("memory_mib".into(), JsonValue::from(self.memory_mib));
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        obj.insert(
            "runtime".into(),
            JsonValue::from(job_runtime_str(self.runtime)),
        );
        obj.insert(
            "target_concurrency".into(),
            JsonValue::from(self.target_concurrency),
        );
        obj.insert("min_replicas".into(), JsonValue::from(self.min_replicas));
        obj.insert("max_replicas".into(), JsonValue::from(self.max_replicas));
        obj.insert(
            "buffer_replicas".into(),
            JsonValue::from(self.buffer_replicas),
        );
        obj.insert(
            "scaleup_window_ms".into(),
            JsonValue::from(self.scaleup_window_ms),
        );
        obj.insert(
            "scaledown_window_ms".into(),
            JsonValue::from(self.scaledown_window_ms),
        );
        obj.insert(
            "stale_after_ms".into(),
            JsonValue::from(self.stale_after_ms),
        );
        if let Some(ms) = self.queue_age_target_ms {
            obj.insert("queue_age_target_ms".into(), JsonValue::from(ms));
        }
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for function pool".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `name` in function pool".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in function pool".into()))?;
        let image = obj
            .get("image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = obj
            .get("spec_digest")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let queue_object_id = obj
            .get("queue_object_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `queue_object_id` in function pool".into()))?;
        let shape_class = parse_u32_field(obj, "shape_class")?;
        let cpu_millis = parse_u32_field(obj, "cpu_millis")?;
        let memory_mib = parse_u32_field(obj, "memory_mib")?;
        let tier_raw = obj
            .get("tier")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `tier` in function pool".into()))?;
        let tier = parse_job_tier(tier_raw).map_err(|_| {
            Error::Protocol(format!("unknown `tier` `{tier_raw}` in function pool"))
        })?;
        let runtime_raw = obj
            .get("runtime")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `runtime` in function pool".into()))?;
        let runtime = parse_job_runtime(runtime_raw).map_err(|_| {
            Error::Protocol(format!(
                "unknown `runtime` `{runtime_raw}` in function pool"
            ))
        })?;
        let target_concurrency = parse_u32_field(obj, "target_concurrency")?;
        let min_replicas = parse_u32_field(obj, "min_replicas")?;
        let max_replicas = parse_u32_field(obj, "max_replicas")?;
        let buffer_replicas = parse_u32_field(obj, "buffer_replicas")?;
        let scaleup_window_ms = obj
            .get("scaleup_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `scaleup_window_ms` in function pool".into())
            })?;
        let scaledown_window_ms = obj
            .get("scaledown_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `scaledown_window_ms` in function pool".into())
            })?;
        let stale_after_ms = obj
            .get("stale_after_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `stale_after_ms` in function pool".into()))?;
        let queue_age_target_ms = obj.get("queue_age_target_ms").and_then(JsonValue::as_u64);
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);

        Ok(Self {
            name,
            tenant_id,
            image,
            spec_digest,
            queue_object_id,
            shape_class,
            cpu_millis,
            memory_mib,
            tier,
            runtime,
            target_concurrency,
            min_replicas,
            max_replicas,
            buffer_replicas,
            scaleup_window_ms,
            scaledown_window_ms,
            stale_after_ms,
            queue_age_target_ms,
            created_at_unix_ms,
            updated_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/functions` and `GET /v1/internal/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolList {
    pub functions: Vec<FunctionPool>,
}

impl FunctionPoolList {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "functions".into(),
            JsonValue::Array(
                self.functions
                    .iter()
                    .map(FunctionPool::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for function pool list".into()))?;
        let functions = obj
            .get("functions")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `functions` array".into()))?
            .iter()
            .map(FunctionPool::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { functions })
    }
}

/// Response from `DELETE /v1/functions/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteFunctionPoolResponse {
    pub deleted: bool,
    pub name: String,
}

impl DeleteFunctionPoolResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete function pool response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `name` in delete function pool response".into())
            })?
            .to_owned();
        Ok(Self { deleted, name })
    }
}

/// Request payload for `POST /v1/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateFunctionPoolRequest {
    pub name: String,
    pub queue_object_id: u64,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub tenant_id: Option<u64>,
    pub shape_class: Option<u32>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub tier: Option<JobTier>,
    pub runtime: Option<JobRuntime>,
    pub target_concurrency: Option<u32>,
    pub min_replicas: Option<u32>,
    pub max_replicas: Option<u32>,
    pub buffer_replicas: Option<u32>,
    pub scaleup_window_ms: Option<u64>,
    pub scaledown_window_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub queue_age_target_ms: Option<u64>,
}

impl CreateFunctionPoolRequest {
    pub fn new(name: impl Into<String>, queue_object_id: u64) -> Self {
        Self {
            name: name.into(),
            queue_object_id,
            image: None,
            spec_digest: None,
            tenant_id: None,
            shape_class: None,
            cpu_millis: None,
            memory_mib: None,
            tier: None,
            runtime: None,
            target_concurrency: None,
            min_replicas: None,
            max_replicas: None,
            buffer_replicas: None,
            scaleup_window_ms: None,
            scaledown_window_ms: None,
            stale_after_ms: None,
            queue_age_target_ms: None,
        }
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    pub fn with_spec_digest(mut self, spec_digest: impl Into<String>) -> Self {
        self.spec_digest = Some(spec_digest.into());
        self
    }

    pub fn with_tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn with_shape_class(mut self, shape_class: u32) -> Self {
        self.shape_class = Some(shape_class);
        self
    }

    pub fn with_cpu_millis(mut self, cpu_millis: u32) -> Self {
        self.cpu_millis = Some(cpu_millis);
        self
    }

    pub fn with_memory_mib(mut self, memory_mib: u32) -> Self {
        self.memory_mib = Some(memory_mib);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn with_runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_target_concurrency(mut self, target_concurrency: u32) -> Self {
        self.target_concurrency = Some(target_concurrency);
        self
    }

    pub fn with_min_replicas(mut self, min_replicas: u32) -> Self {
        self.min_replicas = Some(min_replicas);
        self
    }

    pub fn with_max_replicas(mut self, max_replicas: u32) -> Self {
        self.max_replicas = Some(max_replicas);
        self
    }

    pub fn with_buffer_replicas(mut self, buffer_replicas: u32) -> Self {
        self.buffer_replicas = Some(buffer_replicas);
        self
    }

    pub fn with_scaleup_window_ms(mut self, scaleup_window_ms: u64) -> Self {
        self.scaleup_window_ms = Some(scaleup_window_ms);
        self
    }

    pub fn with_scaledown_window_ms(mut self, scaledown_window_ms: u64) -> Self {
        self.scaledown_window_ms = Some(scaledown_window_ms);
        self
    }

    pub fn with_stale_after_ms(mut self, stale_after_ms: u64) -> Self {
        self.stale_after_ms = Some(stale_after_ms);
        self
    }

    pub fn with_queue_age_target_ms(mut self, queue_age_target_ms: u64) -> Self {
        self.queue_age_target_ms = Some(queue_age_target_ms);
        self
    }

    pub fn to_json_value(&self) -> Result<JsonValue> {
        let name = validate_function_name(&self.name)?;
        validate_optional_non_empty(&self.image, "image")?;
        validate_optional_non_empty(&self.spec_digest, "spec_digest")?;
        if self.image.is_none() && self.spec_digest.is_none() {
            return Err(Error::InvalidInput(
                "at least one of `image` or `spec_digest` is required".into(),
            ));
        }
        if self.queue_object_id == 0 {
            return Err(Error::InvalidInput("`queue_object_id` must be > 0".into()));
        }
        if matches!(self.cpu_millis, Some(0)) {
            return Err(Error::InvalidInput("`cpu_millis` must be > 0".into()));
        }
        if matches!(self.memory_mib, Some(0)) {
            return Err(Error::InvalidInput("`memory_mib` must be > 0".into()));
        }
        if matches!(self.target_concurrency, Some(0)) {
            return Err(Error::InvalidInput(
                "`target_concurrency` must be >= 1".into(),
            ));
        }
        if let (Some(min_r), Some(max_r)) = (self.min_replicas, self.max_replicas)
            && min_r > max_r
        {
            return Err(Error::InvalidInput(
                "`min_replicas` must be <= `max_replicas`".into(),
            ));
        }
        if let Some(ms) = self.scaleup_window_ms
            && ms > MAX_SCALE_WINDOW_MS
        {
            return Err(Error::InvalidInput(format!(
                "`scaleup_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if let Some(ms) = self.scaledown_window_ms
            && ms > MAX_SCALE_WINDOW_MS
        {
            return Err(Error::InvalidInput(format!(
                "`scaledown_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if matches!(self.stale_after_ms, Some(0)) {
            return Err(Error::InvalidInput("`stale_after_ms` must be > 0".into()));
        }
        if matches!(self.queue_age_target_ms, Some(0)) {
            return Err(Error::InvalidInput(
                "`queue_age_target_ms` must be > 0 when set".into(),
            ));
        }

        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(name.as_str()));
        obj.insert(
            "queue_object_id".into(),
            JsonValue::from(self.queue_object_id),
        );
        if let Some(ref image) = self.image {
            obj.insert("image".into(), JsonValue::from(image.trim()));
        }
        if let Some(ref spec_digest) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(spec_digest.trim()));
        }
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(v) = self.shape_class {
            obj.insert("shape_class".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis {
            obj.insert("cpu_millis".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib {
            obj.insert("memory_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(v)));
        }
        if let Some(v) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(v)));
        }
        if let Some(v) = self.target_concurrency {
            obj.insert("target_concurrency".into(), JsonValue::from(v));
        }
        if let Some(v) = self.min_replicas {
            obj.insert("min_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.max_replicas {
            obj.insert("max_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.buffer_replicas {
            obj.insert("buffer_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.scaleup_window_ms {
            obj.insert("scaleup_window_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.scaledown_window_ms {
            obj.insert("scaledown_window_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.stale_after_ms {
            obj.insert("stale_after_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.queue_age_target_ms {
            obj.insert("queue_age_target_ms".into(), JsonValue::from(v));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `PATCH /v1/functions/<name>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdateFunctionPoolRequest {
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

impl UpdateFunctionPoolRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(Some(image.into()));
        self
    }

    pub fn clear_image(mut self) -> Self {
        self.image = Some(None);
        self
    }

    pub fn with_spec_digest(mut self, spec_digest: impl Into<String>) -> Self {
        self.spec_digest = Some(Some(spec_digest.into()));
        self
    }

    pub fn clear_spec_digest(mut self) -> Self {
        self.spec_digest = Some(None);
        self
    }

    pub fn with_queue_object_id(mut self, queue_object_id: u64) -> Self {
        self.queue_object_id = Some(queue_object_id);
        self
    }

    pub fn with_shape_class(mut self, shape_class: u32) -> Self {
        self.shape_class = Some(shape_class);
        self
    }

    pub fn with_cpu_millis(mut self, cpu_millis: u32) -> Self {
        self.cpu_millis = Some(cpu_millis);
        self
    }

    pub fn with_memory_mib(mut self, memory_mib: u32) -> Self {
        self.memory_mib = Some(memory_mib);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn with_target_concurrency(mut self, target_concurrency: u32) -> Self {
        self.target_concurrency = Some(target_concurrency);
        self
    }

    pub fn with_min_replicas(mut self, min_replicas: u32) -> Self {
        self.min_replicas = Some(min_replicas);
        self
    }

    pub fn with_max_replicas(mut self, max_replicas: u32) -> Self {
        self.max_replicas = Some(max_replicas);
        self
    }

    pub fn with_buffer_replicas(mut self, buffer_replicas: u32) -> Self {
        self.buffer_replicas = Some(buffer_replicas);
        self
    }

    pub fn with_scaleup_window_ms(mut self, scaleup_window_ms: u64) -> Self {
        self.scaleup_window_ms = Some(scaleup_window_ms);
        self
    }

    pub fn with_scaledown_window_ms(mut self, scaledown_window_ms: u64) -> Self {
        self.scaledown_window_ms = Some(scaledown_window_ms);
        self
    }

    pub fn with_stale_after_ms(mut self, stale_after_ms: u64) -> Self {
        self.stale_after_ms = Some(stale_after_ms);
        self
    }

    pub fn with_queue_age_target_ms(mut self, queue_age_target_ms: u64) -> Self {
        self.queue_age_target_ms = Some(Some(queue_age_target_ms));
        self
    }

    pub fn clear_queue_age_target_ms(mut self) -> Self {
        self.queue_age_target_ms = Some(None);
        self
    }

    pub fn to_json_value(&self) -> Result<JsonValue> {
        if let Some(ref opt) = self.image {
            validate_optional_non_empty(opt, "image")?;
        }
        if let Some(ref opt) = self.spec_digest {
            validate_optional_non_empty(opt, "spec_digest")?;
        }
        if matches!(self.queue_object_id, Some(0)) {
            return Err(Error::InvalidInput("`queue_object_id` must be > 0".into()));
        }
        if matches!(self.cpu_millis, Some(0)) {
            return Err(Error::InvalidInput("`cpu_millis` must be > 0".into()));
        }
        if matches!(self.memory_mib, Some(0)) {
            return Err(Error::InvalidInput("`memory_mib` must be > 0".into()));
        }
        if matches!(self.target_concurrency, Some(0)) {
            return Err(Error::InvalidInput(
                "`target_concurrency` must be >= 1".into(),
            ));
        }
        if let (Some(min_r), Some(max_r)) = (self.min_replicas, self.max_replicas)
            && min_r > max_r
        {
            return Err(Error::InvalidInput(
                "`min_replicas` must be <= `max_replicas`".into(),
            ));
        }
        if let Some(ms) = self.scaleup_window_ms
            && ms > MAX_SCALE_WINDOW_MS
        {
            return Err(Error::InvalidInput(format!(
                "`scaleup_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if let Some(ms) = self.scaledown_window_ms
            && ms > MAX_SCALE_WINDOW_MS
        {
            return Err(Error::InvalidInput(format!(
                "`scaledown_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if matches!(self.stale_after_ms, Some(0)) {
            return Err(Error::InvalidInput("`stale_after_ms` must be > 0".into()));
        }
        if matches!(self.queue_age_target_ms, Some(Some(0))) {
            return Err(Error::InvalidInput(
                "`queue_age_target_ms` must be > 0 when set".into(),
            ));
        }

        let mut obj = JsonObject::new();
        if let Some(ref opt) = self.image {
            obj.insert(
                "image".into(),
                match opt {
                    Some(s) => JsonValue::from(s.trim()),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(ref opt) = self.spec_digest {
            obj.insert(
                "spec_digest".into(),
                match opt {
                    Some(s) => JsonValue::from(s.trim()),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(v) = self.queue_object_id {
            obj.insert("queue_object_id".into(), JsonValue::from(v));
        }
        if let Some(v) = self.shape_class {
            obj.insert("shape_class".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis {
            obj.insert("cpu_millis".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib {
            obj.insert("memory_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(v)));
        }
        if let Some(v) = self.target_concurrency {
            obj.insert("target_concurrency".into(), JsonValue::from(v));
        }
        if let Some(v) = self.min_replicas {
            obj.insert("min_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.max_replicas {
            obj.insert("max_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.buffer_replicas {
            obj.insert("buffer_replicas".into(), JsonValue::from(v));
        }
        if let Some(v) = self.scaleup_window_ms {
            obj.insert("scaleup_window_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.scaledown_window_ms {
            obj.insert("scaledown_window_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.stale_after_ms {
            obj.insert("stale_after_ms".into(), JsonValue::from(v));
        }
        if let Some(opt) = self.queue_age_target_ms {
            obj.insert(
                "queue_age_target_ms".into(),
                match opt {
                    Some(ms) => JsonValue::from(ms),
                    None => JsonValue::Null,
                },
            );
        }
        Ok(JsonValue::Object(obj))
    }
}

impl Client {
    /// `POST /v1/functions` — create a tenant-scoped function pool.
    pub fn create_function(&self, req: &CreateFunctionPoolRequest) -> Result<FunctionPool> {
        let path = "/v1/functions";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `GET /v1/functions[?tenant_id=<id>]` — list function pools visible to the caller.
    pub fn list_functions(&self, tenant_id: Option<u64>) -> Result<FunctionPoolList> {
        let path = append_tenant_query("/v1/functions".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPoolList::from_json_value(&val)
    }

    /// `GET /v1/internal/functions` — admin-only discovery listing all function pools across tenants.
    pub fn list_internal_functions(&self) -> Result<FunctionPoolList> {
        let path = "/v1/internal/functions";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPoolList::from_json_value(&val)
    }

    /// `GET /v1/functions/<name>[?tenant_id=<id>]` — fetch one function pool.
    pub fn get_function(&self, name: &str, tenant_id: Option<u64>) -> Result<FunctionPool> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query(format!("/v1/functions/{seg}"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `PATCH /v1/functions/<name>[?tenant_id=<id>]` — atomically patch a function pool.
    pub fn update_function(
        &self,
        name: &str,
        req: &UpdateFunctionPoolRequest,
        tenant_id: Option<u64>,
    ) -> Result<FunctionPool> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query(format!("/v1/functions/{seg}"), tenant_id)?;
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PATCH", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `DELETE /v1/functions/<name>[?tenant_id=<id>]` — delete a function pool.
    pub fn delete_function(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<DeleteFunctionPoolResponse> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query(format!("/v1/functions/{seg}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteFunctionPoolResponse::from_json_value(&val)
    }
}
