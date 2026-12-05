use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_rpc::edge::{
    self, GetSandboxRequest, ListSandboxesRequest, METHOD_CREATE_SANDBOX, METHOD_GET_SANDBOX,
    METHOD_LIST_SANDBOXES, METHOD_SNAPSHOT_SANDBOX, METHOD_TERMINATE_SANDBOX, SandboxRecord,
    TerminateSandboxRequest,
};

use crate::client::errors::ensure_exec_success;
use crate::client::{Client, append_tenant_query, ensure_success};
use crate::console::{AttachOptions, CONSOLE_PROTOCOL, ConsoleSession, SandboxOutput};
use crate::error::{Error, Result};
use crate::exec_handle::{ExecHandle, ExecStartRequest};
use crate::fs::SandboxFs;
use crate::http::HttpResponse;
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::rpc::{
    info_from_create, info_from_record, proto_error, terminate_outcome, to_rpc_preemption,
    to_rpc_snapshot_mode, to_rpc_tier,
};
use crate::tunnels::{TunnelAuth, TunnelInfo, TunnelList};
use crate::types::{
    CreateSandboxRequest, DeleteResponse, ExecRequest, ExecResult, ForkRequest, ListSandboxesQuery,
    ResumeSandboxRequest, SandboxInfo, SandboxListResponse, Snapshot, SnapshotRequest,
    TerminateOutcome, TerminateResponse, WaitOptions, encode_hex, generate_request_id,
    validate_snapshot_id,
};

const DEFAULT_TERMINATE_GRACE_MS: u32 = 5_000;
const EXEC_READ_TIMEOUT_MARGIN: Duration = Duration::from_secs(40);
const EXEC_SNAPSHOT_READ_TIMEOUT_MARGIN: Duration = Duration::from_secs(60);

fn exec_read_timeout(
    client_request_timeout: Duration,
    timeout_ms: Option<u64>,
    snapshot: bool,
) -> Duration {
    let mut timeout =
        Duration::from_millis(timeout_ms.unwrap_or(rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS))
            .saturating_add(EXEC_READ_TIMEOUT_MARGIN);
    if snapshot {
        timeout = timeout.saturating_add(EXEC_SNAPSHOT_READ_TIMEOUT_MARGIN);
    }
    timeout.max(client_request_timeout)
}

/// Ergonomic handle bound to a single sandbox [`JobId`].
#[derive(Clone, Copy)]
pub struct Sandbox<'a> {
    client: &'a Client,
    id: JobId,
    auto_resume: bool,
}

fn is_auto_resumable_error(err: &Error) -> bool {
    if err.status_code() != Some(409) {
        return false;
    }
    matches!(
        err.error_code(),
        Some(
            "sandbox_stopped"
                | "sandbox_paused"
                | "invalid_state"
                | "not_running"
                | "sandbox_not_ready"
        )
    )
}

fn is_paused_or_stopped(info: &SandboxInfo) -> bool {
    info.is_stopped() || info.state.eq_ignore_ascii_case("paused")
}

impl<'a> Sandbox<'a> {
    /// Construct a handle for `id` using `client`.
    pub fn new(client: &'a Client, id: JobId) -> Self {
        Self {
            client,
            id,
            auto_resume: false,
        }
    }

    /// Attach to an existing sandbox by `id`, honoring `auto_resume` (or server `info.auto_resume`)
    /// with a single-shot `POST /v1/sandboxes/<id>/resume` when the sandbox is stopped/paused.
    pub fn from_id(client: &'a Client, id: JobId, auto_resume: bool) -> Result<Self> {
        let info = client.get_sandbox(id)?;
        let effective = auto_resume || info.auto_resume.unwrap_or(false);
        if effective && is_paused_or_stopped(&info) {
            client.resume_sandbox(id, &ResumeSandboxRequest::new().with_wait(true))?;
        }
        Ok(Self {
            client,
            id,
            auto_resume: effective,
        })
    }

    /// Enable or disable transparent single-shot `auto_resume` on this handle.
    pub fn with_auto_resume(mut self, enabled: bool) -> Self {
        self.auto_resume = enabled;
        self
    }

