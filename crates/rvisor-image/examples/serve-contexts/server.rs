//! Interim HTTP/1.1 server for the `serve-contexts` example (`--store <dir> --listen <addr>`).
//!
//! **Interim status:** This server exists to benchmark build-context upload transports (issue
//! #1581) against a real local-directory [`LocalDirStore`] without coupling to the OCI registry
//! binary or pulling `zstd` / `rustix` into crates that depend on `rvisor-image`. It is interim
//! and will be replaced by whatever issue #1366 settles.
//!
//! # Concurrency, timeouts, and transport
//!
//! Blocking standard-library TCP I/O, one OS thread per accepted connection (capped at
//! [`MAX_CONCURRENT_CONNECTIONS`]; excess connections are closed immediately without blocking the
//! accept loop), no async runtime. Every accepted socket has per-read ([`SOCKET_READ_TIMEOUT`])
//! and per-write ([`SOCKET_WRITE_TIMEOUT`]) timeouts so slow uploads that keep making progress
//! succeed while stalled or idle sockets are reaped.
//!
//! HTTP/1.1 keep-alive is enabled by default; `Connection: close` is honoured. Strict CRLF line
//! endings are required on request lines, headers, chunk-size lines, and trailers (bare LF or
//! bare CR is rejected with `400 Bad Request` and `Connection: close`). Unsupported HTTP methods
//! (`HEAD`, `DELETE`, etc.) receive `405 Method Not Allowed` with `Content-Length: 0`, no body,
//! and `Connection: close`. Duplicate `Content-Encoding` headers or any encoding other than
//! `zstd` or `identity` (or `zstd` on routes other than `PUT /v1/contexts/tar`) are rejected with
//! `400 Bad Request` and `Connection: close`. `Expect: 100-continue` is answered with
//! `HTTP/1.1 100 Continue` only after every body-independent check (method, route, path hex,
//! framing, limits, encoding) passes, and never for a request with no body.
//!
//! Every response — including errors — carries:
//! - `x-rvisor-cpu-us`: process CPU time (user + system, all threads) in microseconds since
//!   process start, read via safe `rustix::time::clock_gettime(ClockId::ProcessCPUTime)`
//!   (nanosecond kernel resolution, reported in whole microseconds).
//! - `x-rvisor-store-put-bytes`: bytes newly written to the store by this request (`0` when
//!   nothing new was written).
//!
//! # Limits (refused, never truncated)
//!
//! - [`MAX_CONCURRENT_CONNECTIONS`]: `256` concurrent connections.
//! - [`SOCKET_READ_TIMEOUT`] / [`SOCKET_WRITE_TIMEOUT`]: `60s` per read / write operation.
//! - [`MAX_HTTP_HEADER_BYTES`]: `16_384` bytes (16 KiB) for the request line plus all headers.
//! - [`MAX_HTTP_HEADERS`]: `64` headers per request.
//! - [`MAX_CHUNK_LINE_BYTES`]: `1_024` bytes per chunk-size header line.
//! - [`MAX_JSON_BODY_BYTES`]: `64 MiB` for `POST /v1/contexts/missing` and
//!   `POST /v1/contexts/commit`.
//! - [`MAX_LISTING_JSON_BYTES`]: `64 MiB` for `GET /v1/contexts/<hex>/listing` responses.
//! - [`MAX_HTTP_TAR_BODY_BYTES`]: `2 GiB` wire body for `PUT /v1/contexts/tar` (decompressed tar
//!   and logical file bytes are additionally bounded by
//!   [`IngestOptions::max_layer_uncompressed_bytes`](rvisor_image::IngestOptions::max_layer_uncompressed_bytes),
//!   default `2 GiB`).
//! - [`MAX_HTTP_PUT_FILES_BODY_BYTES`]: `MAX_PUT_FILES_TOTAL_BYTES + 4 * MAX_PUT_FILES_COUNT`
//!   (`2 GiB + 800_000` bytes) wire body for `PUT /v1/contexts/files`.
//! - [`MAX_MISSING_DIGESTS`]: `200_000` digests per `POST /v1/contexts/missing`.
//! - [`MAX_CONTEXT_ENTRIES`]: `200_000` entries per `POST /v1/contexts/commit`,
//!   `PUT /v1/contexts/tar`, or `GET /v1/contexts/<hex>/listing`.
//! - [`MAX_PUT_FILE_BYTES`]: `256 MiB` maximum single file length in `PUT /v1/contexts/files`.
//! - [`MAX_PUT_FILES_TOTAL_BYTES`]: `2 GiB` maximum total file payload per `PUT /v1/contexts/files`.
//! - [`MAX_PUT_FILES_COUNT`]: `200_000` maximum files per `PUT /v1/contexts/files`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobError, Digest, LocalDirStore, hex_decode_32, hex_encode};
use rvisor_image::ImageError;
use rvisor_image::context_upload::{
    CommitResult, ContextEntry, ContextEntryKind, ContextReceiver, ContextUploadError,
    ContextUploadOptions, MAX_CONTEXT_ENTRIES, MAX_MISSING_DIGESTS, MAX_PUT_FILE_BYTES,
    MAX_PUT_FILES_COUNT, MAX_PUT_FILES_TOTAL_BYTES, index_blob_id, ingest_tar, listing, missing,
    put_files,
};
use rvisor_image::json::{JsonValue, push_json_string};

/// Maximum number of concurrent TCP connections served simultaneously.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 256;

