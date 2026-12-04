use crate::client::{AdminClient, Client, append_tenant_query, ensure_success};
use crate::error::Result;
use crate::json::parse_json;
use crate::workflows::{
    ClaimWorkflowRunnerRequest, CreateWorkflowRequest, DeleteWorkflowResponse,
    PatchWorkflowRequest, RecordWorkflowStepRequest, StartWorkflowRunRequest, WorkflowDefinition,
    WorkflowListResponse, WorkflowRun, WorkflowRunListResponse, WorkflowStepCheckpointResponse,
    validate_run_id, validate_step_key, validate_workflow_name,
};

impl Client {
    /// `POST /v1/workflows` — create a workflow definition.
    pub fn create_workflow(&self, req: &CreateWorkflowRequest) -> Result<WorkflowDefinition> {
        let path = "/v1/workflows";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowDefinition::from_json_value(&val)
    }

    /// `GET /v1/workflows[?tenant_id=<id>]` — list workflow definitions.
    pub fn list_workflows(&self, tenant_id: Option<u64>) -> Result<WorkflowListResponse> {
        let path = append_tenant_query("/v1/workflows".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowListResponse::from_json_value(&val)
    }

    /// `GET /v1/workflows/<name>[?tenant_id=<id>]` — fetch a workflow definition.
    pub fn get_workflow(&self, name: &str, tenant_id: Option<u64>) -> Result<WorkflowDefinition> {
        validate_workflow_name(name)?;
        let path = append_tenant_query(format!("/v1/workflows/{name}"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowDefinition::from_json_value(&val)
    }

    /// `PATCH /v1/workflows/<name>[?tenant_id=<id>]` — update mutable fields on a workflow
    /// definition (with omitted vs JSON `null` clearing semantics on `description` and
    /// `entry_function`).
    pub fn patch_workflow(
        &self,
        name: &str,
        req: &PatchWorkflowRequest,
    ) -> Result<WorkflowDefinition> {
        validate_workflow_name(name)?;
        let payload = req.to_json_value()?.to_json_string();
        let path = append_tenant_query(format!("/v1/workflows/{name}"), req.tenant_id)?;
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PATCH", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowDefinition::from_json_value(&val)
    }

    /// `DELETE /v1/workflows/<name>[?tenant_id=<id>]` — delete a workflow definition, cancelling
    /// any currently running runs while leaving historical runs queryable.
    pub fn delete_workflow(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<DeleteWorkflowResponse> {
        validate_workflow_name(name)?;
        let path = append_tenant_query(format!("/v1/workflows/{name}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteWorkflowResponse::from_json_value(&val)
    }

    /// `POST /v1/workflows/<name>/runs[?tenant_id=<id>]` — start a new workflow run (or
    /// idempotently return the existing run when `idempotency_key` matches).
    pub fn start_workflow_run(
        &self,
        name: &str,
        req: &StartWorkflowRunRequest,
    ) -> Result<WorkflowRun> {
        validate_workflow_name(name)?;
        let payload = req.to_json_value()?.to_json_string();
        let path = append_tenant_query(format!("/v1/workflows/{name}/runs"), req.tenant_id)?;
        let mut headers = vec![("Content-Type", "application/json")];
        if let Some(ref idem) = req.idempotency_key {
            headers.push(("Idempotency-Key", idem.as_str()));
        }
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowRun::from_json_value(&val)
    }

    /// `GET /v1/workflows/<name>/runs[?tenant_id=<id>]` — list runs for a workflow.
    pub fn list_workflow_runs(
        &self,
        name: &str,
        tenant_id: Option<u64>,
    ) -> Result<WorkflowRunListResponse> {
        validate_workflow_name(name)?;
        let path = append_tenant_query(format!("/v1/workflows/{name}/runs"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowRunListResponse::from_json_value(&val)
    }

    /// `GET /v1/workflows/<name>/runs/<run_id>[?tenant_id=<id>]` — fetch a single workflow run
    /// including its durable step journal.
    pub fn get_workflow_run(
        &self,
        name: &str,
        run_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<WorkflowRun> {
        validate_workflow_name(name)?;
        validate_run_id(run_id)?;
        let path = append_tenant_query(format!("/v1/workflows/{name}/runs/{run_id}"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowRun::from_json_value(&val)
    }

    /// `POST /v1/workflows/<name>/runs/<run_id>/cancel[?tenant_id=<id>]` — idempotently cancel
    /// a running workflow run.
    pub fn cancel_workflow_run(
        &self,
        name: &str,
        run_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<WorkflowRun> {
        validate_workflow_name(name)?;
        validate_run_id(run_id)?;
        let path = append_tenant_query(
            format!("/v1/workflows/{name}/runs/{run_id}/cancel"),
            tenant_id,
        )?;
        let resp = self.http()?.request("POST", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowRun::from_json_value(&val)
    }
}

impl AdminClient {
    /// `POST /internal/v1/workflows/<name>/runs/<run_id>/runner[?tenant_id=<id>]` — claim runner
    /// ownership for a workflow run at the given attempt (internal listener).
    pub fn claim_workflow_runner(
        &self,
        name: &str,
        run_id: &str,
        req: &ClaimWorkflowRunnerRequest,
    ) -> Result<WorkflowRun> {
        validate_workflow_name(name)?;
        validate_run_id(run_id)?;
        let payload = req.to_json_value()?.to_json_string();
        let path = append_tenant_query(
            format!("/internal/v1/workflows/{name}/runs/{run_id}/runner"),
            req.tenant_id,
        )?;
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowRun::from_json_value(&val)
    }

    /// `POST /internal/v1/workflows/<name>/runs/<run_id>/steps/<step_key>[?tenant_id=<id>]` — record
    /// or advance a durable step checkpoint on a running workflow (internal listener).
    pub fn record_workflow_step(
        &self,
        name: &str,
        run_id: &str,
        step_key: &str,
        req: &RecordWorkflowStepRequest,
    ) -> Result<WorkflowStepCheckpointResponse> {
        validate_workflow_name(name)?;
        validate_run_id(run_id)?;
        validate_step_key(step_key)?;
        let payload = req.to_json_value()?.to_json_string();
        let path = append_tenant_query(
            format!("/internal/v1/workflows/{name}/runs/{run_id}/steps/{step_key}"),
            req.tenant_id,
        )?;
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowStepCheckpointResponse::from_json_value(&val)
    }
}
