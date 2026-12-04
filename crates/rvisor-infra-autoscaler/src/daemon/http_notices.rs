//! HTTP/1.1 (plain TCP or mTLS) multi-cloud spot-notice webhook server
//! (`POST /v1/notices`, `/v1/notices/aws`, `/v1/notices/gcp`, `/v1/notices/azure`)
//! with fail-closed authentication.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor_infra_svid::MtlsTcpAcceptor;

use super::http_status::{ACCEPT_POLL_INTERVAL, MAX_HTTP_BODY_BYTES, MAX_HTTP_HEADER_BYTES};
use super::metrics::DaemonMetrics;
use super::mtls::{AuthCheck, EndpointAuthPolicy, HTTP_IO_TIMEOUT};
use crate::cloud::{CloudEvent, CloudInstanceId, ReclaimNotice, parse_eventbridge_event};
use crate::fleet_cloud::Clock;
use crate::gcp_spot::{parse_azure_scheduled_events, parse_gcp_preempted_metadata};
use crate::http_util::{
    HttpParseError, drain_before_close_tcp, is_would_block, read_http_request, write_json_response,
};
use crate::json::{JsonValue, json_quote, parse_json};
use crate::reconcile::SpotNoticeHub;

pub(crate) struct PendingSpotDrain {
    pub(crate) instance_id: String,
    pub(crate) deadline_unix_ms: u64,
}

pub(crate) struct SpotNoticeState {
    pub(crate) hub: SpotNoticeHub,
    pub(crate) pending_drains: VecDeque<PendingSpotDrain>,
}

impl SpotNoticeState {
    pub(crate) fn new() -> Self {
        Self {
            hub: SpotNoticeHub::default(),
            pending_drains: VecDeque::new(),
        }
    }

    pub(crate) fn ingest_event(&mut self, event: &CloudEvent) {
        let _ = self.hub.ingest_cloud_event(event);
        if let CloudEvent::ReclaimNotice(notice) = event {
            self.pending_drains.push_back(PendingSpotDrain {
                instance_id: notice.instance_id.as_str().to_owned(),
                deadline_unix_ms: notice.deadline_unix_ms,
            });
        }
    }
}

pub(crate) fn run_spot_notice_server(
    listener: TcpListener,
    acceptor: Option<Arc<MtlsTcpAcceptor>>,
    auth: EndpointAuthPolicy,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    spot_state: Arc<Mutex<SpotNoticeState>>,
    clock: Arc<dyn Clock>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
                if let Some(ref mtls) = acceptor {
                    match mtls.accept(stream) {
                        Ok(mut tls_stream) => {
                            handle_spot_notice_stream(
                                &mut tls_stream,
                                &auth,
                                &metrics,
                                &spot_state,
                                &*clock,
                                false,
                            );
                        }
                        Err(_) => {
                            // Unauthorized peer, plaintext client, or TLS handshake failure: drop.
                        }
                    }
                } else {
                    handle_spot_notice_tcp(&mut stream, &auth, &metrics, &spot_state, &*clock);
                }
            }
            Err(err) if is_would_block(&err) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

fn handle_spot_notice_tcp(
    stream: &mut TcpStream,
    auth: &EndpointAuthPolicy,
    metrics: &DaemonMetrics,
    spot_state: &Mutex<SpotNoticeState>,
    clock: &dyn Clock,
) {
    let payload_too_large =
        handle_spot_notice_stream(stream, auth, metrics, spot_state, clock, true);
    if payload_too_large {
        drain_before_close_tcp(stream);
    }
}