/// Per-read socket timeout applied to every accepted connection (60 seconds).
pub const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Per-write socket timeout applied to every accepted connection (60 seconds).
pub const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Short back-off when `accept()` or `thread::Builder::spawn()` fails due to resource exhaustion.
pub const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Maximum total byte length of the HTTP request line plus all header lines (16 KiB).
pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

/// Maximum number of HTTP headers accepted on a single request.
pub const MAX_HTTP_HEADERS: usize = 64;

/// Maximum byte length of a single chunk-size line in a `Transfer-Encoding: chunked` body.
pub const MAX_CHUNK_LINE_BYTES: usize = 1024;

/// Maximum JSON request body size for `POST /v1/contexts/missing` and `POST /v1/contexts/commit`
/// (64 MiB).
pub const MAX_JSON_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Maximum JSON response body size built by `GET /v1/contexts/<hex>/listing` (64 MiB).
pub const MAX_LISTING_JSON_BYTES: usize = MAX_JSON_BODY_BYTES;

/// Maximum HTTP request wire body size for `PUT /v1/contexts/tar` (2 GiB).
pub const MAX_HTTP_TAR_BODY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum HTTP request wire body size for `PUT /v1/contexts/files`
/// (`MAX_PUT_FILES_TOTAL_BYTES + 4 * MAX_PUT_FILES_COUNT`).
pub const MAX_HTTP_PUT_FILES_BODY_BYTES: u64 =
    MAX_PUT_FILES_TOTAL_BYTES + 4 * MAX_PUT_FILES_COUNT as u64;

/// Compile-time reference so the module doc's limit constants stay in sync with `context_upload`.
const _LIMIT_ASSERTIONS: (usize, usize, u32) =
    (MAX_MISSING_DIGESTS, MAX_CONTEXT_ENTRIES, MAX_PUT_FILE_BYTES);

/// Runtime configuration for [`serve_contexts`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub max_connections: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub max_listing_json_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONCURRENT_CONNECTIONS,
            read_timeout: SOCKET_READ_TIMEOUT,
            write_timeout: SOCKET_WRITE_TIMEOUT,
            max_listing_json_bytes: MAX_LISTING_JSON_BYTES,
        }
    }
}

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn is_resource_exhaustion(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(|code| {
        let e = rustix::io::Errno::from_raw_os_error(code);
        matches!(
            e,
            rustix::io::Errno::MFILE
                | rustix::io::Errno::NFILE
                | rustix::io::Errno::NOMEM
                | rustix::io::Errno::NOBUFS
        )
    })
}

/// Open `<store_dir>`, bind `<listen_addr>`, print `listening=<ip:port>`, and serve forever.
pub fn serve_contexts(
    store_dir: &Path,
    listen_addr: &str,
    config: ServerConfig,
) -> Result<(), String> {
    let store = LocalDirStore::open(store_dir)
        .map_err(|e| format!("cannot open store dir `{}`: {e}", store_dir.display()))?;
    let listener =
        TcpListener::bind(listen_addr).map_err(|e| format!("cannot bind `{listen_addr}`: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("cannot read bound address: {e}"))?;

    {
        let mut out = io::stdout().lock();
        writeln!(out, "listening={local_addr}").map_err(|e| format!("stdout write failed: {e}"))?;
        out.flush()
            .map_err(|e| format!("stdout flush failed: {e}"))?;
    }

    let receiver = Arc::new(ContextReceiver::new(store, ContextUploadOptions::default()));
    let config = Arc::new(config);
    let active_connections = Arc::new(AtomicUsize::new(0));

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("serve-contexts: accept error: {e}");
                if is_resource_exhaustion(&e) {
                    thread::sleep(ACCEPT_ERROR_BACKOFF);
                }
                continue;
            }
        };

        let Some(permit) =
            ConnectionPermit::try_acquire(&active_connections, config.max_connections)
        else {
            // Connection cap reached: refuse immediately by closing the accepted socket so the
            // accept loop never blocks.
            let _ = stream.shutdown(Shutdown::Both);
            drop(stream);
            continue;
        };

        let receiver = Arc::clone(&receiver);
        let cfg = Arc::clone(&config);
        let spawn_res = thread::Builder::new()
            .name("serve-contexts-conn".into())
            .spawn(move || {
                let _permit = permit;
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    handle_connection(stream, &receiver, &cfg);
                }));
            });
        if let Err(e) = spawn_res {
            eprintln!("serve-contexts: failed to spawn connection thread: {e}");
            thread::sleep(ACCEPT_ERROR_BACKOFF);
        }
    }
    Ok(())
}

/// Process CPU time (user + system across all threads) in microseconds since process start.
fn process_cpu_us() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nsecs = u64::try_from(ts.tv_nsec).unwrap_or(0);
    secs.saturating_mul(1_000_000).saturating_add(nsecs / 1_000)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BodyFraming {
    Empty,
    ContentLength(u64),
    Chunked,
}

#[derive(Debug)]
struct ParsedRequest {
    method: String,
    path: String,
    framing: BodyFraming,
    close_after: bool,
    expect_continue: bool,
    content_encoding: Option<String>,
}

enum HeaderParseError {
    CleanEof,
    Io,
    BadRequest { message: String, is_head: bool },
}

enum Route {
    Tar,
    Missing,
    Files,
    Commit,
    Listing(Digest),
}

struct Response {
    status: u16,
    body: String,
    store_put_bytes: u64,
    force_close: bool,
}

impl Response {
    fn ok(body: String, store_put_bytes: u64) -> Self {
        Self {
            status: 200,
            body,
            store_put_bytes,
            force_close: false,
        }
    }

    fn empty(status: u16, force_close: bool) -> Self {
        Self {
            status,
            body: String::new(),
            store_put_bytes: 0,
            force_close,
        }
    }

