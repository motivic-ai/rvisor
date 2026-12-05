use super::*;

#[test]
fn run_on_exit_committed_hooks_isolates_panics_and_preserves_lifo_order() {
    type ExitCall = (&'static str, JobId, u32, PlacementEpoch);

    let tmp = TestTempDir::new("rvisor-unit-hook-panic");
    let st = test_worker_state(30_000, 5_000);
    let calls: Arc<Mutex<Vec<ExitCall>>> = Arc::new(Mutex::new(Vec::new()));

    struct TrackingHook {
        name: &'static str,
        panic_on_exit: bool,
        calls: Arc<Mutex<Vec<ExitCall>>>,
    }
    impl JobLifecycleHook for TrackingHook {
        fn after_spawn(&self, _ctx: &JobSpawnContext) -> io::Result<()> {
            Ok(())
        }
        fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
            self.calls
                .lock()
                .unwrap()
                .push((self.name, job_id, attempt, epoch));
            if self.panic_on_exit {
                panic!("injected hook panic");
            }
        }
    }

    let mut shared = Arc::try_unwrap(make_test_shared(
        &tmp,
        st,
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared.job_lifecycle_hooks = vec![
        Arc::new(TrackingHook {
            name: "first",
            panic_on_exit: false,
            calls: Arc::clone(&calls),
        }),
        Arc::new(TrackingHook {
            name: "middle_panic",
            panic_on_exit: true,
            calls: Arc::clone(&calls),
        }),
        Arc::new(TrackingHook {
            name: "last",
            panic_on_exit: false,
            calls: Arc::clone(&calls),
        }),
    ];

    let job_id = JobId::new(4, 99);
    let epoch = PlacementEpoch(7);
    shared.run_on_exit_committed_hooks(job_id, 3, epoch);

    let recorded = calls.lock().unwrap();
    assert_eq!(
        *recorded,
        vec![
            ("last", job_id, 3, epoch),
            ("middle_panic", job_id, 3, epoch),
            ("first", job_id, 3, epoch),
        ]
    );
}

#[test]
fn bare_runtime_passes_job_runtime_bare_to_after_spawn_and_commits_on_exit() {
    use rvisor_warden_control::RuntimeControlMessage;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let tmp = TestTempDir::new("rvisor-unit-bare-hook");
    let st = test_worker_state(30_000, 5_000);
    let after_spawn_ctxs: Arc<Mutex<Vec<JobSpawnContext>>> = Arc::new(Mutex::new(Vec::new()));
    let exit_calls: Arc<Mutex<Vec<(JobId, u32, PlacementEpoch)>>> =
        Arc::new(Mutex::new(Vec::new()));

    struct BareCheckHook {
        after_spawn_ctxs: Arc<Mutex<Vec<JobSpawnContext>>>,
        exit_calls: Arc<Mutex<Vec<(JobId, u32, PlacementEpoch)>>>,
    }
    impl JobLifecycleHook for BareCheckHook {
        fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
            self.after_spawn_ctxs.lock().unwrap().push(*ctx);
            Ok(())
        }
        fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
            self.exit_calls
                .lock()
                .unwrap()
                .push((job_id, attempt, epoch));
        }
    }

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        st,
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.job_lifecycle_hooks = vec![Arc::new(BareCheckHook {
        after_spawn_ctxs: Arc::clone(&after_spawn_ctxs),
        exit_calls: Arc::clone(&exit_calls),
    })];
    let shared = Arc::new(shared_inner);

    let started_marker = tmp.0.join("bare-started");
    let stub_bin = tmp.0.join("fake-bare.sh");
    fs::write(
        &stub_bin,
        format!(
            "#!/bin/sh\ntouch \"{}\"\nexec sleep 10\n",
            started_marker.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&stub_bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub_bin, perms).unwrap();

    let job_id = JobId::new(2, 55);
    let attempt = Attempt(2);
    let epoch = PlacementEpoch(4);
    let (socket_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
    let bare_job_dir = crate::bare::job_dir(&exit_journal_path);
    fs::create_dir_all(&bare_job_dir).unwrap();

    let sock_for_server = socket_path.clone();
    let fake_server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let listener = UnixListener::bind(&sock_for_server).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = crate::wire::WardenFrameReader::new();
        let crate::wire::FrameRead::Frame(_, RuntimeControlMessage::StartColdBoot(s)) =
            reader.read_next(&mut stream).unwrap()
        else {
            panic!("expected StartColdBoot");
        };
        crate::wire::write_warden_frame_with_version(
            &mut stream,
            PROTOCOL_VERSION,
            &RuntimeControlMessage::Ready,
            1,
        )
        .unwrap();
        crate::wire::write_warden_frame_with_version(
            &mut stream,
            PROTOCOL_VERSION,
            &RuntimeControlMessage::Exited(ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id: s.job_id,
                reason: ExitReason::Exited,
                worker_id: s.worker_id,
                epoch: s.epoch,
                attempt: s.attempt,
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            }),
            2,
        )
        .unwrap();
    });

    let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_client = TcpStream::connect(tcp_listener.local_addr().unwrap()).unwrap();
    let (_tcp_server, _) = tcp_listener.accept().unwrap();
    let reply_writer = Arc::new(FrameWriter::with_protocol_version(
        tcp_client,
        PROTOCOL_VERSION,
    ));
    let control = Arc::new(SandboxControl::new_with_version(PROTOCOL_VERSION));

    let spec = crate::supervisor::FreshLaunchSpec {
        item: SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0xAB; 16],
            job_id,
            attempt,
            epoch,
            source: SpawnSource::Bare { spec: BlobId::ZERO },
            mode: rvisor_protocol::SpawnMode::Clone,
            runtime: JobRuntime::Bare,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 64,
            },
            deadline_unix_ms: now_unix_ms() + 60_000,
            tenant_id: 77,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        },
        worker_id: 1,
        warden_protocol_version: PROTOCOL_VERSION,
        max_warden_protocol_version: PROTOCOL_VERSION,
        socket_path,
        exit_journal_path,
        runtime: JobRuntime::Bare,
        warden_bin: stub_bin,
        job_dir: Some(bare_job_dir),
        inherit_warden_stdout: false,
        pager_sock: None,
        blob_dir: tmp.0.join("blobs"),
        correlation_id: 1,
        reply_writer,
        control,
        prestarted: None,
        console: None,
        wait_for_guest_ready: false,
        vivid_cpu_tag: None,
    };

    let handle = crate::supervisor::spawn_fresh_supervisor(Arc::clone(&shared), spec).unwrap();
    handle.join().unwrap();
    fake_server.join().unwrap();

    let ctxs = after_spawn_ctxs.lock().unwrap();
    assert_eq!(ctxs.len(), 1);
    assert_eq!(ctxs[0].job_id, job_id);
    assert_eq!(ctxs[0].attempt, attempt);
    assert_eq!(ctxs[0].epoch, epoch);
    assert_eq!(ctxs[0].runtime, JobRuntime::Bare);
    assert!(ctxs[0].pid > 0);
    assert!(!ctxs[0].is_prestarted_pool);

    let exits = exit_calls.lock().unwrap();
    assert_eq!(*exits, vec![(job_id, attempt.0, epoch)]);
}

