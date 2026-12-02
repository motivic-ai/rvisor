//! Shared RAII mock `rvisor-infra-api` HTTP/1.1 server (`127.0.0.1:0`) for integration tests.

#[allow(dead_code)]
pub mod temp_dir;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[allow(dead_code)]
pub const DEFAULT_DIRECTORY_EPOCH: &str = "0123456789abcdef";
#[allow(dead_code)]
pub const DEFAULT_DIRECTORY_EPOCH_U64: u64 = 0x0123_4567_89ab_cdef;
#[allow(dead_code)]
pub const SECOND_DIRECTORY_EPOCH: &str = "fedcba9876543210";
#[allow(dead_code)]
pub const SECOND_DIRECTORY_EPOCH_U64: u64 = 0xfedc_ba98_7654_3210;

#[allow(dead_code)]
pub fn version_json(epoch: &str, version: u64) -> String {
    format!(r#"{{"directory_epoch":"{epoch}","directory_version":{version}}}"#)
}

#[allow(dead_code)]
pub fn error_json(code: &str, epoch: &str, version: u64) -> String {
    format!(r#"{{"error":"{code}","directory_epoch":"{epoch}","directory_version":{version}}}"#)
}

#[allow(dead_code)]
pub struct MockDirectoryEpoch(AtomicU64);

#[allow(dead_code)]
impl MockDirectoryEpoch {
    pub fn new(epoch: u64) -> Self {
        Self(AtomicU64::new(epoch))
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub fn hex(&self) -> String {
        format!("{:016x}", self.get())
    }

    pub fn set(&self, epoch: u64) {
        self.0.store(epoch, Ordering::Release);
    }
}

impl Default for MockDirectoryEpoch {
    fn default() -> Self {
        Self::new(DEFAULT_DIRECTORY_EPOCH_U64)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct MockHttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[allow(dead_code)]
impl MockHttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn query_param(&self, key: &str) -> Option<String> {
        let q = self.query.as_deref()?;
        for pair in q.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == key {
                return Some(percent_decode(v));
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
pub struct MockHttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub body: Vec<u8>,
    pub chunked: bool,
    pub extra_headers: Vec<(String, String)>,
    pub drop_connection: bool,
}

#[allow(dead_code)]
impl MockHttpResponse {
    pub fn json(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into().into_bytes(),
            chunked: false,
            extra_headers: Vec::new(),
            drop_connection: false,
        }
    }

    pub fn json_chunked(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            body: body.into().into_bytes(),
            chunked: true,
            extra_headers: Vec::new(),
            drop_connection: false,
        }
    }

    pub fn drop_connection() -> Self {
        Self {
            status: 0,
            reason: "",
            body: Vec::new(),
            chunked: false,
            extra_headers: Vec::new(),
            drop_connection: true,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn version_ok(epoch: &str, version: u64) -> Self {
        Self::json(200, "OK", version_json(epoch, version))
    }

    pub fn wakeup_accepted(epoch: &str, version: u64) -> Self {
        Self::json(202, "Accepted", version_json(epoch, version))
    }

    pub fn api_error(
        status: u16,
        reason: &'static str,
        code: &str,
        epoch: &str,
        version: u64,
    ) -> Self {
        Self::json(status, reason, error_json(code, epoch, version))
    }
}

pub type MockHandler = Arc<dyn Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync>;

const MAX_MOCK_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_MOCK_HTTP_BODY_BYTES: usize = 1024 * 1024;

pub struct MockApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    refuse_connections: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    active_streams: Arc<Mutex<HashMap<u64, TcpStream>>>,
}

impl MockApiServer {
    pub fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock api server");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let refuse_connections = Arc::new(AtomicBool::new(false));
        let refuse_bg = Arc::clone(&refuse_connections);
        let conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let conn_threads_bg = Arc::clone(&conn_threads);
        let active_streams: Arc<Mutex<HashMap<u64, TcpStream>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_streams_bg = Arc::clone(&active_streams);
        let next_conn_id = Arc::new(AtomicU64::new(1));

        let accept_thread = thread::Builder::new()
            .name("test-mock-api-accept".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            if refuse_bg.load(Ordering::Acquire) {
                                let _ = stream.shutdown(Shutdown::Both);
                                continue;
                            }
                            let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                            if let Ok(clone) = stream.try_clone() {
                                active_streams_bg.lock().unwrap().insert(conn_id, clone);
                            }
                            let h = Arc::clone(&handler);
                            let stop_conn = Arc::clone(&stop_bg);
                            let streams_conn = Arc::clone(&active_streams_bg);
                            if let Ok(jh) = thread::Builder::new()
                                .name("test-mock-api-conn".into())
                                .spawn(move || {
                                    serve_mock_http_conn(
                                        stream,
                                        h.as_ref(),
                                        stop_conn.as_ref(),
                                        conn_id,
                                        &streams_conn,
                                    );
                                })
                            {
                                let mut conns = conn_threads_bg.lock().unwrap();
                                conns.retain(|t| !t.is_finished());
                                conns.push(jh);
                            } else {
                                active_streams_bg.lock().unwrap().remove(&conn_id);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn mock api accept thread");

        Self {
            addr,
            stop,
            refuse_connections,
            accept_thread: Some(accept_thread),
            conn_threads,
            active_streams,
        }
    }

    /// Hand each request to the test, which can hold, answer, or close the connection.
    #[allow(dead_code)]
    pub fn controlled() -> (
        Self,
        mpsc::Receiver<(MockHttpRequest, mpsc::Sender<MockHttpResponse>)>,
    ) {
        let (requests, received) = mpsc::channel();
        let server = Self::start(Arc::new(move |req| {
            let (reply, response) = mpsc::channel();
            if requests.send((req, reply)).is_err() {
                return MockHttpResponse::drop_connection();
            }
            response
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| MockHttpResponse::drop_connection())
        }));
        (server, received)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// When `true`, incoming TCP connections are immediately closed without invoking the handler,
    /// simulating an unreachable/unresponsive API while preserving the bound port for recovery.
    #[allow(dead_code)]
    pub fn set_refuse_connections(&self, refuse: bool) {
        self.refuse_connections.store(refuse, Ordering::Release);
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let streams: Vec<TcpStream> = std::mem::take(&mut *self.active_streams.lock().unwrap())
            .into_values()
            .collect();
        for stream in streams {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.conn_threads.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

struct RemoveTrackedStream<'a> {
    conn_id: u64,
    active_streams: &'a Mutex<HashMap<u64, TcpStream>>,
}

impl Drop for RemoveTrackedStream<'_> {
    fn drop(&mut self) {
        self.active_streams.lock().unwrap().remove(&self.conn_id);
    }
}

fn serve_mock_http_conn(
    mut stream: TcpStream,
    handler: &(dyn Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync),
    stop: &AtomicBool,
    conn_id: u64,
    active_streams: &Mutex<HashMap<u64, TcpStream>>,
) {
    let _remove_guard = RemoveTrackedStream {
        conn_id,
        active_streams,
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if stop.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let prev_len = raw.len();
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                let search_start = prev_len.saturating_sub(3);
                if let Some(rel) = raw[search_start..]
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                {
                    let pos = search_start + rel;
                    if pos > MAX_MOCK_HTTP_HEADER_BYTES {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    break pos;
                }
                if raw.len() > MAX_MOCK_HTTP_HEADER_BYTES {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    if content_length > MAX_MOCK_HTTP_BODY_BYTES {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        if stop.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let to_read = (content_length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    body.truncate(content_length);

    let resp = handler(MockHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    });
    if resp.drop_connection {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let mut extra = String::new();
    for (k, v) in &resp.extra_headers {
        extra.push_str(k);
        extra.push_str(": ");
        extra.push_str(v);
        extra.push_str("\r\n");
    }

    if resp.chunked {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            resp.status, resp.reason, extra
        );
        let _ = stream.write_all(head.as_bytes());
        // Split response across two chunks to exercise multi-chunk decoding.
        let mid = resp.body.len() / 2;
        for part in [&resp.body[..mid], &resp.body[mid..]] {
            if !part.is_empty() {
                let _ = write!(stream, "{:x}\r\n", part.len());
                let _ = stream.write_all(part);
                let _ = stream.write_all(b"\r\n");
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            resp.status,
            resp.reason,
            extra,
            resp.body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&resp.body);
    }
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parsed body received on `POST /v1/internal/ingress/wakeup`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub struct RecordedWakeBody {
    pub service_id: String,
    pub queued: u64,
    pub in_flight: u64,
    pub timeout_ms: u64,
    pub wait: bool,
    pub arrived_at: Instant,
}

#[allow(dead_code)]
fn extract_json_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let start = body.find(&needle)? + needle.len();
    let rest = body[start..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let mut end = 0;
        let bytes = after_quote.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\\' {
                end += 2;
                continue;
            }
            if bytes[end] == b'"' {
                return Some(&after_quote[..end]);
            }
            end += 1;
        }
        None
    } else {
        let end = rest
            .find(|c: char| c == ',' || c == '}' || c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        Some(&rest[..end])
    }
}

/// Parse a `POST /v1/internal/ingress/wakeup` JSON body into a [`RecordedWakeBody`].
#[allow(dead_code)]
pub fn parse_wake_body(raw: &[u8]) -> Result<RecordedWakeBody, String> {
    let text = std::str::from_utf8(raw).map_err(|e| format!("non-utf8 wake body: {e}"))?;
    let service_id = extract_json_field(text, "service_id")
        .ok_or_else(|| format!("missing service_id in wake body: {text}"))?
        .to_owned();
    let queued = extract_json_field(text, "queued")
        .ok_or_else(|| format!("missing queued in wake body: {text}"))?
        .parse::<u64>()
        .map_err(|e| format!("invalid queued in wake body {text}: {e}"))?;
    let in_flight = extract_json_field(text, "in_flight")
        .ok_or_else(|| format!("missing in_flight in wake body: {text}"))?
        .parse::<u64>()
        .map_err(|e| format!("invalid in_flight in wake body {text}: {e}"))?;
    let timeout_ms = extract_json_field(text, "timeout_ms")
        .ok_or_else(|| format!("missing timeout_ms in wake body: {text}"))?
        .parse::<u64>()
        .map_err(|e| format!("invalid timeout_ms in wake body {text}: {e}"))?;
    let wait = match extract_json_field(text, "wait") {
        Some("true") => true,
        Some("false") => false,
        other => return Err(format!("invalid wait ({other:?}) in wake body: {text}")),
    };
    Ok(RecordedWakeBody {
        service_id,
        queued,
        in_flight,
        timeout_ms,
        wait,
        arrived_at: Instant::now(),
    })
}

/// Gated recorder for parsed `POST /v1/internal/ingress/wakeup` bodies.
#[derive(Default)]
#[allow(dead_code)]
pub struct WakeRecorder {
    entries: Mutex<Vec<RecordedWakeBody>>,
    cv: Condvar,
}

#[allow(dead_code)]
impl WakeRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_raw(&self, raw: &[u8]) -> RecordedWakeBody {
        let parsed = parse_wake_body(raw).expect("valid wake JSON body");
        let mut guard = self.entries.lock().unwrap();
        guard.push(parsed.clone());
        self.cv.notify_all();
        parsed
    }

    pub fn snapshot(&self) -> Vec<RecordedWakeBody> {
        self.entries.lock().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    pub fn count_for(&self, service_id: &str) -> usize {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.service_id == service_id)
            .count()
    }

    /// Block until `pred` holds on the recorded slice or `limit` elapses, returning a snapshot.
    pub fn wait_until(
        &self,
        limit: Duration,
        what: &str,
        mut pred: impl FnMut(&[RecordedWakeBody]) -> bool,
    ) -> Vec<RecordedWakeBody> {
        let deadline = Instant::now() + limit;
        let mut guard = self.entries.lock().unwrap();
        while !pred(&guard) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                panic!(
                    "timed out waiting for {what} after {limit:?}; recorded={:?}",
                    *guard
                );
            };
            if left.is_zero() {
                panic!(
                    "timed out waiting for {what} after {limit:?}; recorded={:?}",
                    *guard
                );
            }
            let (g, _) = self.cv.wait_timeout(guard, left).unwrap();
            guard = g;
        }
        guard.clone()
    }

    /// Wait for `window` verifying that `self.len()` never grows above `expected_len`.
    pub fn assert_quiet_for(&self, expected_len: usize, window: Duration, what: &str) {
        let deadline = Instant::now() + window;
        let mut guard = self.entries.lock().unwrap();
        loop {
            assert_eq!(
                guard.len(),
                expected_len,
                "{what}: unexpected wake/report arrived during quiet window: {:?}",
                &guard[expected_len.min(guard.len())..]
            );
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if left.is_zero() {
                return;
            }
            let (g, _) = self.cv.wait_timeout(guard, left).unwrap();
            guard = g;
        }
    }
}
