//! Worker-local Unix-socket HTTP/1.1 JSON admin RPC for [`EgressProxyServer`]
//! and sandbox-visible gateway IP helpers.

use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_common::json::{self, JsonError, Map, Number, Value};
use rvisor_protocol::{JobId, ProjectId};

use super::server::EgressProxyServer;
use super::types::{
    AllowHostPattern, DEFAULT_MAX_BODY_BYTES, EgressProxyError, EgressProxyStats, EgressSecretRule,
    SecretInjectionScope, generate_placeholder,
};

/// Default sandbox-visible gateway IP address for the switch-hosted egress proxy (`100.64.0.1`).
pub const DEFAULT_EGRESS_PROXY_GATEWAY_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1));

/// Default guest CA bundle path advertised in `guest_env` when `ca_bundle_path` is omitted.
pub const DEFAULT_CA_BUNDLE_PATH: &str = "/etc/ssl/certs/rvisor-egress-ca.pem";

/// Maximum size of an HTTP/1.1 admin request or response header block (16 KiB).
const MAX_ADMIN_HEAD_BYTES: usize = 16 * 1024;

/// Maximum size of an HTTP/1.1 admin request or response body (1 MiB).
const MAX_ADMIN_BODY_BYTES: usize = 1024 * 1024;

/// Default per-connection I/O timeout for the worker-local Unix-socket admin RPC.
const DEFAULT_ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Compute the `(dialled, connected)` redirect pair for [`crate::HostUplinkConfig::redirects`]
/// mapping the sandbox-visible `gateway_ip` to the host-side `proxy_listen_addr.ip()`.
///
/// Unspecified bind addresses (`0.0.0.0` / `::`) are normalized to the matching loopback
/// address (`127.0.0.1` / `::1`) so host-side `connect(2)` reaches the local proxy.
pub fn egress_proxy_uplink_redirect(
    gateway_ip: IpAddr,
    proxy_listen_addr: SocketAddr,
) -> (IpAddr, IpAddr) {
    let connect_ip = match proxy_listen_addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    (gateway_ip, connect_ip)
}

/// Compute the sandbox-visible `gateway_ip:proxy_port` address for `HTTP_PROXY` / `HTTPS_PROXY`.
pub fn sandbox_proxy_gateway_addr(gateway_ip: IpAddr, proxy_listen_addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(gateway_ip, proxy_listen_addr.port())
}

/// Errors returned by [`EgressProxyAdminServer`] and [`EgressProxyAdminClient`].
///
/// Error messages never include secret values, proxy tokens, or private keys.
#[derive(Debug)]
pub enum EgressProxyAdminError {
    /// Local input validation failed before sending or processing a request.
    InvalidRequest(String),
    /// The admin server returned a non-2xx HTTP status.
    HttpStatus { status: u16, message: String },
    /// Malformed HTTP/1.1 framing or unexpected response shape.
    Protocol(String),
    /// Bounded JSON parse or schema error.
    Json(JsonError),
    /// Underlying Unix-socket or filesystem I/O error.
    Io(io::Error),
}

impl fmt::Display for EgressProxyAdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(msg) => write!(f, "invalid egress proxy admin request: {msg}"),
            Self::HttpStatus { status, message } => {
                write!(f, "egress proxy admin HTTP {status}: {message}")
            }
            Self::Protocol(msg) => write!(f, "egress proxy admin protocol error: {msg}"),
            Self::Json(err) => write!(f, "egress proxy admin JSON error: {err}"),
            Self::Io(err) => write!(f, "egress proxy admin io error: {err}"),
        }
    }
}

impl std::error::Error for EgressProxyAdminError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for EgressProxyAdminError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<JsonError> for EgressProxyAdminError {
    fn from(err: JsonError) -> Self {
        Self::Json(err)
    }
}

/// Rule specification submitted over the admin RPC to register or rotate sandbox secrets.
///
/// [`fmt::Debug`] always redacts [`Self::value`].
#[derive(Clone)]
pub struct AdminRuleSpec {
    /// Logical secret name.
    pub name: String,
    /// Optional guest environment variable name exported in `guest_env`.
    pub env_name: Option<String>,
    /// Optional explicit placeholder (`rvsec_ph_...`); when `None`, the server generates one.
    pub placeholder: Option<String>,
    /// Real upstream secret value (never logged or echoed in errors).
    pub value: String,
    /// Non-empty list of destination host patterns (`api.openai.com`, `*.openai.com`).
    pub allow_hosts: Vec<String>,
    /// Optional substitution scope (defaults to [`SecretInjectionScope::default`]).
    pub scope: Option<SecretInjectionScope>,
}

