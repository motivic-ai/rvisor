use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{Digest, JobId};
use rvisor_rpc::edge::{
    self, GetSandboxRequest, ListSandboxesRequest, METHOD_CREATE_SANDBOX, METHOD_GET_SANDBOX,
    METHOD_LIST_SANDBOXES, METHOD_RESTORE_SANDBOX, METHOD_SNAPSHOT_SANDBOX,
    METHOD_TERMINATE_SANDBOX, SandboxRecord, TerminateSandboxRequest,
};

use crate::client::errors::ensure_exec_success;
use crate::client::{Client, append_tenant_query, ensure_success};
use crate::console::{AttachOptions, CONSOLE_PROTOCOL, ConsoleSession, SandboxOutput};
use crate::error::{Error, Result};
use crate::http::HttpResponse;
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::rpc::{
    info_from_create, info_from_record, proto_error, terminate_outcome, to_rpc_preemption,
    to_rpc_snapshot_mode, to_rpc_tier,
};
use crate::tunnels::{TunnelAuth, TunnelInfo, TunnelList};
use crate::types::{
    ApiDeletedSnapshot, CreateMode, CreateSandboxRequest, ExecRequest, ExecResult, ForkRequest,
    SandboxInfo, Snapshot, SnapshotRequest, TerminateOutcome, TerminateResponse, WaitOptions,
    encode_hex, generate_request_id, validate_snapshot_manifest_digest,
};

const DEFAULT_TERMINATE_GRACE_MS: u32 = 5_000;
// Covers API overhead around exec, by the names in `crates/rvisor-infra-api/src`: locate_worker
// wait (`DEFAULT_WAIT_TIMEOUT_MS` = 10 s, `routes.rs`) + worker connect/write
// (`DEFAULT_WORKER_RPC_TIMEOUT` = 5 s each, `lib.rs`) + `worker_read_timeout` margin
// (`DEFAULT_WORKER_RPC_TIMEOUT` = 5 s + `WORKER_EXEC_BUDGET_MARGIN` = 10 s, `exec.rs`) = 35 s;
// plus `SNAPSHOT_RPC_TIMEOUT` (45 s, `routes.rs`) = 80 s when `snapshot` is set.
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
}

impl<'a> Sandbox<'a> {
    /// Construct a handle for `id` using `client`.
    pub fn new(client: &'a Client, id: JobId) -> Self {
        Self { client, id }
    }

    /// Return this sandbox's [`JobId`].
    pub fn id(&self) -> JobId {
        self.id
    }

    /// Fetch current sandbox state (`GET /v1/sandboxes/<id>`).
    pub fn info(&self) -> Result<SandboxInfo> {
        self.client.get_sandbox(self.id)
    }

    /// Execute a command inside this sandbox (`POST /v1/sandboxes/<id>/exec`).
    pub fn exec(&self, req: &ExecRequest) -> Result<ExecResult> {
        self.client.exec_sandbox(self.id, req)
    }

    /// Read sandbox output starting at byte `offset` (`GET /v1/sandboxes/<id>/output`).
    pub fn logs(&self, offset: u64) -> Result<SandboxOutput> {
        self.client.sandbox_output(self.id, offset)
    }

