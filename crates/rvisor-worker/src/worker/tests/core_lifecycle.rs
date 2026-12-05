use super::*;

#[test]
fn lease_fence_edge_cases_and_u64_max_no_panic() {
    let now = Instant::now();

    let equal = test_worker_state(5_000, 5_000);
    assert!(equal.lease_expired(now));
    assert_eq!(equal.remaining_fenced_lease_ms(now), 0);

    let shorter = test_worker_state(3_000, 5_000);
    assert!(shorter.lease_expired(now));
    assert_eq!(shorter.remaining_fenced_lease_ms(now), 0);

    let zero = test_worker_state(0, 0);
    assert!(zero.lease_expired(now));
    assert_eq!(zero.remaining_fenced_lease_ms(now), 0);

    let huge = test_worker_state(u64::MAX, 5_000);
    assert!(!huge.lease_expired(now));
    assert!(huge.remaining_fenced_lease_ms(now) > 0);
}

#[test]
fn prune_expired_entries_evicts_expired_completed_and_tombstones_only() {
    let mut state = test_worker_state(30_000, 5_000);
    state.tombstones.insert(([1; 16], Attempt(1)), 100);
    state.tombstones.insert(([2; 16], Attempt(1)), 500);

    state
        .request_index
        .insert(([3; 16], Attempt(1)), RequestOutcome::Starting);
    state.request_index.insert(
        ([4; 16], Attempt(1)),
        RequestOutcome::Running {
            job_id: JobId::new(1, 4),
            epoch: PlacementEpoch(1),
            control_endpoint: "/tmp/s.sock".into(),
        },
    );
    state.request_index.insert(
        ([5; 16], Attempt(1)),
        RequestOutcome::Exited {
            job_id: JobId::new(1, 5),
            epoch: PlacementEpoch(1),
            deadline_unix_ms: 100,
        },
    );
    state.request_index.insert(
        ([6; 16], Attempt(1)),
        RequestOutcome::Exited {
            job_id: JobId::new(1, 6),
            epoch: PlacementEpoch(1),
            deadline_unix_ms: 500,
        },
    );
    state.request_index.insert(
        ([7; 16], Attempt(1)),
        RequestOutcome::Failed {
            job_id: JobId::new(1, 7),
            epoch: PlacementEpoch(1),
            code: 77,
            message: "expired fail".into(),
            deadline_unix_ms: 200,
        },
    );
    state.request_index.insert(
        ([8; 16], Attempt(1)),
        RequestOutcome::Failed {
            job_id: JobId::new(1, 8),
            epoch: PlacementEpoch(1),
            code: 77,
            message: "live fail".into(),
            deadline_unix_ms: 500,
        },
    );

    assert!(state.prune_expired_entries(200));
    assert!(!state.tombstones.contains_key(&([1; 16], Attempt(1))));
    assert!(state.tombstones.contains_key(&([2; 16], Attempt(1))));
    assert!(state.request_index.contains_key(&([3; 16], Attempt(1))));
    assert!(state.request_index.contains_key(&([4; 16], Attempt(1))));
    assert!(!state.request_index.contains_key(&([5; 16], Attempt(1))));
    assert!(state.request_index.contains_key(&([6; 16], Attempt(1))));
    assert!(!state.request_index.contains_key(&([7; 16], Attempt(1))));
    assert!(state.request_index.contains_key(&([8; 16], Attempt(1))));

    // Second prune at same timestamp is a no-op.
    assert!(!state.prune_expired_entries(200));
}

