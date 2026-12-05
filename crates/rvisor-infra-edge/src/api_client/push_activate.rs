use std::fmt;
use std::io::{BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_common::http1::{
    HttpError, HttpLimits, HttpRequest, HttpResponse, read_request, write_response,
};

use crate::crypto::ct_eq;
use crate::svid_mtls::SvidMtlsServer;

use super::auto_resume::{ReadyMemberActivation, parse_ready_member_endpoint};
use super::codec::json;
use super::directory::ApiIngressDirectory;
use super::parsers::{optional_directory_stamp, optional_u64, parse_job_id, required_str};
use super::types::ApiClientError;

/// Internal HTTP path on [`MemberPushReceiver`] for immediate ready-member activation.
pub const INGRESS_ACTIVATE_PATH: &str = "/internal/v1/ingress/activate";
/// Internal HTTP path on [`MemberPushReceiver`] for in-place member rollback connection reset.
pub const INGRESS_ROLLBACK_PATH: &str = "/internal/v1/ingress/rollback";

const DEFAULT_PUSH_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_CONCURRENT_CONNS: usize = 64;

const PUSH_HTTP_LIMITS: HttpLimits = HttpLimits {
    max_start_line_bytes: 2 * 1024,
    max_headers: 64,
    max_header_bytes: 16 * 1024,
    max_body_bytes: 64 * 1024,
};

/// Configuration for [`MemberPushReceiver`].
///
/// At least one of `bearer_token` (non-empty) or `svid_mtls` MUST be configured; starting
/// without authentication fails closed with [`ApiClientError::InvalidInput`].
/// `bearer_token` is redacted in [`fmt::Debug`].
#[derive(Clone)]
pub struct MemberPushReceiverConfig {
    pub listen_addr: SocketAddr,
    pub bearer_token: Option<String>,
    pub svid_mtls: Option<SvidMtlsServer>,
    pub io_timeout: Duration,
    pub max_concurrent_conns: usize,
}

impl MemberPushReceiverConfig {
    pub fn new(listen_addr: SocketAddr) -> Self {
        Self {
            listen_addr,
            bearer_token: None,
            svid_mtls: None,
            io_timeout: DEFAULT_PUSH_IO_TIMEOUT,
            max_concurrent_conns: DEFAULT_MAX_CONCURRENT_CONNS,
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    pub fn with_svid_mtls(mut self, server: SvidMtlsServer) -> Self {
        self.svid_mtls = Some(server);
        self
    }

    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    pub fn with_max_concurrent_conns(mut self, max_conns: usize) -> Self {
        self.max_concurrent_conns = max_conns;
        self
    }
}

impl fmt::Debug for MemberPushReceiverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberPushReceiverConfig")
            .field("listen_addr", &self.listen_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("svid_mtls", &self.svid_mtls.is_some())
            .field("io_timeout", &self.io_timeout)
            .field("max_concurrent_conns", &self.max_concurrent_conns)
            .finish()
    }
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Authenticated HTTP/1.1 receiver that accepts immediate ready-member activation pushes
/// (`POST /internal/v1/ingress/activate`) and applies them directly to an [`ApiIngressDirectory`],
/// eliminating `tunnel_watcher` / version-poll latency for `auto_resume` and scale-from-zero.
///
/// Automatically shuts down its listener and joins all threads on [`Drop`].
pub struct MemberPushReceiver {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MemberPushReceiver {
    /// Bind `config.listen_addr` and start serving `GET /healthz` and
    /// `POST /internal/v1/ingress/activate`.
    ///
    /// Fails closed with [`ApiClientError::InvalidInput`] if neither a non-empty `bearer_token`
    /// nor `svid_mtls` is configured.
    pub fn start(
        config: MemberPushReceiverConfig,
        directory: Arc<ApiIngressDirectory>,
    ) -> Result<Self, ApiClientError> {
        let bearer_token = config
            .bearer_token
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        if bearer_token.is_none() && config.svid_mtls.is_none() {
            return Err(ApiClientError::InvalidInput(
                "MemberPushReceiver requires at least one of bearer_token or svid_mtls".into(),
            ));
        }

        let listener = TcpListener::bind(config.listen_addr)
            .map_err(|e| ApiClientError::Io(format!("bind push receiver: {e}")))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ApiClientError::Io(format!("push receiver local_addr: {e}")))?;

        let stop = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let max_conns = config.max_concurrent_conns.max(1);
        let io_timeout = config.io_timeout;
        let svid_mtls = config.svid_mtls;
        let bearer = bearer_token.map(Arc::new);

        let stop_bg = Arc::clone(&stop);
        let active_bg = Arc::clone(&active_conns);
        let workers_bg = Arc::clone(&workers);

        let accept_thread = thread::Builder::new()
            .name("rvisor-edge-push-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    reap_finished(&workers_bg);
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(tcp) = incoming else {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        let _ = tcp.shutdown(Shutdown::Both);
                        break;
                    }
                    if !try_acquire_conn_slot(&active_bg, max_conns) {
                        let _ = tcp.shutdown(Shutdown::Both);
                        continue;
                    }
                    let guard = ActiveConnGuard(Arc::clone(&active_bg));
                    let dir = Arc::clone(&directory);
                    let tok = bearer.clone();
                    let mtls = svid_mtls.clone();
                    if let Ok(h) = thread::Builder::new()
                        .name("rvisor-edge-push-conn".into())
                        .spawn(move || {
                            let _guard = guard;
                            handle_connection(
                                tcp,
                                &dir,
                                tok.as_deref().map(String::as_str),
                                mtls.as_ref(),
                                io_timeout,
                            );
                        })
                    {
                        workers_bg.lock().unwrap_or_else(|e| e.into_inner()).push(h);
                    }
                }
            })
            .map_err(|e| ApiClientError::Io(format!("spawn push receiver accept thread: {e}")))?;

        Ok(Self {
            local_addr,
            stop,
            accept_thread: Some(accept_thread),
            workers,
        })
    }

    /// Return the bound listening address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Gracefully stop the accept loop and join all background threads.
    pub fn shutdown(&mut self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            let wake = wake_connect_addr(self.local_addr);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(200));
        }
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for MemberPushReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn try_acquire_conn_slot(active: &AtomicUsize, max_conns: usize) -> bool {
    let mut cur = active.load(Ordering::Acquire);
    while cur < max_conns {
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
    false
}

fn reap_finished(workers: &Mutex<Vec<JoinHandle<()>>>) {
    let mut finished = Vec::new();
    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].is_finished() {
                finished.push(guard.swap_remove(idx));
            } else {
                idx += 1;
            }
        }
    }
    for h in finished {
        let _ = h.join();
    }
}

