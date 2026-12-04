//! AWS EC2 IMDSv2 spot reclaim and rebalance recommendation client.

use std::time::{Duration, Instant};

use rvisor_common::json;

use super::http::{
    HttpResponse, decode_utf8_body, send_http_request, validate_header_safe, validate_path_safe,
};
use super::{
    CloudMetadataAdapter, DEFAULT_RECLAIM_FALLBACK_MS, ImdsConfig, ImdsError, ImdsPollOutcome,
    MAX_HTTP_BODY_BYTES, MetadataProviderKind, RebalanceNotice, ReclaimNotice, current_unix_ms,
    parse_rfc3339_utc_unix_ms,
};

const IMDS_TOKEN_PATH: &str = "/latest/api/token";
const IMDS_RECLAIM_PATH: &str = "/latest/meta-data/spot/instance-action";
const IMDS_REBALANCE_PATH: &str = "/latest/meta-data/events/recommendations/rebalance";

struct CachedToken {
    value: String,
    refresh_at: Instant,
}

/// Stateful IMDSv2 client maintaining a cached session token across polls.
pub struct ImdsClient {
    config: ImdsConfig,
    token: Option<CachedToken>,
}

impl ImdsClient {
    pub fn new(config: ImdsConfig) -> Self {
        Self {
            config,
            token: None,
        }
    }

    pub fn config(&self) -> &ImdsConfig {
        &self.config
    }

    /// Clear any cached IMDSv2 token (forces fresh acquisition on next request).
    pub fn clear_token(&mut self) {
        self.token = None;
    }

    /// Execute one IMDS poll cycle for both reclaim action and rebalance
    /// recommendation notices.
    ///
    /// Once a `200 OK` reclaim notice is obtained, a subsequent failure on the
    /// rebalance endpoint is treated as best-effort (`None`) so the critical
    /// reclaim notice is never discarded.
    pub fn poll_once(&mut self) -> Result<ImdsPollOutcome, ImdsError> {
        self.poll_once_at(current_unix_ms())
    }

    /// Deterministic variant of [`Self::poll_once`] using an explicit `now_unix_ms`.
    pub fn poll_once_at(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let reclaim = match self.get_metadata(IMDS_RECLAIM_PATH)? {
            Some(body) => Some(parse_reclaim_notice_at(
                &body,
                self.config.configured_reclaim_notice_ms,
                now_unix_ms,
            )),
            None => None,
        };
        let rebalance = match self.get_metadata(IMDS_REBALANCE_PATH) {
            Ok(Some(body)) => Some(parse_rebalance_notice(&body)),
            Ok(None) => None,
            Err(_) if reclaim.is_some() => None,
            Err(err) => return Err(err),
        };
        Ok(ImdsPollOutcome { rebalance, reclaim })
    }

    /// Fetch an IMDS metadata item with IMDSv2 token caching and automatic
    /// single-retry refresh on `401 Unauthorized`.
    ///
    /// Returns `Ok(None)` on `404 Not Found`.
    pub fn get_metadata(&mut self, path: &str) -> Result<Option<String>, ImdsError> {
        validate_path_safe(path)?;
        let token = self.ensure_token()?;
        let resp = self.http_request(
            "GET",
            &self.config.endpoint.full_path(path),
            &[("X-aws-ec2-metadata-token", &token)],
        )?;
        match resp.status {
            200 => Ok(Some(decode_utf8_body(&resp.body)?)),
            404 => Ok(None),
            401 => {
                // Token expired or rejected: refresh once and retry.
                self.token = None;
                let fresh = self.acquire_token()?;
                let retry = self.http_request(
                    "GET",
                    &self.config.endpoint.full_path(path),
                    &[("X-aws-ec2-metadata-token", &fresh)],
                )?;
                match retry.status {
                    200 => Ok(Some(decode_utf8_body(&retry.body)?)),
                    404 => Ok(None),
                    code => Err(ImdsError::HttpStatus(code)),
                }
            }
            code => Err(ImdsError::HttpStatus(code)),
        }
    }

    fn ensure_token(&mut self) -> Result<String, ImdsError> {
        let now = Instant::now();
        if let Some(ref cached) = self.token
            && now < cached.refresh_at
        {
            return Ok(cached.value.clone());
        }
        self.acquire_token()
    }

