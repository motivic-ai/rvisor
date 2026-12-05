//! In-process HTTP/1.1 simulator implementing the Issue #4 API v1 contract.
//!
//! Supports both JSON and step-0 `key=value\n` plain-text content negotiation
//! (compatible with `acceptance_n2.rs` and `acceptance_i1.rs`), idempotent
//! create/resume/fork, exact-once terminate (`exit_count=1`, `exit_code=0`),
//! and optional `--strict-g1` mode returning `501 Not Implemented` for M2/M3
//! endpoints (`exec`, `snapshot`, `fork`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::json::{JsonObject, JsonValue, parse_json};
use crate::util::connect_addr_for_bind;
use rvisor_common::id::{
    ID_PREFIX_CERT, ID_PREFIX_SNAP, ID_PREFIX_TOK, ID_PREFIX_WS, format_opaque_id_u64,
};
use rvisor_sdk::{
    Attempt, BINARY_VERSION, BINARY_VERSION_TAG, CertificateMetadata, ExitReason,
    IssuedServiceToken, JobId, JobRuntime, JobTier, PlacementEpoch, PreemptionOutcome,
    RevokedServiceToken, SandboxExit, SandboxInfo, ServiceTokenList, ServiceTokenMetadata,
    ServiceTokenScope, Snapshot, SnapshotMode, TerminateOutcome, TerminateResponse, WorkerInfo,
    encode_hex, format_worker_id, generate_request_id, parse_digest, parse_job_id,
    parse_job_runtime, parse_job_tier, parse_preemption_outcome, validate_snapshot_id,
};

const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);

mod console;

/// Configuration for the in-process Issue #4 simulator server.
#[derive(Clone, Debug)]
pub struct SimConfig {
    pub bind_addr: SocketAddr,
    pub strict_g1: bool,
    pub api_key: Option<String>,
    pub state_dir: Option<PathBuf>,
    /// An attached console that carried nothing for this long gets an empty `Output`
    /// frame, as control's worker does every 2 s. Zero sends none, like an older server.
    pub console_heartbeat: Duration,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            strict_g1: false,
            api_key: None,
            state_dir: None,
            console_heartbeat: Duration::from_secs(2),
        }
    }
}

/// Running handle to the in-process HTTP/1.1 simulator.
///
/// Shuts down the listener and joins worker threads cleanly on [`Drop`].
pub struct SimServer {
    addr: SocketAddr,
    strict_g1: bool,
    state: Arc<Mutex<SimState>>,
    shutdown: Arc<AtomicBool>,
    accept_handle: Option<JoinHandle<()>>,
}

impl SimServer {
    /// Start the simulator server bound to `config.bind_addr`.
    pub fn start(config: SimConfig) -> io::Result<Self> {
        if let Some(ref dir) = config.state_dir {
            fs::create_dir_all(dir)?;
            let marker = dir.join("simulator-mode.txt");
            let _ = fs::write(
                marker,
                format!(
                    "mode=sim\nstrict_g1={}\nnote=in-process simulator (not a real warden)\n",
                    config.strict_g1
                ),
            );
        }

        let listener = TcpListener::bind(config.bind_addr)?;
        let addr = listener.local_addr()?;

        let mut sim_state = SimState::new(addr, config.strict_g1, config.api_key);
        sim_state.console_heartbeat = config.console_heartbeat;
        let state = Arc::new(Mutex::new(sim_state));
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let accept_state = Arc::clone(&state);

        let accept_handle = thread::spawn(move || {
            let state = accept_state;
            let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else { break };
                // Reap finished connection handles periodically so long-lived sims stay bounded.
                conn_handles.retain(|h| !h.is_finished());
                let st = Arc::clone(&state);
                let stop_conn = Arc::clone(&stop);
                conn_handles.push(thread::spawn(move || {
                    handle_connection(stream, &st, &stop_conn);
                }));
            }
            for h in conn_handles {
                let _ = h.join();
            }
        });

        Ok(Self {
            addr,
            strict_g1: config.strict_g1,
            state,
            shutdown,
            accept_handle: Some(accept_handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn api_url(&self) -> String {
        format!("http://{}", connect_addr_for_bind(self.addr))
    }

    pub fn strict_g1(&self) -> bool {
        self.strict_g1
    }

    /// How many `POST /v1/sandboxes/<id>/terminate` requests have arrived.
    pub fn terminate_requests(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.terminate_requests
    }

    /// Answer the next `count` attach and output requests with `status` and error `code`,
    /// as an API in front of a busy, old or distrustful worker would.
    pub fn refuse_console(&self, count: u32, status: u16, code: &'static str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.console_refusals = (count, status, code);
    }

    /// How many sandboxes a `kill_on_close=1` attach has ended.
    pub fn kill_on_close_kills(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.kill_on_close_kills
    }

    /// Override a sandbox's state string (for testing transitions such as `region_blackout`
    /// and `missing`). Clears any prior `exit` record when the new state is not an exit state.
    pub fn set_sandbox_state(&self, id: JobId, new_state: impl Into<String>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sb) = state.sandboxes.get_mut(&id) else {
            return false;
        };
        let next = new_state.into();
        if !next.eq_ignore_ascii_case("exited") && !next.eq_ignore_ascii_case("failed") {
            sb.exit = None;
        }
        sb.state = next;
        true
    }

    /// Set or clear a sandbox's optional `region` field (for testing).
    pub fn set_sandbox_region(&self, id: JobId, region: Option<String>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sb) = state.sandboxes.get_mut(&id) else {
            return false;
        };
        sb.region = region;
        true
    }

    /// Transition a sandbox into `region_blackout` state (for testing).
    pub fn mark_region_blackout(&self, id: JobId) -> bool {
        self.set_sandbox_state(id, "region_blackout")
    }

    /// Transition a sandbox into `missing` state (for testing).
    pub fn mark_missing(&self, id: JobId) -> bool {
        self.set_sandbox_state(id, "missing")
    }

    pub fn shutdown(&mut self) {
        if !self.shutdown.swap(true, Ordering::SeqCst) {
            let _ = TcpStream::connect(connect_addr_for_bind(self.addr));
        }
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SimServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct SimState {
    strict_g1: bool,
    api_key: Option<String>,
    next_seq: u64,
    next_snapshot: u64,
    idempotency: HashMap<String, JobId>,
    sandboxes: BTreeMap<JobId, SandboxInfo>,
    sandbox_resources: BTreeMap<JobId, (u32, u32)>,
    snapshots: BTreeSet<String>,
    worker_endpoint: String,
    consoles: BTreeMap<JobId, console::OutputRing>,
    unplaced: BTreeSet<JobId>,
    console_heartbeat: Duration,
    console_refusals: (u32, u16, &'static str),
    terminate_requests: u64,
    kill_on_close_kills: u64,
    next_service_token: u64,
    service_tokens: Vec<ServiceTokenMetadata>,
    acme_challenges: BTreeMap<(String, String), String>,
    next_cert: u64,
    ingress_certs: BTreeMap<(u64, String), CertificateMetadata>,
}

impl SimState {
    fn new(bind_addr: SocketAddr, strict_g1: bool, api_key: Option<String>) -> Self {
        Self {
            strict_g1,
            api_key,
            next_seq: 1,
            next_snapshot: 1,
            idempotency: HashMap::new(),
            sandboxes: BTreeMap::new(),
            sandbox_resources: BTreeMap::new(),
            snapshots: BTreeSet::new(),
            worker_endpoint: format!("sim://{bind_addr}"),
            consoles: BTreeMap::new(),
            unplaced: BTreeSet::new(),
            console_heartbeat: Duration::ZERO,
            console_refusals: (0, 0, ""),
            terminate_requests: 0,
            kill_on_close_kills: 0,
            next_service_token: 1,
            service_tokens: Vec::new(),
            acme_challenges: BTreeMap::new(),
            next_cert: 1,
            ingress_certs: BTreeMap::new(),
        }
    }

    fn alloc_job_id(&mut self) -> JobId {
        let seq = self.next_seq;
        self.next_seq += 1;
        JobId::new(0, seq)
    }

    fn alloc_snapshot(&mut self, _source: JobId, _mode: SnapshotMode) -> String {
        let n = self.next_snapshot;
        self.next_snapshot += 1;
        let snapshot_id = format_opaque_id_u64(ID_PREFIX_SNAP, n);
        self.snapshots.insert(snapshot_id.clone());
        snapshot_id
    }

    fn alloc_cert_id(&mut self) -> String {
        let n = self.next_cert;
        self.next_cert += 1;
        format_opaque_id_u64(ID_PREFIX_CERT, n)
    }

    fn workers(&self) -> Vec<WorkerInfo> {
        let active = self
            .sandboxes
            .values()
            .filter(|s| s.state == "running")
            .count() as u32;
        vec![WorkerInfo {
            worker_id: 1,
            state: "ready".to_owned(),
            endpoint: Some(self.worker_endpoint.clone()),
            arch: Some(std::env::consts::ARCH.to_owned()),
            reclaimable: Some(false),
            draining: Some(false),
            region_id: Some("local".to_owned()),
            az_id: Some("local-a".to_owned()),
            vpc_id: Some("vpc-local".to_owned()),
            cpus: Some(4),
            mem_mb: Some(4096),
            cpu_millis_total: Some(4000),
            cpu_millis_available: Some(4000u32.saturating_sub(active.saturating_mul(250))),
            memory_mib_total: Some(4096),
            memory_mib_available: Some(4096u32.saturating_sub(active.saturating_mul(128))),
            active_jobs: Some(active),
            capacity: Some(64),
            lease_term: Some(1),
            identity: Some("sim-worker-1".to_owned()),
        }]
    }
}

const DEFAULT_SIM_TENANT_ID: u64 = 1;
const DEFAULT_SIM_CPU_MILLIS: u32 = 1000;
const DEFAULT_SIM_MEMORY_MIB: u32 = 512;

struct ParsedRequest {
    method: String,
    path: String,
    query: Option<String>,
    http_minor: u8,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, name: &str) -> Option<&str> {
        let q = self.query.as_deref()?;
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == name
            {
                return Some(v);
            }
        }
        None
    }

    fn wants_json(&self) -> bool {
        if let Some(ct) = self.header("content-type")
            && ct.to_ascii_lowercase().contains("application/json")
        {
            return true;
        }
        if let Some(accept) = self.header("accept")
            && accept.to_ascii_lowercase().contains("application/json")
        {
            return true;
        }
        if let Ok(s) = std::str::from_utf8(&self.body)
            && s.trim_start().starts_with('{')
        {
            return true;
        }
        false
    }

    fn wants_close(&self) -> bool {
        let mut close = false;
        let mut keep_alive = false;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("connection") {
                for tok in v.split(',').map(str::trim) {
                    if tok.eq_ignore_ascii_case("close") {
                        close = true;
                    } else if tok.eq_ignore_ascii_case("keep-alive") {
                        keep_alive = true;
                    }
                }
            }
        }
        if self.http_minor >= 1 {
            close
        } else {
            !keep_alive || close
        }
    }
}

struct RawResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    extra_headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    attach: Option<console::Attach>,
}

