use rvisor_protocol::{JobRuntime, JobTier};

use crate::client::{AdminClient, Client, append_tenant_query_allow_zero, ensure_success};
use crate::error::{Error, Result};
use crate::json::{JsonNumber, JsonObject, JsonValue, parse_json};
use crate::types::{
    job_runtime_str, job_tier_str, parse_job_runtime, parse_job_tier, validate_path_segment,
};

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

fn parse_u32_field_in(obj: &JsonObject, key: &str, ctx: &str) -> Result<u32> {
    let raw = obj
        .get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in {ctx}")))?;
    u32::try_from(raw)
        .map_err(|_| Error::Protocol(format!("`{key}` value {raw} exceeds u32 range in {ctx}")))
}

fn parse_positive_u64_field(obj: &JsonObject, key: &str, ctx: &str) -> Result<u64> {
    let raw = obj
        .get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in {ctx}")))?;
    if raw == 0 {
        return Err(Error::Protocol(format!("`{key}` must be >= 1 in {ctx}")));
    }
    Ok(raw)
}

fn parse_optional_string_field(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| Error::Protocol(format!("expected string for `{key}` in {ctx}"))),
    }
}

fn parse_non_empty_string_field(obj: &JsonObject, key: &str, ctx: &str) -> Result<String> {
    let s = obj
        .get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in {ctx}")))?;
    if s.is_empty() {
        return Err(Error::Protocol(format!(
            "`{key}` must be non-empty in {ctx}"
        )));
    }
    Ok(s.to_owned())
}

fn parse_f64_field(obj: &JsonObject, key: &str, ctx: &str) -> Result<f64> {
    match obj.get(key) {
        Some(JsonValue::Number(JsonNumber::Float(f))) if f.is_finite() && *f > 0.0 => Ok(*f),
        Some(JsonValue::Number(JsonNumber::Uint(n))) if *n > 0 => Ok(*n as f64),
        Some(JsonValue::Number(JsonNumber::Int(n))) if *n > 0 => Ok(*n as f64),
        _ => Err(Error::Protocol(format!(
            "missing or invalid positive `{key}` in {ctx}"
        ))),
    }
}

/// Retained revision entry embedded in [`FunctionPool::revisions`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionRevision {
    pub revision: u64,
    pub image: Option<String>,
    pub created_at_unix_ms: u64,
    pub current: bool,
}

impl FunctionRevision {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revision".into(), JsonValue::from(self.revision));
        if let Some(ref image) = self.image {
            obj.insert("image".into(), JsonValue::from(image.as_str()));
        }
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert("current".into(), JsonValue::from(self.current));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function revision";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let image = parse_optional_string_field(obj, "image", ctx)?;
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `created_at_unix_ms` in {ctx}")))?;
        let current = obj
            .get("current")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol(format!("missing `current` in {ctx}")))?;
        Ok(Self {
            revision,
            image,
            created_at_unix_ms,
            current,
        })
    }
}

/// Queue telemetry sample attached to a scale request or revision status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionQueueSample {
    pub queued: u64,
    pub in_flight: u64,
    pub oldest_queued_age_ms: u64,
    pub sampled_at_unix_ms: u64,
}

impl FunctionQueueSample {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("queued".into(), JsonValue::from(self.queued));
        obj.insert("in_flight".into(), JsonValue::from(self.in_flight));
        obj.insert(
            "oldest_queued_age_ms".into(),
            JsonValue::from(self.oldest_queued_age_ms),
        );
        obj.insert(
            "sampled_at_unix_ms".into(),
            JsonValue::from(self.sampled_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function queue sample";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let queued = obj
            .get("queued")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `queued` in {ctx}")))?;
        let in_flight = obj
            .get("in_flight")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `in_flight` in {ctx}")))?;
        let oldest_queued_age_ms = obj
            .get("oldest_queued_age_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `oldest_queued_age_ms` in {ctx}")))?;
        let sampled_at_unix_ms = obj
            .get("sampled_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `sampled_at_unix_ms` in {ctx}")))?;
        Ok(Self {
            queued,
            in_flight,
            oldest_queued_age_ms,
            sampled_at_unix_ms,
        })
    }
}

