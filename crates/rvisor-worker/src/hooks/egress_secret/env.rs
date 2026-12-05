//! Guest environment construction, secret binding validation, and redaction
//! for the per-worker egress secret-injection proxy hook.

use std::collections::HashSet;
use std::fmt;
use std::io;

use rvisor_worker_switch::egress_proxy::{
    AllowHostPattern, EgressProxyAdminError, EgressProxyError, EgressSecretRule,
    SecretInjectionScope, generate_placeholder,
};

/// Default path inside the guest filesystem where the sandbox's ephemeral CA
/// certificate PEM bundle is staged.
pub const DEFAULT_GUEST_CA_BUNDLE_PATH: &str = "/etc/ssl/certs/rvisor-egress-ca.pem";

/// Default `NO_PROXY` / `no_proxy` bypass list injected alongside proxy URLs.
pub const DEFAULT_NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// Errors returned by [`super::EgressSecretProxyHook`] and guest secret/env helpers.
///
/// Display and Debug representations never include real secret values or proxy tokens.
#[derive(Debug)]
pub enum EgressSecretHookError {
    /// An environment variable name was empty or contained invalid characters (`=`, NUL, CR, LF).
    InvalidEnvName(String),
    /// Two bindings or extra environment entries declared the same variable name.
    DuplicateEnvName(String),
    /// A binding or extra environment entry collided with a reserved proxy/CA variable name.
    ReservedEnvName(String),
    /// A proxy-injected secret binding had an empty secret value.
    EmptySecretValue { env_name: String },
    /// A proxy-injected secret binding specified no `allow_hosts` patterns.
    EmptyAllowHosts { env_name: String },
    /// Underlying egress proxy registration or placeholder generation error.
    Proxy(EgressProxyError),
    /// Switch-hosted egress proxy Unix-socket admin RPC error.
    Admin(EgressProxyAdminError),
    /// Host-side ephemeral CA PEM staging I/O error.
    CaStage(io::Error),
}

impl fmt::Display for EgressSecretHookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEnvName(name) => {
                write!(f, "invalid guest environment variable name: {name:?}")
            }
            Self::DuplicateEnvName(name) => {
                write!(f, "duplicate guest environment variable name: {name:?}")
            }
            Self::ReservedEnvName(name) => {
                write!(
                    f,
                    "guest environment variable collides with reserved proxy/CA variable: {name:?}"
                )
            }
            Self::EmptySecretValue { env_name } => {
                write!(
                    f,
                    "proxy-injected secret value must not be empty for {env_name:?}"
                )
            }
            Self::EmptyAllowHosts { env_name } => {
                write!(
                    f,
                    "proxy-injected secret {env_name:?} must specify at least one allow_hosts pattern"
                )
            }
            Self::Proxy(err) => write!(f, "egress proxy error: {err}"),
            Self::Admin(err) => write!(f, "egress proxy admin RPC error: {err}"),
            Self::CaStage(err) => write!(f, "egress CA staging error: {err}"),
        }
    }
}

impl std::error::Error for EgressSecretHookError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Proxy(err) => Some(err),
            Self::Admin(err) => Some(err),
            Self::CaStage(err) => Some(err),
            _ => None,
        }
    }
}

impl From<EgressProxyError> for EgressSecretHookError {
    fn from(err: EgressProxyError) -> Self {
        Self::Proxy(err)
    }
}

impl From<EgressProxyAdminError> for EgressSecretHookError {
    fn from(err: EgressProxyAdminError) -> Self {
        Self::Admin(err)
    }
}

impl From<io::Error> for EgressSecretHookError {
    fn from(err: io::Error) -> Self {
        Self::CaStage(err)
    }
}

