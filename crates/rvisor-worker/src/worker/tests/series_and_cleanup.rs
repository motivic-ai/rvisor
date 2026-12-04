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
             exec \"{exe}\" --exact worker::tests::vivid_and_monitor::gpu_retry_series_fake_warden_helper --nocapture\n",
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
            runtime: JobRuntime::Rvisor,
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
        runtime: JobRuntime::Rvisor,
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(BlobTag(1), [0xAB; 32]),
        },
        deadline_unix_ms: now_unix_ms() + 30_000,
        environment_id: 0,
        mesh_ids: [0; 4],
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
        runtime: JobRuntime::Rvisor,
        warden_bin: shared.warden_bin.clone(),
        inherit_warden_stdout: false,
        warden_protocol_version: PROTOCOL_VERSION,
        max_warden_protocol_version: PROTOCOL_VERSION,
        prestarted: None,
        console: None,
        job_dir: None,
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
fn spec_options_fake_warden_helper() {
    use std::os::unix::net::UnixListener;

    use rvisor_warden_control::WardenControlMessage;
    use rvisor_worker_switch::WardenShmNicHandle;

    use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame};

    let Ok(sock_path) = std::env::var("RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET") else {
        return;
    };
    if let Ok(pid_file) = std::env::var("RVISOR_TEST_SPEC_OPT_PID_FILE") {
        let _ = fs::write(&pid_file, format!("{}\n", std::process::id()));
    }
    let nic_sock = std::env::var("RVISOR_TEST_SPEC_OPT_NIC_SOCKET")
        .ok()
        .filter(|s| !s.is_empty());

    let hard_deadline = Instant::now() + Duration::from_secs(15);

    let nic_thread = nic_sock.map(|path| {
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind nic socket");
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while Instant::now() < hard_deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _handle = WardenShmNicHandle::attach_from_peer_default(&stream);
                        return _handle.ok();
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
            None
        })
    });

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind control socket");
    let (mut stream, _) = listener.accept().expect("accept control socket");
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut reader = WardenFrameReader::new();
    let mut started = None;
    while Instant::now() < hard_deadline {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::StartColdBoot(s))) => {
                started = Some((s.job_id, s.worker_id, s.epoch, s.attempt));
                break;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::StartFromManifest(s))) => {
                started = Some((s.job_id, s.worker_id, s.epoch, s.attempt));
                break;
            }
            Ok(FrameRead::Timeout) => continue,
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Eof) | Err(_) => return,
        }
    }
    let Some((job_id, worker_id, epoch, attempt)) = started else {
        return;
    };
    let _nic_guard = nic_thread.and_then(|t| t.join().ok().flatten());
    let _ = write_warden_frame(&mut stream, &WardenControlMessage::Ready, 1);

    while Instant::now() < hard_deadline {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Terminate(_))) => {
                let _ = write_warden_frame(
                    &mut stream,
                    &WardenControlMessage::Exited(ExitRecord {
                        record_version: rvisor_protocol::RECORD_VERSION,
                        job_id,
                        reason: ExitReason::Killed,
                        worker_id,
                        epoch,
                        attempt,
                        exit_code: 0,
                        exited_at_unix_ms: now_unix_ms(),
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    }),
                    2,
                );
                return;
            }
            Ok(FrameRead::Timeout) => continue,
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Eof) | Err(_) => return,
        }
    }
}

fn write_spec_options_warden_launcher(dir: &Path, name: &str, pid_file: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let test_exe = std::env::current_exe().expect("current_exe");
    let script = dir.join(format!("{name}.sh"));
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             SOCK=\"\"\n\
             NIC=\"\"\n\
             PREV=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
               if [ \"$PREV\" = \"--nic-socket\" ]; then NIC=\"$arg\"; fi\n\
               PREV=\"$arg\"\n\
             done\n\
             export RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET=\"$SOCK\"\n\
             export RVISOR_TEST_SPEC_OPT_NIC_SOCKET=\"$NIC\"\n\
             export RVISOR_TEST_SPEC_OPT_PID_FILE=\"{pid}\"\n\
             exec \"{exe}\" --exact worker::tests::series_and_cleanup::spec_options_fake_warden_helper --nocapture\n",
            pid = pid_file.display(),
            exe = test_exe.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn test_net_policy_bytes() -> (Vec<u8>, rvisor_worker_switch::EgressPolicy) {
    use std::net::Ipv4Addr;

    use rvisor_worker_switch::{CidrProto, CidrRule, IpCidr, NetPolicySpec, PortRange, RuleAction};

    let spec = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(198, 51, 100, 10), 32))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        ],
        domain_rules: Vec::new(),
    };
    let bytes = spec.encode().unwrap();
    let compiled = spec.compile();
    (bytes, compiled)
}

fn make_spec_options_launch(
    shared: &Arc<WorkerShared>,
    job_id: JobId,
    source: SpawnSource,
    mode: rvisor_protocol::SpawnMode,
    job_dir: Option<PathBuf>,
) -> (FreshLaunchSpec, Arc<SandboxControl>, TcpStream) {
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(1);
    let (socket_path, exit_journal_path) = shared.sandbox_paths(job_id, attempt, epoch);
    let runtime = if job_dir.is_some() {
        JobRuntime::Bare
    } else {
        JobRuntime::Rvisor
    };
    let control = Arc::new(SandboxControl::new());
    let req_id = [job_id.sequence as u8; 16];
    shared.register_live_sandbox(
        ActiveSandboxRecord {
            job_id,
            request_id: req_id,
            attempt,
            epoch,
            worker_id: 1,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 64,
            },
            deadline_unix_ms: now_unix_ms() + 30_000,
            control_socket_path: socket_path.clone(),
            exit_journal_path: exit_journal_path.clone(),
            runtime,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        Arc::clone(&control),
        PreemptionOutcome::Terminate,
        0,
        false,
        false,
    );

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_client = TcpStream::connect(cp_listener.local_addr().unwrap()).unwrap();
    let (cp_server, _) = cp_listener.accept().unwrap();
    cp_server
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let reply_writer = Arc::new(FrameWriter::with_protocol_version(
        cp_client,
        PROTOCOL_VERSION,
    ));

    let spec = FreshLaunchSpec {
        item: SpawnItem {
            request_id: req_id,
            job_id,
            tenant_id: 1,
            attempt,
            epoch,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 64,
            },
            mode,
            source,
            deadline_unix_ms: now_unix_ms() + 30_000,
            environment_id: 0,
            mesh_ids: [0; 4],
            runtime,
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
        },
        worker_id: 1,
        correlation_id: 1,
        reply_writer,
        control: Arc::clone(&control),
        socket_path,
        exit_journal_path,
        blob_dir: shared.blob_dir.clone(),
        runtime,
        warden_bin: shared.warden_bin.clone(),
        inherit_warden_stdout: false,
        warden_protocol_version: PROTOCOL_VERSION,
        max_warden_protocol_version: PROTOCOL_VERSION,
        prestarted: None,
        console: None,
        job_dir,
    };
    (spec, control, cp_server)
}

