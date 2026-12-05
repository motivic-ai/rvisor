//! Minimal zero-dependency HTTP/1.1 server and mTLS client for `rvisor-infra-registry`.
//!
//! Endpoints:
//! - `GET /healthz`
//! - `GET /v1/version`
//! - `POST /v1/templates/<name>`
//! - `POST /v1/templates/<name>/upgrade`
//! - `POST /v1/templates/<name>/pin`
//! - `GET /v1/templates/<name>[?epoch=<u32>|?min_epoch=<u32>&max_epoch=<u32>]`
//! - `DELETE /v1/templates/<name>[?epoch=<u32>]`
//! - `GET /v1/images?tenant_id=<u64>`
//! - `PUT /v1/images/<name>`
//! - `GET /v1/images/<name>?tenant_id=<u64>`
//! - `DELETE /v1/images/<name>?tenant_id=<u64>`
//! - `GET /v1/snapshots?tenant_id=<u64>`
//! - `PUT /v1/snapshots/<name>`
//! - `POST /v1/snapshots/<id>`
//! - `GET /v1/snapshots/<id>` / `GET /v1/snapshots/<name>?tenant_id=<u64>`
//! - `DELETE /v1/snapshots/<id>` / `DELETE /v1/snapshots/<name>?tenant_id=<u64>`
//! - `GET /v1/builds`
//! - `POST /v1/builds/<version>`
//! - `GET /v1/builds/<version>`
//! - `POST /v1/builds/<version>/active`
//! - `DELETE /v1/builds/<version>`
//! - `POST /v1/families`
//! - `GET /v1/families`
//! - `POST /v1/families/<id>/snapshots`
//! - `DELETE /v1/families/<id>/snapshots/<blob_id>`
//! - `DELETE /v1/families/<id>/base_image`
//! - `PUT /v1/profiles`
//! - `GET /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`
//! - `DELETE /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`
//! - `POST /v1/gc/run`
//! - `POST /v1/gc/families/run`
//! - `GET /v1/replication/status`
//! - `POST /v1/regions/<id>/state`
//! - `POST /v1/regions/<id>/evacuate`

pub mod auth;
pub mod client;
mod routes_families;
mod routes_manifests;
mod routes_named;
mod routes_ops;
mod wire;

#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::BlobStore;
use rvisor_blob::split::WardenBuildTrustStore;
use rvisor_infra_svid::SvidRoleKind;
use rvisor_protocol::{BINARY_VERSION_TAG, X_RVISOR_BINARY_VERSION_HEADER};

use crate::error::RegistryError;
use crate::family::{FamilyCollector, FamilyRegistry};
use crate::gc::GarbageCollector;
use crate::oci::OciRegistry;
use crate::region::RegionReplicationController;
use crate::registry::ManifestRegistry;

pub use auth::authorize_request;
pub use client::{MtlsHttpResponse, RegistryMtlsClient, send_mtls_http_request};

pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum HTTP request body size for `/v2/` OCI blob upload requests (`64 MiB`).
pub const MAX_OCI_BODY_BYTES: usize = 64 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Default maximum number of concurrent HTTP connections handled by [`RegistryHttpServer`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Parsed HTTP/1.1 request.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Verified peer X.509-SVID role extracted from the mTLS connection (`None` on plaintext
    /// connections). When `Some`, per-endpoint RBAC is enforced in [`RegistryHttpHandler::handle`].
    pub peer_role: Option<SvidRoleKind>,
}

impl HttpRequest {
    /// Return the first header value matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Serialized HTTP/1.1 response.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub extra_headers: Vec<(String, String)>,
    pub suppress_body: bool,
}

impl HttpResponse {
    pub(crate) fn new(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            body: body.into(),
            extra_headers: Vec::new(),
            suppress_body: false,
        }
    }

    pub(crate) fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub(crate) fn with_suppress_body(mut self, suppress: bool) -> Self {
        self.suppress_body = suppress;
        self
    }

    pub(crate) fn text(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::new(status, reason, "text/plain; charset=utf-8", body)
    }

    pub(crate) fn json(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::new(status, reason, "application/json", body)
    }

    pub(crate) fn json_error(status: u16, reason: &'static str, message: &str) -> Self {
        let escaped = wire::json_escape(message);
        Self::json(status, reason, format!("{{\"error\":\"{escaped}\"}}\n"))
    }

    /// Return the first extra header value matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.extra_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn write_to<W: Write>(&self, stream: &mut W) -> io::Result<()> {
        let has_explicit_content_length = self
            .extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        let mut header = format!("HTTP/1.1 {} {}\r\n", self.status, self.reason);
        if !self.content_type.is_empty() {
            header.push_str(&format!("Content-Type: {}\r\n", self.content_type));
        }
        if !has_explicit_content_length {
            header.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        header.push_str(&format!(
            "{}: {}\r\n",
            X_RVISOR_BINARY_VERSION_HEADER, BINARY_VERSION_TAG
        ));
        for (name, value) in &self.extra_headers {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
        header.push_str("Connection: close\r\n\r\n");
        stream.write_all(header.as_bytes())?;
        if !self.suppress_body && !self.body.is_empty() {
            stream.write_all(&self.body)?;
        }
        stream.flush()
    }
}

/// Shared request handler state for the registry HTTP server.
pub struct RegistryHttpHandler {
    pub(super) registry: Arc<ManifestRegistry>,
    pub(super) gc: Arc<GarbageCollector>,
    pub(super) families: Option<Arc<FamilyRegistry>>,
    pub(super) family_collector: Option<Arc<FamilyCollector>>,
    pub(super) replication: Option<Arc<RegionReplicationController>>,
    pub(super) oci: Option<Arc<OciRegistry>>,
}

impl RegistryHttpHandler {
    /// Create a new HTTP handler backed by `registry` and `gc`.
    pub fn new(registry: Arc<ManifestRegistry>, gc: Arc<GarbageCollector>) -> Self {
        Self {
            registry,
            gc,
            families: None,
            family_collector: None,
            replication: None,
            oci: None,
        }
    }

    /// Attach an [`OciRegistry`] to serve the OCI Distribution v2 endpoints under `/v2/`.
    pub fn with_oci(mut self, oci: Arc<OciRegistry>) -> Self {
        self.oci = Some(oci);
        self
    }

    /// Attach a [`FamilyRegistry`] and [`FamilyCollector`] to serve `/v1/families`,
    /// `/v1/profiles`, and `/v1/gc/families/run`.
    pub fn with_families(
        mut self,
        families: Arc<FamilyRegistry>,
        collector: Arc<FamilyCollector>,
    ) -> Self {
        self.families = Some(families);
        self.family_collector = Some(collector);
        self
    }

    /// Attach a [`RegionReplicationController`] to serve `/v1/replication/status`,
    /// `/v1/regions/<id>/state`, and `/v1/regions/<id>/evacuate`.
    pub fn with_replication(mut self, replication: Arc<RegionReplicationController>) -> Self {
        self.replication = Some(replication);
        self
    }

    /// Configure a [`WardenBuildTrustStore`] and [`BlobStore`] on the underlying registry so
    /// `POST /v1/builds/<version>` cryptographically verifies signed `RVWB` build manifests.
    pub fn with_build_trust_store(
        self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        self.registry.set_build_trust_store(trust_store, blob_store);
        self
    }

    /// Dispatch a parsed [`HttpRequest`] into an [`HttpResponse`].
    ///
    /// When `req.peer_role` is `Some(_)`, per-endpoint RBAC is enforced before dispatching.
    pub fn handle(&self, req: &HttpRequest) -> HttpResponse {
        if let Err(resp) = auth::authorize_request(req) {
            return resp;
        }

        if req.path == "/v2" || req.path.starts_with("/v2/") {
            return match &self.oci {
                Some(oci) => oci.handle_request(req),
                None => HttpResponse::json_error(404, "Not Found", "OCI registry not enabled"),
            };
        }

        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/healthz") => HttpResponse::text(200, "OK", "ok\n"),
            ("GET", "/v1/version") => {
                HttpResponse::text(200, "OK", format!("{BINARY_VERSION_TAG}\n"))
            }
            (_, "/v1/version") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/version",
            ),
            ("POST", "/v1/gc/run") => self.handle_gc_run(),
            (_, "/v1/gc/run") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/gc/run",
            ),
            ("POST", "/v1/gc/families/run") => self.handle_family_gc_run(),
            (_, "/v1/gc/families/run") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/gc/families/run",
            ),
            ("GET", "/v1/replication/status") => self.handle_get_replication_status(),
            (_, "/v1/replication/status") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/replication/status",
            ),
            (method, path) if path.starts_with("/v1/regions/") => {
                self.handle_region_subpath(method, &path["/v1/regions/".len()..], &req.body)
            }
            ("POST", "/v1/families") => self.handle_post_family(&req.body),
            ("GET", "/v1/families") => self.handle_get_families(),
            (_, "/v1/families") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/families",
            ),
            ("PUT", "/v1/profiles") => self.handle_put_profile(&req.body),
            ("GET", "/v1/profiles") => self.handle_get_profile(req.query.as_deref()),
            ("DELETE", "/v1/profiles") => self.handle_delete_profile(req.query.as_deref()),
            (_, "/v1/profiles") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/profiles",
            ),
            ("GET", "/v1/builds") => self.handle_get_builds(),
            (_, "/v1/builds") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/builds",
            ),
            (method, path) if path.starts_with("/v1/builds/") => {
                self.handle_builds_subpath(method, &path["/v1/builds/".len()..], &req.body)
            }
            (method, path) if path.starts_with("/v1/families/") => {
                self.handle_family_subpath(method, &path["/v1/families/".len()..], &req.body)
            }
            (method, path) if path.starts_with("/v1/templates/") => self.handle_template_subpath(
                method,
                &path["/v1/templates/".len()..],
                req.query.as_deref(),
                &req.body,
            ),
            ("GET", "/v1/images") => self.handle_list_named_images(req.query.as_deref()),
            (_, "/v1/images") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/images",
            ),
            (method, path) if path.starts_with("/v1/images/") => self.handle_named_image_subpath(
                method,
                &path["/v1/images/".len()..],
                req.query.as_deref(),
                &req.body,
            ),
            ("GET", "/v1/snapshots") => self.handle_list_named_snapshots(req.query.as_deref()),
            (_, "/v1/snapshots") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/snapshots",
            ),
            (method, path) if path.starts_with("/v1/snapshots/") => {
                let id = &path["/v1/snapshots/".len()..];
                if !wire::is_valid_segment(id) {
                    return HttpResponse::json_error(400, "Bad Request", "invalid snapshot id");
                }
                let has_query = req.query.as_deref().is_some_and(|q| !q.is_empty());
                match method {
                    "POST" => self.handle_post_snapshot(id, &req.body),
                    "PUT" => self.handle_put_named_snapshot(id, &req.body),
                    "GET" if has_query => self.handle_get_named_snapshot(id, req.query.as_deref()),
                    "GET" => self.handle_get_snapshot(id),
                    "DELETE" if has_query => {
                        self.handle_delete_named_snapshot(id, req.query.as_deref())
                    }
                    "DELETE" => self.handle_delete_snapshot(id),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/snapshots/<id>",
                    ),
                }
            }
            _ => HttpResponse::json_error(404, "Not Found", "unknown endpoint"),
        }
    }
}

