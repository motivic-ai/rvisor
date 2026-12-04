//! HTTP/1.1 (plain TCP or mTLS) status & control server (`GET /healthz`, `GET /status`,
//! `POST /v1/shutdown`) with fail-closed authentication.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_svid::MtlsTcpAcceptor;

use super::metrics::DaemonMetrics;
use super::mtls::{AuthCheck, EndpointAuthPolicy, HTTP_IO_TIMEOUT};
#[cfg(test)]
use crate::http_util::write_json_response_tcp;
use crate::http_util::{
    HttpParseError, drain_before_close_tcp, is_would_block, read_http_request, write_json_response,
};
use crate::json::json_quote;

/// Maximum accepted HTTP request header size (16 KiB).
pub(crate) const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

/// Maximum accepted HTTP request body size (64 KiB).
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;

/// Non-blocking accept poll sleep interval.
pub(crate) const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) fn run_status_server(
    listener: TcpListener,
    acceptor: Option<Arc<MtlsTcpAcceptor>>,
    auth: EndpointAuthPolicy,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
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
                            handle_status_stream(&mut tls_stream, &auth, &stop, &metrics, false);
                        }
                        Err(_) => {
                            // Unauthorized peer, plaintext client, or TLS handshake failure: drop.
                        }
                    }
                } else {
                    handle_status_tcp(&mut stream, &auth, &stop, &metrics);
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

fn handle_status_tcp(
    stream: &mut TcpStream,
    auth: &EndpointAuthPolicy,
    stop: &AtomicBool,
    metrics: &DaemonMetrics,
) {
    let payload_too_large = handle_status_stream(stream, auth, stop, metrics, true);
    if payload_too_large {
        drain_before_close_tcp(stream);
    }
}

/// Handle one HTTP request on either a plaintext [`TcpStream`] or an mTLS stream.
/// Returns `true` if a `413 Payload Too Large` response was emitted.
fn handle_status_stream<S: Read + Write>(
    stream: &mut S,
    auth: &EndpointAuthPolicy,
    stop: &AtomicBool,
    metrics: &DaemonMetrics,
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

    let auth_header = req.header("authorization");

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => {
            let body = metrics.snapshot().to_healthz_json();
            write_json_response(stream, 200, "OK", &body);
        }
        ("GET", "/status") => match auth.authorize_status_read(auth_header) {
            AuthCheck::Authorized => {
                let body = metrics.snapshot().to_status_json();
                write_json_response(stream, 200, "OK", &body);
            }
            AuthCheck::Unauthorized => {
                write_json_response(stream, 401, "Unauthorized", "{\"error\":\"unauthorized\"}");
            }
            AuthCheck::DisabledFailClosed => {
                write_json_response(stream, 403, "Forbidden", "{\"error\":\"forbidden\"}");
            }
        },
        ("POST", "/v1/shutdown") => match auth.authorize_mutating(auth_header) {
            AuthCheck::Authorized => {
                stop.store(true, Ordering::Release);
                write_json_response(stream, 200, "OK", "{\"status\":\"shutting_down\"}");
            }
            AuthCheck::Unauthorized => {
                write_json_response(stream, 401, "Unauthorized", "{\"error\":\"unauthorized\"}");
            }
            AuthCheck::DisabledFailClosed => {
                write_json_response(
                    stream,
                    403,
                    "Forbidden",
                    "{\"error\":\"shutdown_requires_authentication\"}",
                );
            }
        },
        (_, "/healthz" | "/status" | "/v1/shutdown") => {
            write_json_response(
                stream,
                405,
                "Method Not Allowed",
                "{\"error\":\"method_not_allowed\"}",
            );
        }
        _ => {
            write_json_response(stream, 404, "Not Found", "{\"error\":\"not_found\"}");
        }
    }
    false
}

/// Expose TCP JSON response helper for unit tests in `daemon::tests`.
#[cfg(test)]
pub(crate) fn write_test_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) {
    write_json_response_tcp(stream, status, reason, body);
}
