#![forbid(unsafe_code)]

//! Placement throughput through a real `SchedulerServer` (embedded in-memory log, loopback mock
//! workers) with and without a backlog of waiting `JobTier::Batch` jobs.
//!
//! ```sh
//! cargo bench -p rvisor-infra-scheduler --bench batch_backlog
//! ```
//!
//! Each trial runs every arm on a fresh scheduler, in the same process:
//! - `on-demand, no backlog`: the fleet is pre-filled to 60%, then `N` on-demand creates.
//! - `on-demand, 100k batch waiting`: the same, after 100,000 batch creates (start deadline in an
//!   hour) are ingested and deferred (60% is above the 50% batch headroom, so none may start).
//! - `on-demand, 100k placed`: the same, after 100,000 on-demand creates are placed (a control for
//!   the size of the log and the scheduler's job table, without any batch job).
//! - `batch fill, idle fleet`: 100,000 batch creates on an idle fleet, drained by the fill pass.
//! - `trickle`: one on-demand create at a time (`TRICKLE` of them, each waited for) on a fleet
//!   pre-filled to 20%, with no backlog, and with 100,000 batch jobs that fit the fleet's room but
//!   no worker (a shape class no worker has), so every fill pass offers a full window to the
//!   plugin and places nothing; and, as the control, with 100,000 placed on-demand jobs. Reports
//!   create-to-spawn latency percentiles.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::SharedShardLog;
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobTier, JoinRequest, PreemptionOutcome,
    RECORD_VERSION, WorkerMessage,
};

const WORKERS: usize = 64;
const WORKER_CPU: u32 = 1_000_000;
const WORKER_MEM: u32 = 1_000_000;
const MEASURED: usize = 20_000;
const BACKLOG: usize = 100_000;
const TRIALS: usize = 3;
const TRICKLE: usize = 2_000;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct MockWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for MockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// `Ok(None)` on a read timeout, `Err` once the scheduler has gone away.
fn read_frame(stream: &mut TcpStream) -> std::io::Result<Option<WorkerMessage>> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    match stream.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    let h = FrameHeader::decode(&hdr).expect("header");
    let mut full = hdr.to_vec();
    let mut payload = vec![0u8; h.payload_len as usize];
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.read_exact(&mut payload)?;
    stream.set_read_timeout(Some(Duration::from_millis(50)))?;
    full.extend_from_slice(&payload);
    Ok(Some(WorkerMessage::decode_frame(&full).expect("frame").1))
}