/// Atomic bounded-concurrency slot tracker with graceful drain support.
pub(crate) struct ConnectionLimiter {
    active: AtomicUsize,
    max: usize,
    drain_mu: Mutex<()>,
    drain_cv: Condvar,
}

pub(crate) struct ConnectionPermit {
    limiter: Arc<ConnectionLimiter>,
}

impl ConnectionLimiter {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            max: max.max(1),
            drain_mu: Mutex::new(()),
            drain_cv: Condvar::new(),
        }
    }

    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut cur = self.active.load(Ordering::Acquire);
        loop {
            if cur >= self.max {
                return None;
            }
            match self.active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConnectionPermit {
                        limiter: Arc::clone(self),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub(crate) fn wait_for_drain(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut guard = self.drain_mu.lock().unwrap_or_else(|e| e.into_inner());
        while self.active.load(Ordering::Acquire) > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (g, wait_res) = self
                .drain_cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let prev = self.limiter.active.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let _guard = self
                .limiter
                .drain_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.limiter.drain_cv.notify_all();
        }
    }
}

/// Wake a blocking [`TcpListener::accept`] loop bound at `addr` after setting its shutdown flag.
pub fn wake_http_listener(addr: SocketAddr) {
    let wake_addr = match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::from(([127, 0, 0, 1], v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port()))
        }
        other => other,
    };
    let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));
}

