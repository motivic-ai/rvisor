//! Core types, configuration, validation, and redacted handles for the
//! zero-trust MITM egress secret-injection proxy.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use rvisor_common::hex;
use rvisor_protocol::{JobId, ProjectId};

/// Required prefix for every egress secret placeholder injected into a sandbox.
pub const PLACEHOLDER_PREFIX: &str = "rvsec_ph_";

/// Fixed Basic-auth username for `Proxy-Authorization` headers.
pub const PROXY_AUTH_USERNAME: &str = "rvproxy";

/// Minimum number of printable non-whitespace ASCII characters after [`PLACEHOLDER_PREFIX`].
pub const MIN_PLACEHOLDER_SUFFIX_LEN: usize = 8;

/// Default cap on buffered request body bytes when body substitution is enabled (4 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum number of concurrent client connections accepted by the proxy.
pub const DEFAULT_MAX_CONNECTIONS: usize = 4096;

/// Default TLS handshake timeout for both guest-facing MITM and upstream TLS connections.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default TCP connect timeout for upstream dials.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default number of Tokio worker threads for the egress proxy runtime.
pub const DEFAULT_WORKER_THREADS: usize = 2;

/// Number of random bytes encoded as lowercase hex in a generated placeholder.
const PLACEHOLDER_RANDOM_BYTES: usize = 16;

/// Number of random bytes encoded as lowercase hex in a per-sandbox proxy token.
const PROXY_TOKEN_RANDOM_BYTES: usize = 32;

/// Errors returned by the egress secret-injection proxy API.
///
/// Error messages never include secret values, private keys, or proxy tokens.
#[derive(Debug)]
pub enum EgressProxyError {
    /// Proxy server configuration was invalid.
    InvalidConfig(&'static str),
    /// An [`AllowHostPattern`] failed DNS hostname / wildcard validation.
    InvalidHostPattern(String),
    /// An [`EgressSecretRule`] failed validation.
    InvalidSecretRule(String),
    /// No sandbox is currently registered for the given [`JobId`].
    SandboxNotFound(JobId),
    /// A sandbox is already registered for the given [`JobId`].
    SandboxAlreadyRegistered(JobId),
    /// Key generation, CSPRNG, or X.509 signing failed.
    Crypto(String),
    /// TLS configuration or certificate parsing failed.
    Tls(String),
    /// Underlying I/O error.
    Io(io::Error),
}

impl fmt::Display for EgressProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid egress proxy config: {msg}"),
            Self::InvalidHostPattern(msg) => write!(f, "invalid allow_host pattern: {msg}"),
            Self::InvalidSecretRule(msg) => write!(f, "invalid egress secret rule: {msg}"),
            Self::SandboxNotFound(job_id) => write!(f, "sandbox not registered: {job_id:?}"),
            Self::SandboxAlreadyRegistered(job_id) => {
                write!(f, "sandbox already registered: {job_id}")
            }
            Self::Crypto(msg) => write!(f, "egress proxy crypto error: {msg}"),
            Self::Tls(msg) => write!(f, "egress proxy tls error: {msg}"),
            Self::Io(err) => write!(f, "egress proxy io error: {err}"),
        }
    }
}

impl std::error::Error for EgressProxyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for EgressProxyError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Generate a cryptographically random secret placeholder (`rvsec_ph_<32 lowercase hex chars>`).
pub fn generate_placeholder() -> Result<String, EgressProxyError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; PLACEHOLDER_RANDOM_BYTES];
    rng.fill(&mut bytes)
        .map_err(|_| EgressProxyError::Crypto("system CSPRNG failure".into()))?;
    Ok(format!("{PLACEHOLDER_PREFIX}{}", hex::encode_lower(&bytes)))
}

/// Generate a cryptographically random 32-byte lowercase hex proxy token.
pub(crate) fn generate_proxy_token() -> Result<String, EgressProxyError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; PROXY_TOKEN_RANDOM_BYTES];
    rng.fill(&mut bytes)
        .map_err(|_| EgressProxyError::Crypto("system CSPRNG failure".into()))?;
    Ok(hex::encode_lower(&bytes))
}

/// Controls where placeholder substitution is permitted for an [`EgressSecretRule`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecretInjectionScope {
    /// Substitute placeholders in HTTP request headers (default: `true`).
    pub headers: bool,
    /// Substitute placeholders in HTTP request bodies (default: `false`, opt-in).
    pub body: bool,
    /// Maximum buffered request body size in bytes when `body` is `true` (default: 4 MiB).
    pub max_body_bytes: usize,
}

