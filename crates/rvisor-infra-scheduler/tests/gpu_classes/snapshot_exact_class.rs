use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use rvisor_infra_log::{JobState, LogClient};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, CreateFlags, CreateMode, FRAME_MAGIC, GpuClass, GpuKind, GpuSlotClass, JobId,
    JobTier, JoinRequest, LeaderTerm, PROTOCOL_VERSION, PreemptionOutcome, ReadyOutcome,
    SpawnAdmitReply, SpawnItem, SpawnReadyEvent, WorkerId, WorkerMessage,
};

use crate::harness::{make_gpu_probe, sample_job_request};

fn h100_with_driver(driver_version: &str, count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: driver_version.to_owned(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".to_owned(),
        count,
    }
}

fn connect_gpu_worker(
    addr: std::net::SocketAddr,
    identity: &str,
    listen_addr: &str,
    slots: Vec<GpuSlotClass>,
    corr: u64,
) -> (TcpStream, WorkerId) {
    let mut stream = TcpStream::connect(addr).expect("connect worker");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let gpu_count = slots
        .iter()
        .fold(0u16, |acc, s| acc.saturating_add(s.count));
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: listen_addr.to_owned(),
        tunnel_addr: String::new(),
        probe: make_gpu_probe(gpu_count, slots),
    });
    let frame = join
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode JoinRequest");
    stream.write_all(&frame).expect("send JoinRequest");

    let mut magic = [0u8; 4];
    stream
        .read_exact(&mut magic)
        .expect("read JoinResponse magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_hdr, msg) = read_worker_frame_after_magic(&mut stream, magic).expect("read JoinResponse");
    let worker_id = match msg {
        WorkerMessage::JoinResponse(r) => r.worker_id,
        other => panic!("expected JoinResponse, got {other:?}"),
    };
    (stream, worker_id)
}

fn read_spawn_item(stream: &mut TcpStream) -> SpawnItem {
    let mut magic = [0u8; 4];
    stream
        .read_exact(&mut magic)
        .expect("read SpawnBatch magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_hdr, msg) = read_worker_frame_after_magic(stream, magic).expect("read SpawnBatch");
    match msg {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1, "expected 1 item in SpawnBatch");
            batch.items.into_iter().next().unwrap()
        }
        other => panic!("expected SpawnBatch, got {other:?}"),
    }
}

fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker message");
    stream.write_all(&frame).expect("send worker message");
}