impl fmt::Debug for AdminRuleSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminRuleSpec")
            .field("name", &self.name)
            .field("env_name", &self.env_name)
            .field("placeholder", &self.placeholder)
            .field("value", &"[REDACTED]")
            .field("allow_hosts", &self.allow_hosts)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Health snapshot returned by `GET /health`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminHealth {
    pub ok: bool,
    pub listen_addr: SocketAddr,
    pub gateway_addr: SocketAddr,
}

/// Registered sandbox credentials and guest environment returned by `POST /sandboxes`.
///
/// [`fmt::Debug`] always redacts [`Self::proxy_token`], [`Self::proxy_url`], and
/// [`Self::guest_env`].
#[derive(Clone)]
pub struct AdminRegisteredSandbox {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub ca_cert_pem: String,
    pub proxy_token: String,
    pub proxy_url: String,
    pub gateway_addr: SocketAddr,
    pub guest_env: Vec<(String, String)>,
}

impl fmt::Debug for AdminRegisteredSandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminRegisteredSandbox")
            .field("job_id", &self.job_id)
            .field("tenant_id", &self.tenant_id)
            .field("ca_cert_pem_len", &self.ca_cert_pem.len())
            .field("proxy_token", &"[REDACTED]")
            .field("proxy_url", &"[REDACTED]")
            .field("gateway_addr", &self.gateway_addr)
            .field("guest_env_count", &self.guest_env.len())
            .finish()
    }
}

/// Worker-local Unix-socket HTTP/1.1 JSON admin server for [`EgressProxyServer`].
pub struct EgressProxyAdminServer {
    socket_path: PathBuf,
    gateway_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl EgressProxyAdminServer {
    /// Bind `socket_path` with `0o600` permissions and start serving admin RPC requests
    /// for `proxy` using `gateway_ip` as the sandbox-visible gateway IP.
    ///
    /// If `socket_path` already exists and is a Unix socket, it is removed before binding.
    /// If `socket_path` exists and is a regular file, symlink, or directory, startup fails closed.
    pub fn start(
        socket_path: impl AsRef<Path>,
        proxy: Arc<EgressProxyServer>,
        gateway_ip: IpAddr,
    ) -> Result<Self, EgressProxyAdminError> {
        let path = socket_path.as_ref().to_path_buf();

        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "admin socket path {} exists and is not a Unix domain socket",
                            path.display()
                        ),
                    )
                    .into());
                }
                fs::remove_file(&path)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let listener = UnixListener::bind(&path)?;
        if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&path);
            return Err(err.into());
        }

        let gateway_addr = sandbox_proxy_gateway_addr(gateway_ip, proxy.local_addr());
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let accept_thread = match thread::Builder::new()
            .name("rvisor-egress-proxy-admin".to_owned())
            .spawn(move || {
                run_admin_accept_loop(listener, proxy, gateway_addr, shutdown_bg);
            }) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = fs::remove_file(&path);
                return Err(err.into());
            }
        };

        Ok(Self {
            socket_path: path,
            gateway_addr,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// Return the Unix domain socket path this admin server is bound to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Return the sandbox-visible `gateway_ip:proxy_port` address advertised by this server.
    pub fn gateway_addr(&self) -> SocketAddr {
        self.gateway_addr
    }

    /// Stop accepting new admin connections, join the background thread, and remove the socket file.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = UnixStream::connect(&self.socket_path);
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for EgressProxyAdminServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_admin_accept_loop(
    listener: UnixListener,
    proxy: Arc<EgressProxyServer>,
    gateway_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(DEFAULT_ADMIN_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(DEFAULT_ADMIN_IO_TIMEOUT));
                handle_admin_connection(&mut stream, &proxy, gateway_addr);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    body: Vec<u8>,
}

enum ParseRequestError {
    Empty,
    BadRequest(&'static str),
    HeadersTooLarge,
    PayloadTooLarge,
    Io,
}

fn read_http_request(stream: &mut UnixStream) -> Result<ParsedHttpRequest, ParseRequestError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let head_end;

    loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            head_end = pos;
            break;
        }
        if buf.len() >= MAX_ADMIN_HEAD_BYTES {
            return Err(ParseRequestError::HeadersTooLarge);
        }
        let to_read = (MAX_ADMIN_HEAD_BYTES - buf.len()).min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(ParseRequestError::Empty);
                }
                return Err(ParseRequestError::BadRequest("incomplete HTTP request"));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(ParseRequestError::Io),
        }
    }

    let head_str = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| ParseRequestError::BadRequest("non-UTF-8 HTTP request head"))?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or(ParseRequestError::BadRequest("missing HTTP request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(ParseRequestError::BadRequest("missing HTTP method"))?;
    let target = parts
        .next()
        .ok_or(ParseRequestError::BadRequest("missing HTTP target"))?;
    let version = parts
        .next()
        .ok_or(ParseRequestError::BadRequest("missing HTTP version"))?;
    if parts.next().is_some() || (version != "HTTP/1.1" && version != "HTTP/1.0") {
        return Err(ParseRequestError::BadRequest("unsupported HTTP version"));
    }

    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, raw_val)) = line.split_once(':') else {
            return Err(ParseRequestError::BadRequest("malformed HTTP header"));
        };
        let name = name.trim();
        let val = raw_val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(ParseRequestError::BadRequest(
                "Transfer-Encoding is not supported; use Content-Length",
            ));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = val
                .parse::<usize>()
                .map_err(|_| ParseRequestError::BadRequest("invalid Content-Length header"))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ParseRequestError::BadRequest(
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        }
    }

    let expected_len = content_length.unwrap_or(0);
    if expected_len > MAX_ADMIN_BODY_BYTES {
        return Err(ParseRequestError::PayloadTooLarge);
    }

    let body_start = head_end + 4;
    let already = buf.len().saturating_sub(body_start);
    if already > expected_len {
        return Err(ParseRequestError::BadRequest(
            "request body exceeds Content-Length",
        ));
    }

    let mut body = Vec::with_capacity(expected_len);
    body.extend_from_slice(&buf[body_start..]);
    while body.len() < expected_len {
        let remaining = expected_len - body.len();
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(ParseRequestError::BadRequest("truncated HTTP request body"));
            }
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(ParseRequestError::Io),
        }
    }

    Ok(ParsedHttpRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        body,
    })
}

