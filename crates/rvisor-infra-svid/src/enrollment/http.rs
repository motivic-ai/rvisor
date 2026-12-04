//! Blocking HTTP/1.1 + optional mTLS 1.3 server exposing worker join-token minting,
//! enrollment, SVID renewal, and trust bundle export.

use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::tokens::ct_eq_secret;
use rvisor_common::clock::{Clock, SystemClock};
use rvisor_common::http1::{
    HttpError, HttpLimits, HttpRequest, HttpResponse, read_request, write_response,
};
use rvisor_common::json::{
    JsonError, Map, Number, Value, as_object, opt_bool, opt_str, opt_u64, parse_slice, req_str,
    to_string,
};

use crate::identity::{SvidId, SvidRoleKind};
use crate::service::ServiceMtlsListener;

use super::service::{
    AttestationPayload, ControlPlaneEndpoints, EnrollRequest, EnrollResponse, EnrollmentError,
    RenewResponse, WorkerEnrollmentService,
};
use super::tokens::{IssuedJoinToken, JoinTokenError, JoinTokenSpec};

const DEFAULT_MAX_BODY_BYTES: usize = 256 * 1024;
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`EnrollmentHttpServer`].
#[derive(Clone)]
pub struct EnrollmentHttpConfig {
    /// Optional admin bearer token authorizing `POST /v1/join-tokens` over plain HTTP or mTLS.
    pub admin_bearer_token: Option<String>,
    /// HTTP/1.1 framing and payload limits.
    pub limits: HttpLimits,
    /// Per-connection read/write timeout.
    pub io_timeout: Duration,
    /// Wall-clock source used for token minting, expiry checks, and leaf SVID issuance.
    pub clock: Arc<dyn Clock>,
}

impl Default for EnrollmentHttpConfig {
    fn default() -> Self {
        Self {
            admin_bearer_token: None,
            limits: HttpLimits {
                max_body_bytes: DEFAULT_MAX_BODY_BYTES,
                ..HttpLimits::default()
            },
            io_timeout: DEFAULT_IO_TIMEOUT,
            clock: Arc::new(SystemClock),
        }
    }
}

impl fmt::Debug for EnrollmentHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollmentHttpConfig")
            .field("has_admin_bearer_token", &self.admin_bearer_token.is_some())
            .field("limits", &self.limits)
            .field("io_timeout", &self.io_timeout)
            .finish_non_exhaustive()
    }
}

impl EnrollmentHttpConfig {
    /// Sets the admin bearer token accepted by `POST /v1/join-tokens`.
    pub fn with_admin_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.admin_bearer_token = Some(token.into());
        self
    }

    /// Overrides the wall-clock source (useful for deterministic tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

/// Live HTTP/1.1 enrollment server with a plain TCP bootstrap listener and an optional
/// mTLS 1.3 listener for authenticated worker SVID renewals.
///
/// Shuts down cleanly and joins its accept threads on [`Drop`].
pub struct EnrollmentHttpServer {
    plain_addr: SocketAddr,
    mtls_addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl fmt::Debug for EnrollmentHttpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollmentHttpServer")
            .field("plain_addr", &self.plain_addr)
            .field("mtls_addr", &self.mtls_addr)
            .finish_non_exhaustive()
    }
}