#[test]
fn cold_boot_spec_options_apply_net_policy_and_default_when_unset() {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use rvisor_blob::{
        BlobClass, BlobStore, BlobTag, ColdBootOptions, ColdBootSpec, HashAlgorithm, LocalDirStore,
    };
    use rvisor_protocol::SpawnMode;
    use rvisor_worker_switch::{EgressPolicy, IpCidr};

    use crate::net::{EgressUplinkMode, NetConfig};

    let tmp = TestTempDir::new("rvisor-unit-spec-opt-net");
    let pid_file = tmp.0.join("warden.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "ok-warden", &pid_file);

    let net_cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&net_cfg, 1, 0, [7; 32]).unwrap();
    let default_host_policy = EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
        IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0),
    ]);

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    shared_inner.net = Some(net);
    let shared = Arc::new(shared_inner);

    let store = LocalDirStore::open(&shared.blob_dir).unwrap();
    let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
    let (policy_bytes, expected_policy) = test_net_policy_bytes();
    assert_ne!(expected_policy.digest(), default_host_policy.digest());

    let (spec_with_policy, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: Some(policy_bytes),
                ..Default::default()
            },
        })
        .unwrap();
    let (spec_no_options, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions::default(),
        })
        .unwrap();

    // 1. Cold boot with policy bytes -> switch holds that job's compiled policy.
    let job_policy = JobId::new(1, 101);
    let (launch, control, mut cp) = make_spec_options_launch(
        &shared,
        job_policy,
        SpawnSource::ColdBoot {
            spec: spec_with_policy,
        },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    assert!(
        matches!(ev.outcome, ReadyOutcome::Ready { .. }),
        "expected Ready, got {:?}",
        ev.outcome
    );
    let state = shared
        .net()
        .unwrap()
        .switch()
        .export_sandbox_state(job_policy)
        .unwrap();
    assert_eq!(state.policy_digest, expected_policy.digest());
    let _ = control.request_terminate(1_000);
    handle.join().unwrap();
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);

    // 2. Cold boot with no options -> worker default policy.
    let job_default = JobId::new(1, 102);
    let (launch, control, mut cp) = make_spec_options_launch(
        &shared,
        job_default,
        SpawnSource::ColdBoot {
            spec: spec_no_options,
        },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    assert!(
        matches!(ev.outcome, ReadyOutcome::Ready { .. }),
        "expected Ready, got {:?}",
        ev.outcome
    );
    let state = shared
        .net()
        .unwrap()
        .switch()
        .export_sandbox_state(job_default)
        .unwrap();
    assert_eq!(state.policy_digest, default_host_policy.digest());
    let _ = control.request_terminate(1_000);
    handle.join().unwrap();
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);

    // 3. Start from a manifest carrying a non-zero spec blob -> same job policy.
    let job_resume = JobId::new(1, 103);
    let fake_manifest = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x44; 32],
    );
    let (launch, control, mut cp) = make_spec_options_launch(
        &shared,
        job_resume,
        SpawnSource::Manifest {
            manifest: fake_manifest,
            spec: spec_with_policy,
        },
        SpawnMode::Resume,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    assert!(
        matches!(ev.outcome, ReadyOutcome::Ready { .. }),
        "expected Ready, got {:?}",
        ev.outcome
    );
    let state = shared
        .net()
        .unwrap()
        .switch()
        .export_sandbox_state(job_resume)
        .unwrap();
    assert_eq!(state.policy_digest, expected_policy.digest());
    let _ = control.request_terminate(1_000);
    handle.join().unwrap();

    shared.net().unwrap().stop();
}

