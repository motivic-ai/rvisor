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
fn snapshot_concurrency_cap_enforced_and_released_on_drop() {
    let tmp = TestTempDir::new("rvisor-unit-snap-cap");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    let mut guards = Vec::new();
    for _ in 0..MAX_CONCURRENT_SNAPSHOTS {
        guards.push(try_acquire_snapshot_slot(&shared).expect("slot below cap should be granted"));
    }
    assert!(
        try_acquire_snapshot_slot(&shared).is_none(),
        "slot acquisition must fail once MAX_CONCURRENT_SNAPSHOTS are in flight"
    );
    drop(guards.pop());
    assert!(
        try_acquire_snapshot_slot(&shared).is_some(),
        "dropping SnapshotSlotGuard must release concurrency slot immediately"
    );
}

#[test]
fn inbound_snapshot_from_another_host_reads_like_an_unknown_job() {
    for (addr, peer) in [
        ("127.0.0.1:1", Peer::Loopback),
        ("[::1]:1", Peer::Loopback),
        ("[::ffff:127.0.0.1]:1", Peer::Loopback),
        ("10.1.2.3:1", Peer::Remote),
        ("[::ffff:10.1.2.3]:1", Peer::Remote),
        ("[fd00::1]:1", Peer::Remote),
    ] {
        assert_eq!(inbound_peer(addr.parse().unwrap()), peer, "{addr}");
    }

    let tmp = TestTempDir::new("rvisor-unit-snap-peer");
    let job_id = JobId::new(1, 42);
    let unknown = JobId::new(1, 43);
    let epoch = PlacementEpoch(3);
    let mut state = test_worker_state(30_000, 5_000);
    state.sandboxes.insert(
        job_id,
        ActiveSandboxEntry {
            record: ActiveSandboxRecord {
                job_id,
                request_id: [0xAB; 16],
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
            control: Arc::new(SandboxControl::new()),
            console: None,
            tenant_id: 0,
            is_checkpointable: true,
            has_gpu: false,
            gpu_vram_mib: 0,
        },
    );
    let shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));
    let mut ask = |peer, job_id, lease_term, leader_term| {
        let req = SnapshotRequest {
            leader_term: LeaderTerm(leader_term),
            lease_term: LeaseTerm(lease_term),
            job_id,
            epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        };
        handle_snapshot_request(&shared, &writer, 7, req, peer).unwrap();
        match read_worker_frame(&mut server).unwrap() {
            Some((_, WorkerMessage::SnapshotResponse(r))) => (r.status, r.message),
            other => panic!("expected a SnapshotResponse, got {other:?}"),
        }
    };

    let unknown_job = ask(Peer::ControlPlane, unknown, 1, 1);
    assert_eq!(unknown_job.0, SnapshotStatus::NotFound);
    assert_eq!(ask(Peer::Remote, job_id, 1, 1), unknown_job);
    assert_eq!(ask(Peer::Remote, unknown, 1, 1), unknown_job);
    assert_eq!(ask(Peer::Loopback, job_id, 2, 1), unknown_job);
    assert_eq!(ask(Peer::Loopback, unknown, 1, u64::MAX), unknown_job);
    assert_eq!(
        shared.state.lock().unwrap().highest_leader_term,
        LeaderTerm(1),
        "an inbound peer must not raise the leader term"
    );
}