impl EnrollmentHttpServer {
    /// Binds a plain TCP listener on `plain_addr` (supports port `0`) and optionally runs
    /// `mtls_listener` alongside it for authenticated `/v1/renew` requests.
    pub fn bind(
        plain_addr: SocketAddr,
        mtls_listener: Option<ServiceMtlsListener>,
        service: Arc<WorkerEnrollmentService>,
        config: EnrollmentHttpConfig,
    ) -> io::Result<Self> {
        let plain_listener = TcpListener::bind(plain_addr)?;
        let bound_plain = plain_listener.local_addr()?;
        let bound_mtls = match &mtls_listener {
            Some(l) => Some(l.local_addr()?),
            None => None,
        };

        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(2);

        {
            let stop_plain = Arc::clone(&stop);
            let svc_plain = Arc::clone(&service);
            let cfg_plain = config.clone();
            handles.push(
                thread::Builder::new()
                    .name("svid-enroll-http".into())
                    .spawn(move || {
                        run_plain_accept_loop(plain_listener, stop_plain, svc_plain, cfg_plain)
                    })?,
            );
        }

        if let Some(mtls) = mtls_listener {
            let stop_mtls = Arc::clone(&stop);
            let svc_mtls = Arc::clone(&service);
            let cfg_mtls = config;
            handles.push(
                thread::Builder::new()
                    .name("svid-enroll-mtls".into())
                    .spawn(move || run_mtls_accept_loop(mtls, stop_mtls, svc_mtls, cfg_mtls))?,
            );
        }

        Ok(Self {
            plain_addr: bound_plain,
            mtls_addr: bound_mtls,
            stop,
            handles,
        })
    }

    /// Returns the bound plain-TCP listener address.
    pub fn plain_addr(&self) -> SocketAddr {
        self.plain_addr
    }

    /// Returns the bound mTLS listener address, if configured.
    pub fn mtls_addr(&self) -> Option<SocketAddr> {
        self.mtls_addr
    }
}

