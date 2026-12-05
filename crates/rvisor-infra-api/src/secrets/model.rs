//! Domain models, validation, and `rvisor-infra-data::sealed::SecretRecord` conversions
//! for tenant-scoped secrets.

use std::collections::HashSet;
use std::fmt;

use rvisor_common::id::{ID_PREFIX_SECRET, format_opaque_id_from_bytes};
pub use rvisor_infra_data::SecretMountMode;
use rvisor_infra_data::SecretRecord;
use rvisor_protocol::ProjectId;

use crate::tenancy::fill_random_bytes;

/// Maximum UTF-8 byte length of a secret name on the HTTP API surface.
pub const MAX_SECRET_NAME_LEN: usize = 128;

/// Maximum number of host allowlist entries for an `egress` secret.
pub const MAX_SECRET_ALLOW_HOSTS: usize = rvisor_infra_data::sealed::MAX_SECRET_ALLOW_HOSTS;

/// Maximum byte length of a secret value (1 MiB).
pub const MAX_SECRET_VALUE_LEN: usize = rvisor_infra_data::sealed::MAX_SECRET_VALUE_LEN;

/// Lowercase API/JSON representation of [`SecretMountMode`].
pub const fn secret_mode_as_str(mode: SecretMountMode) -> &'static str {
    match mode {
        SecretMountMode::Egress => "egress",
        SecretMountMode::Env => "env",
    }
}

/// Parse an API/JSON secret mount mode string (`"egress"` or `"env"`).
pub fn parse_secret_mode(raw: &str) -> Result<SecretMountMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "egress" => Ok(SecretMountMode::Egress),
        "env" => Ok(SecretMountMode::Env),
        other => Err(format!(
            "invalid secret mode `{other}`: expected `egress` or `env`"
        )),
    }
}

/// Validate a secret name (`1..=128` ASCII `[A-Za-z0-9_.-]`, no `/`, no `..`, no whitespace).
pub fn validate_secret_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_SECRET_NAME_LEN {
        return Err(format!(
            "secret name length {} must be in 1..={MAX_SECRET_NAME_LEN}",
            name.len()
        ));
    }
    if name == "." || name == ".." || name.contains("..") {
        return Err("secret name must not be `.` or contain `..`".to_owned());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(
            "secret name may contain only ASCII letters, digits, `_`, `.`, and `-`".to_owned(),
        );
    }
    Ok(())
}

/// Validate and normalize one `allow_hosts` entry as a lowercase DNS hostname or single-label
/// wildcard (`*.domain.tld`), matching `rvisor-worker-switch::egress_proxy::AllowHostPattern`.
pub fn validate_allow_host(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("allow_hosts entry must not be empty".to_owned());
    }
    if raw.len() > 253 {
        return Err("allow_hosts entry exceeds 253 bytes".to_owned());
    }
    if raw
        .bytes()
        .any(|b| b.is_ascii_whitespace() || matches!(b, b'\r' | b'\n' | b':' | b'/'))
    {
        return Err(
            "allow_hosts entry must not contain whitespace, port, path, or control characters"
                .to_owned(),
        );
    }
    if !raw.is_ascii() {
        return Err("allow_hosts entry must be ASCII".to_owned());
    }

    let lower = raw.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("*.") {
        validate_dns_hostname(rest)?;
        if !rest.contains('.') {
            return Err(
                "wildcard allow_hosts pattern must include at least two trailing DNS labels"
                    .to_owned(),
            );
        }
        Ok(lower)
    } else {
        if lower.contains('*') {
            return Err("wildcard `*` is only permitted as a single leading `*.` label".to_owned());
        }
        validate_dns_hostname(&lower)?;
        Ok(lower)
    }
}

fn validate_dns_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err("DNS hostname must be 1..=253 bytes".to_owned());
    }
    if host.starts_with('.') || host.ends_with('.') {
        return Err("DNS hostname must not start or end with `.`".to_owned());
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("DNS label must be 1..=63 bytes".to_owned());
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("DNS label must not start or end with `-`".to_owned());
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("DNS label contains invalid character".to_owned());
        }
    }
    Ok(())
}

/// Generate a fresh canonical opaque secret ID (`secret-<20-char Crockford base32>`).
pub(crate) fn generate_secret_id() -> Result<String, String> {
    let mut rand = [0u8; 16];
    fill_random_bytes(&mut rand)?;
    Ok(format_opaque_id_from_bytes(ID_PREFIX_SECRET, &rand))
}