impl RawResponse {
    fn json(status: u16, reason: &'static str, val: &JsonValue) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json",
            extra_headers: Vec::new(),
            body: val.to_json_string().into_bytes(),
            attach: None,
        }
    }

    fn text(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            extra_headers: Vec::new(),
            body: body.into_bytes(),
            attach: None,
        }
    }

    fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.extra_headers.push((name, value.to_owned()));
        self
    }

    fn error(
        wants_json: bool,
        status: u16,
        reason: &'static str,
        code: &str,
        message: &str,
    ) -> Self {
        if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("error".into(), JsonValue::from(code));
            obj.insert("message".into(), JsonValue::from(message));
            Self::json(status, reason, &JsonValue::Object(obj))
        } else {
            Self::text(status, reason, format!("error={code}\nmessage={message}\n"))
        }
    }
}

fn handle_connection(stream: TcpStream, state: &Arc<Mutex<SimState>>, shutdown: &AtomicBool) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::with_capacity(8192, stream);
    while !shutdown.load(Ordering::Acquire) {
        let req = match read_http_request(&mut reader, shutdown) {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(resp) => {
                let _ = write_http_response(reader.get_mut(), &resp, true, false);
                break;
            }
        };

        let close = req.wants_close();
        let omit_body = req.method.eq_ignore_ascii_case("HEAD");
        let mut resp = dispatch_request(&req, state);
        if let Some(attach) = resp.attach.take() {
            console::run_session(&mut reader, attach, state, shutdown);
            break;
        }
        if write_http_response(reader.get_mut(), &resp, close, omit_body).is_err() {
            break;
        }
        if close {
            break;
        }
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    resp: &RawResponse,
    close: bool,
    omit_body: bool,
) -> io::Result<()> {
    let conn = if close { "close" } else { "keep-alive" };
    let body_cap = if omit_body { 0 } else { resp.body.len() };
    let mut buf = Vec::with_capacity(160 + body_cap);
    let _ = write!(
        buf,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {conn}\r\nX-Rvisor-Mode: sim\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len()
    );
    for (name, value) in &resp.extra_headers {
        let _ = write!(buf, "{name}: {value}\r\n");
    }
    buf.extend_from_slice(b"\r\n");
    if !omit_body {
        buf.extend_from_slice(&resp.body);
    }
    stream.write_all(&buf)
}

fn read_line_with_deadline<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "server shutting down",
            ));
        }
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "request read timed out",
                    ));
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP line exceeded maximum allowed length",
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = buf.len();
        if total + take > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP line exceeded maximum allowed length",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        total += take;
    }
}

fn read_exact_incremental_with_deadline<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    len: usize,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<(), RawResponse> {
    out.reserve(len.min(MAX_INITIAL_BODY_ALLOC));
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        if shutdown.load(Ordering::Acquire) {
            return Err(RawResponse::error(
                true,
                503,
                "Service Unavailable",
                "shutting_down",
                "server shutting down",
            ));
        }
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => {
                return Err(RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "truncated request body",
                ));
            }
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(RawResponse::error(
                        true,
                        408,
                        "Request Timeout",
                        "request_timeout",
                        "timed out reading request body",
                    ));
                }
                continue;
            }
            Err(_) => {
                return Err(RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "I/O error reading request body",
                ));
            }
        }
    }
    Ok(())
}

fn read_http_request<R: BufRead>(
    reader: &mut R,
    shutdown: &AtomicBool,
) -> Result<Option<ParsedRequest>, RawResponse> {
    let mut line = Vec::with_capacity(128);
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        line.clear();
        match read_line_limited(reader, &mut line, MAX_HEADER_LINE_BYTES) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return Ok(None),
        }
    }

    let deadline = Instant::now() + REQUEST_READ_TIMEOUT;
    let req_line = std::str::from_utf8(trim_crlf(&line)).map_err(|_| {
        RawResponse::error(
            true,
            400,
            "Bad Request",
            "bad_request",
            "non-UTF-8 request line",
        )
    })?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| {
            RawResponse::error(
                true,
                400,
                "Bad Request",
                "bad_request",
                "missing HTTP method",
            )
        })?
        .to_owned();
    let target = parts.next().ok_or_else(|| {
        RawResponse::error(
            true,
            400,
            "Bad Request",
            "bad_request",
            "missing request target",
        )
    })?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    let http_minor = match version {
        "HTTP/1.1" => 1,
        "HTTP/1.0" => 0,
        _ => {
            return Err(RawResponse::error(
                true,
                505,
                "HTTP Version Not Supported",
                "unsupported_http_version",
                "unsupported HTTP version",
            ));
        }
    };

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    let mut headers = Vec::new();
    let mut total_bytes = line.len();
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    let mut is_chunked = false;

    loop {
        line.clear();
        let n =
            read_line_with_deadline(reader, &mut line, MAX_HEADER_LINE_BYTES, shutdown, deadline)
                .map_err(|e| {
                if e.kind() == io::ErrorKind::TimedOut {
                    RawResponse::error(
                        true,
                        408,
                        "Request Timeout",
                        "request_timeout",
                        "timed out reading request headers",
                    )
                } else {
                    RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "bad_request",
                        "header line too long or I/O error",
                    )
                }
            })?;
        if n == 0 {
            return Ok(None);
        }
        total_bytes += n;
        if total_bytes > MAX_TOTAL_HEADER_BYTES {
            return Err(RawResponse::error(
                true,
                431,
                "Request Header Fields Too Large",
                "headers_too_large",
                "request headers exceeded maximum size",
            ));
        }
        let trimmed = trim_crlf(&line);
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(RawResponse::error(
                true,
                431,
                "Request Header Fields Too Large",
                "too_many_headers",
                "too many request headers",
            ));
        }
        let header_str = std::str::from_utf8(trimmed).map_err(|_| {
            RawResponse::error(true, 400, "Bad Request", "bad_request", "non-UTF-8 header")
        })?;
        let (name, val) = header_str.split_once(':').ok_or_else(|| {
            RawResponse::error(true, 400, "Bad Request", "bad_request", "malformed header")
        })?;
        let name = name.trim().to_owned();
        let val = val.trim().to_owned();
        if name.eq_ignore_ascii_case("content-length") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "invalid Content-Length",
                ));
            }
            let parsed = val.parse::<usize>().map_err(|_| {
                RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "invalid Content-Length",
                )
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_transfer_encoding {
                return Err(RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "duplicate Transfer-Encoding headers",
                ));
            }
            has_transfer_encoding = true;
            let codings: Vec<&str> = val
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if codings.len() == 1 && codings[0].eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return Err(RawResponse::error(
                    true,
                    501,
                    "Not Implemented",
                    "unsupported_transfer_encoding",
                    "unsupported Transfer-Encoding",
                ));
            }
        }
        headers.push((name, val));
    }

    if has_transfer_encoding && content_length.is_some() {
        return Err(RawResponse::error(
            true,
            400,
            "Bad Request",
            "bad_request",
            "both Transfer-Encoding and Content-Length headers present",
        ));
    }

    let body = if is_chunked {
        read_chunked_request_body(reader, shutdown, deadline)?
    } else if let Some(len) = content_length {
        if len > MAX_REQUEST_BODY_BYTES {
            return Err(RawResponse::error(
                true,
                413,
                "Payload Too Large",
                "payload_too_large",
                "request body too large",
            ));
        }
        let mut buf = Vec::new();
        if len > 0 {
            read_exact_incremental_with_deadline(reader, &mut buf, len, shutdown, deadline)?;
        }
        buf
    } else {
        Vec::new()
    };

    Ok(Some(ParsedRequest {
        method,
        path,
        query,
        http_minor,
        headers,
        body,
    }))
}

