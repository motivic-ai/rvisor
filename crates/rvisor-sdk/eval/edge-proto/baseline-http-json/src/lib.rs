#![forbid(unsafe_code)]

//! Pure-stdlib HTTP/1.1 keep-alive + JSON baseline matching rvisor's v1 JSON API.

pub mod codec;
pub mod json;

use std::fmt::{self, Write as _};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use edge_proto_common::{BackendSandbox, DEFAULT_MAX_MSG_BYTES, MockBackend};

use crate::codec::{decode_base64, decode_hex, encode_base64, encode_hex};
use crate::json::{JsonValue, parse_json, write_json_string};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const SERVER_READ_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Error returned by [`HttpJsonClient`] or server helpers.
#[derive(Debug)]
pub enum HttpJsonError {
    Io(io::Error),
    HttpStatus { status: u16, body: String },
    Protocol(String),
}

impl fmt::Display for HttpJsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpJsonError::Io(e) => write!(f, "io error: {e}"),
            HttpJsonError::HttpStatus { status, body } => {
                write!(f, "http status {status}: {body}")
            }
            HttpJsonError::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl std::error::Error for HttpJsonError {}

impl From<io::Error> for HttpJsonError {
    fn from(e: io::Error) -> Self {
        HttpJsonError::Io(e)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateSandboxReq {
    pub request_id: [u8; 16],
    pub spec_digest: [u8; 32],
    pub image_digest: [u8; 32],
    pub tier: u8,
    pub preemption: u8,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub wait_ready: bool,
    pub name: String,
}

impl Default for CreateSandboxReq {
    fn default() -> Self {
        Self {
            request_id: [0u8; 16],
            spec_digest: [0x11u8; 32],
            image_digest: [0x22u8; 32],
            tier: 0,
            preemption: 0,
            cpu_millis: 500,
            memory_mib: 256,
            wait_ready: false,
            name: "bench-sb".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateSandboxResp {
    pub job_shard: u16,
    pub job_seq: u64,
    pub state: u8,
    pub deduplicated: bool,
    pub worker_id: u64,
    pub attempt: u32,
    pub epoch: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxRecordJson {
    pub job_shard: u16,
    pub job_seq: u64,
    pub state: u8,
    pub tier: u8,
    pub preemption: u8,
    pub worker_id: u64,
    pub attempt: u32,
    pub epoch: u64,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub exit_code: i32,
    pub exit_count: u64,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminateSandboxResp {
    pub job_shard: u16,
    pub job_seq: u64,
    pub status: u8,
    pub exit_code: i32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecChunkJson {
    pub seq: u32,
    pub data: Vec<u8>,
}

fn state_to_str(state: u8) -> &'static str {
    match state {
        0 => "pending",
        1 => "running",
        2 => "exited",
        _ => "unknown",
    }
}

fn parse_state(s: &str) -> u8 {
    match s {
        "pending" => 0,
        "running" => 1,
        "exited" => 2,
        _ => 0,
    }
}

fn tier_to_str(tier: u8) -> &'static str {
    match tier {
        1 => "spot",
        _ => "on-demand",
    }
}

fn parse_tier(s: &str) -> u8 {
    match s {
        "spot" => 1,
        _ => 0,
    }
}

fn preemption_to_str(p: u8) -> &'static str {
    match p {
        1 => "stop",
        2 => "terminate",
        _ => "move",
    }
}

fn parse_preemption(s: &str) -> u8 {
    match s {
        "stop" => 1,
        "terminate" => 2,
        _ => 0,
    }
}

fn parse_job_id(s: &str) -> Result<(u16, u64), String> {
    let (shard_s, seq_s) = s
        .split_once(':')
        .ok_or_else(|| format!("invalid job_id `{s}`: missing ':'"))?;
    let shard: u16 = shard_s
        .parse()
        .map_err(|_| format!("invalid job_shard `{shard_s}`"))?;
    let seq: u64 = seq_s
        .parse()
        .map_err(|_| format!("invalid job_seq `{seq_s}`"))?;
    Ok((shard, seq))
}

fn write_sandbox_json(out: &mut String, sb: &BackendSandbox) {
    let _ = write!(
        out,
        "{{\"job_id\":\"{}:{}\",\"state\":\"{}\",\"tier\":\"{}\",\"preemption_outcome\":\"{}\",\"worker_id\":{},\"attempt\":{},\"epoch\":{},\"cpu_millis\":{},\"memory_mib\":{},\"exit_code\":{},\"exit_count\":{},\"name\":",
        sb.job_shard,
        sb.job_seq,
        state_to_str(sb.state),
        tier_to_str(sb.tier),
        preemption_to_str(sb.preemption),
        sb.worker_id,
        sb.attempt,
        sb.epoch,
        sb.cpu_millis,
        sb.memory_mib,
        sb.exit_code,
        sb.exit_count,
    );
    write_json_string(out, &sb.name);
    out.push('}');
}

fn parse_sandbox_json(val: &JsonValue) -> Result<SandboxRecordJson, HttpJsonError> {
    let obj = val
        .as_object()
        .ok_or_else(|| HttpJsonError::Protocol("expected sandbox JSON object".to_owned()))?;
    let job_id_str = obj
        .get("job_id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HttpJsonError::Protocol("missing job_id".to_owned()))?;
    let (job_shard, job_seq) = parse_job_id(job_id_str).map_err(HttpJsonError::Protocol)?;
    let state = obj
        .get("state")
        .and_then(JsonValue::as_str)
        .map(parse_state)
        .unwrap_or(0);
    let tier = obj
        .get("tier")
        .and_then(JsonValue::as_str)
        .map(parse_tier)
        .unwrap_or(0);
    let preemption = obj
        .get("preemption_outcome")
        .or_else(|| obj.get("preemption"))
        .and_then(JsonValue::as_str)
        .map(parse_preemption)
        .unwrap_or(0);
    let worker_id = obj
        .get("worker_id")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let attempt = obj.get("attempt").and_then(JsonValue::as_u64).unwrap_or(0) as u32;
    let epoch = obj.get("epoch").and_then(JsonValue::as_u64).unwrap_or(0);
    let cpu_millis = obj
        .get("cpu_millis")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0) as u32;
    let memory_mib = obj
        .get("memory_mib")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0) as u32;
    let exit_code = obj
        .get("exit_code")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0) as i32;
    let exit_count = obj
        .get("exit_count")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(SandboxRecordJson {
        job_shard,
        job_seq,
        state,
        tier,
        preemption,
        worker_id,
        attempt,
        epoch,
        cpu_millis,
        memory_mib,
        exit_code,
        exit_count,
        name,
    })
}

/// Pure-stdlib HTTP/1.1 keep-alive + JSON server backed by [`MockBackend`].
pub struct HttpJsonServer {
    addr: SocketAddr,
    backend: Arc<MockBackend>,
    stop: Arc<AtomicBool>,
    accept_handle: Option<JoinHandle<()>>,
    conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl HttpJsonServer {
    /// Bind an ephemeral loopback port (`127.0.0.1:0`) with `DEFAULT_MAX_MSG_BYTES`.
    pub fn start() -> io::Result<Self> {
        Self::bind("127.0.0.1:0", DEFAULT_MAX_MSG_BYTES)
    }

    /// Bind an ephemeral loopback port (`127.0.0.1:0`) with custom `max_msg_bytes`.
    pub fn start_with_max_msg_bytes(max_msg_bytes: usize) -> io::Result<Self> {
        Self::bind("127.0.0.1:0", max_msg_bytes)
    }

    /// Bind a specific listen address with custom `max_msg_bytes`.
    pub fn bind(listen: &str, max_msg_bytes: usize) -> io::Result<Self> {
        let listener = TcpListener::bind(listen)?;
        let addr = listener.local_addr()?;
        let backend = Arc::new(MockBackend::new());
        let stop = Arc::new(AtomicBool::new(false));
        let conn_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let backend_c = Arc::clone(&backend);
        let stop_c = Arc::clone(&stop);
        let handles_c = Arc::clone(&conn_handles);

        let accept_handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_c.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if stop_c.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(SERVER_READ_POLL_TIMEOUT));
                let b = Arc::clone(&backend_c);
                let s = Arc::clone(&stop_c);
                let h = thread::spawn(move || {
                    handle_connection(stream, &b, &s, max_msg_bytes);
                });
                let mut guard = handles_c.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|jh| !jh.is_finished());
                guard.push(h);
            }
        });

