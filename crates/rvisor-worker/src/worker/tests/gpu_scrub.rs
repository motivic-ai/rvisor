use super::*;

#[test]
fn cpu_only_start_skips_gpu_worker_binary_lookup() {
    let tmp = TestTempDir::new("cpu-no-gpu-binary");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let crate::CliAction::RunWorker(cfg) = crate::parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            &addr,
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            tmp.0.join("blobs").to_str().unwrap(),
            "--journal-dir",
            tmp.0.join("journal").to_str().unwrap(),
            "--warden-bin",
            "/bin/false",
        ],
    )
    .unwrap() else {
        panic!("worker configuration")
    };
    listener.set_nonblocking(true).unwrap();
    thread::scope(|scope| {
        let worker = scope.spawn(|| run_with(cfg, || panic!("unexpected GPU binary lookup")));
        let bound = Duration::from_secs(5);
        let deadline = Instant::now() + bound;
        let mut cp = loop {
            match listener.accept() {
                Ok((cp, _)) => break cp,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("worker connection: {e}"),
            }
        };
        cp.set_read_timeout(Some(bound)).unwrap();
        let (hdr, msg) = read_worker_frame(&mut cp).unwrap().unwrap();
        let WorkerMessage::JoinRequest(join) = msg else {
            panic!("expected join")
        };
        assert_eq!(join.probe.gpu_count, 0);
        assert!(join.probe.gpu_classes.is_empty());
        crate::wire::write_worker_frame(
            &mut cp,
            &WorkerMessage::JoinResponse(rvisor_protocol::JoinResponse {
                worker_id: 1,
                lease_term: LeaseTerm(1),
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                telemetry_interval_ms: 60_000,
                tunnel_key: [0; 32],
                negotiated_protocol_version: PROTOCOL_VERSION,
            }),
            hdr.correlation_id,
        )
        .unwrap();
        drop(cp);
        worker.join().unwrap().unwrap();
    });
}

#[test]
fn gpu_scrub_recovery_error_preserves_reattached_gpu_flags() {
    let tmp = TestTempDir::new("gpu-reattach");
    let groups = tmp.0.join("groups");
    let records = tmp.0.join("records");
    fs::create_dir_all(groups.join("gpuio-1-1")).unwrap();
    fs::create_dir(&records).unwrap();
    fs::write(records.join("broker-1-2.state"), "invalid").unwrap();
    let broker = GpuBrokerManager::new(GpuBrokerConfig::new(groups, records, "/bin/false", 1, 1));
    let mut state = test_worker_state(30_000, 5_000);
    let jobs = [1, 2, 3].map(|n| JobId::new(1, n));
    for job in jobs {
        state
            .sandboxes
            .insert(job, starting_entry(job, PlacementEpoch(1)));
    }
    assert!(reconcile_gpu_jobs(Some(&broker), &HashSet::from(jobs), &mut state).is_err());
    assert_eq!(
        jobs.map(|id| state.sandboxes[&id].has_gpu),
        [true, true, false]
    );
}

#[test]
fn gpu_scrub_device_count_cannot_supply_missing_slot_keys() {
    let tmp = TestTempDir::new("gpu-count");
    let root = tmp.0.join("sysfs");
    let info = root.join("proc/driver/nvidia/gpus/0000:01:00.0");
    fs::create_dir_all(&info).unwrap();
    fs::write(
        root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX x86_64 580.105.08",
    )
    .unwrap();
    fs::write(
        info.join("information"),
        "Model: NVIDIA H100\nDevice Minor: 0\nBus Location: 0000:01:00.0\n",
    )
    .unwrap();
    let (hook, _) = open_host_gpu_cleanup(
        host_gpu_inventory(&root, &mut io::sink())
            .nvidia
            .unwrap()
            .assignable_slots(),
        Some(&root),
        true,
        tmp.0.join("marks"),
        None,
        Ok(HashSet::new()),
    )
    .unwrap();
    assert_eq!(hook.clean_slot_count(rvisor_protocol::GpuKind::ANY), 0);
    assert!(
        hook.acquire_clean_slots(JobId::new(1, 1), 1, rvisor_protocol::GpuKind::ANY)
            .is_err()
    );
}

