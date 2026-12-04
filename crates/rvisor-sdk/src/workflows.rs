use std::fmt;
use std::str::FromStr;

use rvisor_protocol::{JobId, JobRuntime, JobTier};

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};
use crate::types::{job_tier_str, parse_job_id, parse_job_tier};

/// Maximum length of a workflow name (`1..=63`, `[a-z0-9-]`, no leading/trailing `-`).
pub const MAX_WORKFLOW_NAME_LEN: usize = 63;

/// Maximum length of a step key (`1..=128`, `[a-zA-Z0-9._:-]`).
pub const MAX_STEP_KEY_LEN: usize = 128;

/// Maximum length of an `idempotency_key` (`1..=128`, printable non-whitespace ASCII).
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Maximum length of an `entry_function` identifier (`1..=128`, `[a-zA-Z0-9._:-]`).
pub const MAX_ENTRY_FUNCTION_LEN: usize = 128;

/// Maximum length of a `run_id` path segment (`1..=128`, `[a-zA-Z0-9._:-]`).
pub const MAX_RUN_ID_LEN: usize = 128;

/// Maximum raw byte length of a workflow `description`.
pub const MAX_DESCRIPTION_LEN: usize = 1024;

/// Maximum raw byte length of a step `error` string.
pub const MAX_STEP_ERROR_LEN: usize = 1024;

/// Maximum recorded steps per workflow run (and maximum declared steps in a workflow spec).
pub const MAX_STEPS_PER_RUN: usize = 256;

/// Default retry limit for a workflow definition when omitted.
pub const DEFAULT_WORKFLOW_MAX_RETRIES: u32 = 3;

/// Hard upper bound on `max_retries`.
pub const MAX_WORKFLOW_RETRIES: u32 = 100;

/// Default workflow timeout (ms) when omitted (5 minutes).
pub const DEFAULT_WORKFLOW_TIMEOUT_MS: u64 = 300_000;

/// Hard upper bound on `timeout_ms` (24 hours).
pub const MAX_WORKFLOW_TIMEOUT_MS: u64 = 86_400_000;

/// Exact hex length for a 32-byte SHA-256 `output_digest`.
pub const OUTPUT_DIGEST_HEX_LEN: usize = 64;

// ============================================================================
// Client-side Validators
// ============================================================================