fn read_chunked_request_body<R: BufRead>(
    reader: &mut R,
    shutdown: &AtomicBool,
    deadline: Instant,
) -> Result<Vec<u8>, RawResponse> {
    let mut body = Vec::new();
    let mut line = Vec::with_capacity(64);
    loop {
        line.clear();
        let n =
            read_line_with_deadline(reader, &mut line, MAX_HEADER_LINE_BYTES, shutdown, deadline)
                .map_err(|_| {
                RawResponse::error(true, 400, "Bad Request", "bad_request", "bad chunk header")
            })?;
        if n == 0 {
            return Err(RawResponse::error(
                true,
                400,
                "Bad Request",
                "bad_request",
                "truncated chunked body",
            ));
        }
        let s = std::str::from_utf8(trim_crlf(&line)).map_err(|_| {
            RawResponse::error(
                true,
                400,
                "Bad Request",
                "bad_request",
                "invalid chunk size",
            )
        })?;
        let hex_part = s.split_once(';').map_or(s, |(h, _)| h).trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RawResponse::error(
                true,
                400,
                "Bad Request",
                "bad_request",
                "invalid chunk hex",
            ));
        }
        let len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            RawResponse::error(true, 400, "Bad Request", "bad_request", "invalid chunk hex")
        })?;
        if len == 0 {
            let mut trailer_lines = 0usize;
            loop {
                line.clear();
                let tn = read_line_with_deadline(
                    reader,
                    &mut line,
                    MAX_HEADER_LINE_BYTES,
                    shutdown,
                    deadline,
                )
                .map_err(|_| {
                    RawResponse::error(true, 400, "Bad Request", "bad_request", "bad chunk trailer")
                })?;
                if tn == 0 {
                    return Err(RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "bad_request",
                        "truncated chunked trailer terminator",
                    ));
                }
                if trim_crlf(&line).is_empty() {
                    break;
                }
                trailer_lines += 1;
                if trailer_lines > MAX_HEADER_COUNT {
                    return Err(RawResponse::error(
                        true,
                        431,
                        "Request Header Fields Too Large",
                        "too_many_trailers",
                        "too many chunked trailers",
                    ));
                }
            }
            break;
        }
        let new_len = body.len().checked_add(len).ok_or_else(|| {
            RawResponse::error(
                true,
                413,
                "Payload Too Large",
                "payload_too_large",
                "overflow",
            )
        })?;
        if new_len > MAX_REQUEST_BODY_BYTES {
            return Err(RawResponse::error(
                true,
                413,
                "Payload Too Large",
                "payload_too_large",
                "chunked body too large",
            ));
        }
        read_exact_incremental_with_deadline(reader, &mut body, len, shutdown, deadline)?;
        line.clear();
        let tn =
            read_line_with_deadline(reader, &mut line, 16, shutdown, deadline).map_err(|_| {
                RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "bad_request",
                    "missing CRLF after chunk payload",
                )
            })?;
        if tn == 0 || !trim_crlf(&line).is_empty() {
            return Err(RawResponse::error(
                true,
                400,
                "Bad Request",
                "bad_request",
                "malformed CRLF after chunk payload",
            ));
        }
    }
    Ok(body)
}

fn dispatch_request(req: &ParsedRequest, state_lock: &Arc<Mutex<SimState>>) -> RawResponse {
    let path = req.path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    let wants_json = req.wants_json();

    if path == "/healthz" {
        if req.method != "GET" && req.method != "HEAD" {
            return RawResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET /healthz",
            );
        }
        if wants_json {
            let mut obj = JsonObject::new();
            obj.insert("status".into(), JsonValue::from("ok"));
            return RawResponse::json(200, "OK", &JsonValue::Object(obj));
        } else {
            return RawResponse::text(200, "OK", "ok\n".to_owned());
        }
    }

    let mut state = state_lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(ref expected_key) = state.api_key {
        let expected_hdr = format!("Bearer {expected_key}");
        let authorized = req
            .header("authorization")
            .is_some_and(|v| v.trim() == expected_hdr);
        if !authorized {
            return RawResponse::error(
                wants_json,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            );
        }
    }

    if path == "/v1/sandboxes" {
        return match req.method.as_str() {
            "POST" => handle_create_sandbox(req, &mut state, wants_json),
            "GET" => handle_list_sandboxes(req, &state, wants_json),
            _ => RawResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            ),
        };
    }

    if path == "/v1/quotas" {
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_public_quotas(&state),
            _ => RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            ),
        };
    }

    if path == "/internal/v1/version" {
        return match req.method.as_str() {
            "GET" | "HEAD" => {
                let mut obj = JsonObject::new();
                obj.insert("binary_version".into(), JsonValue::from(BINARY_VERSION));
                obj.insert(
                    "binary_version_tag".into(),
                    JsonValue::from(BINARY_VERSION_TAG),
                );
                obj.insert("protocol_version".into(), JsonValue::from(1u64));
                obj.insert("record_version".into(), JsonValue::from(1u64));
                RawResponse::json(200, "OK", &JsonValue::Object(obj))
            }
            _ => RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            ),
        };
    }

    if path == "/internal/v1/workers" {
        return match req.method.as_str() {
            "GET" => handle_list_workers(&state, wants_json),
            _ => RawResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            ),
        };
    }

    if let Some(rest) = path.strip_prefix("/internal/v1/tenants/")
        && let Some((tid_str, tail)) = rest.split_once('/')
        && tail == "quotas"
    {
        return handle_internal_tenant_quotas(tid_str, &state);
    }

    if path == "/v1/service-tokens"
        || path.starts_with("/v1/service-tokens/")
        || path.starts_with("/v1/services/")
    {
        return dispatch_service_tokens(req, path, &mut state);
    }

    if path == "/v1/ingress/certs"
        || path.starts_with("/v1/ingress/certs/")
        || path.starts_with("/v1/ingress/acme/")
        || path.starts_with("/internal/v1/ingress/acme/")
        || path == "/internal/v1/ingress/wildcard-certs"
        || path.starts_with("/internal/v1/ingress/wildcard-certs/")
    {
        return dispatch_ingress_certs(req, path, &mut state);
    }

    if path == "/v1/aliases"
        || path.starts_with("/v1/aliases/")
        || path == "/internal/v1/tenants"
        || path.starts_with("/internal/v1/tenants/")
        || path == "/v1/ingress"
        || path.starts_with("/v1/ingress/")
        || path == "/internal/v1/ingress"
        || path.starts_with("/internal/v1/ingress/")
    {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "M5 aliases/tenants/ingress routes require the real control plane (`--mode real`)",
        );
    }

    if let Some(rest) = path.strip_prefix("/v1/snapshots/") {
        if let Some((snap_id, action)) = rest.split_once('/') {
            if action == "clone" {
                if req.method != "POST" {
                    return RawResponse::error(
                        wants_json,
                        405,
                        "Method Not Allowed",
                        "method_not_allowed",
                        "use POST",
                    );
                }
                return handle_clone_snapshot(snap_id, req, &mut state, wants_json);
            }
            return RawResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
        }
        if rest.is_empty() {
            return RawResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route");
        }
        if req.method != "DELETE" {
            return RawResponse::error(
                wants_json,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use DELETE",
            );
        }
        return handle_delete_snapshot(rest, &mut state, wants_json);
    }

    if let Some(rest) = path.strip_prefix("/v1/sandboxes/") {
        if let Some((id_str, action)) = rest.split_once('/') {
            return match action {
                "terminate" => {
                    if req.method != "POST" {
                        return RawResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_terminate(id_str, req, &mut state, wants_json)
                }
                "resume" => {
                    if req.method != "POST" {
                        return RawResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_resume_sandbox(id_str, req, &mut state, wants_json)
                }
                "exec" => {
                    if req.method != "POST" {
                        return RawResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_exec(id_str, req, &mut state, wants_json)
                }
                "snapshot" => {
                    if req.method != "POST" {
                        return RawResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_snapshot(id_str, req, &mut state, wants_json)
                }
                "fork" => {
                    if req.method != "POST" {
                        return RawResponse::error(
                            wants_json,
                            405,
                            "Method Not Allowed",
                            "method_not_allowed",
                            "use POST",
                        );
                    }
                    handle_fork(id_str, req, &mut state, wants_json)
                }
                "attach" | "logs" if req.method != "GET" => RawResponse::error(
                    wants_json,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "use GET",
                ),
                "attach" | "logs" if state.console_refusals.0 > 0 => {
                    let (left, status, code) = state.console_refusals;
                    state.console_refusals.0 = left - 1;
                    let reason = match status {
                        501 => "Not Implemented",
                        503 => "Service Unavailable",
                        _ => "Conflict",
                    };
                    RawResponse::error(wants_json, status, reason, code, "refused by the simulator")
                }
                "attach" => console::handle_attach(id_str, req, &mut state, wants_json),
                "logs" => console::handle_output(id_str, req, &state, wants_json),
                _ => RawResponse::error(
                    wants_json,
                    404,
                    "Not Found",
                    "not_found",
                    "unknown sandbox action",
                ),
            };
        } else {
            return match req.method.as_str() {
                "GET" => handle_get_sandbox(rest, &state, wants_json),
                "DELETE" => handle_delete_sandbox(rest, &mut state, wants_json),
                _ => RawResponse::error(
                    wants_json,
                    405,
                    "Method Not Allowed",
                    "method_not_allowed",
                    "use GET or DELETE",
                ),
            };
        }
    }

    RawResponse::error(wants_json, 404, "Not Found", "not_found", "unknown route")
}

fn sim_query_tenant_id(req: &ParsedRequest) -> Result<u64, RawResponse> {
    if let Some(ref q) = req.query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == "tenant_id" {
                let tid = v.trim().parse::<u64>().map_err(|_| {
                    RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "invalid tenant_id query parameter",
                    )
                })?;
                return Ok(tid);
            }
        }
    }
    Ok(1)
}

