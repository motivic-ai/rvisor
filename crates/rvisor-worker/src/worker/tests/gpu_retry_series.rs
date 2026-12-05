use super::*;

#[test]
fn gpu_retry_drops_live_series_fds_before_cgroup_teardown_and_reregisters() {
    use std::os::unix::fs::PermissionsExt;

    use rvisor_protocol::{BlobId, BlobTag, SpawnItem, SpawnMode, SpawnSource};
    use rvisor_warden_gpu::inventory::parse_gpu_uuid;
    use rvisor_warden_gpu::scrub::GpuSlotKey;

    use crate::cgroup::job_cgroup_dir_name;
    use crate::gpu_broker::{
        DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule, GpuBrokerConfig, GpuBrokerManager,
    };
    use crate::hooks::{GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter};
    use crate::job_series::{
        SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_POINT_INTERVAL, SeriesColumns,
        SeriesRead,
    };

    #[derive(Debug)]
    struct NoopDeviceCgroup(PathBuf);
    impl DeviceCgroupHandle for NoopDeviceCgroup {
        fn path(&self) -> &Path {
            &self.0
        }
        fn confine(&self, _cmd: &mut std::process::Command) -> io::Result<()> {
            Ok(())
        }
        fn kill(&self) -> io::Result<()> {
            Ok(())
        }
        fn remove(self: Box<Self>) -> io::Result<()> {
            let _ = fs::remove_dir_all(&self.0);
            Ok(())
        }
        fn into_path(self: Box<Self>) -> PathBuf {
            self.0
        }
    }

    #[derive(Debug)]
    struct NoopDeviceCgroupFactory;
    impl DeviceCgroupFactory for NoopDeviceCgroupFactory {
        fn create(
            &self,
            parent: &Path,
            name: &str,
            _rules: &[DeviceRule],
        ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
            let p = parent.join(name);
            fs::create_dir_all(&p)?;
            Ok(Box::new(NoopDeviceCgroup(p)))
        }
        fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
            Box::new(NoopDeviceCgroup(path))
        }
    }

    #[derive(Debug)]
    struct SingleSlotAdapter {
        slot: GpuSlotKey,
    }
    impl GpuScrubAdapter for SingleSlotAdapter {
        fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
            usize::from(eligible(&self.slot))
        }
        fn on_job_assign(&self, _job_id: JobId, _device_minors: &[u32]) -> Result<(), String> {
            Ok(())
        }
        fn acquire_clean_slots(
            &self,
            _job_id: JobId,
            count: u16,
            eligible: &dyn Fn(&GpuSlotKey) -> bool,
        ) -> Result<Vec<GpuSlotKey>, String> {
            assert!(eligible(&self.slot));
            assert_eq!(count, 1);
            Ok(vec![self.slot])
        }
        fn register_gpuio_broker(&self, _job_id: JobId, _broker_socket: PathBuf) {}
        fn on_job_cleanup(&self, job_id: JobId, _reason: GpuCleanupReason) -> GpuCleanupReport {
            GpuCleanupReport {
                job_id,
                slots_marked_dirty: 1,
                brokers_detached: 1,
            }
        }
        fn on_worker_drain(&self) -> usize {
            0
        }
    }

    struct BrokerGuard {
        mgr: Arc<GpuBrokerManager>,
        job_id: JobId,
    }
    impl Drop for BrokerGuard {
        fn drop(&mut self) {
            let _ = self.mgr.cleanup_job(self.job_id);
        }
    }

    struct SeriesOrderProbeHook {
        cg_root: PathBuf,
        shared_slot: Mutex<Option<std::sync::Weak<WorkerShared>>>,
        after_spawn_count: Mutex<usize>,
        fds_present_at_exit_hook: Mutex<Vec<bool>>,
    }
    impl JobLifecycleHook for SeriesOrderProbeHook {
        fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
            let dir = self
                .cg_root
                .join(job_cgroup_dir_name(ctx.job_id, ctx.attempt.0, ctx.epoch));
            fs::write(dir.join("cpu.stat"), "usage_usec 3000000\n")?;
            fs::write(
                dir.join("memory.current"),
                format!("{}\n", 24 * 1024 * 1024u64),
            )?;
            fs::write(
                dir.join("memory.peak"),
                format!("{}\n", 56 * 1024 * 1024u64),
            )?;
            *self.after_spawn_count.lock().unwrap() += 1;
            Ok(())
        }

        fn on_exit_committed(&self, job_id: JobId, attempt: u32, _epoch: PlacementEpoch) {
            let present = self
                .shared_slot
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|w| w.upgrade())
                .is_some_and(|s| {
                    s.job_series()
                        .fds_for_live(job_id, Attempt(attempt))
                        .is_some()
                });
            self.fds_present_at_exit_hook.lock().unwrap().push(present);
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-gpu-retry-series");
    let cg_root = tmp.0.join("cg-root");
    fs::create_dir_all(&cg_root).unwrap();
    fs::write(cg_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(cg_root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(cg_root.join("cgroup.procs"), "").unwrap();

    let sysfs = tmp.0.join("sysfs");
    let write_sysfs = |rel: &str, body: &str| {
        let p = sysfs.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };
    let uuid_str = "GPU-11111111-2222-3333-4444-555555555555";
    write_sysfs(
        "proc/devices",
        "Character devices:\n195 nvidia\n236 nvidia-uvm\n510 nvidia-caps\n\nBlock devices:\n",
    );
    write_sysfs(
        "proc/driver/nvidia/version",
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build\n",
    );
    write_sysfs(
        "proc/driver/nvidia/gpus/0000:01:00.0/information",
        &format!(
            "Model: \t\t NVIDIA H100 80GB HBM3\n\
             IRQ: \t\t 42\n\
             GPU UUID: \t {uuid_str}\n\
             Video BIOS: \t 96.00.89.00.01\n\
             Bus Type: \t PCIe\n\
             Bus Location: \t 0000:01:00.0\n\
             Device Minor: \t 0\n\
             GPU Excluded: \t No\n"
        ),
    );
    write_sysfs("sys/bus/pci/devices/0000:01:00.0/vendor", "0x10de\n");
    write_sysfs("sys/bus/pci/devices/0000:01:00.0/device", "0x2330\n");

    let broker_cgroups = tmp.0.join("broker-cg");
    let broker_state = tmp.0.join("broker-state");
    let driver_layer = tmp.0.join("driver-layer");
    fs::create_dir_all(&broker_cgroups).unwrap();
    fs::create_dir_all(&broker_state).unwrap();
    fs::create_dir_all(&driver_layer).unwrap();

    let broker_script = tmp.0.join("fake-broker.sh");
    fs::write(&broker_script, "#!/bin/sh\necho READY\nexec sleep 60\n").unwrap();
    fs::set_permissions(&broker_script, fs::Permissions::from_mode(0o755)).unwrap();

    let attempt_file = tmp.0.join("warden-attempt.txt");
    let test_exe = std::env::current_exe().expect("current_exe");
    let warden_script = tmp.0.join("fake-warden.sh");
    fs::write(
        &warden_script,
        format!(
            "#!/bin/sh\n\
             SOCK=\"\"\n\
             PREV=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
               PREV=\"$arg\"\n\
             done\n\
             export RVISOR_TEST_GPU_RETRY_SERIES_SOCKET=\"$SOCK\"\n\
             export RVISOR_TEST_GPU_RETRY_SERIES_ATTEMPT=\"{attempt}\"\n\
             exec \"{exe}\" --exact worker::tests::gpu_retry_series::gpu_retry_series_fake_warden_helper --nocapture\n",
            attempt = attempt_file.display(),
            exe = test_exe.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&warden_script, fs::Permissions::from_mode(0o755)).unwrap();

    let uid = crate::hooks::current_process_uid();
    let (broker_uid, broker_gid) = if uid == 0 { (65534, 65534) } else { (uid, uid) };
    let mut broker_cfg = GpuBrokerConfig::new(
        &broker_cgroups,
        &broker_state,
        &broker_script,
        broker_uid,
        broker_gid,
    );
    broker_cfg.sysfs_root = sysfs;
    broker_cfg.nvidia_driver_layer = Some(driver_layer);
    let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg,
        Arc::new(NoopDeviceCgroupFactory),
    ));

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
    let probe_hook = Arc::new(SeriesOrderProbeHook {
        cg_root: cg_root.clone(),
        shared_slot: Mutex::new(None),
        after_spawn_count: Mutex::new(0),
        fds_present_at_exit_hook: Mutex::new(Vec::new()),
    });

    let t0 = 1_760_000_000_000u64;
    let clock_ms = Arc::new(AtomicU64::new(t0));
    let clock_ref = Arc::clone(&clock_ms);
    let series_store = JobSeriesStore::with_config(
        true,
        SERIES_POINT_INTERVAL,
        SERIES_EXITED_RETENTION,
        SERIES_MAX_EXITED,
        Arc::new(move || clock_ref.load(Ordering::Acquire)),
    );

    let slot = GpuSlotKey::whole_gpu(0, parse_gpu_uuid(uuid_str).unwrap());
    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_script;
    shared_inner.cgroup_hook = Some(Arc::clone(&cg_hook));
    shared_inner.job_series = series_store;
    // Forward after_spawn: cg_hook creates dir, probe_hook writes fake files, then job_series opens FDs.
    // Reverse on_exit_committed: probe_hook checks FDs are gone BEFORE cg_hook removes the dir.
    shared_inner.job_lifecycle_hooks = vec![
        Arc::clone(&cg_hook) as Arc<dyn JobLifecycleHook>,
        Arc::clone(&probe_hook) as Arc<dyn JobLifecycleHook>,
    ];
    shared_inner.gpu_broker = Some(Arc::clone(&broker_mgr));
    shared_inner.hooks.gpu_cleanup = GpuCleanupHook::new(Arc::new(SingleSlotAdapter { slot }));
    let shared = Arc::new(shared_inner);
    *probe_hook.shared_slot.lock().unwrap() = Some(Arc::downgrade(&shared));

    let job_id = JobId::new(9, 1);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    let _broker_guard = BrokerGuard {
        mgr: Arc::clone(&broker_mgr),
        job_id,
    };

    let (sock_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
    let control = Arc::new(SandboxControl::new());
    shared.register_live_sandbox(
        ActiveSandboxRecord {
            job_id,
            request_id: [0x91; 16],
            attempt,
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 128,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: sock_path.clone(),
            exit_journal_path: exit_journal_path.clone(),
            runtime: JobRuntime::Warden,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        Arc::clone(&control),
        PreemptionOutcome::Terminate,
        0,
        true,
        false,
    );

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_client = TcpStream::connect(cp_listener.local_addr().unwrap()).unwrap();
    let (mut cp_server, _) = cp_listener.accept().unwrap();
    cp_server
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let reply_writer = Arc::new(FrameWriter::with_protocol_version(
        cp_client,
        PROTOCOL_VERSION,
    ));

    let item = SpawnItem {
        gpu_count: 1,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [0x91; 16],
        job_id,
        tenant_id: 1,
        attempt,
        epoch,
        limits: JobLimits {
            cpu_millis: 1000,
            memory_mib: 128,
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(BlobTag(1), [0xAB; 32]),
        },
        deadline_unix_ms: now_unix_ms() + 30_000,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    let spec = FreshLaunchSpec {
        item,
        worker_id: 1,
        correlation_id: 1,
        reply_writer,
        control: Arc::clone(&control),
        socket_path: sock_path,
        exit_journal_path,
        blob_dir: shared.blob_dir.clone(),
        pager_sock: None,
        runtime: JobRuntime::Warden,
        warden_bin: shared.warden_bin.clone(),
        inherit_warden_stdout: false,
        warden_protocol_version: PROTOCOL_VERSION,
        max_warden_protocol_version: PROTOCOL_VERSION,
        prestarted: None,
        console: None,
        job_dir: None,
        wait_for_guest_ready: false,
        vivid_cpu_tag: None,
    };
    let sup_handle = spawn_fresh_supervisor(Arc::clone(&shared), spec).expect("spawn");

    // Wait for Ready from the retried attempt.
    let (_, msg) = read_worker_frame(&mut cp_server)
        .expect("read ready frame")
        .expect("expected SpawnReadyEvent");
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    assert!(
        matches!(ev.outcome, ReadyOutcome::Ready { .. }),
        "expected Ready after GPU retry, got {:?}",
        ev.outcome
    );

    // Retried attempt must be registered with fresh live FDs and sample cleanly.
    assert!(
        shared.job_series().fds_for_live(job_id, attempt).is_some(),
        "restarted attempt must re-register live series descriptors"
    );
    clock_ms.fetch_add(10_000, Ordering::AcqRel);
    let mut due_fds = Vec::new();
    let mut samples_buf = Vec::new();
    shared.sample_job_series_round(&mut due_fds, &mut samples_buf);

    // Terminate cleanly and wait for supervisor exit.
    clock_ms.fetch_add(2_000, Ordering::AcqRel);
    let cg_dir = cg_root.join(job_cgroup_dir_name(job_id, attempt.0, epoch));
    fs::write(cg_dir.join("cpu.stat"), "usage_usec 3500000\n").unwrap();
    fs::write(
        cg_dir.join("memory.current"),
        format!("{}\n", 28 * 1024 * 1024u64),
    )
    .unwrap();
    fs::write(
        cg_dir.join("memory.peak"),
        format!("{}\n", 40 * 1024 * 1024u64),
    )
    .unwrap();
    let _ = control.request_terminate(1_000);
    sup_handle.join().unwrap();

    assert_eq!(*probe_hook.after_spawn_count.lock().unwrap(), 2);
    let fds_at_exit = probe_hook.fds_present_at_exit_hook.lock().unwrap().clone();
    assert_eq!(
        fds_at_exit,
        vec![false, false],
        "live series descriptors must be dropped BEFORE on_exit_committed on retry and exit"
    );
    assert_eq!(
        shared.read_job_series(job_id, attempt, 0, u64::MAX),
        SeriesRead::Points {
            epoch,
            interval_ms: 10_000,
            peaks_sampled: false,
            columns: SeriesColumns {
                t_unix_ms: vec![t0 + 10_000, t0 + 12_000],
                cpu_usec_total: vec![3_000_000, 3_500_000],
                memory_bytes: vec![24 * 1024 * 1024, 28 * 1024 * 1024],
                memory_peak_bytes: vec![56 * 1024 * 1024, 40 * 1024 * 1024],
            },
        }
    );
}

#[test]
fn gpu_retry_series_fake_warden_helper() {
    use std::os::unix::net::UnixListener;

    use rvisor_warden_control::RuntimeControlMessage;

    use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

    let Ok(sock_path) = std::env::var("RVISOR_TEST_GPU_RETRY_SERIES_SOCKET") else {
        return;
    };
    let attempt_file =
        std::env::var("RVISOR_TEST_GPU_RETRY_SERIES_ATTEMPT").expect("attempt file env");
    let attempt_num: u32 = fs::read_to_string(&attempt_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&attempt_file, format!("{attempt_num}\n")).expect("write attempt count");

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
    let (mut stream, _) = listener.accept().expect("accept worker");
    let mut reader = WardenFrameReader::new();
    let FrameRead::Frame(hdr, msg) = reader.read_next(&mut stream).expect("read start") else {
        panic!("expected StartColdBoot");
    };
    let RuntimeControlMessage::StartColdBoot(start) = msg else {
        panic!("expected StartColdBoot, got {msg:?}");
    };

    if attempt_num == 1 {
        // Drop socket after StartColdBoot so `after_spawn_ran == true` hits RetryableFailure.
        drop(stream);
        std::process::exit(1);
    }

    write_warden_frame(
        &mut stream,
        &RuntimeControlMessage::Ready,
        hdr.correlation_id,
    )
    .expect("send Ready");

    // Wait for Terminate from the test, then send clean Exited.
    loop {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, RuntimeControlMessage::Terminate { .. })) => {
                let rec = ExitRecord {
                    record_version: rvisor_protocol::RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Exited,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                let _ = write_warden_frame(&mut stream, &RuntimeControlMessage::Exited(rec), 0);
                break;
            }
            Ok(FrameRead::Timeout) => continue,
            _ => break,
        }
    }
}