#[test]
fn gpu_scrub_inventory_error_reports_restart_once() {
    let tmp = TestTempDir::new("gpu-inventory-error");
    let version = tmp.0.join("proc/driver/nvidia/version");
    fs::create_dir_all(&version).unwrap();
    let error = fs::read_to_string(&version).unwrap_err();
    let open = |log: &mut Vec<u8>| {
        open_host_gpu_cleanup(
            host_gpu_inventory(&tmp.0, log)
                .nvidia
                .map(|nv| nv.assignable_slots())
                .unwrap_or_default(),
            Some(&tmp.0),
            true,
            tmp.0.join("marks"),
            None,
            Ok(HashSet::new()),
        )
        .unwrap()
        .0
    };
    let mut log = Vec::new();
    let hook = open(&mut log);
    assert_eq!(
        String::from_utf8(log).unwrap(),
        format!(
            "rvisor-worker: GPU inventory: {error}; no GPU job is served until the worker is restarted\n"
        )
    );
    assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 0);
    assert!(
        hook.acquire_clean_slots(JobId::new(1, 1), 1, rvisor_protocol::GpuKind::ANY)
            .is_err()
    );
    fs::remove_dir(version).unwrap();
    let mut log = Vec::new();
    assert_eq!(
        open(&mut log).clean_slot_count(rvisor_protocol::GpuKind::ANY),
        0
    );
    assert!(log.is_empty());
}

