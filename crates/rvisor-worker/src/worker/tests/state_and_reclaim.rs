use super::*;

#[test]
fn terminate_tombstones_bounded_fifo_eviction() {
    let mut state = test_worker_state(30_000, 2_000);
    let overflow = 64usize;
    let total = MAX_TERMINATE_TOMBSTONES + overflow;

    for i in 0..total {
        let job_id = JobId::new(1, i as u64 + 1);
        let epoch = PlacementEpoch(1);
        state.record_terminate_tombstone(job_id, epoch);
        // Duplicate insert must not grow the queue or evict other entries.
        state.record_terminate_tombstone(job_id, epoch);
        assert!(state.terminate_tombstones.len() <= MAX_TERMINATE_TOMBSTONES);
        assert_eq!(
            state.terminate_tombstones.len(),
            state.terminate_tombstone_order.len()
        );
    }

    assert_eq!(state.terminate_tombstones.len(), MAX_TERMINATE_TOMBSTONES);
    assert_eq!(
        state.terminate_tombstone_order.len(),
        MAX_TERMINATE_TOMBSTONES
    );

    // Oldest `overflow` entries were evicted in FIFO order.
    for i in 0..overflow {
        assert!(
            !state
                .terminate_tombstones
                .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
        );
    }
    // Newest `MAX_TERMINATE_TOMBSTONES` entries remain present.
    for i in overflow..total {
        assert!(
            state
                .terminate_tombstones
                .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
        );
    }
}