/// Response from `POST /v1/functions/<name>/admit`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionAdmissionResponse {
    pub revision: u64,
    pub queue_name: String,
    pub ready_replicas: u32,
    pub starting_replicas: u32,
    pub valid_for_ms: u64,
}

impl FunctionAdmissionResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revision".into(), JsonValue::from(self.revision));
        obj.insert(
            "queue_name".into(),
            JsonValue::from(self.queue_name.as_str()),
        );
        obj.insert(
            "ready_replicas".into(),
            JsonValue::from(self.ready_replicas),
        );
        obj.insert(
            "starting_replicas".into(),
            JsonValue::from(self.starting_replicas),
        );
        obj.insert("valid_for_ms".into(), JsonValue::from(self.valid_for_ms));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function admission response";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let queue_name = parse_non_empty_string_field(obj, "queue_name", ctx)?;
        let ready_replicas = parse_u32_field_in(obj, "ready_replicas", ctx)?;
        let starting_replicas = parse_u32_field_in(obj, "starting_replicas", ctx)?;
        let valid_for_ms = obj
            .get("valid_for_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `valid_for_ms` in {ctx}")))?;
        Ok(Self {
            revision,
            queue_name,
            ready_replicas,
            starting_replicas,
            valid_for_ms,
        })
    }
}

/// Per-revision replica counts and last queue sample from `GET /v1/functions/<name>/status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionRevisionStatus {
    pub revision: u64,
    pub current: bool,
    pub desired: u32,
    pub starting: u32,
    pub ready: u32,
    pub stopping: u32,
    pub sample: Option<FunctionQueueSample>,
}

impl FunctionRevisionStatus {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revision".into(), JsonValue::from(self.revision));
        obj.insert("current".into(), JsonValue::from(self.current));
        obj.insert("desired".into(), JsonValue::from(self.desired));
        obj.insert("starting".into(), JsonValue::from(self.starting));
        obj.insert("ready".into(), JsonValue::from(self.ready));
        obj.insert("stopping".into(), JsonValue::from(self.stopping));
        match &self.sample {
            Some(s) => {
                obj.insert("queued".into(), JsonValue::from(s.queued));
                obj.insert("in_flight".into(), JsonValue::from(s.in_flight));
                obj.insert(
                    "oldest_queued_age_ms".into(),
                    JsonValue::from(s.oldest_queued_age_ms),
                );
                obj.insert(
                    "sampled_at_unix_ms".into(),
                    JsonValue::from(s.sampled_at_unix_ms),
                );
            }
            None => {
                obj.insert("queued".into(), JsonValue::Null);
                obj.insert("in_flight".into(), JsonValue::Null);
                obj.insert("oldest_queued_age_ms".into(), JsonValue::Null);
                obj.insert("sampled_at_unix_ms".into(), JsonValue::Null);
            }
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function revision status";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let current = obj
            .get("current")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol(format!("missing `current` in {ctx}")))?;
        let desired = parse_u32_field_in(obj, "desired", ctx)?;
        let starting = parse_u32_field_in(obj, "starting", ctx)?;
        let ready = parse_u32_field_in(obj, "ready", ctx)?;
        let stopping = parse_u32_field_in(obj, "stopping", ctx)?;

        let sample_keys = [
            "queued",
            "in_flight",
            "oldest_queued_age_ms",
            "sampled_at_unix_ms",
        ];
        let mut present = 0usize;
        for k in sample_keys {
            if !matches!(obj.get(k), None | Some(JsonValue::Null)) {
                present += 1;
            }
        }
        let sample = if present == 0 {
            None
        } else if present == sample_keys.len() {
            Some(FunctionQueueSample::from_json_value(val)?)
        } else {
            return Err(Error::Protocol(format!(
                "partial queue sample fields in {ctx}"
            )));
        };

        Ok(Self {
            revision,
            current,
            desired,
            starting,
            ready,
            stopping,
            sample,
        })
    }
}

/// Response from `GET /v1/functions/<name>/status` and `GET /internal/v1/functions/<name>/status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionStatus {
    pub name: String,
    pub revisions: Vec<FunctionRevisionStatus>,
}

