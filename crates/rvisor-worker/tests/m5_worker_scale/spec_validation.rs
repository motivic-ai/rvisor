use std::fs;
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, IndexEnvelope, IndexKind, LocalDirStore, MemoryStore};
use rvisor_protocol::{
    AdmitDecision, BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, JoinResponse, LeaderTerm,
    LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, RefusalReason, ShardWatermark,
    SpawnBatch, SpawnSource, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{BlobSpecValidator, IMAGE_BUILD_SPEC_MAGIC};

use crate::harness::{
    TempDir, accept_with_timeout, make_in_process_worker_config, make_item, read_frame_raw,
    write_m5_warden_launcher, write_msg_ver,
};

fn make_rvbs_envelope(image_id: BlobId) -> IndexEnvelope {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
    payload.extend_from_slice(&1u16.to_le_bytes()); // version
    payload.extend_from_slice(&[0u8; 14]);
    IndexEnvelope::new(IndexKind::Spec, vec![image_id], payload)
}

#[test]
fn spec_validator_refuses_image_build_spec_before_warden_spawn_and_admits_sandbox() {
    let tmp = TempDir::new("rvisor-m5-spec-guard");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_m5_warden_launcher(&tmp.0, "standard");

    let image_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x44; 32],
    );
    let rvbs_env = make_rvbs_envelope(image_id);
    let cold_spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/sh".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };

    // Part A: Explicit BlobSpecValidator backed by MemoryStore holding an RVBS spec
    //         and a valid ColdBootSpec.
    let mem_store = Arc::new(MemoryStore::new());
    let (rvbs_id, _) = mem_store.put_index(&rvbs_env).expect("put RVBS spec");
    let (cold_id, _) = mem_store
        .put_cold_boot_spec(&cold_spec)
        .expect("put ColdBootSpec");

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let cfg = make_in_process_worker_config(cp_addr, &blob_dir, &journal_dir, &warden_bin)
        .with_spec_validator(Arc::new(BlobSpecValidator::new(
            Arc::clone(&mem_store) as Arc<dyn BlobStore>
        )));
    let worker_thread = thread::spawn(move || rvisor_worker::worker::run(cfg));

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, msg) = read_frame_raw(&mut conn).unwrap();
    let probe = match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 901,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x91; 32],
            telemetry_interval_ms: 60,
        }),
        hdr.correlation_id,
    );

    // Push a single SpawnBatch with an ImageBuildSpec item (high seq 99) + valid sandbox item (seq 1).
    let mut rvbs_item = make_item(0xA1, 1, 99, 500, 256);
    rvbs_item.source = SpawnSource::ColdBoot { spec: rvbs_id };
    let mut valid_item = make_item(0xA2, 1, 1, 200, 64);
    valid_item.source = SpawnSource::ColdBoot { spec: cold_id };

    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![rvbs_item, valid_item],
        }),
        800,
    );

    let mut rvbs_refused = false;
    let mut sandbox_admitted = false;
    let mut sandbox_ready = false;
    let mut telemetry_checked = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(rvbs_refused && sandbox_admitted && sandbox_ready && telemetry_checked)
    {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        match m {
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 99) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(RefusalReason::InvalidSpec),
                    "RVBS spec item must be refused with InvalidSpec"
                );
                rvbs_refused = true;
            }
            WorkerMessage::SpawnAdmitReply(r) if r.job_id == JobId::new(1, 1) => {
                assert_eq!(r.decision, AdmitDecision::Admitted);
                sandbox_admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 1) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
                sandbox_ready = true;
            }
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == JobId::new(1, 99) => {
                panic!("refused RVBS item must NEVER emit SpawnReadyEvent: {ev:?}");
            }
            WorkerMessage::TelemetryBatch(tb) if sandbox_ready && tb.active_jobs == 1 => {
                assert_eq!(tb.free_cpu_millis, probe.total_cpu_millis - 200);
                assert_eq!(tb.free_memory_mib, probe.total_memory_mib - 64);
                assert_eq!(
                    tb.watermarks,
                    vec![ShardWatermark {
                        shard_id: 1,
                        last_applied_sequence: 1,
                    }],
                    "refused RVBS item (seq 99) must NOT advance shard watermark"
                );
                telemetry_checked = true;
            }
            _ => {}
        }
    }
    assert!(rvbs_refused, "expected InvalidSpec refusal for RVBS item");
    assert!(sandbox_admitted, "expected valid sandbox to be admitted");
    assert!(sandbox_ready, "expected valid sandbox to become ready");
    assert!(
        telemetry_checked,
        "expected telemetry confirming zero capacity leak and clean watermark"
    );

    // Zero warden process was ever spawned for the refused RVBS item.
    assert!(
        !blob_dir.join("job-1-99.pid").exists(),
        "RVBS item must NOT spawn a warden process"
    );
    assert!(
        blob_dir.join("job-1-1.pid").is_file(),
        "valid sandbox item must spawn its warden process"
    );

    // Cleanly terminate the valid sandbox and shut down the in-process worker.
    write_msg_ver(
        &mut conn,
        PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: JobId::new(1, 1),
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        801,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::ExitReport(rep) = m
            && rep.record.job_id == JobId::new(1, 1)
        {
            write_msg_ver(
                &mut conn,
                PROTOCOL_VERSION,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                802,
            );
            break;
        }
    }
    drop(conn);
    worker_thread
        .join()
        .expect("worker thread panicked")
        .expect("in-process worker should exit cleanly on control-plane EOF");

    // Part B: Default `--blob-dir` fail-closed guard (spec_validator == None) also
    //         refuses an RVBS spec stored on disk in `blob_dir`.
    let blob_dir_default = tmp.0.join("blobs-default");
    let journal_dir_default = tmp.0.join("journal-default");
    fs::create_dir_all(&blob_dir_default).unwrap();
    fs::create_dir_all(&journal_dir_default).unwrap();
    let local_store = LocalDirStore::open(&blob_dir_default).expect("open local store");
    let (disk_rvbs_id, _) = local_store
        .put_index(&rvbs_env)
        .expect("write RVBS spec into blob_dir");

    let cfg_default = make_in_process_worker_config(
        cp_addr,
        &blob_dir_default,
        &journal_dir_default,
        &warden_bin,
    );
    let worker_default = thread::spawn(move || rvisor_worker::worker::run(cfg_default));

    let mut conn_d = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr_d, _) = read_frame_raw(&mut conn_d).unwrap();
    write_msg_ver(
        &mut conn_d,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 902,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x92; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr_d.correlation_id,
    );
    let mut disk_rvbs_item = make_item(0xA3, 2, 7, 100, 64);
    disk_rvbs_item.source = SpawnSource::ColdBoot { spec: disk_rvbs_id };
    write_msg_ver(
        &mut conn_d,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![disk_rvbs_item],
        }),
        810,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn_d).unwrap();
        if let WorkerMessage::SpawnAdmitReply(r) = m {
            assert_eq!(r.job_id, JobId::new(2, 7));
            assert_eq!(
                r.decision,
                AdmitDecision::Refused(RefusalReason::InvalidSpec)
            );
            break;
        }
    }
    assert!(!blob_dir_default.join("job-2-7.pid").exists());
    drop(conn_d);
    worker_default
        .join()
        .expect("default worker thread panicked")
        .expect("default worker exit ok");
}