#[test]
fn spec_options_errors_fail_launch_without_block_pager_or_warden() {
    use std::net::Ipv4Addr;
    use std::os::unix::net::UnixListener;

    use rvisor_blob::{
        BlobClass, BlobStore, BlobTag, ColdBootOptions, ColdBootSpec, HashAlgorithm, LocalDirStore,
        format_key, hash_index,
    };
    use rvisor_protocol::SpawnMode;

    use crate::net::{EgressUplinkMode, NetConfig};
    use crate::supervisor::MAX_COLD_BOOT_SPEC_BYTES;

    let tmp = TestTempDir::new("rvisor-unit-spec-opt-err");
    let admin_sock = tmp.0.join("pager-admin.sock");
    let admin_listener = UnixListener::bind(&admin_sock).unwrap();
    admin_listener.set_nonblocking(true).unwrap();
    let pager_hook = Arc::new(PagerLifecycleHook::new(&admin_sock));

    let net_cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&net_cfg, 1, 0, [8; 32]).unwrap();

    let pid_file = tmp.0.join("warden.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "err-warden", &pid_file);

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    shared_inner.net = Some(net);
    shared_inner.job_lifecycle_hooks = vec![Arc::clone(&pager_hook) as Arc<dyn JobLifecycleHook>];
    let shared = Arc::new(shared_inner);

    let store = LocalDirStore::open(&shared.blob_dir).unwrap();
    let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();

    // 1. Invalid policy bytes: fails at net.attach, no egress block, no pager, warden killed.
    let (bad_policy_spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: Some(b"not-a-policy".to_vec()),
                ..Default::default()
            },
        })
        .unwrap();
    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 201),
        SpawnSource::ColdBoot {
            spec: bad_policy_spec,
        },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("invalid network policy"),
            "expected invalid policy message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "invalid policy must not contact pager"
    );
    let spawned_pid: u32 = fs::read_to_string(&pid_file)
        .expect("warden pid written")
        .trim()
        .parse()
        .unwrap();
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new(&format!("/proc/{spawned_pid}")).exists(),
        "warden pid {spawned_pid} must be killed and reaped"
    );
    let _ = fs::remove_file(&pid_file);

    // 2. Missing spec blob: fails before spawn, no egress block, no pager, no warden.
    let missing_spec = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xDD; 32],
    );
    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 202),
        SpawnSource::ColdBoot { spec: missing_spec },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("not found"),
            "expected missing spec message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(
        !pid_file.exists(),
        "missing spec blob must fail before spawning a warden"
    );

    // 3. Oversized spec blob: refused before reading whole, no block, no pager, no warden.
    let oversized_bytes = vec![0x5Au8; MAX_COLD_BOOT_SPEC_BYTES as usize + 1];
    let oversized_id = hash_index(&oversized_bytes);
    let oversized_path = shared.blob_dir.join(format_key(&oversized_id).unwrap());
    fs::create_dir_all(oversized_path.parent().unwrap()).unwrap();
    fs::write(&oversized_path, &oversized_bytes).unwrap();

    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 203),
        SpawnSource::ColdBoot { spec: oversized_id },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("exceeds maximum"),
            "expected oversized spec message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(
        !pid_file.exists(),
        "oversized spec blob must fail before spawning a warden"
    );

    // 4. Corrupt / undecodable spec blob whose bytes hash to spec_id: fails before spawn.
    let corrupt_bytes = b"not-a-valid-cold-boot-spec";
    let corrupt_id = hash_index(corrupt_bytes);
    let corrupt_path = shared.blob_dir.join(format_key(&corrupt_id).unwrap());
    fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_path, corrupt_bytes).unwrap();

    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 204),
        SpawnSource::ColdBoot { spec: corrupt_id },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("failed to decode spec blob"),
            "expected decode failure message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(
        !pid_file.exists(),
        "corrupt spec blob must fail before spawning a warden"
    );

    // 5. Digest mismatch: valid encoded ColdBootSpec bytes stored at a different spec_id path.
    let valid_spec_bytes = ColdBootSpec {
        image: elf_id,
        argv: vec!["/bin/app".into()],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    }
    .encode()
    .unwrap();
    let tampered_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xCC; 32],
    );
    assert_ne!(hash_index(&valid_spec_bytes), tampered_id);
    let tampered_path = shared.blob_dir.join(format_key(&tampered_id).unwrap());
    fs::create_dir_all(tampered_path.parent().unwrap()).unwrap();
    fs::write(&tampered_path, &valid_spec_bytes).unwrap();

    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 205),
        SpawnSource::ColdBoot { spec: tampered_id },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("digest mismatch"),
            "expected digest mismatch message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(shared.net().unwrap().switch().registered_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(
        !pid_file.exists(),
        "digest mismatch spec blob must fail before spawning a warden"
    );

    shared.net().unwrap().stop();
}

