use rvisor_protocol::{JobRuntime, JobTier};

use super::model::{
    MAX_DESCRIPTION_LEN, MAX_ENTRY_FUNCTION_LEN, MAX_IDEMPOTENCY_KEY_LEN, MAX_RUN_ID_LEN,
    MAX_SMALL_TOKEN_LEN, MAX_STEP_ERROR_LEN, MAX_STEP_KEY_LEN, MAX_STEPS_PER_RUN,
    MAX_WORKFLOW_NAME_LEN, MAX_WORKFLOW_RETRIES, MAX_WORKFLOW_TIMEOUT_MS, OUTPUT_DIGEST_HEX_LEN,
    WorkflowError, WorkflowRunStatus,
};

pub(super) fn validate_workflow_name(raw: &str) -> Result<(), WorkflowError> {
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

pub(super) fn validate_step_key(raw: &str) -> Result<(), WorkflowError> {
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

pub(super) fn validate_run_id(raw: &str) -> Result<(), WorkflowError> {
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

pub(super) fn validate_idempotency_key(raw: &str) -> Result<(), WorkflowError> {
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

pub(super) fn validate_entry_function(raw: &str) -> Result<(), WorkflowError> {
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

pub(super) fn validate_description(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() > MAX_DESCRIPTION_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`description` exceeds {MAX_DESCRIPTION_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

pub(super) fn validate_step_error(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() > MAX_STEP_ERROR_LEN {
        return Err(WorkflowError::InvalidInput(format!(
            "`error` exceeds {MAX_STEP_ERROR_LEN} bytes (got {})",
            raw.len()
        )));
    }
    Ok(())
}

pub(super) fn validate_steps_spec(steps: &[String]) -> Result<(), WorkflowError> {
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

pub(super) fn validate_output_digest(raw: &str) -> Result<(), WorkflowError> {
    if raw.len() != OUTPUT_DIGEST_HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(WorkflowError::InvalidInput(format!(
            "`output_digest` must be {OUTPUT_DIGEST_HEX_LEN} hex characters"
        )));
    }
    Ok(())
}

pub(super) fn validate_retries_and_timeout(
    max_retries: u32,
    timeout_ms: u64,
) -> Result<(), WorkflowError> {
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

pub(super) fn parse_workflow_tier(raw: &str) -> Result<JobTier, String> {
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

pub(super) const fn job_tier_to_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

pub(super) fn parse_workflow_runtime(raw: &str) -> Result<JobRuntime, String> {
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

pub(super) const fn job_runtime_to_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

pub(super) fn parse_complete_run(raw: &str) -> Result<WorkflowRunStatus, String> {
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
