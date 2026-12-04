use rvisor_infra_autoscaler::ec2_fleet::AwsCredentials;
use rvisor_infra_autoscaler::fleet_cloud::{CloudQuota, MachineCatalogEntry, QuotaLimit};
use rvisor_protocol::HostArch;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(crate) fn sample_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry::new(
            "c7g.4xlarge".to_owned(),
            HostArch::Arm64,
            16_000,
            32_768,
            204_800,
            None,
            0,
            120,
            1,
            true,
            true,
            580_000,
        ),
        MachineCatalogEntry::new(
            "m7g.4xlarge".to_owned(),
            HostArch::Arm64,
            16_000,
            65_536,
            204_800,
            None,
            0,
            115,
            1,
            true,
            true,
            650_000,
        ),
    ]
}

pub(crate) fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

pub(crate) fn test_creds() -> AwsCredentials {
    AwsCredentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    )
}

#[derive(Clone, Debug)]
pub(crate) struct RecordedRequest {
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: String,
    pub(crate) params: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub(crate) struct MockHttpReply {
    status_line: &'static str,
    body: String,
    chunked: bool,
}

impl MockHttpReply {
    pub(crate) fn ok_xml(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            body: body.into(),
            chunked: false,
        }
    }

    pub(crate) fn ok_xml_chunked(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            body: body.into(),
            chunked: true,
        }
    }

    pub(crate) fn err_xml(status_line: &'static str, body: impl Into<String>) -> Self {
        Self {
            status_line,
            body: body.into(),
            chunked: false,
        }
    }
}

pub(crate) type MockHandler = Arc<dyn Fn(&RecordedRequest) -> MockHttpReply + Send + Sync>;

pub(crate) struct MockEc2Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl MockEc2Server {
    pub(crate) fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback port 0");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let recorded_bg = Arc::clone(&recorded);
        let join_handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let Some(req) = read_http_request(&mut stream) else {
                    continue;
                };
                recorded_bg
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(req.clone());

                let reply = handler(&req);
                write_http_reply(&mut stream, &reply);
            }
        });

        Self {
            addr,
            stop,
            recorded,
            join_handle: Some(join_handle),
        }
    }

    pub(crate) fn endpoint_url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub(crate) fn recorded(&self) -> Vec<RecordedRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for MockEc2Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    let params = decode_form_params(&body);

    Some(RecordedRequest {
        headers,
        body,
        params,
    })
}

fn write_http_reply(stream: &mut TcpStream, reply: &MockHttpReply) {
    if reply.chunked {
        let header = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/xml; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            reply.status_line
        );
        let _ = stream.write_all(header.as_bytes());
        let bytes = reply.body.as_bytes();
        let mid = bytes.len() / 2;
        for chunk in [&bytes[..mid], &bytes[mid..]] {
            if !chunk.is_empty() {
                let _ = write!(stream, "{:x}\r\n", chunk.len());
                let _ = stream.write_all(chunk);
                let _ = stream.write_all(b"\r\n");
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let resp = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply.status_line,
            reply.body.len(),
            reply.body
        );
        let _ = stream.write_all(resp.as_bytes());
    }
    let _ = stream.flush();
}

fn decode_form_params(body: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
