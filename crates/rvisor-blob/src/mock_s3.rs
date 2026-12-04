//! Embedded, latency-injected S3-compatible mock HTTP server (`MockS3Server`).
//!
//! Designed as a public test utility for `rvisor-blob` and downstream crates (M4 pager,
//! M5 registry/GC, M9 volumes). Binds strictly to `127.0.0.1:0` (ephemeral port) and
//! terminates its listener and worker threads cleanly on [`Drop`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::hash::sha256_single;
use crate::key::hex_encode;
use crate::s3::{iter_xml_blocks, normalize_etag, parse_xml_tag, xml_escape};
use crate::sigv4::{
    S3Credentials, format_http_date, format_iso8601_utc_ms, md5, parse_authorization_header,
    uri_decode, verify_request_signature,
};
use crate::tiered::now_unix_ms_with_offset;

#[derive(Clone, Debug)]
struct MockObjectVersion {
    version_id: Option<String>,
    etag: String,
    data: Vec<u8>,
    last_modified_unix_ms: u64,
}

#[derive(Debug)]
struct MockBucket {
    versioned: bool,
    lifecycle_xml: Option<String>,
    /// Map from object key to chronological list of versions (last entry is latest).
    objects: HashMap<String, Vec<MockObjectVersion>>,
}

#[derive(Debug)]
struct MockMultipartUpload {
    bucket: String,
    key: String,
    parts: BTreeMap<u32, (String, Vec<u8>)>,
}

struct MockS3State {
    buckets: RwLock<HashMap<String, MockBucket>>,
    multipart_uploads: RwLock<HashMap<String, MockMultipartUpload>>,
    next_version: AtomicU64,
    next_upload_id: AtomicU64,
    latency_ns: AtomicU64,
    clock_offset_ms: AtomicI64,
    require_auth: AtomicBool,
    credentials: RwLock<HashMap<String, S3Credentials>>,
    max_list_keys: AtomicUsize,
    chunked_responses: AtomicBool,
    request_count: AtomicU64,
    shutdown: AtomicBool,
}

/// Embedded S3-compatible HTTP/1.1 mock server for testing S3 backends, GC races, tiered
/// caching, latency injection, and BYOB pinning.
///
/// Automatically binds `127.0.0.1:0` and shuts down cleanly on [`Drop`].
pub struct MockS3Server {
    addr: SocketAddr,
    state: Arc<MockS3State>,
    accept_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for MockS3Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockS3Server")
            .field("addr", &self.addr)
            .field("request_count", &self.request_count())
            .finish()
    }
}

impl MockS3Server {
    /// Start a new mock S3 server bound to `127.0.0.1:0`.
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let state = Arc::new(MockS3State {
            buckets: RwLock::new(HashMap::new()),
            multipart_uploads: RwLock::new(HashMap::new()),
            next_version: AtomicU64::new(1),
            next_upload_id: AtomicU64::new(1),
            latency_ns: AtomicU64::new(0),
            clock_offset_ms: AtomicI64::new(0),
            require_auth: AtomicBool::new(false),
            credentials: RwLock::new(HashMap::new()),
            max_list_keys: AtomicUsize::new(1000),
            chunked_responses: AtomicBool::new(false),
            request_count: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        });

        let thread_state = Arc::clone(&state);
        let accept_thread = thread::Builder::new()
            .name(format!("mock-s3-{}", addr.port()))
            .spawn(move || accept_loop(listener, thread_state))?;

        Ok(Self {
            addr,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    /// Start a new mock S3 server with one pre-created bucket.
    pub fn start_with_bucket(bucket: impl Into<String>, versioned: bool) -> io::Result<Self> {
        let server = Self::start()?;
        server.create_bucket(bucket, versioned);
        Ok(server)
    }

    /// Bound ephemeral socket address (`127.0.0.1:<port>`).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// HTTP endpoint URL (`http://127.0.0.1:<port>`).
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Create (or reset) a bucket with the specified `versioned` setting.
    pub fn create_bucket(&self, name: impl Into<String>, versioned: bool) {
        self.state
            .buckets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                name.into(),
                MockBucket {
                    versioned,
                    lifecycle_xml: None,
                    objects: HashMap::new(),
                },
            );
    }

    /// Return whether `bucket` currently has versioning enabled (`None` if bucket does not exist).
    pub fn is_bucket_versioned(&self, bucket: &str) -> Option<bool> {
        self.state
            .buckets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(bucket)
            .map(|b| b.versioned)
    }

    /// Configure artificial per-request latency injected before responding.
    pub fn set_latency(&self, latency: Duration) {
        let ns = u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX);
        self.state.latency_ns.store(ns, Ordering::Relaxed);
    }

    /// Configure a clock offset (in milliseconds) applied to `Last-Modified` timestamps
    /// (useful for testing GC grace windows without sleeping).
    pub fn set_clock_offset_ms(&self, offset_ms: i64) {
        self.state
            .clock_offset_ms
            .store(offset_ms, Ordering::Relaxed);
    }

    /// Require AWS SigV4 `Authorization` header presence (and cryptographic signature
    /// verification whenever credentials have been registered via [`Self::add_credentials`]).
    pub fn set_require_auth(&self, require: bool) {
        self.state.require_auth.store(require, Ordering::Relaxed);
    }

    /// Register valid SigV4 credentials checked when `require_auth` is enabled.
    pub fn add_credentials(&self, creds: S3Credentials) {
        self.state
            .credentials
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(creds.access_key_id.clone(), creds);
    }

    /// Override the maximum keys returned per `ListObjectsV2` / `ListObjectVersions` page
    /// (useful for forcing multi-page pagination in tests).
    pub fn set_max_list_keys(&self, max_keys: usize) {
        self.state
            .max_list_keys
            .store(max_keys.max(1), Ordering::Relaxed);
    }

