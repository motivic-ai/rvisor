use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use rvisor_protocol::{JobId, JobRuntime, ProjectId};

use super::model::{
    CreateWorkflowInput, MAX_HISTORICAL_RUNS_PER_WORKFLOW, MAX_RUNS_PER_WORKFLOW,
    MAX_STEPS_PER_RUN, MAX_WORKFLOWS_PER_TENANT, PatchWorkflowInput, StepCheckpointInput,
    WorkflowDefinition, WorkflowError, WorkflowRun, WorkflowRunStatus, WorkflowStepRecord,
};
use super::validate::{
    validate_description, validate_entry_function, validate_idempotency_key,
    validate_output_digest, validate_retries_and_timeout, validate_run_id, validate_step_error,
    validate_step_key, validate_steps_spec, validate_workflow_name,
};

#[derive(Debug, Default)]
struct WorkflowStoreInner {
    /// Workflow definitions keyed by `(tenant_id, name)`.
    definitions: BTreeMap<(ProjectId, String), WorkflowDefinition>,
    /// Number of definitions per tenant for O(1) quota checks.
    tenant_workflow_counts: HashMap<ProjectId, usize>,
    /// Runs keyed by `(tenant_id, workflow_name)` -> `BTreeMap<run_id, WorkflowRun>`.
    runs: BTreeMap<(ProjectId, String), BTreeMap<String, WorkflowRun>>,
    /// Idempotency lookup `(tenant_id, workflow_name, workflow_generation, idempotency_key) -> run_id`.
    idempotency_index: HashMap<(ProjectId, String, u64, String), String>,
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
        tenant_id: ProjectId,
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
        let id =
            rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_WF, generation);
        let def = WorkflowDefinition {
            id,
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
    pub fn list_workflows(&self, tenant_filter: Option<ProjectId>) -> Vec<WorkflowDefinition> {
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
    pub fn get_workflow(&self, tenant_id: ProjectId, name: &str) -> Option<WorkflowDefinition> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .definitions
            .get(&(tenant_id, name.to_owned()))
            .cloned()
    }

    /// Update mutable fields on a workflow definition strictly scoped to `(tenant_id, name)`.
    pub fn patch_workflow(
        &self,
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
        name: &str,
        now_ms: u64,
    ) -> Result<usize, WorkflowError> {
        self.delete_workflow_returning_id(tenant_id, name, now_ms)
            .map(|(_, cancelled)| cancelled)
    }

    pub(super) fn delete_workflow_returning_id(
        &self,
        tenant_id: ProjectId,
        name: &str,
        now_ms: u64,
    ) -> Result<(String, usize), WorkflowError> {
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
        Ok((removed_def.id, cancelled))
    }

    /// Start a new workflow run (or return the existing run when `idempotency_key` matches).
    ///
    /// Returns `(WorkflowRun, created: bool)` where `created` is `false` on an idempotent replay.
    pub fn start_run(
        &self,
        tenant_id: ProjectId,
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
        let run_id = rvisor_common::id::format_opaque_id_u64(
            rvisor_common::id::ID_PREFIX_WF_RUN,
            guard.next_run_seq,
        );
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
