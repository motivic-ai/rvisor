#![forbid(unsafe_code)]

//! Round trip of `LeaseRenewRequest` -> `LeaseRenewResponse` on one worker session of an
//! in-process scheduler with a durable embedded log (`SyncMode::Always`), while idle and during a
//! burst of creates that a scripted worker admits and readies at once, and in the third arm also
//! reports exited at once (each exit is a log append on the session's read thread).
//!
//! ```sh
//! cargo bench -p rvisor-infra-scheduler --bench lease_renew
//! ```

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, ExitReport, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest,
    JobId, JobKind, JobRuntime, JobTier, JoinRequest, LeaseRenewRequest, PreemptionOutcome,
    RECORD_VERSION, ReadyOutcome, SpawnAdmitReply, SpawnReadyEvent, WorkerMessage,
};

const BURST: usize = 500;
const TRIALS: usize = 3;
const RENEW_EVERY: Duration = Duration::from_millis(10);
const IDLE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq)]
enum Arm {
    Idle,
    Ready,
    ReadyExit,
}

impl Arm {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Ready => "create burst, admit+ready",
            Self::ReadyExit => "create burst, admit+ready+exit",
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
    let _ = stream.lock().unwrap().write_all(&bytes);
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
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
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
    }
}

/// Renewal round trips measured while `arm` runs, and how long the burst took.
fn run(arm: Arm, trial: usize) -> (Vec<Duration>, Duration) {
    let dir = std::env::temp_dir().join(format!(
        "rvisor-bench-lease-renew-{}-{trial}-{}",
        std::process::id(),
        arm as u8
    ));
    fs::create_dir_all(&dir).unwrap();
    let sched = SchedulerServer::start(SchedulerConfig::embedded("127.0.0.1:0", dir.clone()))
        .expect("start scheduler");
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
    let sent: Arc<Mutex<HashMap<u64, Instant>>> = Arc::default();
    let rtts: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let done = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let reader = {
        let (writer, sent, rtts, done) = (
            Arc::clone(&writer),
            Arc::clone(&sent),
            Arc::clone(&rtts),
            Arc::clone(&done),
        );
        thread::spawn(move || {
            while let Some((corr, msg)) = read_frame(&mut stream) {
                match msg {
                    WorkerMessage::LeaseRenewResponse(resp) => {
                        assert!(resp.accepted, "renewal refused");
                        if let Some(at) = sent.lock().unwrap().remove(&corr) {
                            rtts.lock().unwrap().push(at.elapsed());
                        }
                    }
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
                            if arm == Arm::ReadyExit {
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
                                let report = ExitReport {
                                    lease_term: joined.lease_term,
                                    record,
                                    result: BlobId::ZERO,
                                };
                                send(&writer, &WorkerMessage::ExitReport(report), corr);
                            }
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
            }
        })
    };

    let renewer = {
        let (writer, sent, stop) = (Arc::clone(&writer), Arc::clone(&sent), Arc::clone(&stop));
        thread::spawn(move || {
            let mut corr = 1_000_000u64;
            while !stop.load(Ordering::Relaxed) {
                corr += 1;
                sent.lock().unwrap().insert(corr, Instant::now());
                let req = LeaseRenewRequest {
                    worker_id: joined.worker_id,
                    current_lease_term: joined.lease_term,
                    draining: false,
                    drain_until_ms: 0,
                };
                send(&writer, &WorkerMessage::LeaseRenewRequest(req), corr);
                thread::sleep(RENEW_EVERY);
            }
        })
    };

    let start = Instant::now();
    if arm == Arm::Idle {
        thread::sleep(IDLE);
    } else {
        for i in 0..BURST {
            log.append_create(None, create(i as u64), now_unix_ms())
                .expect("append_create");
        }
        let appended = start.elapsed();
        let deadline = Instant::now() + Duration::from_secs(120);
        while done.load(Ordering::Relaxed) < BURST {
            assert!(
                Instant::now() < deadline,
                "burst did not finish: {} of {BURST} spawned, appends took {:?}",
                done.load(Ordering::Relaxed),
                appended
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    let took = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    renewer.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !sent.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "renewals left unanswered");
        thread::sleep(Duration::from_millis(1));
    }
    let _ = writer.lock().unwrap().shutdown(Shutdown::Both);
    reader.join().unwrap();
    drop(sched);
    let _ = fs::remove_dir_all(&dir);
    let out = std::mem::take(&mut *rtts.lock().unwrap());
    (out, took)
}

fn pct(sorted: &[Duration], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx].as_secs_f64() * 1e6
}

fn main() {
    println!("lease_renew: renewal every {RENEW_EVERY:?}, burst {BURST} creates, {TRIALS} trials");
    for trial in 1..=TRIALS {
        for arm in [Arm::Idle, Arm::Ready, Arm::ReadyExit] {
            let (mut rtts, took) = run(arm, trial);
            rtts.sort_unstable();
            println!(
                "trial {trial} {:<32} n={:<5} p50={:>8.1} us p99={:>8.1} us max={:>8.1} us window={:>7.1} ms",
                arm.name(),
                rtts.len(),
                pct(&rtts, 0.50),
                pct(&rtts, 0.99),
                pct(&rtts, 1.0),
                took.as_secs_f64() * 1e3
            );
        }
    }
}