#[test]
fn worker_without_net_refuses_spec_with_net_policy() {
    use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::SpawnMode;

    let tmp = TestTempDir::new("rvisor-unit-no-net-policy");
    let pid_file = tmp.0.join("warden.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "no-net-warden", &pid_file);

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    let shared = Arc::new(shared_inner);

    let store = LocalDirStore::open(&shared.blob_dir).unwrap();
    let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
    let (policy_bytes, _) = test_net_policy_bytes();
    let (spec_id, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: Some(policy_bytes),
                ..Default::default()
            },
        })
        .unwrap();

    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 301),
        SpawnSource::ColdBoot { spec: spec_id },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    handle.join().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => {
            assert!(
                message.contains("net_policy") && message.contains("--net"),
                "expected --net refusal message, got: {message}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(!pid_file.exists());
}

#[test]
fn bare_job_does_not_read_spec_in_worker() {
    use std::net::Ipv4Addr;

    use rvisor_blob::{format_key, hash_index};
    use rvisor_protocol::SpawnMode;

    use crate::net::{EgressUplinkMode, NetConfig};
    use crate::supervisor::MAX_COLD_BOOT_SPEC_BYTES;

    let tmp = TestTempDir::new("rvisor-unit-bare-no-spec-read");
    let pid_file = tmp.0.join("bare.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "bare-stub", &pid_file);

    let net_cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&net_cfg, 1, 0, [9; 32]).unwrap();

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    shared_inner.net = Some(net);
    let shared = Arc::new(shared_inner);

    // Store an oversized spec blob that an `rvisor` job would reject before spawn.
    let oversized_bytes = vec![0x77u8; MAX_COLD_BOOT_SPEC_BYTES as usize + 1];
    let oversized_id = hash_index(&oversized_bytes);
    let oversized_path = shared.blob_dir.join(format_key(&oversized_id).unwrap());
    fs::create_dir_all(oversized_path.parent().unwrap()).unwrap();
    fs::write(&oversized_path, &oversized_bytes).unwrap();

    let job_id = JobId::new(1, 401);
    let (_, exit_journal_path) = shared.sandbox_paths(job_id, Attempt(1), PlacementEpoch(1));
    let bare_job_dir = crate::bare::job_dir(&exit_journal_path);
    fs::create_dir_all(&bare_job_dir).unwrap();

    let (launch, control, mut cp) = make_spec_options_launch(
        &shared,
        job_id,
        SpawnSource::Bare { spec: oversized_id },
        SpawnMode::Clone,
        Some(bare_job_dir),
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    assert!(
        matches!(ev.outcome, ReadyOutcome::Ready { .. }),
        "worker must leave spec reading to bare supervisor, got {:?}",
        ev.outcome
    );
    assert!(pid_file.exists(), "bare supervisor process must have run");
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);

    let _ = control.request_terminate(1_000);
    handle.join().unwrap();
    shared.net().unwrap().stop();
}

#[test]
fn fifo_at_spec_path_fails_launch_promptly_without_blocking() {
    use std::net::Ipv4Addr;
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    use rvisor_blob::{BlobClass, BlobTag, HashAlgorithm, format_key};
    use rvisor_protocol::SpawnMode;

    use crate::net::{EgressUplinkMode, NetConfig};

    let tmp = TestTempDir::new("rvisor-unit-spec-fifo");
    let admin_sock = tmp.0.join("pager-admin.sock");
    let admin_listener = UnixListener::bind(&admin_sock).unwrap();
    admin_listener.set_nonblocking(true).unwrap();
    let pager_hook = Arc::new(PagerLifecycleHook::new(&admin_sock));

    let net_cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&net_cfg, 1, 0, [10; 32]).unwrap();

    let pid_file = tmp.0.join("warden.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "fifo-warden", &pid_file);

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    shared_inner.net = Some(net);
    shared_inner.job_lifecycle_hooks = vec![Arc::clone(&pager_hook) as Arc<dyn JobLifecycleHook>];
    let shared = Arc::new(shared_inner);

    let fifo_spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xF1; 32],
    );
    let fifo_path = shared.blob_dir.join(format_key(&fifo_spec_id).unwrap());
    fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
    let status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("invoke mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");

    let (launch, _control, mut cp) = make_spec_options_launch(
        &shared,
        JobId::new(1, 501),
        SpawnSource::ColdBoot { spec: fifo_spec_id },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared), launch).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let msg = read_worker_frame(&mut cp).unwrap().unwrap().1;
        let _ = tx.send(msg);
    });

    let msg = match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(msg) => msg,
        Err(_) => {
            // Unblock a hung O_RDONLY open on the FIFO so teardown can finish cleanly.
            let unblock_path = fifo_path.clone();
            let _ = thread::spawn(move || {
                let _ = fs::OpenOptions::new().write(true).open(&unblock_path);
            });
            let _ = handle.join();
            let _ = reader.join();
            shared.net().unwrap().stop();
            panic!("launch hung on FIFO at spec path instead of failing promptly");
        }
    };
    handle.join().unwrap();
    reader.join().unwrap();

    let WorkerMessage::SpawnReadyEvent(ev) = msg else {
        panic!("expected SpawnReadyEvent, got {msg:?}");
    };
    match ev.outcome {
        ReadyOutcome::Failed { message, .. } => assert!(
            message.contains("not a regular file"),
            "expected non-regular-file message, got: {message}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(shared.net().unwrap().free_egress_block_count(), 1);
    assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(
        admin_listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert!(
        !pid_file.exists(),
        "FIFO at spec path must fail before spawning a warden"
    );

    shared.net().unwrap().stop();
}

#[test]
fn warden_spawn_and_pool_pass_net_policy_enforced_only_with_net() {
    use std::net::Ipv4Addr;
    use std::os::unix::fs::PermissionsExt;

    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::SpawnMode;

    use crate::net::{EgressUplinkMode, NetConfig};
    use crate::pool::{WardenPool, WardenPoolConfig};

    let tmp = TestTempDir::new("rvisor-unit-warden-net-args");
    let test_exe = std::env::current_exe().expect("current_exe");

    let write_arg_recording_warden = |name: &str, args_file: &Path, pid_file: &Path| {
        let script = tmp.0.join(format!("{name}.sh"));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > \"{args}.$$\"\n\
                 mv -f \"{args}.$$\" \"{args}\"\n\
                 SOCK=\"\"\n\
                 NIC=\"\"\n\
                 PREV=\"\"\n\
                 for arg in \"$@\"; do\n\
                   if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
                   if [ \"$PREV\" = \"--nic-socket\" ]; then NIC=\"$arg\"; fi\n\
                   PREV=\"$arg\"\n\
                 done\n\
                 export RVISOR_TEST_SPEC_OPT_CONTROL_SOCKET=\"$SOCK\"\n\
                 export RVISOR_TEST_SPEC_OPT_NIC_SOCKET=\"$NIC\"\n\
                 export RVISOR_TEST_SPEC_OPT_PID_FILE=\"{pid}\"\n\
                 exec \"{exe}\" --exact worker::tests::series_and_cleanup::spec_options_fake_warden_helper --nocapture\n",
                args = args_file.display(),
                pid = pid_file.display(),
                exe = test_exe.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    };

    // 1. Fresh launch WITH --net: passes both --nic-socket and --net-policy-enforced.
    let with_net_args_file = tmp.0.join("fresh-with-net.args");
    let with_net_pid = tmp.0.join("fresh-with-net.pid");
    let with_net_bin =
        write_arg_recording_warden("fresh-with-net", &with_net_args_file, &with_net_pid);
    let net_cfg = NetConfig {
        egress_uplink: EgressUplinkMode::Host,
        egress_blocks: vec![(Ipv4Addr::new(198, 51, 100, 1), 10_000, 64)],
        ..NetConfig::default()
    };
    let net = WorkerNet::start(&net_cfg, 1, 0, [11; 32]).unwrap();
    let mut shared_with_net = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_with_net.warden_bin = with_net_bin;
    shared_with_net.net = Some(net);
    let shared_with_net = Arc::new(shared_with_net);

    let store = LocalDirStore::open(&shared_with_net.blob_dir).unwrap();
    let (elf_id, _) = store.put_data(b"\x7fELF-test").unwrap();
    let (plain_spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    let (launch, control, mut cp) = make_spec_options_launch(
        &shared_with_net,
        JobId::new(1, 601),
        SpawnSource::ColdBoot { spec: plain_spec },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared_with_net), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    assert!(matches!(
        msg,
        WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            outcome: ReadyOutcome::Ready { .. },
            ..
        })
    ));
    let _ = control.request_terminate(1_000);
    handle.join().unwrap();
    shared_with_net.net().unwrap().stop();

    let fresh_with_net_args: Vec<String> = fs::read_to_string(&with_net_args_file)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert!(
        fresh_with_net_args.iter().any(|a| a == "--nic-socket"),
        "fresh launch with --net must pass --nic-socket: {fresh_with_net_args:?}"
    );
    assert!(
        fresh_with_net_args
            .iter()
            .any(|a| a == "--net-policy-enforced"),
        "fresh launch with --net must pass --net-policy-enforced: {fresh_with_net_args:?}"
    );

    // 2. Fresh launch WITHOUT --net: passes neither --nic-socket nor --net-policy-enforced.
    let no_net_args_file = tmp.0.join("fresh-no-net.args");
    let no_net_pid = tmp.0.join("fresh-no-net.pid");
    let no_net_bin = write_arg_recording_warden("fresh-no-net", &no_net_args_file, &no_net_pid);
    let mut shared_no_net = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_no_net.warden_bin = no_net_bin;
    let shared_no_net = Arc::new(shared_no_net);

    let (launch, control, mut cp) = make_spec_options_launch(
        &shared_no_net,
        JobId::new(1, 602),
        SpawnSource::ColdBoot { spec: plain_spec },
        SpawnMode::Clone,
        None,
    );
    let handle = spawn_fresh_supervisor(Arc::clone(&shared_no_net), launch).unwrap();
    let (_, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
    assert!(matches!(
        msg,
        WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            outcome: ReadyOutcome::Ready { .. },
            ..
        })
    ));
    let _ = control.request_terminate(1_000);
    handle.join().unwrap();

    let fresh_no_net_args: Vec<String> = fs::read_to_string(&no_net_args_file)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert!(
        !fresh_no_net_args.iter().any(|a| a == "--nic-socket"),
        "fresh launch without --net must not pass --nic-socket: {fresh_no_net_args:?}"
    );
    assert!(
        !fresh_no_net_args
            .iter()
            .any(|a| a == "--net-policy-enforced"),
        "fresh launch without --net must not pass --net-policy-enforced: {fresh_no_net_args:?}"
    );

    // 3. Pre-started pool WITH nic_socket=true and WITH nic_socket=false.
    for (nic_socket, label) in [(true, "pool-with-net"), (false, "pool-no-net")] {
        let pool_args_file = tmp.0.join(format!("{label}.args"));
        let pool_pid = tmp.0.join(format!("{label}.pid"));
        let pool_bin = write_arg_recording_warden(label, &pool_args_file, &pool_pid);
        let sock_dir = tmp.0.join(format!("{label}-socks"));
        fs::create_dir_all(&sock_dir).unwrap();
        let pool = WardenPool::start(WardenPoolConfig {
            target_size: 1,
            warden_bin: pool_bin,
            blob_dir: shared_no_net.blob_dir.clone(),
            socket_dir: sock_dir,
            inherit_stdout: false,
            nic_socket,
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let prestarted = loop {
            if let Some(p) = pool.try_acquire() {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "pool {label} never produced a warden"
            );
            thread::sleep(Duration::from_millis(10));
        };
        drop(prestarted);
        pool.shutdown();

        let pool_args: Vec<String> = fs::read_to_string(&pool_args_file)
            .unwrap()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(
            pool_args.iter().any(|a| a == "--nic-socket"),
            nic_socket,
            "{label}: --nic-socket mismatch in {pool_args:?}"
        );
        assert_eq!(
            pool_args.iter().any(|a| a == "--net-policy-enforced"),
            nic_socket,
            "{label}: --net-policy-enforced mismatch in {pool_args:?}"
        );
    }
}

fn make_outbox_record(
    job_id: JobId,
    attempt: u32,
    epoch: u64,
    reason: ExitReason,
    result: BlobId,
) -> (ExitOutboxKey, ExitOutboxRecord) {
    let key = (job_id, Attempt(attempt), PlacementEpoch(epoch));
    let rec = ExitOutboxRecord {
        record: ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            reason,
            worker_id: 1,
            epoch: PlacementEpoch(epoch),
            attempt: Attempt(attempt),
            exit_code: 0,
            exited_at_unix_ms: 1_000,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result,
    };
    (key, rec)
}

#[test]
fn exit_outbox_scheduler_sends_new_entries_once_without_resending_unacked() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();
    let mut total_sent = 0usize;

    for i in 1..=10u64 {
        let (k, r) = make_outbox_record(JobId::new(1, i), 1, 1, ExitReason::Exited, BlobId::ZERO);
        outbox.insert(k, r);
        let now = t0 + Duration::from_millis(i * 10);
        let (due, next_wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, now);
        assert_eq!(
            due.len(),
            1,
            "adding exit #{i} must send only the new exit, not re-send unacked exits"
        );
        assert_eq!(due[0].record.job_id, JobId::new(1, i));
        assert_eq!(
            next_wakeup,
            Some(t0 + Duration::from_millis(10) + EXIT_OUTBOX_RETRY_INTERVAL),
            "earliest wakeup must remain the oldest unacked entry's deadline"
        );
        total_sent += due.len();
    }
    assert_eq!(total_sent, 10);

    // Multiple simultaneously due entries must be returned in deterministic key order.
    let mut sched_order =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut unordered = HashMap::new();
    for &(id, attempt, epoch) in &[
        (JobId::new(1, 3), 1, 1),
        (JobId::new(1, 1), 2, 1),
        (JobId::new(1, 1), 1, 2),
        (JobId::new(1, 1), 1, 1),
        (JobId::new(1, 2), 1, 1),
    ] {
        let (k, r) = make_outbox_record(id, attempt, epoch, ExitReason::Exited, BlobId::ZERO);
        unordered.insert(k, r);
    }
    let (due, _) = sched_order.poll_due(&unordered, LeaseTerm(1), 0, t0);
    let keys: Vec<_> = due
        .iter()
        .map(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0))
        .collect();
    assert_eq!(
        keys,
        vec![
            (JobId::new(1, 1), 1, 1),
            (JobId::new(1, 1), 1, 2),
            (JobId::new(1, 1), 2, 1),
            (JobId::new(1, 2), 1, 1),
            (JobId::new(1, 3), 1, 1),
        ]
    );
}

#[test]
fn exit_outbox_scheduler_exponential_backoff_and_cap() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // Insert a second exit 100ms later; only exit 2 is due.
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k2, r2);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
    assert_eq!(due, vec![r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // 1ms before exit 1's first retry: nothing due.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(249));
    assert!(due.is_empty());
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(250)));

    // At +250ms: only exit 1 is due, and next wakeup is exit 2 at +350ms.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
    assert_eq!(due, vec![r1]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

    // Remove exit 2 so we can trace exit 1's exact backoff sequence:
    // 250ms (already fired) -> +500ms (750) -> +1s (1750) -> +2s (3750) -> +4s (7750) -> +4s (11750).
    outbox.remove(&k2);
    let expected_fire_ms = [750u64, 1_750, 3_750, 7_750, 11_750];
    let expected_next_ms = [1_750u64, 3_750, 7_750, 11_750, 15_750];
    for (&fire_ms, &next_ms) in expected_fire_ms.iter().zip(expected_next_ms.iter()) {
        let (due_before, wakeup_before) = sched.poll_due(
            &outbox,
            LeaseTerm(1),
            0,
            t0 + Duration::from_millis(fire_ms - 1),
        );
        assert!(
            due_before.is_empty(),
            "must not fire early at {fire_ms}-1ms"
        );
        assert_eq!(wakeup_before, Some(t0 + Duration::from_millis(fire_ms)));

        let (due_at, wakeup_at) = sched.poll_due(
            &outbox,
            LeaseTerm(1),
            0,
            t0 + Duration::from_millis(fire_ms),
        );
        assert_eq!(due_at, vec![r1], "must fire at {fire_ms}ms");
        assert_eq!(wakeup_at, Some(t0 + Duration::from_millis(next_ms)));
    }
}