/// Listening HTTP/1.1 server for `rvisor-infra-registry`.
pub struct RegistryHttpServer {
    listener: TcpListener,
    handler: RegistryHttpHandler,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    max_connections: usize,
    max_oci_body_bytes: usize,
}

/// Handle for a background [`RegistryHttpServer`] that shuts down cleanly on [`Self::stop`]
/// or drop.
pub struct RegistryHttpServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl RegistryHttpServerHandle {
    /// Return the bound local socket address of the running server.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signal the server accept loop to stop, wake it, and join the listener thread after
    /// draining in-flight connections.
    pub fn stop(&mut self) {
        if !self.shutdown.swap(true, Ordering::AcqRel) {
            wake_http_listener(self.addr);
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RegistryHttpServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl RegistryHttpServer {
    /// Bind a new HTTP server on `listen_addr` (supports ephemeral `"127.0.0.1:0"`).
    pub fn bind(
        listen_addr: &str,
        registry: Arc<ManifestRegistry>,
        gc: Arc<GarbageCollector>,
    ) -> Result<Self, RegistryError> {
        let listener = TcpListener::bind(listen_addr)?;
        let handler = RegistryHttpHandler::new(registry, gc);
        Ok(Self {
            listener,
            handler,
            tls_config: None,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_oci_body_bytes: MAX_OCI_BODY_BYTES,
        })
    }

    /// Attach an [`OciRegistry`] to serve the OCI Distribution v2 endpoints under `/v2/`.
    pub fn with_oci(mut self, oci: Arc<OciRegistry>) -> Self {
        self.handler = self.handler.with_oci(oci);
        self
    }

    /// Configure the maximum request body size accepted for `/v2/` OCI upload endpoints
    /// (default [`MAX_OCI_BODY_BYTES`], 64 MiB).
    pub fn with_max_oci_body_bytes(mut self, max_oci_body_bytes: usize) -> Self {
        self.max_oci_body_bytes = max_oci_body_bytes.max(MAX_BODY_BYTES);
        self
    }

    /// Attach a [`FamilyRegistry`] and [`FamilyCollector`] to serve `/v1/families`,
    /// `/v1/profiles`, and `/v1/gc/families/run`.
    pub fn with_families(
        mut self,
        families: Arc<FamilyRegistry>,
        collector: Arc<FamilyCollector>,
    ) -> Self {
        self.handler = self.handler.with_families(families, collector);
        self
    }

    /// Enable TLS 1.3 (typically mTLS via `rvisor-infra-svid`) on all accepted connections.
    pub fn with_tls_config(mut self, tls_config: Arc<rustls::ServerConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }

    /// Attach a [`RegionReplicationController`] to serve `/v1/replication/status`,
    /// `/v1/regions/<id>/state`, and `/v1/regions/<id>/evacuate`.
    pub fn with_replication(mut self, replication: Arc<RegionReplicationController>) -> Self {
        self.handler = self.handler.with_replication(replication);
        self
    }

    /// Configure a [`WardenBuildTrustStore`] and [`BlobStore`] on the underlying registry so
    /// `POST /v1/builds/<version>` cryptographically verifies signed `RVWB` build manifests.
    pub fn with_build_trust_store(
        mut self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        self.handler = self.handler.with_build_trust_store(trust_store, blob_store);
        self
    }

    /// Configure the maximum number of concurrent connections (clamped to `>= 1`; default
    /// [`DEFAULT_MAX_CONNECTIONS`]).
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Return the bound local socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Atomically write the bound `host:port` address to `path` for test/service discovery.
    pub fn write_addr_file(&self, path: &Path) -> Result<(), RegistryError> {
        let addr = self.local_addr()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        rvisor_common::fs::write_addr_file(path, addr)?;
        Ok(())
    }

    /// Accept connections and serve HTTP/1.1 requests until the process exits or listener errors.
    pub fn serve_forever(self) -> Result<(), RegistryError> {
        self.serve_until_shutdown(Arc::new(AtomicBool::new(false)))
    }

    /// Accept connections until `shutdown` becomes `true`, then drain in-flight connections
    /// cleanly before returning.
    pub fn serve_until_shutdown(self, shutdown: Arc<AtomicBool>) -> Result<(), RegistryError> {
        let handler = Arc::new(self.handler);
        let tls_config = self.tls_config;
        let max_oci_body_bytes = self.max_oci_body_bytes;
        let limiter = Arc::new(ConnectionLimiter::new(self.max_connections));

        let mut accept_err = None;
        while !shutdown.load(Ordering::Acquire) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    dispatch_accepted_stream(
                        stream,
                        &handler,
                        &tls_config,
                        &limiter,
                        max_oci_body_bytes,
                    );
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    accept_err = Some(RegistryError::Io(err));
                    break;
                }
            }
        }

        limiter.wait_for_drain(DRAIN_TIMEOUT);
        match accept_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Spawn the accept loop on a background thread and return a [`RegistryHttpServerHandle`]
    /// that stops the server and drains in-flight requests cleanly on drop.
    pub fn spawn_until_stopped(self) -> io::Result<RegistryHttpServerHandle> {
        let addr = self.listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);

        let join = thread::spawn(move || {
            let _ = self.serve_until_shutdown(shutdown_thread);
        });

        Ok(RegistryHttpServerHandle {
            addr,
            shutdown,
            join: Some(join),
        })
    }
}

