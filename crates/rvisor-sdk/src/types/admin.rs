use std::fmt;

use rvisor_protocol::JobId;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};
use crate::types::frontend::TierQuotaConfig;
use crate::types::ids::{parse_job_id, validate_path_segment};

/// A tenant-scoped sandbox alias binding from `/v1/aliases`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasBinding {
    pub alias: String,
    pub tenant_id: u64,
    pub network_id: u64,
    pub job_id: JobId,
    pub updated_at_unix_ms: u64,
}

impl AliasBinding {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("alias".into(), JsonValue::from(self.alias.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("network_id".into(), JsonValue::from(self.network_id));
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for alias binding".into()))?;
        let alias = obj
            .get("alias")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `alias` in alias binding".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let network_id = obj
            .get("network_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(tenant_id);
        let job_id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in alias binding".into()))?;
        let job_id = parse_job_id(job_id_str)?;
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            alias,
            tenant_id,
            network_id,
            job_id,
            updated_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/aliases`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasListResponse {
    pub tenant_id: u64,
    pub aliases: Vec<AliasBinding>,
}

impl AliasListResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "aliases".into(),
            JsonValue::Array(
                self.aliases
                    .iter()
                    .map(AliasBinding::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for /v1/aliases".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let aliases = obj
            .get("aliases")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `aliases` array".into()))?
            .iter()
            .map(AliasBinding::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { tenant_id, aliases })
    }
}

/// Response from `DELETE /v1/aliases/<alias>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteAliasResponse {
    pub deleted: bool,
    pub alias: String,
    pub tenant_id: u64,
    pub job_id: JobId,
}

impl DeleteAliasResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("alias".into(), JsonValue::from(self.alias.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete alias response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let alias = obj
            .get("alias")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `alias` in delete alias response".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let job_id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in delete alias response".into()))?;
        let job_id = parse_job_id(job_id_str)?;
        Ok(Self {
            deleted,
            alias,
            tenant_id,
            job_id,
        })
    }
}

/// Request payload for `POST /v1/tenants`.
#[derive(Clone, Eq, PartialEq)]
pub struct CreateTenantRequest {
    pub tenant_id: u64,
    pub name: Option<String>,
    pub quota_mode: Option<String>,
    pub enabled: Option<bool>,
    pub issue_key: bool,
    pub api_key: Option<String>,
}

impl fmt::Debug for CreateTenantRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateTenantRequest")
            .field("tenant_id", &self.tenant_id)
            .field("name", &self.name)
            .field("quota_mode", &self.quota_mode)
            .field("enabled", &self.enabled)
            .field("issue_key", &self.issue_key)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl CreateTenantRequest {
    pub fn new(tenant_id: u64) -> Self {
        Self {
            tenant_id,
            name: None,
            quota_mode: None,
            enabled: None,
            issue_key: false,
            api_key: None,
        }
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        if self.tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        if let Some(ref name) = self.name {
            obj.insert("name".into(), JsonValue::from(name.as_str()));
        }
        if let Some(ref mode) = self.quota_mode {
            obj.insert("quota_mode".into(), JsonValue::from(mode.as_str()));
        }
        if let Some(enabled) = self.enabled {
            obj.insert("enabled".into(), JsonValue::from(enabled));
        }
        if self.issue_key {
            obj.insert("issue_key".into(), JsonValue::from(true));
        }
        if let Some(ref key) = self.api_key {
            obj.insert("api_key".into(), JsonValue::from(key.as_str()));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Non-secret metadata for a tenant API key from `/v1/tenants/<id>/keys`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiKeyMetadata {
    pub key_id: String,
    pub tenant_id: u64,
    pub label: String,
    pub revoked: bool,
    pub created_at_unix_ms: u64,
}

impl ApiKeyMetadata {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("key_id".into(), JsonValue::from(self.key_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert("revoked".into(), JsonValue::from(self.revoked));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for API key metadata".into()))?;
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `key_id` in API key metadata".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let revoked = obj
            .get("revoked")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            key_id,
            tenant_id,
            label,
            revoked,
            created_at_unix_ms,
        })
    }
}

/// Newly issued API key response from `POST /v1/tenants/<id>/keys`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedApiKey {
    pub key_id: String,
    pub tenant_id: u64,
    pub label: String,
    pub api_key: String,
    pub created_at_unix_ms: u64,
}

impl fmt::Debug for IssuedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedApiKey")
            .field("key_id", &self.key_id)
            .field("tenant_id", &self.tenant_id)
            .field("label", &self.label)
            .field("api_key", &"<redacted>")
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .finish()
    }
}

impl IssuedApiKey {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("key_id".into(), JsonValue::from(self.key_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert("api_key".into(), JsonValue::from(self.api_key.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for issued API key".into()))?;
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `key_id` in issued API key".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let api_key = obj
            .get("api_key")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `api_key` in issued API key".into()))?
            .to_owned();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            key_id,
            tenant_id,
            label,
            api_key,
            created_at_unix_ms,
        })
    }
}

/// Tenant record returned by `/v1/tenants` and `/v1/tenants/<id>`.
#[derive(Clone, Eq, PartialEq)]
pub struct TenantRecord {
    pub tenant_id: u64,
    pub name: String,
    pub quota_mode: String,
    pub enabled: bool,
    pub on_demand: TierQuotaConfig,
    pub spot: TierQuotaConfig,
    pub created_at_unix_ms: u64,
    pub key_id: Option<String>,
    pub api_key: Option<String>,
    pub keys: Vec<ApiKeyMetadata>,
}

impl fmt::Debug for TenantRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantRecord")
            .field("tenant_id", &self.tenant_id)
            .field("name", &self.name)
            .field("quota_mode", &self.quota_mode)
            .field("enabled", &self.enabled)
            .field("on_demand", &self.on_demand)
            .field("spot", &self.spot)
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .field("key_id", &self.key_id)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("keys", &self.keys)
            .finish()
    }
}

