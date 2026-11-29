use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::console::{AttachOptions, CONSOLE_PROTOCOL, ConsoleSession, SandboxOutput};
use crate::error::{Error, Result};
use crate::http::{HttpResponse, HttpTransport, ParsedBaseUrl};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::types::{
    AliasBinding, AliasListResponse, ApiKeyMetadata, CreateSandboxRequest, CreateTenantRequest,
    CustomDomainRecord, DeleteAliasResponse, DeleteIngressRouteResponse, ENV_API_KEY, ENV_API_URL,
    ENV_GATEWAY_URL, ENV_PLATFORM_GATEWAY_URL, ExecRequest, ExecResponse, ForkRequest,
    FrontendQuotasResponse, FrontendSandboxResponse, FrontendSandboxesResponse,
    FrontendWorkersResponse, HealthResponse, IngressLookupResponse, IngressRouteRecord,
    IssuedApiKey, SandboxInfo, SnapshotRequest, SnapshotResponse, TenantQuotaSnapshot,
    TenantRecord, TerminateOutcome, TerminateResponse, UpsertIngressRouteRequest, WaitOptions,
    WorkerInfo, encode_hex, format_job_id, generate_request_id, parse_kv_lines,
    validate_path_segment,
};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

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
pub fn resolve_api_key_with<F>(mut get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    get_var(ENV_API_KEY).and_then(|val| {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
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
        }
    }

    /// Construct configuration from canonical environment variables:
    /// `RVISOR_API_URL` (fallback `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`)
    /// and optional `RVISOR_API_KEY`.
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
    pub fn from_env_with<F>(
        mut get_var: F,
        url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let base_url = match url_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => u.to_owned(),
            None => resolve_api_url_with(&mut get_var).ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "API URL not configured; set {ENV_API_URL} (or {ENV_GATEWAY_URL} / {ENV_PLATFORM_GATEWAY_URL}) or pass --url"
                ))
            })?,
        };
        let api_key = match api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => Some(k.to_owned()),
            None => resolve_api_key_with(&mut get_var),
        };
        Ok(Self {
            base_url,
            api_key,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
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
}

/// Typed synchronous HTTP/1.1 client for the rvisor HTTP API v1.
pub struct Client {
    transport: HttpTransport,
}

impl Client {
    /// Create a new client from explicit [`ClientConfig`].
    pub fn new(config: ClientConfig) -> Result<Self> {
        let parsed = ParsedBaseUrl::parse(&config.base_url)?;
        let transport = HttpTransport::new(
            parsed,
            config.api_key,
            config.connect_timeout,
            config.request_timeout,
            config.keep_alive,
        )?;
        Ok(Self { transport })
    }

    /// Create a new client using canonical environment variables.
    pub fn from_env() -> Result<Self> {
        Self::new(ClientConfig::from_env()?)
    }

    /// Create a new client targeting `base_url` with default timeouts.
    pub fn connect(base_url: impl Into<String>) -> Result<Self> {
        Self::new(ClientConfig::new(base_url))
    }

    /// Return the normalized base URL configured on this client.
    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    /// `GET /healthz`
    pub fn health(&self) -> Result<HealthResponse> {
        let path = "/healthz";
        let resp = self.transport.request("GET", path, &[], None)?;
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

    /// `POST /v1/sandboxes`
    ///
    /// Automatically generates a fresh 16-byte `request_id` if none was set on `req`,
    /// sending it both in the JSON payload and as the `Idempotency-Key` header.
    pub fn create_sandbox(&self, req: &CreateSandboxRequest) -> Result<SandboxInfo> {
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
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
            .transport
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/sandboxes/<shard>:<sequence>`
    pub fn get_sandbox(&self, id: JobId) -> Result<SandboxInfo> {
        let path = format!("/v1/sandboxes/{}", format_job_id(id));
        let resp = self.transport.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/sandboxes`
    ///
    /// Accepts both `{"sandboxes":[...]}` and bare JSON array `[...]`.
    pub fn list_sandboxes(&self) -> Result<Vec<SandboxInfo>> {
        let path = "/v1/sandboxes";
        let resp = self.transport.request("GET", path, &[], None)?;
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
        let resp = self.transport.request("GET", path, &[], None)?;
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

    /// `POST /v1/sandboxes/<shard>:<sequence>/terminate`
    pub fn terminate_sandbox(&self, id: JobId, grace_ms: Option<u64>) -> Result<TerminateResponse> {
        let path = format!("/v1/sandboxes/{}/terminate", format_job_id(id));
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
            .transport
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

    /// `GET /v1/sandboxes/<shard>:<sequence>/attach`, upgraded to `rvisor-console/1`.
    ///
    /// The session owns its own connection. A sandbox without a console or not yet placed
    /// answers `409`; a server without the route answers `404` or `501`.
    pub fn attach_console(&self, id: JobId, options: &AttachOptions) -> Result<ConsoleSession> {
        let path = format!(
            "/v1/sandboxes/{}/attach?offset={}&kill_on_close={}",
            format_job_id(id),
            options.offset,
            u8::from(options.kill_on_close)
        );
        match self.transport.upgrade(&path, CONSOLE_PROTOCOL)? {
            Ok(reader) => ConsoleSession::new(reader),
            Err(resp) => {
                ensure_success(&path, &resp, &[])?;
                Err(Error::Protocol(format!(
                    "HTTP {} instead of switching protocols",
                    resp.status
                )))
            }
        }
    }

    /// `GET /v1/sandboxes/<shard>:<sequence>/output?offset=<n>`: what the sandbox wrote, from
    /// `offset`, while it runs and after it exits for as long as the worker remembers it.
    pub fn sandbox_output(&self, id: JobId, offset: u64) -> Result<SandboxOutput> {
        let path = format!("/v1/sandboxes/{}/output?offset={offset}", format_job_id(id));
        let resp = self.transport.request("GET", &path, &[], None)?;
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

    /// Poll `GET /v1/sandboxes/<id>` until the sandbox reports a terminal exit state
    /// or `options.timeout` expires.
    pub fn wait_for_exit(&self, id: JobId, options: WaitOptions) -> Result<SandboxInfo> {
        let deadline = options.timeout.map(|d| Instant::now() + d);
        let poll_interval = if options.poll_interval.is_zero() {
            Duration::from_millis(10)
        } else {
            options.poll_interval
        };

        loop {
            let info = self.get_sandbox(id)?;
            if info.is_exited() {
                return Ok(info);
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Err(Error::Timeout(format!(
                        "sandbox {} did not exit within {:?}",
                        format_job_id(id),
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

    /// `POST /v1/sandboxes/<shard>:<sequence>/exec` (M2+; returns [`Error::NotImplemented`] on `501`).
    pub fn exec_sandbox(&self, id: JobId, req: &ExecRequest) -> Result<ExecResponse> {
        let path = format!("/v1/sandboxes/{}/exec", format_job_id(id));
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .transport
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ExecResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<shard>:<sequence>/snapshot` (M2+; returns [`Error::NotImplemented`] on `501`).
    pub fn snapshot_sandbox(&self, id: JobId, req: &SnapshotRequest) -> Result<SnapshotResponse> {
        let path = format!("/v1/sandboxes/{}/snapshot", format_job_id(id));
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .transport
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        SnapshotResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<shard>:<sequence>/fork` (M3+; returns [`Error::NotImplemented`] on `501`).
    pub fn fork_sandbox(&self, id: JobId, req: &ForkRequest) -> Result<SandboxInfo> {
        let path = format!("/v1/sandboxes/{}/fork", format_job_id(id));
        let request_id = req.request_id.unwrap_or_else(generate_request_id);
        let idempotency_key = encode_hex(&request_id);
        let payload = req.to_json_value(request_id).to_json_string();
        let headers = [
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idempotency_key.as_str()),
        ];
        let resp = self
            .transport
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        parse_sandbox_response(&resp)
    }

    /// `GET /v1/frontend/sandboxes` — read-only JSON display summary of sandboxes (Issue #98 / M5).
    pub fn frontend_sandboxes(&self) -> Result<FrontendSandboxesResponse> {
        let path = "/v1/frontend/sandboxes";
        let resp = self.transport.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendSandboxesResponse::from_json_value(&val)
    }

    /// `GET /v1/frontend/sandboxes/<shard>:<sequence>` — read-only JSON display view of one sandbox.
    pub fn frontend_sandbox(&self, id: JobId) -> Result<FrontendSandboxResponse> {
        let path = format!("/v1/frontend/sandboxes/{}", format_job_id(id));
        let resp = self.transport.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendSandboxResponse::from_json_value(&val)
    }

    /// `GET /v1/frontend/workers` — read-only JSON display summary of workers.
    pub fn frontend_workers(&self) -> Result<FrontendWorkersResponse> {
        let path = "/v1/frontend/workers";
        let resp = self.transport.request("GET", path, &[], None)?;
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
        let resp = self.transport.request("GET", &path, &[], None)?;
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
        let resp = self.transport.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AliasListResponse::from_json_value(&val)
    }

    /// `GET /v1/aliases/<alias>` — inspect one alias binding.
    pub fn get_alias(&self, alias: &str) -> Result<AliasBinding> {
        let seg = validate_path_segment(alias, "alias")?;
        let path = format!("/v1/aliases/{seg}");
        let resp = self.transport.request("GET", &path, &[], None)?;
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
        obj.insert("job_id".into(), JsonValue::from(format_job_id(job_id)));
        if let Some(nid) = network_id {
            obj.insert("network_id".into(), JsonValue::from(nid));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .transport
            .request("PUT", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AliasBinding::from_json_value(&val)
    }

    /// `DELETE /v1/aliases/<alias>` — remove an alias binding.
    pub fn delete_alias(&self, alias: &str) -> Result<DeleteAliasResponse> {
        let seg = validate_path_segment(alias, "alias")?;
        let path = format!("/v1/aliases/{seg}");
        let resp = self.transport.request("DELETE", &path, &[], None)?;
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
            .transport
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantRecord::from_json_value(&val)
    }

    /// `GET /v1/tenants` — list visible tenants.
    pub fn list_tenants(&self) -> Result<Vec<TenantRecord>> {
        let path = "/v1/tenants";
        let resp = self.transport.request("GET", path, &[], None)?;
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
        let resp = self.transport.request("GET", &path, &[], None)?;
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
            .transport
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
        let resp = self.transport.request("GET", &path, &[], None)?;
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
        let resp = self.transport.request("GET", &path, &[], None)?;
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
            .transport
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IngressRouteRecord::from_json_value(&val)
    }

    /// `DELETE /v1/ingress/routes?host=<hostname>` — delete an ingress route.
    pub fn delete_ingress_route(&self, hostname: &str) -> Result<DeleteIngressRouteResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/routes?host={host}");
        let resp = self.transport.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteIngressRouteResponse::from_json_value(&val)
    }

    /// `GET /v1/ingress/lookup?host=<hostname>` — resolve a hostname in the ingress directory (admin/edge).
    pub fn lookup_ingress(&self, hostname: &str) -> Result<IngressLookupResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/lookup?host={host}");
        let resp = self.transport.request("GET", &path, &[], None)?;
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
            .transport
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    /// `GET /v1/ingress/domains/<hostname>` — inspect custom domain verification status.
    pub fn get_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}");
        let resp = self.transport.request("GET", &path, &[], None)?;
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
            .transport
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

    /// `POST /v1/ingress/domains/<hostname>/revoke` — revoke a custom domain.
    pub fn revoke_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}/revoke");
        let resp = self.transport.request("POST", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }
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

fn ensure_success(path: &str, resp: &HttpResponse, ok_statuses: &[u16]) -> Result<()> {
    if ok_statuses.contains(&resp.status) {
        return Ok(());
    }

    let raw_body = String::from_utf8_lossy(&resp.body).trim().to_owned();
    let (error_code, message) = extract_error_fields(&raw_body, resp.header("content-type"));

    match resp.status {
        404 => Err(Error::NotFound {
            path: path.to_owned(),
            message,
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

fn extract_error_fields(body: &str, _content_type: Option<&str>) -> (Option<String>, String) {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let msg = obj
            .get("message")
            .or_else(|| obj.get("detail"))
            .or_else(|| obj.get("error"))
            .and_then(JsonValue::as_str)
            .unwrap_or(body)
            .to_owned();
        return (code, msg);
    }
    if body.contains('=') {
        let kv = parse_kv_lines(body);
        if let Some(err) = kv.get("error") {
            let msg = kv.get("message").cloned().unwrap_or_else(|| err.clone());
            return (Some(err.clone()), msg);
        }
    }
    (None, body.to_owned())
}
