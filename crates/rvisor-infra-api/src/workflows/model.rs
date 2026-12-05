use std::collections::BTreeMap;
use std::fmt;

use rvisor_protocol::{JobId, JobRuntime, JobTier, ProjectId};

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

/// Maximum workflow definitions per tenant.
pub const MAX_WORKFLOWS_PER_TENANT: usize = 256;

/// Maximum tracked runs per active workflow definition generation.
pub const MAX_RUNS_PER_WORKFLOW: usize = 1024;

/// Maximum retained historical (deleted-generation) runs per `(tenant_id, workflow_name)`.
pub const MAX_HISTORICAL_RUNS_PER_WORKFLOW: usize = MAX_RUNS_PER_WORKFLOW * 4;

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
pub(super) const OUTPUT_DIGEST_HEX_LEN: usize = 64;

/// Maximum raw byte length accepted for small enum/numeric string fields before trimming.
pub(super) const MAX_SMALL_TOKEN_LEN: usize = 32;

// ============================================================================
// 1. Domain Types & Store
// ============================================================================

/// Stored workflow definition scoped to `(tenant_id, name)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowDefinition {
    pub id: String,
    pub tenant_id: ProjectId,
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

    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_SMALL_TOKEN_LEN {
            return Err(format!(
                "invalid step status: length {} exceeds {MAX_SMALL_TOKEN_LEN}",
                raw.len()
            ));
        }
        match raw.trim() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            other => Err(format!(
                "invalid step status `{other}`: expected `pending`, `running`, `succeeded` or `failed`"
            )),
        }
    }

    pub(super) const fn can_advance_same_attempt(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Pending,
                Self::Running | Self::Succeeded | Self::Failed
            ) | (Self::Running, Self::Succeeded | Self::Failed)
        )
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
    /// The job that last advanced this attempt, when it said who it was.
    pub job_id: Option<JobId>,
    pub updated_at_unix_ms: u64,
}

/// Stored state and step journal for a single workflow run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowRun {
    pub run_id: String,
    pub tenant_id: ProjectId,
    pub workflow_name: String,
    pub workflow_generation: u64,
    pub status: WorkflowRunStatus,
    pub idempotency_key: Option<String>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub completed_at_unix_ms: Option<u64>,
    /// The job driving this run, and how many times a runner has claimed it (0: never).
    pub runner_job_id: Option<JobId>,
    pub runner_attempt: u32,
    pub steps: BTreeMap<String, WorkflowStepRecord>,
}

/// Input parameters for creating a workflow definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateWorkflowInput {
    pub name: String,
    pub description: Option<String>,
    pub entry_function: Option<String>,
    pub steps: Vec<String>,
    pub max_retries: u32,
    pub timeout_ms: u64,
    pub enabled: bool,
    pub tier: JobTier,
    pub runtime: JobRuntime,
}

/// Input parameters for patching a workflow definition.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PatchWorkflowInput {
    pub description: Option<Option<String>>,
    pub entry_function: Option<Option<String>>,
    pub steps: Option<Vec<String>>,
    pub max_retries: Option<u32>,
    pub timeout_ms: Option<u64>,
    pub enabled: Option<bool>,
    pub tier: Option<JobTier>,
    pub runtime: Option<JobRuntime>,
}

/// Input parameters for recording or advancing a step checkpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepCheckpointInput {
    pub status: WorkflowStepStatus,
    pub output_digest: Option<String>,
    pub error: Option<String>,
    pub attempt: Option<u32>,
    pub complete_run: Option<WorkflowRunStatus>,
    pub job_id: Option<JobId>,
}

/// Errors returned by [`WorkflowStore`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkflowError {
    InvalidInput(String),
    NotFound(String),
    AlreadyExists(String),
    Conflict { code: &'static str, message: String },
    QuotaExceeded(String),
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg)
            | Self::NotFound(msg)
            | Self::AlreadyExists(msg)
            | Self::Conflict { message: msg, .. }
            | Self::QuotaExceeded(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for WorkflowError {}
