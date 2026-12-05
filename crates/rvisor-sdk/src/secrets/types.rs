use std::fmt;

use crate::error::{Error, Result};
use crate::generated::percent_encode_segment;
use crate::json::{JsonObject, JsonValue, parse_json};

/// Maximum length in bytes of a tenant secret name.
pub const MAX_SECRET_NAME_LEN: usize = 128;

/// Validate a tenant secret name (`[A-Za-z0-9_.-]+`, `1..=128`, no path traversal).
pub fn validate_secret_name(name: &str) -> Result<&str> {
    if name.is_empty() {
        return Err(Error::InvalidInput("secret name must not be empty".into()));
    }
    if name.len() > MAX_SECRET_NAME_LEN {
        return Err(Error::InvalidInput(format!(
            "secret name `{name}` exceeds maximum length of {MAX_SECRET_NAME_LEN}"
        )));
    }
    if name == "." || name == ".." || name.contains("..") || name.contains('/') {
        return Err(Error::InvalidInput(format!(
            "secret name `{name}` contains invalid path traversal sequence"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(Error::InvalidInput(format!(
            "secret name `{name}` must match `[A-Za-z0-9_.-]+`"
        )));
    }
    Ok(name)
}

/// Validate one egress-proxy allowed host pattern (non-empty, no whitespace or control characters).
pub fn validate_secret_host(host: &str) -> Result<&str> {
    if host.is_empty() {
        return Err(Error::InvalidInput(
            "secret allowed_hosts entry must not be empty".into(),
        ));
    }
    if host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(Error::InvalidInput(format!(
            "secret allowed_hosts entry `{host}` must not contain whitespace or control characters"
        )));
    }
    Ok(host)
}

fn validate_hosts(hosts: &[String]) -> Result<()> {
    for host in hosts {
        validate_secret_host(host)?;
    }
    Ok(())
}

/// How a secret is injected into a sandbox (`egress` or `env`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SecretMountMode {
    Egress,
    Env,
}

impl SecretMountMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Egress => "egress",
            Self::Env => "env",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "egress" => Ok(Self::Egress),
            "env" => Ok(Self::Env),
            other => Err(Error::InvalidInput(format!(
                "invalid secret mount mode `{other}` (expected `egress` or `env`)"
            ))),
        }
    }
}

impl fmt::Display for SecretMountMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Scope where an egress proxy substitutes a secret placeholder (`headers`, `body`, `headers_and_body`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SecretSubstitutionScope {
    Headers,
    Body,
    HeadersAndBody,
}

impl SecretSubstitutionScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Headers => "headers",
            Self::Body => "body",
            Self::HeadersAndBody => "headers_and_body",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "headers" => Ok(Self::Headers),
            "body" => Ok(Self::Body),
            "headers_and_body" => Ok(Self::HeadersAndBody),
            other => Err(Error::InvalidInput(format!(
                "invalid secret substitution scope `{other}` (expected `headers`, `body`, or `headers_and_body`)"
            ))),
        }
    }
}

impl fmt::Display for SecretSubstitutionScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Secret mount specification attached to `CreateSandboxRequest`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretMount {
    pub name: String,
    pub mode: SecretMountMode,
    pub allowed_hosts: Option<Vec<String>>,
    pub placeholder: Option<String>,
    pub scope: Option<SecretSubstitutionScope>,
    pub env_var: Option<String>,
}

