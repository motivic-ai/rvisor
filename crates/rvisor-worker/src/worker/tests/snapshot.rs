use super::*;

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
                runtime: JobRuntime::Warden,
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
            vivid_cpu_tag: None,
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
                runtime: JobRuntime::Warden,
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
        false,
        None,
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
                runtime: JobRuntime::Warden,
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
        false,
        None,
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
                    runtime: JobRuntime::Warden,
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
            false,
            None,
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
        false,
        None,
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
        false,
        None,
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
        runtime: JobRuntime::Warden,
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
