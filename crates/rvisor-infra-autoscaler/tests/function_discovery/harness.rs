use rvisor_infra_autoscaler::{FunctionDiscoveryConfig, PoolLoad, PoolSignals};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Canned response action executed by [`MockApiServer`] for one accepted connection.
#[derive(Clone, Debug)]
pub(crate) enum MockAction {
    /// Send raw bytes and close the socket.
    Raw(Vec<u8>),
    /// Drop the accepted socket immediately without writing any bytes.
    CloseImmediately,
}

/// Captured HTTP request received by [`MockApiServer`].
#[derive(Clone, Debug)]
pub(crate) struct CapturedRequest {
    pub(crate) request_line: String,
    pub(crate) headers: BTreeMap<String, String>,
}

/// Ephemeral `127.0.0.1:0` HTTP/1.1 test server with deterministic RAII teardown.
pub(crate) struct MockApiServer {
    addr: SocketAddr,
    actions: Arc<Mutex<VecDeque<MockAction>>>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockApiServer {
    pub(crate) fn start(initial_actions: Vec<MockAction>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral 127.0.0.1:0");
        let addr = listener.local_addr().expect("listener local_addr");
        let actions = Arc::new(Mutex::new(VecDeque::from(initial_actions)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let actions_bg = Arc::clone(&actions);
        let captured_bg = Arc::clone(&captured);
        let shutdown_bg = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while let Ok((mut stream, _peer)) = listener.accept() {
                if shutdown_bg.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                if let Some(req) = read_http_request(&mut stream) {
                    captured_bg.lock().unwrap().push(req);
                }

                let action = actions_bg
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(MockAction::CloseImmediately);
                match action {
                    MockAction::Raw(bytes) => {
                        let _ = stream.write_all(&bytes);
                        let _ = stream.flush();
                    }
                    MockAction::CloseImmediately => {}
                }
            }
        });

        Self {
            addr,
            actions,
            captured,
            shutdown,
            handle: Some(handle),
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn push_action(&self, action: MockAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    pub(crate) fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Unblock `listener.accept()` deterministically with a local wakeup connection.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let text = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some(CapturedRequest {
        request_line,
        headers,
    })
}

pub(crate) fn http_ok_content_length(body: &str) -> MockAction {
    let raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    MockAction::Raw(raw.into_bytes())
}

pub(crate) fn http_ok_chunked(chunks: &[&str]) -> MockAction {
    let mut raw = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    );
    for (idx, chunk) in chunks.iter().enumerate() {
        if idx == 0 {
            // Exercise chunk-extension handling as well.
            raw.push_str(&format!("{:x};ext=1\r\n{}\r\n", chunk.len(), chunk));
        } else {
            raw.push_str(&format!("{:x}\r\n{}\r\n", chunk.len(), chunk));
        }
    }
    raw.push_str("0\r\nX-Trailer: ok\r\n\r\n");
    MockAction::Raw(raw.into_bytes())
}

pub(crate) fn http_status(status: u16, reason: &str, body: &str) -> MockAction {
    let raw = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    MockAction::Raw(raw.into_bytes())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fn_json(
    name: &str,
    tenant_id: u64,
    queue_object_id: u64,
    shape_class: u32,
    tier: &str,
    runtime: &str,
    target_concurrency: u32,
    min_replicas: u32,
    max_replicas: u32,
    scaleup_window_ms: u64,
) -> String {
    format!(
        r#"{{
            "name": "{name}",
            "tenant_id": {tenant_id},
            "revision": 1,
            "current": true,
            "image": "ubuntu:24.04",
            "spec_digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "queue_object_id": {queue_object_id},
            "shape_class": {shape_class},
            "cpu_millis": 1000,
            "memory_mib": 512,
            "tier": "{tier}",
            "runtime": "{runtime}",
            "target_concurrency": {target_concurrency},
            "max_concurrency": {target_concurrency},
            "min_replicas": {min_replicas},
            "max_replicas": {max_replicas},
            "buffer_replicas": 1,
            "scaleup_window_ms": {scaleup_window_ms},
            "scaledown_window_ms": 60000,
            "stale_after_ms": 30000,
            "queue_age_target_ms": 5000,
            "created_at_unix_ms": 1700000000000,
            "updated_at_unix_ms": 1700000000500
        }}"#
    )
}

pub(crate) fn make_config(addr: SocketAddr, token: Option<&str>) -> FunctionDiscoveryConfig {
    FunctionDiscoveryConfig {
        api_addr: addr,
        admin_token: token.map(str::to_owned),
        connect_timeout: Duration::from_secs(2),
        io_timeout: Duration::from_secs(2),
        max_response_bytes: 1024 * 1024,
    }
}

pub(crate) fn fn_signal(queued: u64, ready: u32, at: Instant) -> PoolSignals {
    PoolSignals {
        load: PoolLoad::Function {
            queued,
            in_flight: 0,
            oldest_queued_age: None,
        },
        ready_replicas: ready,
        starting_replicas: 0,
        draining_replicas: 0,
        sampled_at: at,
    }
}