    fn json(status: u16, body: String, store_put_bytes: u64, force_close: bool) -> Self {
        Self {
            status,
            body,
            store_put_bytes,
            force_close,
        }
    }

    fn error(status: u16, message: &str, store_put_bytes: u64, force_close: bool) -> Self {
        let mut body = String::with_capacity(message.len() + 16);
        body.push_str("{\"error\":");
        push_json_string(&mut body, message);
        body.push('}');
        Self {
            status,
            body,
            store_put_bytes,
            force_close,
        }
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn handle_connection(
    stream: TcpStream,
    receiver: &ContextReceiver<LocalDirStore>,
    cfg: &ServerConfig,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(cfg.read_timeout));
    let _ = stream.set_write_timeout(Some(cfg.write_timeout));
    let mut reader = BufReader::new(stream);

    loop {
        let req = match read_request_head(&mut reader) {
            Ok(req) => req,
            Err(HeaderParseError::CleanEof | HeaderParseError::Io) => return,
            Err(HeaderParseError::BadRequest { message, is_head }) => {
                let resp = if is_head {
                    Response::empty(400, true)
                } else {
                    Response::error(400, &message, 0, true)
                };
                let _ = write_response(reader.get_mut(), &resp, true);
                return;
            }
        };

        let mut close_after = req.close_after;
        let result = catch_unwind(AssertUnwindSafe(|| {
            dispatch_request(&mut reader, &req, receiver, cfg)
        }));

        let resp = match result {
            Ok((resp, body_clean)) => {
                if !body_clean || resp.force_close || resp.status == 413 {
                    close_after = true;
                }
                resp
            }
            Err(_) => {
                close_after = true;
                if req.method == "HEAD" {
                    Response::empty(500, true)
                } else {
                    Response::error(500, "internal server error", 0, true)
                }
            }
        };

        if write_response(reader.get_mut(), &resp, close_after).is_err() || close_after {
            return;
        }
    }
}

fn dispatch_request(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    receiver: &ContextReceiver<LocalDirStore>,
    cfg: &ServerConfig,
) -> (Response, bool) {
    // Any method this server does not serve (including HEAD) receives 405 with Content-Length: 0,
    // no body, and Connection: close before any route handling or 100 Continue.
    if !matches!(req.method.as_str(), "GET" | "POST" | "PUT") {
        return (Response::empty(405, true), false);
    }

    let route = match match_route(&req.method, &req.path) {
        Ok(r) => r,
        Err((status, msg)) => {
            let body_clean = req.framing == BodyFraming::Empty;
            return (Response::error(status, &msg, 0, !body_clean), body_clean);
        }
    };

    let max_body_bytes = match route {
        Route::Tar => MAX_HTTP_TAR_BODY_BYTES,
        Route::Files => MAX_HTTP_PUT_FILES_BODY_BYTES,
        Route::Missing | Route::Commit => MAX_JSON_BODY_BYTES as u64,
        Route::Listing(_) => 0,
    };

    // Routes that take no body refuse any non-empty framing (including Transfer-Encoding: chunked)
    // before answering `Expect: 100-continue`.
    if max_body_bytes == 0 && req.framing != BodyFraming::Empty {
        return (
            Response::error(400, "route does not accept a request body", 0, true),
            false,
        );
    }

    // Enforce Content-Length limit before answering `Expect: 100-continue` or reading the body.
    if let BodyFraming::ContentLength(len) = req.framing
        && len > max_body_bytes
    {
        return (
            Response::error(
                413,
                &format!("request body length {len} exceeds maximum of {max_body_bytes} bytes"),
                0,
                true,
            ),
            false,
        );
    }

    // Validate route-level Content-Encoding before sending `100 Continue`.
    // (`read_request_head` already rejected duplicate headers and values outside zstd/identity.)
    let tar_zstd = match (&route, req.content_encoding.as_deref()) {
        (Route::Tar, Some("zstd")) => true,
        (_, None | Some("identity")) => false,
        (_, Some("zstd")) => {
            return (
                Response::error(
                    400,
                    "Content-Encoding \"zstd\" is only supported on PUT /v1/contexts/tar",
                    0,
                    true,
                ),
                false,
            );
        }
        (_, Some(other)) => {
            return (
                Response::error(
                    400,
                    &format!("unsupported Content-Encoding {other:?}"),
                    0,
                    true,
                ),
                false,
            );
        }
    };

    // Answer `Expect: 100-continue` only after every body-independent check has passed, and never
    // for a request with no body.
    if req.expect_continue && req.framing != BodyFraming::Empty {
        let out = reader.get_mut();
        if out
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| out.flush())
            .is_err()
        {
            return (
                Response::error(500, "failed to write 100 Continue", 0, true),
                false,
            );
        }
    }

    let mut body = BodyReader::new(reader, req.framing, max_body_bytes);

    let store = receiver.store();
    let opts = receiver.options();
    let resp = match route {
        Route::Tar => handle_tar(&mut body, tar_zstd, store, opts),
        Route::Missing => handle_missing(&mut body, store, opts),
        Route::Files => handle_files(&mut body, store, opts),
        Route::Commit => handle_commit(&mut body, receiver),
        Route::Listing(digest) => handle_listing(digest, store, opts, cfg.max_listing_json_bytes),
    };

    let body_clean = body.is_eof() && body.error().is_none() && !resp.force_close;
    (resp, body_clean)
}

