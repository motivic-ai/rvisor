use crate::http::HttpResponse;
use crate::json::{JsonObject, JsonValue};

use super::model::{WorkflowDefinition, WorkflowError, WorkflowRun, WorkflowStepRecord};
use super::validate::{job_runtime_to_str, job_tier_to_str};

pub(super) fn workflow_def_to_json(def: &WorkflowDefinition) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("id".into(), JsonValue::from(def.id.as_str()));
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

pub(super) fn workflow_step_to_public_json(step: &WorkflowStepRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("step_key".into(), JsonValue::from(step.step_key.as_str()));
    obj.insert("status".into(), JsonValue::from(step.status.as_str()));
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

#[allow(dead_code)]
pub(super) fn workflow_step_to_internal_json(step: &WorkflowStepRecord) -> JsonValue {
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

pub(super) fn workflow_run_to_json(run: &WorkflowRun) -> JsonValue {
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
    }
    let steps: Vec<JsonValue> = run
        .steps
        .values()
        .map(workflow_step_to_public_json)
        .collect();
    obj.insert("steps".into(), JsonValue::Array(steps));
    JsonValue::Object(obj)
}

#[allow(dead_code)]
pub(super) fn workflow_run_to_internal_json(run: &WorkflowRun) -> JsonValue {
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
    let steps: Vec<JsonValue> = run
        .steps
        .values()
        .map(workflow_step_to_internal_json)
        .collect();
    obj.insert("steps".into(), JsonValue::Array(steps));
    JsonValue::Object(obj)
}

pub(super) fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

pub(super) fn workflow_not_found(name: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        &format!("workflow `{name}` not found"),
    )
}

pub(super) fn workflow_error_response(err: WorkflowError) -> HttpResponse {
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