impl SecretMount {
    /// Construct an egress-proxy secret mount (`mode: "egress"`) restricted to `allowed_hosts`.
    pub fn egress_proxy<I, S>(name: impl Into<String>, allowed_hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            name: name.into(),
            mode: SecretMountMode::Egress,
            allowed_hosts: Some(allowed_hosts.into_iter().map(Into::into).collect()),
            placeholder: None,
            scope: None,
            env_var: None,
        }
    }

    /// Construct an environment-variable secret mount (`mode: "env"`).
    pub fn env(name: impl Into<String>, env_var: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            mode: SecretMountMode::Env,
            allowed_hosts: None,
            placeholder: None,
            scope: None,
            env_var: Some(env_var.into()),
        }
    }

    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_hosts = Some(hosts.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    pub fn with_scope(mut self, scope: SecretSubstitutionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_env_var(mut self, env_var: impl Into<String>) -> Self {
        self.env_var = Some(env_var.into());
        self
    }

    pub fn validate(&self) -> Result<()> {
        validate_secret_name(&self.name)?;
        if self.mode == SecretMountMode::Egress {
            let Some(ref hosts) = self.allowed_hosts else {
                return Err(Error::InvalidInput(format!(
                    "egress secret mount `{}` requires non-empty `allowed_hosts`",
                    self.name
                )));
            };
            if hosts.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "egress secret mount `{}` requires non-empty `allowed_hosts`",
                    self.name
                )));
            }
            validate_hosts(hosts)?;
        } else if let Some(ref hosts) = self.allowed_hosts {
            validate_hosts(hosts)?;
        }
        if let Some(ref placeholder) = self.placeholder
            && (placeholder.is_empty()
                || placeholder
                    .bytes()
                    .any(|b| b == 0 || b == b'\r' || b == b'\n'))
        {
            return Err(Error::InvalidInput(
                "secret placeholder must be non-empty and must not contain NUL or newlines".into(),
            ));
        }
        if let Some(ref env_var) = self.env_var
            && (env_var.is_empty() || env_var.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'='))
        {
            return Err(Error::InvalidInput(format!(
                "invalid secret env_var `{env_var}`"
            )));
        }
        Ok(())
    }

    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("mode".into(), JsonValue::from(self.mode.as_str()));
        if let Some(ref hosts) = self.allowed_hosts {
            obj.insert(
                "allowed_hosts".into(),
                JsonValue::Array(hosts.iter().map(|h| JsonValue::from(h.as_str())).collect()),
            );
        }
        if let Some(ref placeholder) = self.placeholder {
            obj.insert("placeholder".into(), JsonValue::from(placeholder.as_str()));
        }
        if let Some(scope) = self.scope {
            obj.insert("scope".into(), JsonValue::from(scope.as_str()));
        }
        if let Some(ref env_var) = self.env_var {
            obj.insert("env_var".into(), JsonValue::from(env_var.as_str()));
        }
        Ok(JsonValue::Object(obj))
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for SecretMount".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `name` in SecretMount".into()))?
            .to_owned();
        let mode_str = obj
            .get("mode")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `mode` in SecretMount".into()))?;
        let mode = SecretMountMode::parse(mode_str).map_err(|e| Error::Protocol(e.to_string()))?;
        let allowed_hosts = parse_opt_string_vec(obj.get("allowed_hosts"), "allowed_hosts")?;
        let placeholder = obj
            .get("placeholder")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let scope = match obj.get("scope") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => Some(
                SecretSubstitutionScope::parse(s).map_err(|e| Error::Protocol(e.to_string()))?,
            ),
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `scope` in SecretMount: expected string".into(),
                ));
            }
        };
        let env_var = obj
            .get("env_var")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            name,
            mode,
            allowed_hosts,
            placeholder,
            scope,
            env_var,
        })
    }
}

/// Request payload for `PUT /v1/secrets/{name}`.
///
/// The `value` field is intentionally redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct PutSecretRequest {
    pub value: String,
    pub description: Option<String>,
    pub allowed_hosts: Option<Vec<String>>,
}

impl fmt::Debug for PutSecretRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PutSecretRequest")
            .field("value", &"[REDACTED]")
            .field("description", &self.description)
            .field("allowed_hosts", &self.allowed_hosts)
            .finish()
    }
}