    /// Enable or disable `Transfer-Encoding: chunked` on response bodies (for testing
    /// chunked HTTP/1.1 decoding).
    pub fn set_chunked_responses(&self, enabled: bool) {
        self.state
            .chunked_responses
            .store(enabled, Ordering::Relaxed);
    }

    /// Total HTTP requests handled since start (or last [`Self::reset_request_count`]).
    pub fn request_count(&self) -> u64 {
        self.state.request_count.load(Ordering::Relaxed)
    }

    /// Reset the handled HTTP request counter to zero.
    pub fn reset_request_count(&self) {
        self.state.request_count.store(0, Ordering::Relaxed);
    }

    /// Directly insert or overwrite an object in `bucket` without going over HTTP.
    ///
    /// Returns `(etag, version_id)` if `bucket` exists, or `None` if the bucket does not exist.
    pub fn put_raw_object(
        &self,
        bucket: &str,
        key: impl Into<String>,
        data: Vec<u8>,
    ) -> Option<(String, Option<String>)> {
        let mut buckets = self
            .state
            .buckets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let b = buckets.get_mut(bucket)?;
        let etag = compute_etag(&data);
        let ts = now_unix_ms_with_offset(self.state.clock_offset_ms.load(Ordering::Relaxed));
        let version_id = if b.versioned {
            let v = self.state.next_version.fetch_add(1, Ordering::Relaxed);
            Some(format!("v{v}"))
        } else {
            None
        };
        let entry = MockObjectVersion {
            version_id: version_id.clone(),
            etag: etag.clone(),
            data,
            last_modified_unix_ms: ts,
        };
        let versions = b.objects.entry(key.into()).or_default();
        if b.versioned {
            versions.push(entry);
        } else {
            versions.clear();
            versions.push(entry);
        }
        Some((etag, version_id))
    }

    /// Return how many versions are currently stored for `key` in `bucket`.
    pub fn version_count(&self, bucket: &str, key: &str) -> usize {
        self.state
            .buckets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(bucket)
            .and_then(|b| b.objects.get(key))
            .map_or(0, Vec::len)
    }

    /// Return the number of currently active (in-progress) multipart uploads.
    pub fn active_multipart_uploads(&self) -> usize {
        self.state
            .multipart_uploads
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.state.shutdown.store(true, Ordering::SeqCst);
        // Wake blocking `TcpListener::accept` immediately.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(500));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(listener: TcpListener, state: Arc<MockS3State>) {
    let workers: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

    for incoming in listener.incoming() {
        if state.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            if state.shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };

        // Reap finished connection worker threads periodically so long-lived test servers
        // don't accumulate completed handles.
        {
            let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            while i < guard.len() {
                if guard[i].is_finished() {
                    let h = guard.swap_remove(i);
                    let _ = h.join();
                } else {
                    i += 1;
                }
            }
        }

        let conn_state = Arc::clone(&state);
        if let Ok(handle) = thread::Builder::new()
            .name("mock-s3-conn".into())
            .spawn(move || {
                let _ = handle_connection(stream, &conn_state);
            })
        {
            workers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(handle);
        }
    }

    // Wait for all active connection handlers before exiting accept thread.
    let remaining = std::mem::take(&mut *workers.lock().unwrap_or_else(|e| e.into_inner()));
    for handle in remaining {
        let _ = handle.join();
    }
}

struct ParsedHttpRequest {
    method: String,
    raw_path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct MockHttpResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    suppress_body: bool,
}

impl MockHttpResponse {
    fn simple(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: body.into(),
            suppress_body: false,
        }
    }

    fn xml_error(status: u16, reason: &'static str, code: &str, message: &str) -> Self {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{}</Code><Message>{}</Message></Error>",
            xml_escape(code),
            xml_escape(message)
        );
        Self {
            status,
            reason,
            headers: vec![("Content-Type".into(), "application/xml".into())],
            body: xml.into_bytes(),
            suppress_body: false,
        }
    }
}

fn handle_connection(stream: TcpStream, state: &MockS3State) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let mut write_stream = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let Some(req) = read_http_request(&mut reader)? else {
        return Ok(());
    };

    state.request_count.fetch_add(1, Ordering::Relaxed);

    let latency_ns = state.latency_ns.load(Ordering::Relaxed);
    if latency_ns > 0 {
        thread::sleep(Duration::from_nanos(latency_ns));
    }

    let mut resp = dispatch_request(&req, state);
    if req.method.eq_ignore_ascii_case("HEAD") || resp.status == 204 {
        resp.suppress_body = true;
    }

    let use_chunked = state.chunked_responses.load(Ordering::Relaxed)
        && !resp.suppress_body
        && !resp.body.is_empty();

    write_http_response(&mut write_stream, &resp, use_chunked)
}

fn read_http_request(reader: &mut BufReader<TcpStream>) -> io::Result<Option<ParsedHttpRequest>> {
    let mut first_line = String::new();
    let n = reader.read_line(&mut first_line)?;
    if n == 0 {
        return Ok(None);
    }
    let line = first_line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        return Ok(None);
    };

    let (encoded_path, encoded_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let raw_path = uri_decode(encoded_path).unwrap_or_else(|_| encoded_path.to_owned());
    let mut query = Vec::new();
    if let Some(qs) = encoded_query {
        for pair in qs.split('&').filter(|s| !s.is_empty()) {
            let (ek, ev) = pair.split_once('=').unwrap_or((pair, ""));
            let k = uri_decode(ek).unwrap_or_else(|_| ek.to_owned());
            let v = uri_decode(ev).unwrap_or_else(|_| ev.to_owned());
            query.push((k, v));
        }
    }

    let mut headers = Vec::new();
    loop {
        let mut hline = String::new();
        let read = reader.read_line(&mut hline)?;
        if read == 0 {
            break;
        }
        let trimmed = hline.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }

    let body = if let Some(cl_str) = req_header(&headers, "content-length") {
        let cl: usize = cl_str.parse().unwrap_or(0);
        let mut buf = vec![0u8; cl];
        if cl > 0 {
            reader.read_exact(&mut buf)?;
        }
        buf
    } else {
        Vec::new()
    };

    Ok(Some(ParsedHttpRequest {
        method: method.to_ascii_uppercase(),
        raw_path,
        query,
        headers,
        body,
    }))
}