impl TenantRecord {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "quota_mode".into(),
            JsonValue::from(self.quota_mode.as_str()),
        );
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert("on_demand".into(), self.on_demand.to_json_value());
        obj.insert("spot".into(), self.spot.to_json_value());
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        if let Some(ref kid) = self.key_id {
            obj.insert("key_id".into(), JsonValue::from(kid.as_str()));
        }
        if let Some(ref k) = self.api_key {
            obj.insert("api_key".into(), JsonValue::from(k.as_str()));
        }
        if !self.keys.is_empty() {
            obj.insert(
                "keys".into(),
                JsonValue::Array(
                    self.keys
                        .iter()
                        .map(ApiKeyMetadata::to_json_value)
                        .collect(),
                ),
            );
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tenant record".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in tenant record".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let quota_mode = obj
            .get("quota_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("home_shard")
            .to_owned();
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let on_demand = obj
            .get("on_demand")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let spot = obj
            .get("spot")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let api_key = obj
            .get("api_key")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let keys = match obj.get("keys").and_then(JsonValue::as_array) {
            Some(arr) => arr
                .iter()
                .map(ApiKeyMetadata::from_json_value)
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        Ok(Self {
            tenant_id,
            name,
            quota_mode,
            enabled,
            on_demand,
            spot,
            created_at_unix_ms,
            key_id,
            api_key,
            keys,
        })
    }
}

/// Authentication mode for an ingress route target (`public` or `bearer_token`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceAuthMode {
    Public,
    BearerToken,
}

impl ServiceAuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::BearerToken => "bearer_token",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "public" => Ok(Self::Public),
            "bearer_token" => Ok(Self::BearerToken),
            other => Err(Error::InvalidInput(format!(
                "invalid auth_mode `{other}`: expected `public` or `bearer_token`"
            ))),
        }
    }

    pub(crate) fn to_json_value(self) -> JsonValue {
        JsonValue::from(self.as_str())
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let s = val
            .as_str()
            .ok_or_else(|| Error::Protocol("expected string for `auth_mode`".into()))?;
        Self::parse(s).map_err(|e| Error::Protocol(e.to_string()))
    }
}

impl fmt::Display for ServiceAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ServiceAuthMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Request payload for `POST /v1/ingress/routes` targeting a single sandbox job or replica pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpsertIngressRouteRequest {
    pub hostname: String,
    pub job_id: JobId,
    pub port: u16,
    pub network_id: Option<u64>,
    pub exposure_mode: String,
    pub tls_mode: String,
    pub cert_id: Option<u64>,
    pub tenant_id: Option<u64>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub service_id: Option<String>,
}

impl UpsertIngressRouteRequest {
    pub fn single_job(hostname: impl Into<String>, job_id: JobId, port: u16) -> Self {
        Self {
            hostname: hostname.into(),
            job_id,
            port,
            network_id: None,
            exposure_mode: "shared_proxy".to_owned(),
            tls_mode: "terminate".to_owned(),
            cert_id: None,
            tenant_id: None,
            auth_mode: None,
            service_id: None,
        }
    }

