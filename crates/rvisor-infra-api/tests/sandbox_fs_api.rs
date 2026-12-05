#![forbid(unsafe_code)]

//! End-to-end HTTP integration tests for Wave 2B Direct Sandbox Filesystem API
//! (`/v1/sandboxes/<id>/fs/*`, `#2893`) against a live `ApiServer` and mock worker.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm, MAX_FS_CHUNK_BYTES,
    PlacementEpoch, PlacementRecord, RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsRequest,
    RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent, RuntimeFsWatchEventKind,
    WorkerFsOutcome, WorkerFsResponse, WorkerMessage,
};
use tempfile::TempDir;

const LEADER: LeaderTerm = LeaderTerm(5);
const LEASE: LeaseTerm = LeaseTerm(11);
const EPOCH: PlacementEpoch = PlacementEpoch(2);
const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct MockFsState {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeMap<String, u32>,
    watch_events: Vec<RuntimeFsWatchEvent>,
    fs_requests: usize,
}

struct MockFsWorker {
    addr: SocketAddr,
    state: Arc<Mutex<MockFsState>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    _tmp: TempDir,
}

impl MockFsWorker {
    fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockFsState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let state_c = Arc::clone(&state);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut peers = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(WAIT));
                        let _ = stream.set_write_timeout(Some(WAIT));
                        let st = Arc::clone(&state_c);
                        peers.push(thread::spawn(move || serve_fs_peer(stream, &st)));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for p in peers {
                let _ = p.join();
            }
        });

        Self {
            addr,
            state,
            stop,
            handle: Some(handle),
            _tmp: tmp,
        }
    }
}

impl Drop for MockFsWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_worker_frame(stream: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).ok()?;
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    stream.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).ok()?;
    Some((h.correlation_id, msg))
}

fn write_worker_frame(stream: &mut TcpStream, corr: u64, msg: &WorkerMessage) {
    let bytes = msg.encode_frame(corr).expect("encode worker frame");
    stream.write_all(&bytes).expect("write worker frame");
    stream.flush().expect("flush worker frame");
}