impl FunctionStatus {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "revisions".into(),
            JsonValue::Array(
                self.revisions
                    .iter()
                    .map(FunctionRevisionStatus::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function status";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let name = parse_non_empty_string_field(obj, "name", ctx)?;
        let revisions = obj
            .get("revisions")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol(format!("missing `revisions` array in {ctx}")))?
            .iter()
            .map(FunctionRevisionStatus::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { name, revisions })
    }
}

/// Response from `DELETE /v1/functions/<name>/revisions/<revision>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetireFunctionRevisionResponse {
    pub deleted: bool,
    pub name: String,
    pub revision: u64,
}

impl RetireFunctionRevisionResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("revision".into(), JsonValue::from(self.revision));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "retire function revision response";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol(format!("missing `deleted` in {ctx}")))?;
        let name = parse_non_empty_string_field(obj, "name", ctx)?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        Ok(Self {
            deleted,
            name,
            revision,
        })
    }
}

/// Request payload for `POST /internal/v1/functions/scale` (admin-only).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleFunctionRequest {
    pub tenant_id: u64,
    pub name: String,
    pub revision: u64,
    pub desired_replicas: u32,
    pub sample: FunctionQueueSample,
}

impl ScaleFunctionRequest {
    pub fn new(
        tenant_id: u64,
        name: impl Into<String>,
        revision: u64,
        desired_replicas: u32,
        sample: FunctionQueueSample,
    ) -> Self {
        Self {
            tenant_id,
            name: name.into(),
            revision,
            desired_replicas,
            sample,
        }
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let name = validate_function_name(&self.name)?;
        if self.revision == 0 {
            return Err(Error::InvalidInput("`revision` must be >= 1".into()));
        }
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(name.as_str()));
        obj.insert("revision".into(), JsonValue::from(self.revision));
        obj.insert(
            "desired_replicas".into(),
            JsonValue::from(self.desired_replicas),
        );
        obj.insert("sample".into(), self.sample.to_json_value());
        Ok(JsonValue::Object(obj))
    }
}

/// Response from `POST /internal/v1/functions/scale`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleFunctionResponse {
    pub revision: u64,
    pub desired: u32,
    pub starting: u32,
    pub ready: u32,
    pub stopping: u32,
}

impl ScaleFunctionResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revision".into(), JsonValue::from(self.revision));
        obj.insert("desired".into(), JsonValue::from(self.desired));
        obj.insert("starting".into(), JsonValue::from(self.starting));
        obj.insert("ready".into(), JsonValue::from(self.ready));
        obj.insert("stopping".into(), JsonValue::from(self.stopping));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "scale function response";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let desired = parse_u32_field_in(obj, "desired", ctx)?;
        let starting = parse_u32_field_in(obj, "starting", ctx)?;
        let ready = parse_u32_field_in(obj, "ready", ctx)?;
        let stopping = parse_u32_field_in(obj, "stopping", ctx)?;
        Ok(Self {
            revision,
            desired,
            starting,
            ready,
            stopping,
        })
    }
}

/// Public function pool record returned by `/v1/functions*`.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionPool {
    pub id: String,
    pub name: String,
    pub tenant_id: u64,
    pub revision: u64,
    pub image: Option<String>,
    pub vcpus: f64,
    pub ram_mib: u32,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub target_concurrency: u32,
    pub max_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub buffer_replicas: u32,
    pub scaleup_window_ms: u64,
    pub scaledown_window_ms: u64,
    pub stale_after_ms: u64,
    pub queue_age_target_ms: Option<u64>,
    pub max_queued: Option<u32>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub revisions: Vec<FunctionRevision>,
}