impl Drop for EnrollmentHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.plain_addr, Duration::from_millis(50));
        if let Some(addr) = self.mtls_addr {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn run_plain_accept_loop(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    service: Arc<WorkerEnrollmentService>,
    config: EnrollmentHttpConfig,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok((stream, _peer)) = listener.accept() else {
            if stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let _ = stream.set_read_timeout(Some(config.io_timeout));
        let _ = stream.set_write_timeout(Some(config.io_timeout));
        serve_http_connection(stream, &service, &config, None);
    }
}

fn run_mtls_accept_loop(
    listener: ServiceMtlsListener,
    stop: Arc<AtomicBool>,
    service: Arc<WorkerEnrollmentService>,
    config: EnrollmentHttpConfig,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok((stream, peer)) = listener.accept() else {
            if stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let _ = stream.get_ref().set_read_timeout(Some(config.io_timeout));
        let _ = stream.get_ref().set_write_timeout(Some(config.io_timeout));
        serve_http_connection(stream, &service, &config, Some(&peer.spiffe_id));
    }
}

fn serve_http_connection<S: Read + Write>(
    mut stream: S,
    service: &WorkerEnrollmentService,
    config: &EnrollmentHttpConfig,
    peer_svid: Option<&SvidId>,
) {
    let req = {
        let mut reader = BufReader::new(&mut stream);
        read_request(&mut reader, &config.limits)
    };
    let resp = match req {
        Ok(req) => handle_http_request(service, config, &req, peer_svid),
        Err(HttpError::Eof) => return,
        Err(HttpError::LimitExceeded(what)) => {
            json_error_response(413, "Payload Too Large", &format!("limit exceeded: {what}"))
        }
        Err(err) => json_error_response(400, "Bad Request", &err.to_string()),
    };
    let _ = write_response(&mut stream, &resp);
}

/// Dispatches a parsed HTTP/1.1 request against [`WorkerEnrollmentService`].
pub fn handle_http_request(
    service: &WorkerEnrollmentService,
    config: &EnrollmentHttpConfig,
    req: &HttpRequest,
    peer_svid: Option<&SvidId>,
) -> HttpResponse {
    let path = req.target.split('?').next().unwrap_or(&req.target);
    let now_secs = config.clock.now_unix_secs();

    match path {
        "/v1/join-tokens" | "/internal/v1/workers/join-tokens" => {
            if req.method != "POST" {
                return json_error_response(405, "Method Not Allowed", "expected POST");
            }
            handle_mint_join_token(service, config, req, peer_svid, now_secs)
        }
        "/v1/enroll" | "/internal/v1/workers/enroll" => {
            if req.method != "POST" {
                return json_error_response(405, "Method Not Allowed", "expected POST");
            }
            handle_enroll(service, config, req, now_secs)
        }
        "/v1/renew" | "/internal/v1/workers/renew" | "/internal/v1/workers/svid/renew" => {
            if req.method != "POST" {
                return json_error_response(405, "Method Not Allowed", "expected POST");
            }
            handle_renew(service, peer_svid, now_secs)
        }
        "/v1/trust-bundle" | "/internal/v1/trust-bundle" => {
            if req.method != "GET" {
                return json_error_response(405, "Method Not Allowed", "expected GET");
            }
            let pem = service.trust_bundle_pem();
            let mut resp = HttpResponse::new(200, "OK");
            resp.headers.push((
                "Content-Type".to_owned(),
                "application/x-pem-file".to_owned(),
            ));
            resp.headers
                .push(("Connection".to_owned(), "close".to_owned()));
            resp.body = pem.into_bytes();
            resp
        }
        _ => json_error_response(404, "Not Found", "unknown enrollment route"),
    }
}

fn handle_mint_join_token(
    service: &WorkerEnrollmentService,
    config: &EnrollmentHttpConfig,
    req: &HttpRequest,
    peer_svid: Option<&SvidId>,
    now_secs: u64,
) -> HttpResponse {
    if let Err(resp) = authorize_admin(config, req, peer_svid) {
        return resp;
    }

    let spec = match parse_join_token_spec(&req.body, config.limits.max_body_bytes) {
        Ok(spec) => spec,
        Err(msg) => return json_error_response(400, "Bad Request", &msg),
    };

    match service.mint_join_token(spec, now_secs) {
        Ok(issued) => json_value_response(201, "Created", &issued_join_token_to_json(&issued)),
        Err(err) => enrollment_error_response(&err),
    }
}

fn handle_enroll(
    service: &WorkerEnrollmentService,
    config: &EnrollmentHttpConfig,
    req: &HttpRequest,
    now_secs: u64,
) -> HttpResponse {
    let enroll_req = match parse_enroll_request(&req.body, config.limits.max_body_bytes) {
        Ok(r) => r,
        Err(msg) => return json_error_response(400, "Bad Request", &msg),
    };

    match service.enroll(&enroll_req, now_secs) {
        Ok(resp) => json_value_response(200, "OK", &enroll_response_to_json(&resp)),
        Err(err) => enrollment_error_response(&err),
    }
}

fn handle_renew(
    service: &WorkerEnrollmentService,
    peer_svid: Option<&SvidId>,
    now_secs: u64,
) -> HttpResponse {
    let Some(svid) = peer_svid else {
        return json_error_response(
            401,
            "Unauthorized",
            "mTLS client X.509-SVID is required for renewal",
        );
    };
    match service.renew(svid, now_secs) {
        Ok(resp) => json_value_response(200, "OK", &renew_response_to_json(&resp)),
        Err(err) => enrollment_error_response(&err),
    }
}

fn authorize_admin(
    config: &EnrollmentHttpConfig,
    req: &HttpRequest,
    peer_svid: Option<&SvidId>,
) -> Result<(), HttpResponse> {
    if let Some(expected) = config.admin_bearer_token.as_deref()
        && let Some(auth_hdr) = req.header("authorization")
        && let Some(token) = auth_hdr.strip_prefix("Bearer ")
        && ct_eq_secret(token.as_bytes(), expected.as_bytes())
    {
        return Ok(());
    }

    if let Some(svid) = peer_svid {
        if let Ok(role) = svid.role()
            && matches!(
                role.kind(),
                SvidRoleKind::Api
                    | SvidRoleKind::Scheduler
                    | SvidRoleKind::Autoscaler
                    | SvidRoleKind::Membership
            )
        {
            return Ok(());
        }
        return Err(json_error_response(
            403,
            "Forbidden",
            "mTLS peer role is not authorized to mint join tokens",
        ));
    }

    Err(json_error_response(
        401,
        "Unauthorized",
        "admin bearer token or control-plane mTLS SVID required",
    ))
}

fn parse_join_token_spec(body: &[u8], max_bytes: usize) -> Result<JoinTokenSpec, String> {
    if body.is_empty() {
        return Ok(JoinTokenSpec::default());
    }
    let val = parse_slice(body, max_bytes).map_err(|e| e.to_string())?;
    let obj = as_object(&val).map_err(|e| e.to_string())?;
    let mut spec = JoinTokenSpec::default();
    if let Some(ttl) = opt_u64(obj, "ttl_secs").map_err(|e| e.to_string())? {
        spec.ttl_secs = ttl;
    }
    if let Some(uses) = opt_u64(obj, "max_uses").map_err(|e| e.to_string())? {
        spec.max_uses = u32::try_from(uses).map_err(|_| "max_uses exceeds u32::MAX".to_owned())?;
    }
    if let Some(region) = opt_str(obj, "region").map_err(|e| e.to_string())? {
        spec.region = Some(region.to_owned());
    }
    if let Some(az) = opt_str(obj, "az").map_err(|e| e.to_string())? {
        spec.az = Some(az.to_owned());
    }
    if let Some(spot_only) = opt_bool(obj, "spot_only").map_err(|e| e.to_string())? {
        spec.spot_only = Some(spot_only);
    }
    Ok(spec)
}

fn parse_enroll_request(body: &[u8], max_bytes: usize) -> Result<EnrollRequest, String> {
    if body.is_empty() {
        return Err("empty enrollment request body".into());
    }
    let val = parse_slice(body, max_bytes).map_err(|e| e.to_string())?;
    let obj = as_object(&val).map_err(|e| e.to_string())?;

    let join_token = opt_str(obj, "join_token")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);
    let region = opt_str(obj, "region")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);
    let az = opt_str(obj, "az")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);
    let spot = opt_bool(obj, "spot").map_err(|e| e.to_string())?;
    let hostname = opt_str(obj, "hostname")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);

    let attestation = match obj.get("attestation") {
        None | Some(Value::Null) => None,
        Some(Value::Object(att_obj)) => {
            let provider = req_str(att_obj, "provider")
                .map_err(|e| e.to_string())?
                .to_owned();
            let evidence = req_str(att_obj, "evidence")
                .map_err(|e| e.to_string())?
                .as_bytes()
                .to_vec();
            Some(AttestationPayload { provider, evidence })
        }
        Some(_) => {
            return Err(JsonError::WrongType {
                field: "attestation".to_owned(),
                expected: "an object",
            }
            .to_string());
        }
    };

    Ok(EnrollRequest {
        join_token,
        attestation,
        region,
        az,
        spot,
        hostname,
    })
}