fn serve_fs_peer(mut stream: TcpStream, state: &Mutex<MockFsState>) {
    let Some((corr, WorkerMessage::FsRequest(req))) = read_worker_frame(&mut stream) else {
        return;
    };
    let job_id = req.job_id;
    let mut st = state.lock().unwrap();
    st.fs_requests += 1;

    match req.request {
        RuntimeFsRequest::Stat { path, .. } => {
            let outcome = if let Some(data) = st.files.get(&path) {
                WorkerFsOutcome::Response(RuntimeFsResponse::Stat(RuntimeFsStat {
                    kind: RuntimeFsFileKind::Regular,
                    size: data.len() as u64,
                    mode: 0o644,
                    uid: 1000,
                    gid: 1000,
                    nlink: 1,
                    ino: 101,
                    atime_ns: 1_000,
                    mtime_ns: 2_000,
                    ctime_ns: 3_000,
                    symlink_target: None,
                }))
            } else if let Some(&mode) = st.dirs.get(&path) {
                WorkerFsOutcome::Response(RuntimeFsResponse::Stat(RuntimeFsStat {
                    kind: RuntimeFsFileKind::Directory,
                    size: 0,
                    mode,
                    uid: 0,
                    gid: 0,
                    nlink: 2,
                    ino: 100,
                    atime_ns: 1_000,
                    mtime_ns: 2_000,
                    ctime_ns: 3_000,
                    symlink_target: None,
                }))
            } else {
                WorkerFsOutcome::Error {
                    code: -2,
                    message: format!("no such file or directory: {path}"),
                }
            };
            drop(st);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse { job_id, outcome }),
            );
        }
        RuntimeFsRequest::Ls { path, .. } => {
            let prefix = if path == "/" {
                "/".to_owned()
            } else {
                format!("{}/", path.trim_end_matches('/'))
            };
            let mut entries = Vec::new();
            for (fpath, data) in &st.files {
                if let Some(name) = fpath.strip_prefix(&prefix)
                    && !name.contains('/')
                {
                    entries.push(RuntimeFsDirEntry {
                        name: name.to_owned(),
                        kind: RuntimeFsFileKind::Regular,
                        ino: 200,
                        size: data.len() as u64,
                        mode: 0o644,
                        mtime_ns: 2_000,
                    });
                }
            }
            drop(st);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Entries(entries)),
                }),
            );
        }
        RuntimeFsRequest::Mkdir { path, mode, .. } => {
            st.dirs.insert(path, mode);
            drop(st);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
                }),
            );
        }
        RuntimeFsRequest::Mv { src, dst, .. } => {
            let outcome = if let Some(data) = st.files.remove(&src) {
                st.files.insert(dst, data);
                WorkerFsOutcome::Response(RuntimeFsResponse::Ok)
            } else {
                WorkerFsOutcome::Error {
                    code: -2,
                    message: format!("no such file: {src}"),
                }
            };
            drop(st);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse { job_id, outcome }),
            );
        }
        RuntimeFsRequest::Rm { path, force, .. } => {
            let removed = st.files.remove(&path).is_some() || st.dirs.remove(&path).is_some();
            let outcome = if removed || force {
                WorkerFsOutcome::Response(RuntimeFsResponse::Ok)
            } else {
                WorkerFsOutcome::Error {
                    code: -2,
                    message: format!("no such file: {path}"),
                }
            };
            drop(st);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse { job_id, outcome }),
            );
        }
        RuntimeFsRequest::Read {
            path,
            offset,
            max_bytes,
            ..
        } => {
            let Some(data) = st.files.get(&path).cloned() else {
                drop(st);
                write_worker_frame(
                    &mut stream,
                    corr,
                    &WorkerMessage::FsResponse(WorkerFsResponse {
                        job_id,
                        outcome: WorkerFsOutcome::Error {
                            code: -2,
                            message: format!("no such file: {path}"),
                        },
                    }),
                );
                return;
            };
            drop(st);
            let stream_id = 17;
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened {
                        stream_id,
                    }),
                }),
            );
            let start = (offset as usize).min(data.len());
            let end = if max_bytes == 0 {
                data.len()
            } else {
                start.saturating_add(max_bytes as usize).min(data.len())
            };
            let slice = &data[start..end];
            if slice.is_empty() {
                write_worker_frame(
                    &mut stream,
                    corr,
                    &WorkerMessage::FsDataChunk {
                        stream_id,
                        data: Vec::new(),
                        eof: true,
                    },
                );
            } else {
                let mut pos = 0;
                while pos < slice.len() {
                    let next = (pos + MAX_FS_CHUNK_BYTES).min(slice.len());
                    let eof = next == slice.len();
                    write_worker_frame(
                        &mut stream,
                        corr,
                        &WorkerMessage::FsDataChunk {
                            stream_id,
                            data: slice[pos..next].to_vec(),
                            eof,
                        },
                    );
                    pos = next;
                }
            }
        }
        RuntimeFsRequest::WriteOpen { path, .. } => {
            drop(st);
            let stream_id = 23;
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened {
                        stream_id,
                    }),
                }),
            );
            let mut buf = Vec::new();
            loop {
                match read_worker_frame(&mut stream) {
                    Some((
                        _,
                        WorkerMessage::FsWriteChunk {
                            stream_id: sid,
                            data,
                            finish,
                        },
                    )) if sid == stream_id => {
                        buf.extend_from_slice(&data);
                        if finish {
                            break;
                        }
                    }
                    _ => return,
                }
            }
            state.lock().unwrap().files.insert(path, buf);
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
                }),
            );
        }
        RuntimeFsRequest::WatchOpen { .. } => {
            let events = st.watch_events.clone();
            drop(st);
            let watch_id = 91;
            write_worker_frame(
                &mut stream,
                corr,
                &WorkerMessage::FsResponse(WorkerFsResponse {
                    job_id,
                    outcome: WorkerFsOutcome::Response(RuntimeFsResponse::WatchOpened { watch_id }),
                }),
            );
            for mut ev in events {
                ev.watch_id = watch_id;
                write_worker_frame(&mut stream, corr, &WorkerMessage::FsWatchEvent(ev));
            }
            // Close cleanly so client receives EOF after all queued test events.
        }
    }
}

struct FsStack {
    api: ApiServer,
    log: SharedShardLog,
    worker: MockFsWorker,
}