    /// Returns whether transparent single-shot `auto_resume` is enabled on this handle.
    pub fn auto_resume(&self) -> bool {
        self.auto_resume
    }

    /// Return this sandbox's [`JobId`].
    pub fn id(&self) -> JobId {
        self.id
    }

    /// Fetch current sandbox state (`GET /v1/sandboxes/<id>`).
    pub fn info(&self) -> Result<SandboxInfo> {
        self.client.get_sandbox(self.id)
    }

    /// Ensure this sandbox is running: if stopped/paused and `auto_resume` is enabled
    /// (locally or on the server record), resumes it once via `POST /v1/sandboxes/<id>/resume`.
    pub fn ensure_running(&self) -> Result<SandboxInfo> {
        let info = self.client.get_sandbox(self.id)?;
        let should_resume = self.auto_resume || info.auto_resume.unwrap_or(false);
        if should_resume && is_paused_or_stopped(&info) {
            return self
                .client
                .resume_sandbox(self.id, &ResumeSandboxRequest::new().with_wait(true));
        }
        Ok(info)
    }

    /// Execute a command inside this sandbox (`POST /v1/sandboxes/<id>/exec`).
    ///
    /// When `auto_resume` is enabled on this handle and the server rejects the call with HTTP 409
    /// (`sandbox_stopped`, `sandbox_paused`, `invalid_state`, `not_running`, `sandbox_not_ready`),
    /// resumes the sandbox **once** (single-shot) and retries `exec` once.
    pub fn exec(&self, req: &ExecRequest) -> Result<ExecResult> {
        match self.client.exec_sandbox(self.id, req) {
            Ok(res) => Ok(res),
            Err(err) if self.auto_resume && is_auto_resumable_error(&err) => {
                self.client
                    .resume_sandbox(self.id, &ResumeSandboxRequest::new().with_wait(true))?;
                self.client.exec_sandbox(self.id, req)
            }
            Err(err) => Err(err),
        }
    }

    /// Read sandbox logs starting at byte `offset` (`GET /v1/sandboxes/<id>/logs`).
    pub fn logs(&self, offset: u64) -> Result<SandboxOutput> {
        self.client.sandbox_logs(self.id, offset)
    }

    /// Snapshot this sandbox (`POST /v1/sandboxes/<id>/snapshot`).
    pub fn snapshot(&self, req: &SnapshotRequest) -> Result<Snapshot> {
        self.client.snapshot_sandbox(self.id, req)
    }

    /// Resume this stopped sandbox (`POST /v1/sandboxes/<id>/resume`).
    pub fn resume(&self, req: &ResumeSandboxRequest) -> Result<SandboxInfo> {
        self.client.resume_sandbox(self.id, req)
    }

    /// Fork this sandbox (`POST /v1/sandboxes/<id>/fork`).
    pub fn fork(&self, req: &ForkRequest) -> Result<SandboxInfo> {
        self.client.fork_sandbox(self.id, req)
    }

    /// Wait until this sandbox reaches a terminal state.
    pub fn wait(&self, options: WaitOptions) -> Result<SandboxInfo> {
        self.client.wait_for_exit(self.id, options)
    }

    /// Terminate this sandbox (`POST /v1/sandboxes/<id>/terminate`).
    pub fn terminate(&self, grace_ms: Option<u64>) -> Result<TerminateResponse> {
        self.client.terminate_sandbox(self.id, grace_ms)
    }

    /// Delete this sandbox (`DELETE /v1/sandboxes/<id>`).
    pub fn delete(&self, grace_ms: Option<u64>) -> Result<DeleteResponse> {
        self.client.delete_sandbox(self.id, grace_ms)
    }

    /// List tunnels on this sandbox (`GET /v1/sandboxes/<id>/tunnels`).
    pub fn tunnels(&self) -> Result<TunnelList> {
        self.client.list_tunnels(self.id)
    }

