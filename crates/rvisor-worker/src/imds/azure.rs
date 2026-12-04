//! Azure Instance Metadata Service (Scheduled Events) spot reclaim adapter.

use std::time::Duration;

use rvisor_common::json;

use super::http::{decode_utf8_body, send_http_request};
use super::{
    CloudMetadataAdapter, DEFAULT_AZURE_NOTICE_WINDOW_MS, DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT,
    ImdsEndpoint, ImdsError, ImdsPollOutcome, MAX_HTTP_BODY_BYTES, MetadataProviderKind,
    RebalanceNotice, ReclaimNotice, parse_cloud_timestamp_utc_unix_ms,
};

const AZURE_SCHEDULED_EVENTS_PATH: &str = "/metadata/scheduledevents?api-version=2020-07-01";
const MAX_AZURE_EVENTS: usize = 256;
const MAX_JSON_DEPTH: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AzureMetadataConfig {
    pub endpoint: ImdsEndpoint,
    pub request_timeout: Duration,
    /// Fallback deadline budget (ms) when an Azure `Preempt`/`Terminate` event
    /// omits `NotBefore` or supplies an unparseable timestamp (defaults to `30_000` ms).
    pub default_notice_window_ms: u64,
}

impl AzureMetadataConfig {
    pub fn new(endpoint: ImdsEndpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT,
            default_notice_window_ms: DEFAULT_AZURE_NOTICE_WINDOW_MS,
        }
    }
}

/// Azure Instance Metadata Service Scheduled Events poller.
///
/// Polls `GET /metadata/scheduledevents?api-version=2020-07-01` with the
/// required `Metadata: true` header.
pub struct AzureScheduledEventsAdapter {
    config: AzureMetadataConfig,
}

impl AzureScheduledEventsAdapter {
    pub fn new(config: AzureMetadataConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AzureMetadataConfig {
        &self.config
    }
}

impl CloudMetadataAdapter for AzureScheduledEventsAdapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::AzureScheduledEvents
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let resp = send_http_request(
            &self.config.endpoint,
            "GET",
            &self.config.endpoint.full_path(AZURE_SCHEDULED_EVENTS_PATH),
            &[("Metadata", "true")],
            self.config.request_timeout,
            self.config.request_timeout,
            self.config.request_timeout,
        )?;
        match resp.status {
            200 => {
                let body = decode_utf8_body(&resp.body)?;
                parse_azure_scheduled_events_at(
                    &body,
                    self.config.default_notice_window_ms,
                    now_unix_ms,
                )
            }
            404 => Ok(ImdsPollOutcome::default()),
            code => Err(ImdsError::HttpStatus(code)),
        }
    }
}

/// Parse an Azure Scheduled Events JSON payload into an [`ImdsPollOutcome`].
pub fn parse_azure_scheduled_events_at(
    body: &str,
    default_notice_window_ms: u64,
    now_unix_ms: u64,
) -> Result<ImdsPollOutcome, ImdsError> {
    let root = json::parse_str(body, MAX_HTTP_BODY_BYTES)
        .map_err(|e| ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}")))?;
    check_json_depth(&root, MAX_JSON_DEPTH)?;
    let root_obj = json::as_object(&root)
        .map_err(|e| ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}")))?;
    let events = json::req_array(root_obj, "Events")
        .map_err(|e| ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}")))?;
    if events.len() > MAX_AZURE_EVENTS {
        return Err(ImdsError::Protocol(format!(
            "Azure scheduled events array exceeded maximum of {MAX_AZURE_EVENTS} entries"
        )));
    }

    let mut reclaim: Option<ReclaimNotice> = None;
    let mut rebalance: Option<RebalanceNotice> = None;

    for item in events {
        let ev_obj = json::as_object(item).map_err(|e| {
            ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}"))
        })?;
        let event_status = json::opt_str(ev_obj, "EventStatus").map_err(|e| {
            ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}"))
        })?;
        if let Some(status) = event_status
            && (status.eq_ignore_ascii_case("Completed") || status.eq_ignore_ascii_case("Canceled"))
        {
            continue;
        }
        let event_type = json::opt_str(ev_obj, "EventType").map_err(|e| {
            ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}"))
        })?;
        let Some(ev_type) = event_type else {
            continue;
        };
        let not_before = json::opt_str(ev_obj, "NotBefore")
            .map_err(|e| ImdsError::Protocol(format!("invalid Azure scheduled events JSON: {e}")))?
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        if ev_type.eq_ignore_ascii_case("Preempt") || ev_type.eq_ignore_ascii_case("Terminate") {
            let deadline_ms = match not_before
                .as_deref()
                .and_then(parse_cloud_timestamp_utc_unix_ms)
            {
                Some(target_ms) => target_ms.saturating_sub(now_unix_ms),
                None => default_notice_window_ms,
            };
            let candidate = ReclaimNotice {
                action: ev_type.to_ascii_lowercase(),
                raw_time: not_before,
                deadline_ms,
            };
            let replace = match &reclaim {
                Some(existing) => candidate.deadline_ms < existing.deadline_ms,
                None => true,
            };
            if replace {
                reclaim = Some(candidate);
            }
        } else if (ev_type.eq_ignore_ascii_case("Freeze")
            || ev_type.eq_ignore_ascii_case("Reboot")
            || ev_type.eq_ignore_ascii_case("Redeploy"))
            && rebalance.is_none()
        {
            rebalance = Some(RebalanceNotice {
                notice_time: not_before,
            });
        }
    }

    Ok(ImdsPollOutcome { rebalance, reclaim })
}

fn check_json_depth(root: &json::Value, max_depth: usize) -> Result<(), ImdsError> {
    let mut stack = vec![(root, 0usize)];
    while let Some((val, depth)) = stack.pop() {
        if depth > max_depth {
            return Err(ImdsError::Protocol(format!(
                "Azure scheduled events JSON exceeded maximum nesting depth of {max_depth}"
            )));
        }
        match val {
            json::Value::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            json::Value::Object(map) => {
                for v in map.values() {
                    stack.push((v, depth + 1));
                }
            }
            _ => {}
        }
    }
    Ok(())
}
