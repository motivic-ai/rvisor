//! `/v1/workflows` CRUD, durable step-state run tracking, and `/v1/internal/workflows`
//! admin discovery.

mod handlers;
mod json_codec;
mod model;
mod store;
mod validate;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub(crate) use handlers::{
    dispatch_internal_workflows, dispatch_workflow_runner_internal, dispatch_workflows,
};
pub use model::{
    CreateWorkflowInput, DEFAULT_WORKFLOW_MAX_RETRIES, DEFAULT_WORKFLOW_TIMEOUT_MS,
    MAX_DESCRIPTION_LEN, MAX_ENTRY_FUNCTION_LEN, MAX_HISTORICAL_RUNS_PER_WORKFLOW,
    MAX_IDEMPOTENCY_KEY_LEN, MAX_RUN_ID_LEN, MAX_RUNS_PER_WORKFLOW, MAX_STEP_ERROR_LEN,
    MAX_STEP_KEY_LEN, MAX_STEPS_PER_RUN, MAX_WORKFLOW_NAME_LEN, MAX_WORKFLOW_RETRIES,
    MAX_WORKFLOW_TIMEOUT_MS, MAX_WORKFLOWS_PER_TENANT, PatchWorkflowInput, StepCheckpointInput,
    WorkflowDefinition, WorkflowError, WorkflowRun, WorkflowRunStatus, WorkflowStepRecord,
    WorkflowStepStatus,
};
pub use store::WorkflowStore;