impl FunctionPool {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("revision".into(), JsonValue::from(self.revision));
        if let Some(ref image) = self.image {
            obj.insert("image".into(), JsonValue::from(image.as_str()));
        }
        obj.insert(
            "vcpus".into(),
            JsonValue::Number(JsonNumber::Float(self.vcpus)),
        );
        obj.insert("ram_mib".into(), JsonValue::from(self.ram_mib));
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        obj.insert(
            "runtime".into(),
            JsonValue::from(job_runtime_str(self.runtime)),
        );
        obj.insert(
            "target_concurrency".into(),
            JsonValue::from(self.target_concurrency),
        );
        obj.insert(
            "max_concurrency".into(),
            JsonValue::from(self.max_concurrency),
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
        if let Some(mq) = self.max_queued {
            obj.insert("max_queued".into(), JsonValue::from(mq));
        }
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        obj.insert(
            "revisions".into(),
            JsonValue::Array(
                self.revisions
                    .iter()
                    .map(FunctionRevision::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "function pool";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let id = parse_non_empty_string_field(obj, "id", ctx)?;
        let name = parse_non_empty_string_field(obj, "name", ctx)?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `tenant_id` in {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let image = parse_optional_string_field(obj, "image", ctx)?;
        let vcpus = parse_f64_field(obj, "vcpus", ctx)?;
        let ram_mib = parse_u32_field(obj, "ram_mib")?;
        let tier_raw = obj
            .get("tier")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol(format!("missing `tier` in {ctx}")))?;
        let tier = parse_job_tier(tier_raw)
            .map_err(|_| Error::Protocol(format!("unknown `tier` `{tier_raw}` in {ctx}")))?;
        let runtime_raw = obj
            .get("runtime")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol(format!("missing `runtime` in {ctx}")))?;
        let runtime = parse_job_runtime(runtime_raw)
            .map_err(|_| Error::Protocol(format!("unknown `runtime` `{runtime_raw}` in {ctx}")))?;
        if runtime == JobRuntime::Vivid {
            return Err(Error::Protocol(
                "unsupported `runtime` `vivid` in function pool".into(),
            ));
        }
        let target_concurrency = parse_u32_field(obj, "target_concurrency")?;
        let max_concurrency = parse_u32_field(obj, "max_concurrency")?;
        if max_concurrency == 0 {
            return Err(Error::Protocol(
                "`max_concurrency` must be >= 1 in function pool".into(),
            ));
        }
        let min_replicas = parse_u32_field(obj, "min_replicas")?;
        let max_replicas = parse_u32_field(obj, "max_replicas")?;
        let buffer_replicas = parse_u32_field(obj, "buffer_replicas")?;
        let scaleup_window_ms = obj
            .get("scaleup_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `scaleup_window_ms` in {ctx}")))?;
        let scaledown_window_ms = obj
            .get("scaledown_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `scaledown_window_ms` in {ctx}")))?;
        let stale_after_ms = obj
            .get("stale_after_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `stale_after_ms` in {ctx}")))?;
        let queue_age_target_ms = match obj.get("queue_age_target_ms") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| {
                Error::Protocol(
                    "expected non-negative integer `queue_age_target_ms` in function pool".into(),
                )
            })?),
        };
        let max_queued = match obj.get("max_queued") {
            None | Some(JsonValue::Null) => None,
            Some(v) => {
                let raw = v.as_u64().ok_or_else(|| {
                    Error::Protocol(
                        "expected non-negative integer `max_queued` in function pool".into(),
                    )
                })?;
                Some(u32::try_from(raw).map_err(|_| {
                    Error::Protocol(format!("`max_queued` value {raw} exceeds u32 range"))
                })?)
            }
        };
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `created_at_unix_ms` in {ctx}")))?;
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `updated_at_unix_ms` in {ctx}")))?;
        let revisions = obj
            .get("revisions")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol(format!("missing `revisions` array in {ctx}")))?
            .iter()
            .map(FunctionRevision::from_json_value)
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            id,
            name,
            tenant_id,
            revision,
            image,
            vcpus,
            ram_mib,
            tier,
            runtime,
            target_concurrency,
            max_concurrency,
            min_replicas,
            max_replicas,
            buffer_replicas,
            scaleup_window_ms,
            scaledown_window_ms,
            stale_after_ms,
            queue_age_target_ms,
            max_queued,
            created_at_unix_ms,
            updated_at_unix_ms,
            revisions,
        })
    }
}

/// Response from `GET /v1/functions`.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionPoolList {
    pub functions: Vec<FunctionPool>,
}

impl FunctionPoolList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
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

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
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

/// Internal per-revision function pool row returned by `GET /internal/v1/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InternalFunctionPool {
    pub name: String,
    pub tenant_id: u64,
    pub revision: u64,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub queue_object_id: u64,
    pub shape_class: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub target_concurrency: u32,
    pub max_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub buffer_replicas: u32,
    pub scaleup_window_ms: u64,
    pub scaledown_window_ms: u64,
    pub stale_after_ms: u64,
    pub queue_age_target_ms: Option<u64>,
    pub max_queued: Option<u32>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub current: bool,
}