#[test]
fn pass_scheduler_fires_hook_on_commit_and_suppresses_on_lease_expiry_or_shutdown() {
    struct RecordingHook(Mutex<Vec<SnapshotCommitEvent>>);
    impl SnapshotCommittedHook for RecordingHook {
        fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-pass-sched-hook");
    let job_id = JobId::new(2, 11);
    let epoch = PlacementEpoch(4);
    let control = Arc::new(SandboxControl::new());

    let build_reclaimable_state = |lease_duration_ms: u64, fence_margin_ms: u64| {
        let mut st = test_worker_state(lease_duration_ms, fence_margin_ms);
        // 10s notice - 2s reserve = 8s * 10 MiB/s = 80 MiB budget; 70 MiB >= 75% triggers pass.
        st.exposure = ExposureTracker::new(ExposureConfig::from_worker_flags(
            true,
            10_000,
            Some(2_000),
            Some(10 * 1024 * 1024),
        ));
        st.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0xAE; 16],
                    attempt: Attempt(1),
                    epoch,
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: 4_000_000_000_000,
                    control_socket_path: tmp.0.join("s.sock"),
                    exit_journal_path: tmp.0.join("s.exit"),
                    runtime: JobRuntime::Rvisor,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control: Arc::clone(&control),
                console: None,
                tenant_id: 0,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
                vivid_cpu_tag: None,
            },
        );
        st.exposure.register_job(
            job_id,
            70 * 1024 * 1024,
            PreemptionOutcome::Move,
            Instant::now(),
        );
        st
    };

    // 1. Committed background pass fires hook once with monotonic snapshot_id, Pass mode, and epoch.
    let hook = Arc::new(RecordingHook(Mutex::new(Vec::new())));
    let shared = make_test_shared(
        &tmp,
        build_reclaimable_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
    );
    run_pass_scheduler_once(&shared);
    let events = hook.0.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].job_id, job_id);
    assert_eq!(events[0].snapshot_id, 1);
    assert_eq!(events[0].epoch, epoch);
    assert_eq!(events[0].mode, SnapshotMode::Pass);
    assert_eq!(events[0].captured_parts, SnapshotParts::FS_AND_MEMORY);
    assert!(!events[0].manifest_blob_id.is_zero());

    // 2. Expired lease BEFORE pass starts suppresses both backend I/O and hook.
    struct PanicIfCalledBackend;
    impl SnapshotBackend for PanicIfCalledBackend {
        fn execute_snapshot(
            &self,
            _task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            panic!("expired lease must suppress pass snapshot before backend I/O");
        }
    }
    let hook_exp = Arc::new(RecordingHook(Mutex::new(Vec::new())));
    let shared_exp = make_test_shared(
        &tmp,
        build_reclaimable_state(5_000, 5_000), // already expired
        Arc::new(PanicIfCalledBackend),
        Some(Arc::clone(&hook_exp) as Arc<dyn SnapshotCommittedHook>),
    );
    run_pass_scheduler_once(&shared_exp);
    assert!(hook_exp.0.lock().unwrap().is_empty());

    // 3. Shutdown mid-flight suppresses exposure commit and hook.
    let mid_backend = Arc::new(MidFlightFencingBackend {
        on_execute: Mutex::new(None),
    });
    let hook_sd = Arc::new(RecordingHook(Mutex::new(Vec::new())));
    let shared_sd = make_test_shared(
        &tmp,
        build_reclaimable_state(30_000, 5_000),
        mid_backend.clone(),
        Some(Arc::clone(&hook_sd) as Arc<dyn SnapshotCommittedHook>),
    );
    let sd_ref = Arc::clone(&shared_sd);
    *mid_backend.on_execute.lock().unwrap() = Some(Box::new(move || {
        let mut st = sd_ref.state.lock().unwrap();
        st.shutdown = true;
        sd_ref.shutdown.store(true, Ordering::Release);
    }));
    run_pass_scheduler_once(&shared_sd);
    assert!(
        hook_sd.0.lock().unwrap().is_empty(),
        "mid-flight shutdown must suppress SnapshotCommittedHook in pass scheduler"
    );
    assert_eq!(
        shared_sd
            .state
            .lock()
            .unwrap()
            .exposure
            .job_exposure_bytes(job_id),
        70 * 1024 * 1024
    );
}

#[test]
fn spawn_phase_check_refuses_with_draining_during_shutdown() {
    let tmp = TestTempDir::new("rvisor-unit-spawn-shutdown");
    let mut st = test_worker_state(30_000, 5_000);
    st.shutdown = true;
    let shared = make_test_shared(&tmp, st, Arc::new(LocalSnapshotBackend), None);
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x55; 16],
        job_id: JobId::new(1, 5),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: rvisor_protocol::SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let mut guard = shared.state.lock().unwrap();
    let resolved = check_locked_fence_or_existing(
        &shared,
        &mut guard,
        LeaderTerm(1),
        LeaseTerm(1),
        Instant::now(),
        1_000,
        &item,
    )
    .unwrap();
    assert!(matches!(
        resolved,
        Some(ItemAdmission::Refuse(RefusalReason::Draining))
    ));
}

