use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::constraints::{
    AttachTicketRequest, AttachTicketResponse, VERSION_ENDPOINT_PATH,
    X_RVISOR_BINARY_VERSION_HEADER,
};
use rvisor_protocol::{Digest, JobId};
use rvisor_rpc::edge::{
    self, ExecStreamChunk, ExecStreamRequest, GetSandboxRequest, ListSandboxesRequest,
    METHOD_CREATE_SANDBOX, METHOD_GET_SANDBOX, METHOD_LIST_SANDBOXES, METHOD_RESTORE_SANDBOX,
    METHOD_SNAPSHOT_SANDBOX, METHOD_TERMINATE_SANDBOX, SandboxRecord, TerminateSandboxRequest,
};

use crate::console::{AttachOptions, CONSOLE_PROTOCOL, ConsoleSession, SandboxOutput};
use crate::error::{Error, Result};
use crate::http::{HttpResponse, HttpTransport, ParsedBaseUrl};
use crate::ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
    validate_ingress_segment,
};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::rpc::{
    RpcSettings, RpcTransport, info_from_create, info_from_record, is_rpc_url, proto_error,
    terminate_outcome, to_rpc_preemption, to_rpc_snapshot_mode, to_rpc_tier,
};
use crate::types::{
    AliasBinding, AliasListResponse, ApiDeletedSnapshot, ApiKeyMetadata, ApiVersionInfo,
    CreateMode, CreateSandboxRequest, CreateTenantRequest, CustomDomainRecord, DeleteAliasResponse,
    DeleteIngressRouteResponse, ENV_API_KEY, ENV_API_KEY_FILE, ENV_API_URL, ENV_GATEWAY_URL,
    ENV_PLATFORM_GATEWAY_URL, ENV_RPC_CA_CERT, ENV_RPC_SERVER_NAME, ENV_RPC_URL, ExecRequest,
    ExecResponse, ForkRequest, FrontendQuotasResponse, FrontendSandboxResponse,
    FrontendSandboxesResponse, FrontendWorkersResponse, HealthResponse, IngressLookupResponse,
    IngressRouteRecord, IssuedApiKey, IssuedServiceToken, RevokedServiceToken, SandboxInfo,
    ServiceTokenList, SnapshotRequest, SnapshotResponse, TenantQuotaSnapshot, TenantRecord,
    TerminateOutcome, TerminateResponse, UpsertIngressRouteRequest, WaitOptions, WorkerInfo,
    attach_ticket_request_to_json, attach_ticket_response_from_json, encode_hex,
    generate_request_id, parse_kv_lines, validate_path_segment, validate_snapshot_manifest_digest,
};
use crate::workflows::{
    ClaimWorkflowRunnerRequest, CreateWorkflowRequest, DeleteWorkflowResponse,
    PatchWorkflowRequest, RecordWorkflowStepRequest, StartWorkflowRunRequest, WorkflowDefinition,
    WorkflowListResponse, WorkflowRun, WorkflowRunListResponse, WorkflowStepCheckpointResponse,
    validate_run_id, validate_step_key, validate_workflow_name,
};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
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

/// Resolve the API base URL from an environment lookup function using canonical Issue #4 precedence:
/// `RVISOR_API_URL`, then `RVISOR_GATEWAY_URL`, then `RVISOR_PLATFORM_GATEWAY_URL`.
pub fn resolve_api_url_with<F>(mut get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for key in [ENV_API_URL, ENV_GATEWAY_URL, ENV_PLATFORM_GATEWAY_URL] {
        if let Some(val) = get_var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Resolve the optional API key from an environment lookup function (`RVISOR_API_KEY`).
pub fn resolve_api_key_with<F>(get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    env_nonempty(get_var, ENV_API_KEY)
}

fn env_nonempty<F>(mut get_var: F, key: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    get_var(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Read an API key file: one key, surrounding whitespace trimmed.
pub fn read_api_key_file(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        Error::InvalidConfig(format!(
            "cannot read API key file `{}`: {e}",
            path.display()
        ))
    })?;
    let key = text.trim();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return Err(Error::InvalidConfig(format!(
            "API key file `{}` must hold one key without whitespace",
            path.display()
        )));
    }
    Ok(key.to_owned())
}

/// Resolve the API base URL from the current process environment.
pub fn resolve_api_url_from_env() -> Option<String> {
    resolve_api_url_with(|k| std::env::var(k).ok())
}

/// Resolve the optional API key from the current process environment.
pub fn resolve_api_key_from_env() -> Option<String> {
    resolve_api_key_with(|k| std::env::var(k).ok())
}

/// Configuration for [`Client`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub keep_alive: bool,
    /// `rvrp://` / `rvrps://` endpoint for create/get/list/terminate (`None`: HTTP only, unless
    /// `base_url` itself uses an `rvrp` scheme).
    pub rpc_url: Option<String>,
    /// PEM CA certificate file trusted for `rvrps://`.
    pub rpc_ca_cert: Option<String>,
    /// TLS server name for `rvrps://` (defaults to the URL host).
    pub rpc_server_name: Option<String>,
}

