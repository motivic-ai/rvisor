use std::fs;
use std::time::Duration;

use rvisor_blob::{BlobClass, BlobId, BlobStore, BlobTag, ColdBootSpec, HashAlgorithm};
use rvisor_image::{BuildIndex, ImageBuildReceipt, ImageReader};
use rvisor_protocol::{
    Attempt, DrainRequest, ExitReason, JobId, JobLimits, JobRuntime, LeaderTerm, LeaseTerm,
    PlacementEpoch, ReadyOutcome, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus,
    SpawnItem, SpawnMode, SpawnSource, TerminateRequest, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    Stack, ack_exit, make_image_build_item, now_unix_ms, put_run_free_build_spec,
    put_slow_copy_build_spec, read_exit_report, read_frame, send_frame, spawn_and_wait_ready,
    wait_until,
};

#[test]
fn run_free_build_succeeds_with_receipt_in_shared_store() {
    let mut stack = Stack::new("imgbuild-ok");
    let spec_id = put_run_free_build_spec(&stack.store, stack.tmp.path(), "ok");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn, 1, 10, &item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_ne!(
        report.result,
        BlobId::ZERO,
        "successful image build must carry receipt BlobId"
    );

    // Receipt, final image, and build index must all live in the shared store.
    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image)
        .expect("load final image from shared store");
    let ino = reader
        .resolve_path("/app/hello.txt")
        .expect("resolve path")
        .expect("/app/hello.txt present");
    assert_eq!(
        reader.read_file(&stack.store, ino).expect("read file"),
        b"hello-from-image-build"
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index)
        .expect("load BuildIndex from shared store");

    ack_exit(&mut conn, corr, report.record);
    send_frame(
        &mut conn,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: 5_000,
        }),
        11,
    );
    let (_, drain) = read_frame(&mut conn);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse, got {drain:?}"
    );
}

#[test]
fn missing_or_non_build_spec_exits_failed_with_zero_result() {
    let mut stack = Stack::new("imgbuild-bad-spec");
    // Store a ColdBootSpec (valid index blob, wrong kind for an image build).
    let (img_blob, _) = stack.store.put_data(b"not-an-image").expect("put data");
    let (cold_spec_id, _) = stack
        .store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_blob,
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("put cold boot spec");
    let missing_spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xCD; 32],
    );

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    for (seq, spec) in [(1, missing_spec_id), (2, cold_spec_id)] {
        let item = make_image_build_item(seq, spec);
        let outcome = spawn_and_wait_ready(&mut conn, 1, 20 + seq, &item);
        assert!(
            matches!(outcome, ReadyOutcome::Ready { .. }),
            "seq={seq}: {outcome:?}"
        );
        let (corr, report) = read_exit_report(&mut conn, item.job_id);
        assert_eq!(
            report.record.reason,
            ExitReason::Failed,
            "seq={seq} must exit Failed"
        );
        assert_eq!(
            report.result,
            BlobId::ZERO,
            "seq={seq} failed build must carry BlobId::ZERO"
        );
        ack_exit(&mut conn, corr, report.record);
    }
}

#[test]
fn terminate_mid_build_yields_killed_with_zero_result_and_supervisor_exits() {
    let mut stack = Stack::new("imgbuild-term");
    let spec_id = put_slow_copy_build_spec(&stack.store, stack.tmp.path(), 600);

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn, 1, 30, &item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    // Snapshots are refused for image builds while running.
    send_frame(
        &mut conn,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: item.job_id,
            epoch: item.epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FILESYSTEM,
        }),
        31,
    );
    let (_, snap_reply) = read_frame(&mut conn);
    assert!(
        matches!(
            snap_reply,
            WorkerMessage::SnapshotResponse(ref r) if r.status == SnapshotStatus::Failed
        ),
        "expected Failed SnapshotResponse for image build, got {snap_reply:?}"
    );

    // Terminate immediately while the build is still executing COPY steps.
    send_frame(
        &mut conn,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: item.job_id,
            epoch: item.epoch,
            grace_ms: 50,
        }),
        32,
    );
    let (_, term_reply) = read_frame(&mut conn);
    assert!(
        matches!(
            term_reply,
            WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered
        ),
        "expected Delivered TerminateResponse, got {term_reply:?}"
    );

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Killed);
    assert_eq!(report.result, BlobId::ZERO);
    ack_exit(&mut conn, corr, report.record);

    // Supervisor socket must be gone once the build exits.
    let gone = wait_until(Duration::from_secs(3), || {
        let has_sock = fs::read_dir(stack.journal_dir())
            .ok()?
            .flatten()
            .any(|e| e.path().extension().is_some_and(|ext| ext == "sock"));
        (!has_sock).then_some(())
    });
    assert!(gone.is_some(), "supervisor socket must be cleaned up");
}

#[test]
fn sandbox_job_exit_report_carries_zero_result() {
    let mut stack = Stack::with_fake_warden("imgbuild-sandbox-zero");
    let (img_blob, _) = stack.store.put_data(b"dummy-img").expect("put data");
    let (spec_id, _) = stack
        .store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_blob,
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("put cold boot spec");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x55; 16],
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: spec_id },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 64,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 1,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let outcome = spawn_and_wait_ready(&mut conn, 1, 50, &item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    let (corr, report) = read_exit_report(&mut conn, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_eq!(
        report.result,
        BlobId::ZERO,
        "sandbox job exit report must carry BlobId::ZERO"
    );
    ack_exit(&mut conn, corr, report.record);
}