#[test]
fn exit_outbox_scheduler_rewrite_in_place_sends_immediately_and_resets_backoff() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let manifest = BlobId::new(BlobTag(1), [0xAB; 32]);
    let (k1, r1_moved) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Moved, manifest);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1_moved);
    outbox.insert(k2, r2);

    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1_moved, r2]);

    // Advance both entries through 2 retries so next retry is 1s away (at +1750ms).
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(250));
    assert_eq!(due, vec![r1_moved, r2]);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(750));
    assert_eq!(due, vec![r1_moved, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_750)));

    // Rewrite k1 in place from Moved -> Killed at +800ms.
    let (_, r1_killed) =
        make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Killed, BlobId::ZERO);
    outbox.insert(k1, r1_killed);

    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(800));
    assert_eq!(
        due,
        vec![r1_killed],
        "rewritten entry must be sent immediately without re-sending unrelated entry"
    );
    assert_eq!(
        wakeup,
        Some(t0 + Duration::from_millis(1_050)),
        "rewritten entry must reset backoff to initial 250ms"
    );

    // Confirm k1 retries at +1050ms while k2 is still waiting until +1750ms.
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_049));
    assert!(due.is_empty());
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(1_050));
    assert_eq!(due, vec![r1_killed]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(1_550)));
}