impl Default for SecretInjectionScope {
    fn default() -> Self {
        Self {
            headers: true,
            body: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

/// Validated lowercase ASCII DNS hostname or single-label wildcard (`*.example.com`).
///
/// A wildcard pattern `*.example.com` matches `api.example.com` but does NOT match
/// `example.com`, `a.b.example.com`, or `evil-example.com`.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AllowHostPattern {
    raw: String,
    wildcard_suffix: Option<String>,
}

impl AllowHostPattern {
    /// Parse and validate a host pattern (exact hostname or single-label `*.domain.tld`).
    pub fn parse(raw: &str) -> Result<Self, EgressProxyError> {
        if raw.is_empty() {
            return Err(EgressProxyError::InvalidHostPattern(
                "host pattern must not be empty".into(),
            ));
        }
        if raw.len() > 253 {
            return Err(EgressProxyError::InvalidHostPattern(
                "host pattern exceeds 253 bytes".into(),
            ));
        }
        if raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'\r' || b == b'\n' || b == b':' || b == b'/')
        {
            return Err(EgressProxyError::InvalidHostPattern(
                "host pattern contains whitespace, port, path, or control characters".into(),
            ));
        }
        if !raw.is_ascii() {
            return Err(EgressProxyError::InvalidHostPattern(
                "host pattern must be ASCII".into(),
            ));
        }

        let lower = raw.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("*.") {
            validate_dns_hostname(rest)?;
            if !rest.contains('.') {
                return Err(EgressProxyError::InvalidHostPattern(
                    "wildcard pattern must include at least two trailing DNS labels".into(),
                ));
            }
            let wildcard_suffix = Some(format!(".{rest}"));
            Ok(Self {
                raw: lower,
                wildcard_suffix,
            })
        } else {
            if lower.contains('*') {
                return Err(EgressProxyError::InvalidHostPattern(
                    "wildcard '*' is only permitted as a single leading '*.' label".into(),
                ));
            }
            validate_dns_hostname(&lower)?;
            Ok(Self {
                raw: lower,
                wildcard_suffix: None,
            })
        }
    }

    /// Return the normalized lowercase pattern string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Return `true` if this pattern is a single-label wildcard (`*.domain.tld`).
    pub fn is_wildcard(&self) -> bool {
        self.wildcard_suffix.is_some()
    }

    /// Return `true` if `host` matches this allowlist pattern.
    pub fn matches(&self, host: &str) -> bool {
        if host.is_empty() || !host.is_ascii() {
            return false;
        }
        let lower = host.to_ascii_lowercase();
        let norm = lower.strip_suffix('.').unwrap_or(&lower);
        if norm.is_empty() {
            return false;
        }
        if let Some(ref suffix) = self.wildcard_suffix {
            norm.strip_suffix(suffix.as_str())
                .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('.'))
        } else {
            norm == self.raw
        }
    }
}

impl fmt::Display for AllowHostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn validate_dns_hostname(host: &str) -> Result<(), EgressProxyError> {
    if host.is_empty() || host.len() > 253 {
        return Err(EgressProxyError::InvalidHostPattern(
            "DNS hostname must be 1..=253 bytes".into(),
        ));
    }
    if host.starts_with('.') || host.ends_with('.') {
        return Err(EgressProxyError::InvalidHostPattern(
            "DNS hostname must not start or end with '.'".into(),
        ));
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(EgressProxyError::InvalidHostPattern(
                "DNS label must be 1..=63 bytes".into(),
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(EgressProxyError::InvalidHostPattern(
                "DNS label must not start or end with '-'".into(),
            ));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(EgressProxyError::InvalidHostPattern(
                "DNS label contains invalid character".into(),
            ));
        }
    }
    Ok(())
}

/// A single egress secret injection rule bound to a sandbox.
///
/// [`fmt::Debug`] always redacts [`Self::value`].
#[derive(Clone)]
pub struct EgressSecretRule {
    /// Logical secret name (used for diagnostics; never contains the secret value).
    pub name: String,
    /// Optional guest environment variable name exported by [`SandboxProxyHandle::guest_env`].
    pub env_name: Option<String>,
    /// Opaque placeholder exposed to the guest (must start with [`PLACEHOLDER_PREFIX`]).
    pub placeholder: String,
    /// Real upstream secret value injected only on allowlisted hosts.
    pub value: String,
    /// Non-empty list of destination host patterns permitted to receive this secret.
    pub allow_hosts: Vec<AllowHostPattern>,
    /// Where substitution is permitted (headers and/or opt-in bounded body).
    pub scope: SecretInjectionScope,
}

impl fmt::Debug for EgressSecretRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressSecretRule")
            .field("name", &self.name)
            .field("env_name", &self.env_name)
            .field("placeholder", &self.placeholder)
            .field("value", &"[REDACTED]")
            .field("allow_hosts", &self.allow_hosts)
            .field("scope", &self.scope)
            .finish()
    }
}