        Ok(Self {
            addr,
            backend,
            stop,
            accept_handle: Some(accept_handle),
            conn_handles,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn backend(&self) -> &Arc<MockBackend> {
        &self.backend
    }
}

impl Drop for HttpJsonServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock listener.incoming() with a loopback poke.
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        let handles = {
            let mut g = self.conn_handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

enum ReadReqStatus {
    Request(ParsedRequest),
    TooLarge,
    BadRequest(&'static str),
    Closed,
}

struct ParsedRequest {
    method: String,
    target: String,
    authorization: Option<String>,
    keep_alive: bool,
    body: Vec<u8>,
}

fn read_line_with_stop(
    reader: &mut BufReader<TcpStream>,
    buf: &mut String,
    stop: &AtomicBool,
    limit: usize,
) -> io::Result<Option<usize>> {
    buf.clear();
    loop {
        match reader.read_line(buf) {
            Ok(0) => return Ok(None),
            Ok(n) => {
                if buf.len() > limit {
                    return Err(io::Error::new(ErrorKind::InvalidData, "line too long"));
                }
                return Ok(Some(n));
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Ok(None);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn read_exact_with_stop(
    reader: &mut BufReader<TcpStream>,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        match reader.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn read_http_request(
    reader: &mut BufReader<TcpStream>,
    line: &mut String,
    stop: &AtomicBool,
    max_msg_bytes: usize,
) -> ReadReqStatus {
    let req_line_len = match read_line_with_stop(reader, line, stop, MAX_HEADER_BYTES) {
        Ok(Some(n)) => n,
        Ok(None) => return ReadReqStatus::Closed,
        Err(_) => return ReadReqStatus::TooLarge,
    };
    let mut header_bytes = req_line_len;
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let Some(method) = parts.next().map(ToOwned::to_owned) else {
        return ReadReqStatus::BadRequest("empty request line");
    };
    let Some(target) = parts.next().map(ToOwned::to_owned) else {
        return ReadReqStatus::BadRequest("missing target");
    };
    let version = parts.next().unwrap_or("HTTP/1.1");
    let mut keep_alive = !version.eq_ignore_ascii_case("HTTP/1.0");
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut authorization: Option<String> = None;

    loop {
        let n = match read_line_with_stop(reader, line, stop, MAX_HEADER_BYTES) {
            Ok(Some(n)) => n,
            Ok(None) => return ReadReqStatus::Closed,
            Err(_) => return ReadReqStatus::TooLarge,
        };
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return ReadReqStatus::TooLarge;
        }
        let hdr = line.trim_end_matches(['\r', '\n']);
        if hdr.is_empty() {
            break;
        }
        if let Some((name, val)) = hdr.split_once(':') {
            let val = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                match val.parse::<usize>() {
                    Ok(v) => content_length = Some(v),
                    Err(_) => return ReadReqStatus::BadRequest("invalid content-length"),
                }
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(val.to_owned());
            } else if name.eq_ignore_ascii_case("connection") {
                if val.eq_ignore_ascii_case("close") {
                    keep_alive = false;
                } else if val.eq_ignore_ascii_case("keep-alive") {
                    keep_alive = true;
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            match read_line_with_stop(reader, line, stop, 1024) {
                Ok(Some(_)) => {}
                Ok(None) => return ReadReqStatus::Closed,
                Err(_) => return ReadReqStatus::BadRequest("invalid chunk header"),
            }
            let size_hex = line
                .trim_end_matches(['\r', '\n'])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
                return ReadReqStatus::BadRequest("invalid chunk length");
            };
            if chunk_len == 0 {
                // Consume trailer terminator.
                while let Ok(Some(_)) = read_line_with_stop(reader, line, stop, 1024) {
                    if line.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len().saturating_add(chunk_len) > max_msg_bytes {
                return ReadReqStatus::TooLarge;
            }
            let old_len = body.len();
            body.resize(old_len + chunk_len, 0);
            match read_exact_with_stop(reader, &mut body[old_len..], stop) {
                Ok(true) => {}
                _ => return ReadReqStatus::Closed,
            }
            let mut crlf = [0u8; 2];
            match read_exact_with_stop(reader, &mut crlf, stop) {
                Ok(true) => {}
                _ => return ReadReqStatus::Closed,
            }
        }
    } else if let Some(len) = content_length {
        if len > max_msg_bytes {
            return ReadReqStatus::TooLarge;
        }
        if len > 0 {
            body.resize(len, 0);
            match read_exact_with_stop(reader, &mut body, stop) {
                Ok(true) => {}
                _ => return ReadReqStatus::Closed,
            }
        }
    }

    ReadReqStatus::Request(ParsedRequest {
        method,
        target,
        authorization,
        keep_alive,
        body,
    })
}

fn write_json_response(
    writer: &mut TcpStream,
    out_buf: &mut Vec<u8>,
    status: u16,
    reason: &str,
    body: &str,
    keep_alive: bool,
) -> io::Result<()> {
    out_buf.clear();
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let _ = write!(
        out_buf,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    out_buf.extend_from_slice(body.as_bytes());
    writer.write_all(out_buf)
}

fn handle_connection(
    stream: TcpStream,
    backend: &MockBackend,
    stop: &AtomicBool,
    max_msg_bytes: usize,
) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let mut line = String::with_capacity(256);
    let mut resp_body = String::with_capacity(1024);
    let mut wire_buf = Vec::with_capacity(2048);

    while !stop.load(Ordering::Acquire) {
        let req = match read_http_request(&mut reader, &mut line, stop, max_msg_bytes) {
            ReadReqStatus::Request(r) => r,
            ReadReqStatus::TooLarge => {
                let _ = write_json_response(
                    &mut writer,
                    &mut wire_buf,
                    413,
                    "Payload Too Large",
                    r#"{"error":"payload too large"}"#,
                    false,
                );
                break;
            }
            ReadReqStatus::BadRequest(msg) => {
                resp_body.clear();
                resp_body.push_str(r#"{"error":"#);
                write_json_string(&mut resp_body, msg);
                resp_body.push('}');
                let _ = write_json_response(
                    &mut writer,
                    &mut wire_buf,
                    400,
                    "Bad Request",
                    &resp_body,
                    false,
                );
                break;
            }
            ReadReqStatus::Closed => break,
        };

        let (path, query) = req
            .target
            .split_once('?')
            .unwrap_or((req.target.as_str(), ""));

        if req.method == "GET" && path == "/healthz" {
            if write_json_response(
                &mut writer,
                &mut wire_buf,
                200,
                "OK",
                r#"{"status":"ok"}"#,
                req.keep_alive,
            )
            .is_err()
                || !req.keep_alive
            {
                break;
            }
            continue;
        }

        if !MockBackend::verify_auth(req.authorization.as_deref()) {
            if write_json_response(
                &mut writer,
                &mut wire_buf,
                401,
                "Unauthorized",
                r#"{"error":"unauthorized"}"#,
                req.keep_alive,
            )
            .is_err()
                || !req.keep_alive
            {
                break;
            }
            continue;
        }

        resp_body.clear();
        let write_res = match (req.method.as_str(), path) {
            ("POST", "/v1/sandboxes") => handle_create(&req.body, backend, &mut resp_body)
                .and_then(|(status, reason)| {
                    write_json_response(
                        &mut writer,
                        &mut wire_buf,
                        status,
                        reason,
                        &resp_body,
                        req.keep_alive,
                    )
                    .map_err(|e| (0u16, e.to_string()))
                }),
            ("GET", "/v1/sandboxes") => {
                let limit = parse_query_limit(query).unwrap_or(100);
                let items = backend.list(limit);
                resp_body.push_str(r#"{"sandboxes":["#);
                for (i, sb) in items.iter().enumerate() {
                    if i > 0 {
                        resp_body.push(',');
                    }
                    write_sandbox_json(&mut resp_body, sb);
                }
                resp_body.push_str("]}");
                write_json_response(
                    &mut writer,
                    &mut wire_buf,
                    200,
                    "OK",
                    &resp_body,
                    req.keep_alive,
                )
                .map_err(|e| (0u16, e.to_string()))
            }
            ("GET", p) if p.starts_with("/v1/sandboxes/") => {
                let id_str = &p["/v1/sandboxes/".len()..];
                if id_str.contains('/') {
                    Err((404, "not found".to_owned()))
                } else {
                    match parse_job_id(id_str) {
                        Ok((_shard, seq)) => match backend.get(seq) {
                            Some(sb) => {
                                write_sandbox_json(&mut resp_body, &sb);
                                write_json_response(
                                    &mut writer,
                                    &mut wire_buf,
                                    200,
                                    "OK",
                                    &resp_body,
                                    req.keep_alive,
                                )
                                .map_err(|e| (0u16, e.to_string()))
                            }
                            None => Err((404, "sandbox not found".to_owned())),
                        },
                        Err(e) => Err((400, e)),
                    }
                }
            }
            ("POST", p) if p.starts_with("/v1/sandboxes/") && p.ends_with("/terminate") => {
                let id_str = &p["/v1/sandboxes/".len()..p.len().saturating_sub("/terminate".len())];
                match parse_job_id(id_str) {
                    Ok((shard, seq)) => match backend.terminate(seq) {
                        Some((status_code, exit_code)) => {
                            let _ = write!(
                                resp_body,
                                "{{\"job_id\":\"{shard}:{seq}\",\"status\":{status_code},\"exit_code\":{exit_code}}}"
                            );
                            write_json_response(
                                &mut writer,
                                &mut wire_buf,
                                200,
                                "OK",
                                &resp_body,
                                req.keep_alive,
                            )
                            .map_err(|e| (0u16, e.to_string()))
                        }
                        None => Err((404, "sandbox not found".to_owned())),
                    },
                    Err(e) => Err((400, e)),
                }
            }
            ("POST", p) if p.starts_with("/v1/sandboxes/") && p.ends_with("/exec") => {
                let id_str = &p["/v1/sandboxes/".len()..p.len().saturating_sub("/exec".len())];
                match parse_job_id(id_str) {
                    Ok((_shard, _seq)) => handle_stream_exec(
                        &req.body,
                        &mut writer,
                        &mut wire_buf,
                        backend,
                        stop,
                        req.keep_alive,
                    ),
                    Err(e) => Err((400, e)),
                }
            }
            _ => Err((404, "not found".to_owned())),
        };

        if let Err((status, msg)) = write_res {
            if status == 0 {
                // Socket write error; close connection.
                break;
            }
            resp_body.clear();
            resp_body.push_str(r#"{"error":"#);
            write_json_string(&mut resp_body, &msg);
            resp_body.push('}');
            let reason = match status {
                400 => "Bad Request",
                404 => "Not Found",
                413 => "Payload Too Large",
                _ => "Internal Server Error",
            };
            if write_json_response(
                &mut writer,
                &mut wire_buf,
                status,
                reason,
                &resp_body,
                req.keep_alive,
            )
            .is_err()
            {
                break;
            }
        }

        if !req.keep_alive {
            break;
        }
    }
}

fn parse_query_limit(query: &str) -> Option<usize> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "limit"
            && let Ok(n) = v.parse::<usize>()
        {
            return Some(n);
        }
    }
    None
}

fn handle_create(
    body: &[u8],
    backend: &MockBackend,
    resp_body: &mut String,
) -> Result<(u16, &'static str), (u16, String)> {
    let text = std::str::from_utf8(body).map_err(|e| (400, format!("invalid utf-8: {e}")))?;
    let parsed = parse_json(text).map_err(|e| (400, format!("invalid json: {e}")))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| (400, "expected json object".to_owned()))?;

    let mut request_id = [0u8; 16];
    if let Some(hex) = obj.get("request_id").and_then(JsonValue::as_str) {
        let bytes = decode_hex(hex).map_err(|e| (400, format!("invalid request_id: {e}")))?;
        if bytes.len() != 16 {
            return Err((400, "request_id must be 16 bytes".to_owned()));
        }
        request_id.copy_from_slice(&bytes);
    }

    let tier = obj
        .get("tier")
        .and_then(JsonValue::as_str)
        .map(parse_tier)
        .or_else(|| obj.get("tier").and_then(JsonValue::as_u64).map(|v| v as u8))
        .unwrap_or(0);
    let preemption = obj
        .get("preemption_outcome")
        .or_else(|| obj.get("preemption"))
        .and_then(JsonValue::as_str)
        .map(parse_preemption)
        .or_else(|| {
            obj.get("preemption")
                .and_then(JsonValue::as_u64)
                .map(|v| v as u8)
        })
        .unwrap_or(0);
    let cpu_millis = obj
        .get("cpu_millis")
        .and_then(JsonValue::as_u64)
        .unwrap_or(500) as u32;
    let memory_mib = obj
        .get("memory_mib")
        .and_then(JsonValue::as_u64)
        .unwrap_or(256) as u32;
    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or("sandbox")
        .to_owned();

    let (sb, dedup) = backend.create(request_id, tier, preemption, cpu_millis, memory_mib, name);
    let _ = write!(
        resp_body,
        "{{\"job_id\":\"{}:{}\",\"state\":\"{}\",\"deduplicated\":{},\"worker_id\":{},\"attempt\":{},\"epoch\":{}}}",
        sb.job_shard,
        sb.job_seq,
        state_to_str(sb.state),
        dedup,
        sb.worker_id,
        sb.attempt,
        sb.epoch
    );
    if dedup {
        Ok((200, "OK"))
    } else {
        Ok((201, "Created"))
    }
}

fn handle_stream_exec(
    body: &[u8],
    writer: &mut TcpStream,
    wire_buf: &mut Vec<u8>,
    backend: &MockBackend,
    stop: &AtomicBool,
    keep_alive: bool,
) -> Result<(), (u16, String)> {
    let text = std::str::from_utf8(body).map_err(|e| (400, format!("invalid utf-8: {e}")))?;
    let parsed = parse_json(text).map_err(|e| (400, format!("invalid json: {e}")))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| (400, "expected json object".to_owned()))?;

    let chunk_count = obj
        .get("chunk_count")
        .and_then(JsonValue::as_u64)
        .unwrap_or(1) as u32;
    let chunk_bytes = obj
        .get("chunk_bytes")
        .and_then(JsonValue::as_u64)
        .unwrap_or(1024) as usize;
    let delay_ms = obj.get("delay_ms").and_then(JsonValue::as_u64).unwrap_or(0);

    // Validate optional stdin_b64 if present.
    if let Some(b64) = obj.get("stdin_b64").and_then(JsonValue::as_str) {
        let _ = decode_base64(b64).map_err(|e| (400, format!("invalid stdin_b64: {e}")))?;
    }

    let conn = if keep_alive { "keep-alive" } else { "close" };
    wire_buf.clear();
    let _ = write!(
        wire_buf,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: {conn}\r\n\r\n"
    );
    if writer.write_all(wire_buf).is_err() {
        backend.record_cancellation();
        return Err((0, "client disconnected".to_owned()));
    }

    let mut raw_chunk = vec![0u8; chunk_bytes];
    let mut line = String::with_capacity(chunk_bytes * 4 / 3 + 64);
    for seq in 0..chunk_count {
        if delay_ms > 0 {
            if stop.load(Ordering::Acquire) {
                backend.record_cancellation();
                return Err((0, "server stopped".to_owned()));
            }
            thread::sleep(Duration::from_millis(delay_ms));
        }
        raw_chunk.fill((seq as u8).wrapping_add(0x41));
        let b64 = encode_base64(&raw_chunk);
        line.clear();
        let _ = writeln!(line, "{{\"seq\":{seq},\"data_b64\":\"{b64}\"}}");
        wire_buf.clear();
        let _ = write!(wire_buf, "{:x}\r\n", line.len());
        wire_buf.extend_from_slice(line.as_bytes());
        wire_buf.extend_from_slice(b"\r\n");
        if writer.write_all(wire_buf).is_err() {
            backend.record_cancellation();
            return Err((0, "client disconnected mid-stream".to_owned()));
        }
    }

    if writer.write_all(b"0\r\n\r\n").is_err() {
        backend.record_cancellation();
        return Err((0, "client disconnected at stream end".to_owned()));
    }
    Ok(())
}

/// Persistent HTTP/1.1 keep-alive client (`TCP_NODELAY` enabled).
pub struct HttpJsonClient {
    addr: SocketAddr,
    host_header: String,
    token: Option<String>,
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    line_buf: String,
    req_buf: Vec<u8>,
}

impl HttpJsonClient {
    pub fn connect(addr: SocketAddr, token: impl Into<String>) -> Result<Self, HttpJsonError> {
        let tok = token.into();
        let token_opt = if tok.is_empty() { None } else { Some(tok) };
        Self::connect_with_opt_token(addr, token_opt)
    }

    pub fn connect_unauthenticated(addr: SocketAddr) -> Result<Self, HttpJsonError> {
        Self::connect_with_opt_token(addr, None)
    }

    fn connect_with_opt_token(
        addr: SocketAddr,
        token: Option<String>,
    ) -> Result<Self, HttpJsonError> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let writer = stream.try_clone()?;
        let reader = BufReader::with_capacity(16 * 1024, stream);
        Ok(Self {
            addr,
            host_header: addr.to_string(),
            token,
            reader,
            writer,
            line_buf: String::with_capacity(256),
            req_buf: Vec::with_capacity(2048),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    pub fn create(&mut self, req: &CreateSandboxReq) -> Result<CreateSandboxResp, HttpJsonError> {
        let mut body = String::with_capacity(256);
        let _ = write!(
            body,
            "{{\"request_id\":\"{}\",\"spec_digest\":\"{}\",\"image_digest\":\"{}\",\"tier\":\"{}\",\"preemption_outcome\":\"{}\",\"cpu_millis\":{},\"memory_mib\":{},\"wait_ready\":{},\"name\":",
            encode_hex(&req.request_id),
            encode_hex(&req.spec_digest),
            encode_hex(&req.image_digest),
            tier_to_str(req.tier),
            preemption_to_str(req.preemption),
            req.cpu_millis,
            req.memory_mib,
            req.wait_ready,
        );
        write_json_string(&mut body, &req.name);
        body.push('}');

        let (status, resp_body) = self.request_buffered("POST", "/v1/sandboxes", Some(&body))?;
        if status != 200 && status != 201 {
            return Err(HttpJsonError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let val = parse_json(&resp_body).map_err(HttpJsonError::Protocol)?;
        let obj = val
            .as_object()
            .ok_or_else(|| HttpJsonError::Protocol("expected JSON object".to_owned()))?;
        let job_id = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| HttpJsonError::Protocol("missing job_id".to_owned()))?;
        let (job_shard, job_seq) = parse_job_id(job_id).map_err(HttpJsonError::Protocol)?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .map(parse_state)
            .unwrap_or(0);
        let deduplicated = obj
            .get("deduplicated")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let worker_id = obj
            .get("worker_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let attempt = obj.get("attempt").and_then(JsonValue::as_u64).unwrap_or(0) as u32;
        let epoch = obj.get("epoch").and_then(JsonValue::as_u64).unwrap_or(0);
        Ok(CreateSandboxResp {
            job_shard,
            job_seq,
            state,
            deduplicated,
            worker_id,
            attempt,
            epoch,
        })
    }

    pub fn get(
        &mut self,
        job_shard: u16,
        job_seq: u64,
    ) -> Result<SandboxRecordJson, HttpJsonError> {
        let path = format!("/v1/sandboxes/{job_shard}:{job_seq}");
        let (status, resp_body) = self.request_buffered("GET", &path, None)?;
        if status != 200 {
            return Err(HttpJsonError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let val = parse_json(&resp_body).map_err(HttpJsonError::Protocol)?;
        parse_sandbox_json(&val)
    }

    pub fn list(&mut self, limit: u32) -> Result<Vec<SandboxRecordJson>, HttpJsonError> {
        let path = format!("/v1/sandboxes?limit={limit}");
        let (status, resp_body) = self.request_buffered("GET", &path, None)?;
        if status != 200 {
            return Err(HttpJsonError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let val = parse_json(&resp_body).map_err(HttpJsonError::Protocol)?;
        let obj = val
            .as_object()
            .ok_or_else(|| HttpJsonError::Protocol("expected list object".to_owned()))?;
        let arr = obj
            .get("sandboxes")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| HttpJsonError::Protocol("missing sandboxes array".to_owned()))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            out.push(parse_sandbox_json(item)?);
        }
        Ok(out)
    }

    pub fn terminate(
        &mut self,
        job_shard: u16,
        job_seq: u64,
        grace_ms: u32,
    ) -> Result<TerminateSandboxResp, HttpJsonError> {
        let path = format!("/v1/sandboxes/{job_shard}:{job_seq}/terminate");
        let body = format!("{{\"grace_ms\":{grace_ms}}}");
        let (status, resp_body) = self.request_buffered("POST", &path, Some(&body))?;
        if status != 200 {
            return Err(HttpJsonError::HttpStatus {
                status,
                body: resp_body,
            });
        }
        let val = parse_json(&resp_body).map_err(HttpJsonError::Protocol)?;
        let obj = val
            .as_object()
            .ok_or_else(|| HttpJsonError::Protocol("expected terminate object".to_owned()))?;
        let job_id = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| HttpJsonError::Protocol("missing job_id".to_owned()))?;
        let (shard, seq) = parse_job_id(job_id).map_err(HttpJsonError::Protocol)?;
        let st = obj.get("status").and_then(JsonValue::as_u64).unwrap_or(0) as u8;
        let exit_code = obj
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0) as i32;
        Ok(TerminateSandboxResp {
            job_shard: shard,
            job_seq: seq,
            status: st,
            exit_code,
        })
    }

    /// Execute a streaming exec request on default sandbox `0:1` returning all chunks.
    pub fn stream_exec(
        &mut self,
        chunk_count: u32,
        chunk_bytes: u32,
    ) -> Result<Vec<ExecChunkJson>, HttpJsonError> {
        self.stream_exec_with_options(0, 1, chunk_count, chunk_bytes, 0, &[])
    }

    /// Execute a streaming exec request with full parameters.
    pub fn stream_exec_with_options(
        &mut self,
        job_shard: u16,
        job_seq: u64,
        chunk_count: u32,
        chunk_bytes: u32,
        delay_ms: u32,
        stdin: &[u8],
    ) -> Result<Vec<ExecChunkJson>, HttpJsonError> {
        let path = format!("/v1/sandboxes/{job_shard}:{job_seq}/exec");
        let mut body = String::with_capacity(128 + stdin.len() * 4 / 3);
        let _ = write!(
            body,
            "{{\"chunk_count\":{chunk_count},\"chunk_bytes\":{chunk_bytes},\"delay_ms\":{delay_ms}"
        );
        if !stdin.is_empty() {
            let b64 = encode_base64(stdin);
            let _ = write!(body, ",\"stdin_b64\":\"{b64}\"");
        }
        body.push('}');

        self.write_request("POST", &path, Some(body.as_bytes()))?;
        let (status, content_len, chunked) = self.read_response_headers()?;
        if status != 200 {
            let err_body = self.read_response_body(content_len, chunked)?;
            return Err(HttpJsonError::HttpStatus {
                status,
                body: err_body,
            });
        }
        if !chunked {
            let text = self.read_response_body(content_len, false)?;
            return parse_ndjson_chunks(&text);
        }

        let mut chunks = Vec::with_capacity(chunk_count as usize);
        let mut chunk_buf = Vec::new();
        let mut pending = String::new();
        loop {
            self.line_buf.clear();
            let n = self.reader.read_line(&mut self.line_buf)?;
            if n == 0 {
                return Err(HttpJsonError::Protocol(
                    "unexpected EOF reading chunk size".to_owned(),
                ));
            }
            let size_hex = self
                .line_buf
                .trim_end_matches(['\r', '\n'])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .map_err(|_| HttpJsonError::Protocol(format!("invalid chunk size `{size_hex}`")))?;
            if chunk_len == 0 {
                // Consume trailing CRLF after final chunk.
                loop {
                    self.line_buf.clear();
                    let m = self.reader.read_line(&mut self.line_buf)?;
                    if m == 0 || self.line_buf.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            chunk_buf.resize(chunk_len, 0);
            self.reader.read_exact(&mut chunk_buf)?;
            let mut crlf = [0u8; 2];
            self.reader.read_exact(&mut crlf)?;
            let s = std::str::from_utf8(&chunk_buf)
                .map_err(|e| HttpJsonError::Protocol(format!("invalid utf-8 in stream: {e}")))?;
            pending.push_str(s);
            while let Some(nl) = pending.find('\n') {
                let line = &pending[..nl];
                if !line.trim().is_empty() {
                    chunks.push(parse_ndjson_line(line)?);
                }
                pending.drain(..=nl);
            }
        }
        if !pending.trim().is_empty() {
            chunks.push(parse_ndjson_line(pending.trim())?);
        }
        Ok(chunks)
    }

    /// Raw request helper (for testing 401/413/404 responses).
    pub fn raw_request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, String), HttpJsonError> {
        self.write_request(method, path, body)?;
        let (status, content_len, chunked) = self.read_response_headers()?;
        let body = self.read_response_body(content_len, chunked)?;
        Ok((status, body))
    }

    fn request_buffered(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(u16, String), HttpJsonError> {
        self.write_request(method, path, body.map(str::as_bytes))?;
        let (status, content_len, chunked) = self.read_response_headers()?;
        let resp_body = self.read_response_body(content_len, chunked)?;
        Ok((status, resp_body))
    }

    fn write_request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(), HttpJsonError> {
        self.req_buf.clear();
        let _ = write!(
            self.req_buf,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n",
            self.host_header
        );
        if let Some(ref tok) = self.token {
            let _ = write!(self.req_buf, "Authorization: Bearer {tok}\r\n");
        }
        if let Some(b) = body {
            let _ = write!(
                self.req_buf,
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                b.len()
            );
            self.req_buf.extend_from_slice(b);
        } else {
            self.req_buf.extend_from_slice(b"\r\n");
        }
        self.writer.write_all(&self.req_buf)?;
        Ok(())
    }

    fn read_response_headers(&mut self) -> Result<(u16, usize, bool), HttpJsonError> {
        self.line_buf.clear();
        let n = self.reader.read_line(&mut self.line_buf)?;
        if n == 0 {
            return Err(HttpJsonError::Protocol(
                "connection closed while reading status line".to_owned(),
            ));
        }
        let status_line = self.line_buf.trim_end_matches(['\r', '\n']);
        let mut parts = status_line.split_whitespace();
        let _ver = parts
            .next()
            .ok_or_else(|| HttpJsonError::Protocol("missing http version".to_owned()))?;
        let status: u16 = parts
            .next()
            .ok_or_else(|| HttpJsonError::Protocol("missing status code".to_owned()))?
            .parse()
            .map_err(|_| HttpJsonError::Protocol("invalid status code".to_owned()))?;

        let mut content_len = 0usize;
        let mut chunked = false;
        loop {
            self.line_buf.clear();
            let m = self.reader.read_line(&mut self.line_buf)?;
            if m == 0 {
                return Err(HttpJsonError::Protocol(
                    "connection closed while reading headers".to_owned(),
                ));
            }
            let hdr = self.line_buf.trim_end_matches(['\r', '\n']);
            if hdr.is_empty() {
                break;
            }
            if let Some((k, v)) = hdr.split_once(':') {
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.parse::<usize>().map_err(|_| {
                        HttpJsonError::Protocol(format!("invalid content-length `{v}`"))
                    })?;
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }
        Ok((status, content_len, chunked))
    }

    fn read_response_body(
        &mut self,
        content_len: usize,
        chunked: bool,
    ) -> Result<String, HttpJsonError> {
        if chunked {
            let mut body = Vec::new();
            loop {
                self.line_buf.clear();
                let n = self.reader.read_line(&mut self.line_buf)?;
                if n == 0 {
                    break;
                }
                let size_hex = self
                    .line_buf
                    .trim_end_matches(['\r', '\n'])
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim();
                let chunk_len = usize::from_str_radix(size_hex, 16)
                    .map_err(|_| HttpJsonError::Protocol("invalid chunk size".to_owned()))?;
                if chunk_len == 0 {
                    loop {
                        self.line_buf.clear();
                        let m = self.reader.read_line(&mut self.line_buf)?;
                        if m == 0 || self.line_buf.trim_end_matches(['\r', '\n']).is_empty() {
                            break;
                        }
                    }
                    break;
                }
                let old = body.len();
                body.resize(old + chunk_len, 0);
                self.reader.read_exact(&mut body[old..])?;
                let mut crlf = [0u8; 2];
                self.reader.read_exact(&mut crlf)?;
            }
            String::from_utf8(body)
                .map_err(|e| HttpJsonError::Protocol(format!("invalid utf-8 body: {e}")))
        } else {
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                self.reader.read_exact(&mut body)?;
            }
            String::from_utf8(body)
                .map_err(|e| HttpJsonError::Protocol(format!("invalid utf-8 body: {e}")))
        }
    }
}

fn parse_ndjson_chunks(text: &str) -> Result<Vec<ExecChunkJson>, HttpJsonError> {
    let mut out = Vec::new();
    for line in text.lines() {
        if !line.trim().is_empty() {
            out.push(parse_ndjson_line(line)?);
        }
    }
    Ok(out)
}

fn parse_ndjson_line(line: &str) -> Result<ExecChunkJson, HttpJsonError> {
    let val = parse_json(line).map_err(HttpJsonError::Protocol)?;
    let obj = val
        .as_object()
        .ok_or_else(|| HttpJsonError::Protocol("expected chunk object".to_owned()))?;
    let seq = obj
        .get("seq")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| HttpJsonError::Protocol("missing seq".to_owned()))? as u32;
    let data = if let Some(b64) = obj.get("data_b64").and_then(JsonValue::as_str) {
        decode_base64(b64).map_err(HttpJsonError::Protocol)?
    } else if let Some(hex) = obj.get("data_hex").and_then(JsonValue::as_str) {
        decode_hex(hex).map_err(HttpJsonError::Protocol)?
    } else {
        Vec::new()
    };
    Ok(ExecChunkJson { seq, data })
}

#[cfg(test)]
mod tests {
    use super::*;
    use edge_proto_common::{EVAL_AUTH_TOKEN, WireByteProxy};

    #[test]
    fn crud_and_dedup_over_keepalive() {
        let server = HttpJsonServer::start().unwrap();
        let mut client = HttpJsonClient::connect(server.addr(), EVAL_AUTH_TOKEN).unwrap();

        // Pre-seeded get
        let sb = client.get(0, 1).unwrap();
        assert_eq!(sb.job_seq, 1);
        assert_eq!(sb.name, "sandbox-001");
        assert_eq!(sb.state, 1);

        // List 1, 10, 100
        assert_eq!(client.list(1).unwrap().len(), 1);
        assert_eq!(client.list(10).unwrap().len(), 10);
        assert_eq!(client.list(100).unwrap().len(), 100);

        // Create + idempotency
        let req = CreateSandboxReq {
            request_id: [0xAB; 16],
            tier: 1,
            preemption: 2,
            cpu_millis: 1000,
            memory_mib: 512,
            name: "alpha".to_owned(),
            ..Default::default()
        };
        let r1 = client.create(&req).unwrap();
        assert!(!r1.deduplicated);
        let r2 = client.create(&req).unwrap();
        assert!(r2.deduplicated);
        assert_eq!(r1.job_seq, r2.job_seq);

        // Terminate
        let term = client.terminate(0, 1, 5000).unwrap();
        assert_eq!(term.job_seq, 1);
        assert_eq!(term.status, 0);
        assert_eq!(term.exit_code, 0);

        // NotFound
        let err = client.get(0, 999_999).unwrap_err();
        assert!(matches!(err, HttpJsonError::HttpStatus { status: 404, .. }));
    }

    #[test]
    fn auth_and_oversized_rejected() {
        let server = HttpJsonServer::start_with_max_msg_bytes(4096).unwrap();

        // Unauthenticated -> 401
        let mut unauth = HttpJsonClient::connect_unauthenticated(server.addr()).unwrap();
        let err = unauth.get(0, 1).unwrap_err();
        assert!(matches!(err, HttpJsonError::HttpStatus { status: 401, .. }));

        // Wrong token -> 401
        let mut bad = HttpJsonClient::connect(server.addr(), "wrong-token").unwrap();
        let err = bad.get(0, 1).unwrap_err();
        assert!(matches!(err, HttpJsonError::HttpStatus { status: 401, .. }));

        // Oversized body -> 413
        let mut authed = HttpJsonClient::connect(server.addr(), EVAL_AUTH_TOKEN).unwrap();
        let big = vec![b'a'; 8192];
        let (status, _) = authed
            .raw_request("POST", "/v1/sandboxes", Some(&big))
            .unwrap();
        assert_eq!(status, 413);
    }

    #[test]
    fn stream_exec_and_wire_bytes() {
        let server = HttpJsonServer::start().unwrap();
        let proxy = WireByteProxy::start(server.addr()).unwrap();
        let mut client = HttpJsonClient::connect(proxy.addr(), EVAL_AUTH_TOKEN).unwrap();

        proxy.reset();
        let chunks = client.stream_exec(10, 256).unwrap();
        let (c2s, s2c) = proxy.counts();
        assert_eq!(chunks.len(), 10);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.seq, i as u32);
            assert_eq!(c.data.len(), 256);
        }
        assert!(c2s > 0);
        assert!(s2c > 10 * 256);

        // Keep-alive still works after chunked streaming response.
        let sb = client.get(0, 2).unwrap();
        assert_eq!(sb.job_seq, 2);
    }
}