fn assert_failure_recorded(shared: &WorkerShared, job_id: JobId) {
    let epoch = PlacementEpoch(1);
    {
        let state = shared.state.lock().unwrap();
        assert!(!state.sandboxes.contains_key(&job_id));
        assert_eq!(state.exited_sandboxes.get(&job_id), Some(&epoch));
        let exit = state.exit_outbox[&(job_id, Attempt(1), epoch)];
        assert_eq!(
            (exit.record.reason, exit.record.worker_id),
            (ExitReason::Failed, 1)
        );
        assert_eq!(exit.result, BlobId::ZERO);
    }
    let journaled = shared.journal.load().unwrap();
    assert!(
        journaled
            .exit_outbox
            .iter()
            .any(|r| r.record.job_id == job_id && r.record.reason == ExitReason::Failed),
        "the exit must be durable with the failure"
    );
    assert!(journaled.active_jobs.iter().all(|r| r.job_id != job_id));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (mut peer, _) = listener.accept().unwrap();
    let req = TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch,
        grace_ms: 0,
    };
    handle_terminate_request(shared, &writer, 9, req, false).unwrap();
    match crate::wire::read_worker_frame(&mut peer).unwrap() {
        Some((_, WorkerMessage::TerminateResponse(resp))) => {
            assert_eq!(resp.status, TerminateStatus::AlreadyExited);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }
}

#[test]
fn startup_failure_records_its_exit_in_one_journal_write() {
    let tmp = TestTempDir::new("rvisor-unit-startup-exit");
    let job_id = JobId::new(1, 77);
    let mut state = test_worker_state(30_000, 5_000);
    state
        .sandboxes
        .insert(job_id, starting_entry(job_id, PlacementEpoch(1)));
    let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (_peer, _) = listener.accept().unwrap();
    shared.record_startup_failure(
        &writer,
        5,
        job_id,
        [0x5A; 16],
        Attempt(1),
        PlacementEpoch(1),
        now_unix_ms() + 60_000,
        -10,
        "blob error".into(),
    );
    assert_failure_recorded(&shared, job_id);
}

#[test]
fn record_startup_failure_scrubs_host_journal_blob_and_cache_paths() {
    let tmp = TestTempDir::new("rvisor-unit-sanitize-startup-err");
    let job_id = JobId::new(1, 79);
    let mut state = test_worker_state(30_000, 5_000);
    state
        .sandboxes
        .insert(job_id, starting_entry(job_id, PlacementEpoch(1)));
    let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (mut peer, _) = listener.accept().unwrap();

    let journal_path = shared.journal.dir().join("job-1-79").join("exit.bin");
    let blob_path = shared.blob_dir.join("i/deadbeef");
    let cache_path = tmp.0.join("vivid-cache/lower.erofs");
    let raw = format!(
        "failed to link {} into {} using {}: Permission denied",
        cache_path.display(),
        journal_path.display(),
        blob_path.display()
    );

    shared.record_startup_failure(
        &writer,
        9,
        job_id,
        [0x5B; 16],
        Attempt(1),
        PlacementEpoch(1),
        now_unix_ms() + 60_000,
        -1,
        raw,
    );

    let (_, msg) = crate::wire::read_worker_frame(&mut peer).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
        outcome: ReadyOutcome::Failed { message, .. },
        ..
    }) = msg
    else {
        panic!("expected SpawnReadyEvent::Failed, got {msg:?}");
    };
    assert!(
        message.contains("Permission denied"),
        "diagnostic reason must be preserved: {message}"
    );
    assert!(
        !message.contains(&shared.journal.dir().display().to_string()),
        "journal_dir leaked: {message}"
    );
    assert!(
        !message.contains(&shared.blob_dir.display().to_string()),
        "blob_dir leaked: {message}"
    );
    assert!(
        !message.contains(&tmp.0.display().to_string()),
        "cache_dir leaked: {message}"
    );
}

#[test]
fn supervisor_spawn_failure_rollback_records_its_exit() {
    let tmp = TestTempDir::new("rvisor-unit-rollback-exit");
    let job_id = JobId::new(1, 78);
    let mut state = test_worker_state(30_000, 5_000);
    let entry = starting_entry(job_id, PlacementEpoch(1));
    let control = Arc::clone(&entry.control);
    state.sandboxes.insert(job_id, entry);
    let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (mut peer, _) = listener.accept().unwrap();
    crate::supervisor::rollback_fresh_supervisor_spawn_failure(
        &shared,
        &control,
        &writer,
        5,
        job_id,
        [0x5A; 16],
        Attempt(1),
        PlacementEpoch(1),
        now_unix_ms() + 60_000,
        "thread spawn failed".into(),
    );
    assert!(matches!(
        crate::wire::read_worker_frame(&mut peer).unwrap(),
        Some((
            _,
            WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                outcome: ReadyOutcome::Failed { .. },
                ..
            })
        ))
    ));
    assert_failure_recorded(&shared, job_id);
}