/// Validate a workflow name (`1..=63`, `[a-z0-9-]`, no leading/trailing `-`).
pub fn validate_workflow_name(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_WORKFLOW_NAME_LEN {
        return Err(Error::InvalidInput(format!(
            "workflow `name` must be 1..={MAX_WORKFLOW_NAME_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if raw.starts_with('-') || raw.ends_with('-') {
        return Err(Error::InvalidInput(
            "workflow `name` must not start or end with `-`".to_owned(),
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(Error::InvalidInput(
            "workflow `name` must contain only `[a-z0-9-]`".to_owned(),
        ));
    }
    Ok(())
}

/// Validate a step key (`1..=128`, `[a-zA-Z0-9._:-]`, rejecting `.` and `..` path traversal).
pub fn validate_step_key(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_STEP_KEY_LEN {
        return Err(Error::InvalidInput(format!(
            "`step_key` must be 1..={MAX_STEP_KEY_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if raw == "." || raw == ".." {
        return Err(Error::InvalidInput(
            "`step_key` must not be `.` or `..`".to_owned(),
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(Error::InvalidInput(
            "`step_key` must contain only `[a-zA-Z0-9._:-]`".to_owned(),
        ));
    }
    Ok(())
}

/// Validate a run ID (`1..=128`, `[a-zA-Z0-9._:-]`, rejecting `.` and `..` path traversal).
pub fn validate_run_id(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_RUN_ID_LEN {
        return Err(Error::InvalidInput(format!(
            "`run_id` must be 1..={MAX_RUN_ID_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if raw == "." || raw == ".." {
        return Err(Error::InvalidInput(
            "`run_id` must not be `.` or `..`".to_owned(),
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(Error::InvalidInput(
            "`run_id` must contain only `[a-zA-Z0-9._:-]`".to_owned(),
        ));
    }
    Ok(())
}

/// Validate an `idempotency_key` (`1..=128`, printable non-whitespace ASCII `0x21..=0x7E`).
pub fn validate_idempotency_key(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(Error::InvalidInput(format!(
            "`idempotency_key` must be 1..={MAX_IDEMPOTENCY_KEY_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(Error::InvalidInput(
            "`idempotency_key` must contain only printable non-whitespace ASCII".to_owned(),
        ));
    }
    Ok(())
}

/// Validate an `entry_function` identifier (`1..=128`, `[a-zA-Z0-9._:-]`).
pub fn validate_entry_function(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_ENTRY_FUNCTION_LEN {
        return Err(Error::InvalidInput(format!(
            "`entry_function` must be 1..={MAX_ENTRY_FUNCTION_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(Error::InvalidInput(
            "`entry_function` must contain only `[a-zA-Z0-9._:-]`".to_owned(),
        ));
    }
    Ok(())
}

/// Validate a workflow `description` (`<= 1024` bytes).
pub fn validate_description(raw: &str) -> Result<()> {
    if raw.len() > MAX_DESCRIPTION_LEN {
        return Err(Error::InvalidInput(format!(
            "`description` exceeds {MAX_DESCRIPTION_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

/// Validate a step `error` string (`<= 1024` bytes).
pub fn validate_step_error(raw: &str) -> Result<()> {
    if raw.len() > MAX_STEP_ERROR_LEN {
        return Err(Error::InvalidInput(format!(
            "`error` exceeds {MAX_STEP_ERROR_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

/// Validate a workflow `steps` list (`<= 256` entries, each a valid step key).
pub fn validate_steps_spec(steps: &[String]) -> Result<()> {
    if steps.len() > MAX_STEPS_PER_RUN {
        return Err(Error::InvalidInput(format!(
            "`steps` exceeds maximum of {MAX_STEPS_PER_RUN} entries (got {})",
            steps.len()
        )));
    }
    for step in steps {
        validate_step_key(step)?;
    }
    Ok(())
}

/// Validate a 64-character hexadecimal SHA-256 `output_digest`.
pub fn validate_output_digest(raw: &str) -> Result<()> {
    if raw.len() != OUTPUT_DIGEST_HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidInput(format!(
            "`output_digest` must be {OUTPUT_DIGEST_HEX_LEN} hex characters"
        )));
    }
    Ok(())
}

/// Validate workflow `max_retries` (`<= 100`).
pub fn validate_workflow_retries(max_retries: u32) -> Result<()> {
    if max_retries > MAX_WORKFLOW_RETRIES {
        return Err(Error::InvalidInput(format!(
            "`max_retries` must be <= {MAX_WORKFLOW_RETRIES}, got {max_retries}"
        )));
    }
    Ok(())
}

/// Validate workflow `timeout_ms` (`1..=86_400_000`).
pub fn validate_workflow_timeout_ms(timeout_ms: u64) -> Result<()> {
    if timeout_ms == 0 || timeout_ms > MAX_WORKFLOW_TIMEOUT_MS {
        return Err(Error::InvalidInput(format!(
            "`timeout_ms` must be in 1..={MAX_WORKFLOW_TIMEOUT_MS}, got {timeout_ms}"
        )));
    }
    Ok(())
}

fn validate_optional_tenant_id(tenant_id: Option<u64>) -> Result<()> {
    if let Some(0) = tenant_id {
        return Err(Error::InvalidInput(
            "`tenant_id` must be a non-zero unsigned integer".to_owned(),
        ));
    }
    Ok(())
}

// ============================================================================
// Enums & Wire Helpers
// ============================================================================

/// Convert [`JobRuntime`] to its wire string (`"rvisor"`, `"bare"` or `"vivid"`).
pub const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

/// Parse [`JobRuntime`] from its wire string (`"rvisor"` or `"bare"`; `"vivid"` is sandboxes-only
/// and refused by name).
pub fn parse_job_runtime(raw: &str) -> Result<JobRuntime> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Err(Error::InvalidInput(
            "runtime `vivid` is not supported for workflows: expected `rvisor` or `bare`"
                .to_owned(),
        )),
        other => Err(Error::InvalidInput(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        ))),
    }
}

/// Lifecycle state of a workflow run.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WorkflowRunStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl WorkflowRunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_terminal(self) -> bool {
        match self {
            Self::Running => false,
            Self::Succeeded | Self::Failed | Self::Cancelled => true,
        }
    }
}

impl fmt::Display for WorkflowRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkflowRunStatus {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(Error::InvalidInput(format!(
                "invalid workflow run status `{other}`: expected `running`, `succeeded`, `failed` or `cancelled`"
            ))),
        }
    }
}

/// Checkpoint status of an individual step within a workflow run.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WorkflowStepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
}

impl WorkflowStepStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for WorkflowStepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkflowStepStatus {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            other => Err(Error::InvalidInput(format!(
                "invalid step status `{other}`: expected `pending`, `running`, `succeeded` or `failed`"
            ))),
        }
    }
}

// ============================================================================
// Request & Response Types
// ============================================================================

/// Stored workflow definition returned by `/v1/workflows` endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowDefinition {
    pub tenant_id: u64,
    pub name: String,
    pub generation: u64,
    pub description: Option<String>,
    pub entry_function: Option<String>,
    pub steps: Vec<String>,
    pub max_retries: u32,
    pub timeout_ms: u64,
    pub enabled: bool,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl WorkflowDefinition {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("generation".into(), JsonValue::from(self.generation));
        if let Some(ref desc) = self.description {
            obj.insert("description".into(), JsonValue::from(desc.as_str()));
        }
        if let Some(ref func) = self.entry_function {
            obj.insert("entry_function".into(), JsonValue::from(func.as_str()));
        }
        obj.insert(
            "steps".into(),
            JsonValue::Array(
                self.steps
                    .iter()
                    .map(|s| JsonValue::from(s.as_str()))
                    .collect(),
            ),
        );
        obj.insert("max_retries".into(), JsonValue::from(self.max_retries));
        obj.insert("timeout_ms".into(), JsonValue::from(self.timeout_ms));
        obj.insert("enabled".into(), JsonValue::Bool(self.enabled));
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        obj.insert(
            "runtime".into(),
            JsonValue::from(job_runtime_str(self.runtime)),
        );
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

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for WorkflowDefinition".into()))?;
        let tenant_id = req_u64(obj, "tenant_id", "WorkflowDefinition")?;
        let name = req_str(obj, "name", "WorkflowDefinition")?;
        let generation = req_u64(obj, "generation", "WorkflowDefinition")?;
        let description = opt_str(obj, "description");
        let entry_function = opt_str(obj, "entry_function");
        let steps = match obj.get("steps") {
            Some(JsonValue::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let s = item.as_str().ok_or_else(|| {
                        Error::Protocol("non-string entry in WorkflowDefinition.steps".into())
                    })?;
                    out.push(s.to_owned());
                }
                out
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "WorkflowDefinition.steps must be a JSON array".into(),
                ));
            }
            None => Vec::new(),
        };
        let max_retries = req_u32(obj, "max_retries", "WorkflowDefinition")?;
        let timeout_ms = req_u64(obj, "timeout_ms", "WorkflowDefinition")?;
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `enabled` in WorkflowDefinition".into()))?;
        let tier_str = req_str(obj, "tier", "WorkflowDefinition")?;
        let tier = parse_job_tier(&tier_str)
            .map_err(|e| Error::Protocol(format!("invalid WorkflowDefinition.tier: {e}")))?;
        let runtime_str = req_str(obj, "runtime", "WorkflowDefinition")?;
        let runtime = parse_job_runtime(&runtime_str)
            .map_err(|e| Error::Protocol(format!("invalid WorkflowDefinition.runtime: {e}")))?;
        if runtime == JobRuntime::Vivid {
            return Err(Error::Protocol(
                "invalid WorkflowDefinition.runtime: `vivid` is not supported for workflows".into(),
            ));
        }
        let created_at_unix_ms = req_u64(obj, "created_at_unix_ms", "WorkflowDefinition")?;
        let updated_at_unix_ms = req_u64(obj, "updated_at_unix_ms", "WorkflowDefinition")?;
        Ok(Self {
            tenant_id,
            name,
            generation,
            description,
            entry_function,
            steps,
            max_retries,
            timeout_ms,
            enabled,
            tier,
            runtime,
            created_at_unix_ms,
            updated_at_unix_ms,
        })
    }
}

/// Response payload for `GET /v1/workflows` and `GET /v1/internal/workflows`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowListResponse {
    pub workflows: Vec<WorkflowDefinition>,
    pub count: u64,
}

impl WorkflowListResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "workflows".into(),
            JsonValue::Array(
                self.workflows
                    .iter()
                    .map(WorkflowDefinition::to_json_value)
                    .collect(),
            ),
        );
        obj.insert("count".into(), JsonValue::from(self.count));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for WorkflowListResponse".into())
        })?;
        let arr = obj
            .get("workflows")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("missing `workflows` array in WorkflowListResponse".into())
            })?;
        let mut workflows = Vec::with_capacity(arr.len());
        for item in arr {
            workflows.push(WorkflowDefinition::from_json_value(item)?);
        }
        let count = obj
            .get("count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(workflows.len() as u64);
        Ok(Self { workflows, count })
    }
}

/// Request payload for `POST /v1/workflows`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateWorkflowRequest {
    pub name: String,
    pub tenant_id: Option<u64>,
    pub description: Option<String>,
    pub entry_function: Option<String>,
    pub steps: Vec<String>,
    pub max_retries: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub enabled: Option<bool>,
    pub tier: Option<JobTier>,
    pub runtime: Option<JobRuntime>,
}

impl CreateWorkflowRequest {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tenant_id: None,
            description: None,
            entry_function: None,
            steps: Vec::new(),
            max_retries: None,
            timeout_ms: None,
            enabled: None,
            tier: None,
            runtime: None,
        }
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn entry_function(mut self, entry_function: impl Into<String>) -> Self {
        self.entry_function = Some(entry_function.into());
        self
    }

    pub fn steps(mut self, steps: Vec<String>) -> Self {
        self.steps = steps;
        self
    }

    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    pub fn tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        validate_workflow_name(&self.name)?;
        validate_optional_tenant_id(self.tenant_id)?;
        if let Some(ref desc) = self.description {
            validate_description(desc)?;
        }
        if let Some(ref func) = self.entry_function {
            validate_entry_function(func)?;
        }
        validate_steps_spec(&self.steps)?;
        if let Some(retries) = self.max_retries {
            validate_workflow_retries(retries)?;
        }
        if let Some(timeout_ms) = self.timeout_ms {
            validate_workflow_timeout_ms(timeout_ms)?;
        }

        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(ref desc) = self.description {
            obj.insert("description".into(), JsonValue::from(desc.as_str()));
        }
        if let Some(ref func) = self.entry_function {
            obj.insert("entry_function".into(), JsonValue::from(func.as_str()));
        }
        if !self.steps.is_empty() {
            obj.insert(
                "steps".into(),
                JsonValue::Array(
                    self.steps
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        if let Some(retries) = self.max_retries {
            obj.insert("max_retries".into(), JsonValue::from(retries));
        }
        if let Some(timeout_ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(timeout_ms));
        }
        if let Some(enabled) = self.enabled {
            obj.insert("enabled".into(), JsonValue::Bool(enabled));
        }
        if let Some(tier) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(tier)));
        }
        if let Some(runtime) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(runtime)));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `PATCH /v1/workflows/<name>`.
