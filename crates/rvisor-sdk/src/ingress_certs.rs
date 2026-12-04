use std::fmt;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};

/// Validate a URL path segment used in `/v1/ingress/acme/<host>/<token>` or a
/// certificate hostname against empty strings, whitespace, control characters,
/// path separators, query/fragment delimiters, and path traversal (`..`).
pub(crate) fn validate_ingress_segment(value: &str, field: &str) -> Result<String> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err(Error::InvalidInput(format!(
            "{field} must not contain `.` or `..` path traversal"
        )));
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%' | b'&'))
    {
        return Err(Error::InvalidInput(format!(
            "{field} contains forbidden URL, whitespace, or control characters"
        )));
    }
    Ok(value.to_owned())
}

/// ACME HTTP-01 challenge record returned by `PUT` / `GET /v1/ingress/acme/<host>/<token>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcmeChallengeRecord {
    pub hostname: String,
    pub token: String,
    pub key_authorization: String,
    pub directory_version: u64,
}

impl AcmeChallengeRecord {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("token".into(), JsonValue::from(self.token.as_str()));
        obj.insert(
            "key_authorization".into(),
            JsonValue::from(self.key_authorization.as_str()),
        );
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
            Error::Protocol("expected JSON object for ACME challenge record".into())
        })?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in ACME challenge record".into()))?
            .to_owned();
        let token = obj
            .get("token")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `token` in ACME challenge record".into()))?
            .to_owned();
        let key_authorization = obj
            .get("key_authorization")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `key_authorization` in ACME challenge record".into())
            })?
            .to_owned();
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            hostname,
            token,
            key_authorization,
            directory_version,
        })
    }
}

/// Request payload for `POST /v1/ingress/certs`.
///
/// [`fmt::Debug`] always redacts `private_key` to `"<redacted>"` so private key
/// material is never emitted into logs or error diagnostics.
#[derive(Clone, Eq, PartialEq)]
pub struct StoreCertificateRequest {
    pub cert_id: u64,
    pub cert_chain_pem: String,
    pub private_key: String,
    pub hostname: Option<String>,
    pub is_wildcard: bool,
    pub tenant_id: Option<u64>,
    pub expires_at_unix_ms: Option<u64>,
}

impl fmt::Debug for StoreCertificateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreCertificateRequest")
            .field("cert_id", &self.cert_id)
            .field("cert_chain_pem", &self.cert_chain_pem)
            .field("private_key", &"<redacted>")
            .field("hostname", &self.hostname)
            .field("is_wildcard", &self.is_wildcard)
            .field("tenant_id", &self.tenant_id)
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish()
    }
}

impl StoreCertificateRequest {
    pub fn new(
        cert_id: u64,
        cert_chain_pem: impl Into<String>,
        private_key: impl Into<String>,
    ) -> Self {
        Self {
            cert_id,
            cert_chain_pem: cert_chain_pem.into(),
            private_key: private_key.into(),
            hostname: None,
            is_wildcard: false,
            tenant_id: None,
            expires_at_unix_ms: None,
        }
    }

    pub fn hostname(mut self, hostname: impl Into<String>) -> Self {
        self.hostname = Some(hostname.into());
        self
    }

    pub fn wildcard(mut self, is_wildcard: bool) -> Self {
        self.is_wildcard = is_wildcard;
        self
    }

    pub fn tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn expires_at_unix_ms(mut self, expires_at_unix_ms: u64) -> Self {
        self.expires_at_unix_ms = Some(expires_at_unix_ms);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        if self.cert_id == 0 {
            return Err(Error::InvalidInput(
                "cert_id must be a non-zero unsigned integer".into(),
            ));
        }
        if self.cert_chain_pem.trim().is_empty() {
            return Err(Error::InvalidInput(
                "cert_chain_pem must not be empty".into(),
            ));
        }
        if self.private_key.trim().is_empty() {
            return Err(Error::InvalidInput("private_key must not be empty".into()));
        }
        let validated_host = match self.hostname.as_deref() {
            Some(h) => Some(validate_ingress_segment(h, "hostname")?),
            None => None,
        };
        if let Some(0) = self.tenant_id {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }

        let mut obj = JsonObject::new();
        obj.insert("cert_id".into(), JsonValue::from(self.cert_id));
        obj.insert(
            "cert_chain_pem".into(),
            JsonValue::from(self.cert_chain_pem.as_str()),
        );
        obj.insert(
            "private_key".into(),
            JsonValue::from(self.private_key.as_str()),
        );
        if let Some(ref host) = validated_host {
            obj.insert("hostname".into(), JsonValue::from(host.as_str()));
        }
        if self.is_wildcard {
            obj.insert("is_wildcard".into(), JsonValue::from(true));
        }
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(exp) = self.expires_at_unix_ms {
            obj.insert("expires_at_unix_ms".into(), JsonValue::from(exp));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Non-secret metadata for a stored ingress TLS certificate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificateMetadata {
    pub tenant_id: u64,
    pub cert_id: u64,
    pub hostname: Option<String>,
    pub is_wildcard: bool,
    pub cert_chain_pem: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: Option<u64>,
}

impl CertificateMetadata {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("cert_id".into(), JsonValue::from(self.cert_id));
        if let Some(ref h) = self.hostname {
            obj.insert("hostname".into(), JsonValue::from(h.as_str()));
        }
        obj.insert("is_wildcard".into(), JsonValue::from(self.is_wildcard));
        obj.insert(
            "cert_chain_pem".into(),
            JsonValue::from(self.cert_chain_pem.as_str()),
        );
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        if let Some(exp) = self.expires_at_unix_ms {
            obj.insert("expires_at_unix_ms".into(), JsonValue::from(exp));
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for certificate metadata".into())
        })?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in certificate metadata".into()))?;
        let cert_id = obj
            .get("cert_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `cert_id` in certificate metadata".into()))?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let is_wildcard = obj
            .get("is_wildcard")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let cert_chain_pem = obj
            .get("cert_chain_pem")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `cert_chain_pem` in certificate metadata".into())
            })?
            .to_owned();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let expires_at_unix_ms = obj.get("expires_at_unix_ms").and_then(JsonValue::as_u64);
        Ok(Self {
            tenant_id,
            cert_id,
            hostname,
            is_wildcard,
            cert_chain_pem,
            created_at_unix_ms,
            expires_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/ingress/certs`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificateList {
    pub tenant_id: u64,
    pub certificates: Vec<CertificateMetadata>,
}

impl CertificateList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "certificates".into(),
            JsonValue::Array(
                self.certificates
                    .iter()
                    .map(CertificateMetadata::to_json_value)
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
            .ok_or_else(|| Error::Protocol("expected JSON object for certificate list".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let certificates = obj
            .get("certificates")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `certificates` array".into()))?
            .iter()
            .map(CertificateMetadata::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            tenant_id,
            certificates,
        })
    }
}