#[test]
fn gpu_scrub_a_card_that_gives_no_slot_is_named_once_and_the_others_serve() {
    use rvisor_warden_gpu::{inventory::parse_gpu_uuid, scrub::GpuSlotKey};

    let tmp = TestTempDir::new("gpu-card-error");
    let root = tmp.0.join("sysfs");
    let gpus = root.join("proc/driver/nvidia/gpus");
    fs::create_dir_all(&gpus).unwrap();
    fs::write(
        root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX x86_64 580.105.08",
    )
    .unwrap();
    let uuid = "GPU-11111111-2222-3333-4444-555555555555";
    let card = |minor: u32, rest: &str| {
        let bus = format!("0000:0{minor}:00.0");
        fs::create_dir(gpus.join(&bus)).unwrap();
        fs::write(
            gpus.join(&bus).join("information"),
            format!("Model: NVIDIA H100\nDevice Minor: {minor}\nBus Location: {bus}\n{rest}"),
        )
        .unwrap();
    };
    fs::create_dir_all(gpus.join("0000:00:00.0/information")).unwrap();
    let unreadable = fs::read_to_string(gpus.join("0000:00:00.0/information")).unwrap_err();
    card(1, &format!("GPU UUID: {uuid}\n"));
    card(2, "");
    card(3, "GPU UUID: GPU-????\n");
    card(4, "GPU Excluded: Yes\n");

    let mut log = Vec::new();
    let slots = host_gpu_inventory(&root, &mut log)
        .nvidia
        .unwrap()
        .assignable_slots();
    assert_eq!(
        slots,
        [GpuSlotKey::whole_gpu(1, parse_gpu_uuid(uuid).unwrap())]
    );
    let restart = "it serves no job until the worker is restarted";
    assert_eq!(
        String::from_utf8(log).unwrap(),
        format!(
            "rvisor-worker: GPU inventory: card 0000:00:00.0: {unreadable}; {restart}\n\
             rvisor-worker: GPU inventory: card 0000:02:00.0: no usable `GPU UUID`; {restart}\n\
             rvisor-worker: GPU inventory: card 0000:03:00.0: no usable `GPU UUID`; {restart}\n"
        )
    );

    // The scrub thread's read: the same slots, and no line unless the query fails.
    let mut log = Vec::new();
    assert_eq!(queried_gpu_slots(&root, &mut log), slots);
    assert!(log.is_empty());
    // A control node that cannot be opened for writing: the query runs, fails and is logged.
    if cfg!(target_os = "linux") {
        fs::create_dir_all(root.join("dev/nvidiactl")).unwrap();
        assert_eq!(queried_gpu_slots(&root, &mut log), slots);
        let log = String::from_utf8(log).unwrap();
        assert!(
            log.starts_with("rvisor-worker: GPU driver query: ")
                && log.ends_with("; slots are those procfs alone gives\n")
                && log.lines().count() == 1,
            "{log}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_opener_logs_mixed_inventory_and_scrubs_healthy_card() {
    use rvisor_warden_gpu::{inventory::parse_gpu_uuid, scrub::GpuSlotKey};
    use std::os::unix::fs::PermissionsExt;

    let tmp = TestTempDir::new("gpu-opener-mixed-inv");
    let root = tmp.0.join("sysfs");
    let gpus = root.join("proc/driver/nvidia/gpus");
    fs::create_dir_all(&gpus).unwrap();
    fs::write(
        root.join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX x86_64 580.105.08",
    )
    .unwrap();
    let healthy_uuid = "GPU-22222222-3333-4444-5555-666666666666";
    // Card 0: unreadable information directory
    fs::create_dir_all(gpus.join("0000:00:00.0/information")).unwrap();
    // Card 1: healthy
    fs::create_dir(gpus.join("0000:01:00.0")).unwrap();
    fs::write(
        gpus.join("0000:01:00.0/information"),
        format!(
            "Model: NVIDIA H100\nDevice Minor: 1\nBus Location: 0000:01:00.0\nGPU UUID: {healthy_uuid}\n"
        ),
    )
    .unwrap();
    // Card 2: unusable UUID
    fs::create_dir(gpus.join("0000:02:00.0")).unwrap();
    fs::write(
        gpus.join("0000:02:00.0/information"),
        "Model: NVIDIA H100\nDevice Minor: 2\nBus Location: 0000:02:00.0\nGPU UUID: GPU-????\n",
    )
    .unwrap();

    let scrub_cmd = tmp.0.join("stub-scrub.sh");
    fs::write(
        &scrub_cmd,
        "#!/bin/sh\necho \"scrub: clean card=$1 covered_mib=1\"\n",
    )
    .unwrap();
    fs::set_permissions(&scrub_cmd, fs::Permissions::from_mode(0o755)).unwrap();

    let worker_bin = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|dir| dir.join("rvisor-worker"))
        .find(|exe| exe.is_file())
        .expect("built rvisor-worker bundle");

    let mut log = Vec::new();
    let (hook, scrub_thread) = open_host_gpu_cleanup_from_root_with_log(
        &root,
        true,
        tmp.0.join("clean-marks"),
        Some(CommandGpuScrubber {
            worker_binary: worker_bin,
            command: scrub_cmd,
            timeout: Duration::from_secs(10),
            stop: Arc::new(AtomicBool::new(false)),
            uid: None,
            gid: None,
            temp_root: tmp.0.join("scrub-tmp"),
        }),
        Ok(HashSet::new()),
        &mut log,
    )
    .expect("open_host_gpu_cleanup_from_root_with_log");

    let expected_slot = GpuSlotKey::whole_gpu(1, parse_gpu_uuid(healthy_uuid).unwrap());
    let log_text = String::from_utf8(log).unwrap();
    assert!(
        log_text.contains("card 0000:00:00.0:"),
        "expected unreadable card warning in opener log: {log_text}"
    );
    assert!(
        log_text.contains("card 0000:02:00.0: no usable `GPU UUID`"),
        "expected bad-UUID card warning in opener log: {log_text}"
    );
    assert!(
        log_text.contains("rvisor-worker: GPU slots at start: 1 (")
            && log_text.contains(&format!("{expected_slot:?}")),
        "expected start slot list in opener log: {log_text}"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let leased = loop {
        if let Ok(slots) =
            hook.acquire_clean_slots(JobId::new(1, 77), 1, rvisor_protocol::GpuKind::ANY)
        {
            break slots;
        }
        assert!(
            Instant::now() < deadline,
            "healthy card was never scrubbed to Clean and leased"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(leased, vec![expected_slot]);
    drop(scrub_thread);

    // Also verify empty inventory logs `none found`.
    let empty_root = tmp.0.join("empty-sysfs");
    fs::create_dir_all(&empty_root).unwrap();
    let mut empty_log = Vec::new();
    let (_hook2, thread2) = open_host_gpu_cleanup_from_root_with_log(
        &empty_root,
        true,
        tmp.0.join("clean-marks-empty"),
        None,
        Ok(HashSet::new()),
        &mut empty_log,
    )
    .expect("open empty inventory");
    drop(thread2);
    let empty_text = String::from_utf8(empty_log).unwrap();
    assert!(
        empty_text.contains("rvisor-worker: GPU slots at start: none found"),
        "expected none-found start line: {empty_text}"
    );
}