fn wake_connect_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        _ => addr,
    }
}

fn handle_connection(
    tcp: TcpStream,
    directory: &ApiIngressDirectory,
    bearer_token: Option<&str>,
    svid_mtls: Option<&SvidMtlsServer>,
    io_timeout: Duration,
) {
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(io_timeout));
    let _ = tcp.set_write_timeout(Some(io_timeout));

    if let Some(server) = svid_mtls {
        let Ok((tls_stream, _peer_svid)) = server.accept_stream(tcp, Some(io_timeout)) else {
            return;
        };
        serve_http1_once(tls_stream, directory, bearer_token);
    } else {
        serve_http1_once(tcp, directory, bearer_token);
    }
}

fn serve_http1_once<S: Read + Write>(
    mut stream: S,
    directory: &ApiIngressDirectory,
    bearer_token: Option<&str>,
) {
    let req = {
        let mut reader = BufReader::new(&mut stream);
        read_request(&mut reader, &PUSH_HTTP_LIMITS)
    };
    let resp = match req {
        Ok(req) => dispatch_request(&req, directory, bearer_token),
        Err(HttpError::Eof) => return,
        Err(HttpError::LimitExceeded(_)) => {
            json_error_response(413, "Payload Too Large", "payload_too_large", None)
        }
        Err(_) => json_error_response(400, "Bad Request", "invalid_http_request", None),
    };
    let _ = write_response(&mut stream, &resp);
}

