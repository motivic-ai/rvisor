use std::io;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::TenantId;

use crate::service_router::{
    HashedServiceAuth, HashedServiceToken, ServiceAuthConfig, ServiceAuthSnapshot,
};

use super::codec::json;
use super::config::ApiClientConfig;
use super::http::{HttpApiClient, percent_encode_query};
use super::parsers::{api_error, parse_error_envelope, required_bool, required_str, required_u64};
use super::types::ApiClientError;

// ===========================================================================
// 4b. `ServiceAuthFeed`: `GET /v1/internal/ingress/service-auth` Poller (Issue 278)
// ===========================================================================

/// `GET <path>?service_id=<id>`: the API's hashed tokens and `auth_required` for one service.
pub const SERVICE_AUTH_SNAPSHOT_PATH: &str = "/v1/internal/ingress/service-auth";

/// The only `token_hash` scheme this router can check.
pub const SERVICE_TOKEN_HASH_SCHEME: &str = "rvisor-service-token-v1";

/// A snapshot whose `max_age_ms` is below this is malformed: it could never be fresh for long.
pub const MIN_SERVICE_AUTH_MAX_AGE: Duration = Duration::from_millis(200);

/// The feed never polls faster than this, whatever its config or the snapshot says.
pub const MIN_SERVICE_AUTH_POLL: Duration = Duration::from_millis(50);

/// Configuration for [`ServiceAuthFeed`].
#[derive(Clone, Debug)]
pub struct ServiceAuthFeedConfig {
    /// Sends `signer_token`, else `bearer_token` (admin or `--ingress-signer-token`).
    pub client: ApiClientConfig,
    pub service_id: String,
    /// A snapshot naming another owner is refused: this router serves one tenant.
    pub tenant_id: TenantId,
    /// Fixed refetch cadence (default 1 s), capped at half the snapshot's `max_age_ms` and
    /// floored at [`MIN_SERVICE_AUTH_POLL`].
    pub poll_interval: Duration,
}

impl ServiceAuthFeedConfig {
    pub fn new(
        client: ApiClientConfig,
        service_id: impl Into<String>,
        tenant_id: TenantId,
    ) -> Self {
        Self {
            client,
            service_id: service_id.into(),
            tenant_id,
            poll_interval: Duration::from_secs(1),
        }
    }
}

/// Fetch one snapshot. Its `fetched_at` is when this call started.
pub fn fetch_service_auth_snapshot(
    config: &ServiceAuthFeedConfig,
) -> Result<ServiceAuthSnapshot, ApiClientError> {
    let fetched_at = Instant::now();
    let client = HttpApiClient::new(config.client.clone());
    let path = format!(
        "{SERVICE_AUTH_SNAPSHOT_PATH}?service_id={}",
        percent_encode_query(&config.service_id)
    );
    let token = config
        .client
        .signer_token
        .as_deref()
        .or(config.client.bearer_token.as_deref());
    let resp = client.request("GET", &path, None, token, config.client.io_timeout)?;
    if resp.status != 200 {
        let (code, stamp) = parse_error_envelope(&resp.body)?;
        return Err(api_error(resp.status, code, stamp));
    }
    parse_service_auth_snapshot(&resp.body, config, fetched_at)
}

pub(super) fn parse_service_auth_snapshot(
    body: &[u8],
    config: &ServiceAuthFeedConfig,
    fetched_at: Instant,
) -> Result<ServiceAuthSnapshot, ApiClientError> {
    let bad = |msg: &str| ApiClientError::InvalidResponse(format!("service-auth snapshot: {msg}"));
    let val = json::parse_bytes(body)?;
    let obj = val.as_object().ok_or_else(|| bad("not a JSON object"))?;
    if required_str(obj, "service_id")? != config.service_id {
        return Err(bad("names another service"));
    }
    if required_u64(obj, "tenant_id")? != config.tenant_id {
        return Err(bad("names another tenant"));
    }
    if required_str(obj, "token_hash")? != SERVICE_TOKEN_HASH_SCHEME {
        return Err(bad("unknown token_hash scheme"));
    }
    let auth_required = required_bool(obj, "auth_required")?;
    let max_age = Duration::from_millis(required_u64(obj, "max_age_ms")?);
    if max_age < MIN_SERVICE_AUTH_MAX_AGE {
        return Err(bad("max_age_ms below the router's floor"));
    }
    let entries = obj
        .get("tokens")
        .and_then(json::JsonValue::as_array)
        .ok_or_else(|| bad("missing `tokens` array"))?;
    let mut tokens = Vec::with_capacity(entries.len());
    for entry in entries {
        let e = entry
            .as_object()
            .ok_or_else(|| bad("token is not an object"))?;
        tokens.push(HashedServiceToken {
            token_id: required_str(e, "token_id")?.to_owned(),
            salt: decode_hex_array(required_str(e, "salt_hex")?)
                .ok_or_else(|| bad("salt_hex is not 32 hex digits"))?,
            hash: decode_hex_array(required_str(e, "hash_hex")?)
                .ok_or_else(|| bad("hash_hex is not 64 hex digits"))?,
        });
    }
    Ok(ServiceAuthSnapshot {
        auth_required,
        tokens,
        fetched_at,
        max_age,
    })
}

pub(crate) fn decode_hex_array<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; N];
    for (i, [hi, lo]) in digits.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

/// Background poller keeping a [`HashedServiceAuth`] fed from the API on a fixed cadence.
///
/// - A good `200` replaces the snapshot; its age counts from when its fetch started.
/// - Any other HTTP answer (`404 service_not_found`, `403`, `5xx`) or a malformed or foreign
///   snapshot clears it: deny everything until the next good fetch.
/// - A transport error keeps the last snapshot, which denies by itself once `max_age` passes.
pub struct ServiceAuthFeed {
    auth: Arc<HashedServiceAuth>,
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl ServiceAuthFeed {
    /// Start polling into a fresh [`HashedServiceAuth`] (deny-all until the first snapshot).
    pub fn start(config: ServiceAuthFeedConfig) -> io::Result<Self> {
        let auth = Arc::new(HashedServiceAuth::new());
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let auth_bg = Arc::clone(&auth);
        let thread = thread::Builder::new()
            .name(format!("rvisor-svc-auth-{}", config.service_id))
            .spawn(move || {
                loop {
                    let started = Instant::now();
                    let wait = match fetch_service_auth_snapshot(&config) {
                        Ok(snap) => {
                            let wait = config.poll_interval.min(snap.max_age / 2);
                            auth_bg.install(snap);
                            wait
                        }
                        Err(ApiClientError::Io(_)) => config.poll_interval,
                        Err(_) => {
                            auth_bg.clear();
                            config.poll_interval
                        }
                    };
                    let left = wait
                        .max(MIN_SERVICE_AUTH_POLL)
                        .saturating_sub(started.elapsed());
                    match stop_rx.recv_timeout(left) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        _ => return,
                    }
                }
            })?;
        Ok(Self {
            auth,
            stop: Some(stop_tx),
            thread: Some(thread),
        })
    }

    pub fn auth(&self) -> &Arc<HashedServiceAuth> {
        &self.auth
    }

    /// The router gate this feed keeps current.
    pub fn auth_config(&self) -> ServiceAuthConfig {
        ServiceAuthConfig::HashedTokens(Arc::clone(&self.auth))
    }
}

impl Drop for ServiceAuthFeed {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