impl InternalFunctionPool {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("revision".into(), JsonValue::from(self.revision));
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
        obj.insert(
            "max_concurrency".into(),
            JsonValue::from(self.max_concurrency),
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
        if let Some(mq) = self.max_queued {
            obj.insert("max_queued".into(), JsonValue::from(mq));
        }
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        obj.insert("current".into(), JsonValue::from(self.current));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "internal function pool";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let name = parse_non_empty_string_field(obj, "name", ctx)?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `tenant_id` in {ctx}")))?;
        let revision = parse_positive_u64_field(obj, "revision", ctx)?;
        let image = parse_optional_string_field(obj, "image", ctx)?;
        let spec_digest = parse_optional_string_field(obj, "spec_digest", ctx)?;
        let queue_object_id = obj
            .get("queue_object_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `queue_object_id` in {ctx}")))?;
        let shape_class = parse_u32_field_in(obj, "shape_class", ctx)?;
        let cpu_millis = parse_u32_field_in(obj, "cpu_millis", ctx)?;
        let memory_mib = parse_u32_field_in(obj, "memory_mib", ctx)?;
        let tier_raw = obj
            .get("tier")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol(format!("missing `tier` in {ctx}")))?;
        let tier = parse_job_tier(tier_raw)
            .map_err(|_| Error::Protocol(format!("unknown `tier` `{tier_raw}` in {ctx}")))?;
        let runtime_raw = obj
            .get("runtime")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol(format!("missing `runtime` in {ctx}")))?;
        let runtime = parse_job_runtime(runtime_raw)
            .map_err(|_| Error::Protocol(format!("unknown `runtime` `{runtime_raw}` in {ctx}")))?;
        let target_concurrency = parse_u32_field_in(obj, "target_concurrency", ctx)?;
        let max_concurrency = parse_u32_field_in(obj, "max_concurrency", ctx)?;
        let min_replicas = parse_u32_field_in(obj, "min_replicas", ctx)?;
        let max_replicas = parse_u32_field_in(obj, "max_replicas", ctx)?;
        let buffer_replicas = parse_u32_field_in(obj, "buffer_replicas", ctx)?;
        let scaleup_window_ms = obj
            .get("scaleup_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `scaleup_window_ms` in {ctx}")))?;
        let scaledown_window_ms = obj
            .get("scaledown_window_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `scaledown_window_ms` in {ctx}")))?;
        let stale_after_ms = obj
            .get("stale_after_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `stale_after_ms` in {ctx}")))?;
        let queue_age_target_ms = obj.get("queue_age_target_ms").and_then(JsonValue::as_u64);
        let max_queued = obj
            .get("max_queued")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `created_at_unix_ms` in {ctx}")))?;
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol(format!("missing `updated_at_unix_ms` in {ctx}")))?;
        let current = obj
            .get("current")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol(format!("missing `current` in {ctx}")))?;
        Ok(Self {
            name,
            tenant_id,
            revision,
            image,
            spec_digest,
            queue_object_id,
            shape_class,
            cpu_millis,
            memory_mib,
            tier,
            runtime,
            target_concurrency,
            max_concurrency,
            min_replicas,
            max_replicas,
            buffer_replicas,
            scaleup_window_ms,
            scaledown_window_ms,
            stale_after_ms,
            queue_age_target_ms,
            max_queued,
            created_at_unix_ms,
            updated_at_unix_ms,
            current,
        })
    }
}

/// Response from `GET /internal/v1/functions`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InternalFunctionPoolList {
    pub functions: Vec<InternalFunctionPool>,
}

impl InternalFunctionPoolList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "functions".into(),
            JsonValue::Array(
                self.functions
                    .iter()
                    .map(InternalFunctionPool::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for internal function pool list".into())
        })?;
        let functions = obj
            .get("functions")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `functions` array".into()))?
            .iter()
            .map(InternalFunctionPool::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { functions })
    }
}

/// Response from `DELETE /v1/functions/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteFunctionPoolResponse {
    pub deleted: bool,
    pub id: String,
}