fn write_http_response(
    stream: &mut TcpStream,
    resp: &MockHttpResponse,
    chunked: bool,
) -> io::Result<()> {
    let mut head = Vec::with_capacity(256);
    write!(head, "HTTP/1.1 {} {}\r\n", resp.status, resp.reason)?;
    head.extend_from_slice(b"Connection: close\r\n");

    let has_content_length = resp
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    for (k, v) in &resp.headers {
        if chunked && k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        write!(head, "{k}: {v}\r\n")?;
    }

    if chunked {
        head.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
        stream.write_all(&head)?;
        // Split response across multiple chunks to exercise multi-chunk decoding.
        let chunk_size = (resp.body.len() / 3).clamp(1, 4096);
        for chunk in resp.body.chunks(chunk_size) {
            write!(stream, "{:x}\r\n", chunk.len())?;
            stream.write_all(chunk)?;
            stream.write_all(b"\r\n")?;
        }
        stream.write_all(b"0\r\n\r\n")?;
    } else {
        if !has_content_length && resp.status != 204 {
            write!(head, "Content-Length: {}\r\n", resp.body.len())?;
        }
        head.extend_from_slice(b"\r\n");
        stream.write_all(&head)?;
        if !resp.suppress_body && !resp.body.is_empty() {
            stream.write_all(&resp.body)?;
        }
    }
    stream.flush()
}

fn dispatch_request(req: &ParsedHttpRequest, state: &MockS3State) -> MockHttpResponse {
    if state.require_auth.load(Ordering::Relaxed)
        && let Some(err_resp) = verify_auth(req, state)
    {
        return err_resp;
    }

    // Handle `PUT /<bucket>` bucket creation before checking whether the bucket already exists.
    if req.method == "PUT"
        && req.query.is_empty()
        && req_header(&req.headers, "x-amz-copy-source").is_none()
    {
        let trimmed = req.raw_path.trim_start_matches('/').trim_end_matches('/');
        if !trimmed.is_empty() && !trimmed.contains('/') {
            let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
            buckets
                .entry(trimmed.to_owned())
                .or_insert_with(|| MockBucket {
                    versioned: false,
                    lifecycle_xml: None,
                    objects: HashMap::new(),
                });
            return MockHttpResponse {
                status: 200,
                reason: "OK",
                headers: vec![("Location".into(), format!("/{trimmed}"))],
                body: Vec::new(),
                suppress_body: false,
            };
        }
    }

    let Some((bucket_name, key)) = resolve_bucket_and_key(req, state) else {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchBucket",
            "The specified bucket does not exist",
        );
    };

    match req.method.as_str() {
        "PUT" => {
            if key.is_empty() {
                if req.query.iter().any(|(k, _)| k == "versioning") {
                    return handle_put_bucket_versioning(&bucket_name, req, state);
                }
                if req.query.iter().any(|(k, _)| k == "lifecycle") {
                    return handle_put_bucket_lifecycle(&bucket_name, req, state);
                }
            }
            if !key.is_empty()
                && query_param(&req.query, "uploadId").is_some()
                && query_param(&req.query, "partNumber").is_some()
            {
                return handle_upload_part(&bucket_name, &key, req, state);
            }
            if req_header(&req.headers, "x-amz-copy-source").is_some() {
                return handle_copy_object(&bucket_name, &key, req, state);
            }
            handle_put(&bucket_name, &key, req, state)
        }
        "GET" => {
            if key.is_empty() {
                if query_param(&req.query, "list-type") == Some("2") {
                    return handle_list_v2(&bucket_name, req, state);
                }
                if req.query.iter().any(|(k, _)| k == "versions") {
                    return handle_list_versions(&bucket_name, req, state);
                }
                if req.query.iter().any(|(k, _)| k == "lifecycle") {
                    return handle_get_bucket_lifecycle(&bucket_name, state);
                }
            }
            handle_get_or_head(&bucket_name, &key, req, state, false)
        }
        "HEAD" => handle_get_or_head(&bucket_name, &key, req, state, true),
        "DELETE" => {
            if !key.is_empty() && query_param(&req.query, "uploadId").is_some() {
                return handle_abort_multipart(&bucket_name, &key, req, state);
            }
            handle_delete(&bucket_name, &key, req, state)
        }
        "POST" if key.is_empty() && req.query.iter().any(|(k, _)| k == "delete") => {
            handle_delete_objects(&bucket_name, req, state)
        }
        "POST" if !key.is_empty() && req.query.iter().any(|(k, _)| k == "uploads") => {
            handle_create_multipart(&bucket_name, &key, state)
        }
        "POST" if !key.is_empty() && query_param(&req.query, "uploadId").is_some() => {
            handle_complete_multipart(&bucket_name, &key, req, state)
        }
        _ => MockHttpResponse::xml_error(
            405,
            "Method Not Allowed",
            "MethodNotAllowed",
            "Unsupported HTTP method",
        ),
    }
}