fn issued_join_token_to_json(issued: &IssuedJoinToken) -> Value {
    let mut map = Map::new();
    map.insert(
        "token_id".to_owned(),
        Value::String(issued.token_id.clone()),
    );
    map.insert("token".to_owned(), Value::String(issued.token.clone()));
    map.insert(
        "issued_at_unix_secs".to_owned(),
        Value::Number(Number::from(issued.issued_at_unix_secs)),
    );
    map.insert(
        "expires_at_unix_secs".to_owned(),
        Value::Number(Number::from(issued.expires_at_unix_secs)),
    );
    map.insert(
        "max_uses".to_owned(),
        Value::Number(Number::from(issued.max_uses)),
    );
    if let Some(ref region) = issued.region {
        map.insert("region".to_owned(), Value::String(region.clone()));
    }
    if let Some(ref az) = issued.az {
        map.insert("az".to_owned(), Value::String(az.clone()));
    }
    if let Some(spot_only) = issued.spot_only {
        map.insert("spot_only".to_owned(), Value::Bool(spot_only));
    }
    Value::Object(map)
}

fn control_plane_to_json(cp: &ControlPlaneEndpoints) -> Value {
    let mut map = Map::new();
    map.insert(
        "api_internal_url".to_owned(),
        Value::String(cp.api_internal_url.clone()),
    );
    map.insert(
        "scheduler_addr".to_owned(),
        Value::String(cp.scheduler_addr.clone()),
    );
    if let Some(ref v) = cp.edge_addr {
        map.insert("edge_addr".to_owned(), Value::String(v.clone()));
    }
    if let Some(ref v) = cp.data_addr {
        map.insert("data_addr".to_owned(), Value::String(v.clone()));
    }
    if let Some(ref v) = cp.registry_addr {
        map.insert("registry_addr".to_owned(), Value::String(v.clone()));
    }
    if let Some(ref v) = cp.volume_addr {
        map.insert("volume_addr".to_owned(), Value::String(v.clone()));
    }
    Value::Object(map)
}