fn dispatch_request(
    req: &HttpRequest,
    directory: &ApiIngressDirectory,
    bearer_token: Option<&str>,
) -> HttpResponse {
    let path = req.target.split('?').next().unwrap_or(req.target.as_str());
    match path {
        "/healthz" => {
            if req.method != "GET" {
                return json_error_response(405, "Method Not Allowed", "method_not_allowed", None);
            }
            json_response(200, "OK", r#"{"ok":true}"#.to_owned())
        }
        INGRESS_ACTIVATE_PATH => {
            if req.method != "POST" {
                return json_error_response(405, "Method Not Allowed", "method_not_allowed", None);
            }
            if let Some(expected) = bearer_token
                && !verify_bearer_token(req, expected)
            {
                return json_error_response(401, "Unauthorized", "unauthorized", None);
            }
            let activation = match parse_push_activation(&req.body) {
                Ok(act) => act,
                Err(msg) => {
                    return json_error_response(400, "Bad Request", "invalid_request", Some(&msg));
                }
            };
            let service_id = activation.service_id.clone();
            let job_id = activation.job_id;
            match directory.activate_ready_member(activation) {
                Ok(activated) => {
                    let mut obj = json::Map::new();
                    obj.insert("activated".to_owned(), json::Value::Bool(activated));
                    obj.insert("service_id".to_owned(), json::Value::String(service_id));
                    obj.insert("job_id".to_owned(), json::Value::String(job_id.to_string()));
                    json_response(200, "OK", json::to_string(&json::Value::Object(obj)))
                }
                Err(ApiClientError::ApiError {
                    status: 403, code, ..
                }) => json_error_response(403, "Forbidden", &code, None),
                Err(ApiClientError::ApiError {
                    status: 404, code, ..
                }) => json_error_response(404, "Not Found", &code, None),
                Err(ApiClientError::InvalidInput(msg)) => {
                    json_error_response(400, "Bad Request", "invalid_request", Some(&msg))
                }
                Err(_) => json_error_response(500, "Internal Server Error", "internal_error", None),
            }
        }
        INGRESS_ROLLBACK_PATH => {
            if req.method != "POST" {
                return json_error_response(405, "Method Not Allowed", "method_not_allowed", None);
            }
            if let Some(expected) = bearer_token
                && !verify_bearer_token(req, expected)
            {
                return json_error_response(401, "Unauthorized", "unauthorized", None);
            }
            let (service_id, job_id, tenant_id) = match parse_push_rollback(&req.body) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    return json_error_response(400, "Bad Request", "invalid_request", Some(&msg));
                }
            };
            match directory.notify_member_rollback(&service_id, job_id, tenant_id) {
                Ok(reset_gen) => {
                    let mut obj = json::Map::new();
                    obj.insert("reset".to_owned(), json::Value::Bool(true));
                    obj.insert("service_id".to_owned(), json::Value::String(service_id));
                    obj.insert("job_id".to_owned(), json::Value::String(job_id.to_string()));
                    obj.insert("reset_gen".to_owned(), json::Value::from(reset_gen));
                    json_response(200, "OK", json::to_string(&json::Value::Object(obj)))
                }
                Err(ApiClientError::ApiError {
                    status: 403, code, ..
                }) => json_error_response(403, "Forbidden", &code, None),
                Err(ApiClientError::ApiError {
                    status: 404, code, ..
                }) => json_error_response(404, "Not Found", &code, None),
                Err(ApiClientError::InvalidInput(msg)) => {
                    json_error_response(400, "Bad Request", "invalid_request", Some(&msg))
                }
                Err(_) => json_error_response(500, "Internal Server Error", "internal_error", None),
            }
        }
        _ => json_error_response(404, "Not Found", "not_found", None),
    }
}

fn verify_bearer_token(req: &HttpRequest, expected: &str) -> bool {
    let Some(auth) = req.header("authorization") else {
        return false;
    };
    let Some((scheme, token)) = auth.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let token = token.trim();
    !token.is_empty() && ct_eq(token.as_bytes(), expected.as_bytes())
}

fn parse_push_activation(body: &[u8]) -> Result<ReadyMemberActivation, String> {
    let val = json::parse_bytes(body).map_err(|e| e.to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;

    let service_id = required_str(obj, "service_id")
        .map_err(|e| e.to_string())?
        .trim();
    if service_id.is_empty() {
        return Err("service_id must be non-empty".to_owned());
    }
    let job_id = parse_job_id(required_str(obj, "job_id").map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let endpoint = parse_ready_member_endpoint(obj).map_err(|e| e.to_string())?;
    let tenant_id = optional_u64(obj, "tenant_id").map_err(|e| e.to_string())?;
    let stamp = optional_directory_stamp(obj).map_err(|e| e.to_string())?;

    Ok(ReadyMemberActivation {
        service_id: service_id.to_owned(),
        job_id,
        endpoint,
        tenant_id,
        directory_epoch: stamp.map(|(e, _)| e),
        directory_version: stamp.map(|(_, v)| v),
    })
}

fn parse_push_rollback(
    body: &[u8],
) -> Result<(String, rvisor_protocol::JobId, Option<u64>), String> {
    let val = json::parse_bytes(body).map_err(|e| e.to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;

    let service_id = required_str(obj, "service_id")
        .map_err(|e| e.to_string())?
        .trim();
    if service_id.is_empty() {
        return Err("service_id must be non-empty".to_owned());
    }
    let job_id = parse_job_id(required_str(obj, "job_id").map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let tenant_id = optional_u64(obj, "tenant_id").map_err(|e| e.to_string())?;

    Ok((service_id.to_owned(), job_id, tenant_id))
}

fn json_response(status: u16, reason: &str, body: String) -> HttpResponse {
    let mut resp = HttpResponse::new(status, reason);
    resp.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    resp.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    resp.body = body.into_bytes();
    resp
}

fn json_error_response(
    status: u16,
    reason: &str,
    code: &str,
    message: Option<&str>,
) -> HttpResponse {
    let mut obj = json::Map::new();
    obj.insert("error".to_owned(), json::Value::String(code.to_owned()));
    if let Some(msg) = message {
        obj.insert("message".to_owned(), json::Value::String(msg.to_owned()));
    }
    json_response(status, reason, json::to_string(&json::Value::Object(obj)))
}
