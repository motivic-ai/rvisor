use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use rvisor_blob::BlobId;
use rvisor_image::{BuildIndex, ImageBuildReceipt, ImageReader};
use rvisor_protocol::{
    Attempt, CancelRequest, CancelStatus, DrainRequest, ExitReason, ExitRecord, JobId, JobLimits,
    JobRuntime, LeaderTerm, LeaseTerm, PlacementEpoch, RECORD_VERSION, ReadyOutcome, WorkerMessage,
};
use rvisor_warden_control::ExitJournal;
use rvisor_worker::journal::{ActiveSandboxRecord, JournalData, JournalStore};

use crate::harness::{
    Stack, ack_exit, make_image_build_item, now_unix_ms, put_run_free_build_spec,
    put_slow_copy_build_spec, read_exit_report, read_frame, send_frame, spawn_and_wait_ready,
    wait_until,
};

#[test]
fn worker_crash_before_exit_ack_preserves_result_after_restart() {
    let mut stack = Stack::new("imgbuild-crash-ack");
    let spec_id = put_run_free_build_spec(&stack.store, stack.tmp.path(), "crash");

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 40, &item);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }), "{outcome:?}");

    // Receive ExitReport but do NOT send ExitAck; SIGKILL the worker immediately.
    let (_, first_report) = read_exit_report(&mut conn1, item.job_id);
    assert_eq!(first_report.record.reason, ExitReason::Exited);
    assert_eq!(first_report.record.exit_code, 0);
    assert_ne!(first_report.result, BlobId::ZERO);

    stack.crash_worker();
    drop(conn1);

    // Restart the worker against the same journal and blob directories.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);

    let (corr2, second_report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(second_report.record, first_report.record);
    assert_eq!(
        second_report.result, first_report.result,
        "restarted worker must replay the exact same receipt BlobId"
    );

    // Receipt is still readable in the shared store.
    let _ = ImageBuildReceipt::load(&stack.store, &second_report.result)
        .expect("load receipt after restart");

    ack_exit(&mut conn2, corr2, second_report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        41,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected empty DrainResponse after ack, got {drain:?}"
    );
}

#[test]
fn recovered_build_exit_without_result_file_downgrades_to_failed() {
    let mut stack = Stack::new("imgbuild-missing-res");
    let job_id = JobId::new(1, 77);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    let journal_dir = stack.journal_dir();
    fs::create_dir_all(&journal_dir).expect("mkdir journal dir");
    let exit_journal_path = journal_dir.join("s-1-4d-1-1.exit");
    let control_socket_path = journal_dir.join("s-1-4d-1-1.sock");

    // Persist an active image build in worker-journal.bin and a matching Exited(0)
    // exit journal on disk, intentionally omitting `<job_dir>/result`.
    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        attempt,
        epoch,
        worker_id: 1,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    ExitJournal::write_atomic(&exit_journal_path, &exit_rec).expect("write exit journal");
    JournalStore::open(journal_dir)
        .expect("open worker journal")
        .save(&JournalData {
            highest_leader_term: LeaderTerm(1),
            tombstones: Vec::new(),
            active_jobs: vec![ActiveSandboxRecord {
                job_id,
                request_id: [0x77; 16],
                attempt,
                epoch,
                worker_id: 1,
                limits: JobLimits {
                    cpu_millis: 500,
                    memory_mib: 128,
                },
                deadline_unix_ms: now_unix_ms() + 60_000,
                control_socket_path,
                exit_journal_path,
                runtime: JobRuntime::Bare,
                is_image_build: true,
                process_pid: 0,
                process_start_ticks: 0,
            }],
            completed_requests: Vec::new(),
            exit_outbox: Vec::new(),
        })
        .expect("save worker journal");

    stack.start_worker();
    let mut conn = stack.join(1, 30_000, 2_000);

    let (corr, report) = read_exit_report(&mut conn, job_id);
    assert_eq!(
        report.record.reason,
        ExitReason::Failed,
        "successful image build exit without readable result must be reported as Failed"
    );
    assert_eq!(report.result, BlobId::ZERO);
    ack_exit(&mut conn, corr, report.record);
}