#[test]
fn gpu_scrub_scanner_panic_refuses_gpu_item() {
    use crate::hooks::GpuScrubAdapter;
    use rvisor_warden_gpu::{
        nvidia::GpuUuid,
        scrub::{GpuScrubber, GpuSlotKey, MockGpuHealthChecker, ScrubError, ScrubReport},
    };
    struct PanicOnSecondCard;
    impl GpuScrubber for PanicOnSecondCard {
        fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
            assert_eq!(slot.host_minor, 0, "injected scrub failure");
            Ok(ScrubReport::default())
        }
    }
    let tmp = TestTempDir::new("gpu-panic");
    let (mut shared, writer, mut replies) = vivid_test_worker(&tmp, None, vec![]);
    let inner = Arc::get_mut(&mut shared).unwrap();
    let slots =
        [0, 1].map(|minor| GpuSlotKey::whole_gpu(minor, GpuUuid::from_bytes([minor as u8; 16])));
    let adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            slots,
            "boot",
            tmp.0.join("marks"),
            Box::new(PanicOnSecondCard),
            Box::new(MockGpuHealthChecker::new()),
        )
        .unwrap(),
    );
    assert!(adapter.scrub_slot(&slots[0]).unwrap().is_clean());
    let _thread = adapter
        .start_scrubbing(Arc::new(AtomicBool::new(false)), move || slots.to_vec())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while adapter.clean_slot_count(&|_| true) != 0 {
        assert!(
            Instant::now() < deadline,
            "scanner still reports the first clean slot"
        );
        thread::yield_now();
    }
    let job = JobId::new(1, 1);
    assert!(adapter.acquire_clean_slots(job, 1, &|_| true).is_err());
    inner.gpu_broker = Some(Arc::new(GpuBrokerManager::new(GpuBrokerConfig::new(
        tmp.0.join("cg"),
        tmp.0.join("state"),
        "/bin/false",
        1,
        1,
    ))));
    inner.hooks.gpu_cleanup = GpuCleanupHook::new(adapter);
    let mut item = vivid_item(job, VIVID_COLD_BOOT);
    item.runtime = JobRuntime::Warden;
    item.gpu_count = 1;
    spawn_one(&shared, &writer, item);
    let (_, reply) = read_worker_frame(&mut replies).unwrap().unwrap();
    assert!(
        matches!(reply,WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity))
    );
}

