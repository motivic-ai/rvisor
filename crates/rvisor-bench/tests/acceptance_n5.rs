#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package N5 (`rvisor-bench`: null worker and
//! control-plane load generator).
//!
//! Do not weaken these tests; remove `#[ignore]` once passing.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelStatus, DrainRequest,
    FrameHeader, HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PlacementEpoch, ReadyOutcome, RefusalReason, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, TerminateStatus, WorkerMessage,
};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-bench");
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("null-worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full).expect("decode WorkerMessage")
}

#[test]
fn n5_null_worker_full_protocol_lifecycle() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let _nw = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
            .arg("null-worker")
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--capacity")
            .arg("64"),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, msg) = read_frame(&mut conn);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    });
    conn.write_all(&join_resp.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();

    // Spawn item -> immediate Admitted + Ready.
    let job_id = JobId::new(0, 1);
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [1; 16],
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Manifest {
                manifest: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0x11; 32],
                ),
                spec: BlobId::ZERO,
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 128,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        }],
    });
    conn.write_all(&batch.encode_frame(2).unwrap()).unwrap();

    let (_, admit) = read_frame(&mut conn);
    assert!(matches!(
        admit,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
    ));
    let (_, ready) = read_frame(&mut conn);
    assert!(matches!(
        ready,
        WorkerMessage::SpawnReadyEvent(r) if matches!(r.outcome, ReadyOutcome::Ready { .. })
    ));

    // Terminate -> Delivered + ExitReport.
    let term = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch: PlacementEpoch(1),
        grace_ms: 1000,
    });
    conn.write_all(&term.encode_frame(3).unwrap()).unwrap();
    let (_, t_resp) = read_frame(&mut conn);
    assert!(matches!(
        t_resp,
        WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
    ));
    let (_, exit_rep) = read_frame(&mut conn);
    assert!(matches!(
        exit_rep,
        WorkerMessage::ExitReport(r) if r.record.job_id == job_id
    ));

    // Cancel tombstones unknown (request_id, attempt).
    let cancel = WorkerMessage::CancelRequest(CancelRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        request_id: [2; 16],
        attempt: Attempt(1),
        deadline_unix_ms: 4_000_000_000_000,
    });
    conn.write_all(&cancel.encode_frame(4).unwrap()).unwrap();
    let (_, c_resp) = read_frame(&mut conn);
    assert!(matches!(
        c_resp,
        WorkerMessage::CancelResponse(r) if r.status == CancelStatus::Cancelled
    ));

    // Drain refuses subsequent spawns.
    let drain = WorkerMessage::DrainRequest(DrainRequest {
        lease_term: LeaseTerm(1),
        deadline_ms: 10_000,
    });
    conn.write_all(&drain.encode_frame(5).unwrap()).unwrap();
    let (_, d_resp) = read_frame(&mut conn);
    assert!(matches!(
        d_resp,
        WorkerMessage::DrainResponse(r) if r.accepted
    ));

    let refused_batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [3; 16],
            job_id: JobId::new(0, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::Manifest {
                manifest: BlobId::ZERO,
                spec: BlobId::ZERO,
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits::default(),
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        }],
    });
    conn.write_all(&refused_batch.encode_frame(6).unwrap())
        .unwrap();
    let (_, ref_resp) = read_frame(&mut conn);
    assert!(matches!(
        ref_resp,
        WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(RefusalReason::Draining)
    ));
}

fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut scratch = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut scratch) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let content_len: usize = header_str
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find_map(|(k, v)| {
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let total = header_end + content_len;
    while buf.len() < total {
        match stream.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf[..buf.len().min(total)]).into_owned())
}

#[test]
fn n5_loadgen_reports_throughput_latency_duplicates_and_losses() {
    // Minimal idempotent mock HTTP server returning a unique job_id per distinct
    // request_id and the same job_id on deliberate retries.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        let mut seq = 0u64;
        let mut by_req_id: HashMap<String, String> = HashMap::new();
        while !stop_srv.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                    let Some(req_text) = read_http_request(&mut s) else {
                        continue;
                    };
                    let req_id = req_text
                        .lines()
                        .find_map(|l| l.strip_prefix("request_id="))
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let job_id = if let Some(existing) = by_req_id.get(&req_id) {
                        existing.clone()
                    } else {
                        seq += 1;
                        let id = format!("0:{seq}");
                        by_req_id.insert(req_id, id.clone());
                        id
                    };
                    let body = format!("job_id={job_id}\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });

    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
        .arg("loadgen")
        .arg("--target")
        .arg(format!("http://{addr}"))
        .arg("--requests")
        .arg("16")
        .arg("--concurrency")
        .arg("4")
        .arg("--retries")
        .arg("8")
        .arg("--json")
        .output()
        .expect("run rvisor-bench loadgen");

    stop.store(true, Ordering::Release);
    server.join().expect("mock HTTP server thread panicked");
    assert!(
        output.status.success(),
        "loadgen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("creates_per_sec"),
        "missing creates_per_sec: {stdout}"
    );
    assert!(stdout.contains("p99_ms"), "missing p99_ms: {stdout}");
    assert!(
        stdout.contains("\"retries_sent\":8"),
        "expected 8 retries sent: {stdout}"
    );
    assert!(
        stdout.contains("\"retries_matched\":8"),
        "expected 8 retries matched: {stdout}"
    );
    assert!(
        stdout.contains("\"duplicates\":0"),
        "expected 0 duplicates: {stdout}"
    );
    assert!(
        stdout.contains("\"losses\":0"),
        "expected 0 losses: {stdout}"
    );
}