fn verify_auth(req: &ParsedHttpRequest, state: &MockS3State) -> Option<MockHttpResponse> {
    let Some(auth) = req_header(&req.headers, "authorization") else {
        return Some(MockHttpResponse::xml_error(
            403,
            "Forbidden",
            "AccessDenied",
            "Missing Authorization header",
        ));
    };
    let Some(parsed) = parse_authorization_header(auth) else {
        return Some(MockHttpResponse::xml_error(
            403,
            "Forbidden",
            "AuthorizationHeaderMalformed",
            "Malformed AWS4-HMAC-SHA256 Authorization header",
        ));
    };
    if req_header(&req.headers, "x-amz-date").is_none()
        || req_header(&req.headers, "x-amz-content-sha256").is_none()
    {
        return Some(MockHttpResponse::xml_error(
            403,
            "Forbidden",
            "AccessDenied",
            "Missing required x-amz-date or x-amz-content-sha256 header",
        ));
    }

    let creds_guard = state.credentials.read().unwrap_or_else(|e| e.into_inner());
    if !creds_guard.is_empty() {
        let Some(creds) = creds_guard.get(&parsed.access_key_id) else {
            return Some(MockHttpResponse::xml_error(
                403,
                "Forbidden",
                "InvalidAccessKeyId",
                "Unknown access key ID",
            ));
        };
        if !verify_request_signature(
            &req.method,
            &req.raw_path,
            &req.query,
            &req.headers,
            &req.body,
            creds,
        ) {
            return Some(MockHttpResponse::xml_error(
                403,
                "Forbidden",
                "SignatureDoesNotMatch",
                "Calculated SigV4 signature does not match",
            ));
        }
    }
    None
}

fn resolve_bucket_and_key(
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> Option<(String, String)> {
    let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
    let trimmed = req.raw_path.trim_start_matches('/');
    let (first, rest) = match trimmed.split_once('/') {
        Some((b, k)) => (b, k),
        None => (trimmed, ""),
    };
    if !first.is_empty() && buckets.contains_key(first) {
        return Some((first.to_owned(), rest.to_owned()));
    }

    // Fallback: virtual-hosted-style `<bucket>.<host>`.
    if let Some(host) = req_header(&req.headers, "host") {
        let host_no_port = host.split(':').next().unwrap_or(host);
        if let Some((candidate, _)) = host_no_port.split_once('.')
            && buckets.contains_key(candidate)
        {
            return Some((candidate.to_owned(), trimmed.to_owned()));
        }
    }
    None
}

fn handle_put_bucket_versioning(
    bucket_name: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let Ok(xml) = std::str::from_utf8(&req.body) else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "VersioningConfiguration body is not valid UTF-8",
        );
    };
    let enabled = match parse_xml_tag(xml, "Status").as_deref() {
        Some("Enabled") => true,
        Some("Suspended") => false,
        _ => {
            return MockHttpResponse::xml_error(
                400,
                "Bad Request",
                "MalformedXML",
                "VersioningConfiguration requires <Status>Enabled|Suspended</Status>",
            );
        }
    };
    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };
    bucket.versioned = enabled;
    MockHttpResponse::simple(200, "OK", Vec::new())
}

fn handle_put_bucket_lifecycle(
    bucket_name: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    if let Some(sent_md5) = req_header(&req.headers, "content-md5") {
        let expected_md5 = rvisor_common::base64::encode_std(&md5(&req.body));
        if sent_md5.trim() != expected_md5 {
            return MockHttpResponse::xml_error(
                400,
                "Bad Request",
                "BadDigest",
                "The Content-MD5 you specified did not match what we received.",
            );
        }
    }
    let Ok(xml) = std::str::from_utf8(&req.body) else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "LifecycleConfiguration body is not valid UTF-8",
        );
    };
    if !xml.contains("LifecycleConfiguration") {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "Expected <LifecycleConfiguration> root element",
        );
    }
    for exp_block in iter_xml_blocks(xml, "Expiration") {
        let has_expired_dm = exp_block.contains("<ExpiredObjectDeleteMarker>");
        let has_days_or_date = exp_block.contains("<Days>") || exp_block.contains("<Date>");
        if has_expired_dm && has_days_or_date {
            return MockHttpResponse::xml_error(
                400,
                "Bad Request",
                "InvalidArgument",
                "ExpiredObjectDeleteMarker cannot be specified with Days or Date in the same Expiration element",
            );
        }
    }
    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };
    bucket.lifecycle_xml = Some(xml.to_owned());
    MockHttpResponse::simple(200, "OK", Vec::new())
}

fn handle_get_bucket_lifecycle(bucket_name: &str, state: &MockS3State) -> MockHttpResponse {
    let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };
    let Some(xml) = &bucket.lifecycle_xml else {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchLifecycleConfiguration",
            "The lifecycle configuration does not exist.",
        );
    };
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("Content-Type".into(), "application/xml".into())],
        body: xml.as_bytes().to_vec(),
        suppress_body: false,
    }
}

