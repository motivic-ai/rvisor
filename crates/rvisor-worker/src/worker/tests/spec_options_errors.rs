use super::spec_options::{
    make_spec_options_launch, test_net_policy_bytes, write_spec_options_warden_launcher,
};
use super::*;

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