fn join_worker(sched: &SchedulerServer, idx: usize, spawned: Arc<AtomicU64>) -> MockWorker {
    let mut stream = TcpStream::connect(sched.local_addr()).expect("connect");
    let _ = stream.set_nodelay(true);
    let probe = HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: WORKER_MEM,
        total_cpu_millis: WORKER_CPU,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        kernel_major: 6,
        kernel_minor: 12,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x22; 32],
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    };
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: format!("bench-worker-{idx}"),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe,
    });
    stream
        .write_all(&join.encode_frame(1).expect("encode"))
        .expect("join");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match read_frame(&mut stream) {
        Ok(Some(WorkerMessage::JoinResponse(_))) => {}
        other => panic!("expected JoinResponse, got {other:?}"),
    }
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop2.load(Ordering::Acquire) {
            match read_frame(&mut stream) {
                Ok(Some(WorkerMessage::SpawnBatch(b))) => {
                    spawned.fetch_add(b.items.len() as u64, Ordering::Relaxed);
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
    MockWorker {
        stop,
        handle: Some(handle),
    }
}

fn request(seq: u64, tier: JobTier, cpu: u32, mem: u32, shape_class: u32) -> JobCreateRequest {
    let now = now_unix_ms();
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&seq.to_le_bytes());
    request_id[8] = tier as u8 + 1;
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        shape_class,
        tenant_id: 1,
        request_id,
        manifest_digest: [0; 32],
        spec_digest: [0xCD; 32],
        cpu_millis: cpu,
        memory_mib: mem,
        deadline_unix_ms: now + 3_600_000,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        batch_start_deadline_unix_ms: match tier {
            JobTier::Batch => now + 3_600_000,
            JobTier::OnDemand | JobTier::Spot => 0,
        },
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn append(log: &SharedShardLog, seq: &mut u64, n: usize, tier: JobTier, cpu: u32, mem: u32) {
    let now = now_unix_ms();
    for _ in 0..n {
        *seq += 1;
        log.append_create(None, request(*seq, tier, cpu, mem, 1), now)
            .expect("append create");
    }
}

fn wait_count(counter: &AtomicU64, target: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while counter.load(Ordering::Relaxed) < target {
        assert!(
            Instant::now() < deadline,
            "spawned {} of {target}",
            counter.load(Ordering::Relaxed)
        );
        thread::sleep(Duration::from_micros(200));
    }
}

fn fleet() -> (
    SchedulerServer,
    SharedShardLog,
    Arc<AtomicU64>,
    Vec<MockWorker>,
) {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let log = sched.shared_log().expect("embedded log").clone();
    let spawned = Arc::new(AtomicU64::new(0));
    let workers = (0..WORKERS)
        .map(|i| join_worker(&sched, i, Arc::clone(&spawned)))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while sched.worker_count() < WORKERS {
        assert!(Instant::now() < deadline, "workers did not join");
        thread::sleep(Duration::from_millis(1));
    }
    (sched, log, spawned, workers)
}

#[derive(Copy, Clone, PartialEq)]
enum Before {
    Nothing,
    BatchWaiting,
    OnDemandPlaced,
}

/// Placements per second for `MEASURED` on-demand creates on a fleet pre-filled to 60%.
fn on_demand_arm(before: Before) -> f64 {
    let (sched, log, spawned, _workers) = fleet();
    let mut seq = 0u64;
    append(
        &log,
        &mut seq,
        WORKERS,
        JobTier::OnDemand,
        WORKER_CPU / 10 * 6,
        WORKER_MEM / 10 * 6,
    );
    wait_count(&spawned, WORKERS as u64, Duration::from_secs(30));

    match before {
        Before::Nothing => {}
        Before::BatchWaiting => {
            append(&log, &mut seq, BACKLOG, JobTier::Batch, 1, 1);
            let deadline = Instant::now() + Duration::from_secs(60);
            while sched.deferred_batch_jobs().len() < BACKLOG {
                assert!(Instant::now() < deadline, "backlog not ingested");
                thread::sleep(Duration::from_millis(20));
            }
            thread::sleep(Duration::from_millis(300));
            assert_eq!(
                spawned.load(Ordering::Relaxed),
                WORKERS as u64,
                "a batch job started"
            );
        }
        Before::OnDemandPlaced => {
            append(&log, &mut seq, BACKLOG, JobTier::OnDemand, 1, 1);
            wait_count(
                &spawned,
                (WORKERS + BACKLOG) as u64,
                Duration::from_secs(300),
            );
        }
    }
    let base = spawned.load(Ordering::Relaxed);

    let t0 = Instant::now();
    append(&log, &mut seq, MEASURED, JobTier::OnDemand, 1, 1);
    wait_count(&spawned, base + MEASURED as u64, Duration::from_secs(120));
    let rate = MEASURED as f64 / t0.elapsed().as_secs_f64();
    if before == Before::BatchWaiting {
        assert_eq!(sched.deferred_batch_jobs().len(), BACKLOG, "backlog moved");
    }
    rate
}

/// Placements per second draining `BACKLOG` batch creates onto an idle fleet.
fn fill_arm() -> f64 {
    let (_sched, log, spawned, _workers) = fleet();
    let mut seq = 0u64;
    let t0 = Instant::now();
    append(&log, &mut seq, BACKLOG, JobTier::Batch, 1, 1);
    wait_count(&spawned, BACKLOG as u64, Duration::from_secs(300));
    BACKLOG as f64 / t0.elapsed().as_secs_f64()
}

/// Create-to-spawn latency percentiles (p50, p99, max) in microseconds for `TRICKLE` sequential
/// on-demand creates.
fn trickle_arm(before: Before) -> (u64, u64, u64) {
    let (sched, log, spawned, _workers) = fleet();
    let mut seq = 0u64;
    append(
        &log,
        &mut seq,
        WORKERS,
        JobTier::OnDemand,
        WORKER_CPU / 5,
        WORKER_MEM / 5,
    );
    wait_count(&spawned, WORKERS as u64, Duration::from_secs(30));
    match before {
        Before::Nothing => {}
        Before::BatchWaiting => {
            let now = now_unix_ms();
            for _ in 0..BACKLOG {
                seq += 1;
                log.append_create(None, request(seq, JobTier::Batch, 1, 1, 2), now)
                    .expect("append create");
            }
            let deadline = Instant::now() + Duration::from_secs(60);
            while sched.deferred_batch_jobs().len() < BACKLOG {
                assert!(Instant::now() < deadline, "backlog not ingested");
                thread::sleep(Duration::from_millis(20));
            }
        }
        Before::OnDemandPlaced => {
            append(&log, &mut seq, BACKLOG, JobTier::OnDemand, 1, 1);
            wait_count(
                &spawned,
                (WORKERS + BACKLOG) as u64,
                Duration::from_secs(300),
            );
        }
    }
    let mut lat = Vec::with_capacity(TRICKLE);
    for _ in 0..TRICKLE {
        let target = spawned.load(Ordering::Relaxed) + 1;
        let t0 = Instant::now();
        append(&log, &mut seq, 1, JobTier::OnDemand, 1, 1);
        while spawned.load(Ordering::Relaxed) < target {
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "trickle create not spawned"
            );
            thread::yield_now();
        }
        lat.push(t0.elapsed().as_micros() as u64);
    }
    if before == Before::BatchWaiting {
        assert_eq!(
            sched.deferred_batch_jobs().len(),
            BACKLOG,
            "a batch job started"
        );
    }
    lat.sort_unstable();
    (lat[TRICKLE / 2], lat[TRICKLE * 99 / 100], lat[TRICKLE - 1])
}

fn main() {
    println!(
        "=== rvisor-infra-scheduler batch backlog benchmark (W={WORKERS}, N={MEASURED}, backlog={BACKLOG}) ==="
    );
    let mut rows: Vec<(&str, Vec<f64>)> = vec![
        ("on-demand, no backlog", Vec::new()),
        ("on-demand, 100k batch waiting", Vec::new()),
        ("on-demand, 100k placed", Vec::new()),
        ("batch fill, idle fleet", Vec::new()),
    ];
    for trial in 1..=TRIALS {
        let r = [
            on_demand_arm(Before::Nothing),
            on_demand_arm(Before::BatchWaiting),
            on_demand_arm(Before::OnDemandPlaced),
            fill_arm(),
        ];
        println!(
            "trial {trial}: no backlog {:>9.0}/s | 100k batch waiting {:>9.0}/s | 100k placed {:>9.0}/s | batch fill {:>9.0}/s",
            r[0], r[1], r[2], r[3]
        );
        for (row, v) in rows.iter_mut().zip(r) {
            row.1.push(v);
        }
        for (name, before) in [
            ("no backlog", Before::Nothing),
            ("100k unplaceable batch waiting", Before::BatchWaiting),
            ("100k placed", Before::OnDemandPlaced),
        ] {
            let (p50, p99, max) = trickle_arm(before);
            println!(
                "trial {trial}: trickle, {name:<31} create-to-spawn p50 {p50:>6} us p99 {p99:>6} us max {max:>6} us"
            );
        }
    }
    for (name, v) in &rows {
        let min = v.iter().copied().fold(f64::INFINITY, f64::min);
        let max = v.iter().copied().fold(0.0, f64::max);
        println!("{name:<32} placements/s min {min:>10.0} max {max:>10.0}");
    }
}