fn match_route(method: &str, path: &str) -> Result<Route, (u16, String)> {
    match path {
        "/v1/contexts/tar" => {
            if method == "PUT" {
                Ok(Route::Tar)
            } else {
                Err((405, "method not allowed".into()))
            }
        }
        "/v1/contexts/missing" => {
            if method == "POST" {
                Ok(Route::Missing)
            } else {
                Err((405, "method not allowed".into()))
            }
        }
        "/v1/contexts/files" => {
            if method == "PUT" {
                Ok(Route::Files)
            } else {
                Err((405, "method not allowed".into()))
            }
        }
        "/v1/contexts/commit" => {
            if method == "POST" {
                Ok(Route::Commit)
            } else {
                Err((405, "method not allowed".into()))
            }
        }
        _ => {
            if let Some(rest) = path.strip_prefix("/v1/contexts/")
                && let Some(hex) = rest.strip_suffix("/listing")
                && !hex.contains('/')
            {
                if method != "GET" {
                    return Err((405, "method not allowed".into()));
                }
                let digest = hex_decode_32(hex)
                    .map_err(|e| (400, format!("invalid context digest: {e}")))?;
                Ok(Route::Listing(digest))
            } else {
                Err((404, "not found".into()))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Route Handlers
// ---------------------------------------------------------------------------

fn handle_tar(
    body: &mut BodyReader<'_, TcpStream>,
    zstd_compressed: bool,
    store: &LocalDirStore,
    opts: &ContextUploadOptions,
) -> Response {
    let res = if zstd_compressed {
        match zstd::stream::read::Decoder::new(&mut *body) {
            Ok(decoder) => {
                let r = ingest_tar(store, decoder, opts);
                if let Ok(tar_res) = r {
                    // Ensure chunked framing terminator (0\r\n\r\n) after the zstd frame is
                    // consumed so keep-alive stays synchronized.
                    let mut probe = [0u8; 1];
                    match body.read(&mut probe) {
                        Ok(0) => Ok(tar_res),
                        Ok(_) => {
                            return Response::error(
                                400,
                                "unexpected trailing bytes after zstd stream",
                                tar_res.store_put_bytes,
                                true,
                            );
                        }
                        Err(_) => {
                            return map_body_error(body, tar_res.store_put_bytes);
                        }
                    }
                } else {
                    r
                }
            }
            Err(e) => Err(ContextUploadError::InvalidInput(format!(
                "invalid zstd stream: {e}"
            ))),
        }
    } else {
        ingest_tar(store, &mut *body, opts)
    };

    if body.error().is_some() {
        let put_bytes = res.as_ref().map_or(0, |r| r.store_put_bytes);
        return map_body_error(body, put_bytes);
    }

    match res {
        Ok(tar_res) => {
            let json = format!(
                "{{\"context\":\"{}\"}}",
                hex_encode(&tar_res.context_id.digest)
            );
            Response::ok(json, tar_res.store_put_bytes)
        }
        Err(err) => map_upload_error(err, 0),
    }
}

fn handle_missing(
    body: &mut BodyReader<'_, TcpStream>,
    store: &LocalDirStore,
    opts: &ContextUploadOptions,
) -> Response {
    let doc = {
        let raw = match read_json_body(body) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        match JsonValue::parse_bytes(&raw) {
            Ok(v) => v,
            Err(e) => return Response::error(400, &e.to_string(), 0, false),
        }
    };

    let digests = {
        let Some(arr) = doc.get_array("digests") else {
            return Response::error(400, "missing required \"digests\" array", 0, false);
        };
        if arr.len() > opts.max_missing_digests {
            return Response::error(
                413,
                &format!(
                    "missing request has {} digests, exceeding limit of {}",
                    arr.len(),
                    opts.max_missing_digests
                ),
                0,
                true,
            );
        }

        let mut digests = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let Some(hex) = item.as_str() else {
                return Response::error(
                    400,
                    &format!("digests[{idx}] must be a hex string"),
                    0,
                    false,
                );
            };
            let digest = match hex_decode_32(hex) {
                Ok(d) => d,
                Err(e) => {
                    return Response::error(400, &format!("digests[{idx}]: {e}"), 0, false);
                }
            };
            digests.push(digest);
        }
        digests
    };
    drop(doc);

    match missing(store, &digests, opts) {
        Ok(absent) => {
            let mut json = String::with_capacity(16 + absent.len() * 67);
            json.push_str("{\"missing\":[");
            for (i, d) in absent.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                json.push('"');
                json.push_str(&hex_encode(d));
                json.push('"');
            }
            json.push_str("]}");
            Response::ok(json, 0)
        }
        Err(err) => map_upload_error(err, 0),
    }
}

fn handle_files(
    body: &mut BodyReader<'_, TcpStream>,
    store: &LocalDirStore,
    opts: &ContextUploadOptions,
) -> Response {
    let res = put_files(store, &mut *body, opts);
    if body.error().is_some() {
        let put_bytes = res.as_ref().map_or(0, |r| r.store_put_bytes);
        return map_body_error(body, put_bytes);
    }
    match res {
        Ok(put_res) => {
            let json = format!(
                "{{\"stored\":{},\"bytes\":{}}}",
                put_res.stored, put_res.bytes
            );
            Response::ok(json, put_res.store_put_bytes)
        }
        Err(err) => map_upload_error(err, 0),
    }
}

fn handle_commit(
    body: &mut BodyReader<'_, TcpStream>,
    receiver: &ContextReceiver<LocalDirStore>,
) -> Response {
    let opts = receiver.options();
    // Drop the raw request bytes immediately after JSON parsing and drop the parsed DOM before
    // running `commit` so peak memory stays bounded on large manifests.
    let doc = {
        let raw = match read_json_body(body) {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        match JsonValue::parse_bytes(&raw) {
            Ok(v) => v,
            Err(e) => return Response::error(400, &e.to_string(), 0, false),
        }
    };

    let entries = {
        let Some(arr) = doc.get_array("entries") else {
            return Response::error(400, "missing required \"entries\" array", 0, false);
        };
        if arr.len() > opts.max_entries {
            return Response::error(
                413,
                &format!(
                    "manifest has {} entries, exceeding limit of {}",
                    arr.len(),
                    opts.max_entries
                ),
                0,
                true,
            );
        }

        let mut entries = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            match parse_context_entry_json(item) {
                Ok(entry) => entries.push(entry),
                Err(msg) => {
                    return Response::error(400, &format!("entries[{idx}]: {msg}"), 0, false);
                }
            }
        }
        entries
    };
    drop(doc);

    match receiver.commit(&entries) {
        Ok(CommitResult::Committed {
            context_id,
            store_put_bytes,
            ..
        }) => {
            let json = format!("{{\"context\":\"{}\"}}", hex_encode(&context_id.digest));
            Response::ok(json, store_put_bytes)
        }
        Ok(CommitResult::Missing(absent)) => {
            let mut json = String::with_capacity(16 + absent.len() * 67);
            json.push_str("{\"missing\":[");
            for (i, d) in absent.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                json.push('"');
                json.push_str(&hex_encode(d));
                json.push('"');
            }
            json.push_str("]}");
            Response::json(409, json, 0, false)
        }
        Err(err) => map_upload_error(err, 0),
    }
}

fn handle_listing(
    digest: Digest,
    store: &LocalDirStore,
    opts: &ContextUploadOptions,
    max_listing_json_bytes: usize,
) -> Response {
    let context_id = index_blob_id(digest);
    match listing(store, &context_id, opts) {
        Ok(entries) => match encode_entries_json(&entries, max_listing_json_bytes) {
            Ok(json) => Response::ok(json, 0),
            Err(()) => Response::error(
                413,
                &format!("context listing JSON exceeds maximum of {max_listing_json_bytes} bytes"),
                0,
                true,
            ),
        },
        Err(ContextUploadError::NotFound(_)) => Response::error(404, "context not found", 0, false),
        Err(err) => map_upload_error(err, 0),
    }
}

fn read_json_body(body: &mut BodyReader<'_, TcpStream>) -> Result<Vec<u8>, Response> {
    let mut raw = Vec::new();
    if body.read_to_end(&mut raw).is_err() {
        return Err(map_body_error(body, 0));
    }
    if body.error().is_some() {
        return Err(map_body_error(body, 0));
    }
    Ok(raw)
}

fn parse_context_entry_json(val: &JsonValue) -> Result<ContextEntry, String> {
    if val.as_object().is_none() {
        return Err("entry must be a JSON object".into());
    }
    let path = val
        .get_str("path")
        .ok_or("missing or non-string \"path\"")?
        .to_owned();
    let mode_u64 = val
        .get("mode")
        .and_then(JsonValue::as_u64)
        .ok_or("missing or invalid integer \"mode\"")?;
    let mode = u32::try_from(mode_u64).map_err(|_| "\"mode\" exceeds u32")?;
    let mtime = val
        .get("mtime")
        .and_then(JsonValue::as_i64)
        .ok_or("missing or invalid integer \"mtime\"")?;
    let kind_str = val
        .get_str("kind")
        .ok_or("missing or non-string \"kind\"")?;

    let kind = match kind_str {
        "file" => {
            let size = val
                .get("size")
                .and_then(JsonValue::as_u64)
                .ok_or("file entry missing or invalid integer \"size\"")?;
            let hex = val
                .get_str("digest")
                .ok_or("file entry missing or non-string \"digest\"")?;
            let digest = hex_decode_32(hex).map_err(|e| format!("invalid \"digest\": {e}"))?;
            ContextEntryKind::File { size, digest }
        }
        "dir" => ContextEntryKind::Directory,
        "symlink" => {
            let target = val
                .get_str("target")
                .ok_or("symlink entry missing or non-string \"target\"")?
                .to_owned();
            ContextEntryKind::Symlink { target }
        }
        other => return Err(format!("unknown entry kind {other:?}")),
    };

    Ok(ContextEntry {
        path,
        mode,
        mtime,
        kind,
    })
}

fn encode_entries_json(entries: &[ContextEntry], max_bytes: usize) -> Result<String, ()> {
    use std::fmt::Write as _;

    let initial_cap = 16usize
        .saturating_add(entries.len().saturating_mul(128))
        .min(max_bytes)
        .min(1024 * 1024);
    let mut out = String::with_capacity(initial_cap);
    out.push_str("{\"entries\":[");
    if out.len().saturating_add(2) > max_bytes {
        return Err(());
    }
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"path\":");
        push_json_string(&mut out, &entry.path);
        let _ = write!(
            out,
            ",\"mode\":{},\"mtime\":{},\"kind\":",
            entry.mode, entry.mtime
        );
        match &entry.kind {
            ContextEntryKind::File { size, digest } => {
                let _ = write!(
                    out,
                    "\"file\",\"size\":{size},\"digest\":\"{}\"",
                    hex_encode(digest)
                );
            }
            ContextEntryKind::Directory => {
                out.push_str("\"dir\"");
            }
            ContextEntryKind::Symlink { target } => {
                out.push_str("\"symlink\",\"target\":");
                push_json_string(&mut out, target);
            }
        }
        out.push('}');
        if out.len().saturating_add(2) > max_bytes {
            return Err(());
        }
    }
    out.push_str("]}");
    Ok(out)
}

