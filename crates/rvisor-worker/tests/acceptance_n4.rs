#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package N4 (`rvisor-worker` bundle).
//!
//! Spins up an ephemeral loopback mock control plane speaking
//! `rvisor_protocol::WorkerMessage`, launches `rvisor-worker`, and verifies
//! one-round-trip `join`, `spawn` two-phase answers, `LeaderTerm`/`LeaseTerm`
//! fencing, `cancel` tombstones, `drain`, restart journal survival, and bundle
//! personality dispatch. Do not weaken; remove `#[ignore]` once passing.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, CancelRequest, CancelStatus, DrainRequest,
    FrameHeader, HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PlacementEpoch, RefusalReason, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-worker");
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
            Err(e) => panic!(
                "rvisor-worker did not connect to mock control plane within {timeout:?}: {e}"
            ),
        }
    }
}

fn read_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read frame payload");
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full).expect("decode WorkerMessage")
}

fn sample_spawn_item(request_id: [u8; 16], seq: u64, attempt: u32) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id: JobId::new(1, seq),
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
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
    }
}

#[test]
fn n4_join_fencing_cancel_tombstone_drain_and_journal_restart() {
    let tmp = TempDir::new("rvisor-n4");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let mut worker = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir),
    );

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));

    // 1. One-round-trip join.
    let (hdr, msg) = read_frame(&mut conn);
    match msg {
        WorkerMessage::JoinRequest(req) => {
            assert!(req.probe.total_memory_mib > 0);
            assert!(req.probe.total_cpu_millis > 0);
        }
        other => panic!("expected JoinRequest, got {other:?}"),
    }
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 9,
        lease_term: LeaseTerm(7),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x42; 32],
        telemetry_interval_ms: 500,
    });
    conn.write_all(&join_resp.encode_frame(hdr.correlation_id).unwrap())
        .unwrap();

    // 2. Stale LeaseTerm push must be refused with StaleLeaseTerm.
    let stale_batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(2),
        lease_term: LeaseTerm(6),
        items: vec![sample_spawn_item([1; 16], 1, 1)],
    });
    conn.write_all(&stale_batch.encode_frame(10).unwrap())
        .unwrap();
    let (_, reply) = read_frame(&mut conn);
    match reply {
        WorkerMessage::SpawnAdmitReply(r) => {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
            );
        }
        other => panic!("expected SpawnAdmitReply::Refused(StaleLeaseTerm), got {other:?}"),
    }

    // 3. Cancel leaves a tombstone; a delayed SpawnBatch for the same (request_id, attempt) is refused.
    let cancel = WorkerMessage::CancelRequest(CancelRequest {
        leader_term: LeaderTerm(2),
        lease_term: LeaseTerm(7),
        request_id: [9; 16],
        attempt: Attempt(1),
        deadline_unix_ms: 4_000_000_000_000,
    });
    conn.write_all(&cancel.encode_frame(11).unwrap()).unwrap();
    let (_, cancel_resp) = read_frame(&mut conn);
    match cancel_resp {
        WorkerMessage::CancelResponse(r) => assert_eq!(r.status, CancelStatus::Cancelled),
        other => panic!("expected CancelResponse::Cancelled, got {other:?}"),
    }

    // 4. Restart the worker against the SAME journal_dir and verify the tombstone survives!
    drop(conn);
    drop(worker);

    worker = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(cp_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir),
    );
    let mut conn2 = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr2, msg2) = read_frame(&mut conn2);
    assert!(matches!(msg2, WorkerMessage::JoinRequest(_)));
    let join_resp2 = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 9,
        lease_term: LeaseTerm(8),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x42; 32],
        telemetry_interval_ms: 500,
    });
    conn2
        .write_all(&join_resp2.encode_frame(hdr2.correlation_id).unwrap())
        .unwrap();

    let delayed_spawn = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(2),
        lease_term: LeaseTerm(8),
        items: vec![sample_spawn_item([9; 16], 2, 1)],
    });
    conn2
        .write_all(&delayed_spawn.encode_frame(12).unwrap())
        .unwrap();
    let (_, delayed_reply) = read_frame(&mut conn2);
    match delayed_reply {
        WorkerMessage::SpawnAdmitReply(r) => {
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::Tombstoned)
            );
        }
        other => panic!("expected Tombstoned refusal after restart, got {other:?}"),
    }

    // 5. Drain causes new spawns to be refused with Draining.
    let drain = WorkerMessage::DrainRequest(DrainRequest {
        lease_term: LeaseTerm(8),
        deadline_ms: 60_000,
    });
    conn2.write_all(&drain.encode_frame(13).unwrap()).unwrap();
    let (_, drain_resp) = read_frame(&mut conn2);
    assert!(matches!(
        drain_resp,
        WorkerMessage::DrainResponse(r) if r.accepted
    ));

    let post_drain = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(2),
        lease_term: LeaseTerm(8),
        items: vec![sample_spawn_item([0x55; 16], 3, 1)],
    });
    conn2
        .write_all(&post_drain.encode_frame(14).unwrap())
        .unwrap();
    let (_, post_drain_reply) = read_frame(&mut conn2);
    match post_drain_reply {
        WorkerMessage::SpawnAdmitReply(r) => {
            assert_eq!(r.decision, AdmitDecision::Refused(RefusalReason::Draining));
        }
        other => panic!("expected Draining refusal, got {other:?}"),
    }

    drop(worker);
}

#[test]
fn n4_single_bundle_personalities_dispatch() {
    for personality in ["worker", "pager", "switch", "gpuio"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--personality")
            .arg(personality)
            .arg("--help")
            .output()
            .expect("run worker bundle personality --help");
        assert!(
            output.status.success(),
            "personality `{personality}` --help failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