fn handle_admin_connection(
    stream: &mut UnixStream,
    proxy: &EgressProxyServer,
    gateway_addr: SocketAddr,
) {
    let req = match read_http_request(stream) {
        Ok(req) => req,
        Err(ParseRequestError::Empty | ParseRequestError::Io) => return,
        Err(ParseRequestError::BadRequest(msg)) => {
            let _ = write_json_error(stream, 400, msg);
            return;
        }
        Err(ParseRequestError::HeadersTooLarge) => {
            let _ = write_json_error(stream, 431, "request headers exceed 16 KiB limit");
            return;
        }
        Err(ParseRequestError::PayloadTooLarge) => {
            let _ = write_json_error(stream, 413, "request body exceeds 1 MiB limit");
            return;
        }
    };

    let (status, payload) = dispatch_admin_request(&req, proxy, gateway_addr);
    let _ = write_json_response(stream, status, &payload);
}

fn dispatch_admin_request(
    req: &ParsedHttpRequest,
    proxy: &EgressProxyServer,
    gateway_addr: SocketAddr,
) -> (u16, Value) {
    let path = req.target.split('?').next().unwrap_or(&req.target);

    if path == "/health" {
        if req.method != "GET" {
            return (405, json_error_value("method not allowed"));
        }
        let mut obj = Map::new();
        obj.insert("ok".to_owned(), Value::Bool(true));
        obj.insert(
            "listen_addr".to_owned(),
            Value::String(proxy.local_addr().to_string()),
        );
        obj.insert(
            "gateway_addr".to_owned(),
            Value::String(gateway_addr.to_string()),
        );
        return (200, Value::Object(obj));
    }

    if path == "/stats" {
        if req.method != "GET" {
            return (405, json_error_value("method not allowed"));
        }
        return (200, encode_stats(&proxy.stats()));
    }

    if path == "/sandboxes" {
        if req.method != "POST" {
            return (405, json_error_value("method not allowed"));
        }
        return handle_register_sandbox(&req.body, proxy, gateway_addr);
    }

    if let Some(rest) = path.strip_prefix("/sandboxes/") {
        if let Some(job_str) = rest.strip_suffix("/rules") {
            if job_str.is_empty() || job_str.contains('/') {
                return (404, json_error_value("not found"));
            }
            if req.method != "PUT" {
                return (405, json_error_value("method not allowed"));
            }
            return handle_update_rules(job_str, &req.body, proxy);
        }
        if !rest.is_empty() && !rest.contains('/') {
            if req.method != "DELETE" {
                return (405, json_error_value("method not allowed"));
            }
            return handle_unregister_sandbox(rest, proxy);
        }
    }

    (404, json_error_value("not found"))
}

