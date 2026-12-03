//! Step 4 `/v1/workflows` CRUD, durable step-state run tracking, and
//! `/v1/internal/workflows` admin discovery.
//!
//! ## Security & Isolation Guarantees
//! - **Fail-closed authentication:** every `/v1/workflows*` route requires an authenticated
//!   `Admin` or `Tenant(id)` principal via [`require_authenticated`] (`401` even when no API
//!   key or tenant is configured).
//! - **Zero existence oracle:** cross-tenant `GET`/`PATCH`/`DELETE`/run/step/cancel operations
//!   return `404 Not Found` with the exact same payload as a nonexistent resource.
//! - **Cross-tenant override rejection:** a tenant API key supplying a different `tenant_id`
//!   in the query string or JSON body receives `403 Forbidden`.
//! - **Admin-only surfaces:** `runtime=bare` is restricted to `AuthIdentity::Admin` (`403` for
//!   tenants), and `GET /v1/internal/workflows` is strictly admin-only.
//!
//! ## Delete Semantics for Active Runs
//! Deleting a workflow definition (`DELETE /v1/workflows/<name>`) removes the definition so no
//! new runs can be started, cleanly transitions any currently `running` runs for that
//! `(tenant_id, name)` to `cancelled` (preventing further step mutations with `409`), and leaves
//! historical runs queryable by the owning tenant via `GET /v1/workflows/<name>/runs` and
//! `GET /v1/workflows/<name>/runs/<run_id>` (while still returning `404` cross-tenant).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_protocol::{JobId, JobRuntime, JobTier, TenantId};

use crate::http::{HttpRequest, HttpResponse, trim_ascii_ows};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{
    ApiState, DEFAULT_TENANT_ID, get_non_null, now_unix_ms, parse_job_id, parse_json_u32,
};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::tenancy::AuthIdentity;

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
const OUTPUT_DIGEST_HEX_LEN: usize = 64;

/// Maximum raw byte length accepted for small enum/numeric string fields before trimming.
const MAX_SMALL_TOKEN_LEN: usize = 32;

// ============================================================================
// 1. Domain Types & Store
// ============================================================================