///
/// Nullable fields (`description`, `entry_function`) use `Option<Option<String>>`:
/// - `None`: field omitted from JSON (leave unchanged)
/// - `Some(None)`: serialized as JSON `null` (clear the field)
/// - `Some(Some(val))`: serialized as JSON string (set the field)
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PatchWorkflowRequest {
    pub tenant_id: Option<u64>,
    pub description: Option<Option<String>>,
    pub entry_function: Option<Option<String>>,
    pub steps: Option<Vec<String>>,
    pub max_retries: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub enabled: Option<bool>,
    pub tier: Option<JobTier>,
    pub runtime: Option<JobRuntime>,
}

impl PatchWorkflowRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(Some(description.into()));
        self
    }

    pub fn clear_description(mut self) -> Self {
        self.description = Some(None);
        self
    }

    pub fn entry_function(mut self, entry_function: impl Into<String>) -> Self {
        self.entry_function = Some(Some(entry_function.into()));
        self
    }

    pub fn clear_entry_function(mut self) -> Self {
        self.entry_function = Some(None);
        self
    }

    pub fn steps(mut self, steps: Vec<String>) -> Self {
        self.steps = Some(steps);
        self
    }

    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    pub fn tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        validate_optional_tenant_id(self.tenant_id)?;
        if let Some(Some(ref desc)) = self.description {
            validate_description(desc)?;
        }
        if let Some(Some(ref func)) = self.entry_function {
            validate_entry_function(func)?;
        }
        if let Some(ref steps) = self.steps {
            validate_steps_spec(steps)?;
        }
        if let Some(retries) = self.max_retries {
            validate_workflow_retries(retries)?;
        }
        if let Some(timeout_ms) = self.timeout_ms {
            validate_workflow_timeout_ms(timeout_ms)?;
        }

        let mut obj = JsonObject::new();
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        match &self.description {
            None => {}
            Some(None) => {
                obj.insert("description".into(), JsonValue::Null);
            }
            Some(Some(desc)) => {
                obj.insert("description".into(), JsonValue::from(desc.as_str()));
            }
        }
        match &self.entry_function {
            None => {}
            Some(None) => {
                obj.insert("entry_function".into(), JsonValue::Null);
            }
            Some(Some(func)) => {
                obj.insert("entry_function".into(), JsonValue::from(func.as_str()));
            }
        }
        if let Some(ref steps) = self.steps {
            obj.insert(
                "steps".into(),
                JsonValue::Array(steps.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        if let Some(retries) = self.max_retries {
            obj.insert("max_retries".into(), JsonValue::from(retries));
        }
        if let Some(timeout_ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(timeout_ms));
        }
        if let Some(enabled) = self.enabled {
            obj.insert("enabled".into(), JsonValue::Bool(enabled));
        }
        if let Some(tier) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(tier)));
        }
        if let Some(runtime) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(runtime)));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Response payload for `DELETE /v1/workflows/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteWorkflowResponse {
    pub deleted: bool,
    pub tenant_id: u64,
    pub name: String,
    pub cancelled_runs: u64,
}

impl DeleteWorkflowResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::Bool(self.deleted));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "cancelled_runs".into(),
            JsonValue::from(self.cancelled_runs),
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
            Error::Protocol("expected JSON object for DeleteWorkflowResponse".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `deleted` in DeleteWorkflowResponse".into()))?;
        let tenant_id = req_u64(obj, "tenant_id", "DeleteWorkflowResponse")?;
        let name = req_str(obj, "name", "DeleteWorkflowResponse")?;
        let cancelled_runs = req_u64(obj, "cancelled_runs", "DeleteWorkflowResponse")?;
        Ok(Self {
            deleted,
            tenant_id,
            name,
            cancelled_runs,
        })
    }
}

/// Durable checkpoint record for a single step in a workflow run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowStepRecord {
    pub step_key: String,
    pub attempt: u32,
    pub status: WorkflowStepStatus,
    pub output_digest: Option<String>,
    pub error: Option<String>,
    pub job_id: Option<JobId>,
    pub updated_at_unix_ms: u64,
}

impl WorkflowStepRecord {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("step_key".into(), JsonValue::from(self.step_key.as_str()));
        obj.insert("attempt".into(), JsonValue::from(self.attempt));
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        if let Some(ref d) = self.output_digest {
            obj.insert("output_digest".into(), JsonValue::from(d.as_str()));
        }
        if let Some(ref e) = self.error {
            obj.insert("error".into(), JsonValue::from(e.as_str()));
        }
        if let Some(job_id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        }
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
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
            .ok_or_else(|| Error::Protocol("expected JSON object for WorkflowStepRecord".into()))?;
        let step_key = req_str(obj, "step_key", "WorkflowStepRecord")?;
        let attempt = req_u32(obj, "attempt", "WorkflowStepRecord")?;
        let status_str = req_str(obj, "status", "WorkflowStepRecord")?;
        let status = WorkflowStepStatus::from_str(&status_str)
            .map_err(|e| Error::Protocol(format!("invalid WorkflowStepRecord.status: {e}")))?;
        let output_digest = opt_str(obj, "output_digest");
        let error = opt_str(obj, "error");
        let job_id = opt_job_id(obj, "job_id", "WorkflowStepRecord")?;
        let updated_at_unix_ms = req_u64(obj, "updated_at_unix_ms", "WorkflowStepRecord")?;
        Ok(Self {
            step_key,
            attempt,
            status,
            output_digest,
            error,
            job_id,
            updated_at_unix_ms,
        })
    }
}

/// Stored state and step journal for a single workflow run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowRun {
    pub run_id: String,
    pub tenant_id: u64,
    pub workflow_name: String,
    pub workflow_generation: u64,
    pub status: WorkflowRunStatus,
    pub idempotency_key: Option<String>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub completed_at_unix_ms: Option<u64>,
    pub runner_job_id: Option<JobId>,
    pub runner_attempt: u32,
    pub steps: Vec<WorkflowStepRecord>,
}

impl WorkflowRun {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("run_id".into(), JsonValue::from(self.run_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "workflow_name".into(),
            JsonValue::from(self.workflow_name.as_str()),
        );
        obj.insert(
            "workflow_generation".into(),
            JsonValue::from(self.workflow_generation),
        );
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        if let Some(ref key) = self.idempotency_key {
            obj.insert("idempotency_key".into(), JsonValue::from(key.as_str()));
        }
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        if let Some(ts) = self.completed_at_unix_ms {
            obj.insert("completed_at_unix_ms".into(), JsonValue::from(ts));
        }
        if let Some(job_id) = self.runner_job_id {
            obj.insert("runner_job_id".into(), JsonValue::from(job_id.to_string()));
            obj.insert(
                "runner_attempt".into(),
                JsonValue::from(self.runner_attempt),
            );
        }
        obj.insert(
            "steps".into(),
            JsonValue::Array(
                self.steps
                    .iter()
                    .map(WorkflowStepRecord::to_json_value)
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
            .ok_or_else(|| Error::Protocol("expected JSON object for WorkflowRun".into()))?;
        let run_id = req_str(obj, "run_id", "WorkflowRun")?;
        let tenant_id = req_u64(obj, "tenant_id", "WorkflowRun")?;
        let workflow_name = req_str(obj, "workflow_name", "WorkflowRun")?;
        let workflow_generation = req_u64(obj, "workflow_generation", "WorkflowRun")?;
        let status_str = req_str(obj, "status", "WorkflowRun")?;
        let status = WorkflowRunStatus::from_str(&status_str)
            .map_err(|e| Error::Protocol(format!("invalid WorkflowRun.status: {e}")))?;
        let idempotency_key = opt_str(obj, "idempotency_key");
        let created_at_unix_ms = req_u64(obj, "created_at_unix_ms", "WorkflowRun")?;
        let updated_at_unix_ms = req_u64(obj, "updated_at_unix_ms", "WorkflowRun")?;
        let completed_at_unix_ms = obj.get("completed_at_unix_ms").and_then(JsonValue::as_u64);
        let runner_job_id = opt_job_id(obj, "runner_job_id", "WorkflowRun")?;
        let runner_attempt = opt_u32_or_zero(obj, "runner_attempt", "WorkflowRun")?;
        let steps = match obj.get("steps") {
            Some(JsonValue::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(WorkflowStepRecord::from_json_value(item)?);
                }
                out
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "WorkflowRun.steps must be a JSON array".into(),
                ));
            }
            None => Vec::new(),
        };
        Ok(Self {
            run_id,
            tenant_id,
            workflow_name,
            workflow_generation,
            status,
            idempotency_key,
            created_at_unix_ms,
            updated_at_unix_ms,
            completed_at_unix_ms,
            runner_job_id,
            runner_attempt,
            steps,
        })
    }
}

/// Response payload for `GET /v1/workflows/<name>/runs`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowRunListResponse {
    pub runs: Vec<WorkflowRun>,
    pub count: u64,
}

impl WorkflowRunListResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "runs".into(),
            JsonValue::Array(self.runs.iter().map(WorkflowRun::to_json_value).collect()),
        );
        obj.insert("count".into(), JsonValue::from(self.count));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for WorkflowRunListResponse".into())
        })?;
        let arr = obj
            .get("runs")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("missing `runs` array in WorkflowRunListResponse".into())
            })?;
        let mut runs = Vec::with_capacity(arr.len());
        for item in arr {
            runs.push(WorkflowRun::from_json_value(item)?);
        }
        let count = obj
            .get("count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(runs.len() as u64);
        Ok(Self { runs, count })
    }
}

/// Request payload for `POST /v1/workflows/<name>/runs`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StartWorkflowRunRequest {
    pub tenant_id: Option<u64>,
    pub idempotency_key: Option<String>,
}

impl StartWorkflowRunRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn idempotency_key(mut self, idempotency_key: impl Into<String>) -> Self {
        self.idempotency_key = Some(idempotency_key.into());
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        validate_optional_tenant_id(self.tenant_id)?;
        if let Some(ref key) = self.idempotency_key {
            validate_idempotency_key(key)?;
        }
        let mut obj = JsonObject::new();
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(ref key) = self.idempotency_key {
            obj.insert("idempotency_key".into(), JsonValue::from(key.as_str()));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `POST /v1/workflows/<name>/runs/<run_id>/runner`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaimWorkflowRunnerRequest {
    pub job_id: JobId,
    pub attempt: u32,
    pub tenant_id: Option<u64>,
}

impl ClaimWorkflowRunnerRequest {
    pub fn new(job_id: JobId, attempt: u32) -> Self {
        Self {
            job_id,
            attempt,
            tenant_id: None,
        }
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        validate_optional_tenant_id(self.tenant_id)?;
        if self.attempt == 0 {
            return Err(Error::InvalidInput("`attempt` must be >= 1".to_owned()));
        }
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert("attempt".into(), JsonValue::from(self.attempt));
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordWorkflowStepRequest {
    pub tenant_id: Option<u64>,
    pub status: WorkflowStepStatus,
    pub output_digest: Option<String>,
    pub error: Option<String>,
    pub attempt: Option<u32>,
    pub complete_run: Option<WorkflowRunStatus>,
    pub job_id: Option<JobId>,
}

impl RecordWorkflowStepRequest {
    pub fn new(status: WorkflowStepStatus) -> Self {
        Self {
            tenant_id: None,
            status,
            output_digest: None,
            error: None,
            attempt: None,
            complete_run: None,
            job_id: None,
        }
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn output_digest(mut self, output_digest: impl Into<String>) -> Self {
        self.output_digest = Some(output_digest.into());
        self
    }

    pub fn error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    pub fn attempt(mut self, attempt: u32) -> Self {
        self.attempt = Some(attempt);
        self
    }

    pub fn complete_run(mut self, status: WorkflowRunStatus) -> Self {
        self.complete_run = Some(status);
        self
    }

    pub fn job_id(mut self, job_id: JobId) -> Self {
        self.job_id = Some(job_id);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        validate_optional_tenant_id(self.tenant_id)?;
        if let Some(ref digest) = self.output_digest {
            validate_output_digest(digest)?;
        }
        if let Some(ref err_msg) = self.error {
            validate_step_error(err_msg)?;
        }
        if let Some(0) = self.attempt {
            return Err(Error::InvalidInput("`attempt` must be >= 1".to_owned()));
        }
        if let Some(target) = self.complete_run
            && !matches!(
                target,
                WorkflowRunStatus::Succeeded | WorkflowRunStatus::Failed
            )
        {
            return Err(Error::InvalidInput(
                "`complete_run` must be `succeeded` or `failed`".to_owned(),
            ));
        }

        let mut obj = JsonObject::new();
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        if let Some(ref digest) = self.output_digest {
            obj.insert("output_digest".into(), JsonValue::from(digest.as_str()));
        }
        if let Some(ref err_msg) = self.error {
            obj.insert("error".into(), JsonValue::from(err_msg.as_str()));
        }
        if let Some(attempt) = self.attempt {
            obj.insert("attempt".into(), JsonValue::from(attempt));
        }
        if let Some(target) = self.complete_run {
            obj.insert("complete_run".into(), JsonValue::from(target.as_str()));
        }
        if let Some(job_id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Response payload for `POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowStepCheckpointResponse {
    pub run_id: String,
    pub tenant_id: u64,
    pub workflow_name: String,
    pub run_status: WorkflowRunStatus,
    pub completed_at_unix_ms: Option<u64>,
    pub step: WorkflowStepRecord,
}

impl WorkflowStepCheckpointResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("run_id".into(), JsonValue::from(self.run_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "workflow_name".into(),
            JsonValue::from(self.workflow_name.as_str()),
        );
        obj.insert(
            "run_status".into(),
            JsonValue::from(self.run_status.as_str()),
        );
        if let Some(ts) = self.completed_at_unix_ms {
            obj.insert("completed_at_unix_ms".into(), JsonValue::from(ts));
        }
        obj.insert("step".into(), self.step.to_json_value());
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for WorkflowStepCheckpointResponse".into())
        })?;
        let run_id = req_str(obj, "run_id", "WorkflowStepCheckpointResponse")?;
        let tenant_id = req_u64(obj, "tenant_id", "WorkflowStepCheckpointResponse")?;
        let workflow_name = req_str(obj, "workflow_name", "WorkflowStepCheckpointResponse")?;
        let status_str = req_str(obj, "run_status", "WorkflowStepCheckpointResponse")?;
        let run_status = WorkflowRunStatus::from_str(&status_str).map_err(|e| {
            Error::Protocol(format!(
                "invalid WorkflowStepCheckpointResponse.run_status: {e}"
            ))
        })?;
        let completed_at_unix_ms = obj.get("completed_at_unix_ms").and_then(JsonValue::as_u64);
        let step_val = obj.get("step").ok_or_else(|| {
            Error::Protocol("missing `step` in WorkflowStepCheckpointResponse".into())
        })?;
        let step = WorkflowStepRecord::from_json_value(step_val)?;
        Ok(Self {
            run_id,
            tenant_id,
            workflow_name,
            run_status,
            completed_at_unix_ms,
            step,
        })
    }
}