fn sim_cert_metadata_to_json(meta: &CertificateMetadata) -> JsonValue {
    parse_json(&meta.to_json_string()).expect("valid metadata json")
}

fn dispatch_ingress_certs(req: &ParsedRequest, path: &str, state: &mut SimState) -> RawResponse {
    if let Some(rest) = path.strip_prefix("/v1/ingress/acme/")
        && let Some((host, token)) = rest.split_once('/')
        && !host.is_empty()
        && !token.is_empty()
        && !token.contains('/')
    {
        if req.method != "PUT" {
            return RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: PUT",
            );
        }
        let host_norm = host.to_ascii_lowercase();
        let body_str = match std::str::from_utf8(&req.body) {
            Ok(s) => s.trim(),
            Err(_) => {
                return RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "request body must be valid UTF-8",
                );
            }
        };
        let Ok(val) = parse_json(body_str) else {
            return RawResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "invalid JSON body",
            );
        };
        let Some(key_auth) = val
            .as_object()
            .and_then(|o| o.get("key_authorization"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return RawResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "`key_authorization` is required",
            );
        };
        state
            .acme_challenges
            .insert((host_norm.clone(), token.to_owned()), key_auth.to_owned());
        let mut out = JsonObject::new();
        out.insert("hostname".into(), JsonValue::from(host_norm));
        out.insert("token".into(), JsonValue::from(token));
        out.insert("key_authorization".into(), JsonValue::from(key_auth));
        return RawResponse::json(200, "OK", &JsonValue::Object(out));
    }

    if let Some(rest) = path.strip_prefix("/internal/v1/ingress/acme/")
        && let Some((host, token)) = rest.split_once('/')
        && !host.is_empty()
        && !token.is_empty()
        && !token.contains('/')
    {
        if req.method != "GET" && req.method != "HEAD" {
            return RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: GET",
            );
        }
        let host_norm = host.to_ascii_lowercase();
        let Some(key_auth) = state
            .acme_challenges
            .get(&(host_norm.clone(), token.to_owned()))
        else {
            return RawResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                "ACME HTTP-01 challenge not found",
            );
        };
        let mut out = JsonObject::new();
        out.insert("hostname".into(), JsonValue::from(host_norm));
        out.insert("token".into(), JsonValue::from(token));
        out.insert(
            "key_authorization".into(),
            JsonValue::from(key_auth.as_str()),
        );
        return RawResponse::json(200, "OK", &JsonValue::Object(out));
    }

    let is_wildcard_route = path == "/internal/v1/ingress/wildcard-certs"
        || path.starts_with("/internal/v1/ingress/wildcard-certs/");

    if path == "/v1/ingress/certs" || path == "/internal/v1/ingress/wildcard-certs" {
        return match req.method.as_str() {
            "POST" => {
                let body_str = match std::str::from_utf8(&req.body) {
                    Ok(s) => s.trim(),
                    Err(_) => {
                        return RawResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            "request body must be valid UTF-8",
                        );
                    }
                };
                let Ok(val) = parse_json(body_str) else {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "invalid JSON body",
                    );
                };
                let Some(obj) = val.as_object() else {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "request body must be a JSON object",
                    );
                };
                if obj.contains_key("cert_id") {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`cert_id` is server-assigned and must not be provided by the caller",
                    );
                }
                if !is_wildcard_route
                    && obj.get("is_wildcard").and_then(JsonValue::as_bool) == Some(true)
                {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "wildcard certificates must be stored via /internal/v1/ingress/wildcard-certs",
                    );
                }
                let Some(cert_chain_pem) = obj
                    .get("cert_chain_pem")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                else {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`cert_chain_pem` is required",
                    );
                };
                let Some(_private_key) = obj
                    .get("private_key")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    return RawResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "`private_key` is required",
                    );
                };
                let hostname = if is_wildcard_route {
                    Some(
                        obj.get("hostname")
                            .and_then(JsonValue::as_str)
                            .map(|h| h.to_ascii_lowercase())
                            .unwrap_or_else(|| "*.apps.rvisor.local".to_owned()),
                    )
                } else {
                    obj.get("hostname")
                        .and_then(JsonValue::as_str)
                        .map(|h| h.to_ascii_lowercase())
                };
                let tenant_id = if is_wildcard_route {
                    0
                } else if let Some(tid) = obj.get("tenant_id").and_then(JsonValue::as_u64) {
                    if tid == 0 {
                        return RawResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            "`tenant_id` must be non-zero",
                        );
                    }
                    tid
                } else {
                    match sim_query_tenant_id(req) {
                        Ok(0) => {
                            return RawResponse::error(
                                true,
                                400,
                                "Bad Request",
                                "invalid_request",
                                "`tenant_id` must be non-zero",
                            );
                        }
                        Ok(tid) => tid,
                        Err(resp) => return resp,
                    }
                };
                let expires_at_unix_ms = obj.get("expires_at_unix_ms").and_then(JsonValue::as_u64);
                let cert_id = state.alloc_cert_id();
                let meta = CertificateMetadata {
                    tenant_id,
                    cert_id: cert_id.clone(),
                    hostname,
                    is_wildcard: is_wildcard_route,
                    cert_chain_pem,
                    created_at_unix_ms: now_unix_ms(),
                    expires_at_unix_ms,
                };
                state
                    .ingress_certs
                    .insert((tenant_id, cert_id), meta.clone());
                RawResponse::json(201, "Created", &sim_cert_metadata_to_json(&meta))
            }
            "GET" | "HEAD" => {
                let tid = if is_wildcard_route {
                    0
                } else {
                    match sim_query_tenant_id(req) {
                        Ok(t) => t,
                        Err(resp) => return resp,
                    }
                };
                let items: Vec<JsonValue> = state
                    .ingress_certs
                    .iter()
                    .filter(|((t, _), _)| *t == tid)
                    .map(|(_, meta)| sim_cert_metadata_to_json(meta))
                    .collect();
                let mut out = JsonObject::new();
                out.insert("tenant_id".into(), JsonValue::from(tid));
                out.insert("certificates".into(), JsonValue::Array(items));
                RawResponse::json(200, "OK", &JsonValue::Object(out))
            }
            _ => RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            ),
        };
    }

    let cert_id_opt = path
        .strip_prefix("/v1/ingress/certs/")
        .or_else(|| path.strip_prefix("/internal/v1/ingress/wildcard-certs/"));
    if let Some(cert_id_str) = cert_id_opt {
        if req.method != "GET" && req.method != "HEAD" {
            return RawResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            );
        }
        let cert_id = cert_id_str.trim();
        let tid = if is_wildcard_route {
            0
        } else {
            match sim_query_tenant_id(req) {
                Ok(t) => t,
                Err(resp) => return resp,
            }
        };
        let Some(meta) = state.ingress_certs.get(&(tid, cert_id.to_owned())) else {
            return RawResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                "certificate not found",
            );
        };
        return RawResponse::json(200, "OK", &sim_cert_metadata_to_json(meta));
    }

    RawResponse::error(true, 404, "Not Found", "not_found", "unknown ingress route")
}