/// Stored workflow definition scoped to `(tenant_id, name)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowDefinition {
    pub tenant_id: TenantId,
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

    const fn can_advance_same_attempt(self, next: Self) -> bool {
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
    pub tenant_id: TenantId,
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

#[derive(Debug, Default)]
struct WorkflowStoreInner {
    /// Workflow definitions keyed by `(tenant_id, name)`.
    definitions: BTreeMap<(TenantId, String), WorkflowDefinition>,
    /// Number of definitions per tenant for O(1) quota checks.
    tenant_workflow_counts: HashMap<TenantId, usize>,
    /// Runs keyed by `(tenant_id, workflow_name)` -> `BTreeMap<run_id, WorkflowRun>`.
    runs: BTreeMap<(TenantId, String), BTreeMap<String, WorkflowRun>>,
    /// Idempotency lookup `(tenant_id, workflow_name, workflow_generation, idempotency_key) -> run_id`.
    idempotency_index: HashMap<(TenantId, String, u64, String), String>,
    /// Monotonic counter for stamping each created workflow definition with a unique generation.
    next_workflow_generation: u64,
    /// Monotonic counter for generating unique `run_id`s.
    next_run_seq: u64,
}

/// Thread-safe, tenant-isolated store for workflow definitions, runs, and step journals.
#[derive(Clone, Debug, Default)]
pub struct WorkflowStore {
    inner: Arc<RwLock<WorkflowStoreInner>>,
}

impl WorkflowStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new workflow definition for `tenant_id`.
    pub fn create_workflow(
        &self,
        tenant_id: TenantId,
        input: CreateWorkflowInput,
        now_ms: u64,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        validate_workflow_name(&input.name)?;
        if input.runtime == JobRuntime::Vivid {
            return Err(WorkflowError::InvalidInput(
                crate::routes::VIVID_SANDBOX_ONLY.to_owned(),
            ));
        }
        if let Some(ref desc) = input.description {
            validate_description(desc)?;
        }
        if let Some(ref func) = input.entry_function {
            validate_entry_function(func)?;
        }
        validate_steps_spec(&input.steps)?;
        validate_retries_and_timeout(input.max_retries, input.timeout_ms)?;

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, input.name.clone());
        if guard.definitions.contains_key(&key) {
            return Err(WorkflowError::AlreadyExists(format!(
                "workflow `{}` already exists",
                input.name
            )));
        }

        let current_count = guard
            .tenant_workflow_counts
            .get(&tenant_id)
            .copied()
            .unwrap_or(0);
        if current_count >= MAX_WORKFLOWS_PER_TENANT {
            return Err(WorkflowError::QuotaExceeded(format!(
                "tenant workflow limit ({MAX_WORKFLOWS_PER_TENANT}) reached"
            )));
        }

        guard.next_workflow_generation = guard.next_workflow_generation.wrapping_add(1).max(1);
        let generation = guard.next_workflow_generation;
        let def = WorkflowDefinition {
            tenant_id,
            name: input.name,
            generation,
            description: input.description,
            entry_function: input.entry_function,
            steps: input.steps,
            max_retries: input.max_retries,
            timeout_ms: input.timeout_ms,
            enabled: input.enabled,
            tier: input.tier,
            runtime: input.runtime,
            created_at_unix_ms: now_ms,
            updated_at_unix_ms: now_ms,
        };
        guard.definitions.insert(key, def.clone());
        *guard.tenant_workflow_counts.entry(tenant_id).or_insert(0) += 1;
        Ok(def)
    }

    /// List workflow definitions. When `tenant_filter` is `Some(tid)`, returns only that
    /// tenant's workflows; when `None`, returns all workflows across all tenants.
    pub fn list_workflows(&self, tenant_filter: Option<TenantId>) -> Vec<WorkflowDefinition> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        match tenant_filter {
            Some(tid) => guard
                .definitions
                .iter()
                .filter(|((t, _), _)| *t == tid)
                .map(|(_, def)| def.clone())
                .collect(),
            None => guard.definitions.values().cloned().collect(),
        }
    }

    /// Get a workflow definition strictly scoped to `(tenant_id, name)`.
    pub fn get_workflow(&self, tenant_id: TenantId, name: &str) -> Option<WorkflowDefinition> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .definitions
            .get(&(tenant_id, name.to_owned()))
            .cloned()
    }

    /// Update mutable fields on a workflow definition strictly scoped to `(tenant_id, name)`.
    pub fn patch_workflow(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: PatchWorkflowInput,
        now_ms: u64,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        validate_workflow_name(name)?;
        if patch.runtime == Some(JobRuntime::Vivid) {
            return Err(WorkflowError::InvalidInput(
                crate::routes::VIVID_SANDBOX_ONLY.to_owned(),
            ));
        }
        if let Some(Some(ref desc)) = patch.description {
            validate_description(desc)?;
        }
        if let Some(Some(ref func)) = patch.entry_function {
            validate_entry_function(func)?;
        }
        if let Some(ref steps) = patch.steps {
            validate_steps_spec(steps)?;
        }

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(def) = guard.definitions.get_mut(&(tenant_id, name.to_owned())) else {
            return Err(WorkflowError::NotFound(format!(
                "workflow `{name}` not found"
            )));
        };

        let next_retries = patch.max_retries.unwrap_or(def.max_retries);
        let next_timeout = patch.timeout_ms.unwrap_or(def.timeout_ms);
        validate_retries_and_timeout(next_retries, next_timeout)?;

        if let Some(desc) = patch.description {
            def.description = desc;
        }
        if let Some(func) = patch.entry_function {
            def.entry_function = func;
        }
        if let Some(steps) = patch.steps {
            def.steps = steps;
        }
        def.max_retries = next_retries;
        def.timeout_ms = next_timeout;
        if let Some(enabled) = patch.enabled {
            def.enabled = enabled;
        }
        if let Some(tier) = patch.tier {
            def.tier = tier;
        }
        if let Some(runtime) = patch.runtime {
            def.runtime = runtime;
        }
        def.updated_at_unix_ms = now_ms;
        Ok(def.clone())
    }

    /// Delete a workflow definition strictly scoped to `(tenant_id, name)`.
    ///
    /// Any currently `running` runs for `(tenant_id, name)` are cleanly transitioned to
    /// `cancelled` and remain queryable by the owning tenant. Returns the number of runs
    /// cancelled.
    pub fn delete_workflow(
        &self,
        tenant_id: TenantId,
        name: &str,
        now_ms: u64,
    ) -> Result<usize, WorkflowError> {
        validate_workflow_name(name)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, name.to_owned());
        let Some(removed_def) = guard.definitions.remove(&key) else {
            return Err(WorkflowError::NotFound(format!(
                "workflow `{name}` not found"
            )));
        };
        if let Some(cnt) = guard.tenant_workflow_counts.get_mut(&tenant_id) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                guard.tenant_workflow_counts.remove(&tenant_id);
            }
        }

        let inner = &mut *guard;
        let mut cancelled = 0usize;
        if let Some(wf_runs) = inner.runs.get_mut(&key) {
            for run in wf_runs.values_mut() {
                if run.workflow_generation == removed_def.generation {
                    if let Some(ref idem) = run.idempotency_key {
                        inner.idempotency_index.remove(&(
                            tenant_id,
                            name.to_owned(),
                            removed_def.generation,
                            idem.clone(),
                        ));
                    }
                    if run.status == WorkflowRunStatus::Running {
                        run.status = WorkflowRunStatus::Cancelled;
                        run.updated_at_unix_ms = now_ms;
                        run.completed_at_unix_ms = Some(now_ms);
                        cancelled += 1;
                    }
                }
            }
            while wf_runs.len() > MAX_HISTORICAL_RUNS_PER_WORKFLOW {
                wf_runs.pop_first();
            }
        }
        Ok(cancelled)
    }

    /// Start a new workflow run (or return the existing run when `idempotency_key` matches).
    ///
    /// Returns `(WorkflowRun, created: bool)` where `created` is `false` on an idempotent replay.
    pub fn start_run(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
        idempotency_key: Option<String>,
        now_ms: u64,
    ) -> Result<(WorkflowRun, bool), WorkflowError> {
        validate_workflow_name(workflow_name)?;
        if let Some(ref key) = idempotency_key {
            validate_idempotency_key(key)?;
        }

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let def_key = (tenant_id, workflow_name.to_owned());
        let Some(def) = guard.definitions.get(&def_key) else {
            return Err(WorkflowError::NotFound(format!(
                "workflow `{workflow_name}` not found"
            )));
        };
        let generation = def.generation;
        let enabled = def.enabled;

        if let Some(ref idem) = idempotency_key
            && let Some(existing_run_id) = guard.idempotency_index.get(&(
                tenant_id,
                workflow_name.to_owned(),
                generation,
                idem.clone(),
            ))
            && let Some(existing_run) = guard
                .runs
                .get(&def_key)
                .and_then(|m| m.get(existing_run_id))
        {
            return Ok((existing_run.clone(), false));
        }

        if !enabled {
            return Err(WorkflowError::Conflict {
                code: "workflow_disabled",
                message: format!("workflow `{workflow_name}` is disabled"),
            });
        }

        let active_gen_runs = guard.runs.get(&def_key).map_or(0, |m| {
            m.values()
                .filter(|r| r.workflow_generation == generation)
                .count()
        });
        if active_gen_runs >= MAX_RUNS_PER_WORKFLOW {
            return Err(WorkflowError::QuotaExceeded(format!(
                "workflow `{workflow_name}` run limit ({MAX_RUNS_PER_WORKFLOW}) reached"
            )));
        }

        guard.next_run_seq = guard.next_run_seq.wrapping_add(1).max(1);
        let run_id = format!("wfr-{:016x}", guard.next_run_seq);
        let run = WorkflowRun {
            run_id: run_id.clone(),
            tenant_id,
            workflow_name: workflow_name.to_owned(),
            workflow_generation: generation,
            status: WorkflowRunStatus::Running,
            idempotency_key: idempotency_key.clone(),
            created_at_unix_ms: now_ms,
            updated_at_unix_ms: now_ms,
            completed_at_unix_ms: None,
            runner_job_id: None,
            runner_attempt: 0,
            steps: BTreeMap::new(),
        };

        if let Some(idem) = idempotency_key {
            guard.idempotency_index.insert(
                (tenant_id, workflow_name.to_owned(), generation, idem),
                run_id.clone(),
            );
        }
        guard
            .runs
            .entry(def_key)
            .or_default()
            .insert(run_id, run.clone());

        Ok((run, true))
    }

    /// List runs for `(tenant_id, workflow_name)`.
    ///
    /// When an active definition exists, returns only runs belonging to the active definition's
    /// generation (so historical runs from deleted workflows never leak into a recreated
    /// workflow's run list). When no active definition exists, returns historical runs if any,
    /// or `NotFound` if none exist (preserving zero existence oracle across tenants).
    pub fn list_runs(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
    ) -> Result<Vec<WorkflowRun>, WorkflowError> {
        validate_workflow_name(workflow_name)?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, workflow_name.to_owned());
        let active_def = guard.definitions.get(&key);
        let runs_map = guard.runs.get(&key);
        match active_def {
            Some(def) => Ok(runs_map
                .map(|m| {
                    m.values()
                        .filter(|r| r.workflow_generation == def.generation)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()),
            None => {
                if runs_map.is_none_or(BTreeMap::is_empty) {
                    return Err(WorkflowError::NotFound(format!(
                        "workflow `{workflow_name}` not found"
                    )));
                }
                Ok(runs_map
                    .map(|m| m.values().cloned().collect())
                    .unwrap_or_default())
            }
        }
    }

    /// Get a single run strictly scoped to `(tenant_id, workflow_name, run_id)`.
    pub fn get_run(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
        run_id: &str,
    ) -> Result<WorkflowRun, WorkflowError> {
        validate_workflow_name(workflow_name)?;
        validate_run_id(run_id)?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .runs
            .get(&(tenant_id, workflow_name.to_owned()))
            .and_then(|m| m.get(run_id))
            .cloned()
            .ok_or_else(|| WorkflowError::NotFound(format!("workflow run `{run_id}` not found")))
    }

    /// Idempotently cancel a workflow run:
    /// - `running -> cancelled` (`Ok`)
    /// - `cancelled -> cancelled` (`Ok`, idempotent)
    /// - `succeeded | failed` -> `Err(Conflict)` (`409`)
    pub fn cancel_run(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
        run_id: &str,
        now_ms: u64,
    ) -> Result<WorkflowRun, WorkflowError> {
        validate_workflow_name(workflow_name)?;
        validate_run_id(run_id)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(run) = guard
            .runs
            .get_mut(&(tenant_id, workflow_name.to_owned()))
            .and_then(|m| m.get_mut(run_id))
        else {
            return Err(WorkflowError::NotFound(format!(
                "workflow run `{run_id}` not found"
            )));
        };

        match run.status {
            WorkflowRunStatus::Running => {
                run.status = WorkflowRunStatus::Cancelled;
                run.updated_at_unix_ms = now_ms;
                run.completed_at_unix_ms = Some(now_ms);
                Ok(run.clone())
            }
            WorkflowRunStatus::Cancelled => Ok(run.clone()),
            WorkflowRunStatus::Succeeded | WorkflowRunStatus::Failed => {
                Err(WorkflowError::Conflict {
                    code: "run_terminal",
                    message: format!(
                        "cannot cancel workflow run `{run_id}` in terminal status `{}`",
                        run.status.as_str()
                    ),
                })
            }
        }
    }

    /// Record or advance a durable step checkpoint on a running workflow.
    pub fn record_step(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
        run_id: &str,
        step_key: &str,
        input: StepCheckpointInput,
        now_ms: u64,
    ) -> Result<(WorkflowRun, WorkflowStepRecord), WorkflowError> {
        validate_workflow_name(workflow_name)?;
        validate_run_id(run_id)?;
        validate_step_key(step_key)?;
        if let Some(ref digest) = input.output_digest {
            validate_output_digest(digest)?;
        }
        if let Some(ref err_msg) = input.error {
            validate_step_error(err_msg)?;
        }
        if let Some(attempt) = input.attempt
            && attempt == 0
        {
            return Err(WorkflowError::InvalidInput(
                "`attempt` must be >= 1".to_owned(),
            ));
        }
        if let Some(target) = input.complete_run
            && !matches!(
                target,
                WorkflowRunStatus::Succeeded | WorkflowRunStatus::Failed
            )
        {
            return Err(WorkflowError::InvalidInput(
                "`complete_run` must be `succeeded` or `failed`".to_owned(),
            ));
        }

        let normalized_digest = input.output_digest.map(|d| d.to_ascii_lowercase());

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(run) = guard
            .runs
            .get_mut(&(tenant_id, workflow_name.to_owned()))
            .and_then(|m| m.get_mut(run_id))
        else {
            return Err(WorkflowError::NotFound(format!(
                "workflow run `{run_id}` not found"
            )));
        };

        if run.status.is_terminal() {
            return Err(WorkflowError::Conflict {
                code: "run_terminal",
                message: format!(
                    "cannot mutate steps on terminal workflow run `{run_id}` (status `{}`)",
                    run.status.as_str()
                ),
            });
        }

        let (updated_step, step_mutated) = if let Some(existing) = run.steps.get_mut(step_key) {
            let target_attempt = input.attempt.unwrap_or(existing.attempt);
            if target_attempt < existing.attempt {
                return Err(WorkflowError::Conflict {
                    code: "stale_step_attempt",
                    message: format!(
                        "step `{step_key}` attempt {target_attempt} is less than recorded attempt {}",
                        existing.attempt
                    ),
                });
            }

            if target_attempt == existing.attempt {
                if input.status == existing.status
                    && normalized_digest == existing.output_digest
                    && input.error == existing.error
                {
                    // Exact idempotent replay of the same (step_key, attempt, status, output_digest, error).
                    (existing.clone(), false)
                } else if existing.status.can_advance_same_attempt(input.status) {
                    existing.status = input.status;
                    existing.output_digest = normalized_digest;
                    existing.error = input.error;
                    existing.job_id = input.job_id.or(existing.job_id);
                    existing.updated_at_unix_ms = now_ms;
                    (existing.clone(), true)
                } else {
                    return Err(WorkflowError::Conflict {
                        code: "step_conflict",
                        message: format!(
                            "conflicting checkpoint for step `{step_key}` attempt {target_attempt} (existing status `{}`)",
                            existing.status.as_str()
                        ),
                    });
                }
            } else {
                // Monotonic higher attempt (retry).
                existing.attempt = target_attempt;
                existing.status = input.status;
                existing.output_digest = normalized_digest;
                existing.error = input.error;
                existing.job_id = input.job_id;
                existing.updated_at_unix_ms = now_ms;
                (existing.clone(), true)
            }
        } else {
            if run.steps.len() >= MAX_STEPS_PER_RUN {
                return Err(WorkflowError::QuotaExceeded(format!(
                    "workflow run `{run_id}` step limit ({MAX_STEPS_PER_RUN}) reached"
                )));
            }
            let rec = WorkflowStepRecord {
                step_key: step_key.to_owned(),
                attempt: input.attempt.unwrap_or(1),
                status: input.status,
                output_digest: normalized_digest,
                error: input.error,
                job_id: input.job_id,
                updated_at_unix_ms: now_ms,
            };
            run.steps.insert(step_key.to_owned(), rec.clone());
            (rec, true)
        };

        if step_mutated || input.complete_run.is_some() {
            run.updated_at_unix_ms = now_ms;
        }
        if let Some(target_status) = input.complete_run {
            run.status = target_status;
            run.completed_at_unix_ms = Some(now_ms);
        }

        Ok((run.clone(), updated_step))
    }

    /// Record `job_id` as the runner of a run. The attempt must be higher than the recorded one
    /// (0 for a run nobody claimed), so a first claim is 1 or more and a takeover may skip
    /// numbers. Repeating the current claim changes nothing. The id is the caller's word: it is
    /// not looked up, and need not name a job that exists or belongs to the tenant.
    pub fn claim_runner(
        &self,
        tenant_id: TenantId,
        workflow_name: &str,
        run_id: &str,
        job_id: JobId,
        attempt: u32,
        now_ms: u64,
    ) -> Result<WorkflowRun, WorkflowError> {
        validate_workflow_name(workflow_name)?;
        validate_run_id(run_id)?;
        if attempt == 0 {
            return Err(WorkflowError::InvalidInput(
                "`attempt` must be >= 1".to_owned(),
            ));
        }

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(run) = guard
            .runs
            .get_mut(&(tenant_id, workflow_name.to_owned()))
            .and_then(|m| m.get_mut(run_id))
        else {
            return Err(WorkflowError::NotFound(format!(
                "workflow run `{run_id}` not found"
            )));
        };
        if run.status.is_terminal() {
            return Err(WorkflowError::Conflict {
                code: "run_terminal",
                message: format!(
                    "cannot claim terminal workflow run `{run_id}` (status `{}`)",
                    run.status.as_str()
                ),
            });
        }
        if attempt < run.runner_attempt {
            return Err(WorkflowError::Conflict {
                code: "stale_runner_attempt",
                message: format!(
                    "runner attempt {attempt} is less than recorded attempt {}",
                    run.runner_attempt
                ),
            });
        }
        if attempt == run.runner_attempt {
            if run.runner_job_id != Some(job_id) {
                return Err(WorkflowError::Conflict {
                    code: "runner_conflict",
                    message: format!("runner attempt {attempt} is held by another job"),
                });
            }
            return Ok(run.clone());
        }
        run.runner_job_id = Some(job_id);
        run.runner_attempt = attempt;
        run.updated_at_unix_ms = now_ms;
        Ok(run.clone())
    }
}