fn map_body_error(body: &BodyReader<'_, TcpStream>, store_put_bytes: u64) -> Response {
    match body.error() {
        Some(BodyError::LimitExceeded(msg)) => Response::error(413, msg, store_put_bytes, true),
        Some(BodyError::Malformed(msg)) => Response::error(400, msg, store_put_bytes, true),
        Some(BodyError::Io(msg)) => Response::error(400, msg, store_put_bytes, true),
        None => Response::error(400, "request body read failed", store_put_bytes, true),
    }
}

fn map_upload_error(err: ContextUploadError, store_put_bytes: u64) -> Response {
    let msg = err.to_string();
    match err {
        ContextUploadError::InvalidInput(_) => Response::error(400, &msg, store_put_bytes, false),
        ContextUploadError::LimitExceeded(_) => Response::error(413, &msg, store_put_bytes, true),
        ContextUploadError::NotFound(_) => Response::error(404, &msg, store_put_bytes, false),
        ContextUploadError::Image(ImageError::Io(_))
        | ContextUploadError::Blob(BlobError::Io(_)) => {
            Response::error(500, "internal storage error", store_put_bytes, false)
        }
        ContextUploadError::Image(_) => Response::error(400, &msg, store_put_bytes, false),
        ContextUploadError::Blob(_) => Response::error(500, &msg, store_put_bytes, false),
        ContextUploadError::Io(_) => Response::error(400, &msg, store_put_bytes, true),
    }
}