fn handle_register_sandbox(
    body: &[u8],
    proxy: &EgressProxyServer,
    gateway_addr: SocketAddr,
) -> (u16, Value) {
    let val = match json::parse_slice(body, MAX_ADMIN_BODY_BYTES) {
        Ok(v) => v,
        Err(JsonError::TooLarge { .. }) => {
            return (413, json_error_value("request body exceeds 1 MiB limit"));
        }
        Err(_) => {
            // Never echo raw JSON parser error details, which could touch malformed secret text.
            return (400, json_error_value("invalid JSON request body"));
        }
    };
    let obj = match json::as_object(&val) {
        Ok(o) => o,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };

    let job_str = match json::req_str(obj, "job_id") {
        Ok(s) => s,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };
    let job_id = match JobId::from_str(job_str) {
        Ok(id) => id,
        Err(err) => return (400, json_error_value(&format!("invalid job_id: {err}"))),
    };
    let tenant_id = match json::req_u64(obj, "tenant_id") {
        Ok(id) => id,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };
    let ca_bundle_path = match json::opt_str(obj, "ca_bundle_path") {
        Ok(Some("")) => {
            return (400, json_error_value("ca_bundle_path must not be empty"));
        }
        Ok(Some(p)) => p,
        Ok(None) => DEFAULT_CA_BUNDLE_PATH,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };
    let raw_rules = match json::req_array(obj, "rules") {
        Ok(arr) => arr,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };

    let rules = match parse_rules_array(raw_rules) {
        Ok(r) => r,
        Err((status, msg)) => return (status, json_error_value(&msg)),
    };

    match proxy.register_sandbox_exclusive(job_id, tenant_id, rules) {
        Ok(handle) => {
            let proxy_url = handle.proxy_url(gateway_addr);
            let guest_env = handle.guest_env(gateway_addr, ca_bundle_path);
            let env_arr: Vec<Value> = guest_env
                .into_iter()
                .map(|(k, v)| Value::Array(vec![Value::String(k), Value::String(v)]))
                .collect();

            let mut out = Map::new();
            out.insert("job_id".to_owned(), Value::String(job_id.to_string()));
            out.insert(
                "tenant_id".to_owned(),
                Value::Number(Number::from(tenant_id)),
            );
            out.insert(
                "ca_cert_pem".to_owned(),
                Value::String(handle.ca_cert_pem().to_owned()),
            );
            out.insert(
                "proxy_token".to_owned(),
                Value::String(handle.proxy_token().to_owned()),
            );
            out.insert("proxy_url".to_owned(), Value::String(proxy_url));
            out.insert(
                "gateway_addr".to_owned(),
                Value::String(gateway_addr.to_string()),
            );
            out.insert("guest_env".to_owned(), Value::Array(env_arr));
            (201, Value::Object(out))
        }
        Err(EgressProxyError::SandboxAlreadyRegistered(_)) => {
            (409, json_error_value("sandbox already registered"))
        }
        Err(
            EgressProxyError::InvalidSecretRule(msg) | EgressProxyError::InvalidHostPattern(msg),
        ) => (400, json_error_value(&msg)),
        Err(err) => (500, json_error_value(&err.to_string())),
    }
}

fn handle_update_rules(job_str: &str, body: &[u8], proxy: &EgressProxyServer) -> (u16, Value) {
    let job_id = match JobId::from_str(job_str) {
        Ok(id) => id,
        Err(err) => return (400, json_error_value(&format!("invalid job_id: {err}"))),
    };
    let val = match json::parse_slice(body, MAX_ADMIN_BODY_BYTES) {
        Ok(v) => v,
        Err(JsonError::TooLarge { .. }) => {
            return (413, json_error_value("request body exceeds 1 MiB limit"));
        }
        Err(_) => return (400, json_error_value("invalid JSON request body")),
    };
    let obj = match json::as_object(&val) {
        Ok(o) => o,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };
    let raw_rules = match json::req_array(obj, "rules") {
        Ok(arr) => arr,
        Err(err) => return (400, json_error_value(&err.to_string())),
    };

    let rules = match parse_rules_array(raw_rules) {
        Ok(r) => r,
        Err((status, msg)) => return (status, json_error_value(&msg)),
    };
    let rule_count = rules.len();

    match proxy.update_sandbox_rules(job_id, rules) {
        Ok(()) => {
            let mut out = Map::new();
            out.insert("updated".to_owned(), Value::Bool(true));
            out.insert("job_id".to_owned(), Value::String(job_id.to_string()));
            out.insert(
                "rule_count".to_owned(),
                Value::Number(Number::from(rule_count as u64)),
            );
            (200, Value::Object(out))
        }
        Err(EgressProxyError::SandboxNotFound(_)) => (404, json_error_value("sandbox not found")),
        Err(
            EgressProxyError::InvalidSecretRule(msg) | EgressProxyError::InvalidHostPattern(msg),
        ) => (400, json_error_value(&msg)),
        Err(err) => (500, json_error_value(&err.to_string())),
    }
}

