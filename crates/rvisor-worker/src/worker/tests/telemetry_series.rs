use super::*;

#[test]
fn telemetry_loop_samples_fake_cgroup_into_series_and_retains_after_exit() {
    use crate::cgroup::job_cgroup_dir_name;
    use crate::job_series::{
        SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
        SeriesRead,
    };

    let tmp = TestTempDir::new("rvisor-unit-telemetry-series");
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

    let t0 = 1_700_000_000_000u64;
    let clock_ms = Arc::new(AtomicU64::new(t0));
    let clock_ref = Arc::clone(&clock_ms);
    let series_store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        Arc::new(move || clock_ref.load(Ordering::Acquire)),
    );

    let exact_job_id = JobId::new(3, 77);
    let sampled_job_id = JobId::new(3, 79);
    let bare_job_id = JobId::new(3, 78);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(2);

    // Pre-populate fake cgroup files before `after_spawn` (just as real cgroupfs
    // creates them when the cgroup directory is created) so held descriptors open
    // at registration: `exact_job_id` has writable `memory.peak`, `sampled_job_id`
    // has no `memory.peak`.
    let exact_cg_dir = cg_root.join(job_cgroup_dir_name(exact_job_id, attempt.0, epoch));
    fs::create_dir_all(&exact_cg_dir).unwrap();
    fs::write(exact_cg_dir.join("cpu.stat"), "usage_usec 0\n").unwrap();
    fs::write(exact_cg_dir.join("memory.current"), "0\n").unwrap();
    fs::write(
        exact_cg_dir.join("memory.peak"),
        format!("{}\n", 96 * 1024 * 1024u64),
    )
    .unwrap();

    let sampled_cg_dir = cg_root.join(job_cgroup_dir_name(sampled_job_id, attempt.0, epoch));
    fs::create_dir_all(&sampled_cg_dir).unwrap();
    fs::write(sampled_cg_dir.join("cpu.stat"), "usage_usec 0\n").unwrap();
    fs::write(sampled_cg_dir.join("memory.current"), "0\n").unwrap();

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    // Drive ticks deterministically via `request_immediate_telemetry` (no sleeps).
    shared_inner.telemetry_interval_ms = 0;
    shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
    shared_inner.job_series = series_store;
    shared_inner.job_lifecycle_hooks = vec![Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>];
    let shared = Arc::new(shared_inner);

    let (sock_path, exit_journal_path) = shared.sandbox_paths(exact_job_id, attempt, epoch);
    let (sampled_sock, sampled_exit) = shared.sandbox_paths(sampled_job_id, attempt, epoch);
    let (bare_sock, bare_exit) = shared.sandbox_paths(bare_job_id, attempt, epoch);
    let control = Arc::new(SandboxControl::new());
    let sampled_control = Arc::new(SandboxControl::new());
    let bare_control = Arc::new(SandboxControl::new());

    for (jid, req_byte, sp, ep, runtime, ctrl) in [
        (
            exact_job_id,
            0x11,
            sock_path.clone(),
            exit_journal_path.clone(),
            JobRuntime::Rvisor,
            Arc::clone(&control),
        ),
        (
            sampled_job_id,
            0x33,
            sampled_sock.clone(),
            sampled_exit.clone(),
            JobRuntime::Rvisor,
            Arc::clone(&sampled_control),
        ),
        (
            bare_job_id,
            0x22,
            bare_sock,
            bare_exit,
            JobRuntime::Bare,
            bare_control,
        ),
    ] {
        shared.register_live_sandbox(
            ActiveSandboxRecord {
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
                control_socket_path: sp,
                exit_journal_path: ep,
                runtime,
                is_image_build: false,
                process_pid: 0,
                process_start_ticks: 0,
            },
            ctrl,
            PreemptionOutcome::Move,
            0,
            false,
            runtime != JobRuntime::Bare,
        );
        shared
            .run_after_spawn_hooks(&JobSpawnContext {
                job_id: jid,
                tenant_id: 1,
                attempt,
                epoch,
                pid: 4240 + u32::from(req_byte),
                uid: 1000,
                cpu_millis: 1000,
                memory_mib: 128,
                runtime,
                is_prestarted_pool: false,
            })
            .expect("after_spawn");
    }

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

    let mut trigger_tick = || {
        shared.request_immediate_telemetry();
        let (_, msg) = read_worker_frame(&mut cp_server)
            .expect("read telemetry frame")
            .expect("expected TelemetryBatch");
        assert!(matches!(msg, WorkerMessage::TelemetryBatch(_)));
    };

    // Ticks at 1 s..9 s send telemetry batches without sampling or resetting memory.peak.
    for _ in 1..=9u64 {
        clock_ms.fetch_add(1_000, Ordering::AcqRel);
        trigger_tick();
    }
    assert_eq!(
        fs::read_to_string(exact_cg_dir.join("memory.peak")).unwrap(),
        format!("{}\n", 96 * 1024 * 1024u64),
        "memory.peak must not be sampled or reset before SERIES_POINT_INTERVAL elapses"
    );
    assert_eq!(
        shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );

    // At 10 s: first point sampled; exact job reads 96 MiB peak and writes "1" reset.
    clock_ms.fetch_add(1_000, Ordering::AcqRel);
    fs::write(
        exact_cg_dir.join("cpu.stat"),
        "usage_usec 2500000\nuser_usec 2500000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        exact_cg_dir.join("memory.current"),
        format!("{}\n", 32 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("cpu.stat"),
        "usage_usec 1000000\nuser_usec 1000000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("memory.current"),
        format!("{}\n", 80 * 1024 * 1024u64),
    )
    .unwrap();
    trigger_tick();
    assert!(
        fs::read_to_string(exact_cg_dir.join("memory.peak"))
            .unwrap()
            .starts_with('1'),
        "exact job must reset memory.peak through held descriptor"
    );

    // Next 10 s interval: ticks 11..19 do not sample; tick 20 samples once.
    fs::write(
        exact_cg_dir.join("memory.peak"),
        format!("{}\n", 48 * 1024 * 1024u64),
    )
    .unwrap();
    for _ in 11..=19u64 {
        clock_ms.fetch_add(1_000, Ordering::AcqRel);
        trigger_tick();
    }
    assert_eq!(
        fs::read_to_string(exact_cg_dir.join("memory.peak")).unwrap(),
        format!("{}\n", 48 * 1024 * 1024u64)
    );
    clock_ms.fetch_add(1_000, Ordering::AcqRel);
    fs::write(
        exact_cg_dir.join("cpu.stat"),
        "usage_usec 5000000\nuser_usec 5000000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        exact_cg_dir.join("memory.current"),
        format!("{}\n", 40 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("cpu.stat"),
        "usage_usec 2000000\nuser_usec 2000000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("memory.current"),
        format!("{}\n", 30 * 1024 * 1024u64),
    )
    .unwrap();
    trigger_tick();

    assert_eq!(
        shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 20_000],
                cpu_usec_total: vec![2_500_000, 5_000_000],
                memory_bytes: vec![32 * 1024 * 1024, 40 * 1024 * 1024],
                memory_peak_bytes: vec![96 * 1024 * 1024, 48 * 1024 * 1024],
            },
        }
    );
    assert_eq!(
        shared.read_job_series(sampled_job_id, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: true,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 20_000],
                cpu_usec_total: vec![1_000_000, 2_000_000],
                memory_bytes: vec![80 * 1024 * 1024, 30 * 1024 * 1024],
                memory_peak_bytes: vec![80 * 1024 * 1024, 80 * 1024 * 1024],
            },
        }
    );
    assert_eq!(
        shared.read_job_series(bare_job_id, attempt, 0, u64::MAX),
        SeriesRead::RuntimeHasNoCgroup
    );

    // Shut down the telemetry loop cleanly before exiting the jobs.
    {
        let mut wake = shared
            .telemetry_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        wake.shutdown = true;
    }
    shared.telemetry_cv.notify_all();
    tel_thread.join().unwrap();

    // Advance clock by 4 s, write final cgroup readings, and exit both jobs.
    clock_ms.fetch_add(4_000, Ordering::AcqRel);
    fs::write(
        exact_cg_dir.join("cpu.stat"),
        "usage_usec 5800000\nuser_usec 5800000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        exact_cg_dir.join("memory.current"),
        format!("{}\n", 44 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        exact_cg_dir.join("memory.peak"),
        format!("{}\n", 64 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("cpu.stat"),
        "usage_usec 2400000\nuser_usec 2400000\nsystem_usec 0\n",
    )
    .unwrap();
    fs::write(
        sampled_cg_dir.join("memory.current"),
        format!("{}\n", 50 * 1024 * 1024u64),
    )
    .unwrap();

    shared.record_sandbox_exit(
        &control,
        ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: exact_job_id,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch,
            attempt,
            exit_code: 0,
            exited_at_unix_ms: t0 + 24_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        &sock_path,
        &exit_journal_path,
    );
    shared.record_sandbox_exit(
        &sampled_control,
        ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: sampled_job_id,
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch,
            attempt,
            exit_code: 0,
            exited_at_unix_ms: t0 + 24_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        &sampled_sock,
        &sampled_exit,
    );

    // Cgroup teardown ran after the final sample was taken, and held FDs were dropped.
    assert_eq!(
        fs::read_to_string(exact_cg_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );
    assert!(
        shared
            .job_series()
            .fds_for_live(exact_job_id, attempt)
            .is_none()
    );
    assert_eq!(
        shared.read_job_series(exact_job_id, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 20_000, t0 + 24_000],
                cpu_usec_total: vec![2_500_000, 5_000_000, 5_800_000],
                memory_bytes: vec![32 * 1024 * 1024, 40 * 1024 * 1024, 44 * 1024 * 1024],
                memory_peak_bytes: vec![96 * 1024 * 1024, 48 * 1024 * 1024, 64 * 1024 * 1024],
            },
        }
    );
    assert_eq!(
        shared.read_job_series(sampled_job_id, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: true,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 20_000, t0 + 24_000],
                cpu_usec_total: vec![1_000_000, 2_000_000, 2_400_000],
                memory_bytes: vec![80 * 1024 * 1024, 30 * 1024 * 1024, 50 * 1024 * 1024],
                memory_peak_bytes: vec![80 * 1024 * 1024, 80 * 1024 * 1024, 50 * 1024 * 1024],
            },
        }
    );

    // Partial open (missing cpu.stat) holds no FDs, is never polled, and answers NeverSampled.
    let partial_job_id = JobId::new(3, 80);
    let partial_cg_dir = cg_root.join(job_cgroup_dir_name(partial_job_id, attempt.0, epoch));
    fs::create_dir_all(&partial_cg_dir).unwrap();
    fs::write(partial_cg_dir.join("memory.current"), "4096\n").unwrap();
    fs::write(partial_cg_dir.join("memory.peak"), "8192\n").unwrap();
    shared
        .run_after_spawn_hooks(&JobSpawnContext {
            job_id: partial_job_id,
            tenant_id: 1,
            attempt,
            epoch,
            pid: 4299,
            uid: 1000,
            cpu_millis: 1000,
            memory_mib: 128,
            runtime: JobRuntime::Rvisor,
            is_prestarted_pool: false,
        })
        .expect("after_spawn with partial cgroup files");
    assert!(
        shared
            .job_series()
            .fds_for_live(partial_job_id, attempt)
            .is_none(),
        "partial open must hold no FDs"
    );
    let mut due = Vec::new();
    shared
        .job_series()
        .collect_due_fds(clock_ms.load(Ordering::Acquire) + 60_000, &mut due);
    assert!(
        due.is_empty(),
        "partial open attempt must never be polled on ticks"
    );
    assert_eq!(
        shared.read_job_series(partial_job_id, attempt, 0, u64::MAX),
        SeriesRead::NeverSampled
    );
}