impl EgressSecretRule {
    /// Validate this rule before registration or rotation.
    pub fn validate(&self) -> Result<(), EgressProxyError> {
        if self.name.is_empty() {
            return Err(EgressProxyError::InvalidSecretRule(
                "secret name must not be empty".into(),
            ));
        }
        if let Some(ref env) = self.env_name
            && !is_valid_env_name(env)
        {
            return Err(EgressProxyError::InvalidSecretRule(format!(
                "invalid env_name for secret {:?}",
                self.name
            )));
        }
        validate_placeholder(&self.placeholder, &self.name)?;
        if self.value.is_empty() {
            return Err(EgressProxyError::InvalidSecretRule(format!(
                "secret {:?} value must not be empty",
                self.name
            )));
        }
        if self.allow_hosts.is_empty() {
            return Err(EgressProxyError::InvalidSecretRule(format!(
                "secret {:?} must specify at least one allow_hosts pattern",
                self.name
            )));
        }
        Ok(())
    }

    /// Return `true` if any pattern in [`Self::allow_hosts`] matches `host`.
    pub fn matches_host(&self, host: &str) -> bool {
        self.allow_hosts.iter().any(|pat| pat.matches(host))
    }
}

fn validate_placeholder(placeholder: &str, secret_name: &str) -> Result<(), EgressProxyError> {
    let Some(suffix) = placeholder.strip_prefix(PLACEHOLDER_PREFIX) else {
        return Err(EgressProxyError::InvalidSecretRule(format!(
            "placeholder for secret {secret_name:?} must start with {PLACEHOLDER_PREFIX:?}"
        )));
    };
    if suffix.len() < MIN_PLACEHOLDER_SUFFIX_LEN {
        return Err(EgressProxyError::InvalidSecretRule(format!(
            "placeholder for secret {secret_name:?} must have at least {MIN_PLACEHOLDER_SUFFIX_LEN} chars after {PLACEHOLDER_PREFIX:?}"
        )));
    }
    if !placeholder.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(EgressProxyError::InvalidSecretRule(format!(
            "placeholder for secret {secret_name:?} must contain only printable non-whitespace ASCII"
        )));
    }
    Ok(())
}

fn is_valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    let rest_ok = bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_');
    first_ok && rest_ok
}

/// Configuration for [`crate::egress_proxy::EgressProxyServer`].
#[derive(Clone, Debug)]
pub struct EgressProxyConfig {
    /// Local address the proxy listens on (default: `127.0.0.1:0`).
    pub listen_addr: SocketAddr,
    /// Number of Tokio runtime worker threads (default: `2`).
    pub worker_threads: usize,
    /// Maximum concurrent client TCP connections (default: `4096`).
    pub max_connections: usize,
    /// Timeout for TLS handshakes (guest MITM and upstream TLS; default: `5s`).
    pub handshake_timeout: Duration,
    /// Timeout for upstream TCP connects (default: `10s`).
    pub connect_timeout: Duration,
    /// When `false` (default), rejects any resolved upstream IP in a special/protected
    /// or non-public range (loopback, link-local/IMDS, RFC1918, etc.) with `403 Forbidden`.
    pub allow_private_upstreams: bool,
    /// Additional DER-encoded X.509 root CA certificates trusted for upstream TLS verification
    /// alongside Mozilla's `webpki-roots` (useful for hermetic tests or private CAs).
    pub extra_upstream_roots_der: Vec<Vec<u8>>,
    /// Optional hostname-to-`SocketAddr` overrides bypassing DNS resolution while preserving
    /// SNI and X.509 SAN verification for the original hostname.
    pub host_overrides: HashMap<String, SocketAddr>,
}