// ---------------------------------------------------------------------------
// Strict HTTP/1.1 Request Head Parser
// ---------------------------------------------------------------------------

fn read_request_head(reader: &mut BufReader<TcpStream>) -> Result<ParsedRequest, HeaderParseError> {
    let mut budget = MAX_HTTP_HEADER_BYTES;
    let req_line = match read_crlf_line(reader, &mut budget, true, false)? {
        Some(line) => line,
        None => return Err(HeaderParseError::CleanEof),
    };
    let req_str = std::str::from_utf8(&req_line).map_err(|_| HeaderParseError::BadRequest {
        message: "request line is not valid UTF-8".into(),
        is_head: false,
    })?;
    let is_head = req_str.starts_with("HEAD ");
    let bad = |message: String| HeaderParseError::BadRequest { message, is_head };

    let mut parts = req_str.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty() && s.bytes().all(is_tchar))
        .ok_or_else(|| bad("malformed HTTP method".into()))?;
    let path = parts
        .next()
        .filter(|s| s.starts_with('/'))
        .ok_or_else(|| bad("malformed request target".into()))?;
    let version = parts
        .next()
        .ok_or_else(|| bad("missing HTTP version".into()))?;
    if parts.next().is_some() {
        return Err(bad("unexpected extra tokens in request line".into()));
    }

    let mut close_after = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => {
            return Err(bad(format!("unsupported HTTP version {version:?}")));
        }
    };

    let mut header_count = 0usize;
    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut expect_continue = false;
    let mut content_encoding: Option<String> = None;

    loop {
        let Some(line) = read_crlf_line(reader, &mut budget, false, is_head)? else {
            return Err(HeaderParseError::Io);
        };
        if line.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HTTP_HEADERS {
            return Err(bad(format!(
                "request exceeds maximum of {MAX_HTTP_HEADERS} headers"
            )));
        }

        let line_str =
            std::str::from_utf8(&line).map_err(|_| bad("header line is not valid UTF-8".into()))?;
        let Some((raw_name, raw_val)) = line_str.split_once(':') else {
            return Err(bad("malformed header line (missing ':')".into()));
        };
        if raw_name.is_empty() || !raw_name.bytes().all(is_tchar) {
            return Err(bad("invalid header name".into()));
        }
        let val = raw_val.trim_matches(|c| c == ' ' || c == '\t');
        if val.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(bad("invalid control character in header value".into()));
        }

        if raw_name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(bad("duplicate Content-Length header".into()));
            }
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad("malformed Content-Length header".into()));
            }
            let len = val
                .parse::<u64>()
                .map_err(|_| bad("Content-Length value overflows u64".into()))?;
            content_length = Some(len);
        } else if raw_name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked {
                return Err(bad("duplicate Transfer-Encoding header".into()));
            }
            if val.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                return Err(bad(format!("unsupported Transfer-Encoding {val:?}")));
            }
        } else if raw_name.eq_ignore_ascii_case("connection") {
            for tok in val.split(',').map(str::trim) {
                if tok.eq_ignore_ascii_case("close") {
                    close_after = true;
                } else if tok.eq_ignore_ascii_case("keep-alive") && version == "HTTP/1.0" {
                    close_after = false;
                }
            }
        } else if raw_name.eq_ignore_ascii_case("expect") {
            if val.eq_ignore_ascii_case("100-continue") {
                expect_continue = true;
            } else {
                return Err(bad(format!("unsupported Expect header {val:?}")));
            }
        } else if raw_name.eq_ignore_ascii_case("content-encoding") {
            if content_encoding.is_some() {
                return Err(bad("duplicate Content-Encoding header".into()));
            }
            let lowered = val.to_ascii_lowercase();
            if !matches!(lowered.as_str(), "zstd" | "identity") {
                return Err(bad(format!(
                    "unsupported Content-Encoding {val:?} (only \"zstd\" and \"identity\" are supported)"
                )));
            }
            content_encoding = Some(lowered);
        }
    }

    if chunked && content_length.is_some() {
        return Err(bad(
            "request must not carry both Content-Length and Transfer-Encoding".into(),
        ));
    }

    let framing = if chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        if len == 0 {
            BodyFraming::Empty
        } else {
            BodyFraming::ContentLength(len)
        }
    } else {
        BodyFraming::Empty
    };

    Ok(ParsedRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        framing,
        close_after,
        expect_continue,
        content_encoding,
    })
}