#[cfg(target_os = "linux")]
#[test]
fn raise_nofile_soft_limit_restores_lowered_soft_to_hard() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "worker::tests::core_lifecycle::raise_nofile_soft_limit_child",
            "--nocapture",
        ])
        .env("RVISOR_TEST_NOFILE_CHILD", "1")
        .output()
        .expect("spawn child test");
    assert!(
        output.status.success(),
        "child failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn raise_nofile_soft_limit_child() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    if std::env::var_os("RVISOR_TEST_NOFILE_CHILD").is_none() {
        return;
    }
    let initial = getrlimit(Resource::Nofile);
    let lowered_soft = match initial.maximum {
        Some(hard) => {
            if hard <= 64 {
                // Hard limit is too small to lower safely; still verify helper doesn't panic.
                raise_nofile_soft_limit_to_hard();
                assert_eq!(getrlimit(Resource::Nofile).current, initial.maximum);
                return;
            }
            hard.saturating_sub(1).max(64)
        }
        None => 4096,
    };
    setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(lowered_soft),
            maximum: initial.maximum,
        },
    )
    .expect("lower soft RLIMIT_NOFILE in child");
    assert_eq!(getrlimit(Resource::Nofile).current, Some(lowered_soft));

    raise_nofile_soft_limit_to_hard();
    let after = getrlimit(Resource::Nofile);
    assert_eq!(after.current, initial.maximum);
    assert_eq!(after.maximum, initial.maximum);
}

#[test]
fn exited_console_cache_noisy_tenant_does_not_evict_quiet_tenant() {
    let mut cache = ExitedConsoleCache::new(4096);
    let epoch = PlacementEpoch(1);

    let make_console = |len: usize, fill: u8| {
        let c = Console::new();
        c.push_for_test(&vec![fill; len]);
        c
    };

    // Quiet tenant 1 exits one job holding 1024 bytes.
    let quiet_job = JobId::new(1, 1);
    cache.insert(quiet_job, epoch, 1, make_console(1024, b'q'));
    assert_eq!(cache.total_bytes, 1024);

    // Noisy tenant 2 churns 50 exited jobs of 1024 bytes each (50 KiB >> 4 KiB budget).
    for seq in 2..=51 {
        let noisy_job = JobId::new(1, seq);
        cache.insert(noisy_job, epoch, 2, make_console(1024, b'n'));
        assert!(
            cache.total_bytes <= 4096,
            "global budget exceeded at seq={seq}: {}",
            cache.total_bytes
        );
        assert!(
            cache.get(quiet_job, epoch).is_some(),
            "quiet tenant's exited console was evicted at seq={seq}"
        );
    }

    // Quiet tenant still has its full output; noisy tenant kept only its newest 3 jobs.
    let quiet = cache.get(quiet_job, epoch).expect("quiet job retained");
    assert_eq!(quiet.read(0, 2048), (0, vec![b'q'; 1024]));
    assert!(cache.get(JobId::new(1, 2), epoch).is_none());
    assert!(cache.get(JobId::new(1, 48), epoch).is_none());
    for seq in 49..=51 {
        assert!(
            cache.get(JobId::new(1, seq), epoch).is_some(),
            "expected newest noisy job {seq} to be retained"
        );
    }
    assert_eq!(cache.total_bytes, 4096);

    // Removing the quiet job cleans up its tenant accounting cleanly.
    cache.remove(quiet_job);
    assert!(cache.get(quiet_job, epoch).is_none());
    assert_eq!(cache.total_bytes, 3072);
    assert!(!cache.tenants.contains_key(&1));
}

#[test]
fn exited_console_cache_equal_tenants_evict_globally_oldest() {
    let mut cache = ExitedConsoleCache::new(3072);
    let epoch = PlacementEpoch(1);

    let make_console = |len: usize| {
        let c = Console::new();
        c.push_for_test(&vec![b'x'; len]);
        c
    };

    // Four distinct tenants each insert one 1024-byte exited console under a 3072-byte cap.
    for tid in 1..=4u64 {
        cache.insert(JobId::new(1, tid), epoch, tid, make_console(1024));
    }
    assert_eq!(cache.total_bytes, 3072);
    assert!(cache.get(JobId::new(1, 1), epoch).is_none());
    for tid in 2..=4u64 {
        assert!(cache.get(JobId::new(1, tid), epoch).is_some());
    }
}
