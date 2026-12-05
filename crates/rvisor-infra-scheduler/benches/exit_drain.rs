#![forbid(unsafe_code)]

//! How long a burst of `ExitReport`s takes to be acknowledged on one worker session of an
//! in-process scheduler with a durable embedded log (`SyncMode::Always`), and how many WAL syncs
//! the log made for it. The peer sends admissions and ready events before the burst. The burst is
//! one write to the socket. In the second arm a `TerminateResponse` precedes every exit report,
//! as when the jobs were terminated.
//!
//! ```sh
//! cargo bench -p rvisor-infra-scheduler --bench exit_drain
//! ```

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, ExitReport, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest,
    JobId, JobKind, JobRuntime, JobTier, JoinRequest, LeaseRenewRequest, PreemptionOutcome,
    RECORD_VERSION, ReadyOutcome, SpawnAdmitReply, SpawnItem, SpawnReadyEvent, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

const EXITS: usize = 2_000;
const TRIALS: usize = 6;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: String) -> Self {
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Arm {
    Exits,
    RepliesBetween,
}

impl Arm {
    fn name(self) -> &'static str {
        match self {
            Self::Exits => "exit reports back to back",
            Self::RepliesBetween => "a terminate reply before each",
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| d.as_millis() as u64)
}

fn send(stream: &Mutex<TcpStream>, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame(corr).expect("encode");
    stream
        .lock()
        .unwrap()
        .write_all(&bytes)
        .expect("write worker frame");
}

fn read_frame(stream: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).expect("header");
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    stream.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode");
    Some((hdr.correlation_id, msg))
}

fn create(tag: u64) -> JobCreateRequest {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&tag.to_le_bytes());
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 1,
        tenant_id: 1,
        request_id,
        manifest_digest: [0; 32],
        spec_digest: [0xAB; 32],
        cpu_millis: 1,
        memory_mib: 1,
        deadline_unix_ms: now_unix_ms() + 600_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
    }
}