#[test]
fn exit_outbox_scheduler_lease_term_and_flush_gen_reset_schedule() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    outbox.insert(k2, r2);

    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    assert_eq!(due, vec![r1, r2]);

    // Same lease term & flush_gen shortly after: nothing due.
    let (due, _) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(10));
    assert!(due.is_empty());

    // Lease term advances -> all pending entries immediately due with fresh backoff.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(2), 0, t0 + Duration::from_millis(20));
    assert_eq!(due, vec![r1, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(270)));

    // Explicit flush_gen bump (drain / reclaim) -> all pending entries immediately due.
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(2), 1, t0 + Duration::from_millis(30));
    assert_eq!(due, vec![r1, r2]);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(280)));
}

#[test]
fn exit_outbox_scheduler_prunes_acked_entries() {
    let mut sched =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    let mut outbox = HashMap::new();
    let t0 = Instant::now();

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);
    outbox.insert(k1, r1);
    let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0);
    outbox.insert(k2, r2);
    let _ = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(100));
    assert_eq!(sched.tracked_len(), 2);

    // Ack k1: pruned from scheduler, next wakeup becomes k2's deadline (+350ms).
    outbox.remove(&k1);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(120));
    assert!(due.is_empty());
    assert_eq!(sched.tracked_len(), 1);
    assert_eq!(wakeup, Some(t0 + Duration::from_millis(350)));

    // Ack k2: scheduler becomes completely empty and next_wakeup is None.
    outbox.remove(&k2);
    let (due, wakeup) = sched.poll_due(&outbox, LeaseTerm(1), 0, t0 + Duration::from_millis(130));
    assert!(due.is_empty());
    assert_eq!(sched.tracked_len(), 0);
    assert_eq!(wakeup, None);
}

