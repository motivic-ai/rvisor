use crate::client::{Client, ClientConfig, append_tenant_query, ensure_success};
use crate::error::{Error, Result};
use crate::http::HttpTransport;
use crate::ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
    validate_ingress_segment,
};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::types::{
    ApiKeyMetadata, CreateTenantRequest, CustomDomainRecord, DeleteIngressRouteResponse,
    FrontendQuotasResponse, FrontendSandboxResponse, FrontendSandboxesResponse,
    FrontendWorkersResponse, IngressLookupResponse, IngressRouteRecord, IssuedApiKey,
    IssuedServiceToken, RevokedServiceToken, ServiceTokenList, TenantQuotaSnapshot, TenantRecord,
    UpsertIngressRouteRequest, WorkerInfo, validate_path_segment,
};
use crate::workflows::WorkflowListResponse;
use rvisor_protocol::JobId;

/// Operator and admin client for rvisor fleet, tenant, ingress, token, and internal APIs.
#[derive(Clone)]
pub struct AdminClient {
    client: Client,
}

impl AdminClient {
    /// Create an admin client from explicit [`ClientConfig`].
    pub fn new(config: ClientConfig) -> Result<Self> {
        Ok(Self {
            client: Client::new(config)?,
        })
    }

    /// Create an admin client using environment variables.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            client: Client::from_env()?,
        })
    }

    /// Create an admin client targeting `base_url` with default timeouts.
    pub fn connect(base_url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            client: Client::connect(base_url)?,
        })
    }

    /// Wrap an existing [`Client`] as an [`AdminClient`].
    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    /// Borrow the underlying [`Client`].
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Return the configured base URL.
    pub fn base_url(&self) -> &str {
        self.client.base_url()
    }

    pub(crate) fn http(&self) -> Result<&HttpTransport> {
        self.client.http()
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

    /// `GET /v1/frontend/sandboxes` — read-only JSON display summary of sandboxes.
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
        let path = append_tenant_query("/v1/frontend/quotas".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FrontendQuotasResponse::from_json_value(&val)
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
    // Service Bearer Tokens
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
    // Ingress TLS Certificates & ACME HTTP-01 Challenges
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

    /// `GET /v1/internal/workflows[?tenant_id=<id>]` — admin-only discovery of all workflow
    /// definitions across tenants (or filtered to one `tenant_id`).
    pub fn list_internal_workflows(&self, tenant_id: Option<u64>) -> Result<WorkflowListResponse> {
        let path = append_tenant_query("/v1/internal/workflows".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowListResponse::from_json_value(&val)
    }
}