fn handle_unregister_sandbox(job_str: &str, proxy: &EgressProxyServer) -> (u16, Value) {
    let job_id = match JobId::from_str(job_str) {
        Ok(id) => id,
        Err(err) => return (400, json_error_value(&format!("invalid job_id: {err}"))),
    };
    if proxy.unregister_sandbox(job_id) {
        let mut out = Map::new();
        out.insert("deleted".to_owned(), Value::Bool(true));
        (200, Value::Object(out))
    } else {
        (404, json_error_value("sandbox not found"))
    }
}

fn parse_rules_array(raw_rules: &[Value]) -> Result<Vec<EgressSecretRule>, (u16, String)> {
    let mut rules = Vec::with_capacity(raw_rules.len());
    for (idx, item) in raw_rules.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| (400, format!("rules[{idx}] must be an object")))?;
        let name = json::req_str(obj, "name")
            .map_err(|e| (400, format!("rules[{idx}]: {e}")))?
            .to_owned();
        let env_name = json::opt_str(obj, "env_name")
            .map_err(|e| (400, format!("rules[{idx}]: {e}")))?
            .map(str::to_owned);
        let placeholder = match json::opt_str(obj, "placeholder")
            .map_err(|e| (400, format!("rules[{idx}]: {e}")))?
        {
            Some(ph) => ph.to_owned(),
            None => generate_placeholder().map_err(|e| (500, e.to_string()))?,
        };
        let value = json::req_str(obj, "value")
            .map_err(|e| (400, format!("rules[{idx}]: {e}")))?
            .to_owned();
        let raw_hosts =
            json::req_array(obj, "allow_hosts").map_err(|e| (400, format!("rules[{idx}]: {e}")))?;
        let mut allow_hosts = Vec::with_capacity(raw_hosts.len());
        for (h_idx, host_val) in raw_hosts.iter().enumerate() {
            let host_str = host_val.as_str().ok_or_else(|| {
                (
                    400,
                    format!("rules[{idx}].allow_hosts[{h_idx}] must be a string"),
                )
            })?;
            let pat = AllowHostPattern::parse(host_str)
                .map_err(|e| (400, format!("rules[{idx}].allow_hosts[{h_idx}]: {e}")))?;
            allow_hosts.push(pat);
        }
        let scope = parse_scope(obj, idx)?;

        let rule = EgressSecretRule {
            name,
            env_name,
            placeholder,
            value,
            allow_hosts,
            scope,
        };
        rule.validate().map_err(|e| (400, e.to_string()))?;
        rules.push(rule);
    }
    Ok(rules)
}

fn parse_scope(
    rule_obj: &Map<String, Value>,
    idx: usize,
) -> Result<SecretInjectionScope, (u16, String)> {
    let scope_obj = match rule_obj.get("scope") {
        None | Some(Value::Null) => return Ok(SecretInjectionScope::default()),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err((400, format!("rules[{idx}].scope must be an object")));
        }
    };
    let headers = json::opt_bool(scope_obj, "headers")
        .map_err(|e| (400, format!("rules[{idx}].scope: {e}")))?
        .unwrap_or(true);
    let body = json::opt_bool(scope_obj, "body")
        .map_err(|e| (400, format!("rules[{idx}].scope: {e}")))?
        .unwrap_or(false);
    let max_body_bytes = match json::opt_u64(scope_obj, "max_body_bytes")
        .map_err(|e| (400, format!("rules[{idx}].scope: {e}")))?
    {
        Some(n) => usize::try_from(n).map_err(|_| {
            (
                400,
                format!("rules[{idx}].scope.max_body_bytes overflows usize"),
            )
        })?,
        None => DEFAULT_MAX_BODY_BYTES,
    };
    Ok(SecretInjectionScope {
        headers,
        body,
        max_body_bytes,
    })
}