impl FsStack {
    fn start(tenants: Option<TenantRegistry>) -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LEADER));
        let worker = MockFsWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: 42,
            identity: "worker-42".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LEASE,
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 8192,
            free_memory_mib: 8192,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
        let mut config = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        );
        if let Some(t) = tenants {
            config = config.with_tenants(t);
        }
        let api = ApiServer::start(config).expect("start ApiServer");
        Self { api, log, worker }
    }

    fn create_ready_sandbox(&self, auth: Option<&str>) -> JobId {
        let mut headers = Vec::new();
        if let Some(a) = auth {
            headers.push(("Authorization", a));
        }
        let resp = http_raw(
            self.api.local_addr(),
            "POST",
            "/v1/sandboxes",
            &headers,
            b"",
        );
        assert_eq!(resp.status, 201, "{}", resp.body_text());
        let body = resp.body_text();
        let start = body.find(r#""job_id":""#).expect("job_id in response") + 10;
        let job_id: JobId = body[start..].split_once('"').unwrap().0.parse().unwrap();
        self.log
            .append_placement(
                LEADER,
                PlacementRecord::assigned(job_id, 42, Attempt(1), EPOCH, 0, 0, 1_000),
            )
            .unwrap();
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: EPOCH,
            ready: true,
            control_endpoint: "local".into(),
            error_code: 0,
            error_message: String::new(),
        });
        job_id
    }
}

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&raw[..pos]).unwrap().trim();
        let size = usize::from_str_radix(size_str, 16).expect("valid hex chunk size");
        raw = &raw[pos + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
    out
}

