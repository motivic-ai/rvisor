use rvisor_protocol::constraints::X_RVISOR_BINARY_VERSION_HEADER;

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
    IngressLookupResponse, IngressRouteRecord, IssuedApiKey, TenantQuotaSnapshot, TenantRecord,
    UpsertIngressRouteRequest, VersionInfo, WorkerInfo, validate_path_segment,
};
use crate::workflows::WorkflowListResponse;

/// Operator and admin client for rvisor's dedicated internal listener (`/internal/v1/*`).
///
/// Constructed from `RVISOR_INTERNAL_URL` via [`AdminClient::from_env`] or an explicit
/// internal URL via [`AdminClient::connect`] / [`AdminClient::new`].
#[derive(Clone)]
pub struct AdminClient {
    client: Client,
}

impl AdminClient {
    /// Create an admin client from explicit [`ClientConfig`] (targeting the internal listener).
    pub fn new(config: ClientConfig) -> Result<Self> {
        Ok(Self {
            client: Client::new(config)?,
        })
    }

    /// Create an admin client using `RVISOR_INTERNAL_URL` and `RVISOR_API_KEY` / `RVISOR_API_KEY_FILE`.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            client: Client::new(ClientConfig::from_env_internal()?)?,
        })
    }

    /// Create an admin client targeting `internal_url` with default timeouts.
    pub fn connect(internal_url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            client: Client::connect(internal_url)?,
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

    /// `GET /internal/v1/version`
    pub fn version(&self) -> Result<VersionInfo> {
        let path = "/internal/v1/version";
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

    /// `GET /internal/v1/workers`
    pub fn list_workers(&self) -> Result<Vec<WorkerInfo>> {
        let path = "/internal/v1/workers";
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

    /// `POST /internal/v1/tenants` — create a tenant (admin-only).
    pub fn create_tenant(&self, req: &CreateTenantRequest) -> Result<TenantRecord> {
        let path = "/internal/v1/tenants";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantRecord::from_json_value(&val)
    }

    /// `GET /internal/v1/tenants` — list visible tenants.
    pub fn list_tenants(&self) -> Result<Vec<TenantRecord>> {
        let path = "/internal/v1/tenants";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /internal/v1/tenants".into())
        })?;
        obj.get("tenants")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `tenants` array".into()))?
            .iter()
            .map(TenantRecord::from_json_value)
            .collect()
    }

    /// `GET /internal/v1/tenants/<tenant_id>` — fetch one tenant record and its API key metadata.
    pub fn get_tenant(&self, tenant_id: u64) -> Result<TenantRecord> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/internal/v1/tenants/{tenant_id}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantRecord::from_json_value(&val)
    }

    /// `POST /internal/v1/tenants/<tenant_id>/keys` — issue or register a tenant API key (admin-only).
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
        let path = format!("/internal/v1/tenants/{tenant_id}/keys");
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

    /// `GET /internal/v1/tenants/<tenant_id>/keys` — list API key metadata for a tenant.
    pub fn list_tenant_keys(&self, tenant_id: u64) -> Result<Vec<ApiKeyMetadata>> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/internal/v1/tenants/{tenant_id}/keys");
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

    /// `GET /internal/v1/tenants/<tenant_id>/quotas` — fetch live per-shard quota snapshot for one tenant.
    pub fn get_tenant_quotas(&self, tenant_id: u64) -> Result<TenantQuotaSnapshot> {
        if tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let path = format!("/internal/v1/tenants/{tenant_id}/quotas");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TenantQuotaSnapshot::from_json_value(&val)
    }

    /// `POST /internal/v1/ingress/routes` — upsert a shared-address ingress route (internal listener).
    pub fn upsert_ingress_route(
        &self,
        req: &UpsertIngressRouteRequest,
    ) -> Result<IngressRouteRecord> {
        let path = "/internal/v1/ingress/routes";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IngressRouteRecord::from_json_value(&val)
    }

    /// `DELETE /internal/v1/ingress/routes?host=<hostname>` — delete an ingress route (internal listener).
    pub fn delete_ingress_route(&self, hostname: &str) -> Result<DeleteIngressRouteResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/internal/v1/ingress/routes?host={host}");
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteIngressRouteResponse::from_json_value(&val)
    }

    /// `GET /internal/v1/ingress/lookup?host=<hostname>` — resolve a hostname in the ingress directory.
    pub fn lookup_ingress(&self, hostname: &str) -> Result<IngressLookupResponse> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/internal/v1/ingress/lookup?host={host}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        IngressLookupResponse::from_json_value(&val)
    }

    /// `POST /internal/v1/ingress/domains/<hostname>/verify` — verify custom domain DNS TXT token (admin-only).
    pub fn verify_ingress_domain(
        &self,
        hostname: &str,
        txt_token: &str,
    ) -> Result<CustomDomainRecord> {
        let host = validate_path_segment(hostname, "hostname")?;
        let path = format!("/internal/v1/ingress/domains/{host}/verify");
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

    /// `GET /internal/v1/ingress/acme/<hostname>/<token>` — look up an ACME HTTP-01 challenge (admin/edge).
    pub fn lookup_acme_http01(&self, hostname: &str, token: &str) -> Result<AcmeChallengeRecord> {
        let host = validate_ingress_segment(hostname, "hostname")?;
        let tok = validate_ingress_segment(token, "token")?;
        let path = format!("/internal/v1/ingress/acme/{host}/{tok}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        AcmeChallengeRecord::from_json_value(&val)
    }

    /// `POST /internal/v1/ingress/wildcard-certs` — store a platform wildcard TLS certificate (server assigns `cert-*`).
    pub fn store_wildcard_cert(
        &self,
        req: &StoreCertificateRequest,
    ) -> Result<CertificateMetadata> {
        let path = "/internal/v1/ingress/wildcard-certs";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateMetadata::from_json_value(&val)
    }

    /// `GET /internal/v1/ingress/wildcard-certs` — list platform wildcard TLS certificates.
    pub fn list_wildcard_certs(&self) -> Result<CertificateList> {
        let path = "/internal/v1/ingress/wildcard-certs";
        let resp = self.http()?.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let mut list = CertificateList::from_json_value(&val)?;
        if val.as_object().and_then(|o| o.get("tenant_id")).is_none() {
            list.tenant_id = 0;
        }
        Ok(list)
    }

    /// `GET /internal/v1/ingress/wildcard-certs/<cert_id>` — fetch one platform wildcard certificate (`cert-*`).
    pub fn get_wildcard_cert(&self, cert_id: &str) -> Result<CertificateMetadata> {
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_CERT, cert_id)
            .map_err(|e| Error::InvalidInput(format!("invalid cert_id `{cert_id}`: {e}")))?;
        let path = format!("/internal/v1/ingress/wildcard-certs/{cert_id}");
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CertificateMetadata::from_json_value(&val)
    }

    /// `GET /internal/v1/workflows[?tenant_id=<id>]` — admin-only discovery of all workflow
    /// definitions across tenants (or filtered to one `tenant_id`).
    pub fn list_internal_workflows(&self, tenant_id: Option<u64>) -> Result<WorkflowListResponse> {
        let path = append_tenant_query("/internal/v1/workflows".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        WorkflowListResponse::from_json_value(&val)
    }
}