#[test]
fn gpu_scrub_no_attempt_is_admitted_during_the_jobs_gpu_cleanup() {
    use rvisor_warden_gpu::{
        nvidia::GpuUuid,
        scrub::{GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber},
    };
    let tmp = TestTempDir::new("gpu-pending");
    let (mut shared, writer, mut replies) = vivid_test_worker(&tmp, None, vec![]);
    let inner = Arc::get_mut(&mut shared).unwrap();
    let slot = GpuSlotKey::whole_gpu(0, GpuUuid::from_bytes([7; 16]));
    let adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot],
            "boot",
            tmp.0.join("marks"),
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .unwrap(),
    );
    assert!(adapter.scrub_slot(&slot).unwrap().is_clean());
    inner.gpu_broker = Some(Arc::new(GpuBrokerManager::new(GpuBrokerConfig::new(
        tmp.0.join("cg"),
        tmp.0.join("state"),
        "/bin/false",
        1,
        1,
    ))));
    inner.hooks.gpu_cleanup = GpuCleanupHook::new(adapter);
    let hook = &shared.hooks.gpu_cleanup;
    let job = JobId::new(1, 1);

    // Two cleanups of one job: it stays excluded until the last has ended.
    let cleanings = [hook.begin_cleanup(job), hook.begin_cleanup(job)];
    for cleaning in cleanings {
        assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 1);
        let mut item = vivid_item(job, VIVID_COLD_BOOT);
        item.runtime = JobRuntime::Warden;
        item.gpu_count = 1;
        spawn_one(&shared, &writer, item);
        let (_, reply) = read_worker_frame(&mut replies).unwrap().unwrap();
        assert!(
            matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(RefusalReason::NoCapacity))
        );
        assert!(
            hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
                .is_err()
        );
        drop(cleaning);
    }
    assert!(!hook.cleanup_pending(job));
    // Another job was never held back, and this one may lease again.
    assert_eq!(
        hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
            .unwrap(),
        [slot]
    );
}

/// The two paths that end a job mark its GPU cleanup as under way before they give up the
/// job's entry, and until the cleanup has returned.
#[test]
fn gpu_scrub_both_job_endings_hold_admission_through_the_cleanup() {
    use crate::hooks::{GpuCleanupReport, GpuScrubAdapter};
    #[derive(Debug, Default)]
    struct Probe {
        hook: Mutex<Option<GpuCleanupHook>>,
        pending_during_cleanup: Mutex<Vec<bool>>,
    }
    impl GpuScrubAdapter for Probe {
        fn on_job_assign(&self, _: JobId, _: &[u32]) -> Result<(), String> {
            Ok(())
        }
        fn register_gpuio_broker(&self, _: JobId, _: PathBuf) {}
        fn on_job_cleanup(&self, job_id: JobId, _: GpuCleanupReason) -> GpuCleanupReport {
            let hook = self.hook.lock().unwrap().clone().unwrap();
            self.pending_during_cleanup
                .lock()
                .unwrap()
                .push(hook.cleanup_pending(job_id));
            GpuCleanupReport {
                job_id,
                slots_marked_dirty: 0,
                brokers_detached: 0,
            }
        }
        fn on_worker_drain(&self) -> usize {
            0
        }
    }
    let tmp = TestTempDir::new("gpu-pending-paths");
    let failed = JobId::new(1, 1);
    let exited = JobId::new(1, 2);
    let mut state = test_worker_state(30_000, 5_000);
    let entry = starting_entry(exited, PlacementEpoch(1));
    let control = Arc::clone(&entry.control);
    state.sandboxes.insert(exited, entry);
    state
        .sandboxes
        .insert(failed, starting_entry(failed, PlacementEpoch(1)));
    let mut shared = make_test_shared(&tmp, state, Arc::new(LocalSnapshotBackend), None);
    let probe = Arc::new(Probe::default());
    let hook = GpuCleanupHook::new(probe.clone());
    *probe.hook.lock().unwrap() = Some(hook.clone());
    Arc::get_mut(&mut shared).unwrap().hooks.gpu_cleanup = hook.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let writer = FrameWriter::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (_peer, _) = listener.accept().unwrap();

    shared.record_startup_failure(
        &writer,
        5,
        failed,
        [0x5A; 16],
        Attempt(1),
        PlacementEpoch(1),
        now_unix_ms() + 60_000,
        -10,
        "no card".into(),
    );
    shared.record_sandbox_exit(
        &control,
        ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: exited,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        &tmp.0.join("exited.sock"),
        &tmp.0.join("exited.journal"),
    );
    assert_eq!(*probe.pending_during_cleanup.lock().unwrap(), [true, true]);
    assert!(!hook.cleanup_pending(failed) && !hook.cleanup_pending(exited));
}
