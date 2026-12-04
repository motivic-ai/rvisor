use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::types::{
    ENV_API_KEY, ENV_API_KEY_FILE, ENV_API_URL, ENV_INTERNAL_URL, ENV_RPC_CA_CERT,
    ENV_RPC_SERVER_NAME, ENV_RPC_URL,
};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Resolve the API base URL from an environment lookup function (`RVISOR_API_URL`).
pub fn resolve_api_url_with<F>(get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    env_nonempty(get_var, ENV_API_URL)
}

/// Resolve the internal admin API URL from an environment lookup function (`RVISOR_INTERNAL_URL`).
pub fn resolve_internal_url_with<F>(get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    env_nonempty(get_var, ENV_INTERNAL_URL)
}

/// Resolve the optional API key from an environment lookup function (`RVISOR_API_KEY`).
pub fn resolve_api_key_with<F>(get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    env_nonempty(get_var, ENV_API_KEY)
}

fn env_nonempty<F>(mut get_var: F, key: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    get_var(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Read an API key file: one key, surrounding whitespace trimmed.
pub fn read_api_key_file(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        Error::InvalidConfig(format!(
            "cannot read API key file `{}`: {e}",
            path.display()
        ))
    })?;
    let key = text.trim();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return Err(Error::InvalidConfig(format!(
            "API key file `{}` must hold one key without whitespace",
            path.display()
        )));
    }
    Ok(key.to_owned())
}

/// Resolve the API base URL from the current process environment.
pub fn resolve_api_url_from_env() -> Option<String> {
    resolve_api_url_with(|k| std::env::var(k).ok())
}

/// Resolve the internal admin API URL from the current process environment (`RVISOR_INTERNAL_URL`).
pub fn resolve_internal_url_from_env() -> Option<String> {
    resolve_internal_url_with(|k| std::env::var(k).ok())
}

/// Resolve the optional API key from the current process environment.
pub fn resolve_api_key_from_env() -> Option<String> {
    resolve_api_key_with(|k| std::env::var(k).ok())
}

/// Configuration for [`crate::Client`] and [`crate::admin::AdminClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub keep_alive: bool,
    /// `rvrp://` / `rvrps://` endpoint for create/get/list/terminate (`None`: HTTP only, unless
    /// `base_url` itself uses an `rvrp` scheme).
    pub rpc_url: Option<String>,
    /// PEM CA certificate file trusted for `rvrps://`.
    pub rpc_ca_cert: Option<String>,
    /// TLS server name for `rvrps://` (defaults to the URL host).
    pub rpc_server_name: Option<String>,
}

impl ClientConfig {
    /// Construct configuration targeting `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
            rpc_url: None,
            rpc_ca_cert: None,
            rpc_server_name: None,
        }
    }

    /// Construct configuration from environment variables:
    /// `RVISOR_API_URL`, optional `RVISOR_API_KEY` (or `RVISOR_API_KEY_FILE`), and optional
    /// `RVISOR_RPC_URL` (+ `RVISOR_RPC_CA_CERT`, `RVISOR_RPC_SERVER_NAME`).
    pub fn from_env() -> Result<Self> {
        Self::from_env_with(|k| std::env::var(k).ok(), None, None)
    }

    /// Construct configuration from environment variables with optional explicit URL and API key overrides.
    pub fn from_env_with_overrides(
        url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self> {
        Self::from_env_with(|k| std::env::var(k).ok(), url_override, api_key_override)
    }

    /// Construct configuration from a custom env lookup function (deterministic for tests).
    ///
    /// An explicit `url_override` replaces both `RVISOR_API_URL` and `RVISOR_RPC_URL` (use an
    /// `rvrp://` override to talk RVRP only). Without an API URL, `RVISOR_RPC_URL` alone suffices.
    pub fn from_env_with<F>(
        mut get_var: F,
        url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let (base_url, rpc_url) = match url_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => (u.to_owned(), None),
            None => {
                let rpc = env_nonempty(&mut get_var, ENV_RPC_URL);
                match (resolve_api_url_with(&mut get_var), rpc) {
                    (Some(api), rpc) => (api, rpc),
                    (None, Some(rpc)) => (rpc, None),
                    (None, None) => {
                        return Err(Error::InvalidConfig(format!(
                            "API URL not configured; set {ENV_API_URL} (or {ENV_RPC_URL}) or pass --url"
                        )));
                    }
                }
            }
        };
        let api_key = match api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => Some(k.to_owned()),
            None => match resolve_api_key_with(&mut get_var) {
                Some(k) => Some(k),
                None => get_var(ENV_API_KEY_FILE)
                    .filter(|p| !p.trim().is_empty())
                    .map(|p| read_api_key_file(Path::new(p.trim())))
                    .transpose()?,
            },
        };
        Ok(Self {
            base_url,
            api_key,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
            rpc_url,
            rpc_ca_cert: env_nonempty(&mut get_var, ENV_RPC_CA_CERT),
            rpc_server_name: env_nonempty(&mut get_var, ENV_RPC_SERVER_NAME),
        })
    }

    /// Construct internal admin configuration from environment variables:
    /// `RVISOR_INTERNAL_URL` and optional `RVISOR_API_KEY` (or `RVISOR_API_KEY_FILE`).
    pub fn from_env_internal() -> Result<Self> {
        Self::from_env_internal_with(|k| std::env::var(k).ok(), None, None)
    }

    /// Construct internal admin configuration from environment variables with optional overrides.
    pub fn from_env_internal_with_overrides(
        internal_url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self> {
        Self::from_env_internal_with(
            |k| std::env::var(k).ok(),
            internal_url_override,
            api_key_override,
        )
    }

    /// Construct internal admin configuration from a custom env lookup function.
    pub fn from_env_internal_with<F>(
        mut get_var: F,
        internal_url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let base_url = match internal_url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => u.to_owned(),
            None => resolve_internal_url_with(&mut get_var).ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "internal API URL not configured; set {ENV_INTERNAL_URL} or pass --internal-url"
                ))
            })?,
        };
        let api_key = match api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => Some(k.to_owned()),
            None => match resolve_api_key_with(&mut get_var) {
                Some(k) => Some(k),
                None => get_var(ENV_API_KEY_FILE)
                    .filter(|p| !p.trim().is_empty())
                    .map(|p| read_api_key_file(Path::new(p.trim())))
                    .transpose()?,
            },
        };
        Ok(Self {
            base_url,
            api_key,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            keep_alive: true,
            rpc_url: None,
            rpc_ca_cert: None,
            rpc_server_name: None,
        })
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        let key = api_key.into();
        self.api_key = if key.trim().is_empty() {
            None
        } else {
            Some(key)
        };
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Enable or disable HTTP/1.1 keep-alive connection reuse.
    pub fn with_keep_alive(mut self, keep_alive: bool) -> Self {
        self.keep_alive = keep_alive;
        self
    }

    /// Route sandbox lifecycle calls over `RVRP` at `rpc_url` (`rvrp://` or `rvrps://`).
    pub fn with_rpc_url(mut self, rpc_url: impl Into<String>) -> Self {
        self.rpc_url = Some(rpc_url.into());
        self
    }

    /// Trust the PEM CA certificate at `path` for `rvrps://`.
    pub fn with_rpc_ca_cert(mut self, path: impl Into<String>) -> Self {
        self.rpc_ca_cert = Some(path.into());
        self
    }

    /// Override the TLS server name for `rvrps://`.
    pub fn with_rpc_server_name(mut self, name: impl Into<String>) -> Self {
        self.rpc_server_name = Some(name.into());
        self
    }
}
