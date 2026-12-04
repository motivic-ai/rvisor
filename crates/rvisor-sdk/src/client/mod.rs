pub mod admin;
pub mod config;
pub mod errors;
pub mod sandboxes;
pub mod workflows;

use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_protocol::constraints::{
    AttachTicketRequest, AttachTicketResponse, VERSION_ENDPOINT_PATH,
    X_RVISOR_BINARY_VERSION_HEADER,
};
use rvisor_rpc::edge::{ExecStreamChunk, ExecStreamRequest};

use crate::error::{Error, Result};
use crate::http::{HttpTransport, ParsedBaseUrl};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::rpc::{RpcSettings, RpcTransport, is_rpc_url};
use crate::types::{
    AliasBinding, AliasListResponse, DeleteAliasResponse, ENV_API_URL, ENV_RPC_URL, HealthStatus,
    VersionInfo, attach_ticket_request_to_json, attach_ticket_response_from_json,
    validate_path_segment,
};

pub use admin::AdminClient;
pub use config::{
    ClientConfig, read_api_key_file, resolve_api_key_from_env, resolve_api_key_with,
    resolve_api_url_from_env, resolve_api_url_with,
};
pub(crate) use errors::ensure_success;
pub use sandboxes::Sandbox;

struct ClientInner {
    http: Option<HttpTransport>,
    rpc: Option<RpcTransport>,
}

/// Typed synchronous client for the rvisor API: `RVRP` for the sandbox lifecycle when
/// configured, HTTP/1.1 for everything else.
#[derive(Clone)]
pub struct Client {
    inner: Arc<ClientInner>,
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
        Ok(Self {
            inner: Arc::new(ClientInner { http, rpc }),
        })
    }

    /// Create a new client using environment variables.
    pub fn from_env() -> Result<Self> {
        Self::new(ClientConfig::from_env()?)
    }

    /// Create a new client targeting `base_url` with default timeouts.
    pub fn connect(base_url: impl Into<String>) -> Result<Self> {
        Self::new(ClientConfig::new(base_url))
    }

    /// Return the normalized base URL configured on this client (the RVRP URL when RPC-only).
    pub fn base_url(&self) -> &str {
        match (&self.inner.http, &self.inner.rpc) {
            (Some(h), _) => h.base_url(),
            (None, Some(r)) => r.url(),
            (None, None) => "",
        }
    }

    /// The `rvrp://` / `rvrps://` URL serving sandbox lifecycle calls, if any.
    pub fn rpc_url(&self) -> Option<&str> {
        self.inner.rpc.as_ref().map(RpcTransport::url)
    }

    /// Construct an ergonomic handle for a single sandbox.
    pub fn sandbox(&self, id: JobId) -> Sandbox<'_> {
        Sandbox::new(self, id)
    }

    /// Access operator and admin APIs using this client's transport and credentials.
    pub fn admin(&self) -> AdminClient {
        AdminClient::from_client(self.clone())
    }

    pub(crate) fn has_http(&self) -> bool {
        self.inner.http.is_some()
    }

    pub(crate) fn rpc_opt(&self) -> Option<&RpcTransport> {
        self.inner.rpc.as_ref()
    }

    pub(crate) fn http(&self) -> Result<&HttpTransport> {
        self.inner.http.as_ref().ok_or_else(|| {
            Error::InvalidConfig(format!(
                "this call needs an HTTP API URL ({ENV_API_URL}); the client only has RVRP endpoint `{}`",
                self.base_url()
            ))
        })
    }

    fn rpc(&self) -> Result<&RpcTransport> {
        self.inner.rpc.as_ref().ok_or_else(|| {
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
    pub fn health(&self) -> Result<HealthStatus> {
        if self.inner.http.is_none() {
            self.ping()?;
            return Ok(HealthStatus {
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
            Ok(HealthStatus { status })
        } else if text.is_empty() || text.eq_ignore_ascii_case("ok") {
            Ok(HealthStatus {
                status: "ok".to_owned(),
            })
        } else {
            Ok(HealthStatus {
                status: text.to_owned(),
            })
        }
    }

    /// `GET /v1/version`
    pub fn version(&self) -> Result<VersionInfo> {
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
            VersionInfo::from_json_value(&val, header_tag)
        } else {
            VersionInfo::from_text(text, header_tag)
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

pub(crate) fn append_tenant_query_allow_zero(path: String, tenant_id: Option<u64>) -> String {
    match tenant_id {
        None => path,
        Some(tid) => format!("{path}?tenant_id={tid}"),
    }
}