fn dispatch_accepted_stream(
    mut stream: TcpStream,
    handler: &Arc<RegistryHttpHandler>,
    tls_config: &Option<Arc<rustls::ServerConfig>>,
    limiter: &Arc<ConnectionLimiter>,
    max_oci_body_bytes: usize,
) {
    let Some(permit) = limiter.try_acquire() else {
        if tls_config.is_none() {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let resp = HttpResponse::json_error(
                503,
                "Service Unavailable",
                "server at maximum concurrent connections",
            );
            let _ = resp.write_to(&mut stream);
        }
        return;
    };

    let handler = Arc::clone(handler);
    let tls_config = tls_config.clone();
    let spawn_res = thread::Builder::new()
        .name("registry-http-conn".into())
        .spawn(move || {
            let _permit = permit;
            handle_connection(stream, &handler, tls_config, max_oci_body_bytes);
        });
    if spawn_res.is_err() {
        // `_permit` is dropped automatically if thread creation fails.
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &RegistryHttpHandler,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    max_oci_body_bytes: usize,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let Some(tls_config) = tls_config else {
        let response = match wire::read_http_request_with_limit(&mut stream, max_oci_body_bytes) {
            Ok(req) => handler.handle(&req),
            Err((status, reason, msg)) => HttpResponse::json_error(status, reason, &msg),
        };
        let _ = response.write_to(&mut stream);
        return;
    };

    let Ok(conn) = rustls::ServerConnection::new(tls_config) else {
        return;
    };
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);
    let handshake_deadline = Instant::now() + IO_TIMEOUT;
    while tls_stream.conn.is_handshaking() {
        let rem = handshake_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        if tls_stream.sock.set_read_timeout(Some(rem)).is_err()
            || tls_stream.sock.set_write_timeout(Some(rem)).is_err()
        {
            return;
        }
        match tls_stream.conn.complete_io(&mut tls_stream.sock) {
            Ok((0, 0)) => return,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = tls_stream
                    .sock
                    .set_write_timeout(Some(Duration::from_secs(1).min(rem)));
                while tls_stream.conn.wants_write() {
                    match tls_stream.conn.write_tls(&mut tls_stream.sock) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = tls_stream.sock.flush();
                return;
            }
        }
    }
    let _ = tls_stream.sock.set_read_timeout(Some(IO_TIMEOUT));
    let _ = tls_stream.sock.set_write_timeout(Some(IO_TIMEOUT));

    // Fail closed: every mTLS connection MUST yield a verified peer X.509-SVID role.
    let peer_role = match auth::extract_peer_role(tls_stream.conn.peer_certificates()) {
        Ok(role) => role,
        Err(msg) => {
            let resp = HttpResponse::json_error(403, "Forbidden", &msg);
            if resp.write_to(&mut tls_stream).is_ok() {
                tls_stream.conn.send_close_notify();
                let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
            }
            return;
        }
    };

    let response = match wire::read_http_request_with_limit(&mut tls_stream, max_oci_body_bytes) {
        Ok(mut req) => {
            req.peer_role = Some(peer_role);
            handler.handle(&req)
        }
        Err((status, reason, msg)) => HttpResponse::json_error(status, reason, &msg),
    };

    if response.write_to(&mut tls_stream).is_ok() {
        tls_stream.conn.send_close_notify();
        let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
    }
}
