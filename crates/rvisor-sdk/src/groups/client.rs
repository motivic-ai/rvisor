//! HTTP client methods for `/v1/job-groups` (`#2901`).

use crate::client::{Client, ensure_success};
use crate::error::Result;
use crate::groups::types::{
    CreateJobGroupRequest, DeleteJobGroupResponse, JobGroupInfo, JobGroupListResponse,
    validate_group_id,
};
use crate::json::parse_json;
use crate::types::{encode_hex, generate_request_id, validate_path_segment};

impl Client {
    /// `POST /v1/job-groups` — create a `JobGroup` (honors `Idempotency-Key` header).
    pub fn create_job_group(&self, req: &CreateJobGroupRequest) -> Result<JobGroupInfo> {
        req.validate()?;
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value()?.to_json_string();
        let path = "/v1/job-groups";
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        JobGroupInfo::from_json_value(&val)
    }

    /// `GET /v1/job-groups/<group_id>` — inspect one `JobGroup` and its members.
    pub fn get_job_group(&self, group_id: &str) -> Result<JobGroupInfo> {
        let valid_id = validate_group_id(group_id)?;
        let path = format!("/v1/job-groups/{valid_id}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        JobGroupInfo::from_json_value(&val)
    }

    /// `GET /v1/job-groups[?limit=...&cursor=...]` — list `JobGroup` records.
    pub fn list_job_groups(
        &self,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<JobGroupListResponse> {
        let mut params = Vec::new();
        if let Some(n) = limit {
            params.push(format!("limit={n}"));
        }
        if let Some(c) = cursor {
            let valid_cursor = validate_path_segment(c, "cursor")?;
            params.push(format!("cursor={valid_cursor}"));
        }
        let path = if params.is_empty() {
            "/v1/job-groups".to_owned()
        } else {
            format!("/v1/job-groups?{}", params.join("&"))
        };
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        JobGroupListResponse::from_json_value(&val)
    }

    /// `DELETE /v1/job-groups/<group_id>` — delete a `JobGroup`.
    pub fn delete_job_group(&self, group_id: &str) -> Result<DeleteJobGroupResponse> {
        let valid_id = validate_group_id(group_id)?;
        let path = format!("/v1/job-groups/{valid_id}");
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteJobGroupResponse::from_json_value(&val)
    }
}