fn handle_copy_object(
    dst_bucket_name: &str,
    dst_key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    if dst_key.is_empty() {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidRequest",
            "CopyObject requires a non-empty destination key",
        );
    }
    let Some(raw_source) = req_header(&req.headers, "x-amz-copy-source") else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidArgument",
            "Missing x-amz-copy-source header",
        );
    };

    let (source_path, source_query) = match raw_source.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_source, None),
    };
    let trimmed = source_path.trim_start_matches('/');
    let Some((enc_src_bucket, enc_src_key)) = trimmed.split_once('/') else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidArgument",
            "x-amz-copy-source must be formatted as /<bucket>/<key>",
        );
    };
    let src_bucket_name = uri_decode(enc_src_bucket).unwrap_or_else(|_| enc_src_bucket.to_owned());
    let src_key = uri_decode(enc_src_key).unwrap_or_else(|_| enc_src_key.to_owned());
    let requested_src_vid = source_query.and_then(|q| {
        q.split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == "versionId")
            .map(|(_, v)| uri_decode(v).unwrap_or_else(|_| v.to_owned()))
    });

    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let (copied_data, copied_etag, src_version_id) = {
        let Some(src_bucket) = buckets.get(&src_bucket_name) else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchBucket",
                "Source bucket does not exist",
            );
        };
        let Some(versions) = src_bucket.objects.get(&src_key) else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchKey",
                "The specified source key does not exist",
            );
        };
        let obj = if let Some(ref vid) = requested_src_vid {
            versions
                .iter()
                .find(|v| v.version_id.as_deref() == Some(vid.as_str()))
        } else {
            versions.last()
        };
        let Some(obj) = obj else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchVersion",
                "The specified source version does not exist",
            );
        };
        (obj.data.clone(), obj.etag.clone(), obj.version_id.clone())
    };

    let Some(dst_bucket) = buckets.get_mut(dst_bucket_name) else {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchBucket",
            "Destination bucket does not exist",
        );
    };
    let ts_ms = now_unix_ms_with_offset(state.clock_offset_ms.load(Ordering::Relaxed));
    let dst_version_id = if dst_bucket.versioned {
        let v = state.next_version.fetch_add(1, Ordering::Relaxed);
        Some(format!("v{v}"))
    } else {
        None
    };
    let entry = MockObjectVersion {
        version_id: dst_version_id.clone(),
        etag: copied_etag.clone(),
        data: copied_data,
        last_modified_unix_ms: ts_ms,
    };
    let dst_versions = dst_bucket.objects.entry(dst_key.to_owned()).or_default();
    if dst_bucket.versioned {
        dst_versions.push(entry);
    } else {
        dst_versions.clear();
        dst_versions.push(entry);
    }

    let iso_ts = format_iso8601_utc_ms(ts_ms);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><ETag>{}</ETag><LastModified>{}</LastModified></CopyObjectResult>",
        xml_escape(&copied_etag),
        iso_ts
    );
    let mut headers = vec![
        ("Content-Type".into(), "application/xml".into()),
        ("Date".into(), format_http_date(ts_ms / 1_000)),
    ];
    if let Some(sv) = src_version_id {
        headers.push(("x-amz-copy-source-version-id".into(), sv));
    }
    if let Some(dv) = dst_version_id {
        headers.push(("x-amz-version-id".into(), dv));
    }
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers,
        body: xml.into_bytes(),
        suppress_body: false,
    }
}

fn handle_put(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    if key.is_empty() {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidRequest",
            "PUT object requires a non-empty key",
        );
    }

    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };

    let etag = compute_etag(&req.body);
    let ts_ms = now_unix_ms_with_offset(state.clock_offset_ms.load(Ordering::Relaxed));
    let version_id = if bucket.versioned {
        let v = state.next_version.fetch_add(1, Ordering::Relaxed);
        Some(format!("v{v}"))
    } else {
        None
    };

    let entry = MockObjectVersion {
        version_id: version_id.clone(),
        etag: etag.clone(),
        data: req.body.clone(),
        last_modified_unix_ms: ts_ms,
    };

    let versions = bucket.objects.entry(key.to_owned()).or_default();
    if bucket.versioned {
        versions.push(entry);
    } else {
        versions.clear();
        versions.push(entry);
    }

    let http_date = format_http_date(ts_ms / 1_000);
    let mut headers = vec![
        ("ETag".into(), etag),
        ("Last-Modified".into(), http_date.clone()),
        ("Date".into(), http_date),
    ];
    if let Some(vid) = version_id {
        headers.push(("x-amz-version-id".into(), vid));
    }
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers,
        body: Vec::new(),
        suppress_body: false,
    }
}

fn handle_get_or_head(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
    is_head: bool,
) -> MockHttpResponse {
    let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };
    let Some(versions) = bucket.objects.get(key) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchKey", "Key not found");
    };

    let obj = if let Some(requested_vid) = query_param(&req.query, "versionId") {
        if bucket.versioned {
            versions
                .iter()
                .find(|v| v.version_id.as_deref() == Some(requested_vid))
        } else if requested_vid == "null" {
            versions.last()
        } else {
            None
        }
    } else {
        versions.last()
    };

    let Some(obj) = obj else {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchVersion",
            "Requested object version does not exist",
        );
    };

    // Enforce conditional If-Match header (ETag pinning for unversioned BYOB buckets).
    if let Some(if_match) = req_header(&req.headers, "if-match") {
        let trimmed = if_match.trim();
        if trimmed != "*" && normalize_etag(trimmed) != normalize_etag(&obj.etag) {
            return MockHttpResponse::xml_error(
                412,
                "Precondition Failed",
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
            );
        }
    }

    let total = obj.data.len();
    let http_date = format_http_date(obj.last_modified_unix_ms / 1_000);
    let mut headers = vec![
        ("ETag".into(), obj.etag.clone()),
        ("Last-Modified".into(), http_date),
        ("Accept-Ranges".into(), "bytes".into()),
    ];
    if let Some(vid) = &obj.version_id {
        headers.push(("x-amz-version-id".into(), vid.clone()));
    }

    if !is_head && let Some(range_hdr) = req_header(&req.headers, "range") {
        let Some((start, end_opt)) = parse_byte_range(range_hdr) else {
            return MockHttpResponse::xml_error(
                416,
                "Range Not Satisfiable",
                "InvalidRange",
                "Malformed Range header",
            );
        };
        if total == 0 || start >= total {
            headers.push(("Content-Range".into(), format!("bytes */{total}")));
            return MockHttpResponse {
                status: 416,
                reason: "Range Not Satisfiable",
                headers,
                body: Vec::new(),
                suppress_body: false,
            };
        }
        let requested_end = end_opt.unwrap_or(total - 1);
        if start > requested_end {
            headers.push(("Content-Range".into(), format!("bytes */{total}")));
            return MockHttpResponse {
                status: 416,
                reason: "Range Not Satisfiable",
                headers,
                body: Vec::new(),
                suppress_body: false,
            };
        }
        let actual_end = requested_end.min(total - 1);
        let slice = obj.data[start..=actual_end].to_vec();
        headers.push((
            "Content-Range".into(),
            format!("bytes {start}-{actual_end}/{total}"),
        ));
        headers.push(("Content-Length".into(), slice.len().to_string()));
        return MockHttpResponse {
            status: 206,
            reason: "Partial Content",
            headers,
            body: slice,
            suppress_body: false,
        };
    }

    headers.push(("Content-Length".into(), total.to_string()));
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers,
        body: if is_head {
            Vec::new()
        } else {
            obj.data.clone()
        },
        suppress_body: is_head,
    }
}