#[test]
fn exit_outbox_flusher_live_no_resend_on_new_exit_and_resends_on_lease_term_and_reconnect() {
    let tmp = TestTempDir::new("rvisor-unit-outbox-flusher");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client1 = TcpStream::connect(addr).unwrap();
    let (mut server1, _) = listener.accept().unwrap();
    server1
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let writer1 = Arc::new(FrameWriter::with_protocol_version(
        client1,
        PROTOCOL_VERSION,
    ));

    let flusher1 = thread::spawn({
        let shared = Arc::clone(&shared);
        let writer = Arc::clone(&writer1);
        move || run_exit_outbox_flusher(shared, writer)
    });

    let (k1, r1) = make_outbox_record(JobId::new(1, 1), 1, 1, ExitReason::Exited, BlobId::ZERO);
    let (k2, r2) = make_outbox_record(JobId::new(1, 2), 1, 1, ExitReason::Exited, BlobId::ZERO);

    // 1. Enqueue exit 1 (unacked) -> receive exactly exit 1.
    {
        let mut state = shared.state.lock().unwrap();
        state.exit_outbox.insert(k1, r1);
    }
    shared.outbox_cv.notify_all();
    let (_, msg1) = read_worker_frame(&mut server1).unwrap().unwrap();
    match msg1 {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(1));
            assert_eq!(rep.record.job_id, JobId::new(1, 1));
        }
        other => panic!("expected ExitReport for job 1, got {other:?}"),
    }

    // 2. Enqueue exit 2 immediately while exit 1 is still unacked ->
    //    must receive ONLY exit 2, NOT a duplicate exit 1.
    {
        let mut state = shared.state.lock().unwrap();
        state.exit_outbox.insert(k2, r2);
    }
    shared.outbox_cv.notify_all();
    let (_, msg2) = read_worker_frame(&mut server1).unwrap().unwrap();
    match msg2 {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.lease_term, LeaseTerm(1));
            assert_eq!(rep.record.job_id, JobId::new(1, 2));
        }
        other => panic!("expected ExitReport for job 2, got {other:?}"),
    }

    // Verify no extra frame arrived within 80ms (well under the 250ms retry interval).
    server1
        .set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let extra = read_worker_frame(&mut server1);
    assert!(
        matches!(
            extra,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut
        ),
        "must not re-send exit 1 when exit 2 arrives, got {extra:?}"
    );

    // 3. Advance lease_term -> flusher must immediately re-send BOTH exits under LeaseTerm(2).
    server1
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    {
        let mut state = shared.state.lock().unwrap();
        state.lease_term = LeaseTerm(2);
    }
    shared.outbox_cv.notify_all();
    let mut resent = Vec::new();
    for _ in 0..2 {
        let (_, msg) = read_worker_frame(&mut server1).unwrap().unwrap();
        match msg {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                resent.push(rep.record.job_id);
            }
            other => panic!("expected ExitReport after lease term bump, got {other:?}"),
        }
    }
    assert_eq!(resent, vec![JobId::new(1, 1), JobId::new(1, 2)]);

    // 4. Simulate reconnect: close connection 1 so flusher 1 exits on next send/shutdown,
    //    then spawn a new flusher on connection 2 -> must immediately send BOTH unacked exits.
    writer1.shutdown();
    drop(server1);
    {
        let mut state = shared.state.lock().unwrap();
        state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
    }
    shared.outbox_cv.notify_all();
    flusher1.join().unwrap();

    let client2 = TcpStream::connect(addr).unwrap();
    let (mut server2, _) = listener.accept().unwrap();
    server2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let writer2 = Arc::new(FrameWriter::with_protocol_version(
        client2,
        PROTOCOL_VERSION,
    ));
    let flusher2 = thread::spawn({
        let shared = Arc::clone(&shared);
        let writer = Arc::clone(&writer2);
        move || run_exit_outbox_flusher(shared, writer)
    });

    let mut reconnected = Vec::new();
    for _ in 0..2 {
        let (_, msg) = read_worker_frame(&mut server2).unwrap().unwrap();
        match msg {
            WorkerMessage::ExitReport(rep) => {
                assert_eq!(rep.lease_term, LeaseTerm(2));
                reconnected.push(rep.record.job_id);
            }
            other => panic!("expected ExitReport after reconnect, got {other:?}"),
        }
    }
    assert_eq!(reconnected, vec![JobId::new(1, 1), JobId::new(1, 2)]);

    // Clean shutdown.
    shared.shutdown.store(true, Ordering::Release);
    {
        let mut state = shared.state.lock().unwrap();
        state.shutdown = true;
    }
    shared.outbox_cv.notify_all();
    writer2.shutdown();
    flusher2.join().unwrap();
}

#[test]
fn inbound_peer_authorized_enforces_mtls_spiffe_role_matrix() {
    let tmp = TestTempDir::new("rvisor-worker-mtls-authz");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );

    let term_req = TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        grace_ms: 100,
    };
    let term = WorkerMessage::TerminateRequest(term_req);
    let auth_term = WorkerMessage::AuthenticatedTerminateRequest(
        rvisor_protocol::AuthenticatedTerminateRequest {
            req: term_req,
            auth: [0u8; 32],
        },
    );
    let snap_req = SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        mode: rvisor_protocol::SnapshotMode::Fork,
        parts: rvisor_protocol::SnapshotParts::FILESYSTEM,
    };
    let snap = WorkerMessage::SnapshotRequest(snap_req);
    let auth_snap = WorkerMessage::AuthenticatedSnapshotRequest(
        rvisor_protocol::AuthenticatedSnapshotRequest {
            req: snap_req,
            auth: [0u8; 32],
        },
    );
    let exec = WorkerMessage::ExecRequest(rvisor_protocol::WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        request_id: [0; 16],
        issued_unix_ms: 1,
        exec: rvisor_protocol::WardenExec {
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 1000,
        },
        auth: [0u8; 32],
    });
    let console_attach = WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        offset: 0,
        auth: [0u8; 32],
    });
    let console_read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id: JobId::new(0, 1),
        epoch: PlacementEpoch(1),
        offset: 0,
        max_len: 64,
        auth: [0u8; 32],
    });

    let control_msgs = [&term, &auth_term, &snap, &auth_snap, &exec];
    let console_msgs = [&console_attach, &console_read];

    for role in [SvidRoleKind::Api, SvidRoleKind::Scheduler] {
        for msg in control_msgs.iter().chain(console_msgs.iter()) {
            assert!(
                shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                "{role:?} must be authorized for {msg:?}"
            );
        }
    }
    for msg in &console_msgs {
        assert!(
            shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
            "Edge must be authorized for {msg:?}"
        );
    }
    for msg in &control_msgs {
        assert!(
            !shared.inbound_peer_authorized(Peer::Mtls(SvidRoleKind::Edge), None, msg),
            "Edge must be denied {msg:?}"
        );
    }
    for role in [
        SvidRoleKind::Worker,
        SvidRoleKind::Log,
        SvidRoleKind::Autoscaler,
    ] {
        for msg in control_msgs.iter().chain(console_msgs.iter()) {
            assert!(
                !shared.inbound_peer_authorized(Peer::Mtls(role), None, msg),
                "{role:?} must be denied {msg:?}"
            );
        }
    }
}

#[test]
fn remove_job_dir_removes_nested_tree_and_never_follows_dir_symlinks() {
    let tmp = TestTempDir::new("rvisor-2552-nested-symlink");
    let outside = tmp.0.join("outside");
    let job_dir = tmp.0.join("s-1-1-1.d");
    fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("keep.txt");
    fs::write(&sentinel, b"must survive").unwrap();

    fs::create_dir_all(job_dir.join("a/b/c")).unwrap();
    fs::write(job_dir.join("top.txt"), b"top").unwrap();
    fs::write(job_dir.join("a/b/c/deep.txt"), b"deep").unwrap();
    std::os::unix::fs::symlink(&outside, job_dir.join("a/link-out")).unwrap();

    remove_job_dir(&job_dir);
    assert!(!job_dir.exists(), "job_dir should be fully removed");
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"must survive",
        "symlink target outside job_dir must remain untouched"
    );
}

