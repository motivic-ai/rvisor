pub mod admin;
pub mod config;
pub mod errors;
pub mod sandboxes;
pub mod workflows;

use std::sync::Arc;
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_protocol::constraints::{AttachTicketRequest, AttachTicketResponse};
use rvisor_rpc::edge::{ExecStreamChunk, ExecStreamRequest};

use crate::error::{Error, Result};
use crate::http::{HttpTransport, ParsedBaseUrl};
use crate::ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
    validate_ingress_segment,
};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::rpc::{RpcSettings, RpcTransport, is_rpc_url};
use crate::types::{
    AliasBinding, AliasListResponse, CustomDomainRecord, DeleteAliasResponse,
    DeleteIngressRouteResponse, ENV_API_URL, ENV_RPC_URL, HealthStatus, IngressRouteRecord,
    IssuedServiceToken, PublicQuotasResponse, RevokedServiceToken, ServiceTokenList,
    UpsertIngressRouteRequest, attach_ticket_request_to_json, attach_ticket_response_from_json,
    validate_path_segment,
};

pub use admin::AdminClient;
pub use config::{
    ClientConfig, read_api_key_file, resolve_api_key_from_env, resolve_api_key_with,
    resolve_api_url_from_env, resolve_api_url_with, resolve_internal_url_from_env,
    resolve_internal_url_with,
};
pub(crate) use errors::ensure_success;
pub use sandboxes::Sandbox;

struct ClientInner {
    http: Option<HttpTransport>,
    rpc: Option<RpcTransport>,
}

/// Typed synchronous client for the public rvisor `/v1/*` API: `RVRP` for the sandbox
/// lifecycle when configured, HTTP/1.1 for everything else.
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

    /// Access operator and admin `/internal/v1/*` APIs using this client's transport and credentials.
    ///
    /// Note: in production dual-listener deployments, construct [`AdminClient`] against
    /// `RVISOR_INTERNAL_URL` via [`AdminClient::from_env`] or [`AdminClient::connect`].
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
        req.job_id = id.to_string();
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

    /// `GET /v1/quotas` — fetch the authenticated workspace's clean public quota view.
    pub fn quotas(&self) -> Result<PublicQuotasResponse> {
        let path = "/v1/quotas";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        PublicQuotasResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<id>/attach-ticket`
    pub fn issue_attach_ticket(
        &self,
        id: JobId,
        req: &AttachTicketRequest,
    ) -> Result<AttachTicketResponse> {
        let path = format!("/v1/sandboxes/{id}/attach-ticket");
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

    // ------------------------------------------------------------------
    // Public Ingress Routes, Custom Domains, ACME & Certificates (/v1/ingress/*)
    // ------------------------------------------------------------------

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

    /// `POST /v1/ingress/domains/<hostname>/revoke` — revoke a custom domain.
    pub fn revoke_ingress_domain(&self, hostname: &str) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/v1/ingress/domains/{host}/revoke");
        let resp = self.http()?.request("POST", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CustomDomainRecord::from_json_value(&val)
    }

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

    /// `POST /v1/ingress/certs` — store an ingress TLS certificate (server assigns `cert-*`).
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
    pub fn list_ingress_certs(&self, tenant_id: Option<u64>) -> Result<CertificateList> {
        let path = append_tenant_query("/v1/ingress/certs".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateList::from_json_value(&val)
    }

    /// `GET /v1/ingress/certs/<cert_id>[?tenant_id=<id>]` — fetch metadata for one certificate (`cert-*`).
    pub fn get_ingress_cert(
        &self,
        cert_id: &str,
        tenant_id: Option<u64>,
    ) -> Result<CertificateMetadata> {
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_CERT, cert_id)
            .map_err(|e| Error::InvalidInput(format!("invalid cert_id `{cert_id}`: {e}")))?;
        let path = append_tenant_query(format!("/v1/ingress/certs/{cert_id}"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateMetadata::from_json_value(&val)
    }

    // ------------------------------------------------------------------
    // Service Bearer Tokens (/v1/services/*/tokens, /v1/service-tokens)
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