#[test]
fn execute_snapshot_fenced_rejects_commit_if_worker_fences_mid_flight() {
    struct CountingHook(AtomicUsize);
    impl SnapshotCommittedHook for CountingHook {
        fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-snap-fence");
    let job_id = JobId::new(1, 42);
    let epoch = PlacementEpoch(3);
    let control = Arc::new(SandboxControl::new());

    let mut state = test_worker_state(30_000, 5_000);
    state.sandboxes.insert(
        job_id,
        ActiveSandboxEntry {
            record: ActiveSandboxRecord {
                job_id,
                request_id: [0xAB; 16],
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
        },
    );
    let initial_dirty = 64 * 1024 * 1024;
    state.exposure.register_job(
        job_id,
        initial_dirty,
        PreemptionOutcome::Move,
        Instant::now(),
    );

    let backend = Arc::new(MidFlightFencingBackend {
        on_execute: Mutex::new(None),
    });
    let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
    let shared = make_test_shared(
        &tmp,
        state,
        backend.clone(),
        Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
    );

    // Arm callback that self-fences the worker while snapshot execution is in flight.
    let fence_shared = Arc::clone(&shared);
    *backend.on_execute.lock().unwrap() = Some(Box::new(move || {
        let mut st = fence_shared.state.lock().unwrap();
        st.self_fenced = true;
    }));

    let resp = execute_snapshot_fenced(
        &shared,
        1,
        SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        },
        initial_dirty,
        &control,
        crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
    );
    assert_eq!(resp.status, SnapshotStatus::StaleTerm);
    assert_eq!(resp.captured_parts, SnapshotParts::NONE);
    assert_eq!(resp.manifest, BlobId::ZERO);
    assert_eq!(resp.dirty_bytes, 0);
    assert_eq!(
        hook.0.load(Ordering::Relaxed),
        0,
        "fenced StaleTerm snapshot must NEVER fire SnapshotCommittedHook"
    );
    assert!(
        !control.was_terminated(),
        "fenced SnapshotMode::Stop must NOT send Terminate after mid-flight self-fence"
    );
    let st = shared.state.lock().unwrap();
    assert_eq!(
        st.exposure.job_exposure_bytes(job_id),
        initial_dirty,
        "fenced snapshot must NOT mutate exposure accounting"
    );
}

#[test]
fn execute_snapshot_fenced_does_not_fire_hook_on_backend_failure() {
    struct FailingBackend;
    impl SnapshotBackend for FailingBackend {
        fn execute_snapshot(
            &self,
            _task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            Err("injected snapshot failure".into())
        }
    }

    struct CountingHook(AtomicUsize);
    impl SnapshotCommittedHook for CountingHook {
        fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-snap-fail-hook");
    let job_id = JobId::new(1, 43);
    let epoch = PlacementEpoch(1);
    let control = Arc::new(SandboxControl::new());

    let mut state = test_worker_state(30_000, 5_000);
    state.sandboxes.insert(
        job_id,
        ActiveSandboxEntry {
            record: ActiveSandboxRecord {
                job_id,
                request_id: [0xAC; 16],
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
        },
    );
    let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
    let shared = make_test_shared(
        &tmp,
        state,
        Arc::new(FailingBackend),
        Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
    );

    let resp = execute_snapshot_fenced(
        &shared,
        1,
        SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        },
        1024,
        &control,
        crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
    );
    assert_eq!(resp.status, SnapshotStatus::Failed);
    assert_eq!(resp.captured_parts, SnapshotParts::NONE);
    assert_eq!(resp.manifest, BlobId::ZERO);
    assert_eq!(
        hook.0.load(Ordering::Relaxed),
        0,
        "Failed snapshot must NEVER fire SnapshotCommittedHook"
    );
}

#[test]
fn execute_snapshot_fenced_rejects_invalid_backend_output_and_mid_flight_shutdown() {
    struct MalformedBackend {
        manifest: BlobId,
        parts: SnapshotParts,
    }
    impl SnapshotBackend for MalformedBackend {
        fn execute_snapshot(
            &self,
            _task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            Ok(crate::exposure::SnapshotExecution {
                manifest: self.manifest,
                captured_parts: self.parts,
                cleared_dirty_bytes: 1024,
                uploaded_bytes: 0,
                elapsed: Duration::from_millis(1),
                message: "bad".into(),
            })
        }
    }

    struct CountingHook(AtomicUsize);
    impl SnapshotCommittedHook for CountingHook {
        fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-snap-invalid-and-shutdown");
    let job_id = JobId::new(1, 44);
    let epoch = PlacementEpoch(2);
    let control = Arc::new(SandboxControl::new());

    let make_state_with_job = || {
        let mut st = test_worker_state(30_000, 5_000);
        st.sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0xAD; 16],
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
            },
        );
        st.exposure
            .register_job(job_id, 4096, PreemptionOutcome::Move, Instant::now());
        st
    };

    // 1. Zero manifest OR invalid captured_parts -> SnapshotStatus::Failed, 0 hook calls.
    let valid_blob = BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x11; 32],
    );
    for (manifest, parts) in [
        (BlobId::ZERO, SnapshotParts::FS_AND_MEMORY),
        (valid_blob, SnapshotParts::NONE),
        (valid_blob, SnapshotParts::MEMORY),
    ] {
        let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
        let shared = make_test_shared(
            &tmp,
            make_state_with_job(),
            Arc::new(MalformedBackend { manifest, parts }),
            Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
        );
        let resp = execute_snapshot_fenced(
            &shared,
            1,
            SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch,
                mode: SnapshotMode::Pass,
                parts: SnapshotParts::FS_AND_MEMORY,
            },
            4096,
            &control,
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
        );
        assert_eq!(resp.status, SnapshotStatus::Failed);
        assert_eq!(hook.0.load(Ordering::Relaxed), 0);
        assert_eq!(
            shared
                .state
                .lock()
                .unwrap()
                .exposure
                .job_exposure_bytes(job_id),
            4096
        );
    }

    // 2. Mid-flight worker shutdown -> SnapshotStatus::StaleTerm, 0 hook calls, no Stop terminate.
    let backend = Arc::new(MidFlightFencingBackend {
        on_execute: Mutex::new(None),
    });
    let hook = Arc::new(CountingHook(AtomicUsize::new(0)));
    let shared = make_test_shared(
        &tmp,
        make_state_with_job(),
        backend.clone(),
        Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
    );
    let shutdown_shared = Arc::clone(&shared);
    *backend.on_execute.lock().unwrap() = Some(Box::new(move || {
        let mut st = shutdown_shared.state.lock().unwrap();
        st.shutdown = true;
        shutdown_shared.shutdown.store(true, Ordering::Release);
    }));
    let resp = execute_snapshot_fenced(
        &shared,
        1,
        SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        },
        4096,
        &control,
        crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
    );
    assert_eq!(resp.status, SnapshotStatus::StaleTerm);
    assert_eq!(hook.0.load(Ordering::Relaxed), 0);
    assert!(!control.was_terminated());

    // 3. Panicking hook during SnapshotMode::Stop still terminates sandbox & returns Committed.
    struct PanickingHook;
    impl SnapshotCommittedHook for PanickingHook {
        fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {
            panic!("simulated user hook panic");
        }
    }
    let shared_panic = make_test_shared(
        &tmp,
        make_state_with_job(),
        Arc::new(LocalSnapshotBackend),
        Some(Arc::new(PanickingHook)),
    );
    let supervisor_control = Arc::clone(&control);
    let supervisor = thread::spawn(move || {
        while !supervisor_control.was_terminated() {
            thread::yield_now();
        }
        let mut rec = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: 1,
            epoch,
            attempt: Attempt(1),
            exit_code: 9,
            exited_at_unix_ms: 0,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        supervisor_control.finalize_exit(&mut rec);
        supervisor_control.mark_exited(rec.reason);
        rec.reason
    });
    let resp_stop = execute_snapshot_fenced(
        &shared_panic,
        1,
        SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id,
            epoch,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        },
        4096,
        &control,
        crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
    );
    assert_eq!(resp_stop.status, SnapshotStatus::Committed);
    assert!(
        control.was_terminated(),
        "SnapshotMode::Stop must still terminate sandbox even if SnapshotCommittedHook panics"
    );
    assert_eq!(supervisor.join().unwrap(), ExitReason::Moved);
}