#[test]
fn remove_job_dir_skips_mount_on_root_and_nested_mount_and_logs() {
    let tmp = TestTempDir::new("rvisor-2552-mount-boundary");

    // 1. Mount directly on `job_dir`: must not descend or delete any file inside it.
    let root_mnt = tmp.0.join("s-1-2-1.d");
    fs::create_dir_all(root_mnt.join("sub")).unwrap();
    fs::write(root_mnt.join("keep.txt"), b"root-mount-data").unwrap();
    fs::write(root_mnt.join("sub/nested.txt"), b"nested-data").unwrap();
    let mut log = Vec::new();
    let left =
        remove_dir_same_mount_with(&root_mnt, &mut log, &|p| p == root_mnt.as_path()).unwrap();
    assert!(left, "root mount must report left_any=true");
    assert_eq!(
        fs::read(root_mnt.join("keep.txt")).unwrap(),
        b"root-mount-data"
    );
    assert_eq!(
        fs::read(root_mnt.join("sub/nested.txt")).unwrap(),
        b"nested-data"
    );
    let log_str = String::from_utf8(log).unwrap();
    assert!(
        log_str.contains(&root_mnt.display().to_string()),
        "expected log to name skipped root mount, got: {log_str}"
    );

    // 2. Nested mount at `job_dir/mnt`: siblings are cleaned, mounted subtree stays intact.
    let job_dir = tmp.0.join("s-1-3-1.d");
    let nested_mnt = job_dir.join("mnt");
    fs::create_dir_all(job_dir.join("clean-sub")).unwrap();
    fs::write(job_dir.join("sibling.txt"), b"delete-me").unwrap();
    fs::write(job_dir.join("clean-sub/file.txt"), b"delete-me").unwrap();
    fs::create_dir_all(nested_mnt.join("inner")).unwrap();
    fs::write(nested_mnt.join("protected.txt"), b"mount-data").unwrap();
    fs::write(nested_mnt.join("inner/deep.txt"), b"deep-mount-data").unwrap();

    let mut log2 = Vec::new();
    let left2 =
        remove_dir_same_mount_with(&job_dir, &mut log2, &|p| p == nested_mnt.as_path()).unwrap();
    assert!(left2, "nested mount must report left_any=true");
    assert!(!job_dir.join("sibling.txt").exists());
    assert!(!job_dir.join("clean-sub").exists());
    assert_eq!(
        fs::read(nested_mnt.join("protected.txt")).unwrap(),
        b"mount-data"
    );
    assert_eq!(
        fs::read(nested_mnt.join("inner/deep.txt")).unwrap(),
        b"deep-mount-data"
    );
    let log2_str = String::from_utf8(log2).unwrap();
    assert!(
        log2_str.contains(&nested_mnt.display().to_string()),
        "expected log to name skipped nested mount, got: {log2_str}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn remove_job_dir_bind_mount_helper_2552() {
    let Ok(target) = std::env::var("RVISOR_TEST_2552_REMOVE_TARGET") else {
        return;
    };
    remove_job_dir(Path::new(&target));
}

#[cfg(target_os = "linux")]
#[test]
fn remove_job_dir_respects_real_linux_bind_mount() {
    let probe = std::process::Command::new("unshare")
        .args(["-r", "-m", "true"])
        .status();
    if !matches!(probe, Ok(s) if s.success()) {
        eprintln!("skipping real bind-mount test: unprivileged user+mount namespace unavailable");
        return;
    }

    let tmp = TestTempDir::new("rvisor-2552-real-bind");
    let backing = tmp.0.join("backing");
    fs::create_dir_all(&backing).unwrap();
    fs::write(backing.join("precious.txt"), b"never-delete").unwrap();

    let exe = std::env::current_exe().expect("current_exe");

    // 1. Bind mount directly ON job_dir (same filesystem, different mnt_id via statx).
    let root_job = tmp.0.join("s-1-a-1.d");
    fs::create_dir_all(&root_job).unwrap();
    let status = std::process::Command::new("unshare")
        .args([
            "-r",
            "-m",
            "sh",
            "-c",
            r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$2" "$3" --exact worker::tests::series_and_cleanup::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
            "sh",
        ])
        .arg(&backing)
        .arg(&root_job)
        .arg(&exe)
        .status()
        .expect("run unshare root bind mount test");
    assert!(
        status.success(),
        "root bind mount helper failed: {status:?}"
    );
    assert_eq!(
        fs::read(backing.join("precious.txt")).unwrap(),
        b"never-delete",
        "remove_job_dir emptied a bind mount placed on job_dir itself"
    );

    // 2. Bind mount INSIDE job_dir/mnt: sibling removed, bind-mounted backing untouched.
    let nested_job = tmp.0.join("s-1-b-1.d");
    let nested_mnt = nested_job.join("mnt");
    fs::create_dir_all(&nested_mnt).unwrap();
    fs::write(nested_job.join("sibling.txt"), b"remove-me").unwrap();
    let status2 = std::process::Command::new("unshare")
        .args([
            "-r",
            "-m",
            "sh",
            "-c",
            r#"set -eu; mount --bind "$1" "$2"; RVISOR_TEST_2552_REMOVE_TARGET="$3" "$4" --exact worker::tests::series_and_cleanup::remove_job_dir_bind_mount_helper_2552 --nocapture"#,
            "sh",
        ])
        .arg(&backing)
        .arg(&nested_mnt)
        .arg(&nested_job)
        .arg(&exe)
        .status()
        .expect("run unshare nested bind mount test");
    assert!(
        status2.success(),
        "nested bind mount helper failed: {status2:?}"
    );
    assert!(
        !nested_job.join("sibling.txt").exists(),
        "sibling outside bind mount should be removed"
    );
    assert_eq!(
        fs::read(backing.join("precious.txt")).unwrap(),
        b"never-delete",
        "remove_job_dir emptied a bind mount nested inside job_dir"
    );
}