fn handle_delete(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };

    if let Some(target_vid) = query_param(&req.query, "versionId") {
        if !bucket.versioned {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchVersion",
                "Bucket is not versioned",
            );
        }
        let Some(versions) = bucket.objects.get_mut(key) else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchVersion",
                "Object version not found",
            );
        };
        let Some(pos) = versions
            .iter()
            .position(|v| v.version_id.as_deref() == Some(target_vid))
        else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchVersion",
                "Object version not found",
            );
        };
        versions.remove(pos);
        if versions.is_empty() {
            bucket.objects.remove(key);
        }
        return MockHttpResponse {
            status: 204,
            reason: "No Content",
            headers: vec![("x-amz-version-id".into(), target_vid.to_owned())],
            body: Vec::new(),
            suppress_body: true,
        };
    }

    bucket.objects.remove(key);
    MockHttpResponse::simple(204, "No Content", Vec::new())
}

fn handle_delete_objects(
    bucket_name: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let Some(sent_md5) = req_header(&req.headers, "content-md5") else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidRequest",
            "Missing required header for this request: Content-MD5",
        );
    };
    if sent_md5.trim() != rvisor_common::base64::encode_std(&md5(&req.body)) {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "BadDigest",
            "The Content-MD5 you specified did not match what we received.",
        );
    }
    let xml = String::from_utf8_lossy(&req.body);
    let objects = iter_xml_blocks(&xml, "Object");
    if objects.len() > 1000 {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "DeleteObjects accepts at most 1000 keys",
        );
    }
    let quiet = parse_xml_tag(&xml, "Quiet").is_some_and(|q| q.eq_ignore_ascii_case("true"));

    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><DeleteResult>");
    for obj in objects {
        let Some(key) = parse_xml_tag(obj, "Key") else {
            continue;
        };
        let version_id = parse_xml_tag(obj, "VersionId");
        match &version_id {
            Some(vid) => {
                if let Some(versions) = bucket.objects.get_mut(&key) {
                    versions.retain(|v| v.version_id.as_deref().unwrap_or("null") != vid);
                    if versions.is_empty() {
                        bucket.objects.remove(&key);
                    }
                }
            }
            None => {
                bucket.objects.remove(&key);
            }
        }
        if !quiet {
            out.push_str(&format!("<Deleted><Key>{}</Key>", xml_escape(&key)));
            if let Some(vid) = &version_id {
                out.push_str(&format!("<VersionId>{}</VersionId>", xml_escape(vid)));
            }
            out.push_str("</Deleted>");
        }
    }
    out.push_str("</DeleteResult>");
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("Content-Type".into(), "application/xml".into())],
        body: out.into_bytes(),
        suppress_body: false,
    }
}

fn handle_create_multipart(bucket_name: &str, key: &str, state: &MockS3State) -> MockHttpResponse {
    {
        let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
        if !buckets.contains_key(bucket_name) {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchBucket",
                "Bucket not found",
            );
        }
    }
    let id_num = state.next_upload_id.fetch_add(1, Ordering::Relaxed);
    let upload_id = format!("mpu-{id_num}");
    state
        .multipart_uploads
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            upload_id.clone(),
            MockMultipartUpload {
                bucket: bucket_name.to_owned(),
                key: key.to_owned(),
                parts: BTreeMap::new(),
            },
        );
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <InitiateMultipartUploadResult>\
         <Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>\
         </InitiateMultipartUploadResult>",
        xml_escape(bucket_name),
        xml_escape(key),
        xml_escape(&upload_id),
    );
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("Content-Type".into(), "application/xml".into())],
        body: xml.into_bytes(),
        suppress_body: false,
    }
}

fn handle_upload_part(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let Some(upload_id) = query_param(&req.query, "uploadId") else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidArgument",
            "Missing uploadId",
        );
    };
    let Some(part_number) = query_param(&req.query, "partNumber")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&n| (1..=10_000).contains(&n))
    else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidArgument",
            "Invalid partNumber",
        );
    };
    let mut uploads = state
        .multipart_uploads
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let Some(upload) = uploads.get_mut(upload_id) else {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchUpload",
            "The specified multipart upload does not exist",
        );
    };
    if upload.bucket != bucket_name || upload.key != key {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchUpload",
            "Multipart upload bucket or key mismatch",
        );
    }
    let etag = compute_etag(&req.body);
    upload
        .parts
        .insert(part_number, (etag.clone(), req.body.clone()));
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("ETag".into(), etag)],
        body: Vec::new(),
        suppress_body: false,
    }
}

