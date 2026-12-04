//! GCP Compute Engine metadata server preemption and maintenance adapter.

use std::time::Duration;

use super::http::{decode_utf8_body, send_http_request, validate_path_safe};
use super::{
    CloudMetadataAdapter, DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT, DEFAULT_GCP_NOTICE_WINDOW_MS,
    ImdsEndpoint, ImdsError, ImdsPollOutcome, MetadataProviderKind, RebalanceNotice, ReclaimNotice,
};

const GCP_PREEMPTED_PATH: &str = "/computeMetadata/v1/instance/preempted";
const GCP_MAINTENANCE_EVENT_PATH: &str = "/computeMetadata/v1/instance/maintenance-event";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcpMetadataConfig {
    pub endpoint: ImdsEndpoint,
    pub request_timeout: Duration,
    /// Remaining deadline budget (ms) surfaced when GCP reports preemption or
    /// host-maintenance termination (defaults to `30_000` ms).
    pub notice_window_ms: u64,
}

impl GcpMetadataConfig {
    pub fn new(endpoint: ImdsEndpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT,
            notice_window_ms: DEFAULT_GCP_NOTICE_WINDOW_MS,
        }
    }
}

/// GCP Compute Engine local metadata preemption and maintenance-event poller.
///
/// Polls:
/// - `GET /computeMetadata/v1/instance/preempted`
/// - `GET /computeMetadata/v1/instance/maintenance-event`
///
/// Always sends the required `Metadata-Flavor: Google` header.
pub struct GcpMetadataAdapter {
    config: GcpMetadataConfig,
}

impl GcpMetadataAdapter {
    pub fn new(config: GcpMetadataConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GcpMetadataConfig {
        &self.config
    }

    fn get_gcp_metadata(&self, path: &str) -> Result<Option<String>, ImdsError> {
        validate_path_safe(path)?;
        let resp = send_http_request(
            &self.config.endpoint,
            "GET",
            &self.config.endpoint.full_path(path),
            &[("Metadata-Flavor", "Google")],
            self.config.request_timeout,
            self.config.request_timeout,
            self.config.request_timeout,
        )?;
        match resp.status {
            200 => Ok(Some(decode_utf8_body(&resp.body)?)),
            404 => Ok(None),
            code => Err(ImdsError::HttpStatus(code)),
        }
    }
}

impl CloudMetadataAdapter for GcpMetadataAdapter {
    fn provider(&self) -> MetadataProviderKind {
        MetadataProviderKind::GcpMetadata
    }

    fn poll_once(&mut self, _now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        let mut reclaim = match self.get_gcp_metadata(GCP_PREEMPTED_PATH)? {
            Some(body) => {
                let trimmed = body.trim();
                if trimmed.eq_ignore_ascii_case("true") {
                    Some(ReclaimNotice {
                        action: "terminate".into(),
                        raw_time: None,
                        deadline_ms: self.config.notice_window_ms,
                    })
                } else if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("false") {
                    None
                } else {
                    return Err(ImdsError::Protocol(format!(
                        "unexpected GCP preempted value `{trimmed}`"
                    )));
                }
            }
            None => None,
        };

        let mut rebalance = None;
        match self.get_gcp_metadata(GCP_MAINTENANCE_EVENT_PATH) {
            Ok(Some(body)) => {
                let trimmed = body.trim();
                if trimmed.eq_ignore_ascii_case("TERMINATE_ON_HOST_MAINTENANCE") {
                    if reclaim.is_none() {
                        reclaim = Some(ReclaimNotice {
                            action: "terminate".into(),
                            raw_time: None,
                            deadline_ms: self.config.notice_window_ms,
                        });
                    }
                } else if trimmed.eq_ignore_ascii_case("MIGRATE_ON_HOST_MAINTENANCE") {
                    rebalance = Some(RebalanceNotice { notice_time: None });
                }
            }
            Ok(None) => {}
            Err(_) if reclaim.is_some() => {}
            Err(err) => return Err(err),
        }

        Ok(ImdsPollOutcome { rebalance, reclaim })
    }
}