#[derive(Default)]
struct CreateFields {
    request_id: Option<String>,
    runtime: JobRuntime,
    spec_digest: Option<String>,
    image: Option<String>,
    tier: JobTier,
    preemption_outcome: PreemptionOutcome,
    explicit_preemption_outcome: bool,
    cpu_millis: Option<u32>,
    memory_mib: Option<u32>,
    deadline_unix_ms: Option<u64>,
    wait: bool,
}

const LEGACY_CREATE_FIELDS: &[&str] = &[
    "request_id",
    "mode",
    "job_id",
    "manifest_digest",
    "image_digest",
    "argv",
    "cpu_millis",
    "memory_mib",
    "shape_class",
    "wait_ready",
    "name",
    "stream_shell",
];

fn parse_create_fields(req: &ParsedRequest) -> Result<CreateFields, String> {
    let mut fields = CreateFields::default();
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();

    if body_str.starts_with('{') {
        let val = parse_json(body_str).map_err(|e| e.to_string())?;
        let obj = val
            .as_object()
            .ok_or_else(|| "create body must be a JSON object".to_owned())?;
        for &legacy in LEGACY_CREATE_FIELDS {
            if obj.contains_key(legacy) {
                return Err(format!("unknown or removed field `{legacy}`"));
            }
        }
        if let Some(v) = obj.get("runtime")
            && !v.is_null()
        {
            let s = v.as_str().ok_or_else(|| {
                "`runtime` must be a string (`warden`, `bare`, or `vivid`)".to_owned()
            })?;
            fields.runtime = parse_job_runtime(s).map_err(|e| e.to_string())?;
        }
        fields.spec_digest = obj
            .get("spec_digest")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        fields.image = obj
            .get("image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        if let Some(s) = obj.get("tier").and_then(JsonValue::as_str) {
            fields.tier = parse_job_tier(s).map_err(|e| e.to_string())?;
        }
        if let Some(s) = obj.get("preemption_outcome").and_then(JsonValue::as_str) {
            fields.preemption_outcome = parse_preemption_outcome(s).map_err(|e| e.to_string())?;
            fields.explicit_preemption_outcome = true;
        }
        fields.cpu_millis = obj.get("vcpus").and_then(|v| match v {
            JsonValue::Number(n) => {
                let f = n.as_f64();
                if f.is_finite() && f > 0.0 {
                    Some((f * 1000.0).round() as u32)
                } else {
                    None
                }
            }
            _ => None,
        });
        fields.memory_mib = obj
            .get("ram_mib")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        fields.deadline_unix_ms = obj.get("deadline_unix_ms").and_then(JsonValue::as_u64);
        fields.wait = obj.get("wait").and_then(JsonValue::as_bool) == Some(true);
    } else if !body_str.is_empty() {
        return Err("request body must be a JSON object".to_owned());
    }

    if let Some(hdr_key) = req.header("idempotency-key") {
        let normalized = hdr_key.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            fields.request_id = Some(normalized);
        }
    }

    Ok(fields)
}

fn format_sandbox_response(
    info: &SandboxInfo,
    status: u16,
    reason: &'static str,
    _wants_json: bool,
) -> RawResponse {
    let val = parse_json(&info.to_json_string()).expect("valid sandbox json");
    RawResponse::json(status, reason, &val)
}

fn refuse_unscheduled_tier(tier: JobTier, wants_json: bool) -> Option<RawResponse> {
    match tier {
        JobTier::OnDemand | JobTier::Spot => None,
        JobTier::Batch => Some(RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "unsupported_job_tier",
            "JobTier::Batch scheduling is not yet enabled",
        )),
    }
}

fn handle_create_sandbox(
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    let mut fields = match parse_create_fields(req) {
        Ok(f) => f,
        Err(msg) => {
            return RawResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    if let Some(resp) = refuse_unscheduled_tier(fields.tier, wants_json) {
        return resp;
    }

    let mut parsed_spec_digest = None;
    if fields.runtime == JobRuntime::Vivid {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "unsupported_runtime",
            "runtime `vivid` is not yet supported",
        );
    }
    if fields.runtime == JobRuntime::Bare {
        if state.api_key.is_none() {
            return RawResponse::error(
                wants_json,
                403,
                "Forbidden",
                "forbidden_runtime",
                "runtime `bare` requires an admin API key",
            );
        }
        let Some(ref raw_spec) = fields.spec_digest else {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "a `bare` job needs `spec_digest` naming its cold-boot spec",
            );
        };
        match parse_digest(raw_spec) {
            Ok(d) if d == [0u8; 32] => {
                return RawResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "a `bare` job needs `spec_digest` naming its cold-boot spec",
                );
            }
            Ok(d) => parsed_spec_digest = Some(d),
            Err(e) => {
                return RawResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &e.to_string(),
                );
            }
        }
        if fields.explicit_preemption_outcome
            && fields.preemption_outcome != PreemptionOutcome::Terminate
        {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "a `bare` job cannot be moved or stopped: `preemption_outcome` is `terminate`",
            );
        }
        fields.preemption_outcome = PreemptionOutcome::Terminate;
    } else if let Some(ref raw_spec) = fields.spec_digest
        && let Ok(d) = parse_digest(raw_spec)
    {
        parsed_spec_digest = Some(d);
    }

    let req_key = fields
        .request_id
        .unwrap_or_else(|| encode_hex(&generate_request_id()));

    // Idempotent retry: return exact same sandbox with HTTP 200.
    if let Some(&existing_id) = state.idempotency.get(&req_key)
        && let Some(existing) = state.sandboxes.get(&existing_id)
    {
        return format_sandbox_response(existing, 200, "OK", wants_json);
    }

    let id = state.alloc_job_id();
    let info = SandboxInfo {
        job_id: id,
        state: "running".to_owned(),
        runtime: Some(fields.runtime),
        worker_id: Some(1),
        attempt: Some(Attempt(1)),
        epoch: Some(PlacementEpoch(1)),
        control_endpoint: Some(format!("sim://worker-1/{}", id)),
        tier: Some(fields.tier),
        batch_start_deadline_unix_ms: None,
        preemption_outcome: Some(fields.preemption_outcome),
        image: fields.image,
        region: None,
        placed_region: None,
        spec_digest: parsed_spec_digest,
        last_snapshot_id: None,
        exit: None,
        idle_timeout_ms: None,
        auto_pause: None,
        auto_resume: None,
    };
    state.idempotency.insert(req_key, id);
    state.sandboxes.insert(id, info.clone());
    if !fields.wait {
        state.unplaced.insert(id);
    }
    state.sandbox_resources.insert(
        id,
        (
            fields.cpu_millis.unwrap_or(DEFAULT_SIM_CPU_MILLIS),
            fields.memory_mib.unwrap_or(DEFAULT_SIM_MEMORY_MIB),
        ),
    );
    format_sandbox_response(&info, 201, "Created", wants_json)
}

fn handle_resume_sandbox(
    id_str: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    let Ok(target_id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let req_key = req
        .header("idempotency-key")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref key) = req_key
        && let Some(&existing_id) = state.idempotency.get(key)
        && let Some(existing) = state.sandboxes.get(&existing_id)
    {
        return format_sandbox_response(existing, 200, "OK", wants_json);
    }
    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "request body must be valid UTF-8",
            );
        }
    };
    if !body_str.is_empty() {
        let Ok(val) = parse_json(body_str) else {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "invalid JSON body",
            );
        };
        if let Some(snap_id) = val.get("snapshot_id").and_then(JsonValue::as_str)
            && let Err(e) = validate_snapshot_id(snap_id)
        {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                &e.to_string(),
            );
        }
    }
    let Some(sb) = state.sandboxes.get_mut(&target_id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    if sb.state == "running" {
        return RawResponse::error(
            wants_json,
            409,
            "Conflict",
            "conflict",
            &format!("job {target_id} is already live"),
        );
    }
    if sb.state != "stopped" {
        return RawResponse::error(
            wants_json,
            409,
            "Conflict",
            "resume_conflict",
            &format!("job {target_id} is {}, not stopped", sb.state),
        );
    }
    let next_epoch = sb.epoch.map_or(1, |e| e.0 + 1);
    sb.epoch = Some(PlacementEpoch(next_epoch));
    sb.state = "running".to_owned();
    sb.exit = None;
    let info = sb.clone();
    if let Some(key) = req_key {
        state.idempotency.insert(key, target_id);
    }
    format_sandbox_response(&info, 200, "OK", wants_json)
}