fn encode_stats(stats: &EgressProxyStats) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "registered_sandboxes".to_owned(),
        Value::Number(Number::from(stats.registered_sandboxes)),
    );
    obj.insert(
        "active_connections".to_owned(),
        Value::Number(Number::from(stats.active_connections)),
    );
    obj.insert(
        "auth_failures".to_owned(),
        Value::Number(Number::from(stats.auth_failures)),
    );
    obj.insert(
        "ssrf_blocked".to_owned(),
        Value::Number(Number::from(stats.ssrf_blocked)),
    );
    obj.insert(
        "connect_passthrough".to_owned(),
        Value::Number(Number::from(stats.connect_passthrough)),
    );
    obj.insert(
        "connect_mitm".to_owned(),
        Value::Number(Number::from(stats.connect_mitm)),
    );
    obj.insert(
        "http_forwarded".to_owned(),
        Value::Number(Number::from(stats.http_forwarded)),
    );
    obj.insert(
        "header_substitutions".to_owned(),
        Value::Number(Number::from(stats.header_substitutions)),
    );
    obj.insert(
        "body_substitutions".to_owned(),
        Value::Number(Number::from(stats.body_substitutions)),
    );
    obj.insert(
        "body_too_large".to_owned(),
        Value::Number(Number::from(stats.body_too_large)),
    );
    obj.insert(
        "upstream_errors".to_owned(),
        Value::Number(Number::from(stats.upstream_errors)),
    );
    Value::Object(obj)
}

fn decode_stats(obj: &Map<String, Value>) -> Result<EgressProxyStats, EgressProxyAdminError> {
    Ok(EgressProxyStats {
        registered_sandboxes: json::req_u64(obj, "registered_sandboxes")?,
        active_connections: json::req_u64(obj, "active_connections")?,
        auth_failures: json::req_u64(obj, "auth_failures")?,
        ssrf_blocked: json::req_u64(obj, "ssrf_blocked")?,
        connect_passthrough: json::req_u64(obj, "connect_passthrough")?,
        connect_mitm: json::req_u64(obj, "connect_mitm")?,
        http_forwarded: json::req_u64(obj, "http_forwarded")?,
        header_substitutions: json::req_u64(obj, "header_substitutions")?,
        body_substitutions: json::req_u64(obj, "body_substitutions")?,
        body_too_large: json::req_u64(obj, "body_too_large")?,
        upstream_errors: json::req_u64(obj, "upstream_errors")?,
    })
}