impl ClientConfig {
    /// Construct configuration targeting `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
            rpc_url: None,
            rpc_ca_cert: None,
            rpc_server_name: None,
        }
    }

    /// Construct configuration from canonical environment variables:
    /// `RVISOR_API_URL` (fallback `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`),
    /// optional `RVISOR_API_KEY` (or `RVISOR_API_KEY_FILE`), and optional `RVISOR_RPC_URL`
    /// (+ `RVISOR_RPC_CA_CERT`, `RVISOR_RPC_SERVER_NAME`).
    pub fn from_env() -> Result<Self> {
        Self::from_env_with(|k| std::env::var(k).ok(), None, None)
    }

    /// Construct configuration from environment variables with optional explicit URL and API key overrides.
    pub fn from_env_with_overrides(
        url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self> {
        Self::from_env_with(|k| std::env::var(k).ok(), url_override, api_key_override)
    }

    /// Construct configuration from a custom env lookup function (deterministic for tests).
    ///
    /// An explicit `url_override` replaces both `RVISOR_API_URL` and `RVISOR_RPC_URL` (use an
    /// `rvrp://` override to talk RVRP only). Without an API URL, `RVISOR_RPC_URL` alone suffices.
    pub fn from_env_with<F>(
        mut get_var: F,
        url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let (base_url, rpc_url) = match url_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => (u.to_owned(), None),
            None => {
                let rpc = env_nonempty(&mut get_var, ENV_RPC_URL);
                match (resolve_api_url_with(&mut get_var), rpc) {
                    (Some(api), rpc) => (api, rpc),
                    (None, Some(rpc)) => (rpc, None),
                    (None, None) => {
                        return Err(Error::InvalidConfig(format!(
                            "API URL not configured; set {ENV_API_URL} (or {ENV_GATEWAY_URL} / {ENV_PLATFORM_GATEWAY_URL}, or {ENV_RPC_URL}) or pass --url"
                        )));
                    }
                }
            }
        };
        let api_key = match api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => Some(k.to_owned()),
            None => match resolve_api_key_with(&mut get_var) {
                Some(k) => Some(k),
                None => get_var(ENV_API_KEY_FILE)
                    .filter(|p| !p.trim().is_empty())
                    .map(|p| read_api_key_file(Path::new(p.trim())))
                    .transpose()?,
            },
        };
        Ok(Self {
            base_url,
            api_key,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
            rpc_url,
            rpc_ca_cert: env_nonempty(&mut get_var, ENV_RPC_CA_CERT),
            rpc_server_name: env_nonempty(&mut get_var, ENV_RPC_SERVER_NAME),
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = if key.trim().is_empty() {
            None
        } else {
            Some(key)
        };
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Enable or disable HTTP/1.1 keep-alive connection reuse.
    pub fn with_keep_alive(mut self, keep_alive: bool) -> Self {
        self.keep_alive = keep_alive;
        self
    }

    /// Route sandbox lifecycle calls over `RVRP` at `rpc_url` (`rvrp://` or `rvrps://`).
    pub fn with_rpc_url(mut self, rpc_url: impl Into<String>) -> Self {
        self.rpc_url = Some(rpc_url.into());
        self
    }

    /// Trust the PEM CA certificate at `path` for `rvrps://`.
    pub fn with_rpc_ca_cert(mut self, path: impl Into<String>) -> Self {
        self.rpc_ca_cert = Some(path.into());
        self
    }

    /// Override the TLS server name for `rvrps://`.
    pub fn with_rpc_server_name(mut self, name: impl Into<String>) -> Self {
        self.rpc_server_name = Some(name.into());
        self
    }
}

/// Typed synchronous client for the rvisor API: `RVRP` for the sandbox lifecycle when
/// configured, HTTP/1.1 for everything else.
pub struct Client {
    http: Option<HttpTransport>,
    rpc: Option<RpcTransport>,
}

impl Client {
    /// Create a new client from explicit [`ClientConfig`].
    pub fn new(config: ClientConfig) -> Result<Self> {
        let (http_url, rpc_url) = if is_rpc_url(&config.base_url) {
            (None, Some(config.base_url.as_str()))
        } else {
            (Some(config.base_url.as_str()), config.rpc_url.as_deref())
        };
        let rpc = rpc_url
            .map(|url| {
                RpcTransport::new(&RpcSettings {
                    url,
                    ca_cert_path: config.rpc_ca_cert.as_deref(),
                    server_name: config.rpc_server_name.as_deref(),
                    api_key: config.api_key.as_deref(),
                    connect_timeout: config.connect_timeout,
                    request_timeout: config.request_timeout,
                })
            })
            .transpose()?;
        let http = http_url
            .map(|url| {
                HttpTransport::new(
                    ParsedBaseUrl::parse(url)?,
                    config.api_key.clone(),
                    config.connect_timeout,
                    config.request_timeout,
                    config.keep_alive,
                )
            })
            .transpose()?;
        Ok(Self { http, rpc })
    }

    /// Create a new client using canonical environment variables.
    pub fn from_env() -> Result<Self> {
        Self::new(ClientConfig::from_env()?)
    }

    /// Create a new client targeting `base_url` with default timeouts.
    pub fn connect(base_url: impl Into<String>) -> Result<Self> {
        Self::new(ClientConfig::new(base_url))
    }

    /// Return the normalized base URL configured on this client (the RVRP URL when RPC-only).
    pub fn base_url(&self) -> &str {
        match (&self.http, &self.rpc) {
            (Some(h), _) => h.base_url(),
            (None, Some(r)) => r.url(),
            (None, None) => "",
        }
    }

    /// The `rvrp://` / `rvrps://` URL serving sandbox lifecycle calls, if any.
    pub fn rpc_url(&self) -> Option<&str> {
        self.rpc.as_ref().map(RpcTransport::url)
    }

    pub(crate) fn http(&self) -> Result<&HttpTransport> {
        self.http.as_ref().ok_or_else(|| {
            Error::InvalidConfig(format!(
                "this call needs an HTTP API URL ({ENV_API_URL}); the client only has RVRP endpoint `{}`",
                self.base_url()
            ))
        })
    }

    fn rpc(&self) -> Result<&RpcTransport> {
        self.rpc.as_ref().ok_or_else(|| {
            Error::InvalidConfig(format!(
                "this call needs an RVRP endpoint ({ENV_RPC_URL} or an `rvrp://` URL)"
            ))
        })
    }

    /// Send an `RVRP` keepalive `PING` and return the round-trip time.
    pub fn ping(&self) -> Result<Duration> {
        self.rpc()?.ping()
    }

    /// Run one `RVRP` `StreamExec` request against `id` and collect every output chunk.
    pub fn stream_exec(
        &self,
        id: JobId,
        mut req: ExecStreamRequest,
    ) -> Result<Vec<ExecStreamChunk>> {
        req.job_shard = id.shard;
        req.job_seq = id.sequence;
        self.rpc()?.stream_exec(&req)
    }

    /// `GET /healthz`
    pub fn health(&self) -> Result<HealthResponse> {
        if self.http.is_none() {
            self.ping()?;
            return Ok(HealthResponse {
                status: "ok".to_owned(),
            });
        }
        let path = "/healthz";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        if text.starts_with('{') {
            let val = parse_json(text)?;
            let status = val
                .get("status")
                .and_then(JsonValue::as_str)
                .unwrap_or("ok")
                .to_owned();
            Ok(HealthResponse { status })
        } else if text.is_empty() || text.eq_ignore_ascii_case("ok") {
            Ok(HealthResponse {
                status: "ok".to_owned(),
            })
        } else {
            let kv = parse_kv_lines(text);
            let status = kv.get("status").cloned().unwrap_or_else(|| text.to_owned());
            Ok(HealthResponse { status })
        }
    }

    /// `GET /v1/version`
    pub fn version(&self) -> Result<ApiVersionInfo> {
        let path = VERSION_ENDPOINT_PATH;
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let header_tag = resp
            .header(X_RVISOR_BINARY_VERSION_HEADER)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let text = resp.body_str()?.trim();
        if text.starts_with('{') {
            let val = parse_json(text)?;
            ApiVersionInfo::from_json_value(&val, header_tag)
        } else {
            ApiVersionInfo::from_text(text, header_tag)
        }
    }

    /// `POST /v1/sandboxes/<id>/attach-ticket`
    pub fn issue_attach_ticket(
        &self,
        id: JobId,
        req: &AttachTicketRequest,
    ) -> Result<AttachTicketResponse> {
        let path = format!("/v1/sandboxes/{}/attach-ticket", id);
        let payload = attach_ticket_request_to_json(req).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let text = resp.body_str()?.trim();
        let val = parse_json(text)?;
        attach_ticket_response_from_json(&val)
    }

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
        if let Some(rpc) = &self.rpc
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
                    wait_ready: req.wait_ready.unwrap_or(false),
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
                    wait_ready: req.wait_ready.unwrap_or(false),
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
    /// `last_snapshot` (Issue #402). Resuming a sandbox that exited for good returns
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
    /// `manifest_digest`, Issue #402).
    pub fn resume_last_snapshot(&self, id: JobId) -> Result<SandboxInfo> {
        self.resume_sandbox(id, None)
    }

    /// `GET /v1/sandboxes/<job_id>`
    pub fn get_sandbox(&self, id: JobId) -> Result<SandboxInfo> {
        if let Some(rpc) = &self.rpc {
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
        if let Some(rpc) = &self.rpc {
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

    /// `GET /v1/workers`
    ///
    /// Accepts both `{"workers":[...]}` and bare JSON array `[...]`.
    pub fn list_workers(&self) -> Result<Vec<WorkerInfo>> {
        let path = "/v1/workers";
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
                .get("workers")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| {
                    Error::Protocol("missing `workers` array in list response".into())
                })?,
            _ => {
                return Err(Error::Protocol(
                    "expected JSON array or object with `workers` field".into(),
                ));
            }
        };
        items.iter().map(WorkerInfo::from_json_value).collect()
    }

    /// `POST /v1/sandboxes/<job_id>/terminate`
    pub fn terminate_sandbox(&self, id: JobId, grace_ms: Option<u64>) -> Result<TerminateResponse> {
        if let Some(rpc) = &self.rpc {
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
                status: terminate_outcome(resp.status),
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
        if text.starts_with('{') {
            let val = parse_json(text)?;
            TerminateResponse::from_json_value(&val, id)
        } else {
            let kv = parse_kv_lines(text);
            let status = kv
                .get("status")
                .map(|s| TerminateOutcome::parse(s))
                .unwrap_or(TerminateOutcome::Delivered);
            Ok(TerminateResponse { job_id: id, status })
        }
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

    /// `POST /v1/sandboxes/<job_id>/exec` (M2+; non-idempotent, never retried).
    ///
    /// Validates `req.timeout_ms` (`1..=MAX_EXEC_TIMEOUT_MS` when set) before sending and waits
    /// at least `resolved_timeout_ms + 40 s` (`+ 60 s` more when `req.snapshot` is true), never
    /// shortening the client's configured request timeout. Maps `408 exec_timeout` to
    /// [`Error::ExecTimeout`], sandbox-not-running `409`s to [`Error::SandboxNotRunning`],
    /// `exec_limit` / `payload_too_large` / `413` to [`Error::ExecLimit`], `422 exec_failed` to
    /// [`Error::ExecFailed`], `503 exec_busy` to [`Error::ExecBusy`] (exposing `retry_after_s`),
    /// and `501` to [`Error::NotImplemented`].
    pub fn exec_sandbox(&self, id: JobId, req: &ExecRequest) -> Result<ExecResponse> {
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
        ExecResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<job_id>/snapshot` (or `RVRP` `SnapshotSandbox` for `fork`/`stop`).
    pub fn snapshot_sandbox(&self, id: JobId, req: &SnapshotRequest) -> Result<SnapshotResponse> {
        if let Some(rpc) = &self.rpc {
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
                return Ok(SnapshotResponse {
                    job_id: Some(JobId::new(resp.job_shard, resp.job_seq)),
                    mode: Some(req.mode),
                    snapshot_id: digest.clone(),
                    manifest_digest: digest,
                    captured_parts: Some(resp.captured_parts),
                });
            } else if self.http.is_none() {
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
        if text.starts_with('{') {
            let val = parse_json(text)?;
            SnapshotResponse::from_json_value(&val)
        } else {
            SnapshotResponse::from_kv_text(text)
        }
    }

    /// `DELETE /v1/snapshots/<manifest_hex64>` — remove a snapshot manifest ownership record
    /// for the authenticated tenant (or default tenant when unauthenticated / admin, Issue #402).
    ///
    /// Validates `manifest_digest` client-side (non-empty 64-hex, non-zero, no path traversal)
    /// before sending any HTTP request.
    pub fn delete_snapshot(&self, manifest_digest: &str) -> Result<ApiDeletedSnapshot> {
        self.delete_snapshot_inner(manifest_digest, None)
    }

    /// `DELETE /v1/snapshots/<manifest_hex64>?tenant_id=<tenant_id>` — admin / unauthenticated
    /// variant targeting an explicit `tenant_id` (Issue #402).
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
        let path = match tenant_id {
            Some(tid) => format!("/v1/snapshots/{hex}?tenant_id={tid}"),
            None => format!("/v1/snapshots/{hex}"),
        };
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

    /// `POST /v1/sandboxes/<job_id>/fork` (M3+; returns [`Error::NotImplemented`] on `501`).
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

    /// `GET /v1/frontend/sandboxes` — read-only JSON display summary of sandboxes (Issue #98 / M5).
    pub fn frontend_sandboxes(&self) -> Result<FrontendSandboxesResponse> {
        let path = "/v1/frontend/sandboxes";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendSandboxesResponse::from_json_value(&val)
    }

    /// `GET /v1/frontend/sandboxes/<job_id>` — read-only JSON display view of one sandbox.
    pub fn frontend_sandbox(&self, id: JobId) -> Result<FrontendSandboxResponse> {
        let path = format!("/v1/frontend/sandboxes/{}", id);
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendSandboxResponse::from_json_value(&val)
    }

    /// `GET /v1/frontend/workers` — read-only JSON display summary of workers.
    pub fn frontend_workers(&self) -> Result<FrontendWorkersResponse> {
        let path = "/v1/frontend/workers";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendWorkersResponse::from_json_value(&val)
    }

    /// `GET /v1/frontend/quotas[?tenant_id=<id>]` — read-only JSON display of tenant quota usage.
    pub fn frontend_quotas(&self, tenant_id: Option<u64>) -> Result<FrontendQuotasResponse> {
        let path = match tenant_id {
            Some(tid) => format!("/v1/frontend/quotas?tenant_id={tid}"),
            None => "/v1/frontend/quotas".to_owned(),
        };
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendQuotasResponse::from_json_value(&val)
    }

    // -----------------------------------------------------------------------
    // M5 Control-Plane Surface: Aliases, Tenants/Keys/Quotas, and Ingress
    // -----------------------------------------------------------------------

    /// `GET /v1/aliases` — list alias bindings for the authenticated tenant.
    pub fn list_aliases(&self) -> Result<AliasListResponse> {
        let path = "/v1/aliases";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AliasListResponse::from_json_value(&val)
    }

    /// `GET /v1/aliases/<alias>` — inspect one alias binding.
    pub fn get_alias(&self, alias: &str) -> Result<AliasBinding> {
        let seg = validate_path_segment(alias, "alias")?;
        let path = format!("/v1/aliases/{seg}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AliasBinding::from_json_value(&val)
    }

    /// `PUT /v1/aliases/<alias>` — bind or re-point an alias to `job_id`.
    pub fn set_alias(
        &self,
        alias: &str,
        job_id: JobId,
        network_id: Option<u64>,
    ) -> Result<AliasBinding> {
        let seg = validate_path_segment(alias, "alias")?;
        let path = format!("/v1/aliases/{seg}");
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(job_id.to_string()));
        if let Some(nid) = network_id {
            obj.insert("network_id".into(), JsonValue::from(nid));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PUT", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AliasBinding::from_json_value(&val)
    }

    /// `DELETE /v1/aliases/<alias>` — remove an alias binding.
    pub fn delete_alias(&self, alias: &str) -> Result<DeleteAliasResponse> {
        let seg = validate_path_segment(alias, "alias")?;
        let path = format!("/v1/aliases/{seg}");
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteAliasResponse::from_json_value(&val)
    }

    /// `POST /v1/tenants` — create a tenant (admin-only).
    pub fn create_tenant(&self, req: &CreateTenantRequest) -> Result<TenantRecord> {
        let path = "/v1/tenants";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantRecord::from_json_value(&val)
    }

    /// `GET /v1/tenants` — list visible tenants.
    pub fn list_tenants(&self) -> Result<Vec<TenantRecord>> {
        let path = "/v1/tenants";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for /v1/tenants".into()))?;
        obj.get("tenants")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `tenants` array".into()))?
            .iter()
            .map(TenantRecord::from_json_value)
            .collect()
    }

    /// `GET /v1/tenants/<tenant_id>` — fetch one tenant record and its API key metadata.
    pub fn get_tenant(&self, tenant_id: u64) -> Result<TenantRecord> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/v1/tenants/{tenant_id}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantRecord::from_json_value(&val)
    }

    /// `POST /v1/tenants/<tenant_id>/keys` — issue or register a tenant API key (admin-only).
    pub fn issue_tenant_key(
        &self,
        tenant_id: u64,
        label: Option<&str>,
        custom_key: Option<&str>,
    ) -> Result<IssuedApiKey> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/v1/tenants/{tenant_id}/keys");
        let mut obj = JsonObject::new();
        if let Some(l) = label {
            obj.insert("label".into(), JsonValue::from(l));
        }
        if let Some(k) = custom_key {
            obj.insert("api_key".into(), JsonValue::from(k));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IssuedApiKey::from_json_value(&val)
    }

    /// `GET /v1/tenants/<tenant_id>/keys` — list API key metadata for a tenant.
    pub fn list_tenant_keys(&self, tenant_id: u64) -> Result<Vec<ApiKeyMetadata>> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/v1/tenants/{tenant_id}/keys");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tenant keys".into()))?;
        obj.get("keys")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `keys` array".into()))?
            .iter()
            .map(ApiKeyMetadata::from_json_value)
            .collect()
    }

    /// `GET /v1/tenants/<tenant_id>/quotas` — fetch live quota snapshot for one tenant.
    pub fn get_tenant_quotas(&self, tenant_id: u64) -> Result<TenantQuotaSnapshot> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/v1/tenants/{tenant_id}/quotas");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantQuotaSnapshot::from_json_value(&val)
    }

    /// `POST /v1/ingress/routes` — upsert a shared-address ingress route.
    pub fn upsert_ingress_route(
        &self,
        req: &UpsertIngressRouteRequest,
    ) -> Result<IngressRouteRecord> {
        let path = "/v1/ingress/routes";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IngressRouteRecord::from_json_value(&val)
    }

    /// `DELETE /v1/ingress/routes?host=<hostname>` — delete an ingress route.
    pub fn delete_ingress_route(&self, hostname: &str) -> Result<DeleteIngressRouteResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/routes?host={host}");
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteIngressRouteResponse::from_json_value(&val)
    }

    /// `GET /v1/ingress/lookup?host=<hostname>` — resolve a hostname in the ingress directory (admin/edge).
    pub fn lookup_ingress(&self, hostname: &str) -> Result<IngressLookupResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/lookup?host={host}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IngressLookupResponse::from_json_value(&val)
    }

    /// `POST /v1/ingress/domains` — register a custom domain (returns DNS TXT verification token).
    pub fn register_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = "/v1/ingress/domains";
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(host.as_str()));
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    /// `GET /v1/ingress/domains/<hostname>` — inspect custom domain verification status.
    pub fn get_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    /// `POST /v1/ingress/domains/<hostname>/verify` — verify custom domain DNS TXT token (admin-only).
    pub fn verify_ingress_domain(
        &self,
        hostname: &str,
        txt_token: &str,
    ) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}/verify");
        let mut obj = JsonObject::new();
        obj.insert("txt_token".into(), JsonValue::from(txt_token));
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    /// `POST /v1/ingress/domains/<hostname>/revoke` — revoke a custom domain.
    pub fn revoke_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}/revoke");
        let resp = self.http()?.request("POST", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    // ------------------------------------------------------------------
    // M6 Service Bearer Tokens
    // ------------------------------------------------------------------

    /// `POST /v1/services/<service_id>/tokens[?tenant_id=...]` — mint a service-scoped bearer token.
    pub fn issue_service_token(
        &self,
        service_id: &str,
        label: Option<&str>,
        tenant_id: Option<u64>,
    ) -> Result<IssuedServiceToken> {
        let sid = validate_path_segment(service_id, "service_id")?;
        let path = append_tenant_query(format!("/v1/services/{sid}/tokens"), tenant_id)?;
        let mut obj = JsonObject::new();
        if let Some(l) = label {
            obj.insert("label".into(), JsonValue::from(l));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IssuedServiceToken::from_json_value(&val)
    }

    /// `GET /v1/services/<service_id>/tokens[?tenant_id=...]` — list service-scoped bearer tokens.
    pub fn list_service_tokens(
        &self,
        service_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<ServiceTokenList> {
        let sid = validate_path_segment(service_id, "service_id")?;
        let path = append_tenant_query(format!("/v1/services/{sid}/tokens"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ServiceTokenList::from_json_value(&val)
    }

    /// `DELETE /v1/services/<service_id>/tokens/<token_id>[?tenant_id=...]` — revoke one service token.
    pub fn revoke_service_token(
        &self,
        service_id: &str,
        token_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<RevokedServiceToken> {
        let sid = validate_path_segment(service_id, "service_id")?;
        let tid = validate_path_segment(token_id, "token_id")?;
        let path = append_tenant_query(format!("/v1/services/{sid}/tokens/{tid}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RevokedServiceToken::from_json_value(&val)
    }

    /// `POST /v1/service-tokens[?tenant_id=...]` — mint a workspace-scoped bearer token.
    pub fn issue_workspace_service_token(
        &self,
        label: Option<&str>,
        tenant_id: Option<u64>,
    ) -> Result<IssuedServiceToken> {
        let path = append_tenant_query("/v1/service-tokens".to_owned(), tenant_id)?;
        let mut obj = JsonObject::new();
        if let Some(l) = label {
            obj.insert("label".into(), JsonValue::from(l));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IssuedServiceToken::from_json_value(&val)
    }

    /// `GET /v1/service-tokens[?tenant_id=...]` — list workspace-scoped bearer tokens.
    pub fn list_workspace_service_tokens(
        &self,
        tenant_id: Option<u64>,
    ) -> Result<ServiceTokenList> {
        let path = append_tenant_query("/v1/service-tokens".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ServiceTokenList::from_json_value(&val)
    }

    /// `DELETE /v1/service-tokens/<token_id>[?tenant_id=...]` — revoke one workspace token.
    pub fn revoke_workspace_service_token(
        &self,
        token_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<RevokedServiceToken> {
        let tid = validate_path_segment(token_id, "token_id")?;
        let path = append_tenant_query(format!("/v1/service-tokens/{tid}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RevokedServiceToken::from_json_value(&val)
    }

    // -----------------------------------------------------------------------
    // M6 Ingress TLS Certificates & ACME HTTP-01 Challenges
    // -----------------------------------------------------------------------

    /// `PUT /v1/ingress/acme/<hostname>/<token>` — publish an ACME HTTP-01 challenge response.
    pub fn set_acme_http01(
        &self,
        hostname: &str,
        token: &str,
        key_authorization: &str,
    ) -> Result<AcmeChallengeRecord> {
        let host = validate_ingress_segment(hostname, "hostname")?;
        let tok = validate_ingress_segment(token, "token")?;
        if key_authorization.trim().is_empty() {
            return Err(Error::InvalidInput(
                "key_authorization must not be empty".into(),
            ));
        }
        let path = format!("/v1/ingress/acme/{host}/{tok}");
        let mut obj = JsonObject::new();
        obj.insert(
            "key_authorization".into(),
            JsonValue::from(key_authorization),
        );
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PUT", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AcmeChallengeRecord::from_json_value(&val)
    }

    /// `GET /v1/ingress/acme/<hostname>/<token>` — look up an ACME HTTP-01 challenge (admin/edge).
    pub fn lookup_acme_http01(&self, hostname: &str, token: &str) -> Result<AcmeChallengeRecord> {
        let host = validate_ingress_segment(hostname, "hostname")?;
        let tok = validate_ingress_segment(token, "token")?;
        let path = format!("/v1/ingress/acme/{host}/{tok}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AcmeChallengeRecord::from_json_value(&val)
    }

    /// `POST /v1/ingress/certs` — store an ingress TLS certificate (custom domain or admin wildcard).
    pub fn store_ingress_cert(&self, req: &StoreCertificateRequest) -> Result<CertificateMetadata> {
        let path = "/v1/ingress/certs";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateMetadata::from_json_value(&val)
    }

    /// `GET /v1/ingress/certs[?tenant_id=<id>]` — list stored ingress TLS certificate metadata.
    ///
    /// Pass `Some(0)` (`PLATFORM_WILDCARD_TENANT_ID`) as an admin to list platform wildcard
    /// certificates.
    pub fn list_ingress_certs(&self, tenant_id: Option<u64>) -> Result<CertificateList> {
        let path = match tenant_id {
            Some(tid) => format!("/v1/ingress/certs?tenant_id={tid}"),
            None => "/v1/ingress/certs".to_owned(),
        };
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateList::from_json_value(&val)
    }

    /// `GET /v1/ingress/certs/<cert_id>[?tenant_id=<id>]` — fetch metadata for one certificate.
    ///
    /// Pass `Some(0)` (`PLATFORM_WILDCARD_TENANT_ID`) as an admin to fetch a platform wildcard
    /// certificate.
    pub fn get_ingress_cert(
        &self,
        cert_id: u64,
        tenant_id: Option<u64>,
    ) -> Result<CertificateMetadata> {
        if cert_id == 0 {
            return Err(Error::InvalidInput(
                "cert_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = match tenant_id {
            Some(tid) => format!("/v1/ingress/certs/{cert_id}?tenant_id={tid}"),
            None => format!("/v1/ingress/certs/{cert_id}"),
        };
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateMetadata::from_json_value(&val)
    }

    // -----------------------------------------------------------------------
    // Workflows (/v1/workflows, /v1/internal/workflows)
    // -----------------------------------------------------------------------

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

    /// `GET /v1/internal/workflows[?tenant_id=<id>]` — admin-only discovery of all workflow
    /// definitions across tenants (or filtered to one `tenant_id`).
    pub fn list_internal_workflows(&self, tenant_id: Option<u64>) -> Result<WorkflowListResponse> {
        let path = append_tenant_query("/v1/internal/workflows".to_owned(), tenant_id)?;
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

    /// `POST /v1/workflows/<name>/runs/<run_id>/runner[?tenant_id=<id>]` — claim runner ownership
    /// for a workflow run at the given attempt.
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
            format!("/v1/workflows/{name}/runs/{run_id}/runner"),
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

    /// `POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>[?tenant_id=<id>]` — record or
    /// advance a durable step checkpoint on a running workflow.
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
            format!("/v1/workflows/{name}/runs/{run_id}/steps/{step_key}"),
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

pub(crate) fn append_tenant_query(path: String, tenant_id: Option<u64>) -> Result<String> {
    match tenant_id {
        None => Ok(path),
        Some(0) => Err(Error::InvalidInput(
            "tenant_id must be a non-zero unsigned integer".into(),
        )),
        Some(tid) => Ok(format!("{path}?tenant_id={tid}")),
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
    if text.starts_with('{') {
        let val = parse_json(text)?;
        SandboxInfo::from_json_value(&val)
    } else {
        SandboxInfo::from_kv_text(text)
    }
}

fn is_sandbox_not_running_code(code: &str) -> bool {
    matches!(
        code,
        "sandbox_exited"
            | "sandbox_not_ready"
            | "job_not_placed"
            | "worker_job_not_found"
            | "stale_placement"
            | "not_running"
    )
}

fn parse_ascii_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

pub(crate) fn ensure_success(path: &str, resp: &HttpResponse, ok_statuses: &[u16]) -> Result<()> {
    ensure_success_with(path, resp, ok_statuses, false)
}

fn ensure_exec_success(path: &str, resp: &HttpResponse, ok_statuses: &[u16]) -> Result<()> {
    ensure_success_with(path, resp, ok_statuses, true)
}

fn ensure_success_with(
    path: &str,
    resp: &HttpResponse,
    ok_statuses: &[u16],
    is_exec: bool,
) -> Result<()> {
    if ok_statuses.contains(&resp.status) {
        return Ok(());
    }

    let raw_body = String::from_utf8_lossy(&resp.body).trim().to_owned();
    let (error_code, message, timeout_ms) =
        extract_error_fields(&raw_body, resp.header("content-type"));

    // Match by structured `error.code` first, then fall back to HTTP status.
    if let Some(code) = error_code.as_deref() {
        match code {
            "exec_timeout" => {
                return Err(Error::ExecTimeout {
                    status: resp.status,
                    code: error_code,
                    message,
                    timeout_ms,
                    body: raw_body,
                });
            }
            c if is_sandbox_not_running_code(c) => {
                return Err(Error::SandboxNotRunning {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "exec_limit" => {
                return Err(Error::ExecLimit {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "payload_too_large" if is_exec => {
                return Err(Error::ExecLimit {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            // The API reuses `exec_failed` on HTTP 500 for unexpected errnos; only 422 means
            // the guest could not start the command.
            "exec_failed" if resp.status == 422 => {
                return Err(Error::ExecFailed {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "exec_busy" => {
                let retry_after_s = resp
                    .header("retry-after")
                    .and_then(|v| parse_ascii_u64(v.trim()));
                return Err(Error::ExecBusy {
                    status: resp.status,
                    code: error_code,
                    message,
                    retry_after_s,
                    body: raw_body,
                });
            }
            _ => {}
        }
    }

    match resp.status {
        404 => Err(Error::NotFound {
            path: path.to_owned(),
            message,
        }),
        409 if error_code.as_deref() == Some("revision_conflict") => {
            let next_revision = extract_conflict_next_revision(&raw_body, &message);
            Err(Error::RevisionConflict {
                path: path.to_owned(),
                message,
                next_revision,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_conflict") => {
            let current = extract_tunnel_conflict_current(&raw_body)?;
            Err(Error::TunnelConflict {
                path: path.to_owned(),
                message,
                current,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_generation_conflict") => {
            let current = extract_tunnel_generation_conflict_current(&raw_body)?;
            Err(Error::TunnelGenerationConflict {
                path: path.to_owned(),
                message,
                current,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_not_token_auth") => {
            Err(Error::TunnelNotTokenAuth {
                path: path.to_owned(),
                message,
            })
        }
        409 if error_code.as_deref() == Some("too_many_tunnels") => Err(Error::TunnelLimit {
            path: path.to_owned(),
            status: 409,
            error: "too_many_tunnels".into(),
            message,
        }),
        413 if is_exec => Err(Error::ExecLimit {
            status: 413,
            code: error_code,
            message,
            body: raw_body,
        }),
        501 => Err(Error::NotImplemented {
            path: path.to_owned(),
            message,
        }),
        status => Err(Error::HttpStatus {
            status,
            error: error_code,
            message,
            body: raw_body,
        }),
    }
}

fn extract_tunnel_conflict_current(body: &str) -> Result<crate::tunnels::TunnelCurrent> {
    if !body.starts_with('{') {
        return Err(Error::Protocol(
            "HTTP 409 tunnel_conflict response missing JSON body with `current`".into(),
        ));
    }
    let val = parse_json(body)?;
    let obj = val.as_object().ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_conflict response must be a JSON object".into())
    })?;
    let raw_current = obj.get("current").ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_conflict response missing `current` object".into())
    })?;
    crate::tunnels::TunnelCurrent::from_json_value(raw_current)
}

fn extract_tunnel_generation_conflict_current(
    body: &str,
) -> Result<crate::tunnels::TunnelGenerationCurrent> {
    if !body.starts_with('{') {
        return Err(Error::Protocol(
            "HTTP 409 tunnel_generation_conflict response missing JSON body with `current`".into(),
        ));
    }
    let val = parse_json(body)?;
    let obj = val.as_object().ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_generation_conflict response must be a JSON object".into())
    })?;
    let raw_current = obj.get("current").ok_or_else(|| {
        Error::Protocol(
            "HTTP 409 tunnel_generation_conflict response missing `current` object".into(),
        )
    })?;
    crate::tunnels::TunnelGenerationCurrent::from_json_value(raw_current)
}

fn extract_conflict_next_revision(body: &str, message: &str) -> Option<u64> {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        for key in ["next_revision", "actual_revision", "revision"] {
            if let Some(n) = obj.get(key).and_then(JsonValue::as_u64)
                && n >= 1
            {
                return Some(n);
            }
        }
    }
    let marker = "next revision is ";
    if let Some(idx) = message.find(marker) {
        let rest = &message[idx + marker.len()..];
        let end = rest.bytes().take_while(u8::is_ascii_digit).count();
        let at_boundary = rest[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if end > 0
            && end <= 20
            && at_boundary
            && let Ok(n) = rest[..end].parse::<u64>()
            && n >= 1
        {
            return Some(n);
        }
    }
    None
}

fn extract_error_fields(
    body: &str,
    _content_type: Option<&str>,
) -> (Option<String>, String, Option<u64>) {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .or_else(|| obj.get("code"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let msg = obj
            .get("message")
            .or_else(|| obj.get("detail"))
            .or_else(|| obj.get("error"))
            .and_then(JsonValue::as_str)
            .unwrap_or(body)
            .to_owned();
        let timeout_ms = obj.get("timeout_ms").and_then(JsonValue::as_u64);
        return (code, msg, timeout_ms);
    }
    if body.contains('=') {
        let kv = parse_kv_lines(body);
        if let Some(err) = kv.get("error") {
            let msg = kv.get("message").cloned().unwrap_or_else(|| err.clone());
            let timeout_ms = kv.get("timeout_ms").and_then(|v| parse_ascii_u64(v));
            return (Some(err.clone()), msg, timeout_ms);
        }
    }
    (None, body.to_owned(), None)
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