/// Injection mode for a single sandbox secret binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EgressSecretMode {
    /// Zero-trust MITM proxy injection: generates an opaque `rvsec_ph_<random>`
    /// placeholder for the guest environment and registers an [`EgressSecretRule`]
    /// with the worker's egress proxy so the real credential is substituted only
    /// on matching `allow_hosts`.
    ProxyInjected {
        allow_hosts: Vec<AllowHostPattern>,
        scope: SecretInjectionScope,
    },
    /// Trusted Function/Server mode: injects `env_name=real_value` directly into
    /// the guest environment without registering a proxy rule.
    DirectEnv,
}

/// Describes one secret bound to a sandbox in either proxy-injected or direct-env mode.
///
/// [`fmt::Debug`] always redacts [`Self::value`].
#[derive(Clone)]
pub struct EgressSecretBinding {
    pub env_name: String,
    pub value: String,
    pub mode: EgressSecretMode,
}

impl EgressSecretBinding {
    /// Construct a proxy-injected secret binding.
    pub fn proxy_injected(
        env_name: impl Into<String>,
        value: impl Into<String>,
        allow_hosts: Vec<AllowHostPattern>,
        scope: SecretInjectionScope,
    ) -> Self {
        Self {
            env_name: env_name.into(),
            value: value.into(),
            mode: EgressSecretMode::ProxyInjected { allow_hosts, scope },
        }
    }

    /// Construct a direct-environment secret binding (trusted Function/Server mode).
    pub fn direct_env(env_name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            env_name: env_name.into(),
            value: value.into(),
            mode: EgressSecretMode::DirectEnv,
        }
    }
}

impl fmt::Debug for EgressSecretBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EgressSecretBinding")
            .field("env_name", &self.env_name)
            .field("value", &"<redacted>")
            .field("mode", &self.mode)
            .finish()
    }
}

/// Validated secret bindings split into proxy registration rules and guest
/// environment pairs (placeholders for proxy-injected secrets, direct values
/// for [`EgressSecretMode::DirectEnv`] bindings).
///
/// [`fmt::Debug`] always redacts secret values.
#[derive(Clone)]
pub struct PreparedSandboxSecrets {
    /// Rules to register with the per-worker egress proxy.
    pub proxy_rules: Vec<EgressSecretRule>,
    /// Guest environment variable pairs (`(env_name, placeholder_or_direct_value)`).
    pub secret_env_vars: Vec<(String, String)>,
}

impl fmt::Debug for PreparedSandboxSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_names: Vec<&str> = self
            .secret_env_vars
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        f.debug_struct("PreparedSandboxSecrets")
            .field("proxy_rules", &self.proxy_rules)
            .field("secret_env_names", &env_names)
            .field("secret_env_values", &"<redacted>")
            .finish()
    }
}

/// Validate a guest environment variable name.
///
/// Rejects empty names and names containing `=`, NUL (`\0`), CR (`\r`), or LF (`\n`).
pub fn validate_env_name(name: &str) -> Result<(), EgressSecretHookError> {
    if name.is_empty()
        || name
            .bytes()
            .any(|b| matches!(b, b'=' | b'\0' | b'\r' | b'\n'))
    {
        return Err(EgressSecretHookError::InvalidEnvName(name.to_owned()));
    }
    Ok(())
}

/// Return `true` if `name` collides (case-insensitively) with any proxy or CA
/// environment variable managed by the egress secret hook.
pub(crate) fn is_reserved_proxy_env_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "NO_PROXY"
            | "SSL_CERT_FILE"
            | "REQUESTS_CA_BUNDLE"
            | "NODE_EXTRA_CA_CERTS"
    )
}