    /// Snapshot this sandbox (`POST /v1/sandboxes/<id>/snapshot`).
    pub fn snapshot(&self, req: &SnapshotRequest) -> Result<Snapshot> {
        self.client.snapshot_sandbox(self.id, req)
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

    /// List tunnels on this sandbox (`GET /v1/sandboxes/<id>/tunnels`).
    pub fn tunnels(&self) -> Result<TunnelList> {
        self.client.list_tunnels(self.id)
    }

    /// Expose a sandbox TCP port via a tunnel (`POST /v1/sandboxes/<id>/tunnels`).
    pub fn expose_port(&self, port: u16, auth: TunnelAuth) -> Result<TunnelInfo> {
        self.client.create_tunnel(self.id, port, auth)
    }
}

impl Client {
    /// `POST /v1/sandboxes` (or `RVRP` `CreateSandbox` / `RestoreSandbox`).
    ///
    /// Automatically generates a fresh 16-byte `request_id` if none was set on `req`,
    /// sending it both in the JSON payload and as the `Idempotency-Key` header.
    /// If a resume or clone over RVRP is accepted and the API then cannot read the sandbox, the
    /// returned info holds what the readiness wait observed (pending without a wait) and its
    /// `last_snapshot` is `None` even if one exists; [`Self::get_sandbox`] gives the current value.
    pub fn create_sandbox(&self, req: &CreateSandboxRequest) -> Result<SandboxInfo> {
        req.validate()?;
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        if let Some(rpc) = self.rpc_opt()
            && let Some(tier) = to_rpc_tier(req.tier)
        {
            if rpc_can_create(req) {
                let preemption_outcome = req.preemption_outcome.unwrap_or_default();
                let body = edge::CreateSandboxRequest {
                    request_id,
                    spec_digest: req.spec_digest.unwrap_or_default(),
                    image_digest: req.image_digest.unwrap_or_default(),
                    tier,
                    preemption: to_rpc_preemption(preemption_outcome),
                    wait_ready: req.wait_ready.unwrap_or(true),
                    cpu_millis: req.cpu_millis.unwrap_or(0),
                    memory_mib: req.memory_mib.unwrap_or(0),
                    name: req.name.clone().unwrap_or_default(),
                }
                .encode();
                let raw = rpc.call(METHOD_CREATE_SANDBOX, &body, "CreateSandbox")?;
                let resp = edge::CreateSandboxResponse::decode(&raw).map_err(proto_error)?;
                return Ok(info_from_create(&resp, req.tier, preemption_outcome));
            }
            if rpc_can_restore(req) {
                let preemption_outcome = req.preemption_outcome.unwrap_or_default();
                let (mode, job_id) = match req.mode {
                    CreateMode::Clone => (edge::RestoreMode::Clone, JobId::ZERO),
                    CreateMode::Resume => {
                        (edge::RestoreMode::Resume, req.job_id.unwrap_or(JobId::ZERO))
                    }
                    CreateMode::Create => unreachable!(),
                };
                let body = edge::RestoreSandboxRequest {
                    request_id,
                    manifest_digest: req.manifest_digest.unwrap_or_default(),
                    mode,
                    job_shard: job_id.shard,
                    job_seq: job_id.sequence,
                    tier,
                    preemption: to_rpc_preemption(preemption_outcome),
                    wait_ready: req.wait_ready.unwrap_or(true),
                    cpu_millis: req.cpu_millis.unwrap_or(0),
                    memory_mib: req.memory_mib.unwrap_or(0),
                    name: req.name.clone().unwrap_or_default(),
                }
                .encode();
                let raw = rpc.call(METHOD_RESTORE_SANDBOX, &body, "RestoreSandbox")?;
                let resp = edge::RestoreSandboxResponse::decode(&raw).map_err(proto_error)?;
                return Ok(info_from_record(&resp.sandbox));
            }
        }
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value(request_id)?.to_json_string();
        let path = if req.wait_ready == Some(false) {
            "/v1/sandboxes?wait=false"
        } else {
            "/v1/sandboxes"
        };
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

    /// Create a new sandbox cloned from `manifest_digest` (`mode="clone"`).
    pub fn clone_sandbox(&self, manifest_digest: Digest) -> Result<SandboxInfo> {
        self.create_sandbox(&CreateSandboxRequest::clone_from(manifest_digest))
    }

    /// Resume a stopped sandbox keeping its `job_id` (`mode="resume"`).
    ///
    /// When `manifest_digest` is `None`, the control plane defaults to the sandbox's recorded
    /// `last_snapshot`. Resuming a sandbox that exited for good returns
    /// `409 resume_conflict` over HTTP. A named digest sent over RVRP returns
    /// `FailedPrecondition` (shown as `409 failed_precondition`). [`Self::clone_sandbox`]
    /// starts a new sandbox from its snapshot.
    pub fn resume_sandbox(
        &self,
        id: JobId,
        manifest_digest: Option<Digest>,
    ) -> Result<SandboxInfo> {
        let mut req = CreateSandboxRequest::resume(id);
        if let Some(d) = manifest_digest {
            req.manifest_digest = Some(d);
        }
        self.create_sandbox(&req)
    }

    /// Resume a stopped sandbox from its recorded `last_snapshot` (`mode="resume"` with no explicit
    /// `manifest_digest`).
    pub fn resume_last_snapshot(&self, id: JobId) -> Result<SandboxInfo> {
        self.resume_sandbox(id, None)
    }

    /// `GET /v1/sandboxes/<job_id>`
    pub fn get_sandbox(&self, id: JobId) -> Result<SandboxInfo> {
        if let Some(rpc) = self.rpc_opt() {
            let body = GetSandboxRequest {
                job_shard: id.shard,
                job_seq: id.sequence,
            }
            .encode();
            let raw = rpc.call(METHOD_GET_SANDBOX, &body, "GetSandbox")?;
            let rec = SandboxRecord::decode(&raw).map_err(proto_error)?;
            return Ok(info_from_record(&rec));
        }
        let path = format!("/v1/sandboxes/{}", id);
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/sandboxes`
    ///
    /// Accepts both `{"sandboxes":[...]}` and bare JSON array `[...]`.
    pub fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>> {
        if let Some(rpc) = self.rpc_opt() {
            let body = ListSandboxesRequest { limit: 0 }.encode();
            let raw = rpc.call(METHOD_LIST_SANDBOXES, &body, "ListSandboxes")?;
            let resp = edge::ListSandboxesResponse::decode(&raw).map_err(proto_error)?;
            return Ok(resp.sandboxes.iter().map(info_from_record).collect());
        }
        let path = "/v1/sandboxes";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let val = parse_json(text)?;
        let items = match &val {
            JsonValue::Array(arr) => arr.as_slice(),
            JsonValue::Object(obj) => obj
                .get("sandboxes")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| {
                    Error::Protocol("missing `sandboxes` array in list response".into())
                })?,
            _ => {
                return Err(Error::Protocol(
                    "expected JSON array or object with `sandboxes` field".into(),
                ));
            }
        };
        items.iter().map(SandboxInfo::from_json_value).collect()
    }

    /// `POST /v1/sandboxes/<job_id>/terminate`
    pub fn terminate_sandbox(&self, id: JobId, grace_ms: Option<u64>) -> Result<TerminateResponse> {
        if let Some(rpc) = self.rpc_opt() {
            let body = TerminateSandboxRequest {
                job_shard: id.shard,
                job_seq: id.sequence,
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
        let path = format!("/v1/sandboxes/{}/terminate", id);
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

    /// Interactive create request for a sandbox and its console.
    ///
    /// Sends the same create body as [`Self::create_sandbox`] and asks the server to
    /// switch the connection to the console protocol. After a `101`, the session reads
    /// guest output directly from this connection. A plain create response returns
    /// the created job's ID and `None` so the caller can attach to that job.
    pub fn create_interactive_sandbox(
        &self,
        req: &CreateSandboxRequest,
        options: &AttachOptions,
    ) -> Result<(JobId, Option<ConsoleSession>)> {
        req.validate()?;
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let key = encode_hex(&request_id);
        let payload = req.to_json_value(request_id)?.to_json_string();
        let path = format!(
            "/v1/sandboxes?stream_shell=1&offset={}&kill_on_close={}",
            options.offset,
            u8::from(options.kill_on_close)
        );
        let headers = [
            ("Upgrade", CONSOLE_PROTOCOL),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", key.as_str()),
        ];
        match self.http()?.upgrade_request(
            "POST",
            &path,
            CONSOLE_PROTOCOL,
            &headers,
            Some(payload.as_bytes()),
        )? {
            Ok((reader, response)) => {
                let id =
                    crate::types::parse_job_id(response.header("x-rvisor-job-id").ok_or_else(
                        || Error::Protocol("console upgrade missing job ID".into()),
                    )?)?;
                Ok((
                    id,
                    Some(ConsoleSession::new(reader, options.heartbeat_timeout)?),
                ))
            }
            Err(response) => {
                ensure_success(&path, &response, &[200, 201])?;
                Ok((parse_sandbox_response(&response)?.job_id, None))
            }
        }
    }

    /// `GET /v1/sandboxes/<job_id>/attach`, upgraded to `rvisor-console/1`.
    ///
    /// The session owns its own connection. A sandbox without a console or not yet placed
    /// answers `409`; a server without the route answers `404` or `501`.
    pub fn attach_console(&self, id: JobId, options: &AttachOptions) -> Result<ConsoleSession> {
        let path = format!(
            "/v1/sandboxes/{}/attach?offset={}&kill_on_close={}",
            id,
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

    /// `GET /v1/sandboxes/<job_id>/output?offset=<n>`: what the sandbox wrote, from
    /// `offset`, while it runs and after it exits for as long as the worker remembers it.
    pub fn sandbox_output(&self, id: JobId, offset: u64) -> Result<SandboxOutput> {
        let path = format!("/v1/sandboxes/{}/output?offset={offset}", id);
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
                        "sandbox {} did not exit within {:?}",
                        id,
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
    ///
    /// Validates `req.timeout_ms` (`1..=MAX_EXEC_TIMEOUT_MS` when set) before sending and waits
    /// at least `resolved_timeout_ms + 40 s` (`+ 60 s` more when `req.snapshot` is true), never
    /// shortening the client's configured request timeout. Maps `408 exec_timeout` to
    /// [`Error::ExecTimeout`], sandbox-not-running `409`s to [`Error::SandboxNotRunning`],
    /// `exec_limit` / `payload_too_large` / `413` to [`Error::ExecLimit`], `422 exec_failed` to
    /// [`Error::ExecFailed`], `503 exec_busy` to [`Error::ExecBusy`] (exposing `retry_after_s`),
    /// and `501` to [`Error::NotImplemented`].
    pub fn exec_sandbox(&self, id: JobId, req: &ExecRequest) -> Result<ExecResult> {
        let path = format!("/v1/sandboxes/{}/exec", id);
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
                    job_shard: id.shard,
                    job_seq: id.sequence,
                    mode: rpc_mode,
                }
                .encode();
                let raw = rpc.call(METHOD_SNAPSHOT_SANDBOX, &body, "SnapshotSandbox")?;
                let resp = edge::SnapshotSandboxResponse::decode(&raw).map_err(proto_error)?;
                let digest = encode_hex(&resp.manifest_digest);
                return Ok(Snapshot {
                    job_id: Some(JobId::new(resp.job_shard, resp.job_seq)),
                    mode: Some(req.mode),
                    snapshot_id: digest.clone(),
                    manifest_digest: digest,
                    captured_parts: Some(resp.captured_parts),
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
        let path = format!("/v1/sandboxes/{}/snapshot", id);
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

    /// `DELETE /v1/snapshots/<manifest_hex64>` — remove a snapshot manifest ownership record
    /// for the authenticated tenant (or default tenant when unauthenticated / admin).
    ///
    /// Validates `manifest_digest` client-side (non-empty 64-hex, non-zero, no path traversal)
    /// before sending any HTTP request.
    pub fn delete_snapshot(&self, manifest_digest: &str) -> Result<ApiDeletedSnapshot> {
        self.delete_snapshot_inner(manifest_digest, None)
    }

    /// `DELETE /v1/snapshots/<manifest_hex64>?tenant_id=<tenant_id>` — admin / unauthenticated
    /// variant targeting an explicit `tenant_id`.
    pub fn delete_snapshot_for_tenant(
        &self,
        manifest_digest: &str,
        tenant_id: u64,
    ) -> Result<ApiDeletedSnapshot> {
        self.delete_snapshot_inner(manifest_digest, Some(tenant_id))
    }

    fn delete_snapshot_inner(
        &self,
        manifest_digest: &str,
        tenant_id: Option<u64>,
    ) -> Result<ApiDeletedSnapshot> {
        let hex = validate_snapshot_manifest_digest(manifest_digest)?;
        let path = append_tenant_query(format!("/v1/snapshots/{hex}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        if text.starts_with('{') {
            let val = parse_json(text)?;
            ApiDeletedSnapshot::from_json_value(&val)
        } else {
            ApiDeletedSnapshot::from_text(text)
        }
    }

    /// `POST /v1/sandboxes/<job_id>/fork` (returns [`Error::NotImplemented`] on `501`).
    pub fn fork_sandbox(&self, id: JobId, req: &ForkRequest) -> Result<SandboxInfo> {
        let path = format!("/v1/sandboxes/{}/fork", id);
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value(request_id).to_json_string();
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

/// `RVRP` `CreateSandbox` carries no resume/clone mode, non-`rvisor` runtime, manifest digest,
/// shape class, deadline, batch `within_ms`, or inline spec (`argv`/`env`/`tty`); requests using
/// those stay on HTTP or route to `RestoreSandbox`.
fn rpc_can_create(req: &CreateSandboxRequest) -> bool {
    matches!(req.mode, CreateMode::Create)
        && req
            .runtime
            .is_none_or(|rt| rt == rvisor_protocol::JobRuntime::Rvisor)
        && req.job_id.is_none()
        && req.image.is_none()
        && req.manifest_digest.is_none()
        && req.shape_class.is_none()
        && req.deadline_unix_ms.is_none()
        && req.within_ms.is_none()
        && req.argv.is_none()
        && req.env.is_none()
        && req.tty.is_none()
        && req.constraints.is_none()
}

/// `RestoreSandbox` handles clones and resumes that use only RVRP fields.
fn rpc_can_restore(req: &CreateSandboxRequest) -> bool {
    let valid_mode_and_id = match req.mode {
        CreateMode::Clone => req.job_id.is_none() && req.manifest_digest.is_some(),
        CreateMode::Resume => req.job_id.is_some_and(|id| !id.is_zero()),
        CreateMode::Create => false,
    };
    valid_mode_and_id
        && req
            .runtime
            .is_none_or(|rt| rt == rvisor_protocol::JobRuntime::Rvisor)
        && req.spec_digest.is_none()
        && req.image_digest.is_none()
        && req.image.is_none()
        && req.shape_class.is_none()
        && req.deadline_unix_ms.is_none()
        && req.within_ms.is_none()
        && req.argv.is_none()
        && req.env.is_none()
        && req.tty.is_none()
        && req.constraints.is_none()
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
        // Without snapshot: resolved + 40 s (client timeout 30 s is smaller).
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

        // With snapshot: resolved + 40 s + 60 s = resolved + 100 s.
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

        // Larger caller-configured client timeout is never shortened.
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