fn json_error_value(message: &str) -> Value {
    let mut obj = Map::new();
    obj.insert("error".to_owned(), Value::String(message.to_owned()));
    Value::Object(obj)
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn write_json_error(stream: &mut UnixStream, status: u16, message: &str) -> io::Result<()> {
    write_json_response(stream, status, &json_error_value(message))
}

fn write_json_response(stream: &mut UnixStream, status: u16, value: &Value) -> io::Result<()> {
    let body = json::to_string(value);
    let reason = reason_phrase(status);
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Typed client for the worker-local Unix-socket [`EgressProxyAdminServer`].
#[derive(Clone, Debug)]
pub struct EgressProxyAdminClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl EgressProxyAdminClient {
    /// Create a client targeting the Unix-socket admin server at `socket_path`.
    pub fn connect(socket_path: impl AsRef<Path>) -> Self {
        Self {
            socket_path: socket_path.as_ref().to_path_buf(),
            timeout: DEFAULT_ADMIN_IO_TIMEOUT,
        }
    }

    /// Override the per-request I/O timeout (default: 5 seconds).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Query `GET /health`.
    pub fn health(&self) -> Result<AdminHealth, EgressProxyAdminError> {
        let (status, val) = self.request("GET", "/health", None)?;
        if status != 200 {
            return Err(extract_http_error(status, &val));
        }
        let obj = json::as_object(&val)?;
        let ok = json::req_bool(obj, "ok")?;
        let listen_addr = json::req_str(obj, "listen_addr")?
            .parse::<SocketAddr>()
            .map_err(|e| EgressProxyAdminError::Protocol(format!("invalid listen_addr: {e}")))?;
        let gateway_addr = json::req_str(obj, "gateway_addr")?
            .parse::<SocketAddr>()
            .map_err(|e| EgressProxyAdminError::Protocol(format!("invalid gateway_addr: {e}")))?;
        Ok(AdminHealth {
            ok,
            listen_addr,
            gateway_addr,
        })
    }

    /// Query `GET /stats`.
    pub fn stats(&self) -> Result<EgressProxyStats, EgressProxyAdminError> {
        let (status, val) = self.request("GET", "/stats", None)?;
        if status != 200 {
            return Err(extract_http_error(status, &val));
        }
        let obj = json::as_object(&val)?;
        decode_stats(obj)
    }

    /// Register a sandbox via `POST /sandboxes`.
    pub fn register_sandbox(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        ca_bundle_path: Option<&str>,
        rules: &[AdminRuleSpec],
    ) -> Result<AdminRegisteredSandbox, EgressProxyAdminError> {
        let mut req_obj = Map::new();
        req_obj.insert("job_id".to_owned(), Value::String(job_id.to_string()));
        req_obj.insert(
            "tenant_id".to_owned(),
            Value::Number(Number::from(tenant_id)),
        );
        if let Some(path) = ca_bundle_path {
            req_obj.insert("ca_bundle_path".to_owned(), Value::String(path.to_owned()));
        }
        req_obj.insert("rules".to_owned(), encode_rule_specs(rules));

        let (status, val) = self.request("POST", "/sandboxes", Some(&Value::Object(req_obj)))?;
        if status != 201 {
            return Err(extract_http_error(status, &val));
        }

        let obj = json::as_object(&val)?;
        let resp_job_id = JobId::from_str(json::req_str(obj, "job_id")?)
            .map_err(|e| EgressProxyAdminError::Protocol(format!("invalid job_id: {e}")))?;
        let resp_tenant_id = json::req_u64(obj, "tenant_id")?;
        let ca_cert_pem = json::req_str(obj, "ca_cert_pem")?.to_owned();
        let proxy_token = json::req_str(obj, "proxy_token")?.to_owned();
        let proxy_url = json::req_str(obj, "proxy_url")?.to_owned();
        let gateway_addr = json::req_str(obj, "gateway_addr")?
            .parse::<SocketAddr>()
            .map_err(|e| EgressProxyAdminError::Protocol(format!("invalid gateway_addr: {e}")))?;

        let raw_env = json::req_array(obj, "guest_env")?;
        let mut guest_env = Vec::with_capacity(raw_env.len());
        for pair in raw_env {
            let arr = pair.as_array().ok_or_else(|| {
                EgressProxyAdminError::Protocol("guest_env entry must be a 2-element array".into())
            })?;
            if arr.len() != 2 {
                return Err(EgressProxyAdminError::Protocol(
                    "guest_env entry must have exactly 2 elements".into(),
                ));
            }
            let k = arr[0]
                .as_str()
                .ok_or_else(|| {
                    EgressProxyAdminError::Protocol("guest_env key not a string".into())
                })?
                .to_owned();
            let v = arr[1]
                .as_str()
                .ok_or_else(|| {
                    EgressProxyAdminError::Protocol("guest_env value not a string".into())
                })?
                .to_owned();
            guest_env.push((k, v));
        }

        Ok(AdminRegisteredSandbox {
            job_id: resp_job_id,
            tenant_id: resp_tenant_id,
            ca_cert_pem,
            proxy_token,
            proxy_url,
            gateway_addr,
            guest_env,
        })
    }

    /// Replace a registered sandbox's secret rules via `PUT /sandboxes/<job_id>/rules`.
    ///
    /// Returns the number of installed rules.
    pub fn update_sandbox_rules(
        &self,
        job_id: JobId,
        rules: &[AdminRuleSpec],
    ) -> Result<usize, EgressProxyAdminError> {
        let mut req_obj = Map::new();
        req_obj.insert("rules".to_owned(), encode_rule_specs(rules));
        let path = format!("/sandboxes/{job_id}/rules");
        let (status, val) = self.request("PUT", &path, Some(&Value::Object(req_obj)))?;
        if status != 200 {
            return Err(extract_http_error(status, &val));
        }
        let obj = json::as_object(&val)?;
        let count = json::req_u64(obj, "rule_count")?;
        usize::try_from(count)
            .map_err(|_| EgressProxyAdminError::Protocol("rule_count overflows usize".into()))
    }

    /// Unregister a sandbox via `DELETE /sandboxes/<job_id>`.
    pub fn unregister_sandbox(&self, job_id: JobId) -> Result<(), EgressProxyAdminError> {
        let path = format!("/sandboxes/{job_id}");
        let (status, val) = self.request("DELETE", &path, None)?;
        if status != 200 {
            return Err(extract_http_error(status, &val));
        }
        Ok(())
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), EgressProxyAdminError> {
        let body_bytes = match body {
            Some(v) => json::to_string(v).into_bytes(),
            None => Vec::new(),
        };
        if body_bytes.len() > MAX_ADMIN_BODY_BYTES {
            return Err(EgressProxyAdminError::InvalidRequest(
                "request body exceeds 1 MiB limit".into(),
            ));
        }

        let mut stream = UnixStream::connect(&self.socket_path)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;

        let head = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        };
        stream.write_all(head.as_bytes())?;
        if !body_bytes.is_empty() {
            stream.write_all(&body_bytes)?;
        }
        stream.flush()?;

        read_http_response(&mut stream)
    }
}

fn encode_rule_specs(rules: &[AdminRuleSpec]) -> Value {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        let mut obj = Map::new();
        obj.insert("name".to_owned(), Value::String(rule.name.clone()));
        if let Some(ref env) = rule.env_name {
            obj.insert("env_name".to_owned(), Value::String(env.clone()));
        }
        if let Some(ref ph) = rule.placeholder {
            obj.insert("placeholder".to_owned(), Value::String(ph.clone()));
        }
        obj.insert("value".to_owned(), Value::String(rule.value.clone()));
        let hosts: Vec<Value> = rule
            .allow_hosts
            .iter()
            .map(|h| Value::String(h.clone()))
            .collect();
        obj.insert("allow_hosts".to_owned(), Value::Array(hosts));
        if let Some(scope) = rule.scope {
            let mut s = Map::new();
            s.insert("headers".to_owned(), Value::Bool(scope.headers));
            s.insert("body".to_owned(), Value::Bool(scope.body));
            s.insert(
                "max_body_bytes".to_owned(),
                Value::Number(Number::from(scope.max_body_bytes as u64)),
            );
            obj.insert("scope".to_owned(), Value::Object(s));
        }
        out.push(Value::Object(obj));
    }
    Value::Array(out)
}