fn read_crlf_line(
    reader: &mut BufReader<TcpStream>,
    budget: &mut usize,
    allow_clean_eof: bool,
    is_head: bool,
) -> Result<Option<Vec<u8>>, HeaderParseError> {
    let mut line = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(HeaderParseError::Io),
        };
        if buf.is_empty() {
            if allow_clean_eof && line.is_empty() {
                return Ok(None);
            }
            return Err(HeaderParseError::Io);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if take > *budget {
                return Err(HeaderParseError::BadRequest {
                    message: format!("request headers exceed {MAX_HTTP_HEADER_BYTES} byte limit"),
                    is_head,
                });
            }
            *budget -= take;
            line.extend_from_slice(&buf[..pos]);
            reader.consume(take);
            if line.pop() != Some(b'\r') {
                return Err(HeaderParseError::BadRequest {
                    message: "HTTP line missing CRLF terminator".into(),
                    is_head,
                });
            }
            if line.contains(&b'\r') {
                return Err(HeaderParseError::BadRequest {
                    message: "bare CR inside HTTP header line".into(),
                    is_head,
                });
            }
            return Ok(Some(line));
        }
        let avail = buf.len();
        if avail > *budget {
            return Err(HeaderParseError::BadRequest {
                message: format!("request headers exceed {MAX_HTTP_HEADER_BYTES} byte limit"),
                is_head,
            });
        }
        *budget -= avail;
        line.extend_from_slice(buf);
        reader.consume(avail);
    }
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

// ---------------------------------------------------------------------------
// Streaming Request Body Reader (`Content-Length` and `Transfer-Encoding: chunked`)
// ---------------------------------------------------------------------------

enum BodyError {
    LimitExceeded(String),
    Malformed(String),
    Io(String),
}

enum ChunkState {
    SizeLine,
    Data(u64),
    DataCrlf,
    Done,
}

enum BodyKind<'a, R> {
    Empty,
    Fixed {
        reader: &'a mut BufReader<R>,
        remaining: u64,
    },
    Chunked {
        reader: &'a mut BufReader<R>,
        state: ChunkState,
        max_bytes: u64,
        total_read: u64,
    },
}

struct BodyReader<'a, R> {
    kind: BodyKind<'a, R>,
    error: Option<BodyError>,
}

impl<'a, R: Read> BodyReader<'a, R> {
    fn new(reader: &'a mut BufReader<R>, framing: BodyFraming, max_bytes: u64) -> Self {
        let kind = match framing {
            BodyFraming::Empty => BodyKind::Empty,
            BodyFraming::ContentLength(remaining) => BodyKind::Fixed { reader, remaining },
            BodyFraming::Chunked => BodyKind::Chunked {
                reader,
                state: ChunkState::SizeLine,
                max_bytes,
                total_read: 0,
            },
        };
        Self { kind, error: None }
    }

    fn is_eof(&self) -> bool {
        match &self.kind {
            BodyKind::Empty => true,
            BodyKind::Fixed { remaining, .. } => *remaining == 0,
            BodyKind::Chunked { state, .. } => matches!(state, ChunkState::Done),
        }
    }

    fn error(&self) -> Option<&BodyError> {
        self.error.as_ref()
    }
}

impl<R: Read> Read for BodyReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.error.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "body stream already failed",
            ));
        }

        match &mut self.kind {
            BodyKind::Empty => Ok(0),
            BodyKind::Fixed { reader, remaining } => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let want = out
                    .len()
                    .min(usize::try_from(*remaining).unwrap_or(usize::MAX));
                match reader.read(&mut out[..want]) {
                    Ok(0) => {
                        let msg = format!(
                            "unexpected EOF in request body ({} bytes remaining)",
                            *remaining
                        );
                        self.error = Some(BodyError::Io(msg.clone()));
                        Err(io::Error::new(io::ErrorKind::UnexpectedEof, msg))
                    }
                    Ok(n) => {
                        *remaining -= n as u64;
                        Ok(n)
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => self.read(out),
                    Err(e) => {
                        self.error = Some(BodyError::Io(format!("request body I/O error: {e}")));
                        Err(e)
                    }
                }
            }
            BodyKind::Chunked {
                reader,
                state,
                max_bytes,
                total_read,
            } => loop {
                match state {
                    ChunkState::Done => return Ok(0),
                    ChunkState::SizeLine => {
                        let line = match read_chunk_line(reader, MAX_CHUNK_LINE_BYTES) {
                            Ok(l) => l,
                            Err(be) => {
                                let io_err = body_err_to_io(&be);
                                self.error = Some(be);
                                return Err(io_err);
                            }
                        };
                        let line_str = match std::str::from_utf8(&line) {
                            Ok(s) => s,
                            Err(_) => {
                                let msg = "non-UTF-8 chunk size line".to_owned();
                                self.error = Some(BodyError::Malformed(msg.clone()));
                                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
                            }
                        };
                        let size_str = match parse_chunk_size_hex(line_str) {
                            Ok(s) => s,
                            Err(msg) => {
                                self.error = Some(BodyError::Malformed(msg.clone()));
                                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
                            }
                        };
                        let chunk_len = match u64::from_str_radix(size_str, 16) {
                            Ok(n) => n,
                            Err(_) => {
                                let msg = "chunk size overflows u64".to_owned();
                                self.error = Some(BodyError::Malformed(msg.clone()));
                                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
                            }
                        };
                        if chunk_len == 0 {
                            if let Err(be) = consume_chunk_trailers(reader) {
                                let io_err = body_err_to_io(&be);
                                self.error = Some(be);
                                return Err(io_err);
                            }
                            *state = ChunkState::Done;
                            return Ok(0);
                        }
                        let next_total = total_read.checked_add(chunk_len);
                        if next_total.is_none_or(|t| t > *max_bytes) {
                            let msg = format!(
                                "chunked request body exceeds maximum of {max_bytes} bytes"
                            );
                            self.error = Some(BodyError::LimitExceeded(msg.clone()));
                            return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
                        }
                        *state = ChunkState::Data(chunk_len);
                    }
                    ChunkState::Data(rem) => {
                        let want = out.len().min(usize::try_from(*rem).unwrap_or(usize::MAX));
                        match reader.read(&mut out[..want]) {
                            Ok(0) => {
                                let msg = "unexpected EOF inside chunk data".to_owned();
                                self.error = Some(BodyError::Io(msg.clone()));
                                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, msg));
                            }
                            Ok(n) => {
                                *rem -= n as u64;
                                *total_read += n as u64;
                                if *rem == 0 {
                                    *state = ChunkState::DataCrlf;
                                }
                                return Ok(n);
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                self.error =
                                    Some(BodyError::Io(format!("chunked body I/O error: {e}")));
                                return Err(e);
                            }
                        }
                    }
                    ChunkState::DataCrlf => {
                        let mut crlf = [0u8; 2];
                        if let Err(e) = reader.read_exact(&mut crlf) {
                            let msg = format!("truncated chunk terminator: {e}");
                            self.error = Some(BodyError::Io(msg));
                            return Err(e);
                        }
                        if crlf != *b"\r\n" {
                            let msg = "missing CRLF after chunk payload".to_owned();
                            self.error = Some(BodyError::Malformed(msg.clone()));
                            return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
                        }
                        *state = ChunkState::SizeLine;
                    }
                }
            },
        }
    }
}

