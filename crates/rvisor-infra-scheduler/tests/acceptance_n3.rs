#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package N3 (`rvisor-infra-scheduler`).
//!
//! Launches `rvisor-infra-scheduler` on an ephemeral port (`127.0.0.1:0`) and
//! connects mock workers speaking `rvisor_protocol::WorkerMessage`.
//! Do not weaken these tests; remove `#[ignore]` once passing.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{FrameHeader, HostArch, HostProbe, JoinRequest, WorkerMessage};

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
            .expect("spawn rvisor-infra-scheduler");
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

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "rvisor-infra-scheduler did not write bound address to {} within {:?}",
        path.display(),
        timeout
    );
}

fn read_worker_frame(stream: &mut TcpStream) -> WorkerMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    full.extend_from_slice(&payload);
    let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
    msg
}

#[test]
#[ignore = "acceptance: G1 N3"]
fn n3_one_round_trip_join_and_worker_table_registration() {
    let tmp = TempDir::new("rvisor-n3");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("sched.addr");
    fs::create_dir_all(&state_dir).unwrap();

    let _sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );

    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    let mut stream = TcpStream::connect(sched_addr).expect("connect to scheduler");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    let join_req = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: "mock-worker-1".into(),
        listen_addr: "127.0.0.1:0".into(),
        probe: HostProbe {
            arch: HostArch::Arm64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 48,
            warden_build_digest: [0x22; 32],
        },
    });
    stream
        .write_all(&join_req.encode_frame(1).unwrap())
        .expect("send JoinRequest");

    match read_worker_frame(&mut stream) {
        WorkerMessage::JoinResponse(resp) => {
            assert_ne!(resp.worker_id, 0, "worker_id must be assigned");
            assert_ne!(resp.lease_term.0, 0, "lease_term must be non-zero");
            assert!(
                resp.lease_duration_ms > 0,
                "monotonic lease duration required"
            );
            assert!(
                resp.fence_margin_ms < resp.lease_duration_ms,
                "fence margin must be strictly shorter than lease duration"
            );
        }
        other => panic!("expected one-round-trip JoinResponse, got {other:?}"),
    }
}

#[test]
#[ignore = "acceptance: G1 N3"]
fn n3_placement_refusal_retry_and_general_tier_excludes_reclaimable_workers() {
    // Required black-box behaviour alongside one-round-trip join:
    // (1) Place a JobTier::General create when only a reclaimable worker is joined ->
    //     not placed on the reclaimable worker; place a JobTier::Spot create -> placed.
    // (2) When worker A answers SpawnAdmitReply::Refused(NoCapacity), scheduler
    //     re-places onto worker B (excluding worker A) and accepts Admitted + Ready.
    // (3) Duplicate ExitReport for the same JobId is acknowledged and recorded once.
    let tmp = TempDir::new("rvisor-n3-place");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("sched.addr");
    fs::create_dir_all(&state_dir).unwrap();

    let _sched = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );
    let _addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    unimplemented!("N3: verify tier filtering, refusal re-placement, and exit deduplication");
}