    /// Expose a sandbox TCP port via a tunnel (`PUT /v1/sandboxes/<id>/tunnels/<port>`).
    pub fn expose_port(&self, port: u16, auth: TunnelAuth) -> Result<TunnelInfo> {
        self.client.create_tunnel(self.id, port, auth)
    }

    /// Access direct sandbox filesystem operations (`sb.fs()`).
    pub fn fs(&self) -> SandboxFs<'a> {
        self.client.fs(self.id)
    }

    /// Start a managed background or streaming exec (`POST /v1/sandboxes/<id>/exec/start`).
    pub fn exec_start(&self, req: &ExecStartRequest) -> Result<ExecHandle<'a>> {
        self.client.exec_start(self.id, req)
    }

    /// Attach an [`ExecHandle`] to an existing `exec_id` on this sandbox.
    pub fn exec_handle(&self, exec_id: impl Into<String>) -> Result<ExecHandle<'a>> {
        self.client.exec_handle(self.id, exec_id)
    }
}

impl Client {
    /// `POST /v1/sandboxes` (cold create) or `RVRP` `CreateSandbox`.
    ///
    /// Automatically generates a fresh 16-byte `request_id` if none was set on `req`,
    /// sending it as the `Idempotency-Key` HTTP header.
    pub fn create_sandbox(&self, req: &CreateSandboxRequest) -> Result<SandboxInfo> {
        req.validate()?;
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        if let Some(rpc) = self.rpc_opt()
            && rpc_can_create(req)
        {
            let tier = to_rpc_tier(req.tier);
            let preemption_outcome = req.preemption_outcome.unwrap_or_default();
            let body = edge::CreateSandboxRequest {
                request_id,
                spec_digest: req.spec_digest.unwrap_or_default(),
                image_digest: [0u8; 32],
                tier,
                preemption: to_rpc_preemption(preemption_outcome),
                wait: req.wait.unwrap_or(true),
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            }
            .encode();
            let raw = rpc.call(METHOD_CREATE_SANDBOX, &body, "CreateSandbox")?;
            let resp = edge::CreateSandboxResponse::decode(&raw).map_err(proto_error)?;
            return info_from_create(&resp, req.tier, preemption_outcome);
        }
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value()?.to_json_string();
        let path = "/v1/sandboxes";
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }

    /// `POST /v1/sandboxes/<job_id>/resume` — resume a stopped sandbox keeping its `job_id`.
    pub fn resume_sandbox(&self, id: JobId, req: &ResumeSandboxRequest) -> Result<SandboxInfo> {
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value()?.to_json_string();
        let path = format!("/v1/sandboxes/{id}/resume");
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }

    /// Resume a stopped sandbox from its recorded `last_snapshot_id`.
    pub fn resume_last_snapshot(&self, id: JobId) -> Result<SandboxInfo> {
        self.resume_sandbox(id, &ResumeSandboxRequest::new())
    }

    /// `POST /v1/snapshots/<snap_id>/clone` — create a new sandbox cloned from `snapshot_id`.
    pub fn clone_snapshot(&self, snapshot_id: &str) -> Result<SandboxInfo> {
        self.clone_snapshot_with(snapshot_id, &CreateSandboxRequest::new())
    }

