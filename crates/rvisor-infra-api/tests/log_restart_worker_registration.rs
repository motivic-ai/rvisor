#![forbid(unsafe_code)]

//! Regression test for #2270:
//! Restarting a WAL-backed `LogServer` under a live `SchedulerServer` clears the log's
//! in-memory worker registrations. With one idle worker and one worker running a job,
//! periodic telemetry from both sessions restores both rows in the restarted log within
//! one telemetry interval (with margin for TCP reconnect), and a terminate issued through
//! `ApiServer` reaches the running job on its worker.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, MultiShardConfig, ShardEndpoint};
use rvisor_infra_log::{LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, FrameHeader, HostArch, HostProbe, JobId, JoinRequest, JoinResponse, LeaderTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, ReadyOutcome, SpawnAdmitReply,
    SpawnReadyEvent, TelemetryBatch, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn send_worker_frame(
    stream: &mut TcpStream,
    msg: &WorkerMessage,
    corr: u64,
) -> std::io::Result<()> {
    let bytes = msg
        .encode_frame(corr)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    stream.write_all(&bytes)
}

fn try_read_worker_frame(
    stream: &mut TcpStream,
    timeout: Duration,
) -> std::io::Result<Option<(FrameHeader, WorkerMessage)>> {
    stream.set_read_timeout(Some(timeout))?;
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    match stream.read_exact(&mut hdr_buf) {
        Ok(()) => {}
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.read_exact(&mut payload)?;
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full)
        .map(Some)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))
}

struct LiveTestWorker {
    join: JoinResponse,
    terminates: Arc<Mutex<Vec<TerminateRequest>>>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl LiveTestWorker {
    fn start(sched_addr: SocketAddr, identity: &str, cpu_millis: u32, memory_mib: u32) -> Self {
        let listen = TcpListener::bind("127.0.0.1:0").expect("bind worker listen");
        listen.set_nonblocking(true).unwrap();
        let listen_addr = listen.local_addr().unwrap();

        let mut cp = TcpStream::connect(sched_addr).expect("connect to scheduler");
        cp.set_nodelay(true).unwrap();
        let probe = HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0u8; 32],
            total_memory_mib: memory_mib,
            total_cpu_millis: cpu_millis,
            has_kvm: false,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 8,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0u8; 32],
            gpu_classes: Vec::new(),
        };
        send_worker_frame(
            &mut cp,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
                identity: identity.to_owned(),
                listen_addr: listen_addr.to_string(),
                tunnel_addr: String::new(),
                probe,
            }),
            1,
        )
        .expect("send JoinRequest");
        let (_, msg) = try_read_worker_frame(&mut cp, Duration::from_secs(5))
            .expect("read JoinResponse")
            .expect("JoinResponse frame");
        let WorkerMessage::JoinResponse(join) = msg else {
            panic!("expected JoinResponse, got {msg:?}");
        };

        let stop = Arc::new(AtomicBool::new(false));
        let terminates: Arc<Mutex<Vec<TerminateRequest>>> = Arc::new(Mutex::new(Vec::new()));

        // Inbound `--listen` listener handling direct API `TerminateRequest`s.
        let stop_in = Arc::clone(&stop);
        let term_in = Arc::clone(&terminates);
        let inbound_handle = thread::spawn(move || {
            while !stop_in.load(Ordering::Acquire) {
                match listen.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, WorkerMessage::TerminateRequest(req))) =
                            WorkerMessage::decode_frame(&full)
                        else {
                            continue;
                        };
                        term_in.lock().unwrap().push(req);
                        let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                            job_id: req.job_id,
                            status: TerminateStatus::Delivered,
                        });
                        if let Ok(wire) = reply.encode_frame(hdr.correlation_id) {
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // Outbound scheduler session loop: admits spawns as Ready and emits periodic
        // TelemetryBatch frames at `join.telemetry_interval_ms` (matching product worker).
        let stop_cp = Arc::clone(&stop);
        let worker_id = join.worker_id;
        let lease_term = join.lease_term;
        let telemetry_interval = Duration::from_millis(u64::from(join.telemetry_interval_ms));
        let cp_handle = thread::spawn(move || {
            let mut next_corr = 10u64;
            let mut active_jobs = 0u32;
            let mut used_cpu = 0u32;
            let mut used_mem = 0u32;
            let mut last_telemetry = Instant::now();
            while !stop_cp.load(Ordering::Acquire) {
                match try_read_worker_frame(&mut cp, Duration::from_millis(20)) {
                    Ok(Some((hdr, WorkerMessage::SpawnBatch(batch)))) => {
                        for item in batch.items {
                            active_jobs += 1;
                            used_cpu = used_cpu.saturating_add(item.limits.cpu_millis);
                            used_mem = used_mem.saturating_add(item.limits.memory_mib);
                            let _ = send_worker_frame(
                                &mut cp,
                                &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
                                    request_id: item.request_id,
                                    job_id: item.job_id,
                                    attempt: item.attempt,
                                    decision: AdmitDecision::Admitted,
                                }),
                                hdr.correlation_id,
                            );
                            let _ = send_worker_frame(
                                &mut cp,
                                &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                                    request_id: item.request_id,
                                    job_id: item.job_id,
                                    attempt: item.attempt,
                                    epoch: item.epoch,
                                    outcome: ReadyOutcome::Ready {
                                        control_endpoint: format!(
                                            "unix:///nonexistent/{}.sock",
                                            item.job_id
                                        ),
                                    },
                                }),
                                hdr.correlation_id,
                            );
                        }
                    }
                    Ok(Some(_)) | Ok(None) => {}
                    Err(_) => break,
                }
                if last_telemetry.elapsed() >= telemetry_interval {
                    last_telemetry = Instant::now();
                    let batch = TelemetryBatch {
                        worker_id,
                        lease_term,
                        region_id: 0,
                        az_id: 0,
                        vpc_id: 0,
                        free_cpu_millis: cpu_millis.saturating_sub(used_cpu),
                        free_memory_mib: memory_mib.saturating_sub(used_mem),
                        active_jobs,
                        pending_exits: 0,
                        draining: false,
                        drain_deadline_ms: 0,
                        reclaim_notice_received: false,
                        reclaim_deadline_ms: 0,
                        exposure_bytes: 0,
                        drain_rate_bps: 0,
                        watermarks: Vec::new(),
                    };
                    if send_worker_frame(&mut cp, &WorkerMessage::TelemetryBatch(batch), next_corr)
                        .is_err()
                    {
                        break;
                    }
                    next_corr += 1;
                }
            }
        });

        Self {
            join,
            terminates,
            stop,
            handles: vec![inbound_handle, cp_handle],
        }
    }
}