fn parse_chunk_size_hex(line: &str) -> Result<&str, String> {
    let (before_ext, has_ext) = match line.split_once(';') {
        Some((before, _)) => (before, true),
        None => (line, false),
    };
    let hex_len = before_ext.bytes().take_while(u8::is_ascii_hexdigit).count();
    if hex_len == 0 {
        return Err(format!("malformed chunk size {before_ext:?}"));
    }
    let trailing = &before_ext[hex_len..];
    if has_ext {
        if !trailing.bytes().all(|b| b == b' ' || b == b'\t') {
            return Err(format!("malformed chunk size {before_ext:?}"));
        }
    } else if !trailing.is_empty() {
        return Err(format!("malformed chunk size {before_ext:?}"));
    }
    Ok(&before_ext[..hex_len])
}

fn read_chunk_line<R: Read>(
    reader: &mut BufReader<R>,
    max_len: usize,
) -> Result<Vec<u8>, BodyError> {
    let mut line = Vec::new();
    let mut budget = max_len;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BodyError::Io(format!("chunk line I/O error: {e}"))),
        };
        if buf.is_empty() {
            return Err(BodyError::Io("unexpected EOF reading chunk line".into()));
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if take > budget {
                return Err(BodyError::Malformed(
                    "chunk header line exceeds maximum length".into(),
                ));
            }
            line.extend_from_slice(&buf[..pos]);
            reader.consume(take);
            if line.pop() != Some(b'\r') {
                return Err(BodyError::Malformed(
                    "chunk header line missing CRLF".into(),
                ));
            }
            if line.contains(&b'\r') {
                return Err(BodyError::Malformed("bare CR inside chunk line".into()));
            }
            return Ok(line);
        }
        let avail = buf.len();
        if avail > budget {
            return Err(BodyError::Malformed(
                "chunk header line exceeds maximum length".into(),
            ));
        }
        budget -= avail;
        line.extend_from_slice(buf);
        reader.consume(avail);
    }
}

fn consume_chunk_trailers<R: Read>(reader: &mut BufReader<R>) -> Result<(), BodyError> {
    let mut budget = MAX_HTTP_HEADER_BYTES;
    loop {
        let line = read_chunk_line(reader, budget)?;
        if line.is_empty() {
            return Ok(());
        }
        budget = budget.saturating_sub(line.len() + 2);
        if budget == 0 {
            return Err(BodyError::Malformed(
                "chunked trailers exceed maximum header size".into(),
            ));
        }
    }
}

fn body_err_to_io(err: &BodyError) -> io::Error {
    match err {
        BodyError::LimitExceeded(msg) | BodyError::Malformed(msg) => {
            io::Error::new(io::ErrorKind::InvalidData, msg.clone())
        }
        BodyError::Io(msg) => io::Error::new(io::ErrorKind::UnexpectedEof, msg.clone()),
    }
}

fn write_response(stream: &mut TcpStream, resp: &Response, close: bool) -> io::Result<()> {
    let cpu_us = process_cpu_us();
    let conn = if close { "close" } else { "keep-alive" };
    let head = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: {}\r\n\
         x-rvisor-cpu-us: {}\r\n\
         x-rvisor-store-put-bytes: {}\r\n\
         \r\n",
        resp.status,
        status_reason(resp.status),
        resp.body.len(),
        conn,
        cpu_us,
        resp.store_put_bytes,
    );
    stream.write_all(head.as_bytes())?;
    if !resp.body.is_empty() {
        stream.write_all(resp.body.as_bytes())?;
    }
    stream.flush()
}