fn handle_clone_snapshot(
    snap_id: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    if let Err(e) = validate_snapshot_id(snap_id) {
        return RawResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            &e.to_string(),
        );
    }
    let fields = match parse_create_fields(req) {
        Ok(f) => f,
        Err(msg) => {
            return RawResponse::error(wants_json, 400, "Bad Request", "invalid_request", &msg);
        }
    };
    if let Some(resp) = refuse_unscheduled_tier(fields.tier, wants_json) {
        return resp;
    }
    let req_key = fields
        .request_id
        .unwrap_or_else(|| encode_hex(&generate_request_id()));
    if let Some(&existing_id) = state.idempotency.get(&req_key)
        && let Some(existing) = state.sandboxes.get(&existing_id)
    {
        return format_sandbox_response(existing, 200, "OK", wants_json);
    }
    let id = state.alloc_job_id();
    let info = SandboxInfo {
        job_id: id,
        state: "running".to_owned(),
        runtime: Some(JobRuntime::Warden),
        worker_id: Some(1),
        attempt: Some(Attempt(1)),
        epoch: Some(PlacementEpoch(1)),
        control_endpoint: Some(format!("sim://worker-1/{}", id)),
        tier: Some(fields.tier),
        batch_start_deadline_unix_ms: None,
        preemption_outcome: Some(fields.preemption_outcome),
        image: fields.image,
        region: None,
        placed_region: None,
        spec_digest: None,
        last_snapshot_id: Some(snap_id.to_owned()),
        exit: None,
        idle_timeout_ms: None,
        auto_pause: None,
        auto_resume: None,
    };
    state.idempotency.insert(req_key, id);
    state.sandboxes.insert(id, info.clone());
    state.sandbox_resources.insert(
        id,
        (
            fields.cpu_millis.unwrap_or(DEFAULT_SIM_CPU_MILLIS),
            fields.memory_mib.unwrap_or(DEFAULT_SIM_MEMORY_MIB),
        ),
    );
    format_sandbox_response(&info, 201, "Created", wants_json)
}