impl Default for EgressProxyConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            worker_threads: DEFAULT_WORKER_THREADS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            allow_private_upstreams: false,
            extra_upstream_roots_der: Vec::new(),
            host_overrides: HashMap::new(),
        }
    }
}

/// Live operational counters for [`crate::egress_proxy::EgressProxyServer`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EgressProxyStats {
    pub registered_sandboxes: u64,
    pub active_connections: u64,
    pub auth_failures: u64,
    pub ssrf_blocked: u64,
    pub connect_passthrough: u64,
    pub connect_mitm: u64,
    pub http_forwarded: u64,
    pub header_substitutions: u64,
    pub body_substitutions: u64,
    pub body_too_large: u64,
    pub upstream_errors: u64,
}

/// Per-sandbox credentials, ephemeral CA certificate, and guest environment builder
/// returned by [`crate::egress_proxy::EgressProxyServer::register_sandbox`].
///
/// [`fmt::Debug`] always redacts [`Self::proxy_token`].
#[derive(Clone)]
pub struct SandboxProxyHandle {
    job_id: JobId,
    tenant_id: ProjectId,
    ca_cert_pem: String,
    ca_cert_der: Vec<u8>,
    proxy_token: String,
    placeholder_envs: Vec<(String, String)>,
}

impl fmt::Debug for SandboxProxyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SandboxProxyHandle")
            .field("job_id", &self.job_id)
            .field("tenant_id", &self.tenant_id)
            .field("ca_cert_der_len", &self.ca_cert_der.len())
            .field("proxy_token", &"[REDACTED]")
            .field("placeholder_env_count", &self.placeholder_envs.len())
            .finish()
    }
}

impl SandboxProxyHandle {
    pub(crate) fn new(
        job_id: JobId,
        tenant_id: ProjectId,
        ca_cert_pem: String,
        ca_cert_der: Vec<u8>,
        proxy_token: String,
        placeholder_envs: Vec<(String, String)>,
    ) -> Self {
        Self {
            job_id,
            tenant_id,
            ca_cert_pem,
            ca_cert_der,
            proxy_token,
            placeholder_envs,
        }
    }

    /// Sandbox job identifier.
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Owning tenant identifier.
    pub fn tenant_id(&self) -> ProjectId {
        self.tenant_id
    }

    /// PEM-encoded ephemeral ECDSA P-256 root CA certificate for this sandbox.
    pub fn ca_cert_pem(&self) -> &str {
        &self.ca_cert_pem
    }

    /// DER-encoded ephemeral ECDSA P-256 root CA certificate for this sandbox.
    pub fn ca_cert_der(&self) -> &[u8] {
        &self.ca_cert_der
    }

    /// Per-sandbox `Proxy-Authorization` secret token.
    pub fn proxy_token(&self) -> &str {
        &self.proxy_token
    }

    /// Format the proxy URL (`http://rvproxy:<proxy_token>@<proxy_addr>`) for this sandbox.
    pub fn proxy_url(&self, proxy_addr: SocketAddr) -> String {
        format!(
            "http://{PROXY_AUTH_USERNAME}:{}@{proxy_addr}",
            self.proxy_token
        )
    }

    /// Build the environment variables to inject into the sandbox guest:
    /// proxy URLs (`HTTP_PROXY`/`http_proxy`/`HTTPS_PROXY`/`https_proxy`),
    /// CA bundle paths (`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`),
    /// and each secret rule's `(env_name, placeholder)` pair.
    pub fn guest_env(&self, proxy_addr: SocketAddr, ca_bundle_path: &str) -> Vec<(String, String)> {
        let url = self.proxy_url(proxy_addr);
        let mut env = Vec::with_capacity(7 + self.placeholder_envs.len());
        env.push(("HTTP_PROXY".to_owned(), url.clone()));
        env.push(("http_proxy".to_owned(), url.clone()));
        env.push(("HTTPS_PROXY".to_owned(), url.clone()));
        env.push(("https_proxy".to_owned(), url));
        env.push(("SSL_CERT_FILE".to_owned(), ca_bundle_path.to_owned()));
        env.push(("REQUESTS_CA_BUNDLE".to_owned(), ca_bundle_path.to_owned()));
        env.push(("NODE_EXTRA_CA_CERTS".to_owned(), ca_bundle_path.to_owned()));
        for (name, placeholder) in &self.placeholder_envs {
            env.push((name.clone(), placeholder.clone()));
        }
        env
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