fn handle_spot_notice_stream<S: Read + Write>(
    stream: &mut S,
    auth: &EndpointAuthPolicy,
    metrics: &DaemonMetrics,
    spot_state: &Mutex<SpotNoticeState>,
    clock: &dyn Clock,
    is_raw_tcp: bool,
) -> bool {
    let req = match read_http_request(stream, MAX_HTTP_HEADER_BYTES, MAX_HTTP_BODY_BYTES) {
        Ok(r) => r,
        Err(HttpParseError::PayloadTooLarge) => {
            write_json_response(
                stream,
                413,
                "Payload Too Large",
                "{\"error\":\"payload_too_large\"}",
            );
            return is_raw_tcp;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            let body = format!("{{\"error\":{}}}", json_quote(msg));
            write_json_response(stream, 400, "Bad Request", &body);
            return false;
        }
    };

    let is_notice_path = matches!(
        req.path.as_str(),
        "/v1/notices" | "/v1/notices/aws" | "/v1/notices/gcp" | "/v1/notices/azure"
    );
    if !is_notice_path {
        write_json_response(stream, 404, "Not Found", "{\"error\":\"not_found\"}");
        return false;
    }
    if req.method != "POST" {
        write_json_response(
            stream,
            405,
            "Method Not Allowed",
            "{\"error\":\"method_not_allowed\"}",
        );
        return false;
    }

    match auth.authorize_mutating(req.header("authorization")) {
        AuthCheck::Authorized => {}
        AuthCheck::Unauthorized => {
            write_json_response(stream, 401, "Unauthorized", "{\"error\":\"unauthorized\"}");
            return false;
        }
        AuthCheck::DisabledFailClosed => {
            write_json_response(
                stream,
                403,
                "Forbidden",
                "{\"error\":\"notice_endpoint_requires_authentication\"}",
            );
            return false;
        }
    }

    let Ok(body_str) = std::str::from_utf8(&req.body) else {
        write_json_response(
            stream,
            400,
            "Bad Request",
            "{\"error\":\"invalid_utf8_body\"}",
        );
        return false;
    };

    let now_ms = clock.now_unix_ms();
    let parsed = match req.path.as_str() {
        "/v1/notices/aws" => parse_aws_notice_payload(body_str, now_ms),
        "/v1/notices/gcp" => parse_gcp_notice_payload(body_str, now_ms),
        "/v1/notices/azure" => parse_azure_notice_payload(body_str, now_ms),
        "/v1/notices" => parse_auto_notice_payload(body_str, now_ms),
        _ => Err("unknown path"),
    };

    match parsed {
        Ok(events) => {
            let count = events.len();
            if count > 0 {
                let mut guard = spot_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for event in &events {
                    guard.ingest_event(event);
                }
                metrics
                    .spot_notices_ingested
                    .fetch_add(count as u64, Ordering::AcqRel);
            }
            let body = format!("{{\"accepted\":{count}}}");
            write_json_response(stream, 202, "Accepted", &body);
        }
        Err(msg) => {
            let body = format!("{{\"error\":{}}}", json_quote(msg));
            write_json_response(stream, 400, "Bad Request", &body);
        }
    }
    false
}

fn parse_aws_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    parse_eventbridge_event(body, now_ms)
        .map(|ev| vec![ev])
        .map_err(|_| "invalid AWS EventBridge payload")
}

fn parse_gcp_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let trimmed = body.trim();
    if let Some(notice) = parse_gcp_preempted_metadata(trimmed, now_ms, 0) {
        return Ok(vec![CloudEvent::ReclaimNotice(notice)]);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Ok(Vec::new());
    }
    let doc = parse_json(trimmed).map_err(|_| "invalid GCP preempted metadata payload")?;
    parse_gcp_json_object(&doc, now_ms)
}

fn parse_gcp_json_object(doc: &JsonValue, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let preempted_val = doc
        .get("preempted")
        .ok_or("missing `preempted` field in GCP metadata JSON")?;
    let is_preempted = match preempted_val {
        JsonValue::Bool(b) => *b,
        JsonValue::String(s) if s.trim().eq_ignore_ascii_case("true") => true,
        JsonValue::String(s) if s.trim().eq_ignore_ascii_case("false") => false,
        _ => return Err("invalid `preempted` value in GCP metadata JSON"),
    };
    if !is_preempted {
        return Ok(Vec::new());
    }
    let window_ms = doc
        .get("notice_window_ms")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let mut notice: ReclaimNotice = parse_gcp_preempted_metadata("TRUE", now_ms, window_ms)
        .ok_or("failed to build GCP reclaim notice")?;
    if let Some(inst) = doc.get_str("instance_id").filter(|s| !s.trim().is_empty()) {
        notice.instance_id = CloudInstanceId::new(inst.trim());
    }
    Ok(vec![CloudEvent::ReclaimNotice(notice)])
}

fn parse_azure_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let doc = parse_json(body.trim()).map_err(|_| "invalid Azure Scheduled Events JSON")?;
    if doc.get("Events").and_then(JsonValue::as_array).is_none() {
        return Err("missing `Events` array in Azure Scheduled Events JSON");
    }
    let notices = parse_azure_scheduled_events(body, now_ms);
    Ok(notices.into_iter().map(CloudEvent::ReclaimNotice).collect())
}

fn parse_auto_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    if let Ok(events) = parse_aws_notice_payload(body, now_ms) {
        return Ok(events);
    }
    if let Some(notice) = parse_gcp_preempted_metadata(body.trim(), now_ms, 0) {
        return Ok(vec![CloudEvent::ReclaimNotice(notice)]);
    }
    let doc = parse_json(body.trim()).map_err(|_| "invalid spot notice payload")?;
    if doc.get("Events").and_then(JsonValue::as_array).is_some() {
        let notices = parse_azure_scheduled_events(body, now_ms);
        return Ok(notices.into_iter().map(CloudEvent::ReclaimNotice).collect());
    }
    if doc.get("preempted").is_some() {
        return parse_gcp_json_object(&doc, now_ms);
    }
    Err("unrecognized spot notice payload")
}