#[test]
fn handle_snapshot_request_sizes_timeout_from_gpu_vram() {
    struct RecordingBackend {
        timeouts: Mutex<Vec<Duration>>,
    }
    impl SnapshotBackend for RecordingBackend {
        fn execute_snapshot(
            &self,
            task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            self.timeouts.lock().unwrap().push(task.timeout);
            LocalSnapshotBackend.execute_snapshot(task)
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-gpu-snap-timeout");
    let backend = Arc::new(RecordingBackend {
        timeouts: Mutex::new(Vec::new()),
    });
    let state = test_worker_state(30_000, 5_000);
    let shared = make_test_shared(&tmp, state, backend.clone(), None);

    let make_rec = |seq: u64| ActiveSandboxRecord {
        job_id: JobId::new(1, seq),
        request_id: [seq as u8; 16],
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        control_socket_path: tmp.0.join(format!("s{seq}.sock")),
        exit_journal_path: tmp.0.join(format!("s{seq}.exit")),
        runtime: JobRuntime::Rvisor,
        is_image_build: false,
        process_pid: 0,
        process_start_ticks: 0,
    };

    let cpu_job = JobId::new(1, 1);
    let gpu_32g_job = JobId::new(1, 2);
    let gpu_unknown_job = JobId::new(1, 3);

    shared.register_live_sandbox(
        make_rec(1),
        Arc::new(SandboxControl::new()),
        PreemptionOutcome::Move,
        1024,
        false,
        true,
    );
    shared.register_live_sandbox(
        make_rec(2),
        Arc::new(SandboxControl::new()),
        PreemptionOutcome::Move,
        1024,
        true,
        true,
    );
    shared.set_job_gpu_vram_mib(gpu_32g_job, 32 * 1024);
    shared.register_live_sandbox(
        make_rec(3),
        Arc::new(SandboxControl::new()),
        PreemptionOutcome::Move,
        1024,
        true,
        true,
    );

    for jid in [cpu_job, gpu_32g_job, gpu_unknown_job] {
        let resp = shared.handle_snapshot_request_sync(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: jid,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        });
        assert_eq!(resp.status, SnapshotStatus::Committed, "{resp:?}");
    }

    let recorded = backend.timeouts.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            crate::exposure::WARDEN_SNAPSHOT_TIMEOUT,
            Duration::from_millis(30_000 + 32 * 1024 * 3),
            crate::exposure::WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT,
        ]
    );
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

pub(super) fn starting_entry(job_id: JobId, epoch: PlacementEpoch) -> ActiveSandboxEntry {
    ActiveSandboxEntry {
        record: ActiveSandboxRecord {
            job_id,
            request_id: [0x5A; 16],
            attempt: Attempt(1),
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: now_unix_ms() + 60_000,
            control_socket_path: PathBuf::from("/nonexistent/sock"),
            exit_journal_path: PathBuf::from("/nonexistent/exit"),
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        tenant_id: 1,
        control: Arc::new(SandboxControl::new()),
        console: None,
        is_checkpointable: true,
        has_gpu: false,
        gpu_vram_mib: 0,
    }
}

/// The job leaves the active table, its `Failed` exit enters the outbox and the exited
/// table in the same journal write, and a terminate then answers `AlreadyExited`.
pub(super) fn assert_failure_recorded(shared: &WorkerShared, job_id: JobId) {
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
            "worker::tests::core_and_snapshot::raise_nofile_soft_limit_child",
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
