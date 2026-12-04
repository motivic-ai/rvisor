use rvisor_infra_autoscaler::fleet_cloud::{CloudQuota, MachineCatalogEntry, QuotaLimit};
use rvisor_protocol::HostArch;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ============================================================================
// Test helpers & loopback mock GCE HTTP server
// ============================================================================

pub(crate) fn gcp_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry::new(
        "n2-standard-8".to_owned(),
        HostArch::X86_64,
        8_000,
        32_768,
        102_400,
        None,
        0,
        110,
        1,
        true,
        true,
        380_000,
    )]
}

pub(crate) fn aws_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry::new(
        "c7g.2xlarge".to_owned(),
        HostArch::Arm64,
        8_000,
        16_384,
        102_400,
        None,
        0,
        120,
        1,
        true,
        true,
        290_000,
    )]
}

pub(crate) fn bm_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry::new(
        "bm.arm64.8c".to_owned(),
        HostArch::Arm64,
        8_000,
        32_768,
        204_800,
        None,
        0,
        130,
        1,
        false,
        true,
        150_000,
    )]
}

pub(crate) fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedHttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: String,
}

#[derive(Clone, Debug)]
pub(crate) struct MockReply {
    pub(crate) status_line: &'static str,
    pub(crate) body: String,
    pub(crate) chunked: bool,
}

impl MockReply {
    pub(crate) fn json(status_line: &'static str, body: impl Into<String>) -> Self {
        Self {
            status_line,
            body: body.into(),
            chunked: false,
        }
    }
}

pub(crate) struct MockGceServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    replies: Arc<Mutex<VecDeque<MockReply>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockGceServer {
    pub(crate) fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback 127.0.0.1:0");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let replies_q = Arc::new(Mutex::new(VecDeque::from(replies)));

        let stop_bg = Arc::clone(&stop);
        let rec_bg = Arc::clone(&recorded);
        let rep_bg = Arc::clone(&replies_q);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        if let Some(req) = read_request(&stream) {
                            rec_bg.lock().unwrap().push(req);
                        }
                        let reply = rep_bg.lock().unwrap().pop_front().unwrap_or_else(|| {
                            MockReply::json(
                                "500 Internal Server Error",
                                r#"{"error":{"code":500,"message":"no queued mock reply"}}"#,
                            )
                        });
                        write_reply(stream, &reply);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            recorded,
            replies: replies_q,
            handle: Some(handle),
        }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub(crate) fn push_reply(&self, reply: MockReply) {
        self.replies.lock().unwrap().push_back(reply);
    }

    pub(crate) fn recorded(&self) -> Vec<RecordedHttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockGceServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<RecordedHttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).ok()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Some(RecordedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_reply(mut stream: TcpStream, reply: &MockReply) {
    let body_bytes = reply.body.as_bytes();
    if reply.chunked {
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            reply.status_line
        );
        let _ = stream.write_all(head.as_bytes());
        if !body_bytes.is_empty() {
            let _ = write!(stream, "{:x}\r\n", body_bytes.len());
            let _ = stream.write_all(body_bytes);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.status_line,
            body_bytes.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body_bytes);
    }
    let _ = stream.flush();
}

// ============================================================================
// 1. Loopback GCE Driver Tests
// ============================================================================