/// How long the burst took to be acknowledged, and the WAL syncs the log made meanwhile.
fn run(arm: Arm, trial: usize, serial: bool) -> (Duration, u64) {
    let dir = TempDir::new(format!(
        "rvisor-bench-exit-drain-{}-{trial}-{serial}-{}",
        std::process::id(),
        arm as u8
    ));
    let sched = SchedulerServer::start(SchedulerConfig::embedded("127.0.0.1:0", dir.0.clone()))
        .expect("start scheduler");
    sched.set_serial_exits(serial);
    let log = sched.shared_log().expect("embedded log").clone();

    let mut stream = TcpStream::connect(sched.local_addr()).unwrap();
    stream.set_nodelay(true).unwrap();
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: "bench".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 1 << 30,
            total_cpu_millis: 1 << 30,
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
        },
    });
    stream.write_all(&join.encode_frame(1).unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let Some((_, WorkerMessage::JoinResponse(joined))) = read_frame(&mut stream) else {
        panic!("no JoinResponse");
    };
    stream.set_read_timeout(None).unwrap();

    let writer = Arc::new(Mutex::new(stream.try_clone().unwrap()));
    let placed: Arc<Mutex<Vec<SpawnItem>>> = Arc::default();
    let acked = Arc::new(AtomicUsize::new(0));
    let stop_renew = Arc::new((Mutex::new(false), Condvar::new()));
    let renew_failed = Arc::new(AtomicBool::new(false));

    let renewer = {
        let writer = Arc::clone(&writer);
        let stop_renew = Arc::clone(&stop_renew);
        let renew_failed = Arc::clone(&renew_failed);
        let interval = Duration::from_millis((joined.lease_duration_ms / 3).max(250));
        let worker_id = joined.worker_id;
        let lease_term = joined.lease_term;
        thread::spawn(move || {
            let (lock, cv) = &*stop_renew;
            let mut corr = 1u64 << 60;
            let mut stopped = lock.lock().unwrap();
            while !*stopped {
                let (guard, _) = cv.wait_timeout(stopped, interval).unwrap();
                stopped = guard;
                if *stopped {
                    break;
                }
                let renew = WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                    worker_id,
                    current_lease_term: lease_term,
                    draining: false,
                    drain_until_ms: 0,
                });
                let bytes = renew.encode_frame(corr).expect("encode renew");
                corr += 1;
                if writer.lock().unwrap().write_all(&bytes).is_err() {
                    renew_failed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        })
    };

    let reader = {
        let (writer, placed, acked) =
            (Arc::clone(&writer), Arc::clone(&placed), Arc::clone(&acked));
        thread::spawn(move || {
            while let Some((corr, msg)) = read_frame(&mut stream) {
                match msg {
                    WorkerMessage::SpawnBatch(batch) => {
                        for item in batch.items {
                            let admit = SpawnAdmitReply {
                                request_id: item.request_id,
                                job_id: item.job_id,
                                attempt: item.attempt,
                                decision: AdmitDecision::Admitted,
                            };
                            send(&writer, &WorkerMessage::SpawnAdmitReply(admit), corr);
                            let ready = SpawnReadyEvent {
                                request_id: item.request_id,
                                job_id: item.job_id,
                                attempt: item.attempt,
                                epoch: item.epoch,
                                outcome: ReadyOutcome::Ready {
                                    control_endpoint: "unix:///bench".into(),
                                },
                            };
                            send(&writer, &WorkerMessage::SpawnReadyEvent(ready), corr);
                            placed.lock().unwrap().push(item);
                        }
                    }
                    WorkerMessage::ExitAck { .. } => {
                        acked.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        })
    };

    for i in 0..EXITS {
        log.append_create(None, create(i as u64), now_unix_ms())
            .expect("append_create");
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    while placed.lock().unwrap().len() < EXITS {
        assert!(Instant::now() < deadline, "the jobs were not all placed");
        thread::sleep(Duration::from_millis(1));
    }
    let placed_snapshot = placed.lock().unwrap().clone();
    for item in &placed_snapshot {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        assert!(
            remaining > 0,
            "timed out waiting for job {:?} readiness barrier",
            item.job_id
        );
        let status = log.wait_ready(item.job_id, remaining);
        assert!(
            status.ready,
            "job {:?} did not reach ready before exit burst: {status:?}",
            item.job_id
        );
    }

    let mut burst = Vec::new();
    for (corr, item) in (1u64..).zip(placed_snapshot.iter()) {
        if arm == Arm::RepliesBetween {
            let reply = TerminateResponse {
                job_id: item.job_id,
                status: TerminateStatus::Delivered,
            };
            let reply = WorkerMessage::TerminateResponse(reply);
            burst.extend(reply.encode_frame(corr).expect("encode"));
        }
        let record = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: item.job_id,
            reason: ExitReason::Exited,
            worker_id: joined.worker_id,
            epoch: item.epoch,
            attempt: item.attempt,
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let report = WorkerMessage::ExitReport(ExitReport {
            lease_term: joined.lease_term,
            record,
            result: BlobId::ZERO,
        });
        burst.extend(report.encode_frame(corr).expect("encode"));
    }

    let syncs = log.wal_sync_count();
    let start = Instant::now();
    writer.lock().unwrap().write_all(&burst).unwrap();
    let deadline = start + Duration::from_secs(300);
    while acked.load(Ordering::Relaxed) < EXITS {
        assert!(
            Instant::now() < deadline,
            "{} of {EXITS} exits acknowledged",
            acked.load(Ordering::Relaxed)
        );
        thread::sleep(Duration::from_micros(200));
    }
    let took = start.elapsed();
    let syncs = log.wal_sync_count() - syncs;
    {
        let (lock, cv) = &*stop_renew;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    renewer.join().unwrap();
    let _ = writer.lock().unwrap().shutdown(Shutdown::Both);
    assert!(
        !renew_failed.load(Ordering::Relaxed),
        "lease renewer write failed before shutdown"
    );
    reader.join().unwrap();
    drop(sched);
    drop(dir);
    (took, syncs)
}

fn main() {
    println!("exit_drain: {EXITS} exit reports in one burst, {TRIALS} trials");
    for trial in 0..TRIALS {
        for arm in [Arm::Exits, Arm::RepliesBetween] {
            for serial in [trial % 2 == 0, trial % 2 != 0] {
                let (took, syncs) = run(arm, trial, serial);
                let mode = if serial { "serial" } else { "pipelined" };
                println!(
                    "trial {trial} {mode:<9} {:<30} acknowledged in {:>8.1} ms wal_syncs={syncs}",
                    arm.name(),
                    took.as_secs_f64() * 1e3
                );
            }
        }
    }
}