impl Drop for LiveTestWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn http_post_json(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect api");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write http req");
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).expect("read status");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("parse status");
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read header");
        if n == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body_buf = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body_buf).expect("read body");
    }
    (status, String::from_utf8(body_buf).expect("utf8 body"))
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!(r#""{key}":""#);
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

#[test]
fn wal_log_restart_under_live_scheduler_restores_idle_and_busy_workers_and_api_terminate() {
    const TELEMETRY_INTERVAL_MS: u32 = 250;

    let tmp = TempDir::new("rvisor-2270-log-restart");
    let wal_dir = tmp.0.join("wal");

    // 1. Start a WAL-backed LogServer on an ephemeral port.
    let log_1 = SharedShardLog::new(
        ShardLog::open(&wal_dir, 0, LeaderTerm(1)).expect("open initial WAL ShardLog"),
    );
    let log_server_1 = LogServer::bind("127.0.0.1:0", log_1).expect("bind LogServer 1");
    let log_addr = log_server_1.local_addr();

    // 2. Start a live SchedulerServer pointing at the remote LogServer with a short telemetry interval.
    let mut sched_cfg = SchedulerConfig::remote("127.0.0.1:0", log_addr.to_string());
    sched_cfg.telemetry_interval_ms = TELEMETRY_INTERVAL_MS;
    sched_cfg.lease_duration_ms = 30_000;
    sched_cfg.fence_margin_ms = 5_000;
    let sched = SchedulerServer::start(sched_cfg).expect("start remote scheduler");

    // 3. Start an ApiServer backed by that same remote LogServer.
    let api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::MultiShard(MultiShardConfig::new(vec![ShardEndpoint::single(
            0, log_addr,
        )])),
    ))
    .expect("start ApiServer");

    // 4. Join two workers:
    //    - `idle_worker` (small capacity) stays idle
    //    - `busy_worker` (large capacity) receives and runs a sandbox
    let idle_worker = LiveTestWorker::start(sched.local_addr(), "idle-worker", 1_000, 1_024);
    let busy_worker = LiveTestWorker::start(sched.local_addr(), "busy-worker", 16_000, 16_384);

    // Wait for both workers to appear in the initial log's directory.
    let mut client_1 = LogClient::connect(log_addr, Duration::from_secs(3)).expect("connect log 1");
    let init_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let listed = client_1
            .list_workers()
            .expect("list_workers before restart");
        if listed.len() == 2 {
            break;
        }
        assert!(
            Instant::now() < init_deadline,
            "expected 2 workers before restart, got {listed:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Create a sandbox that requires >1_000 cpu_millis so it lands deterministically on `busy_worker`.
    let (create_status, create_body) = http_post_json(
        api.local_addr(),
        "/v1/sandboxes?wait_ready_ms=5000",
        r#"{"cpu_millis":2000,"memory_mib":256}"#,
    );
    assert_eq!(create_status, 201, "create failed: {create_body}");
    let job_id_str = extract_json_str(&create_body, "job_id").expect("job_id in create response");
    let job_id: JobId = job_id_str.parse().expect("parse JobId");
    let ready_status = client_1
        .wait_ready(job_id, 5_000)
        .expect("wait_ready created job");
    assert!(
        ready_status.ready,
        "job did not become ready: {ready_status:?}"
    );
    let initial_status = client_1.query_job(job_id).expect("query created job");
    assert_eq!(
        initial_status.placement.expect("placement").worker_id,
        busy_worker.join.worker_id
    );
    drop(client_1);

    // 5. Restart the WAL-backed LogServer on the same `wal_dir` and `log_addr` while the
    //    scheduler, API, and both workers remain running.
    drop(log_server_1);

    let log_2 = SharedShardLog::new(
        ShardLog::open(&wal_dir, 0, LeaderTerm(2)).expect("reopen WAL ShardLog"),
    );
    let restart_deadline = Instant::now() + Duration::from_secs(3);
    let log_server_2 = loop {
        match LogServer::bind(log_addr.to_string(), log_2.clone()) {
            Ok(srv) => break srv,
            Err(err) if Instant::now() < restart_deadline => {
                let _ = err;
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("failed to rebind LogServer on {log_addr}: {err}"),
        }
    };
    let restarted_at = Instant::now();

    // Immediately after restart, durable job state is present in the WAL while in-memory
    // worker registrations start empty until telemetry restores them.
    let mut client_2 = LogClient::connect(log_addr, Duration::from_secs(3)).expect("connect log 2");
    assert!(
        client_2
            .query_job(job_id)
            .expect("query_job after restart")
            .found,
        "durable job must survive WAL log restart"
    );

    // 6. Both the idle worker and the busy worker must reappear in the restarted log's worker
    //    list promptly via periodic telemetry (bounded by ~one telemetry interval + reconnect slack).
    let restore_budget = Duration::from_millis(u64::from(TELEMETRY_INTERVAL_MS) * 4 + 500);
    let restore_deadline = restarted_at + restore_budget;
    let restored_after = loop {
        let listed = client_2.list_workers().expect("list_workers after restart");
        let has_idle = listed
            .iter()
            .any(|w| w.worker_id == idle_worker.join.worker_id);
        let has_busy = listed
            .iter()
            .any(|w| w.worker_id == busy_worker.join.worker_id);
        if has_idle && has_busy {
            break restarted_at.elapsed();
        }
        assert!(
            Instant::now() < restore_deadline,
            "workers not restored in restarted log within {restore_budget:?}: {listed:?}"
        );
        thread::sleep(Duration::from_millis(15));
    };
    eprintln!(
        "[#2270] both idle and busy workers restored in restarted WAL log after {:.0} ms (telemetry interval {} ms)",
        restored_after.as_secs_f64() * 1e3,
        TELEMETRY_INTERVAL_MS
    );

    // 7. Terminate through the API must resolve `busy_worker` from the restarted log and
    //    deliver `TerminateRequest` directly to `busy_worker`'s `--listen` socket.
    let (term_status, term_body) = http_post_json(
        api.local_addr(),
        &format!("/v1/sandboxes/{job_id}/terminate"),
        "{}",
    );
    assert_eq!(
        term_status, 200,
        "API terminate failed after log restart: {term_body}"
    );
    let received = busy_worker.terminates.lock().unwrap();
    assert_eq!(
        received.len(),
        1,
        "expected 1 TerminateRequest, got {received:?}"
    );
    assert_eq!(received[0].job_id, job_id);
    assert!(
        idle_worker.terminates.lock().unwrap().is_empty(),
        "idle worker must not receive terminate for busy worker's job"
    );
    drop(received);

    drop(api);
    drop(sched);
    drop(log_server_2);
}
