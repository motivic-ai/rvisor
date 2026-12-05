use super::*;

#[test]
fn spec_options_fake_warden_helper() {
    use std::os::unix::net::UnixListener;

    use rvisor_warden_control::RuntimeControlMessage;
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
            Ok(FrameRead::Frame(_, RuntimeControlMessage::StartColdBoot(s))) => {
                started = Some((s.job_id, s.worker_id, s.epoch, s.attempt));
                break;
            }
            Ok(FrameRead::Frame(_, RuntimeControlMessage::StartFromManifest(s))) => {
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
    let _ = write_warden_frame(&mut stream, &RuntimeControlMessage::Ready, 1);

    while Instant::now() < hard_deadline {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, RuntimeControlMessage::Terminate(_))) => {
                let _ = write_warden_frame(
                    &mut stream,
                    &RuntimeControlMessage::Exited(ExitRecord {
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

pub(super) fn write_spec_options_warden_launcher(
    dir: &Path,
    name: &str,
    pid_file: &Path,
) -> PathBuf {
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
             exec \"{exe}\" --exact worker::tests::spec_options::spec_options_fake_warden_helper --nocapture\n",
            pid = pid_file.display(),
            exe = test_exe.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

pub(super) fn test_net_policy_bytes() -> (Vec<u8>, rvisor_worker_switch::EgressPolicy) {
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

pub(super) fn make_spec_options_launch(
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
        JobRuntime::Warden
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
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        },
        worker_id: 1,
        correlation_id: 1,
        reply_writer,
        control: Arc::clone(&control),
        socket_path,
        exit_journal_path,
        blob_dir: shared.blob_dir.clone(),
        pager_sock: None,
        runtime,
        warden_bin: shared.warden_bin.clone(),
        inherit_warden_stdout: false,
        warden_protocol_version: PROTOCOL_VERSION,
        max_warden_protocol_version: PROTOCOL_VERSION,
        prestarted: None,
        console: None,
        job_dir,
        wait_for_guest_ready: false,
        vivid_cpu_tag: None,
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
                 exec \"{exe}\" --exact worker::tests::spec_options::spec_options_fake_warden_helper --nocapture\n",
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
            pager_sock: None,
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

#[test]
fn cold_boot_bucket_mounts_stage_grants_on_pager_hook_and_fail_closed() {
    use rvisor_blob::{
        BlobStore, BucketMountSpec, ColdBootOptions, ColdBootSpec, LocalDirStore, MemoryStore,
    };
    use rvisor_protocol::SpawnMode;
    use rvisor_worker_pager::{PagerConfig, PagerDaemon};

    use crate::bucket_mounts::{
        BucketCredentialResolver, CloudBucketCredentials, StaticBucketCredentialResolver,
    };

    let tmp = TestTempDir::new("rvisor-unit-spec-opt-buckets");
    let cache_dir = tmp.0.join("pager-cache");
    let admin_sock = tmp.0.join("pager-admin.sock");
    let pid_file = tmp.0.join("warden.pid");
    let warden_bin = write_spec_options_warden_launcher(&tmp.0, "bucket-warden", &pid_file);

    let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), Arc::new(MemoryStore::new()))
        .expect("start PagerDaemon");
    daemon
        .bind_admin_unix(&admin_sock)
        .expect("bind pager admin socket");

    let pager_hook = Arc::new(PagerLifecycleHook::new(&admin_sock));
    let resolver = Arc::new(StaticBucketCredentialResolver::new().with_credentials(
        1,
        "aws-ro",
        CloudBucketCredentials::new("AKIA_TEST_KEY", "SECRET_TEST_KEY"),
    ));

    let mut shared_inner = Arc::try_unwrap(make_test_shared(
        &tmp,
        test_worker_state(60_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    shared_inner.warden_bin = warden_bin;
    shared_inner.pager_hook = Some(Arc::clone(&pager_hook));
    shared_inner.bucket_credential_resolver =
        Some(Arc::clone(&resolver) as Arc<dyn BucketCredentialResolver>);
    shared_inner.job_lifecycle_hooks = vec![Arc::clone(&pager_hook) as Arc<dyn JobLifecycleHook>];
    let shared = Arc::new(shared_inner);

    let store = LocalDirStore::open(&shared.blob_dir).unwrap();
    let (elf_id, _) = store.put_data(b"\x7fELF-bucket-test").unwrap();

    // 1. Valid authenticated + anonymous bucket mounts -> resolved, staged on PagerLifecycleHook,
    //    registered with PagerDaemon before StartColdBoot, and cleared on exit.
    let (spec_ok, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                bucket_mounts: vec![
                    BucketMountSpec {
                        mount_path: "/data".into(),
                        uri: "s3://ml-weights/llama".into(),
                        read_only: true,
                        secret_name: Some("aws-ro".into()),
                        endpoint: Some("http://127.0.0.1:9000".into()),
                        region: Some("us-east-1".into()),
                    },
                    BucketMountSpec {
                        mount_path: "/public".into(),
                        uri: "gs://public-datasets/v1".into(),
                        read_only: true,
                        secret_name: None,
                        endpoint: None,
                        region: None,
                    },
                ],
                ..ColdBootOptions::default()
            },
        })
        .unwrap();

    let job_ok = JobId::new(1, 301);
    let (launch, control, mut cp) = make_spec_options_launch(
        &shared,
        job_ok,
        SpawnSource::ColdBoot { spec: spec_ok },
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
    assert_eq!(pager_hook.tracked_count(), 1);
    assert_eq!(pager_hook.staged_grant_count(job_ok), 0);

    let _ = control.request_terminate(1_000);
    handle.join().unwrap();
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(pager_hook.staged_grant_count(job_ok), 0);

    // 2. Missing secret in bucket_mounts -> fails closed before spawning warden or registering.
    let (spec_missing_secret, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/app".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                bucket_mounts: vec![BucketMountSpec {
                    mount_path: "/secret-data".into(),
                    uri: "s3://private-bucket/prefix".into(),
                    read_only: true,
                    secret_name: Some("missing-secret".into()),
                    endpoint: None,
                    region: None,
                }],
                ..ColdBootOptions::default()
            },
        })
        .unwrap();

    let job_bad = JobId::new(1, 302);
    let (launch_bad, _control_bad, mut cp_bad) = make_spec_options_launch(
        &shared,
        job_bad,
        SpawnSource::ColdBoot {
            spec: spec_missing_secret,
        },
        SpawnMode::Clone,
        None,
    );
    let handle_bad = spawn_fresh_supervisor(Arc::clone(&shared), launch_bad).unwrap();
    let (_, msg_bad) = read_worker_frame(&mut cp_bad).unwrap().unwrap();
    let WorkerMessage::SpawnReadyEvent(ev_bad) = msg_bad else {
        panic!("expected SpawnReadyEvent, got {msg_bad:?}");
    };
    assert!(
        matches!(ev_bad.outcome, ReadyOutcome::Failed { .. }),
        "expected Failed for missing bucket secret, got {:?}",
        ev_bad.outcome
    );
    handle_bad.join().unwrap();
    assert_eq!(pager_hook.tracked_count(), 0);
    assert_eq!(pager_hook.staged_grant_count(job_bad), 0);
}