fn http_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect api");
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body.is_empty() {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut resp_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let raw_body = &raw[split + 4..];
    let is_chunked = resp_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if is_chunked {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    HttpResp {
        status,
        headers: resp_headers,
        body,
    }
}

#[test]
fn sandbox_fs_crud_binary_io_and_watch_ndjson() {
    let stack = FsStack::start(None);
    let job_id = stack.create_ready_sandbox(None);
    let base = format!("/v1/sandboxes/{job_id}/fs");

    // 1. PUT /fs/file raw binary write (multi-chunk > MAX_FS_CHUNK_BYTES with NUL bytes)
    let mut binary_payload = vec![0u8; MAX_FS_CHUNK_BYTES + 1337];
    for (i, b) in binary_payload.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let put = http_raw(
        stack.api.local_addr(),
        "PUT",
        &format!("{base}/file?path=%2Fworkspace%2Fblob.bin&atomic=true&mode=420"),
        &[("Content-Type", "application/octet-stream")],
        &binary_payload,
    );
    assert_eq!(put.status, 200, "{}", put.body_text());
    assert!(put.body_text().contains(r#""ok":true"#));
    assert!(put.body_text().contains(r#""path":"/workspace/blob.bin""#));
    assert!(
        put.body_text()
            .contains(&format!(r#""bytes_written":{}"#, binary_payload.len()))
    );

    // 2. GET /fs/file raw binary read -> exact byte match, application/octet-stream
    let get = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/file?path=%2Fworkspace%2Fblob.bin"),
        &[],
        b"",
    );
    assert_eq!(get.status, 200);
    assert_eq!(get.header("content-type"), Some("application/octet-stream"));
    assert_eq!(get.body, binary_payload);

    // 3. GET /fs/stat
    let stat = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/stat?path=%2Fworkspace%2Fblob.bin"),
        &[],
        b"",
    );
    assert_eq!(stat.status, 200, "{}", stat.body_text());
    let stat_body = stat.body_text();
    assert!(stat_body.contains(r#""kind":"regular""#));
    assert!(stat_body.contains(&format!(r#""size":{}"#, binary_payload.len())));
    assert!(stat_body.contains(r#""mtime_ns":2000"#));

    // 4. GET /fs/ls
    let ls = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/ls?path=%2Fworkspace"),
        &[],
        b"",
    );
    assert_eq!(ls.status, 200, "{}", ls.body_text());
    assert!(ls.body_text().contains(r#""path":"/workspace""#));
    assert!(ls.body_text().contains(r#""name":"blob.bin""#));

    // 5. POST /fs/mkdir
    let mkdir = http_raw(
        stack.api.local_addr(),
        "POST",
        &format!("{base}/mkdir"),
        &[("Content-Type", "application/json")],
        br#"{"path":"/workspace/sub","parents":true}"#,
    );
    assert_eq!(mkdir.status, 200, "{}", mkdir.body_text());
    assert!(mkdir.body_text().contains(r#""ok":true"#));
    assert!(mkdir.body_text().contains(r#""path":"/workspace/sub""#));

    // 6. POST /fs/mv
    let mv = http_raw(
        stack.api.local_addr(),
        "POST",
        &format!("{base}/mv"),
        &[("Content-Type", "application/json")],
        br#"{"src":"/workspace/blob.bin","dst":"/workspace/moved.bin","replace":true}"#,
    );
    assert_eq!(mv.status, 200, "{}", mv.body_text());
    assert!(mv.body_text().contains(r#""path":"/workspace/moved.bin""#));

    // Old path now returns ENOENT -> 404.
    let missing = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/stat?path=%2Fworkspace%2Fblob.bin"),
        &[],
        b"",
    );
    assert_eq!(missing.status, 404, "{}", missing.body_text());
    assert!(missing.body_text().contains(r#""error":"not_found""#));

    // 7. DELETE /fs
    let rm = http_raw(
        stack.api.local_addr(),
        "DELETE",
        &format!("{base}?path=%2Fworkspace%2Fmoved.bin&recursive=false"),
        &[],
        b"",
    );
    assert_eq!(rm.status, 200, "{}", rm.body_text());
    assert!(rm.body_text().contains(r#""deleted":true"#));
    assert!(rm.body_text().contains(r#""id":"/workspace/moved.bin""#));

    // 8. GET /fs/watch NDJSON stream
    stack.worker.state.lock().unwrap().watch_events = vec![
        RuntimeFsWatchEvent {
            watch_id: 0,
            seq: 1,
            kind: RuntimeFsWatchEventKind::Created,
            path: "/workspace/a.txt".into(),
            old_path: None,
            is_dir: false,
        },
        RuntimeFsWatchEvent {
            watch_id: 0,
            seq: 2,
            kind: RuntimeFsWatchEventKind::Renamed,
            path: "/workspace/b.txt".into(),
            old_path: Some("/workspace/a.txt".into()),
            is_dir: false,
        },
    ];
    let watch = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/watch?path=%2Fworkspace&recursive=true"),
        &[],
        b"",
    );
    assert_eq!(watch.status, 200);
    assert_eq!(watch.header("content-type"), Some("application/x-ndjson"));
    let watch_body = watch.body_text();
    let lines: Vec<&str> = watch_body.lines().collect();
    assert_eq!(lines.len(), 2, "ndjson lines: {lines:?}");
    assert!(lines[0].contains(r#""kind":"created""#));
    assert!(lines[0].contains(r#""path":"/workspace/a.txt""#));
    assert!(lines[1].contains(r#""kind":"renamed""#));
    assert!(lines[1].contains(r#""old_path":"/workspace/a.txt""#));
}

#[test]
fn sandbox_fs_enforces_cross_tenant_404_isolation() {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "tenant-b", TenantQuotaMode::HomeShard))
        .unwrap();
    let key_a = format!(
        "Bearer {}",
        tenants.issue_api_key(1, "ka").unwrap().plaintext_key
    );
    let key_b = format!(
        "Bearer {}",
        tenants.issue_api_key(2, "kb").unwrap().plaintext_key
    );

    let stack = FsStack::start(Some(tenants));
    let job_id = stack.create_ready_sandbox(Some(&key_a));
    let base = format!("/v1/sandboxes/{job_id}/fs");

    // Tenant B must receive 404 without reaching the worker on any FS route.
    let stat_b = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/stat?path=%2Fetc%2Fhosts"),
        &[("Authorization", &key_b)],
        b"",
    );
    assert_eq!(stat_b.status, 404, "{}", stat_b.body_text());

    let put_b = http_raw(
        stack.api.local_addr(),
        "PUT",
        &format!("{base}/file?path=%2Ftmp%2Fx"),
        &[
            ("Authorization", &key_b),
            ("Content-Type", "application/octet-stream"),
        ],
        b"nope",
    );
    assert_eq!(put_b.status, 404, "{}", put_b.body_text());

    let watch_b = http_raw(
        stack.api.local_addr(),
        "GET",
        &format!("{base}/watch?path=%2F"),
        &[("Authorization", &key_b)],
        b"",
    );
    assert_eq!(watch_b.status, 404, "{}", watch_b.body_text());

    assert_eq!(
        stack.worker.state.lock().unwrap().fs_requests,
        0,
        "unauthorized tenant must never reach the worker"
    );
}