impl PutSecretRequest {
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            description: None,
            allowed_hosts: None,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_hosts = Some(hosts.into_iter().map(Into::into).collect());
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.value.is_empty() {
            return Err(Error::InvalidInput("secret value must not be empty".into()));
        }
        if let Some(ref hosts) = self.allowed_hosts {
            validate_hosts(hosts)?;
        }
        Ok(())
    }

    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert("value".into(), JsonValue::from(self.value.as_str()));
        if let Some(ref desc) = self.description {
            obj.insert("description".into(), JsonValue::from(desc.as_str()));
        }
        if let Some(ref hosts) = self.allowed_hosts {
            obj.insert(
                "allowed_hosts".into(),
                JsonValue::Array(hosts.iter().map(|h| JsonValue::from(h.as_str())).collect()),
            );
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Metadata returned by `PUT/GET /v1/secrets/{name}` and `GET /v1/secrets`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretMetadata {
    pub name: String,
    pub version: u64,
    pub description: Option<String>,
    pub allowed_hosts: Option<Vec<String>>,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
}

impl SecretMetadata {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("version".into(), JsonValue::from(self.version));
        if let Some(ref desc) = self.description {
            obj.insert("description".into(), JsonValue::from(desc.as_str()));
        }
        if let Some(ref hosts) = self.allowed_hosts {
            obj.insert(
                "allowed_hosts".into(),
                JsonValue::Array(hosts.iter().map(|h| JsonValue::from(h.as_str())).collect()),
            );
        }
        obj.insert(
            "created_unix_ms".into(),
            JsonValue::from(self.created_unix_ms),
        );
        obj.insert(
            "updated_unix_ms".into(),
            JsonValue::from(self.updated_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for SecretMetadata".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `name` in SecretMetadata".into()))?
            .to_owned();
        let version = obj
            .get("version")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `version` in SecretMetadata".into()))?;
        let description = obj
            .get("description")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let allowed_hosts = parse_opt_string_vec(obj.get("allowed_hosts"), "allowed_hosts")?;
        let created_unix_ms = obj
            .get("created_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `created_unix_ms` in SecretMetadata".into()))?;
        let updated_unix_ms = obj
            .get("updated_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `updated_unix_ms` in SecretMetadata".into()))?;
        Ok(Self {
            name,
            version,
            description,
            allowed_hosts,
            created_unix_ms,
            updated_unix_ms,
        })
    }
}

/// Paginated response from `GET /v1/secrets`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SecretListResponse {
    pub items: Vec<SecretMetadata>,
    pub next_cursor: Option<String>,
}

impl SecretListResponse {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "items".into(),
            JsonValue::Array(
                self.items
                    .iter()
                    .map(SecretMetadata::to_json_value)
                    .collect(),
            ),
        );
        if let Some(ref cursor) = self.next_cursor {
            obj.insert("next_cursor".into(), JsonValue::from(cursor.as_str()));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for SecretListResponse".into()))?;
        let items = obj
            .get("items")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `items` array in SecretListResponse".into()))?
            .iter()
            .map(SecretMetadata::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = obj
            .get("next_cursor")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self { items, next_cursor })
    }
}

/// Query parameters for `GET /v1/secrets`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ListSecretsQuery {
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

impl ListSecretsQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub(crate) fn to_path(&self) -> String {
        let mut params = Vec::new();
        if let Some(ref cursor) = self.cursor {
            params.push(format!("cursor={}", percent_encode_segment(cursor)));
        }
        if let Some(limit) = self.limit {
            params.push(format!("limit={limit}"));
        }
        if params.is_empty() {
            "/v1/secrets".to_owned()
        } else {
            format!("/v1/secrets?{}", params.join("&"))
        }
    }
}

fn parse_opt_string_vec(val: Option<&JsonValue>, field: &str) -> Result<Option<Vec<String>>> {
    match val {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    Error::Protocol(format!("invalid `{field}` entry: expected string"))
                })?;
                out.push(s.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(Error::Protocol(format!(
            "invalid `{field}`: expected array of strings"
        ))),
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