fn handle_complete_multipart(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let Some(upload_id) = query_param(&req.query, "uploadId") else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "InvalidArgument",
            "Missing uploadId",
        );
    };
    let Ok(xml) = std::str::from_utf8(&req.body) else {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "CompleteMultipartUpload body is not UTF-8",
        );
    };
    let mut part_numbers = Vec::new();
    for block in iter_xml_blocks(xml, "Part") {
        let Some(pn) = parse_xml_tag(block, "PartNumber").and_then(|s| s.parse::<u32>().ok())
        else {
            return MockHttpResponse::xml_error(
                400,
                "Bad Request",
                "MalformedXML",
                "Part missing valid PartNumber",
            );
        };
        part_numbers.push(pn);
    }
    if part_numbers.is_empty() {
        return MockHttpResponse::xml_error(
            400,
            "Bad Request",
            "MalformedXML",
            "CompleteMultipartUpload requires at least one Part",
        );
    }

    let upload = {
        let mut uploads = state
            .multipart_uploads
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(u) = uploads.remove(upload_id) else {
            return MockHttpResponse::xml_error(
                404,
                "Not Found",
                "NoSuchUpload",
                "The specified multipart upload does not exist",
            );
        };
        u
    };
    if upload.bucket != bucket_name || upload.key != key {
        return MockHttpResponse::xml_error(
            404,
            "Not Found",
            "NoSuchUpload",
            "Multipart upload bucket or key mismatch",
        );
    }

    let mut combined = Vec::new();
    for pn in &part_numbers {
        let Some((_, data)) = upload.parts.get(pn) else {
            return MockHttpResponse::xml_error(
                400,
                "Bad Request",
                "InvalidPart",
                "One or more of the specified parts could not be found",
            );
        };
        combined.extend_from_slice(data);
    }

    let mut buckets = state.buckets.write().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get_mut(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };

    let etag = compute_etag(&combined);
    let ts_ms = now_unix_ms_with_offset(state.clock_offset_ms.load(Ordering::Relaxed));
    let version_id = if bucket.versioned {
        let v = state.next_version.fetch_add(1, Ordering::Relaxed);
        Some(format!("v{v}"))
    } else {
        None
    };

    let entry = MockObjectVersion {
        version_id: version_id.clone(),
        etag: etag.clone(),
        data: combined,
        last_modified_unix_ms: ts_ms,
    };
    let versions = bucket.objects.entry(key.to_owned()).or_default();
    if bucket.versioned {
        versions.push(entry);
    } else {
        versions.clear();
        versions.push(entry);
    }

    let resp_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <CompleteMultipartUploadResult>\
         <Bucket>{}</Bucket><Key>{}</Key><ETag>{}</ETag>\
         </CompleteMultipartUploadResult>",
        xml_escape(bucket_name),
        xml_escape(key),
        xml_escape(&etag),
    );
    let mut headers = vec![
        ("Content-Type".into(), "application/xml".into()),
        ("ETag".into(), etag),
    ];
    if let Some(vid) = version_id {
        headers.push(("x-amz-version-id".into(), vid));
    }
    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers,
        body: resp_xml.into_bytes(),
        suppress_body: false,
    }
}

fn handle_abort_multipart(
    bucket_name: &str,
    key: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    if let Some(upload_id) = query_param(&req.query, "uploadId") {
        let mut uploads = state
            .multipart_uploads
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = uploads.get(upload_id)
            && existing.bucket == bucket_name
            && existing.key == key
        {
            uploads.remove(upload_id);
        }
    }
    MockHttpResponse::simple(204, "No Content", Vec::new())
}

fn handle_list_v2(
    bucket_name: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };

    let prefix = query_param(&req.query, "prefix").unwrap_or("");
    let delimiter = query_param(&req.query, "delimiter").filter(|d| !d.is_empty());
    let continuation_token = query_param(&req.query, "continuation-token");
    let server_cap = state.max_list_keys.load(Ordering::Relaxed);
    let max_keys = query_param(&req.query, "max-keys")
        .and_then(|s| s.parse::<usize>().ok())
        .map_or(server_cap, |q| q.min(server_cap))
        .max(1);

    enum ListItem<'a> {
        Object(&'a str, &'a MockObjectVersion),
        CommonPrefix(String),
    }

    impl ListItem<'_> {
        fn name(&self) -> &str {
            match self {
                Self::Object(k, _) => k,
                Self::CommonPrefix(p) => p.as_str(),
            }
        }
    }

    let mut items: Vec<ListItem<'_>> = Vec::new();
    let mut common_prefixes: BTreeSet<String> = BTreeSet::new();

    for (k, v) in &bucket.objects {
        if !k.starts_with(prefix) {
            continue;
        }
        let Some(latest) = v.last() else {
            continue;
        };
        if let Some(delim) = delimiter {
            let rest = &k[prefix.len()..];
            if let Some(pos) = rest.find(delim) {
                let cp = &k[..prefix.len() + pos + delim.len()];
                common_prefixes.insert(cp.to_owned());
                continue;
            }
        }
        items.push(ListItem::Object(k.as_str(), latest));
    }
    for cp in common_prefixes {
        items.push(ListItem::CommonPrefix(cp));
    }
    items.sort_by(|a, b| a.name().cmp(b.name()));

    let filtered: Vec<ListItem<'_>> = if let Some(tok) = continuation_token {
        items.into_iter().filter(|it| it.name() > tok).collect()
    } else {
        items
    };

    let is_truncated = filtered.len() > max_keys;
    let page = &filtered[..filtered.len().min(max_keys)];
    let next_token = if is_truncated {
        page.last().map(ListItem::name)
    } else {
        None
    };

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    xml.push_str("<ListBucketResult>");
    xml.push_str(&format!("<Name>{}</Name>", xml_escape(bucket_name)));
    xml.push_str(&format!("<Prefix>{}</Prefix>", xml_escape(prefix)));
    if let Some(delim) = delimiter {
        xml.push_str(&format!("<Delimiter>{}</Delimiter>", xml_escape(delim)));
    }
    xml.push_str(&format!("<KeyCount>{}</KeyCount>", page.len()));
    xml.push_str(&format!("<MaxKeys>{max_keys}</MaxKeys>"));
    xml.push_str(&format!(
        "<IsTruncated>{}</IsTruncated>",
        if is_truncated { "true" } else { "false" }
    ));
    if let Some(tok) = next_token {
        xml.push_str(&format!(
            "<NextContinuationToken>{}</NextContinuationToken>",
            xml_escape(tok)
        ));
    }
    for item in page {
        if let ListItem::Object(k, obj) = item {
            xml.push_str("<Contents>");
            xml.push_str(&format!("<Key>{}</Key>", xml_escape(k)));
            xml.push_str(&format!(
                "<LastModified>{}</LastModified>",
                format_iso8601_utc_ms(obj.last_modified_unix_ms)
            ));
            xml.push_str(&format!("<ETag>{}</ETag>", xml_escape(&obj.etag)));
            xml.push_str(&format!("<Size>{}</Size>", obj.data.len()));
            xml.push_str("</Contents>");
        }
    }
    for item in page {
        if let ListItem::CommonPrefix(cp) = item {
            xml.push_str("<CommonPrefixes>");
            xml.push_str(&format!("<Prefix>{}</Prefix>", xml_escape(cp)));
            xml.push_str("</CommonPrefixes>");
        }
    }
    xml.push_str("</ListBucketResult>");

    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("Content-Type".into(), "application/xml".into())],
        body: xml.into_bytes(),
        suppress_body: false,
    }
}