fn enroll_response_to_json(resp: &EnrollResponse) -> Value {
    let mut map = Map::new();
    map.insert(
        "version".to_owned(),
        Value::Number(Number::from(resp.version)),
    );
    map.insert(
        "worker_id".to_owned(),
        Value::String(resp.worker_id.clone()),
    );
    map.insert(
        "spiffe_uri".to_owned(),
        Value::String(resp.spiffe_uri.clone()),
    );
    map.insert(
        "svid_cert_pem".to_owned(),
        Value::String(resp.svid_cert_pem.clone()),
    );
    map.insert(
        "svid_key_pem".to_owned(),
        Value::String(resp.svid_key_pem.clone()),
    );
    map.insert(
        "trust_bundle_pem".to_owned(),
        Value::String(resp.trust_bundle_pem.clone()),
    );
    map.insert(
        "expires_at_unix_secs".to_owned(),
        Value::Number(Number::from(resp.expires_at_unix_secs)),
    );
    map.insert(
        "control_plane".to_owned(),
        control_plane_to_json(&resp.control_plane),
    );
    Value::Object(map)
}

fn renew_response_to_json(resp: &RenewResponse) -> Value {
    let mut map = Map::new();
    map.insert(
        "worker_id".to_owned(),
        Value::String(resp.worker_id.clone()),
    );
    map.insert(
        "spiffe_uri".to_owned(),
        Value::String(resp.spiffe_uri.clone()),
    );
    map.insert(
        "svid_cert_pem".to_owned(),
        Value::String(resp.svid_cert_pem.clone()),
    );
    map.insert(
        "svid_key_pem".to_owned(),
        Value::String(resp.svid_key_pem.clone()),
    );
    map.insert(
        "trust_bundle_pem".to_owned(),
        Value::String(resp.trust_bundle_pem.clone()),
    );
    map.insert(
        "expires_at_unix_secs".to_owned(),
        Value::Number(Number::from(resp.expires_at_unix_secs)),
    );
    Value::Object(map)
}

fn enrollment_error_response(err: &EnrollmentError) -> HttpResponse {
    let (status, reason) = match err {
        EnrollmentError::BadRequest(_) => (400, "Bad Request"),
        EnrollmentError::Unauthorized(_) | EnrollmentError::Attestation(_) => (401, "Unauthorized"),
        EnrollmentError::Forbidden(_) | EnrollmentError::Revoked(_) => (403, "Forbidden"),
        EnrollmentError::JoinToken(tok_err) => match tok_err {
            JoinTokenError::InvalidSpec(_) => (400, "Bad Request"),
            JoinTokenError::InvalidFormat(_)
            | JoinTokenError::Invalid
            | JoinTokenError::Expired
            | JoinTokenError::Exhausted
            | JoinTokenError::Revoked => (401, "Unauthorized"),
            JoinTokenError::ConstraintMismatch { .. } => (403, "Forbidden"),
            JoinTokenError::CapacityExceeded { .. } => (503, "Service Unavailable"),
            JoinTokenError::RngFailed => (500, "Internal Server Error"),
        },
        EnrollmentError::Svid(_) => (500, "Internal Server Error"),
    };
    json_error_response(status, reason, &err.to_string())
}

fn json_value_response(status: u16, reason: &str, val: &Value) -> HttpResponse {
    let mut resp = HttpResponse::new(status, reason);
    resp.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    resp.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    resp.body = to_string(val).into_bytes();
    resp
}

fn json_error_response(status: u16, reason: &str, message: &str) -> HttpResponse {
    let mut map = Map::new();
    map.insert("error".to_owned(), Value::String(message.to_owned()));
    json_value_response(status, reason, &Value::Object(map))
}