fn handle_delete_sandbox(id_str: &str, state: &mut SimState, wants_json: bool) -> RawResponse {
    state.terminate_requests += 1;
    let Ok(id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some(sb) = state.sandboxes.get_mut(&id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    if sb.exit.is_none() {
        sb.state = "exited".to_owned();
        sb.exit = Some(SandboxExit {
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            exit_count: 1,
        });
    }
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("id".into(), JsonValue::from(id.to_string()));
    RawResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_sandbox(id_str: &str, state: &SimState, wants_json: bool) -> RawResponse {
    let Ok(id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some(sb) = state.sandboxes.get(&id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    format_sandbox_response(sb, 200, "OK", wants_json)
}

fn handle_list_sandboxes(req: &ParsedRequest, state: &SimState, wants_json: bool) -> RawResponse {
    if wants_json {
        let state_filter = req
            .query_param("state")
            .map(|s| s.trim().to_ascii_lowercase());
        let limit = req
            .query_param("limit")
            .and_then(|s| s.trim().parse::<usize>().ok());
        let mut pending = 0u64;
        let mut placed = 0u64;
        let mut running = 0u64;
        let mut stopped = 0u64;
        let mut exited = 0u64;
        let mut items = Vec::with_capacity(state.sandboxes.len());
        for sb in state.sandboxes.values() {
            match sb.state.as_str() {
                "pending" => pending += 1,
                "placed" => placed += 1,
                "running" => running += 1,
                "stopped" => stopped += 1,
                _ => exited += 1,
            }
            if let Some(ref f) = state_filter
                && sb.state.to_ascii_lowercase() != *f
            {
                continue;
            }
            items.push(parse_json(&sb.to_json_string()).expect("valid sandbox json"));
        }
        if let Some(lim) = limit {
            items.truncate(lim);
        }
        let mut summary = JsonObject::new();
        summary.insert(
            "total".into(),
            JsonValue::from(state.sandboxes.len() as u64),
        );
        summary.insert("pending".into(), JsonValue::from(pending));
        summary.insert("placed".into(), JsonValue::from(placed));
        summary.insert("running".into(), JsonValue::from(running));
        summary.insert("stopped".into(), JsonValue::from(stopped));
        summary.insert("exited".into(), JsonValue::from(exited));

        let mut obj = JsonObject::new();
        obj.insert("sandboxes".into(), JsonValue::Array(items));
        obj.insert("summary".into(), JsonValue::Object(summary));
        obj.insert("watermark".into(), JsonValue::from(state.next_seq));
        RawResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "count={}", state.sandboxes.len());
        for sb in state.sandboxes.values() {
            let _ = writeln!(out, "job_id={} state={}", sb.id_string(), sb.state);
        }
        RawResponse::text(200, "OK", out)
    }
}

fn handle_list_workers(state: &SimState, wants_json: bool) -> RawResponse {
    let workers = state.workers();
    if wants_json {
        let items: Vec<JsonValue> = workers
            .iter()
            .map(|w| parse_json(&w.to_json_string()).expect("valid worker json"))
            .collect();
        let mut obj = JsonObject::new();
        obj.insert("workers".into(), JsonValue::Array(items));
        RawResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "count={}", workers.len());
        for w in &workers {
            let _ = writeln!(
                out,
                "worker_id={} state={}",
                format_worker_id(w.worker_id),
                w.state
            );
        }
        RawResponse::text(200, "OK", out)
    }
}

fn sim_quota_counts(state: &SimState) -> (u64, u64, u64, u64, u64, u64) {
    let mut on_demand_jobs = 0u64;
    let mut on_demand_mem = 0u64;
    let mut spot_jobs = 0u64;
    let mut spot_mem = 0u64;
    let mut batch_jobs = 0u64;
    let mut batch_mem = 0u64;
    for (id, sb) in &state.sandboxes {
        if sb.is_exited() {
            continue;
        }
        let mem = u64::from(
            state
                .sandbox_resources
                .get(id)
                .map_or(DEFAULT_SIM_MEMORY_MIB, |(_, m)| *m),
        );
        match sb.tier.unwrap_or(JobTier::OnDemand) {
            JobTier::OnDemand => {
                on_demand_jobs += 1;
                on_demand_mem += mem;
            }
            JobTier::Spot => {
                spot_jobs += 1;
                spot_mem += mem;
            }
            JobTier::Batch => {
                batch_jobs += 1;
                batch_mem += mem;
            }
        }
    }
    (
        on_demand_jobs,
        on_demand_mem,
        spot_jobs,
        spot_mem,
        batch_jobs,
        batch_mem,
    )
}

fn handle_public_quotas(state: &SimState) -> RawResponse {
    let (od_jobs, od_mem, sp_jobs, sp_mem, ba_jobs, ba_mem) = sim_quota_counts(state);
    let build_tier = |jobs: u64, mem: u64, max_jobs: u64, max_mem: u64| -> JsonValue {
        let mut cfg = JsonObject::new();
        cfg.insert("max_concurrent_jobs".into(), JsonValue::from(max_jobs));
        cfg.insert("max_create_rate_per_sec".into(), JsonValue::from(1000u64));
        cfg.insert("burst".into(), JsonValue::from(2000u64));
        cfg.insert("max_memory_mib".into(), JsonValue::from(max_mem));

        let mut usage = JsonObject::new();
        usage.insert("configured".into(), JsonValue::Object(cfg));
        usage.insert("active_jobs".into(), JsonValue::from(jobs));
        usage.insert("active_memory_mib".into(), JsonValue::from(mem));
        JsonValue::Object(usage)
    };

    let mut obj = JsonObject::new();
    obj.insert(
        "workspace_id".into(),
        JsonValue::from(format_opaque_id_u64(ID_PREFIX_WS, DEFAULT_SIM_TENANT_ID)),
    );
    obj.insert("name".into(), JsonValue::from("default"));
    obj.insert("enabled".into(), JsonValue::from(true));
    obj.insert(
        "on_demand".into(),
        build_tier(od_jobs, od_mem, 1024, 262_144),
    );
    obj.insert("spot".into(), build_tier(sp_jobs, sp_mem, 2048, 524_288));
    obj.insert("batch".into(), build_tier(ba_jobs, ba_mem, 4096, 524_288));
    RawResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_internal_tenant_quotas(tid_str: &str, state: &SimState) -> RawResponse {
    let Ok(tid) = tid_str.trim().parse::<u64>() else {
        return RawResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "invalid tenant_id",
        );
    };
    if tid != DEFAULT_SIM_TENANT_ID {
        return RawResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("tenant {tid} not found"),
        );
    }
    let (od_jobs, od_mem, sp_jobs, sp_mem, _, _) = sim_quota_counts(state);
    let build_tier = |jobs: u64, mem: u64, max_jobs: u64, max_mem: u64| -> JsonValue {
        let mut cfg = JsonObject::new();
        cfg.insert("max_concurrent_jobs".into(), JsonValue::from(max_jobs));
        cfg.insert("max_create_rate_per_sec".into(), JsonValue::from(1000u64));
        cfg.insert("burst".into(), JsonValue::from(2000u64));
        cfg.insert("max_memory_mib".into(), JsonValue::from(max_mem));

        let mut s0 = JsonObject::new();
        s0.insert("active_jobs".into(), JsonValue::from(jobs));
        s0.insert("active_memory_mib".into(), JsonValue::from(mem));
        let mut per_shard = JsonObject::new();
        per_shard.insert("0".into(), JsonValue::Object(s0));

        let mut usage = JsonObject::new();
        usage.insert("configured".into(), JsonValue::Object(cfg));
        usage.insert(
            "per_shard_max_concurrent_jobs".into(),
            JsonValue::from(max_jobs),
        );
        usage.insert("per_shard_max_memory_mib".into(), JsonValue::from(max_mem));
        usage.insert("active_jobs".into(), JsonValue::from(jobs));
        usage.insert("active_memory_mib".into(), JsonValue::from(mem));
        usage.insert("per_shard".into(), JsonValue::Object(per_shard));
        JsonValue::Object(usage)
    };

    let mut tenant = JsonObject::new();
    tenant.insert("tenant_id".into(), JsonValue::from(DEFAULT_SIM_TENANT_ID));
    tenant.insert("name".into(), JsonValue::from("default"));
    tenant.insert("quota_mode".into(), JsonValue::from("home_shard"));
    tenant.insert("enabled".into(), JsonValue::from(true));
    tenant.insert("shard_count".into(), JsonValue::from(1u64));
    tenant.insert("home_shard".into(), JsonValue::from(0u64));
    tenant.insert(
        "on_demand".into(),
        build_tier(od_jobs, od_mem, 1024, 262_144),
    );
    tenant.insert("spot".into(), build_tier(sp_jobs, sp_mem, 2048, 524_288));
    RawResponse::json(200, "OK", &JsonValue::Object(tenant))
}

fn handle_terminate(
    id_str: &str,
    _req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    state.terminate_requests += 1;
    let Ok(id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some(sb) = state.sandboxes.get_mut(&id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };

    let outcome = if sb.exit.is_some() {
        TerminateOutcome::AlreadyExited
    } else {
        sb.state = "exited".to_owned();
        sb.exit = Some(SandboxExit {
            reason: ExitReason::Exited,
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            exit_count: 1,
        });
        TerminateOutcome::Delivered
    };

    let resp = TerminateResponse {
        job_id: id,
        status: outcome,
    };
    if wants_json {
        {
            let val = parse_json(&resp.to_json_string()).expect("valid response json");
            RawResponse::json(200, "OK", &val)
        }
    } else {
        RawResponse::text(
            200,
            "OK",
            format!(
                "job_id={}\nstatus={}\n",
                sb.id_string(),
                resp.status.as_str()
            ),
        )
    }
}

fn handle_exec(
    id_str: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    if state.strict_g1 {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "exec is not implemented in strict G1 mode (M2 feature)",
        );
    }
    let Ok(id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some(sb) = state.sandboxes.get(&id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    if sb.is_exited() {
        return RawResponse::error(
            wants_json,
            409,
            "Conflict",
            "sandbox_exited",
            "cannot exec in an exited sandbox",
        );
    }

    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "non-UTF-8 exec body",
            );
        }
    };
    let val = match parse_json(body_str) {
        Ok(v) => v,
        Err(e) => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                &e.to_string(),
            );
        }
    };
    let cmd: Vec<String> = match val.get("command").and_then(JsonValue::as_array) {
        Some(arr) if !arr.is_empty() => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return RawResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "exec `command` entries must be strings",
                    );
                };
                out.push(s.to_owned());
            }
            out
        }
        _ => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "exec requires a non-empty `command` array",
            );
        }
    };

    let workdir = val
        .get("workdir")
        .and_then(JsonValue::as_str)
        .unwrap_or("/");
    let env_map = val.get("env").and_then(JsonValue::as_object);
    let do_snapshot = val
        .get("snapshot")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    // Safe deterministic in-process command simulation (never executes host processes).
    let (exit_code, stdout, stderr) = match cmd[0].as_str() {
        "echo" => (0, format!("{}\n", cmd[1..].join(" ")), String::new()),
        "true" => (0, String::new(), String::new()),
        "false" => (1, String::new(), String::new()),
        "pwd" => (0, format!("{workdir}\n"), String::new()),
        "env" => {
            let mut out = String::new();
            if let Some(map) = env_map {
                for (k, v) in map {
                    if let Some(vs) = v.as_str() {
                        out.push_str(k);
                        out.push('=');
                        out.push_str(vs);
                        out.push('\n');
                    }
                }
            }
            (0, out, String::new())
        }
        "exit" => {
            let code = cmd.get(1).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
            (code, String::new(), String::new())
        }
        _ => (0, format!("[sim] exec: {}\n", cmd.join(" ")), String::new()),
    };

    let snapshot_id = if do_snapshot {
        Some(state.alloc_snapshot(id, SnapshotMode::Pass))
    } else {
        None
    };

    let mut obj = JsonObject::new();
    obj.insert("exit_code".into(), JsonValue::from(exit_code));
    obj.insert("stdout".into(), JsonValue::from(stdout));
    obj.insert("stderr".into(), JsonValue::from(stderr));
    obj.insert(
        "snapshot_id".into(),
        match snapshot_id {
            Some(s) => JsonValue::String(s),
            None => JsonValue::Null,
        },
    );
    RawResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_snapshot(
    id_str: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    if state.strict_g1 {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "snapshot is not implemented in strict G1 mode (M2 feature)",
        );
    }
    let Ok(id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some(sb) = state.sandboxes.get(&id) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };

    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "non-UTF-8 snapshot body",
            );
        }
    };
    let mode = if body_str.is_empty() {
        SnapshotMode::Fork
    } else if body_str.starts_with('{') {
        let val = match parse_json(body_str) {
            Ok(v) => v,
            Err(e) => {
                return RawResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &e.to_string(),
                );
            }
        };
        match val.get("mode").and_then(JsonValue::as_str) {
            Some(m) => match SnapshotMode::parse(m) {
                Ok(parsed) => parsed,
                Err(e) => {
                    return RawResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &e.to_string(),
                    );
                }
            },
            None => SnapshotMode::Fork,
        }
    } else {
        SnapshotMode::Fork
    };

    let snapshot_id = if sb.state == "stopped" && mode == SnapshotMode::Stop {
        let Some(snapshot_id) = sb
            .last_snapshot_id
            .as_ref()
            .filter(|id| state.snapshots.contains(*id))
            .cloned()
        else {
            return RawResponse::error(
                wants_json,
                409,
                "Conflict",
                "stop_not_recorded",
                &format!("sandbox {id} has no recorded stop snapshot"),
            );
        };
        snapshot_id
    } else if sb.state == "running" {
        let snapshot_id = state.alloc_snapshot(id, mode);
        if let Some(sb) = state.sandboxes.get_mut(&id) {
            sb.last_snapshot_id = Some(snapshot_id.clone());
            if mode == SnapshotMode::Stop {
                sb.state = "stopped".to_owned();
            }
        }
        snapshot_id
    } else {
        return RawResponse::error(
            wants_json,
            409,
            "Conflict",
            "not_running",
            &format!("sandbox {id} is {}", sb.state),
        );
    };

    let snap = Snapshot {
        job_id: Some(id),
        mode: Some(mode),
        snapshot_id,
    };
    let val = parse_json(&snap.to_json_string()).expect("valid snapshot json");
    RawResponse::json(200, "OK", &val)
}