fn handle_list_versions(
    bucket_name: &str,
    req: &ParsedHttpRequest,
    state: &MockS3State,
) -> MockHttpResponse {
    let buckets = state.buckets.read().unwrap_or_else(|e| e.into_inner());
    let Some(bucket) = buckets.get(bucket_name) else {
        return MockHttpResponse::xml_error(404, "Not Found", "NoSuchBucket", "Bucket not found");
    };

    let prefix = query_param(&req.query, "prefix").unwrap_or("");
    let key_marker = query_param(&req.query, "key-marker");
    let version_id_marker = query_param(&req.query, "version-id-marker");
    let server_cap = state.max_list_keys.load(Ordering::Relaxed);
    let max_keys = query_param(&req.query, "max-keys")
        .and_then(|s| s.parse::<usize>().ok())
        .map_or(server_cap, |q| q.min(server_cap))
        .max(1);

    let mut keys: Vec<&String> = bucket
        .objects
        .keys()
        .filter(|k| k.starts_with(prefix))
        .collect();
    keys.sort();

    // Flatten into deterministic (key ASC, chronological version order) records.
    let mut flat: Vec<(&str, &MockObjectVersion, bool)> = Vec::new();
    for k in keys {
        if let Some(versions) = bucket.objects.get(k) {
            let last_idx = versions.len().saturating_sub(1);
            for (idx, v) in versions.iter().enumerate() {
                flat.push((k.as_str(), v, idx == last_idx));
            }
        }
    }

    let start_idx = if let Some(km) = key_marker {
        flat.iter()
            .position(|(k, v, _)| {
                let vid = v.version_id.as_deref().unwrap_or("null");
                *k > km || (*k == km && version_id_marker.is_some_and(|vm| vid == vm))
            })
            .map(|pos| {
                let (k, v, _) = flat[pos];
                let vid = v.version_id.as_deref().unwrap_or("null");
                if k == km && version_id_marker == Some(vid) {
                    pos + 1
                } else {
                    pos
                }
            })
            .unwrap_or(flat.len())
    } else {
        0
    };

    let remaining = &flat[start_idx..];
    let is_truncated = remaining.len() > max_keys;
    let page = &remaining[..remaining.len().min(max_keys)];

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    xml.push_str("<ListVersionsResult>");
    xml.push_str(&format!("<Name>{}</Name>", xml_escape(bucket_name)));
    xml.push_str(&format!("<Prefix>{}</Prefix>", xml_escape(prefix)));
    xml.push_str(&format!("<MaxKeys>{max_keys}</MaxKeys>"));
    xml.push_str(&format!(
        "<IsTruncated>{}</IsTruncated>",
        if is_truncated { "true" } else { "false" }
    ));
    if is_truncated && let Some((last_key, last_ver, _)) = page.last() {
        xml.push_str(&format!(
            "<NextKeyMarker>{}</NextKeyMarker>",
            xml_escape(last_key)
        ));
        let vid = last_ver.version_id.as_deref().unwrap_or("null");
        xml.push_str(&format!(
            "<NextVersionIdMarker>{}</NextVersionIdMarker>",
            xml_escape(vid)
        ));
    }

    for (k, v, is_latest) in page {
        let vid = v.version_id.as_deref().unwrap_or("null");
        xml.push_str("<Version>");
        xml.push_str(&format!("<Key>{}</Key>", xml_escape(k)));
        xml.push_str(&format!("<VersionId>{}</VersionId>", xml_escape(vid)));
        xml.push_str(&format!(
            "<IsLatest>{}</IsLatest>",
            if *is_latest { "true" } else { "false" }
        ));
        xml.push_str(&format!(
            "<LastModified>{}</LastModified>",
            format_iso8601_utc_ms(v.last_modified_unix_ms)
        ));
        xml.push_str(&format!("<ETag>{}</ETag>", xml_escape(&v.etag)));
        xml.push_str(&format!("<Size>{}</Size>", v.data.len()));
        xml.push_str("</Version>");
    }
    xml.push_str("</ListVersionsResult>");

    MockHttpResponse {
        status: 200,
        reason: "OK",
        headers: vec![("Content-Type".into(), "application/xml".into())],
        body: xml.into_bytes(),
        suppress_body: false,
    }
}

fn compute_etag(data: &[u8]) -> String {
    let digest = sha256_single(data);
    format!("\"{}\"", hex_encode(&digest[..16]))
}

fn req_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn query_param<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn parse_byte_range(header: &str) -> Option<(usize, Option<usize>)> {
    let rest = header.trim().strip_prefix("bytes=")?;
    let (start_str, end_str) = rest.split_once('-')?;
    let start: usize = start_str.trim().parse().ok()?;
    let end = if end_str.trim().is_empty() {
        None
    } else {
        Some(end_str.trim().parse().ok()?)
    };
    Some((start, end))
}