    fn acquire_token(&mut self) -> Result<String, ImdsError> {
        let ttl = self.config.token_ttl_secs.clamp(1, 21_600);
        let ttl_str = ttl.to_string();
        let resp = self.http_request(
            "PUT",
            &self.config.endpoint.full_path(IMDS_TOKEN_PATH),
            &[
                ("X-aws-ec2-metadata-token-ttl-seconds", &ttl_str),
                ("Content-Length", "0"),
            ],
        )?;
        if resp.status != 200 {
            return Err(ImdsError::HttpStatus(resp.status));
        }
        let raw_token = decode_utf8_body(&resp.body)?;
        let token = raw_token.trim().to_owned();
        if token.is_empty() {
            return Err(ImdsError::Protocol("IMDSv2 returned empty token".into()));
        }
        validate_header_safe(&token, "IMDSv2 token")?;

        let safe_ttl = if ttl > 60 { ttl - 60 } else { (ttl / 2).max(1) };
        let refresh_at = Instant::now() + Duration::from_secs(safe_ttl);
        self.token = Some(CachedToken {
            value: token.clone(),
            refresh_at,
        });
        Ok(token)
    }

    fn http_request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, ImdsError> {
        send_http_request(
            &self.config.endpoint,
            method,
            path,
            headers,
            self.config.connect_timeout,
            self.config.io_timeout,
            self.config.total_timeout,
        )
    }
}

/// Parse AWS `spot/instance-action` JSON (e.g. `{"action":"terminate","time":"..."}`)
/// into a [`ReclaimNotice`].
pub fn parse_reclaim_notice(body: &str, configured_notice_ms: u32) -> ReclaimNotice {
    parse_reclaim_notice_at(body, configured_notice_ms, current_unix_ms())
}

/// Deterministic variant of [`parse_reclaim_notice`] using an explicit `now_unix_ms`.
///
/// When `time` parses cleanly as RFC 3339 UTC, computes `target_ms.saturating_sub(now_unix_ms)`
/// so past or imminent deadlines report `0 ms` immediately instead of falling back
/// to a full 120 s window. The fallback budget is used only when `time` is absent
/// or unparseable.
pub fn parse_reclaim_notice_at(
    body: &str,
    configured_notice_ms: u32,
    now_unix_ms: u64,
) -> ReclaimNotice {
    let action = extract_json_string_field(body, "action").unwrap_or_else(|| "terminate".into());
    let raw_time = extract_json_string_field(body, "time");

    let fallback_ms = if configured_notice_ms > 0 {
        u64::from(configured_notice_ms)
    } else {
        DEFAULT_RECLAIM_FALLBACK_MS
    };

    let deadline_ms = match raw_time.as_deref().and_then(parse_rfc3339_utc_unix_ms) {
        Some(target_ms) => {
            let delta = target_ms.saturating_sub(now_unix_ms);
            if configured_notice_ms > 0 {
                delta.min(u64::from(configured_notice_ms))
            } else {
                delta
            }
        }
        None => fallback_ms,
    };

    ReclaimNotice {
        action,
        raw_time,
        deadline_ms,
    }
}

/// Parse AWS `events/recommendations/rebalance` JSON (e.g. `{"noticeTime":"..."}`).
pub fn parse_rebalance_notice(body: &str) -> RebalanceNotice {
    RebalanceNotice {
        notice_time: extract_json_string_field(body, "noticeTime"),
    }
}

fn extract_json_string_field(body: &str, key: &str) -> Option<String> {
    let val = json::parse_str(body, MAX_HTTP_BODY_BYTES).ok()?;
    let obj = json::as_object(&val).ok()?;
    json::opt_str(obj, key).ok().flatten().map(str::to_owned)
}

/// AWS EC2 IMDSv2 adapter wrapping [`ImdsClient`] behind [`CloudMetadataAdapter`].
pub struct AwsImdsV2Adapter {
    client: ImdsClient,
}

impl AwsImdsV2Adapter {
    pub fn new(config: ImdsConfig) -> Self {
        Self {
            client: ImdsClient::new(config),
        }
    }

    pub fn from_client(client: ImdsClient) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &ImdsClient {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut ImdsClient {
        &mut self.client
    }
}

impl CloudMetadataAdapter for AwsImdsV2Adapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::AwsImdsV2
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        self.client.poll_once_at(now_unix_ms)
    }
}