    pub fn replica_pool(hostname: impl Into<String>, service_id: impl Into<String>) -> Self {
        Self {
            hostname: hostname.into(),
            job_id: JobId::new(0, 0),
            port: 0,
            network_id: None,
            exposure_mode: "shared_proxy".to_owned(),
            tls_mode: "terminate".to_owned(),
            cert_id: None,
            tenant_id: None,
            auth_mode: None,
            service_id: Some(service_id.into()),
        }
    }

    pub fn with_auth_mode(mut self, auth_mode: ServiceAuthMode) -> Self {
        self.auth_mode = Some(auth_mode);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let host = validate_path_segment(&self.hostname, "hostname")?;
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(host.as_str()));
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        obj.insert(
            "exposure_mode".into(),
            JsonValue::from(self.exposure_mode.as_str()),
        );
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        let mut target = JsonObject::new();
        if let Some(ref sid) = self.service_id {
            let sid = validate_path_segment(sid, "service_id")?;
            target.insert("kind".into(), JsonValue::from("replica_pool"));
            target.insert("service_id".into(), JsonValue::from(sid.as_str()));
        } else {
            target.insert("kind".into(), JsonValue::from("single_job"));
            target.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
            target.insert("port".into(), JsonValue::from(u64::from(self.port)));
            target.insert("tls_mode".into(), JsonValue::from(self.tls_mode.as_str()));
        }
        if let Some(nid) = self.network_id {
            target.insert("network_id".into(), JsonValue::from(nid));
        }
        if let Some(am) = self.auth_mode {
            target.insert("auth_mode".into(), am.to_json_value());
        }
        obj.insert("target".into(), JsonValue::Object(target));
        Ok(JsonValue::Object(obj))
    }
}

/// Ingress route record from `POST /v1/ingress/routes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressRouteRecord {
    pub hostname: String,
    pub tenant_id: u64,
    pub domain_kind: String,
    pub exposure_mode: String,
    pub target_kind: String,
    pub job_id: Option<JobId>,
    pub service_id: Option<String>,
    pub network_id: u64,
    pub port: Option<u16>,
    pub tls_mode: Option<String>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub cert_id: Option<u64>,
    pub directory_version: u64,
    pub updated_at_unix_ms: u64,
}

impl IngressRouteRecord {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "domain_kind".into(),
            JsonValue::from(self.domain_kind.as_str()),
        );
        obj.insert(
            "exposure_mode".into(),
            JsonValue::from(self.exposure_mode.as_str()),
        );
        let mut target = JsonObject::new();
        target.insert("kind".into(), JsonValue::from(self.target_kind.as_str()));
        if let Some(jid) = self.job_id {
            target.insert("job_id".into(), JsonValue::from(jid.to_string()));
        }
        if let Some(ref sid) = self.service_id {
            target.insert("service_id".into(), JsonValue::from(sid.as_str()));
        }
        target.insert("network_id".into(), JsonValue::from(self.network_id));
        if let Some(p) = self.port {
            target.insert("port".into(), JsonValue::from(u64::from(p)));
        }
        if let Some(ref tm) = self.tls_mode {
            target.insert("tls_mode".into(), JsonValue::from(tm.as_str()));
        }
        if let Some(am) = self.auth_mode {
            target.insert("auth_mode".into(), am.to_json_value());
        }
        obj.insert("target".into(), JsonValue::Object(target));
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ingress route".into()))?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in ingress route".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let domain_kind = obj
            .get("domain_kind")
            .and_then(JsonValue::as_str)
            .unwrap_or("platform_wildcard")
            .to_owned();
        let exposure_mode = obj
            .get("exposure_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("shared_proxy")
            .to_owned();
        let target = obj.get("target").and_then(JsonValue::as_object);
        let target_kind = target
            .and_then(|t| t.get("kind"))
            .and_then(JsonValue::as_str)
            .unwrap_or("single_job")
            .to_owned();
        let job_id = target
            .and_then(|t| t.get("job_id"))
            .and_then(JsonValue::as_str)
            .map(parse_job_id)
            .transpose()?;
        let service_id = target
            .and_then(|t| t.get("service_id"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let network_id = target
            .and_then(|t| t.get("network_id"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(tenant_id);
        let port = target
            .and_then(|t| t.get("port"))
            .and_then(JsonValue::as_u64)
            .and_then(|p| u16::try_from(p).ok());
        let tls_mode = target
            .and_then(|t| t.get("tls_mode"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let auth_mode = target
            .and_then(|t| t.get("auth_mode"))
            .filter(|v| !matches!(v, JsonValue::Null))
            .map(ServiceAuthMode::from_json_value)
            .transpose()?;
        let cert_id = obj.get("cert_id").and_then(JsonValue::as_u64);
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            hostname,
            tenant_id,
            domain_kind,
            exposure_mode,
            target_kind,
            job_id,
            service_id,
            network_id,
            port,
            tls_mode,
            auth_mode,
            cert_id,
            directory_version,
            updated_at_unix_ms,
        })
    }
}

/// Response from `DELETE /v1/ingress/routes?host=<hostname>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteIngressRouteResponse {
    pub deleted: bool,
    pub hostname: String,
    pub directory_version: u64,
}

impl DeleteIngressRouteResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete ingress route response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in delete route response".into()))?
            .to_owned();
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            deleted,
            hostname,
            directory_version,
        })
    }
}

