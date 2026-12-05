use super::*;

#[test]
fn reattached_jobs_are_sampled_take_exit_sample_and_unregister_on_rollback() {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    use rvisor_warden_control::{RuntimeControlMessage, RuntimeStatus};

    use crate::cgroup::job_cgroup_dir_name;
    use crate::job_series::{
        SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
        SeriesRead,
    };
    use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

    let tmp = TestTempDir::new("rvisor-unit-reattach-series");
    let cg_root = tmp.0.join("cg-root");
    fs::create_dir_all(&cg_root).unwrap();
    fs::write(cg_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(cg_root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(cg_root.join("cgroup.procs"), "").unwrap();

    let cg_hook = Arc::new(
        CgroupV2Hook::open(
            &cg_root,
            CgroupPolicy {
                kill_drain_timeout: Duration::from_millis(5),
                ..CgroupPolicy::default()
            },
        )
        .expect("open fake cgroup root"),
    );

    let t0 = 1_750_000_000_000u64;
    let clock_ms = Arc::new(AtomicU64::new(t0));
    let clock_ref = Arc::clone(&clock_ms);
    let series_store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        Arc::new(move || clock_ref.load(Ordering::Acquire)),
    );

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.telemetry_interval_ms = 0;
    shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
    shared_inner.job_series = series_store;
    shared_inner.job_lifecycle_hooks = vec![Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>];
    let shared = Arc::new(shared_inner);

    let attempt = Attempt(1);
    let epoch = PlacementEpoch(2);
    let cg_job = JobId::new(4, 1);
    let bare_job = JobId::new(4, 2);
    let missing_job = JobId::new(4, 3);
    let rollback_job = JobId::new(4, 4);

    // Pre-existing on-disk cgroup directory from before restart (`cg_hook.active` is empty).
    let cg_dir = cg_root.join(job_cgroup_dir_name(cg_job, attempt.0, epoch));
    fs::create_dir_all(&cg_dir).unwrap();
    fs::write(cg_dir.join("cpu.stat"), "usage_usec 1000000\n").unwrap();
    fs::write(
        cg_dir.join("memory.current"),
        format!("{}\n", 16 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        cg_dir.join("memory.peak"),
        format!("{}\n", 48 * 1024 * 1024u64),
    )
    .unwrap();

    let mut server_threads = Vec::new();
    let mut exit_txs = Vec::new();
    let mut sup_handles = Vec::new();

    for (jid, req_byte, runtime) in [
        (cg_job, 0x41u8, JobRuntime::Warden),
        (bare_job, 0x42u8, JobRuntime::Bare),
        (missing_job, 0x43u8, JobRuntime::Warden),
    ] {
        let (sock_path, exit_journal_path) = shared.sandbox_paths(jid, attempt, epoch);
        let active = ActiveSandboxRecord {
            job_id: jid,
            request_id: [req_byte; 16],
            attempt,
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 128,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: sock_path.clone(),
            exit_journal_path,
            runtime,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        };
        let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
        let (tx, rx) = mpsc::channel::<ExitRecord>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept reattach");
            let mut reader = WardenFrameReader::new();
            let FrameRead::Frame(hdr, RuntimeControlMessage::QueryStatus) =
                reader.read_next(&mut stream).expect("read QueryStatus")
            else {
                panic!("expected QueryStatus");
            };
            write_warden_frame(
                &mut stream,
                &RuntimeControlMessage::Status(RuntimeStatus::Running),
                hdr.correlation_id,
            )
            .expect("write Status(Running)");
            if let Ok(rec) = rx.recv() {
                let _ = write_warden_frame(&mut stream, &RuntimeControlMessage::Exited(rec), 0);
            }
        });

        let RecoveryOutcome::StillAlive(reattached) =
            crate::supervisor::probe_and_reattach(&active)
        else {
            panic!("expected StillAlive for {jid:?}");
        };
        shared.register_live_sandbox(
            active,
            Arc::clone(&reattached.control),
            PreemptionOutcome::Move,
            0,
            false,
            runtime != JobRuntime::Bare,
        );
        let handle = spawn_reattached_supervisor(Arc::clone(&shared), reattached).expect("spawn");
        sup_handles.push(handle);
        server_threads.push(server);
        exit_txs.push((jid, tx));
    }

    // Drive telemetry loop: after 10 s the re-attached cgroup job is sampled.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut cp_server, _) = listener.accept().unwrap();
    cp_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let cp_writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));

    let loop_shared = Arc::clone(&shared);
    let loop_writer = Arc::clone(&cp_writer);
    let tel_thread = thread::spawn(move || run_telemetry_loop(loop_shared, loop_writer));

    clock_ms.fetch_add(10_000, Ordering::AcqRel);
    shared.request_immediate_telemetry();
    let (_, msg) = read_worker_frame(&mut cp_server)
        .expect("read telemetry frame")
        .expect("expected TelemetryBatch");
    assert!(matches!(msg, WorkerMessage::TelemetryBatch(_)));

    assert_eq!(
        shared.read_job_series(cg_job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000],
                cpu_usec_total: vec![1_000_000],
                memory_bytes: vec![16 * 1024 * 1024],
                memory_peak_bytes: vec![48 * 1024 * 1024],
            },
        }
    );
    assert!(
        fs::read_to_string(cg_dir.join("memory.peak"))
            .unwrap()
            .starts_with('1'),
        "re-attached job must reset memory.peak through held descriptor"
    );
    assert_eq!(
        shared.read_job_series(bare_job, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );
    assert_eq!(
        shared.read_job_series(missing_job, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );
    assert!(
        shared
            .job_series()
            .fds_for_live(missing_job, attempt)
            .is_none()
    );

    {
        let mut wake = shared
            .telemetry_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    shared.telemetry_cv.notify_all();
    tel_thread.join().unwrap();

    // Exit takes final sample before cgroup teardown and drops FDs.
    clock_ms.fetch_add(5_000, Ordering::AcqRel);
    fs::write(cg_dir.join("cpu.stat"), "usage_usec 1500000\n").unwrap();
    fs::write(
        cg_dir.join("memory.current"),
        format!("{}\n", 20 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        cg_dir.join("memory.peak"),
        format!("{}\n", 36 * 1024 * 1024u64),
    )
    .unwrap();

    for (jid, tx) in exit_txs {
        tx.send(ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: jid,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch,
            attempt,
            exit_code: 0,
            exited_at_unix_ms: t0 + 15_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        })
        .unwrap();
    }
    for h in sup_handles {
        h.join().unwrap();
    }
    for s in server_threads {
        s.join().unwrap();
    }

    assert!(shared.job_series().fds_for_live(cg_job, attempt).is_none());
    assert_eq!(
        shared.read_job_series(cg_job, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 15_000],
                cpu_usec_total: vec![1_000_000, 1_500_000],
                memory_bytes: vec![16 * 1024 * 1024, 20 * 1024 * 1024],
                memory_peak_bytes: vec![48 * 1024 * 1024, 36 * 1024 * 1024],
            },
        }
    );
    assert_eq!(
        shared.read_job_series(bare_job, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );
    assert_eq!(
        shared.read_job_series(missing_job, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );

    // Rollback unregisters the re-attached attempt (including nested `<job_dir>/guest`)
    // and drops its descriptors.
    let rb_dir = cg_root
        .join(job_cgroup_dir_name(rollback_job, attempt.0, epoch))
        .join("guest");
    fs::create_dir_all(&rb_dir).unwrap();
    fs::write(rb_dir.join("cpu.stat"), "usage_usec 10\n").unwrap();
    fs::write(rb_dir.join("memory.current"), "4096\n").unwrap();
    fs::write(rb_dir.join("memory.peak"), "8192\n").unwrap();
    let (rb_sock, rb_exit) = shared.sandbox_paths(rollback_job, attempt, epoch);
    let rb_rec = ActiveSandboxRecord {
        job_id: rollback_job,
        request_id: [0x44; 16],
        attempt,
        epoch,
        worker_id: 1,
        limits: JobLimits {
            cpu_millis: 1000,
            memory_mib: 128,
        },
        deadline_unix_ms: u64::MAX,
        control_socket_path: rb_sock,
        exit_journal_path: rb_exit,
        runtime: JobRuntime::Warden,
        is_image_build: false,
        process_pid: 0,
        process_start_ticks: 0,
    };
    shared.register_live_sandbox(
        rb_rec.clone(),
        Arc::new(SandboxControl::new()),
        PreemptionOutcome::Move,
        0,
        false,
        true,
    );
    shared.register_reattached_job_series(&rb_rec);
    let rb_fds = shared
        .job_series()
        .fds_for_live(rollback_job, attempt)
        .expect("re-attached nested guest cgroup must open FDs");
    let rb_weak = Arc::downgrade(&rb_fds);
    drop(rb_fds);
    assert!(rb_weak.upgrade().is_some());
    shared.rollback_reattached_in_memory(rollback_job);
    assert!(
        rb_weak.upgrade().is_none(),
        "rollback must drop held descriptors"
    );
    assert_eq!(
        shared.read_job_series(rollback_job, attempt, 0, u64::MAX),
        SeriesRead::Expired
    );
}