impl DeleteFunctionPoolResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let ctx = "delete function pool response";
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol(format!("expected JSON object for {ctx}")))?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol(format!("missing `deleted` in {ctx}")))?;
        let id = parse_non_empty_string_field(obj, "id", ctx)?;
        Ok(Self { deleted, id })
    }
}

/// Request payload for `POST /v1/functions`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateFunctionPoolRequest {
    pub name: String,
    pub image: Option<String>,
    pub command: Option<Vec<String>>,
    pub spec_digest: Option<String>,
    pub tenant_id: Option<u64>,
    pub vcpus: Option<f64>,
    pub ram_mib: Option<u32>,
    pub tier: Option<JobTier>,
    pub runtime: Option<JobRuntime>,
    pub target_concurrency: Option<u32>,
    pub max_concurrency: Option<u32>,
    pub min_replicas: Option<u32>,
    pub max_replicas: Option<u32>,
    pub buffer_replicas: Option<u32>,
    pub scaleup_window_ms: Option<u64>,
    pub scaledown_window_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub queue_age_target_ms: Option<u64>,
    pub max_queued: Option<u32>,
}

impl CreateFunctionPoolRequest {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            image: None,
            command: None,
            spec_digest: None,
            tenant_id: None,
            vcpus: None,
            ram_mib: None,
            tier: None,
            runtime: None,
            target_concurrency: None,
            max_concurrency: None,
            min_replicas: None,
            max_replicas: None,
            buffer_replicas: None,
            scaleup_window_ms: None,
            scaledown_window_ms: None,
            stale_after_ms: None,
            queue_age_target_ms: None,
            max_queued: None,
        }
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    pub fn with_command<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.command = Some(command.into_iter().map(Into::into).collect());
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

    pub fn with_vcpus(mut self, vcpus: f64) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    pub fn with_ram_mib(mut self, ram_mib: u32) -> Self {
        self.ram_mib = Some(ram_mib);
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

    pub fn with_max_concurrency(mut self, max_concurrency: u32) -> Self {
        self.max_concurrency = Some(max_concurrency);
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

    pub fn with_max_queued(mut self, max_queued: u32) -> Self {
        self.max_queued = Some(max_queued);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let name = validate_function_name(&self.name)?;
        validate_optional_non_empty(&self.image, "image")?;
        validate_optional_non_empty(&self.spec_digest, "spec_digest")?;
        if self.image.is_none() && self.spec_digest.is_none() {
            return Err(Error::InvalidInput(
                "at least one of `image` or `spec_digest` is required".into(),
            ));
        }
        if let Some(v) = self.vcpus
            && (!v.is_finite() || v <= 0.0)
        {
            return Err(Error::InvalidInput("`vcpus` must be > 0".into()));
        }
        if matches!(self.ram_mib, Some(0)) {
            return Err(Error::InvalidInput("`ram_mib` must be > 0".into()));
        }
        if matches!(self.target_concurrency, Some(0)) {
            return Err(Error::InvalidInput(
                "`target_concurrency` must be >= 1".into(),
            ));
        }
        if matches!(self.max_concurrency, Some(0)) {
            return Err(Error::InvalidInput("`max_concurrency` must be >= 1".into()));
        }
        if let (Some(tc), Some(mc)) = (self.target_concurrency, self.max_concurrency)
            && mc < tc
        {
            return Err(Error::InvalidInput(
                "`max_concurrency` must be >= `target_concurrency`".into(),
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
        if let Some(ref image) = self.image {
            obj.insert("image".into(), JsonValue::from(image.trim()));
        }
        if let Some(ref cmd) = self.command {
            obj.insert(
                "command".into(),
                JsonValue::Array(cmd.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        if let Some(ref spec_digest) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(spec_digest.trim()));
        }
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(v) = self.vcpus {
            obj.insert("vcpus".into(), JsonValue::Number(JsonNumber::Float(v)));
        }
        if let Some(v) = self.ram_mib {
            obj.insert("ram_mib".into(), JsonValue::from(v));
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
        if let Some(v) = self.max_concurrency {
            obj.insert("max_concurrency".into(), JsonValue::from(v));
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
        if let Some(v) = self.max_queued {
            obj.insert("max_queued".into(), JsonValue::from(v));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `PATCH /v1/functions/<name>`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateFunctionPoolRequest {
    pub image: Option<Option<String>>,
    pub command: Option<Vec<String>>,
    pub spec_digest: Option<Option<String>>,
    pub vcpus: Option<f64>,
    pub ram_mib: Option<u32>,
    pub tier: Option<JobTier>,
    pub target_concurrency: Option<u32>,
    pub max_concurrency: Option<u32>,
    pub min_replicas: Option<u32>,
    pub max_replicas: Option<u32>,
    pub buffer_replicas: Option<u32>,
    pub scaleup_window_ms: Option<u64>,
    pub scaledown_window_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub queue_age_target_ms: Option<Option<u64>>,
    pub max_queued: Option<Option<u32>>,
    pub expected_revision: Option<u64>,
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

    pub fn with_command<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.command = Some(command.into_iter().map(Into::into).collect());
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

    pub fn with_vcpus(mut self, vcpus: f64) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    pub fn with_ram_mib(mut self, ram_mib: u32) -> Self {
        self.ram_mib = Some(ram_mib);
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

    pub fn with_max_concurrency(mut self, max_concurrency: u32) -> Self {
        self.max_concurrency = Some(max_concurrency);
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

    pub fn with_max_queued(mut self, max_queued: u32) -> Self {
        self.max_queued = Some(Some(max_queued));
        self
    }

    pub fn clear_max_queued(mut self) -> Self {
        self.max_queued = Some(None);
        self
    }

    pub fn with_expected_revision(mut self, expected_revision: u64) -> Self {
        self.expected_revision = Some(expected_revision);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        if let Some(ref opt) = self.image {
            validate_optional_non_empty(opt, "image")?;
        }
        if let Some(ref opt) = self.spec_digest {
            validate_optional_non_empty(opt, "spec_digest")?;
        }
        if let Some(v) = self.vcpus
            && (!v.is_finite() || v <= 0.0)
        {
            return Err(Error::InvalidInput("`vcpus` must be > 0".into()));
        }
        if matches!(self.ram_mib, Some(0)) {
            return Err(Error::InvalidInput("`ram_mib` must be > 0".into()));
        }
        if matches!(self.target_concurrency, Some(0)) {
            return Err(Error::InvalidInput(
                "`target_concurrency` must be >= 1".into(),
            ));
        }
        if matches!(self.max_concurrency, Some(0)) {
            return Err(Error::InvalidInput("`max_concurrency` must be >= 1".into()));
        }
        if let (Some(tc), Some(mc)) = (self.target_concurrency, self.max_concurrency)
            && mc < tc
        {
            return Err(Error::InvalidInput(
                "`max_concurrency` must be >= `target_concurrency`".into(),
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
        if let Some(ref cmd) = self.command {
            obj.insert(
                "command".into(),
                JsonValue::Array(cmd.iter().map(|s| JsonValue::from(s.as_str())).collect()),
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
        if let Some(v) = self.vcpus {
            obj.insert("vcpus".into(), JsonValue::Number(JsonNumber::Float(v)));
        }
        if let Some(v) = self.ram_mib {
            obj.insert("ram_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(v)));
        }
        if let Some(v) = self.target_concurrency {
            obj.insert("target_concurrency".into(), JsonValue::from(v));
        }
        if let Some(v) = self.max_concurrency {
            obj.insert("max_concurrency".into(), JsonValue::from(v));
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
        if let Some(opt) = self.max_queued {
            obj.insert(
                "max_queued".into(),
                match opt {
                    Some(mq) => JsonValue::from(mq),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(v) = self.expected_revision {
            obj.insert("expected_revision".into(), JsonValue::from(v));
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
        let path = append_tenant_query_allow_zero("/v1/functions".to_owned(), tenant_id);
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPoolList::from_json_value(&val)
    }

    /// `GET /v1/functions/<name>[?tenant_id=<id>]` — fetch one function pool.
    pub fn get_function(&self, name: &str, tenant_id: Option<u64>) -> Result<FunctionPool> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query_allow_zero(format!("/v1/functions/{seg}"), tenant_id);
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `GET /v1/functions/<name>/status[?tenant_id=<id>]` — fetch per-revision counts and last queue sample.
    pub fn get_function_status(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<FunctionStatus> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query_allow_zero(format!("/v1/functions/{seg}/status"), tenant_id);
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionStatus::from_json_value(&val)
    }

    /// `POST /v1/functions/<name>/admissions[?tenant_id=<id>]` — admit `count` function invocations.
    pub fn admit_function(
        &self,
        name: &str,
        count: u64,
        tenant_id: Option<u64>,
    ) -> Result<FunctionAdmissionResponse> {
        if count == 0 {
            return Err(Error::InvalidInput("`count` must be >= 1".into()));
        }
        let seg = validate_path_segment(name, "name")?;
        let path =
            append_tenant_query_allow_zero(format!("/v1/functions/{seg}/admissions"), tenant_id);
        let mut body_obj = JsonObject::new();
        body_obj.insert("count".into(), JsonValue::from(count));
        let body = JsonValue::Object(body_obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(body.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionAdmissionResponse::from_json_value(&val)
    }

    /// `PATCH /v1/functions/<name>[?tenant_id=<id>]` — atomically patch a function pool.
    pub fn update_function(
        &self,
        name: &str,
        req: &UpdateFunctionPoolRequest,
        tenant_id: Option<u64>,
    ) -> Result<FunctionPool> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query_allow_zero(format!("/v1/functions/{seg}"), tenant_id);
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PATCH", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `POST /v1/functions/<name>/rollback[?tenant_id=<id>]` — roll back to a retained revision.
    pub fn rollback_function(
        &self,
        name: &str,
        revision: u64,
        tenant_id: Option<u64>,
    ) -> Result<FunctionPool> {
        let seg = validate_path_segment(name, "name")?;
        if revision == 0 {
            return Err(Error::InvalidInput("`revision` must be >= 1".into()));
        }
        let path =
            append_tenant_query_allow_zero(format!("/v1/functions/{seg}/rollback"), tenant_id);
        let mut body = JsonObject::new();
        body.insert("revision".into(), JsonValue::from(revision));
        let payload = JsonValue::Object(body).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionPool::from_json_value(&val)
    }

    /// `DELETE /v1/functions/<name>/revisions/<revision>[?tenant_id=<id>]` — retire a non-current revision.
    ///
    /// Not retried by the client on socket drop: a retry after an unheard success returns
    /// HTTP 404, which reads as if the revision never existed.
    pub fn retire_function_revision(
        &self,
        name: &str,
        revision: u64,
        tenant_id: Option<u64>,
    ) -> Result<RetireFunctionRevisionResponse> {
        let seg = validate_path_segment(name, "name")?;
        if revision == 0 {
            return Err(Error::InvalidInput("`revision` must be >= 1".into()));
        }
        let path = append_tenant_query_allow_zero(
            format!("/v1/functions/{seg}/revisions/{revision}"),
            tenant_id,
        );
        let resp = self
            .http()?
            .request_with_idempotency("DELETE", &path, &[], None, false)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RetireFunctionRevisionResponse::from_json_value(&val)
    }

    /// `DELETE /v1/functions/<name>[?tenant_id=<id>]` — delete a function pool.
    pub fn delete_function(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<DeleteFunctionPoolResponse> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query_allow_zero(format!("/v1/functions/{seg}"), tenant_id);
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteFunctionPoolResponse::from_json_value(&val)
    }
}

impl AdminClient {
    /// `GET /internal/v1/functions` — admin-only discovery listing all function pools across tenants.
    pub fn list_internal_functions(&self) -> Result<InternalFunctionPoolList> {
        let path = "/internal/v1/functions";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        InternalFunctionPoolList::from_json_value(&val)
    }

    /// `POST /internal/v1/functions/scale` — admin-only per-revision replica scaling.
    pub fn scale_internal_function(
        &self,
        req: &ScaleFunctionRequest,
    ) -> Result<ScaleFunctionResponse> {
        let path = "/internal/v1/functions/scale";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ScaleFunctionResponse::from_json_value(&val)
    }

    /// `GET /internal/v1/functions/<name>/status[?tenant_id=<id>]` — admin-only status lookup.
    pub fn get_internal_function_status(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<FunctionStatus> {
        let seg = validate_path_segment(name, "name")?;
        let path = append_tenant_query_allow_zero(
            format!("/internal/v1/functions/{seg}/status"),
            tenant_id,
        );
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FunctionStatus::from_json_value(&val)
    }
}