// ============================================================================
// Private JSON Extraction Helpers
// ============================================================================

fn req_str(obj: &JsonObject, key: &str, ctx: &str) -> Result<String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in {ctx}")))
}

fn opt_str(obj: &JsonObject, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
}

fn req_u64(obj: &JsonObject, key: &str, ctx: &str) -> Result<u64> {
    obj.get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing `{key}` in {ctx}")))
}

fn req_u32(obj: &JsonObject, key: &str, ctx: &str) -> Result<u32> {
    let v = req_u64(obj, key, ctx)?;
    u32::try_from(v).map_err(|_| Error::Protocol(format!("`{key}` out of u32 range in {ctx}")))
}

fn opt_u32_or_zero(obj: &JsonObject, key: &str, ctx: &str) -> Result<u32> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(0),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| Error::Protocol(format!("invalid `{key}` in {ctx}")))?;
            u32::try_from(n)
                .map_err(|_| Error::Protocol(format!("`{key}` out of u32 range in {ctx}")))
        }
    }
}

fn opt_job_id(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<JobId>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(raw)) => parse_job_id(raw)
            .map(Some)
            .map_err(|e| Error::Protocol(format!("invalid {ctx}.{key}: {e}"))),
        Some(_) => Err(Error::Protocol(format!("{ctx}.{key} must be a string"))),
    }
}