#[test]
fn worker_restart_mid_build_reattaches_and_reports_receipt() {
    let mut stack = Stack::new("imgbuild-reattach");
    let steps = 400;
    let spec_id = put_slow_copy_build_spec(&stack.store, stack.tmp.path(), steps);

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 60, &item);
    let control_endpoint = match outcome {
        ReadyOutcome::Ready { control_endpoint } => control_endpoint,
        other => panic!("expected Ready, got {other:?}"),
    };
    let sock_path = PathBuf::from(&control_endpoint);
    let exit_journal_path = sock_path.with_extension("exit");

    // SIGKILL the tracked worker process while the image-build supervisor is still running.
    stack.crash_worker();
    drop(conn1);
    assert!(
        sock_path.exists() && !exit_journal_path.exists(),
        "image-build supervisor must still be running when worker is killed"
    );

    // Restart a new worker on the same state directory and verify it re-attaches while running.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);
    conn2
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    send_frame(
        &mut conn2,
        &WorkerMessage::CancelRequest(CancelRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(2),
            request_id: item.request_id,
            attempt: item.attempt,
            deadline_unix_ms: item.deadline_unix_ms,
        }),
        61,
    );
    let (_, cancel_reply) = read_frame(&mut conn2);
    assert!(
        matches!(
            cancel_reply,
            WorkerMessage::CancelResponse(ref r) if r.status == CancelStatus::Running
        ),
        "restarted worker must re-attach while build is still running, got {cancel_reply:?}"
    );

    let (corr2, report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_ne!(
        report.result,
        BlobId::ZERO,
        "re-attached image build must report its receipt BlobId"
    );

    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image).expect("load final image");
    assert!(
        reader
            .resolve_path("/out/f0000.bin")
            .expect("resolve first output")
            .is_some()
    );
    let last_path = format!("/out/f{:04}.bin", steps - 1);
    assert!(
        reader
            .resolve_path(&last_path)
            .expect("resolve last output")
            .is_some()
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index).expect("load BuildIndex");

    ack_exit(&mut conn2, corr2, report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        62,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse after ack, got {drain:?}"
    );
}

#[test]
fn worker_restart_after_build_exits_recovers_result_from_job_dir() {
    let mut stack = Stack::new("imgbuild-recover-res");
    let steps = 200;
    let spec_id = put_slow_copy_build_spec(&stack.store, stack.tmp.path(), steps);

    stack.start_worker();
    let mut conn1 = stack.join(1, 30_000, 2_000);

    let item = make_image_build_item(1, spec_id);
    let outcome = spawn_and_wait_ready(&mut conn1, 1, 70, &item);
    let control_endpoint = match outcome {
        ReadyOutcome::Ready { control_endpoint } => control_endpoint,
        other => panic!("expected Ready, got {other:?}"),
    };
    let sock_path = PathBuf::from(&control_endpoint);
    let exit_journal_path = sock_path.with_extension("exit");
    let job_dir = exit_journal_path.with_extension("d");
    let result_file = job_dir.join("result");

    // SIGKILL the tracked worker while the build is still running so worker-journal.bin
    // still holds the job as active with an empty exit outbox.
    stack.crash_worker();
    drop(conn1);

    // Wait for the surviving image-build supervisor to finish and write `<job_dir>/result`
    // and the exit journal while no worker is running.
    let finished = wait_until(Duration::from_secs(30), || {
        (exit_journal_path.exists() && !sock_path.exists()).then_some(())
    });
    assert!(
        finished.is_some(),
        "image-build supervisor did not finish while worker was down"
    );
    assert!(
        result_file.exists(),
        "<job_dir>/result must exist before worker recovery"
    );
    let result_bytes: [u8; BlobId::WIRE_LEN] = fs::read(&result_file)
        .expect("read <job_dir>/result")
        .try_into()
        .expect("result file length");
    let expected_receipt = BlobId::from_bytes(result_bytes);
    assert_ne!(expected_receipt, BlobId::ZERO);

    let loaded = JournalStore::open(stack.journal_dir())
        .expect("open worker journal")
        .load()
        .expect("load worker journal");
    assert_eq!(
        loaded.active_jobs.len(),
        1,
        "worker journal must still record the build as active before restart"
    );
    assert_eq!(loaded.active_jobs[0].job_id, item.job_id);
    assert!(loaded.active_jobs[0].is_image_build);
    assert!(
        loaded.exit_outbox.is_empty(),
        "worker journal must not yet contain the recovered exit"
    );

    // Restart the worker: it must recover Exited(0) together with `<job_dir>/result`.
    stack.start_worker();
    let mut conn2 = stack.join(2, 30_000, 2_000);

    let (corr2, report) = read_exit_report(&mut conn2, item.job_id);
    assert_eq!(report.record.reason, ExitReason::Exited);
    assert_eq!(report.record.exit_code, 0);
    assert_eq!(
        report.result, expected_receipt,
        "recovered exit report must carry the receipt BlobId from <job_dir>/result"
    );

    let receipt = ImageBuildReceipt::load(&stack.store, &report.result)
        .expect("load recovered ImageBuildReceipt from shared store");
    let reader = ImageReader::load(&stack.store, &receipt.image).expect("load final image");
    assert!(
        reader
            .resolve_path("/out/f0000.bin")
            .expect("resolve output file")
            .is_some()
    );
    let _ = BuildIndex::load(&stack.store, &receipt.build_index).expect("load BuildIndex");

    assert!(
        !exit_journal_path.exists(),
        "exit journal must be cleaned up after worker recovery persists it"
    );
    assert!(
        !job_dir.exists(),
        "job directory must be cleaned up after worker recovery persists it"
    );

    ack_exit(&mut conn2, corr2, report.record);
    send_frame(
        &mut conn2,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(2),
            deadline_ms: 5_000,
        }),
        71,
    );
    let (_, drain) = read_frame(&mut conn2);
    assert!(
        matches!(
            drain,
            WorkerMessage::DrainResponse(r)
                if r.accepted && r.active_jobs == 0 && r.pending_exits == 0
        ),
        "expected clean DrainResponse after ack, got {drain:?}"
    );
}