    /// `POST /v1/snapshots/<snap_id>/clone` with create overrides (`tier`, `vcpus`, `ram_mib`, `wait`, etc.).
    pub fn clone_snapshot_with(
        &self,
        snapshot_id: &str,
        req: &CreateSandboxRequest,
    ) -> Result<SandboxInfo> {
        let snap_id = validate_snapshot_id(snapshot_id)?;
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value()?.to_json_string();
        let path = format!("/v1/snapshots/{snap_id}/clone");
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/sandboxes/<job_id>`
    pub fn get_sandbox(&self, id: JobId) -> Result<SandboxInfo> {
        if let Some(rpc) = self.rpc_opt() {
            let body = GetSandboxRequest {
                job_id: id.to_string(),
            }
            .encode();
            let raw = rpc.call(METHOD_GET_SANDBOX, &body, "GetSandbox")?;
            let rec = SandboxRecord::decode(&raw).map_err(proto_error)?;
            return info_from_record(&rec);
        }
        let path = format!("/v1/sandboxes/{id}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/sandboxes` — list sandboxes (returns `Vec<SandboxInfo>`).
    pub fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>> {
        if let Some(rpc) = self.rpc_opt() {
            let body = ListSandboxesRequest { limit: 0 }.encode();
            let raw = rpc.call(METHOD_LIST_SANDBOXES, &body, "ListSandboxes")?;
            let resp = edge::ListSandboxesResponse::decode(&raw).map_err(proto_error)?;
            return resp.sandboxes.iter().map(info_from_record).collect();
        }
        Ok(self
            .list_sandboxes_page(&ListSandboxesQuery::new())?
            .sandboxes)
    }

    /// `GET /v1/sandboxes[?state=...&limit=...&cursor=...&after=...]` — full list response
    /// including `summary` (unpaginated) or `next_cursor` / `watermark` (paginated).
    pub fn list_sandboxes_page(&self, query: &ListSandboxesQuery) -> Result<SandboxListResponse> {
        let path = query.to_path()?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        if text.is_empty() {
            return Ok(SandboxListResponse::default());
        }
        let val = parse_json(text)?;
        SandboxListResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<job_id>/terminate`
    pub fn terminate_sandbox(&self, id: JobId, grace_ms: Option<u64>) -> Result<TerminateResponse> {
        if let Some(rpc) = self.rpc_opt() {
            let body = TerminateSandboxRequest {
                job_id: id.to_string(),
                grace_ms: grace_ms.map_or(DEFAULT_TERMINATE_GRACE_MS, |ms| {
                    u32::try_from(ms).unwrap_or(u32::MAX)
                }),
            }
            .encode();
            let raw = rpc.call(METHOD_TERMINATE_SANDBOX, &body, "TerminateSandbox")?;
            let resp = edge::TerminateSandboxResponse::decode(&raw).map_err(proto_error)?;
            return Ok(TerminateResponse {
                job_id: id,
                status: terminate_outcome(resp.status)?,
            });
        }
        let path = format!("/v1/sandboxes/{id}/terminate");
        let payload = match grace_ms {
            Some(ms) => {
                let mut obj = JsonObject::new();
                obj.insert("grace_ms".into(), JsonValue::from(ms));
                JsonValue::Object(obj).to_json_string()
            }
            None => "{}".to_owned(),
        };
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        if text.is_empty() {
            return Ok(TerminateResponse {
                job_id: id,
                status: TerminateOutcome::Delivered,
            });
        }
        let val = parse_json(text)?;
        TerminateResponse::from_json_value(&val, id)
    }

    /// `DELETE /v1/sandboxes/<job_id>` — terminate and delete a sandbox.
    pub fn delete_sandbox(&self, id: JobId, grace_ms: Option<u64>) -> Result<DeleteResponse> {
        let path = format!("/v1/sandboxes/{id}");
        let payload = grace_ms.map(|ms| {
            let mut obj = JsonObject::new();
            obj.insert("grace_ms".into(), JsonValue::from(ms));
            JsonValue::Object(obj).to_json_string()
        });
        let headers: &[(&str, &str)] = if payload.is_some() {
            &[("Content-Type", "application/json")]
        } else {
            &[]
        };
        let resp = self.http()?.request(
            "DELETE",
            &path,
            headers,
            payload.as_deref().map(str::as_bytes),
        )?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteResponse::from_json_value(&val)
    }

    /// `GET /v1/sandboxes/<job_id>/attach`, upgraded to `rvisor-console/1`.
    pub fn attach_console(&self, id: JobId, options: &AttachOptions) -> Result<ConsoleSession> {
        let path = format!(
            "/v1/sandboxes/{id}/attach?offset={}&kill_on_close={}",
            options.offset,
            u8::from(options.kill_on_close)
        );
        match self.http()?.upgrade(&path, CONSOLE_PROTOCOL)? {
            Ok(reader) => ConsoleSession::new(reader, options.heartbeat_timeout),
            Err(resp) => {
                ensure_success(&path, &resp, &[])?;
                Err(Error::Protocol(format!(
                    "HTTP {} instead of switching protocols",
                    resp.status
                )))
            }
        }
    }

    /// `GET /v1/sandboxes/<job_id>/logs?offset=<n>`: what the sandbox wrote, from `offset`.
    pub fn sandbox_logs(&self, id: JobId, offset: u64) -> Result<SandboxOutput> {
        let path = format!("/v1/sandboxes/{id}/logs?offset={offset}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let header_u64 = |name: &str| resp.header(name).and_then(|v| v.trim().parse::<u64>().ok());
        let offset = header_u64("x-rvisor-output-offset").unwrap_or(offset);
        let next = header_u64("x-rvisor-output-next").unwrap_or(offset + resp.body.len() as u64);
        Ok(SandboxOutput {
            offset,
            next,
            data: resp.body,
        })
    }

    /// Poll `GET /v1/sandboxes/<id>` until the sandbox reports a terminal state
    /// (`exited`, `failed`, `missing`), enters `region_blackout` (unless
    /// `options.wait_through_blackout` is `true`), or `options.timeout` expires.
    pub fn wait_for_exit(&self, id: JobId, options: WaitOptions) -> Result<SandboxInfo> {
        let deadline = options.timeout.map(|d| Instant::now() + d);
        let poll_interval = if options.poll_interval.is_zero() {
            Duration::from_millis(10)
        } else {
            options.poll_interval
        };

        loop {
            let info = self.get_sandbox(id)?;
            if info.is_terminal() || (info.is_region_blackout() && !options.wait_through_blackout) {
                return Ok(info);
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Err(Error::Timeout(format!(
                        "sandbox {id} did not exit within {:?}",
                        options.timeout.unwrap_or_default()
                    )));
                }
                let remaining = dl.saturating_duration_since(now);
                thread::sleep(poll_interval.min(remaining));
            } else {
                thread::sleep(poll_interval);
            }
        }
    }

    /// `POST /v1/sandboxes/<job_id>/exec` (non-idempotent, never retried).
    pub fn exec_sandbox(&self, id: JobId, req: &ExecRequest) -> Result<ExecResult> {
        let path = format!("/v1/sandboxes/{id}/exec");
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let http = self.http()?;
        let read_timeout = exec_read_timeout(http.request_timeout(), req.timeout_ms, req.snapshot);
        let resp = http.request_with_read_timeout(
            "POST",
            &path,
            &headers,
            Some(payload.as_bytes()),
            read_timeout,
        )?;
        ensure_exec_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ExecResult::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<job_id>/snapshot` (or `RVRP` `SnapshotSandbox` for `fork`/`stop`).
    pub fn snapshot_sandbox(&self, id: JobId, req: &SnapshotRequest) -> Result<Snapshot> {
        if let Some(rpc) = self.rpc_opt() {
            if let Some(rpc_mode) = to_rpc_snapshot_mode(req.mode) {
                let body = edge::SnapshotSandboxRequest {
                    job_id: id.to_string(),
                    mode: rpc_mode,
                }
                .encode();
                let raw = rpc.call(METHOD_SNAPSHOT_SANDBOX, &body, "SnapshotSandbox")?;
                let resp = edge::SnapshotSandboxResponse::decode(&raw).map_err(proto_error)?;
                let snapshot_id = crate::types::ids::format_snapshot_id(&resp.manifest_digest);
                return Ok(Snapshot {
                    job_id: Some(crate::types::parse_job_id(&resp.job_id)?),
                    mode: Some(req.mode),
                    snapshot_id,
                });
            } else if !self.has_http() {
                return Err(Error::NotImplemented {
                    path: "rvrp:SnapshotSandbox".into(),
                    message: format!(
                        "snapshot mode `{}` is not supported over RVRP",
                        req.mode.as_str()
                    ),
                });
            }
        }
        let path = format!("/v1/sandboxes/{id}/snapshot");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let text = resp.body_str()?.trim();
        let val = parse_json(text)?;
        Snapshot::from_json_value(&val)
    }

    /// `DELETE /v1/snapshots/<snap_id>` — delete a snapshot by its opaque `snap-*` ID.
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<DeleteResponse> {
        self.delete_snapshot_inner(snapshot_id, None)
    }

    /// `DELETE /v1/snapshots/<snap_id>?tenant_id=<tenant_id>` — admin variant targeting an explicit `tenant_id`.
    pub fn delete_snapshot_for_tenant(
        &self,
        snapshot_id: &str,
        tenant_id: u64,
    ) -> Result<DeleteResponse> {
        self.delete_snapshot_inner(snapshot_id, Some(tenant_id))
    }

    fn delete_snapshot_inner(
        &self,
        snapshot_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<DeleteResponse> {
        let snap_id = validate_snapshot_id(snapshot_id)?;
        let path = append_tenant_query(format!("/v1/snapshots/{snap_id}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<job_id>/fork`
    pub fn fork_sandbox(&self, id: JobId, req: &ForkRequest) -> Result<SandboxInfo> {
        let path = format!("/v1/sandboxes/{id}/fork");
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value().to_json_string();
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }
}

/// `RVRP` `CreateSandbox` carries no non-`rvisor` runtime, deadline, batch `within_ms`,
/// `egress_kbps`, `wait_timeout_ms`, constraints, inline spec (`command`/`env`/`tty`),
/// auto-pause/resume settings, secrets, or bucket mounts.
fn rpc_can_create(req: &CreateSandboxRequest) -> bool {
    req.runtime
        .is_none_or(|rt| rt == rvisor_protocol::JobRuntime::Rvisor)
        && req.image.is_none()
        && req.egress_kbps.is_none()
        && req.deadline_unix_ms.is_none()
        && req.within_ms.is_none()
        && req.wait_timeout_ms.is_none()
        && req.command.is_none()
        && req.env.is_none()
        && req.tty.is_none()
        && req.constraints.is_none()
        && req.regions.is_empty()
        && req.region_fallback.is_none()
        && req.idle_timeout_ms.is_none()
        && req.auto_pause.is_none()
        && req.auto_resume.is_none()
        && req.egress_secrets.is_none()
        && req.env_secrets.is_none()
        && req.bucket_mounts.is_none()
}

fn parse_sandbox_response(resp: &HttpResponse) -> Result<SandboxInfo> {
    let text = resp.body_str()?.trim();
    let val = parse_json(text)?;
    SandboxInfo::from_json_value(&val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_read_timeout_respects_margins_snapshot_and_client_timeout() {
        let short = Duration::from_secs(30);
        assert_eq!(
            exec_read_timeout(short, None, false),
            Duration::from_secs(100)
        );
        assert_eq!(
            exec_read_timeout(short, Some(1), false),
            Duration::from_millis(40_001)
        );
        assert_eq!(
            exec_read_timeout(short, Some(5_000), false),
            Duration::from_secs(45)
        );
        assert_eq!(
            exec_read_timeout(short, Some(rvisor_protocol::MAX_EXEC_TIMEOUT_MS), false),
            Duration::from_secs(3_640)
        );

        assert_eq!(
            exec_read_timeout(short, None, true),
            Duration::from_secs(160)
        );
        assert_eq!(
            exec_read_timeout(short, Some(1), true),
            Duration::from_millis(100_001)
        );
        assert_eq!(
            exec_read_timeout(short, Some(5_000), true),
            Duration::from_secs(105)
        );
        assert_eq!(
            exec_read_timeout(short, Some(rvisor_protocol::MAX_EXEC_TIMEOUT_MS), true),
            Duration::from_secs(3_700)
        );

        let large = Duration::from_secs(150);
        assert_eq!(exec_read_timeout(large, None, false), large);
        assert_eq!(exec_read_timeout(large, Some(5_000), false), large);
        assert_eq!(exec_read_timeout(large, Some(5_000), true), large);
        assert_eq!(
            exec_read_timeout(large, None, true),
            Duration::from_secs(160)
        );
    }
}