#[test]
fn gpu_snapshot_captures_exact_class_and_enforces_default_off_cross_driver_resume() {
    let mut server = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let addr = server.local_addr();

    let driver_old = h100_with_driver("580.105.08", 2);
    let driver_new = h100_with_driver("590.12.01", 2);

    // Start with only worker 1 (driver 580.105.08) so the initial GPU job runs on it.
    let (mut w1, wid1) = connect_gpu_worker(
        addr,
        "gpu-w1-old-drv",
        "10.0.2.1:9100",
        vec![driver_old.clone()],
        1,
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.worker_table_len() < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut client = LogClient::connect(addr, Duration::from_secs(5)).expect("connect log client");
    let mut cold_req = sample_job_request();
    cold_req.request_id = [0x11; 16];
    cold_req.job_id = JobId::ZERO;
    cold_req.spec_digest = [0xA1; 32];
    cold_req.gpu_count = 1;
    cold_req.gpu_kind = GpuKind::parse("h100").expect("h100 kind");

    let created = client
        .append_create(Some(LeaderTerm(1)), cold_req, 1_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let item1 = read_spawn_item(&mut w1);
    assert_eq!(item1.job_id, created.job_id);

    send_worker_msg(
        &mut w1,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    send_worker_msg(
        &mut w1,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            epoch: item1.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/gpu-w1.sock".to_owned(),
            },
        }),
        3,
    );

    let ready_st = client
        .wait_ready(created.job_id, 3_000)
        .expect("wait_ready rpc");
    assert!(ready_st.ready, "initial GPU job should become ready");
    assert_eq!(ready_st.placement.unwrap().worker_id, wid1);

    // Snapshot the ready GPU job; the log automatically associates the job's exact GpuClass
    // with the committed snapshot manifest.
    let snap_manifest = [0x55; 32];
    client
        .record_manifest_owner(created.job_id, snap_manifest, 0)
        .expect("record_manifest_owner rpc")
        .expect("record_manifest_owner committed");
    let captured = client
        .query_snapshot_gpu_class(snap_manifest)
        .expect("query_snapshot_gpu_class rpc");
    assert_eq!(
        captured,
        Some(driver_old.class.clone()),
        "snapshot must capture exact GpuClass (including driver_version)"
    );

    // Connect worker 2 with the same GPU model (H100) but a different driver version (590.12.01),
    // and disconnect worker 1 so only the mismatched-driver worker is available.
    let (mut w2, wid2) =
        connect_gpu_worker(addr, "gpu-w2-new-drv", "10.0.2.2:9100", vec![driver_new], 4);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.worker_table_len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(w1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.worker_table_len() > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    // 1. Default-off cross-driver restore: must NOT place onto worker 2 (driver mismatch).
    let mut strict_restore = sample_job_request();
    strict_restore.request_id = [0x22; 16];
    strict_restore.job_id = JobId::ZERO;
    strict_restore.manifest_digest = snap_manifest;
    strict_restore.gpu_count = 1;
    strict_restore.gpu_kind = GpuKind::parse("h100").expect("h100 kind");
    assert!(!strict_restore.flags.allow_gpu_cross_driver_resume());

    let strict_job = client
        .append_create(Some(LeaderTerm(1)), strict_restore, 2_000)
        .expect("append strict restore")
        .expect("commit strict restore");
    std::thread::sleep(Duration::from_millis(250));
    let strict_status = client
        .query_job(strict_job.job_id)
        .expect("query strict job");
    assert_eq!(
        strict_status.state,
        JobState::Pending,
        "default-off cross-driver GPU snapshot restore must remain Pending when only mismatched driver exists"
    );
    assert!(strict_status.placement.is_none());

    // 2. Explicit opt-in cross-driver restore: DOES place onto worker 2.
    let mut opt_in_restore = strict_restore;
    opt_in_restore.request_id = [0x33; 16];
    opt_in_restore.flags = CreateFlags::new(
        CreateMode::Create,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    )
    .with_allow_gpu_cross_driver_resume(true);

    let opt_in_job = client
        .append_create(Some(LeaderTerm(1)), opt_in_restore, 3_000)
        .expect("append opt-in restore")
        .expect("commit opt-in restore");
    let item2 = read_spawn_item(&mut w2);
    assert_eq!(item2.job_id, opt_in_job.job_id);
    let opt_in_status = client
        .query_job(opt_in_job.job_id)
        .expect("query opt-in job");
    assert_eq!(
        opt_in_status.placement.map(|p| p.worker_id),
        Some(wid2),
        "opt-in cross-driver GPU snapshot restore must place on mismatched-driver worker"
    );

    drop(w2);
    server.shutdown();
}

#[test]
fn gpu_hardware_mismatch_minus_17_retries_other_worker_then_reports_error() {
    let mut server = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let addr = server.local_addr();

    let slot = h100_with_driver("580.105.08", 2);
    let (mut w1, wid1) = connect_gpu_worker(
        addr,
        "gpu-mismatch-w1",
        "10.0.3.1:9100",
        vec![slot.clone()],
        10,
    );
    let (mut w2, wid2) =
        connect_gpu_worker(addr, "gpu-mismatch-w2", "10.0.3.2:9100", vec![slot], 11);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.worker_table_len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut client = LogClient::connect(addr, Duration::from_secs(5)).expect("connect log client");
    let mut req = sample_job_request();
    req.request_id = [0x44; 16];
    req.job_id = JobId::ZERO;
    req.manifest_digest = [0x66; 32];
    req.gpu_count = 1;
    req.gpu_kind = GpuKind::parse("h100").expect("h100 kind");

    let created = client
        .append_create(Some(LeaderTerm(1)), req, 1_000)
        .expect("append_create")
        .expect("commit");

    // Wait for first placement and identify which worker received it.
    let deadline = Instant::now() + Duration::from_secs(3);
    let first_worker = loop {
        let q = client.query_job(created.job_id).expect("query_job");
        if let Some(p) = q.placement {
            break p.worker_id;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for first placement"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    let (first_stream, second_stream, second_wid) = if first_worker == wid1 {
        (&mut w1, &mut w2, wid2)
    } else {
        (&mut w2, &mut w1, wid1)
    };

    let item1 = read_spawn_item(first_stream);
    assert_eq!(item1.job_id, created.job_id);
    send_worker_msg(
        first_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            decision: AdmitDecision::Admitted,
        }),
        12,
    );
    // First worker fails with warden -17 (GPU_HARDWARE_MISMATCH).
    send_worker_msg(
        first_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item1.request_id,
            job_id: item1.job_id,
            attempt: item1.attempt,
            epoch: item1.epoch,
            outcome: ReadyOutcome::Failed {
                code: -17,
                message: "gpu_hardware_mismatch: driver mismatch on w1".to_owned(),
            },
        }),
        13,
    );

    // Scheduler must exclude the first worker and immediately retry on the second worker.
    let item2 = read_spawn_item(second_stream);
    assert_eq!(item2.job_id, created.job_id);
    let q_retry = client.query_job(created.job_id).expect("query_job retry");
    assert_eq!(
        q_retry.placement.map(|p| p.worker_id),
        Some(second_wid),
        "scheduler must retry on the other worker after -17 GPU_HARDWARE_MISMATCH"
    );

    // Second worker also fails with -17; no other worker remains, so scheduler reports -17 to log.
    send_worker_msg(
        second_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            decision: AdmitDecision::Admitted,
        }),
        14,
    );
    send_worker_msg(
        second_stream,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            epoch: item2.epoch,
            outcome: ReadyOutcome::Failed {
                code: -17,
                message: "gpu_hardware_mismatch: device mismatch on w2".to_owned(),
            },
        }),
        15,
    );

    let ready_st = client
        .wait_ready(created.job_id, 3_000)
        .expect("wait_ready after all workers mismatched");
    assert!(!ready_st.ready);
    assert_eq!(ready_st.failed_code, -17);
    assert!(
        ready_st.failed_message.contains("gpu_hardware_mismatch"),
        "expected gpu_hardware_mismatch message, got {:?}",
        ready_st.failed_message
    );

    drop(w1);
    drop(w2);
    server.shutdown();
}