fn handle_delete_snapshot(
    snapshot_id: &str,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    if state.strict_g1 {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "snapshot delete is not implemented in strict G1 mode (M3 feature)",
        );
    }
    if let Err(e) = validate_snapshot_id(snapshot_id) {
        return RawResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_snapshot_id",
            &e.to_string(),
        );
    }
    if !state.snapshots.remove(snapshot_id) {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "snapshot_not_found",
            &format!("snapshot `{snapshot_id}` not found"),
        );
    }
    if wants_json {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(true));
        obj.insert("id".into(), JsonValue::from(snapshot_id));
        RawResponse::json(200, "OK", &JsonValue::Object(obj))
    } else {
        RawResponse::text(200, "OK", format!("deleted {snapshot_id}\n"))
    }
}

fn handle_fork(
    id_str: &str,
    req: &ParsedRequest,
    state: &mut SimState,
    wants_json: bool,
) -> RawResponse {
    if state.strict_g1 {
        return RawResponse::error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "fork is not implemented in strict G1 mode (M3 feature)",
        );
    }
    let Ok(source_id) = parse_job_id(id_str) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };
    let Some((src_tier, src_outcome, src_image)) = state.sandboxes.get(&source_id).map(|sb| {
        (
            sb.tier.unwrap_or_default(),
            sb.preemption_outcome.unwrap_or_default(),
            sb.image.clone(),
        )
    }) else {
        return RawResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            "sandbox not found",
        );
    };

    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s.trim(),
        Err(_) => {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "non-UTF-8 fork body",
            );
        }
    };

    let mut req_id: Option<String> = None;
    let mut tier = src_tier;
    let mut outcome = src_outcome;

    if !body_str.is_empty() {
        let val = match parse_json(body_str) {
            Ok(v) => v,
            Err(e) => {
                return RawResponse::error(
                    wants_json,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &e.to_string(),
                );
            }
        };
        if !matches!(val, JsonValue::Object(_)) {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "fork request body must be a JSON object",
            );
        }
        if val.get("request_id").is_some() {
            return RawResponse::error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                "unknown or removed field `request_id`; use the `Idempotency-Key` header",
            );
        }
        if let Some(s) = val.get("tier").and_then(JsonValue::as_str) {
            match parse_job_tier(s) {
                Ok(t) => {
                    if let Some(resp) = refuse_unscheduled_tier(t, wants_json) {
                        return resp;
                    }
                    tier = t;
                }
                Err(e) => {
                    return RawResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &e.to_string(),
                    );
                }
            }
        }
        if let Some(s) = val.get("preemption_outcome").and_then(JsonValue::as_str) {
            match parse_preemption_outcome(s) {
                Ok(p) => outcome = p,
                Err(e) => {
                    return RawResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        &e.to_string(),
                    );
                }
            }
        }
    }

    if let Some(hdr) = req.header("idempotency-key") {
        let trimmed = hdr.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            if let Some(ref body_id) = req_id {
                if *body_id != trimmed {
                    return RawResponse::error(
                        wants_json,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "conflicting `request_id` body field and `Idempotency-Key` header",
                    );
                }
            } else {
                req_id = Some(trimmed);
            }
        }
    }

    let req_key = req_id.unwrap_or_else(|| encode_hex(&generate_request_id()));
    if let Some(&existing_id) = state.idempotency.get(&req_key)
        && let Some(existing) = state.sandboxes.get(&existing_id)
    {
        return format_sandbox_response(existing, 200, "OK", wants_json);
    }

    let new_id = state.alloc_job_id();
    let info = SandboxInfo {
        job_id: new_id,
        state: "running".to_owned(),
        runtime: Some(JobRuntime::Warden),
        worker_id: Some(1),
        attempt: Some(Attempt(1)),
        epoch: Some(PlacementEpoch(1)),
        control_endpoint: Some(format!("sim://worker-1/{}", new_id)),
        tier: Some(tier),
        batch_start_deadline_unix_ms: None,
        preemption_outcome: Some(outcome),
        image: src_image,
        region: None,
        placed_region: None,
        spec_digest: None,
        last_snapshot_id: None,
        exit: None,
        idle_timeout_ms: None,
        auto_pause: None,
        auto_resume: None,
    };
    let src_resources = state
        .sandbox_resources
        .get(&source_id)
        .copied()
        .unwrap_or((DEFAULT_SIM_CPU_MILLIS, DEFAULT_SIM_MEMORY_MIB));
    state.idempotency.insert(req_key, new_id);
    state.sandboxes.insert(new_id, info.clone());
    state.sandbox_resources.insert(new_id, src_resources);
    format_sandbox_response(&info, 201, "Created", wants_json)
}

fn dispatch_service_tokens(req: &ParsedRequest, path: &str, state: &mut SimState) -> RawResponse {
    let bad_route = || RawResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    let (scope, token_id) = if let Some(rest) = path.strip_prefix("/v1/services/") {
        let Some((service_id, tail)) = rest.split_once('/') else {
            return bad_route();
        };
        let Some(tail) = tail.strip_prefix("tokens") else {
            return bad_route();
        };
        let token_id = match tail {
            "" => None,
            t => match t.strip_prefix('/') {
                Some(id) if !id.is_empty() && !id.contains('/') => Some(id),
                _ => return bad_route(),
            },
        };
        (ServiceTokenScope::Service(service_id.to_owned()), token_id)
    } else if let Some(rest) = path.strip_prefix("/v1/service-tokens") {
        let token_id = match rest {
            "" => None,
            t => match t.strip_prefix('/') {
                Some(id) if !id.is_empty() && !id.contains('/') => Some(id),
                _ => return bad_route(),
            },
        };
        (ServiceTokenScope::Workspace, token_id)
    } else {
        return bad_route();
    };

    let tenant_id = match req.query_param("tenant_id") {
        None => DEFAULT_SIM_TENANT_ID,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(tid) if tid != 0 => tid,
            _ => {
                return RawResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`tenant_id` must be a non-zero unsigned integer",
                );
            }
        },
    };

    match (req.method.as_str(), token_id) {
        ("POST", None) => {
            let label = if req.body.iter().all(u8::is_ascii_whitespace) {
                String::new()
            } else {
                let body_str = match std::str::from_utf8(&req.body) {
                    Ok(s) => s.trim(),
                    Err(_) => {
                        return RawResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            "request body must be valid UTF-8",
                        );
                    }
                };
                match parse_json(body_str) {
                    Ok(JsonValue::Object(obj)) => match obj.get("label") {
                        None | Some(JsonValue::Null) => String::new(),
                        Some(JsonValue::String(s)) => s.trim().to_owned(),
                        Some(_) => {
                            return RawResponse::error(
                                true,
                                400,
                                "Bad Request",
                                "invalid_request",
                                "`label` must be a string",
                            );
                        }
                    },
                    _ => {
                        return RawResponse::error(
                            true,
                            400,
                            "Bad Request",
                            "invalid_request",
                            "request body must be a JSON object",
                        );
                    }
                }
            };
            let n = state.next_service_token;
            state.next_service_token += 1;
            let token_id = format_opaque_id_u64(ID_PREFIX_TOK, n);
            let token = format!("rvst_{token_id}.simsecret{n:016x}");
            let metadata = ServiceTokenMetadata {
                token_id,
                tenant_id,
                scope,
                label,
                created_at_unix_ms: now_unix_ms(),
            };
            state.service_tokens.push(metadata.clone());
            let issued = IssuedServiceToken { metadata, token };
            let val = parse_json(&issued.to_json_string()).expect("valid token json");
            RawResponse::json(201, "Created", &val).with_header("Cache-Control", "no-store")
        }
        ("GET" | "HEAD", None) => {
            let tokens: Vec<ServiceTokenMetadata> = state
                .service_tokens
                .iter()
                .filter(|t| t.tenant_id == tenant_id && t.scope == scope)
                .cloned()
                .collect();
            let list = ServiceTokenList { tenant_id, tokens };
            let val = parse_json(&list.to_json_string()).expect("valid token list json");
            RawResponse::json(200, "OK", &val)
        }
        ("DELETE", Some(id)) => {
            let Some(pos) = state
                .service_tokens
                .iter()
                .position(|t| t.tenant_id == tenant_id && t.scope == scope && t.token_id == id)
            else {
                return RawResponse::error(
                    true,
                    404,
                    "Not Found",
                    "not_found",
                    "service token not found",
                );
            };
            state.service_tokens.remove(pos);
            let resp = RevokedServiceToken {
                deleted: true,
                id: id.to_owned(),
            };
            {
                let val = parse_json(&resp.to_json_string()).expect("valid response json");
                RawResponse::json(200, "OK", &val)
            }
        }
        _ => RawResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "tokens: POST, GET; a token: DELETE",
        ),
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn read_line_limited<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_len: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP line exceeded limit",
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = buf.len();
        if total + take > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP line exceeded limit",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        total += take;
    }
}