/// Validate `bindings`, generate `rvsec_ph_<random>` placeholders for every
/// [`EgressSecretMode::ProxyInjected`] entry, and return the resulting proxy rules
/// and guest environment variable pairs.
pub fn prepare_sandbox_secrets(
    bindings: &[EgressSecretBinding],
) -> Result<PreparedSandboxSecrets, EgressSecretHookError> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(bindings.len());
    let mut proxy_rules = Vec::new();
    let mut secret_env_vars = Vec::with_capacity(bindings.len());

    for binding in bindings {
        validate_env_name(&binding.env_name)?;
        if is_reserved_proxy_env_name(&binding.env_name) {
            return Err(EgressSecretHookError::ReservedEnvName(
                binding.env_name.clone(),
            ));
        }
        if !seen.insert(binding.env_name.as_str()) {
            return Err(EgressSecretHookError::DuplicateEnvName(
                binding.env_name.clone(),
            ));
        }

        match &binding.mode {
            EgressSecretMode::ProxyInjected { allow_hosts, scope } => {
                if binding.value.is_empty() {
                    return Err(EgressSecretHookError::EmptySecretValue {
                        env_name: binding.env_name.clone(),
                    });
                }
                if allow_hosts.is_empty() {
                    return Err(EgressSecretHookError::EmptyAllowHosts {
                        env_name: binding.env_name.clone(),
                    });
                }
                let placeholder = generate_placeholder()?;
                let rule = EgressSecretRule {
                    name: binding.env_name.clone(),
                    env_name: Some(binding.env_name.clone()),
                    placeholder: placeholder.clone(),
                    value: binding.value.clone(),
                    allow_hosts: allow_hosts.clone(),
                    scope: *scope,
                };
                rule.validate()?;
                proxy_rules.push(rule);
                secret_env_vars.push((binding.env_name.clone(), placeholder));
            }
            EgressSecretMode::DirectEnv => {
                secret_env_vars.push((binding.env_name.clone(), binding.value.clone()));
            }
        }
    }

    Ok(PreparedSandboxSecrets {
        proxy_rules,
        secret_env_vars,
    })
}

/// Build the full guest proxy, CA bundle, `NO_PROXY`, and secret environment variable
/// list for a sandbox with proxy-injected secrets.
///
/// Validates all names in `extra_env_vars` and rejects invalid names, duplicates,
/// or collisions with reserved proxy/CA variable names.
pub fn build_guest_proxy_env(
    proxy_url: &str,
    guest_ca_path: &str,
    no_proxy: Option<&str>,
    extra_env_vars: &[(String, String)],
) -> Result<Vec<(String, String)>, EgressSecretHookError> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(extra_env_vars.len());
    for (name, _) in extra_env_vars {
        validate_env_name(name)?;
        if is_reserved_proxy_env_name(name) {
            return Err(EgressSecretHookError::ReservedEnvName(name.clone()));
        }
        if !seen.insert(name.as_str()) {
            return Err(EgressSecretHookError::DuplicateEnvName(name.clone()));
        }
    }

    let no_proxy_val = no_proxy.unwrap_or(DEFAULT_NO_PROXY);
    let extra_no_proxy = if no_proxy_val.is_empty() { 0 } else { 2 };
    let mut env = Vec::with_capacity(7 + extra_no_proxy + extra_env_vars.len());

    env.push(("HTTP_PROXY".to_owned(), proxy_url.to_owned()));
    env.push(("HTTPS_PROXY".to_owned(), proxy_url.to_owned()));
    env.push(("http_proxy".to_owned(), proxy_url.to_owned()));
    env.push(("https_proxy".to_owned(), proxy_url.to_owned()));
    env.push(("SSL_CERT_FILE".to_owned(), guest_ca_path.to_owned()));
    env.push(("REQUESTS_CA_BUNDLE".to_owned(), guest_ca_path.to_owned()));
    env.push(("NODE_EXTRA_CA_CERTS".to_owned(), guest_ca_path.to_owned()));

    if !no_proxy_val.is_empty() {
        env.push(("NO_PROXY".to_owned(), no_proxy_val.to_owned()));
        env.push(("no_proxy".to_owned(), no_proxy_val.to_owned()));
    }

    for (name, val) in extra_env_vars {
        env.push((name.clone(), val.clone()));
    }

    Ok(env)
}