#[test]
fn exec_replay_full_returns_busy_without_evicting_and_admits_after_expiry() {
    use rvisor_protocol::{
        EXEC_REQUEST_WINDOW_MS, JobLimits, JobRuntime, RuntimeExec, RuntimeExecResult,
        WorkerExecRequest,
    };
    let tmp = TestTempDir::new("rvisor-unit-exec-replay");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    *shared.exec_replay.lock().unwrap() =
        ExecReplayCache::with_capacity_and_window(2, EXEC_REQUEST_WINDOW_MS);

    let make_req_for = |job_id: JobId, id: u8, issued: u64| WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch: PlacementEpoch(1),
        request_id: [id; 16],
        issued_unix_ms: issued,
        exec: RuntimeExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 1000,
        },
        auth: [0; 32],
    };
    let t0 = 1_700_000_000_000u64;

    // Missing or unready sandboxes must fail placement lookup without consuming a replay entry.
    assert!(matches!(
        exec::run_at(&shared, make_req_for(JobId::new(0, 99), 9, t0), true, t0),
        RuntimeExecResult::Failed { code: -3, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

    let add_sandbox = |job_id: JobId, ready: bool| {
        let control = Arc::new(SandboxControl::new());
        if ready {
            control.mark_ready();
        }
        shared.state.lock().unwrap().sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0; 16],
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: u64::MAX,
                    control_socket_path: tmp.0.join(format!("no-{}.sock", job_id.sequence)),
                    exit_journal_path: tmp.0.join(format!("exit-{}.bin", job_id.sequence)),
                    runtime: JobRuntime::Warden,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control,
                console: None,
                tenant_id: 1,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
                vivid_cpu_tag: None,
            },
        );
    };
    add_sandbox(JobId::new(0, 2), false);
    assert!(matches!(
        exec::run_at(&shared, make_req_for(JobId::new(0, 2), 9, t0), true, t0),
        RuntimeExecResult::Failed { code: -3, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

    // Out-of-window fails with -74 before placement lookup.
    assert!(matches!(
        exec::run_at(
            &shared,
            make_req_for(JobId::new(0, 99), 9, t0 + EXEC_REQUEST_WINDOW_MS + 1),
            true,
            t0,
        ),
        RuntimeExecResult::Failed { code: -74, ref message }
            if message.contains("time window")
    ));

    let ready_job = JobId::new(0, 1);
    add_sandbox(ready_job, true);
    let make_req = |id: u8, issued: u64| make_req_for(ready_job, id, issued);

    // Admitted into the replay cache (reaches warden connect, which fails with -5 on missing sock).
    assert!(matches!(
        exec::run_at(&shared, make_req(1, t0), true, t0),
        RuntimeExecResult::Failed { code: -5, .. }
    ));
    assert!(matches!(
        exec::run_at(&shared, make_req(2, t0), true, t0),
        RuntimeExecResult::Failed { code: -5, .. }
    ));
    // Cache is full of live entries -> refuses with -16 (busy) without evicting id 1 or 2.
    assert!(matches!(
        exec::run_at(&shared, make_req(3, t0), true, t0),
        RuntimeExecResult::Failed { code: -16, .. }
    ));
    // Live entries 1 and 2 are still present (duplicate -> -74, not -16).
    assert!(matches!(
        exec::run_at(&shared, make_req(1, t0), true, t0),
        RuntimeExecResult::Failed { code: -74, ref message }
            if message.contains("duplicate")
    ));
    // At exact expiry boundary (t0 + window), entries are still live -> still busy (-16).
    let at_edge = t0 + EXEC_REQUEST_WINDOW_MS;
    assert!(matches!(
        exec::run_at(&shared, make_req(3, at_edge), true, at_edge),
        RuntimeExecResult::Failed { code: -16, .. }
    ));
    // One millisecond past expiry, entries 1 and 2 age out and id 3 is admitted.
    let after = at_edge + 1;
    assert!(matches!(
        exec::run_at(&shared, make_req(3, after), true, after),
        RuntimeExecResult::Failed { code: -5, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 1);
}

#[test]
fn resolve_exit_result_enforces_build_receipt_invariants() {
    let tmp = TestTempDir::new("resolve-exit-result");
    let exit_journal = tmp.0.join("j-1-1-1.exit");
    let job_dir = bare::job_dir(&exit_journal);
    let receipt = BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x42; 32],
    );
    let base_record = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: 100,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Successful image build with no result file downgrades to Failed + ZERO.
    let mut rec = base_record;
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Failed);
    assert_eq!(rec.exit_code, -1);

    // Successful image build with valid result file returns receipt id.
    bare::write_result_atomic(&job_dir, receipt).unwrap();
    let mut rec = base_record;
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, receipt);
    assert_eq!(rec.reason, ExitReason::Exited);
    assert_eq!(rec.exit_code, 0);

    // Non-build Exited job always returns ZERO even if a result file or stop_manifest is present.
    let mut rec = base_record;
    let resolved = resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt));
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Exited);

    // Non-build Moved job with committed stop manifest carries it; without one returns ZERO.
    let mut rec = ExitRecord {
        reason: ExitReason::Moved,
        ..base_record
    };
    assert_eq!(
        resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt)),
        receipt
    );
    assert_eq!(
        resolve_exit_result(false, &mut rec, &exit_journal, None),
        BlobId::ZERO
    );

    // Failed / non-zero image build returns ZERO without altering reason.
    let mut rec = ExitRecord {
        reason: ExitReason::Killed,
        exit_code: -1,
        ..base_record
    };
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn drain_for_reclaim_uncommitted_snapshot_terminates_as_killed() {
    struct ShutdownDuringSnapshotBackend {
        manifest: BlobId,
        on_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl SnapshotBackend for ShutdownDuringSnapshotBackend {
        fn execute_snapshot(
            &self,
            task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            if let Some(cb) = self.on_snapshot.lock().unwrap().take() {
                cb();
            }
            Ok(crate::exposure::SnapshotExecution {
                manifest: self.manifest,
                captured_parts: task.parts,
                uploaded_bytes: 4096,
                cleared_dirty_bytes: 0,
                elapsed: Duration::from_millis(5),
                message: String::new(),
            })
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-reclaim-uncommitted");
    let manifest = BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x5A; 32],
    );
    let backend = Arc::new(ShutdownDuringSnapshotBackend {
        manifest,
        on_snapshot: Mutex::new(None),
    });
    let exposure_cfg =
        ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(100 * 1024 * 1024));
    let shared = Arc::new(
        WorkerShared::new_standalone(
            7,
            tmp.0.join("blobs"),
            tmp.0.join("journal"),
            exposure_cfg,
            Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
        )
        .expect("create standalone worker"),
    );

    // Simulate shutdown flipping while the reclaim snapshot is in flight so `committed == false`.
    let shared_for_cb = Arc::clone(&shared);
    *backend.on_snapshot.lock().unwrap() = Some(Box::new(move || {
        shared_for_cb.state.lock().unwrap().shutdown = true;
    }));

    let job_id = JobId::new(1, 501);
    let epoch = PlacementEpoch(2);
    let control = Arc::new(SandboxControl::new());
    shared.register_live_sandbox(
        ActiveSandboxRecord {
            job_id,
            request_id: [0x11; 16],
            attempt: Attempt(1),
            epoch,
            worker_id: 7,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 128,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: tmp.0.join("ctrl.sock"),
            exit_journal_path: tmp.0.join("j.exit"),
            runtime: JobRuntime::Warden,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        Arc::clone(&control),
        PreemptionOutcome::Stop,
        16 * 1024 * 1024,
        false,
        true,
    );

    let report = shared.drain_for_reclaim(Duration::from_secs(5));
    assert_eq!(
        report,
        ReclaimDrainReport {
            total_jobs: 1,
            checkpointed: 0,
            terminated: 0,
            fallback_terminated: 1,
            unaccounted_jobs: 0,
        }
    );
    assert!(control.was_terminated());

    // Finalizing the resulting forced exit must keep `Killed` (not rewrite to `Moved`)
    // and carry no stop manifest.
    let mut exit_rec = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id,
        worker_id: 7,
        epoch,
        attempt: Attempt(1),
        exit_code: -9,
        reason: ExitReason::Killed,
        exited_at_unix_ms: 200,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert_eq!(control.finalize_exit(&mut exit_rec), None);
    assert_eq!(exit_rec.reason, ExitReason::Killed);
}