/// Resolution record from `GET /v1/ingress/lookup?host=<hostname>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressLookupResponse {
    pub routable: bool,
    pub hostname: String,
    pub directory_version: u64,
    pub tenant_id: Option<u64>,
    pub domain_kind: Option<String>,
    pub exposure_mode: Option<String>,
    pub target_kind: Option<String>,
    pub job_id: Option<JobId>,
    pub service_id: Option<String>,
    pub port: Option<u16>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub cert_id: Option<u64>,
    pub ownership_state: Option<String>,
}

impl IngressLookupResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("routable".into(), JsonValue::from(self.routable));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(ref dk) = self.domain_kind {
            obj.insert("domain_kind".into(), JsonValue::from(dk.as_str()));
        }
        if let Some(ref em) = self.exposure_mode {
            obj.insert("exposure_mode".into(), JsonValue::from(em.as_str()));
        }
        if self.target_kind.is_some()
            || self.job_id.is_some()
            || self.service_id.is_some()
            || self.port.is_some()
            || self.auth_mode.is_some()
        {
            let mut target = JsonObject::new();
            if let Some(ref tk) = self.target_kind {
                target.insert("kind".into(), JsonValue::from(tk.as_str()));
            }
            if let Some(jid) = self.job_id {
                target.insert("job_id".into(), JsonValue::from(jid.to_string()));
            }
            if let Some(ref sid) = self.service_id {
                target.insert("service_id".into(), JsonValue::from(sid.as_str()));
            }
            if let Some(p) = self.port {
                target.insert("port".into(), JsonValue::from(u64::from(p)));
            }
            if let Some(am) = self.auth_mode {
                target.insert("auth_mode".into(), am.to_json_value());
            }
            obj.insert("target".into(), JsonValue::Object(target));
        }
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        if let Some(ref own) = self.ownership_state {
            obj.insert("ownership_state".into(), JsonValue::from(own.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ingress lookup".into()))?;
        let routable = obj
            .get("routable")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let tenant_id = obj.get("tenant_id").and_then(JsonValue::as_u64);
        let domain_kind = obj
            .get("domain_kind")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let exposure_mode = obj
            .get("exposure_mode")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let target = obj.get("target").and_then(JsonValue::as_object);
        let target_kind = target
            .and_then(|t| t.get("kind"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let job_id = target
            .and_then(|t| t.get("job_id"))
            .and_then(JsonValue::as_str)
            .map(parse_job_id)
            .transpose()?;
        let service_id = target
            .and_then(|t| t.get("service_id"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let port = target
            .and_then(|t| t.get("port"))
            .and_then(JsonValue::as_u64)
            .and_then(|p| u16::try_from(p).ok());
        let auth_mode = target
            .and_then(|t| t.get("auth_mode"))
            .filter(|v| !matches!(v, JsonValue::Null))
            .map(ServiceAuthMode::from_json_value)
            .transpose()?;
        let cert_id = obj.get("cert_id").and_then(JsonValue::as_u64);
        let ownership_state = obj
            .get("ownership_state")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            routable,
            hostname,
            directory_version,
            tenant_id,
            domain_kind,
            exposure_mode,
            target_kind,
            job_id,
            service_id,
            port,
            auth_mode,
            cert_id,
            ownership_state,
        })
    }
}

/// Custom domain ownership record from `/v1/ingress/domains*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomDomainRecord {
    pub hostname: String,
    pub tenant_id: u64,
    pub ownership_state: String,
    pub txt_token: Option<String>,
    pub owner_since_unix_ms: Option<u64>,
    pub directory_version: u64,
    pub updated_at_unix_ms: u64,
}

impl CustomDomainRecord {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "ownership_state".into(),
            JsonValue::from(self.ownership_state.as_str()),
        );
        if let Some(ref tok) = self.txt_token {
            obj.insert("txt_token".into(), JsonValue::from(tok.as_str()));
        }
        if let Some(since) = self.owner_since_unix_ms {
            obj.insert("owner_since_unix_ms".into(), JsonValue::from(since));
        }
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for custom domain".into()))?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in custom domain".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let ownership_state = obj
            .get("ownership_state")
            .and_then(JsonValue::as_str)
            .unwrap_or("pending_ownership")
            .to_owned();
        let txt_token = obj
            .get("txt_token")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let owner_since_unix_ms = obj.get("owner_since_unix_ms").and_then(JsonValue::as_u64);
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            hostname,
            tenant_id,
            ownership_state,
            txt_token,
            owner_since_unix_ms,
            directory_version,
            updated_at_unix_ms,
        })
    }
}