// ============================================================================
// 2. Validation Helpers (Raw Length Checked Before Any Trimming)
// ============================================================================

fn validate_workflow_name(raw: &str) -> Result<(), WorkflowError> {
    if raw.is_empty() || raw.len() > MAX_WORKFLOW_NAME_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "workflow `name` must be 1..={MAX_WORKFLOW_NAME_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if raw.starts_with('-') || raw.ends_with('-') {
        return Err(WorkflowError::InvalidInput(
            "workflow `name` must not start or end with `-`".to_owned(),
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(WorkflowError::InvalidInput(
            "workflow `name` must contain only `[a-z0-9-]`".to_owned(),
        ));
    }
    Ok(())
}

fn validate_step_key(raw: &str) -> Result<(), WorkflowError> {
    if raw.is_empty() || raw.len() > MAX_STEP_KEY_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`step_key` must be 1..={MAX_STEP_KEY_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(WorkflowError::InvalidInput(
            "`step_key` must contain only `[a-zA-Z0-9._:-]`".to_owned(),
        ));
    }
    Ok(())
}

fn validate_run_id(raw: &str) -> Result<(), WorkflowError> {
    if raw.is_empty() || raw.len() > MAX_RUN_ID_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`run_id` must be 1..={MAX_RUN_ID_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(WorkflowError::InvalidInput(
            "`run_id` contains invalid characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_idempotency_key(raw: &str) -> Result<(), WorkflowError> {
    if raw.is_empty() || raw.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`idempotency_key` must be 1..={MAX_IDEMPOTENCY_KEY_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(WorkflowError::InvalidInput(
            "`idempotency_key` must contain only printable non-whitespace ASCII".to_owned(),
        ));
    }
    Ok(())
}

fn validate_entry_function(raw: &str) -> Result<(), WorkflowError> {
    if raw.is_empty() || raw.len() > MAX_ENTRY_FUNCTION_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`entry_function` must be 1..={MAX_ENTRY_FUNCTION_LEN} bytes, got {}",
            raw.len()
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(WorkflowError::InvalidInput(
            "`entry_function` must contain only `[a-zA-Z0-9._:-]`".to_owned(),
        ));
    }
    Ok(())
}

fn validate_description(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() > MAX_DESCRIPTION_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`description` exceeds {MAX_DESCRIPTION_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

fn validate_step_error(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() > MAX_STEP_ERROR_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`error` exceeds {MAX_STEP_ERROR_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

fn validate_steps_spec(steps: &[String]) -> Result<(), WorkflowError> {
    if steps.len() > MAX_STEPS_PER_RUN {
        return Err(WorkflowError::InvalidInput(format!(
            "`steps` exceeds maximum of {MAX_STEPS_PER_RUN} entries (got {})",
            steps.len()
        )));
    }
    for s in steps {
        validate_step_key(s)?;
    }
    Ok(())
}

fn validate_output_digest(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() != OUTPUT_DIGEST_HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(WorkflowError::InvalidInput(format!(
            "`output_digest` must be {OUTPUT_DIGEST_HEX_LEN} hex characters"
        )));
    }
    Ok(())
}

fn validate_retries_and_timeout(max_retries: u32, timeout_ms: u64) -> Result<(), WorkflowError> {
    if max_retries > MAX_WORKFLOW_RETRIES {
        return Err(WorkflowError::InvalidInput(format!(
            "`max_retries` must be <= {MAX_WORKFLOW_RETRIES}, got {max_retries}"
        )));
    }
    if timeout_ms == 0 || timeout_ms > MAX_WORKFLOW_TIMEOUT_MS {
        return Err(WorkflowError::InvalidInput(format!(
            "`timeout_ms` must be in 1..={MAX_WORKFLOW_TIMEOUT_MS}, got {timeout_ms}"
        )));
    }
    Ok(())
}

fn parse_workflow_tier(raw: &str) -> Result<JobTier, String> {
    if raw.len() > MAX_SMALL_TOKEN_LEN {
        return Err(format!(
            "invalid `tier`: length {} exceeds {MAX_SMALL_TOKEN_LEN}",
            raw.len()
        ));
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid `tier` `{other}`: expected `on-demand`, `spot` or `batch`"
        )),
    }
}

const fn job_tier_to_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

fn parse_workflow_runtime(raw: &str) -> Result<JobRuntime, String> {
    if raw.len() > MAX_SMALL_TOKEN_LEN {
        return Err(format!(
            "invalid `runtime`: length {} exceeds {MAX_SMALL_TOKEN_LEN}",
            raw.len()
        ));
    }
    match raw.trim().to_ascii_lowercase().as_str() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Err(crate::routes::VIVID_SANDBOX_ONLY.to_owned()),
        other => Err(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        )),
    }
}

const fn job_runtime_to_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

fn parse_complete_run(raw: &str) -> Result<WorkflowRunStatus, String> {
    if raw.len() > MAX_SMALL_TOKEN_LEN {
        return Err(format!(
            "invalid `complete_run`: length {} exceeds {MAX_SMALL_TOKEN_LEN}",
            raw.len()
        ));
    }
    match raw.trim() {
        "succeeded" => Ok(WorkflowRunStatus::Succeeded),
        "failed" => Ok(WorkflowRunStatus::Failed),
        other => Err(format!(
            "invalid `complete_run` `{other}`: expected `succeeded` or `failed`"
        )),
    }
}

// ============================================================================
// 3. HTTP Route Dispatchers & Handlers
// ============================================================================

/// Dispatch `/v1/workflows` and `/v1/workflows/*` requests.
///
/// Enforces fail-closed authentication (`401` when unauthenticated, even if no API key or
/// tenant is configured).
pub(crate) fn dispatch_workflows(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/workflows" {
        return match req.method.as_str() {
            "POST" => handle_create_workflow(req, auth, state),
            "GET" | "HEAD" => handle_list_workflows(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/workflows/") else {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    };
    if rest.is_empty() {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    }

    match segments.as_slice() {
        [name] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_workflow(req, name, auth, state),
            "PATCH" => handle_patch_workflow(req, name, auth, state),
            "DELETE" => handle_delete_workflow(req, name, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, PATCH, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
        },
        [name, "runs"] => match req.method.as_str() {
            "POST" => handle_start_run(req, name, auth, state),
            "GET" | "HEAD" => handle_list_runs(req, name, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        },
        [name, "runs", run_id] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_run(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            )
            .with_header("Allow", "GET, HEAD"),
        },
        [name, "runs", run_id, "cancel"] => match req.method.as_str() {
            "POST" => handle_cancel_run(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "runs", run_id, "runner"] => match req.method.as_str() {
            "POST" => handle_claim_runner(req, name, run_id, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "runs", run_id, "steps", step_key] => match req.method.as_str() {
            "POST" => handle_record_step(req, name, run_id, step_key, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        },
        _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route"),
    }
}

/// Dispatch admin-only `GET /v1/internal/workflows` discovery endpoint.
///
/// Caller (`dispatch_internal_admin`) has already enforced `AuthIdentity::Admin`.
pub(crate) fn dispatch_internal_workflows(req: &HttpRequest, state: &ApiState) -> HttpResponse {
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

    let filter = match parse_query_tenant_id(req) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let defs = state.workflows.list_workflows(filter);
    let items: Vec<JsonValue> = defs.iter().map(workflow_def_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("workflows".into(), JsonValue::Array(items));
    obj.insert("count".into(), JsonValue::from(defs.len() as u64));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_workflow(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("missing or non-string required field `name`");
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    let description = match get_non_null(&obj, "description") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`description` must be a string");
            };
            if let Err(err) = validate_description(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let entry_function = match get_non_null(&obj, "entry_function") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`entry_function` must be a string");
            };
            if let Err(err) = validate_entry_function(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let steps = match parse_steps_array(get_non_null(&obj, "steps")) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let max_retries = match get_non_null(&obj, "max_retries") {
        Some(v) => match parse_json_u32(v, "max_retries") {
            Ok(n) => n,
            Err(msg) => return bad_request(&msg),
        },
        None => DEFAULT_WORKFLOW_MAX_RETRIES,
    };

    let timeout_ms = match get_non_null(&obj, "timeout_ms") {
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => return bad_request("`timeout_ms` must be an unsigned integer"),
        },
        None => DEFAULT_WORKFLOW_TIMEOUT_MS,
    };

    let enabled = match get_non_null(&obj, "enabled") {
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return bad_request("`enabled` must be a boolean"),
        },
        None => true,
    };

    let tier = match get_non_null(&obj, "tier") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`tier` must be a string");
            };
            match parse_workflow_tier(s) {
                Ok(t) => t,
                Err(msg) => return bad_request(&msg),
            }
        }
        None => JobTier::OnDemand,
    };

    let runtime = match get_non_null(&obj, "runtime") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`runtime` must be a string");
            };
            match parse_workflow_runtime(s) {
                Ok(r) => r,
                Err(msg) => return bad_request(&msg),
            }
        }
        None => JobRuntime::Rvisor,
    };

    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden",
            "only admin may create workflows with runtime=bare",
        );
    }

    let input = CreateWorkflowInput {
        name: name.to_owned(),
        description,
        entry_function,
        steps,
        max_retries,
        timeout_ms,
        enabled,
        tier,
        runtime,
    };

    match state
        .workflows
        .create_workflow(tenant_id, input, now_unix_ms())
    {
        Ok(def) => HttpResponse::json(201, "Created", &workflow_def_to_json(&def)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_list_workflows(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let filter = match auth {
        AuthIdentity::Tenant(tid) => {
            if let Some(req_tid) = query_tid
                && req_tid != tid
            {
                return cross_tenant_forbidden();
            }
            Some(tid)
        }
        AuthIdentity::Admin => query_tid,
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

    let defs = state.workflows.list_workflows(filter);
    let items: Vec<JsonValue> = defs.iter().map(workflow_def_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("workflows".into(), JsonValue::Array(items));
    obj.insert("count".into(), JsonValue::from(defs.len() as u64));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }
    match state.workflows.get_workflow(tenant_id, name) {
        Some(def) => HttpResponse::json(200, "OK", &workflow_def_to_json(&def)),
        None => workflow_not_found(name),
    }
}

fn handle_patch_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    if obj.contains_key("name") {
        return bad_request("workflow `name` is immutable");
    }

    let mut patch = PatchWorkflowInput::default();

    if let Some(v) = obj.get("description") {
        if v.is_null() {
            patch.description = Some(None);
        } else {
            let Some(s) = v.as_str() else {
                return bad_request("`description` must be a string or null");
            };
            if let Err(err) = validate_description(s) {
                return workflow_error_response(err);
            }
            patch.description = Some(Some(s.to_owned()));
        }
    }

    if let Some(v) = obj.get("entry_function") {
        if v.is_null() {
            patch.entry_function = Some(None);
        } else {
            let Some(s) = v.as_str() else {
                return bad_request("`entry_function` must be a string or null");
            };
            if let Err(err) = validate_entry_function(s) {
                return workflow_error_response(err);
            }
            patch.entry_function = Some(Some(s.to_owned()));
        }
    }

    if let Some(v) = get_non_null(&obj, "steps") {
        match parse_steps_array(Some(v)) {
            Ok(s) => patch.steps = Some(s),
            Err(resp) => return resp,
        }
    }

    if let Some(v) = get_non_null(&obj, "max_retries") {
        match parse_json_u32(v, "max_retries") {
            Ok(n) => patch.max_retries = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }

    if let Some(v) = get_non_null(&obj, "timeout_ms") {
        match v.as_u64() {
            Some(n) => patch.timeout_ms = Some(n),
            None => return bad_request("`timeout_ms` must be an unsigned integer"),
        }
    }

    if let Some(v) = get_non_null(&obj, "enabled") {
        match v.as_bool() {
            Some(b) => patch.enabled = Some(b),
            None => return bad_request("`enabled` must be a boolean"),
        }
    }

    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_workflow_tier(s) {
            Ok(t) => patch.tier = Some(t),
            Err(msg) => return bad_request(&msg),
        }
    }

    if let Some(v) = get_non_null(&obj, "runtime") {
        let Some(s) = v.as_str() else {
            return bad_request("`runtime` must be a string");
        };
        let rt = match parse_workflow_runtime(s) {
            Ok(r) => r,
            Err(msg) => return bad_request(&msg),
        };
        if rt == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "only admin may configure runtime=bare",
            );
        }
        patch.runtime = Some(rt);
    }

    match state
        .workflows
        .patch_workflow(tenant_id, name, patch, now_unix_ms())
    {
        Ok(def) => HttpResponse::json(200, "OK", &workflow_def_to_json(&def)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_delete_workflow(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    match state
        .workflows
        .delete_workflow(tenant_id, name, now_unix_ms())
    {
        Ok(cancelled_runs) => {
            let mut obj = JsonObject::new();
            obj.insert("deleted".into(), JsonValue::Bool(true));
            obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
            obj.insert("name".into(), JsonValue::from(name));
            obj.insert(
                "cancelled_runs".into(),
                JsonValue::from(cancelled_runs as u64),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_start_run(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_optional_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    let body_idem = match get_non_null(&obj, "idempotency_key") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`idempotency_key` must be a string");
            };
            if let Err(err) = validate_idempotency_key(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let mut hdr_idem: Option<String> = None;
    for raw in req.headers_named("idempotency-key") {
        let trimmed = trim_ascii_ows(raw);
        if trimmed.is_empty() {
            continue;
        }
        if let Err(err) = validate_idempotency_key(trimmed) {
            return workflow_error_response(err);
        }
        if let Some(ref existing) = hdr_idem {
            if existing != trimmed {
                return bad_request("conflicting `Idempotency-Key` headers");
            }
        } else {
            hdr_idem = Some(trimmed.to_owned());
        }
    }

    let idempotency_key = match (body_idem, hdr_idem) {
        (Some(b), Some(h)) if b != h => {
            return bad_request("conflicting `idempotency_key` in body and header");
        }
        (Some(b), _) => Some(b),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };

    match state
        .workflows
        .start_run(tenant_id, name, idempotency_key, now_unix_ms())
    {
        Ok((run, created)) => {
            let (status, reason) = if created {
                (201, "Created")
            } else {
                (200, "OK")
            };
            HttpResponse::json(status, reason, &workflow_run_to_json(&run))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_list_runs(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Err(err) = validate_workflow_name(name) {
        return workflow_error_response(err);
    }

    match state.workflows.list_runs(tenant_id, name) {
        Ok(runs) => {
            let items: Vec<JsonValue> = runs.iter().map(workflow_run_to_json).collect();
            let mut obj = JsonObject::new();
            obj.insert("runs".into(), JsonValue::Array(items));
            obj.insert("count".into(), JsonValue::from(runs.len() as u64));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => workflow_error_response(err),
    }
}

fn handle_get_run(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant(auth, req, None) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match state.workflows.get_run(tenant_id, name, run_id) {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_cancel_run(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_optional_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    match state
        .workflows
        .cancel_run(tenant_id, name, run_id, now_unix_ms())
    {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_claim_runner(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let job_id = match get_non_null(&obj, "job_id").and_then(JsonValue::as_str) {
        Some(raw) => match parse_job_id(raw) {
            Ok(id) => id,
            Err(msg) => return bad_request(&msg),
        },
        None => return bad_request("missing or non-string required field `job_id`"),
    };
    let attempt = match get_non_null(&obj, "attempt").map(|v| parse_json_u32(v, "attempt")) {
        Some(Ok(0)) => return bad_request("`attempt` must be >= 1"),
        Some(Ok(n)) => n,
        Some(Err(msg)) => return bad_request(&msg),
        None => return bad_request("missing required field `attempt`"),
    };

    match state
        .workflows
        .claim_runner(tenant_id, name, run_id, job_id, attempt, now_unix_ms())
    {
        Ok(run) => HttpResponse::json(200, "OK", &workflow_run_to_json(&run)),
        Err(err) => workflow_error_response(err),
    }
}

fn handle_record_step(
    req: &HttpRequest,
    name: &str,
    run_id: &str,
    step_key: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant(auth, req, body_tid) {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    let Some(status_raw) = get_non_null(&obj, "status").and_then(JsonValue::as_str) else {
        return bad_request("missing or non-string required field `status`");
    };
    let status = match WorkflowStepStatus::parse(status_raw) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };

    let output_digest = match get_non_null(&obj, "output_digest") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`output_digest` must be a 64-char hex string");
            };
            if let Err(err) = validate_output_digest(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let error = match get_non_null(&obj, "error") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`error` must be a string");
            };
            if let Err(err) = validate_step_error(s) {
                return workflow_error_response(err);
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let attempt = match get_non_null(&obj, "attempt") {
        Some(v) => match parse_json_u32(v, "attempt") {
            Ok(0) => return bad_request("`attempt` must be >= 1"),
            Ok(n) => Some(n),
            Err(msg) => return bad_request(&msg),
        },
        None => None,
    };

    let complete_run = match get_non_null(&obj, "complete_run") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return bad_request("`complete_run` must be a string (`succeeded` or `failed`)");
            };
            match parse_complete_run(s) {
                Ok(st) => Some(st),
                Err(msg) => return bad_request(&msg),
            }
        }
        None => None,
    };

    let job_id = match get_non_null(&obj, "job_id") {
        Some(v) => match v.as_str().map(parse_job_id) {
            Some(Ok(id)) => Some(id),
            Some(Err(msg)) => return bad_request(&msg),
            None => return bad_request("`job_id` must be a job id string"),
        },
        None => None,
    };

    let input = StepCheckpointInput {
        status,
        output_digest,
        error,
        attempt,
        complete_run,
        job_id,
    };

    match state
        .workflows
        .record_step(tenant_id, name, run_id, step_key, input, now_unix_ms())
    {
        Ok((run, step)) => {
            let mut resp = JsonObject::new();
            resp.insert("run_id".into(), JsonValue::from(run.run_id));
            resp.insert("tenant_id".into(), JsonValue::from(run.tenant_id));
            resp.insert("workflow_name".into(), JsonValue::from(run.workflow_name));
            resp.insert("run_status".into(), JsonValue::from(run.status.as_str()));
            if let Some(ts) = run.completed_at_unix_ms {
                resp.insert("completed_at_unix_ms".into(), JsonValue::from(ts));
            }
            resp.insert("step".into(), workflow_step_to_json(&step));
            HttpResponse::json(200, "OK", &JsonValue::Object(resp))
        }
        Err(err) => workflow_error_response(err),
    }
}

// ============================================================================
// 4. Tenant Resolution, Parsing & JSON Serialization Helpers
// ============================================================================

fn parse_query_tenant_id(req: &HttpRequest) -> Result<Option<TenantId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    if raw.len() > MAX_SMALL_TOKEN_LEN {
        return Err(bad_request("`tenant_id` query parameter is too long"));
    }
    let tid = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))?;
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn parse_body_tenant_id(obj: &JsonObject) -> Result<Option<TenantId>, HttpResponse> {
    let Some(v) = get_non_null(obj, "tenant_id") else {
        return Ok(None);
    };
    let Some(tid) = v.as_u64() else {
        return Err(bad_request("`tenant_id` must be an unsigned integer"));
    };
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn resolve_tenant(
    auth: AuthIdentity,
    req: &HttpRequest,
    body_tid: Option<TenantId>,
) -> Result<TenantId, HttpResponse> {
    let query_tid = parse_query_tenant_id(req)?;
    if let (Some(b), Some(q)) = (body_tid, query_tid)
        && b != q
    {
        return Err(bad_request(
            "conflicting `tenant_id` in query string and request body",
        ));
    }
    let requested = body_tid.or(query_tid);
    match auth {
        AuthIdentity::Tenant(tid) => {
            if let Some(req_tid) = requested
                && req_tid != tid
            {
                return Err(cross_tenant_forbidden());
            }
            Ok(tid)
        }
        AuthIdentity::Admin => Ok(requested.unwrap_or(DEFAULT_TENANT_ID)),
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

fn parse_optional_json_body_object(req: &HttpRequest) -> Result<JsonObject, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Ok(JsonObject::new());
    }
    let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| "request body must be a JSON object".to_owned())
}

fn parse_steps_array(val: Option<&JsonValue>) -> Result<Vec<String>, HttpResponse> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    let Some(arr) = v.as_array() else {
        return Err(bad_request(
            "`steps` must be a JSON array of step key strings",
        ));
    };
    if arr.len() > MAX_STEPS_PER_RUN {
        return Err(bad_request(&format!(
            "`steps` exceeds maximum of {MAX_STEPS_PER_RUN} entries"
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(bad_request("every entry in `steps` must be a string"));
        };
        if let Err(err) = validate_step_key(s) {
            return Err(workflow_error_response(err));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

fn workflow_def_to_json(def: &WorkflowDefinition) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("tenant_id".into(), JsonValue::from(def.tenant_id));
    obj.insert("name".into(), JsonValue::from(def.name.as_str()));
    obj.insert("generation".into(), JsonValue::from(def.generation));
    if let Some(ref desc) = def.description {
        obj.insert("description".into(), JsonValue::from(desc.as_str()));
    }
    if let Some(ref func) = def.entry_function {
        obj.insert("entry_function".into(), JsonValue::from(func.as_str()));
    }
    obj.insert(
        "steps".into(),
        JsonValue::Array(
            def.steps
                .iter()
                .map(|s| JsonValue::from(s.as_str()))
                .collect(),
        ),
    );
    obj.insert("max_retries".into(), JsonValue::from(def.max_retries));
    obj.insert("timeout_ms".into(), JsonValue::from(def.timeout_ms));
    obj.insert("enabled".into(), JsonValue::Bool(def.enabled));
    obj.insert("tier".into(), JsonValue::from(job_tier_to_str(def.tier)));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_to_str(def.runtime)),
    );
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(def.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(def.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn workflow_step_to_json(step: &WorkflowStepRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("step_key".into(), JsonValue::from(step.step_key.as_str()));
    obj.insert("attempt".into(), JsonValue::from(step.attempt));
    obj.insert("status".into(), JsonValue::from(step.status.as_str()));
    if let Some(ref d) = step.output_digest {
        obj.insert("output_digest".into(), JsonValue::from(d.as_str()));
    }
    if let Some(ref e) = step.error {
        obj.insert("error".into(), JsonValue::from(e.as_str()));
    }
    if let Some(job_id) = step.job_id {
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
    }
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(step.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn workflow_run_to_json(run: &WorkflowRun) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("run_id".into(), JsonValue::from(run.run_id.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(run.tenant_id));
    obj.insert(
        "workflow_name".into(),
        JsonValue::from(run.workflow_name.as_str()),
    );
    obj.insert(
        "workflow_generation".into(),
        JsonValue::from(run.workflow_generation),
    );
    obj.insert("status".into(), JsonValue::from(run.status.as_str()));
    if let Some(ref key) = run.idempotency_key {
        obj.insert("idempotency_key".into(), JsonValue::from(key.as_str()));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(run.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(run.updated_at_unix_ms),
    );
    if let Some(ts) = run.completed_at_unix_ms {
        obj.insert("completed_at_unix_ms".into(), JsonValue::from(ts));
    }
    if let Some(job_id) = run.runner_job_id {
        obj.insert("runner_job_id".into(), JsonValue::from(job_id.to_string()));
        obj.insert("runner_attempt".into(), JsonValue::from(run.runner_attempt));
    }
    let steps: Vec<JsonValue> = run.steps.values().map(workflow_step_to_json).collect();
    obj.insert("steps".into(), JsonValue::Array(steps));
    JsonValue::Object(obj)
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn cross_tenant_forbidden() -> HttpResponse {
    HttpResponse::error(
        true,
        403,
        "Forbidden",
        "forbidden",
        "tenant API keys cannot specify a different tenant_id",
    )
}

fn workflow_not_found(name: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        &format!("workflow `{name}` not found"),
    )
}

fn workflow_error_response(err: WorkflowError) -> HttpResponse {
    match err {
        WorkflowError::InvalidInput(msg) => bad_request(&msg),
        WorkflowError::NotFound(msg) => {
            HttpResponse::error(true, 404, "Not Found", "not_found", &msg)
        }
        WorkflowError::AlreadyExists(msg) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &msg)
        }
        WorkflowError::Conflict { code, message } => {
            HttpResponse::error(true, 409, "Conflict", code, &message)
        }
        WorkflowError::QuotaExceeded(msg) => {
            HttpResponse::error(true, 429, "Too Many Requests", "quota_exceeded", &msg)
        }
    }
}

// ============================================================================
// 5. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(name: &str) -> CreateWorkflowInput {
        CreateWorkflowInput {
            name: name.to_owned(),
            description: Some("sample workflow".to_owned()),
            entry_function: Some("fn-entry".to_owned()),
            steps: vec!["step-1".to_owned(), "step-2".to_owned()],
            max_retries: 3,
            timeout_ms: 60_000,
            enabled: true,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Rvisor,
        }
    }

    #[test]
    fn name_and_key_validation_bounds() {
        assert!(validate_workflow_name("a").is_ok());
        assert!(validate_workflow_name(&"a".repeat(63)).is_ok());
        assert!(validate_workflow_name("").is_err());
        assert!(validate_workflow_name(&"a".repeat(64)).is_err());
        assert!(validate_workflow_name("-leading").is_err());
        assert!(validate_workflow_name("trailing-").is_err());
        assert!(validate_workflow_name("Upper").is_err());
        assert!(validate_workflow_name("has_underscore").is_err());
        assert!(validate_workflow_name(" padded ").is_err());

        assert!(validate_step_key("step.1:init_ok-2").is_ok());
        assert!(validate_step_key("").is_err());
        assert!(validate_step_key(&"k".repeat(129)).is_err());
        assert!(validate_step_key("bad/slash").is_err());
        assert!(validate_step_key("bad space").is_err());

        assert!(validate_idempotency_key("idem-key-123").is_ok());
        assert!(validate_idempotency_key("").is_err());
        assert!(validate_idempotency_key(&"i".repeat(129)).is_err());
        assert!(validate_idempotency_key("has space").is_err());

        assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN)).is_ok());
        assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN + 1)).is_err());
        assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN)).is_ok());
        assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN + 1)).is_err());

        assert!(validate_output_digest(&"a".repeat(64)).is_ok());
        assert!(validate_output_digest(&"A".repeat(64)).is_ok());
        assert!(validate_output_digest(&"a".repeat(63)).is_err());
        assert!(validate_output_digest(&"g".repeat(64)).is_err());
    }

    #[test]
    fn tier_and_runtime_round_trip_refuses_vivid_workflows() {
        for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
            let s = job_tier_to_str(tier);
            assert_eq!(parse_workflow_tier(s).unwrap(), tier);
        }
        assert!(parse_workflow_tier("invalid").is_err());
        assert!(parse_workflow_tier(&"x".repeat(MAX_SMALL_TOKEN_LEN + 1)).is_err());

        for rt in [JobRuntime::Rvisor, JobRuntime::Bare] {
            let s = job_runtime_to_str(rt);
            assert_eq!(parse_workflow_runtime(s).unwrap(), rt);
        }
        assert!(parse_workflow_runtime("vm").is_err());
        let refusal = parse_workflow_runtime("vivid").unwrap_err();
        assert!(refusal.contains("`vivid` runs sandboxes only"), "{refusal}");
    }

    #[test]
    fn workflow_store_refuses_vivid_on_create_and_patch() {
        let store = WorkflowStore::new();
        let mut input = sample_input("example");
        input.runtime = JobRuntime::Vivid;
        let refusal = store.create_workflow(1, input, 1).unwrap_err();
        assert!(
            matches!(refusal, WorkflowError::InvalidInput(msg) if msg.contains("`vivid` runs sandboxes only"))
        );
        let original = store
            .create_workflow(1, sample_input("example"), 2)
            .unwrap();
        let patch = PatchWorkflowInput {
            enabled: Some(false),
            runtime: Some(JobRuntime::Vivid),
            ..Default::default()
        };
        let refusal = store.patch_workflow(1, "example", patch, 3).unwrap_err();
        assert!(
            matches!(refusal, WorkflowError::InvalidInput(msg) if msg.contains("`vivid` runs sandboxes only"))
        );
        assert_eq!(store.get_workflow(1, "example"), Some(original));
    }

    #[test]
    fn store_step_monotonicity_idempotency_and_terminal_guard() {
        let store = WorkflowStore::new();
        store
            .create_workflow(10, sample_input("etl"), 1_000)
            .expect("create");

        let (run, created) = store
            .start_run(10, "etl", Some("req-1".to_owned()), 1_001)
            .expect("start");
        assert!(created);
        let (replay, created_again) = store
            .start_run(10, "etl", Some("req-1".to_owned()), 1_002)
            .expect("replay");
        assert!(!created_again);
        assert_eq!(run.run_id, replay.run_id);

        let digest = "ab".repeat(32);

        // Pending -> Running -> Succeeded on attempt 1
        store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "fetch",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Pending,
                    output_digest: None,
                    error: None,
                    attempt: Some(1),
                    complete_run: None,
                    job_id: None,
                },
                1_010,
            )
            .expect("pending");

        store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "fetch",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Running,
                    output_digest: None,
                    error: None,
                    attempt: Some(1),
                    complete_run: None,
                    job_id: None,
                },
                1_011,
            )
            .expect("running");

        let (run_after_succeed, step) = store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "fetch",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Succeeded,
                    output_digest: Some(digest.to_ascii_uppercase()),
                    error: None,
                    attempt: Some(1),
                    complete_run: None,
                    job_id: None,
                },
                1_012,
            )
            .expect("succeeded");
        assert_eq!(step.output_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(run_after_succeed.updated_at_unix_ms, 1_012);

        // Exact idempotent replay succeeds without bumping run.updated_at_unix_ms.
        let (run_after_replay, replay_step) = store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "fetch",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Succeeded,
                    output_digest: Some(digest.clone()),
                    error: None,
                    attempt: Some(1),
                    complete_run: None,
                    job_id: None,
                },
                1_013,
            )
            .expect("idempotent replay");
        assert_eq!(replay_step, step);
        assert_eq!(run_after_replay.updated_at_unix_ms, 1_012);

        // Conflicting digest on same attempt rejected with Conflict.
        let conflict = store.record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: Some("cd".repeat(32)),
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_014,
        );
        assert!(matches!(conflict, Err(WorkflowError::Conflict { .. })));

        // Higher attempt succeeds, then lower attempt is rejected as stale.
        store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "fetch",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Failed,
                    output_digest: None,
                    error: Some("transient".to_owned()),
                    attempt: Some(2),
                    complete_run: None,
                    job_id: None,
                },
                1_015,
            )
            .expect("attempt 2");

        let stale = store.record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: None,
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_016,
        );
        assert!(matches!(
            stale,
            Err(WorkflowError::Conflict {
                code: "stale_step_attempt",
                ..
            })
        ));

        // Complete the run via complete_run, then verify further step mutation is refused.
        let (done_run, _) = store
            .record_step(
                10,
                "etl",
                &run.run_id,
                "load",
                StepCheckpointInput {
                    status: WorkflowStepStatus::Succeeded,
                    output_digest: Some(digest),
                    error: None,
                    attempt: Some(1),
                    complete_run: Some(WorkflowRunStatus::Succeeded),
                    job_id: None,
                },
                1_020,
            )
            .expect("complete run");
        assert_eq!(done_run.status, WorkflowRunStatus::Succeeded);
        assert_eq!(done_run.completed_at_unix_ms, Some(1_020));

        let after_done = store.record_step(
            10,
            "etl",
            &run.run_id,
            "extra",
            StepCheckpointInput {
                status: WorkflowStepStatus::Pending,
                output_digest: None,
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_021,
        );
        assert!(matches!(
            after_done,
            Err(WorkflowError::Conflict {
                code: "run_terminal",
                ..
            })
        ));
    }

    #[test]
    fn runs_and_steps_carry_the_jobs_that_drove_them() {
        let store = WorkflowStore::new();
        store
            .create_workflow(10, sample_input("etl"), 1_000)
            .expect("create");
        let (run, _) = store.start_run(10, "etl", None, 1_001).expect("start");
        assert_eq!((run.runner_job_id, run.runner_attempt), (None, 0));
        let run_id = run.run_id.as_str();
        let (a, b) = (JobId::new(0, 7), JobId::new(0, 9));
        let conflict = |res: Result<WorkflowRun, WorkflowError>| match res {
            Err(WorkflowError::Conflict { code, .. }) => code,
            other => panic!("expected a conflict, got {other:?}"),
        };

        // A first claim, its repeat, and a second job at the same attempt.
        let claimed = store.claim_runner(10, "etl", run_id, a, 1, 1_002).unwrap();
        assert_eq!(
            (
                claimed.runner_job_id,
                claimed.runner_attempt,
                claimed.updated_at_unix_ms
            ),
            (Some(a), 1, 1_002)
        );
        assert_eq!(
            store.claim_runner(10, "etl", run_id, a, 1, 1_003).unwrap(),
            claimed
        );
        assert_eq!(
            conflict(store.claim_runner(10, "etl", run_id, b, 1, 1_003)),
            "runner_conflict"
        );
        assert!(matches!(
            store.claim_runner(10, "etl", run_id, b, 0, 1_003),
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            store.claim_runner(10, "etl", "run-missing", b, 1, 1_003),
            Err(WorkflowError::NotFound(_))
        ));

        // A takeover, after which the first runner's claim is stale.
        let taken = store.claim_runner(10, "etl", run_id, b, 2, 1_004).unwrap();
        assert_eq!((taken.runner_job_id, taken.runner_attempt), (Some(b), 2));
        assert_eq!(
            conflict(store.claim_runner(10, "etl", run_id, a, 1, 1_005)),
            "stale_runner_attempt"
        );

        let record = |status, attempt, job_id, complete_run| {
            store
                .record_step(
                    10,
                    "etl",
                    run_id,
                    "fetch",
                    StepCheckpointInput {
                        status,
                        output_digest: None,
                        error: None,
                        attempt: Some(attempt),
                        complete_run,
                        job_id,
                    },
                    1_010,
                )
                .map(|(run, step)| (run, step.job_id))
        };
        use WorkflowStepStatus::{Running, Succeeded};
        // The job that starts an attempt is recorded; a later write without one keeps it.
        assert_eq!(record(Running, 1, Some(a), None).unwrap().1, Some(a));
        assert_eq!(record(Succeeded, 1, None, None).unwrap().1, Some(a));
        // The first commit wins: the same result from another job replays and changes nothing.
        assert_eq!(record(Succeeded, 1, Some(b), None).unwrap().1, Some(a));
        // A new attempt belongs to whoever made it, or to nobody named.
        assert_eq!(record(Running, 2, Some(b), None).unwrap().1, Some(b));
        assert_eq!(record(Running, 3, None, None).unwrap().1, None);

        let (done, _) = record(Succeeded, 3, Some(b), Some(WorkflowRunStatus::Succeeded)).unwrap();
        assert_eq!(done.steps["fetch"].job_id, Some(b));
        assert_eq!((done.runner_job_id, done.runner_attempt), (Some(b), 2));
        assert_eq!(
            conflict(store.claim_runner(10, "etl", run_id, b, 3, 1_020)),
            "run_terminal"
        );
    }

    #[test]
    fn store_enforces_quotas() {
        let store = WorkflowStore::new();
        for i in 0..MAX_WORKFLOWS_PER_TENANT {
            store
                .create_workflow(1, sample_input(&format!("wf-{i}")), 100)
                .expect("within workflow quota");
        }
        let over_wf = store.create_workflow(1, sample_input("wf-overflow"), 100);
        assert!(matches!(over_wf, Err(WorkflowError::QuotaExceeded(_))));

        // Tenant 2 has its own independent quota.
        store
            .create_workflow(2, sample_input("wf-0"), 100)
            .expect("tenant 2 quota independent");

        for _ in 0..MAX_RUNS_PER_WORKFLOW {
            store
                .start_run(2, "wf-0", None, 100)
                .expect("within run quota");
        }
        let over_run = store.start_run(2, "wf-0", None, 100);
        assert!(matches!(over_run, Err(WorkflowError::QuotaExceeded(_))));

        let (run, _) = store.start_run(1, "wf-0", None, 100).expect("run");
        for i in 0..MAX_STEPS_PER_RUN {
            store
                .record_step(
                    1,
                    "wf-0",
                    &run.run_id,
                    &format!("step-{i}"),
                    StepCheckpointInput {
                        status: WorkflowStepStatus::Succeeded,
                        output_digest: None,
                        error: None,
                        attempt: Some(1),
                        complete_run: None,
                        job_id: None,
                    },
                    100,
                )
                .expect("within step quota");
        }
        let over_step = store.record_step(
            1,
            "wf-0",
            &run.run_id,
            "step-overflow",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: None,
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            100,
        );
        assert!(matches!(over_step, Err(WorkflowError::QuotaExceeded(_))));
    }

    #[test]
    fn store_generations_isolate_idempotency_quota_and_bound_history() {
        let store = WorkflowStore::new();
        let def1 = store
            .create_workflow(1, sample_input("recreated"), 100)
            .expect("create gen 1");
        let (r1, created1) = store
            .start_run(1, "recreated", Some("same-idem".to_owned()), 101)
            .expect("start gen 1");
        assert!(created1);
        assert_eq!(r1.workflow_generation, def1.generation);

        let cancelled = store
            .delete_workflow(1, "recreated", 102)
            .expect("delete gen 1");
        assert_eq!(cancelled, 1);

        // Deleted workflow still lists historical runs while no active definition exists.
        let hist = store.list_runs(1, "recreated").expect("historical list");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].run_id, r1.run_id);
        assert_eq!(hist[0].status, WorkflowRunStatus::Cancelled);

        // Recreate with same name -> new generation, zero leakage, fresh idempotency key.
        let def2 = store
            .create_workflow(1, sample_input("recreated"), 103)
            .expect("create gen 2");
        assert!(def2.generation > def1.generation);
        assert!(store.list_runs(1, "recreated").unwrap().is_empty());

        let (r2, created2) = store
            .start_run(1, "recreated", Some("same-idem".to_owned()), 104)
            .expect("start gen 2");
        assert!(created2);
        assert_ne!(r2.run_id, r1.run_id);
        assert_eq!(r2.workflow_generation, def2.generation);
        assert_eq!(r2.status, WorkflowRunStatus::Running);

        // Old run remains queryable individually by run_id.
        let old = store
            .get_run(1, "recreated", &r1.run_id)
            .expect("get old run");
        assert_eq!(old.status, WorkflowRunStatus::Cancelled);

        // Repeated delete+recreate with full run batches bounds historical archive cleanly.
        for cycle in 0..6 {
            let base = 200 + cycle * 10_000;
            if cycle > 0 {
                store
                    .create_workflow(1, sample_input("recreated"), base)
                    .expect("recreate");
            }
            let existing = store.list_runs(1, "recreated").unwrap().len();
            for i in existing..MAX_RUNS_PER_WORKFLOW {
                store
                    .start_run(1, "recreated", None, base + i as u64 + 1)
                    .expect("within active generation quota");
            }
            assert!(matches!(
                store.start_run(1, "recreated", None, base + 5_000),
                Err(WorkflowError::QuotaExceeded(_))
            ));
            store
                .delete_workflow(1, "recreated", base + 6_000)
                .expect("delete");
        }
        let retained = store.list_runs(1, "recreated").expect("retained history");
        assert_eq!(retained.len(), MAX_HISTORICAL_RUNS_PER_WORKFLOW);
    }
}