fn read_http_response(stream: &mut UnixStream) -> Result<(u16, Value), EgressProxyAdminError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let head_end;

    loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            head_end = pos;
            break;
        }
        if buf.len() >= MAX_ADMIN_HEAD_BYTES {
            return Err(EgressProxyAdminError::Protocol(
                "response headers exceed 16 KiB limit".into(),
            ));
        }
        let to_read = (MAX_ADMIN_HEAD_BYTES - buf.len()).min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(EgressProxyAdminError::Protocol(
                    "connection closed before HTTP response headers completed".into(),
                ));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }

    let head_str = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| EgressProxyAdminError::Protocol("non-UTF-8 HTTP response headers".into()))?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| EgressProxyAdminError::Protocol("missing HTTP status line".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| EgressProxyAdminError::Protocol("missing HTTP status code".into()))?
        .parse()
        .map_err(|_| EgressProxyAdminError::Protocol("non-numeric HTTP status code".into()))?;

    let mut content_length: Option<usize> = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = Some(val.trim().parse::<usize>().map_err(|_| {
                EgressProxyAdminError::Protocol("invalid response Content-Length".into())
            })?);
        }
    }

    let expected_len = content_length.ok_or_else(|| {
        EgressProxyAdminError::Protocol("missing Content-Length in admin response".into())
    })?;
    if expected_len > MAX_ADMIN_BODY_BYTES {
        return Err(EgressProxyAdminError::Protocol(
            "response body exceeds 1 MiB limit".into(),
        ));
    }

    let body_start = head_end + 4;
    let mut body = Vec::with_capacity(expected_len);
    body.extend_from_slice(&buf[body_start..]);
    while body.len() < expected_len {
        let remaining = expected_len - body.len();
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(EgressProxyAdminError::Protocol(
                    "truncated HTTP response body".into(),
                ));
            }
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    if body.len() > expected_len {
        body.truncate(expected_len);
    }

    let val = json::parse_slice(&body, MAX_ADMIN_BODY_BYTES)?;
    Ok((status, val))
}

fn extract_http_error(status: u16, val: &Value) -> EgressProxyAdminError {
    let message = val
        .as_object()
        .and_then(|o| o.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("request failed")
        .to_owned();
    EgressProxyAdminError::HttpStatus { status, message }
}

#[cfg(test)]
#[path = "admin_test.rs"]
mod tests;