// ---------------------------------------------------------------------------
// M6 Control-Plane Types: Service Bearer Tokens
// (`/v1/services/<service_id>/tokens` and `/v1/service-tokens`)
// ---------------------------------------------------------------------------

/// Scope of a service bearer token: either workspace-wide or bound to one service.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceTokenScope {
    Workspace,
    Service(String),
}

impl ServiceTokenScope {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Service(_) => "service",
        }
    }

    pub fn service_id(&self) -> Option<&str> {
        match self {
            Self::Workspace => None,
            Self::Service(sid) => Some(sid.as_str()),
        }
    }
}

/// Non-secret metadata for a service bearer token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenMetadata {
    pub token_id: String,
    pub tenant_id: u64,
    pub scope: ServiceTokenScope,
    pub label: String,
    pub created_at_unix_ms: u64,
}

impl ServiceTokenMetadata {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("token_id".into(), JsonValue::from(self.token_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        match &self.scope {
            ServiceTokenScope::Workspace => {
                obj.insert("scope".into(), JsonValue::from("workspace"));
            }
            ServiceTokenScope::Service(sid) => {
                obj.insert("scope".into(), JsonValue::from("service"));
                obj.insert("service_id".into(), JsonValue::from(sid.as_str()));
            }
        }
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for service token metadata".into())
        })?;
        let token_id = obj
            .get("token_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token_id` in service token metadata".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `tenant_id` in service token metadata".into())
            })?;
        let scope_str = obj
            .get("scope")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `scope` in service token metadata".into()))?;
        let scope = match scope_str {
            "workspace" => ServiceTokenScope::Workspace,
            "service" => {
                let sid = obj
                    .get("service_id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::Protocol("missing `service_id` for service-scoped token".into())
                    })?
                    .to_owned();
                ServiceTokenScope::Service(sid)
            }
            other => {
                return Err(Error::Protocol(format!(
                    "unknown service token `scope` `{other}`"
                )));
            }
        };
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            token_id,
            tenant_id,
            scope,
            label,
            created_at_unix_ms,
        })
    }
}

/// Newly issued service bearer token; the plaintext `token` is returned once and redacted in `Debug`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedServiceToken {
    pub metadata: ServiceTokenMetadata,
    pub token: String,
}

impl fmt::Debug for IssuedServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedServiceToken")
            .field("metadata", &self.metadata)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl IssuedServiceToken {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let JsonValue::Object(mut obj) = self.metadata.to_json_value() else {
            unreachable!("service token metadata is always a JSON object");
        };
        obj.insert("token".into(), JsonValue::from(self.token.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for issued service token".into())
        })?;
        let metadata = ServiceTokenMetadata::from_json_value(val)?;
        let token = obj
            .get("token")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token` in issued service token".into()))?
            .to_owned();
        Ok(Self { metadata, token })
    }
}

/// Response from `GET /v1/services/<service_id>/tokens` or `GET /v1/service-tokens`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenList {
    pub tenant_id: u64,
    pub tokens: Vec<ServiceTokenMetadata>,
}

impl ServiceTokenList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "tokens".into(),
            JsonValue::Array(
                self.tokens
                    .iter()
                    .map(ServiceTokenMetadata::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for service token list".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in service token list".into()))?;
        let tokens = obj
            .get("tokens")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `tokens` array in service token list".into()))?
            .iter()
            .map(ServiceTokenMetadata::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { tenant_id, tokens })
    }
}

/// Response from `DELETE /v1/services/<service_id>/tokens/<token_id>` or
/// `DELETE /v1/service-tokens/<token_id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevokedServiceToken {
    pub revoked: bool,
    pub token_id: String,
}

impl RevokedServiceToken {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revoked".into(), JsonValue::from(self.revoked));
        obj.insert("token_id".into(), JsonValue::from(self.token_id.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for revoked service token".into())
        })?;
        let revoked = obj
            .get("revoked")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let token_id = obj
            .get("token_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token_id` in revoked service token".into()))?
            .to_owned();
        Ok(Self { revoked, token_id })
    }
}