/// Overwrite a `String`'s heap buffer with zero bytes without `unsafe`.
fn zeroize_string(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Public metadata view of a tenant secret returned by `POST`/`GET`/`PUT /v1/secrets*`.
///
/// Never includes the raw secret value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretMetadata {
    pub id: String,
    pub name: String,
    pub mode: SecretMountMode,
    pub allow_hosts: Vec<String>,
    pub inject_headers: bool,
    pub inject_body: bool,
    pub version: u64,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl SecretMetadata {
    /// Project a canonical [`SecretRecord`] into public metadata, omitting `value`.
    pub fn from_record(rec: &SecretRecord) -> Self {
        Self {
            id: rec.secret_id.clone(),
            name: rec.name.clone(),
            mode: rec.mode,
            allow_hosts: rec.allow_hosts.clone(),
            inject_headers: rec.substitute_headers,
            inject_body: rec.substitute_body,
            version: rec.version,
            created_at_unix_ms: rec.created_at_unix_ms,
            updated_at_unix_ms: rec.updated_at_unix_ms,
        }
    }
}

impl From<&SecretRecord> for SecretMetadata {
    fn from(rec: &SecretRecord) -> Self {
        Self::from_record(rec)
    }
}

/// Validated input for creating (`POST /v1/secrets`) or upserting (`PUT /v1/secrets/<name>`) a
/// tenant secret.
///
/// [`fmt::Debug`] redacts [`Self::value`] and [`Drop`] zeroizes it.
#[derive(Clone, Eq, PartialEq)]
pub struct CreateOrUpdateSecretRequest {
    pub name: String,
    pub value: String,
    pub mode: SecretMountMode,
    pub allow_hosts: Vec<String>,
    pub inject_headers: bool,
    pub inject_body: bool,
}

impl fmt::Debug for CreateOrUpdateSecretRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateOrUpdateSecretRequest")
            .field("name", &self.name)
            .field(
                "value",
                &format_args!("<REDACTED {} bytes>", self.value.len()),
            )
            .field("mode", &self.mode)
            .field("allow_hosts", &self.allow_hosts)
            .field("inject_headers", &self.inject_headers)
            .field("inject_body", &self.inject_body)
            .finish()
    }
}

impl Drop for CreateOrUpdateSecretRequest {
    fn drop(&mut self) {
        zeroize_string(&mut self.value);
    }
}

impl CreateOrUpdateSecretRequest {
    /// Validate all fields and build a canonical [`SecretRecord`] ready for `RVSR` encoding.
    pub fn to_record(
        &self,
        secret_id: String,
        tenant_id: ProjectId,
        version: u64,
        created_at_unix_ms: u64,
        updated_at_unix_ms: u64,
    ) -> Result<SecretRecord, String> {
        validate_secret_name(&self.name)?;
        if self.value.is_empty() {
            return Err("secret value must not be empty".to_owned());
        }
        if self.value.len() > MAX_SECRET_VALUE_LEN {
            return Err(format!(
                "secret value length {} exceeds maximum {MAX_SECRET_VALUE_LEN}",
                self.value.len()
            ));
        }

        let normalized_hosts = match self.mode {
            SecretMountMode::Egress => {
                if self.allow_hosts.is_empty() {
                    return Err(
                        "egress secrets require at least one `allow_hosts` entry".to_owned()
                    );
                }
                if self.allow_hosts.len() > MAX_SECRET_ALLOW_HOSTS {
                    return Err(format!(
                        "allow_hosts count {} exceeds maximum {MAX_SECRET_ALLOW_HOSTS}",
                        self.allow_hosts.len()
                    ));
                }
                let mut seen = HashSet::with_capacity(self.allow_hosts.len());
                let mut out = Vec::with_capacity(self.allow_hosts.len());
                for raw in &self.allow_hosts {
                    let norm = validate_allow_host(raw)?;
                    if seen.insert(norm.clone()) {
                        out.push(norm);
                    }
                }
                out
            }
            SecretMountMode::Env => {
                if !self.allow_hosts.is_empty() {
                    return Err("env secrets must have an empty `allow_hosts` list".to_owned());
                }
                if self.inject_headers {
                    return Err("`inject_headers` cannot be true for `env` secrets".to_owned());
                }
                if self.inject_body {
                    return Err("`inject_body` cannot be true for `env` secrets".to_owned());
                }
                Vec::new()
            }
        };

        let record = SecretRecord {
            secret_id,
            tenant_id,
            name: self.name.clone(),
            mode: self.mode,
            allow_hosts: normalized_hosts,
            substitute_headers: self.inject_headers,
            substitute_body: self.inject_body,
            value: self.value.as_bytes().to_vec(),
            version,
            created_at_unix_ms,
            updated_at_unix_ms,
        };
        record.validate().map_err(|e| e.to_string())?;
        Ok(record)
    }
}

/// Decrypted secret entry returned exclusively on the internal worker-resolution endpoint
/// (`POST /internal/v1/secrets/resolve`).
///
/// [`fmt::Debug`] redacts [`Self::value`] and [`Drop`] zeroizes it.
#[derive(Clone, Eq, PartialEq)]
pub struct ResolvedSecretEntry {
    pub name: String,
    pub mode: SecretMountMode,
    pub allow_hosts: Vec<String>,
    pub inject_headers: bool,
    pub inject_body: bool,
    pub value: String,
    pub version: u64,
}

impl fmt::Debug for ResolvedSecretEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSecretEntry")
            .field("name", &self.name)
            .field("mode", &self.mode)
            .field("allow_hosts", &self.allow_hosts)
            .field("inject_headers", &self.inject_headers)
            .field("inject_body", &self.inject_body)
            .field(
                "value",
                &format_args!("<REDACTED {} bytes>", self.value.len()),
            )
            .field("version", &self.version)
            .finish()
    }
}

impl Drop for ResolvedSecretEntry {
    fn drop(&mut self) {
        zeroize_string(&mut self.value);
    }
}

impl ResolvedSecretEntry {
    /// Convert a decoded [`SecretRecord`] into a worker-facing [`ResolvedSecretEntry`].
    pub fn try_from_record(rec: &SecretRecord) -> Result<Self, String> {
        let value = String::from_utf8(rec.value.clone())
            .map_err(|_| format!("secret `{}` contains non-UTF-8 bytes", rec.name))?;
        Ok(Self {
            name: rec.name.clone(),
            mode: rec.mode,
            allow_hosts: rec.allow_hosts.clone(),
            inject_headers: rec.substitute_headers,
            inject_body: rec.substitute_body,
            value,
            version: rec.version,
        })
    }
}
