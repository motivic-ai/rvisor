use super::*;

pub(super) fn vivid_item(job_id: JobId, source: SpawnSource) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [job_id.sequence as u8; 16],
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        source,
        mode: rvisor_protocol::SpawnMode::Clone,
        runtime: JobRuntime::Vivid,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 64,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 7,
        environment_id: 0,
        mesh_ids: [0; 4],
    }
}

/// A worker with `vivid` set, a control-plane writer, and the end its replies arrive on.
pub(super) fn vivid_test_worker(
    tmp: &TestTempDir,
    vivid: Option<Monitor>,
    hooks: Vec<Arc<dyn JobLifecycleHook>>,
) -> (Arc<WorkerShared>, Arc<FrameWriter>, TcpStream) {
    let mut inner = Arc::try_unwrap(make_test_shared(
        tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    ))
    .ok()
    .expect("unique Arc");
    inner.vivid = vivid;
    inner.job_lifecycle_hooks = hooks;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let writer = Arc::new(FrameWriter::with_protocol_version(client, PROTOCOL_VERSION));
    (Arc::new(inner), writer, server)
}

pub(super) fn spawn_one(shared: &Arc<WorkerShared>, writer: &Arc<FrameWriter>, item: SpawnItem) {
    let batch = SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item],
    };
    handle_spawn_batch(shared, writer, 9, batch).unwrap();
}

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

pub(super) const VIVID_COLD_BOOT: SpawnSource = SpawnSource::ColdBoot { spec: BlobId::ZERO };

/// What the stand-in monitor does with its start.
#[derive(Clone, Copy, PartialEq)]
enum MonitorStart {
    Ready,
    Refused,
    /// Keeps answering lease renewals and never says `Ready`.
    AnswersRenewalsOnly,
}

fn exercise_vivid_launch(
    source: SpawnSource,
    monitor: MonitorStart,
    on_ready: impl FnOnce(&WorkerShared, SpawnItem, rvisor_warden_control::WardenControlMessage),
) -> JournalData {
    use rvisor_warden_control::{ExitJournal, WardenControlMessage};
    use std::os::unix::net::UnixListener;

    struct Seen(Arc<Mutex<Vec<JobRuntime>>>);
    impl JobLifecycleHook for Seen {
        fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
            self.0.lock().unwrap().push(ctx.runtime);
            Ok(())
        }
        fn on_exit_committed(&self, _: JobId, _: u32, _: PlacementEpoch) {}
    }

    let tmp = TestTempDir::new("rvisor-unit-vivid-launch");
    let monitor_bin = tmp.0.join("monitor");
    crate::vivid::write_script(
        &monitor_bin,
        r#"printf '%s\n' "$@" > "$2/argv.tmp" && mv "$2/argv.tmp" "$2/argv"
exec sleep 20"#,
    );
    let runtimes = Arc::new(Mutex::new(Vec::new()));
    let (mut shared, writer, mut replies) = vivid_test_worker(
        &tmp,
        Some(Monitor::new(
            VividConfig {
                monitor_bin,
                cache_dir: None,
                initrd: None,
                upper_mib: 1024,
                monitor_args: vec!["--kernel=/boot/vmlinux".into()],
            },
            crate::vivid::VividCaps::PLAIN,
        )),
        vec![Arc::new(Seen(Arc::clone(&runtimes)))],
    );

    Arc::get_mut(&mut shared).unwrap().net =
        Some(WorkerNet::start(&crate::net::NetConfig::default(), 1, 0, [0; 32]).unwrap());
    let job_id = JobId::new(3, 41);
    let mut item = vivid_item(job_id, source);
    if monitor == MonitorStart::AnswersRenewalsOnly {
        // Generous budget so admission and monitor launch do not consume it on a busy host;
        // the test itself waits for the deadline and verifies a post-deadline ack (#2211).
        item.deadline_unix_ms = now_unix_ms() + 1_200;
    }
    let (socket, journal) = shared.sandbox_paths(job_id, item.attempt, item.epoch);
    let dir = bare::job_dir(&journal);
    thread::scope(|scope| {
        if let Some(handle) =
            process_single_spawn_item(&shared, &writer, 9, LeaderTerm(1), LeaseTerm(1), item)
                .unwrap()
        {
            scope.spawn(move || handle.join().unwrap());
        }
        let mut reply = || {
            read_worker_frame(&mut replies)
                .unwrap()
                .expect("worker reply")
                .1
        };
        assert!(
            matches!(reply(), WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted)
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.join("argv").exists() {
            assert!(Instant::now() < deadline, "monitor did not publish argv");
            thread::sleep(Duration::from_millis(5));
        }
        let args: Vec<_> = fs::read_to_string(dir.join("argv"))
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect();
        assert_eq!(
            args,
            [
                Path::new("--job-dir"),
                &dir,
                Path::new("--control-socket"),
                &socket,
                Path::new("--exit-journal"),
                &journal,
                Path::new("--kernel=/boot/vmlinux"),
            ]
        );
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("accept monitor connection: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let crate::wire::FrameRead::Frame(_, start) = crate::wire::WardenFrameReader::new()
            .read_next(&mut stream)
            .unwrap()
        else {
            panic!("missing start frame")
        };
        let mut try_send = |msg, seq| {
            crate::wire::write_warden_frame_with_version(&mut stream, PROTOCOL_VERSION, &msg, seq)
        };
        if monitor == MonitorStart::AnswersRenewalsOnly {
            // Renewal answers keep arriving past the create deadline with no short give-up.
            // Verify both that the budget was not spent before admission and that the worker
            // processed an acknowledgement after the deadline while still failing on it (#2211).
            let control = Arc::clone(
                &shared
                    .state
                    .lock()
                    .unwrap()
                    .sandboxes
                    .get(&job_id)
                    .expect("admitted sandbox entry")
                    .control,
            );
            let failed = AtomicBool::new(false);
            let gave_up = AtomicBool::new(false);
            let sent_before_deadline = AtomicU64::new(0);
            thread::scope(|acks| {
                acks.spawn(|| {
                    let safety_cap = Instant::now() + Duration::from_secs(30);
                    let mut sent = 0u64;
                    // Send acknowledgements until shortly before the deadline so `sent > 0`
                    // proves the launch reached the wait loop well before the deadline.
                    while !failed.load(Ordering::Acquire)
                        && now_unix_ms() + 6 < item.deadline_unix_ms
                    {
                        if try_send(WardenControlMessage::RenewLeaseAck, 1).is_ok() {
                            sent += 1;
                        }
                        thread::sleep(Duration::from_millis(4));
                    }
                    // Send one final pre-deadline ack around `deadline - 4 ms` and wait for
                    // the worker to process every pre-deadline ack so it re-enters `read_once`
                    // right before `deadline` (20 ms timeout cannot expire until ~`deadline + 16 ms`).
                    if !failed.load(Ordering::Acquire)
                        && now_unix_ms() < item.deadline_unix_ms
                        && try_send(WardenControlMessage::RenewLeaseAck, 1).is_ok()
                    {
                        sent += 1;
                    }
                    let wait_ack = Instant::now() + Duration::from_millis(50);
                    while control.renew_acks() < sent && Instant::now() < wait_ack {
                        thread::sleep(Duration::from_millis(1));
                    }
                    sent_before_deadline.store(sent, Ordering::Release);
                    // Cross the deadline well inside the 20 ms poll window, then keep sending
                    // renewals until the worker fails so a post-deadline ack is processed.
                    while !failed.load(Ordering::Acquire)
                        && now_unix_ms() < item.deadline_unix_ms + 2
                    {
                        thread::sleep(Duration::from_millis(1));
                    }
                    while !failed.load(Ordering::Acquire) {
                        if Instant::now() >= safety_cap {
                            gave_up.store(true, Ordering::Release);
                            break;
                        }
                        if try_send(WardenControlMessage::RenewLeaseAck, 1).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                });
                let event = reply();
                failed.store(true, Ordering::Release);
                assert!(
                    matches!(&event, WorkerMessage::SpawnReadyEvent(ev)
                        if matches!(&ev.outcome, ReadyOutcome::Failed { message, .. } if message.contains("create deadline"))),
                    "{event:?}"
                );
            });
            assert!(
                !gave_up.load(Ordering::Acquire),
                "the launch outlived its create deadline while renewals were answered"
            );
            let before = sent_before_deadline.load(Ordering::Acquire);
            let total = control.renew_acks();
            assert!(
                before > 0,
                "stand-in must deliver at least one renewal ack before the create deadline"
            );
            assert!(
                total > before,
                "worker must have processed a renewal ack after the create deadline (sent_before={before}, total={total})"
            );
            return;
        }
        let mut send = |msg, seq| try_send(msg, seq).unwrap();
        let record = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id,
            worker_id: 1,
            attempt: item.attempt,
            epoch: item.epoch,
            reason: ExitReason::Exited,
            exit_code: 42,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        if monitor == MonitorStart::Refused {
            ExitJournal::write_atomic(&journal, &record).unwrap();
            send(
                WardenControlMessage::Error {
                    code: -95,
                    message: "start refused".into(),
                },
                1,
            );
            assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                if matches!(&ev.outcome, ReadyOutcome::Failed { code: -95, message } if message == "start refused")));
        } else {
            send(WardenControlMessage::Ready, 1);
            assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Ready { .. })));
            assert_eq!(*runtimes.lock().unwrap(), [JobRuntime::Vivid]);
            on_ready(&shared, item, start);
            ExitJournal::write_atomic(&journal, &record).unwrap();
            send(WardenControlMessage::Exited(record), 2);
        }
    });
    assert!(!dir.exists(), "job directory survived");
    assert!(!socket.exists(), "socket survived");
    assert!(!journal.exists(), "exit journal survived");
    shared.journal.load().unwrap()
}

#[test]
fn a_vivid_job_starts_under_the_monitor_and_leaves_nothing_behind() {
    exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |shared, item, _| {
        assert_eq!(shared.net().unwrap().attached_sandbox_count(), 0);
        let state = shared.state.lock().unwrap();
        let entry = &state.sandboxes[&item.job_id];
        assert_eq!(entry.record.runtime, JobRuntime::Vivid);
        assert!(!entry.is_checkpointable && !entry.has_gpu && entry.console.is_none());
    });
}

#[test]
fn vivid_cold_boot_carries_the_remaining_fenced_lease() {
    exercise_vivid_launch(
        VIVID_COLD_BOOT,
        MonitorStart::Ready,
        |shared, item, start| {
            let rvisor_warden_control::WardenControlMessage::StartColdBoot(start) = start else {
                panic!("expected StartColdBoot")
            };
            assert_eq!(
                (start.job_id, start.attempt, start.epoch, start.spec_blob),
                (item.job_id, item.attempt, item.epoch, BlobId::ZERO)
            );
            let remaining = shared.remaining_fenced_lease_ms();
            assert!(remaining > 0 && (remaining..=25_000).contains(&start.lease_deadline_ms));
        },
    );
}

#[test]
fn vivid_manifest_start_carries_the_manifest_spec_and_mode() {
    let manifest = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [7; 32]);
    let spec = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [8; 32]);
    exercise_vivid_launch(
        SpawnSource::Manifest { manifest, spec },
        MonitorStart::Ready,
        |_, item, start| {
            let rvisor_warden_control::WardenControlMessage::StartFromManifest(start) = start
            else {
                panic!("expected StartFromManifest")
            };
            assert_eq!(
                (start.job_id, start.manifest, start.spec_blob, start.mode),
                (item.job_id, manifest, spec, item.mode)
            );
        },
    );
}

#[test]
fn vivid_exposure_terminates_a_fresh_job() {
    exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |shared, item, _| {
        assert_eq!(
            shared
                .state
                .lock()
                .unwrap()
                .exposure
                .job_preemption_outcome(item.job_id),
            Some(PreemptionOutcome::Terminate)
        );
    });
}

#[test]
fn vivid_failed_start_reports_the_refusal_and_cleans_up() {
    let data = exercise_vivid_launch(
        VIVID_COLD_BOOT,
        MonitorStart::Refused,
        |_, _, _| unreachable!(),
    );
    assert!(data.active_jobs.is_empty());
    assert_eq!(data.completed_requests[0].outcome, CompletedOutcome::Failed);
}

#[test]
fn a_monitor_that_answers_renewals_is_not_ready_after_the_create_deadline() {
    let data = exercise_vivid_launch(
        VIVID_COLD_BOOT,
        MonitorStart::AnswersRenewalsOnly,
        |_, _, _| unreachable!(),
    );
    assert!(data.active_jobs.is_empty());
}

#[test]
fn vivid_committed_exit_removes_the_monitor_journal() {
    let data = exercise_vivid_launch(VIVID_COLD_BOOT, MonitorStart::Ready, |_, _, _| {});
    assert!(data.active_jobs.is_empty());
    assert_eq!(data.exit_outbox.len(), 1);
    assert_eq!(data.exit_outbox[0].record.exit_code, 42);
}

/// Without a monitor a Vivid item is not run here; with one, only a sandbox's sources
/// go with the runtime.
#[test]
fn a_vivid_item_needs_a_monitor_and_a_sandbox_source() {
    let tmp = TestTempDir::new("rvisor-unit-vivid-refuse");
    let monitor = VividConfig {
        monitor_bin: tmp.0.join("never-started"),
        cache_dir: None,
        initrd: None,
        upper_mib: 1024,
        monitor_args: Vec::new(),
    };
    let spec = BlobId::ZERO;
    for (n, (vivid, source, reason)) in [
        (
            None,
            SpawnSource::ColdBoot { spec },
            RefusalReason::UnsupportedBuild,
        ),
        (
            Some(monitor.clone()),
            SpawnSource::ImageBuild { spec },
            RefusalReason::InvalidSpec,
        ),
        (
            Some(monitor),
            SpawnSource::Bare { spec },
            RefusalReason::InvalidSpec,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (shared, writer, mut replies) = vivid_test_worker(
            &tmp,
            vivid.map(|c| Monitor::new(c, crate::vivid::VividCaps::PLAIN)),
            Vec::new(),
        );
        spawn_one(
            &shared,
            &writer,
            vivid_item(JobId::new(3, 50 + n as u64), source),
        );
        let reply = read_worker_frame(&mut replies).unwrap().expect("a reply").1;
        assert!(
            matches!(
                &reply,
                WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(reason)
            ),
            "{source:?}: {reply:?}"
        );
        assert!(shared.state.lock().unwrap().sandboxes.is_empty());
    }
}

#[cfg(target_os = "linux")]
mod vivid_images {
    use super::*;
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};
    use rvisor_warden_control::WardenControlMessage;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const WAIT: Duration = Duration::from_secs(5);

    struct Worker {
        shared: Arc<WorkerShared>,
        store: LocalDirStore,
        writer: Arc<FrameWriter>,
        replies: TcpStream,
        supervisors: Vec<JoinHandle<()>>,
    }

    /// The probe words of a monitor that runs image jobs.
    const IMAGES: &str = "overlay=1 agent=1";

    fn config(tmp: &TestTempDir) -> VividConfig {
        let initrd = tmp.0.join("initrd.cpio");
        fs::write(&initrd, b"test cpio").unwrap();
        VividConfig {
            monitor_bin: tmp.0.join("monitor"),
            monitor_args: vec!["--kernel=test".into()],
            initrd: Some(initrd),
            cache_dir: Some(tmp.0.join("cache")),
            upper_mib: 4,
        }
    }

    impl Worker {
        /// `probe` is what the monitor's probe line says after `kvm=1 userfaultfd=1`.
        fn new(tmp: &TestTempDir, config: VividConfig, probe: &str) -> Self {
            let peer = tmp.0.join("peer");
            if !peer.exists() {
                std::os::unix::fs::symlink(env::current_exe().unwrap(), peer).unwrap();
            }
            let script = r#"if [ "$1" = --probe ]; then echo 'kvm=1 userfaultfd=1 PROBE'; exit; fi
touch "$2.started"
printf '%s\n' "$@" > "$2/argv"
export RVISOR_TEST_VIVID_SOCKET="$4" RVISOR_TEST_VIVID_DIR="$2"
exec "${0%/*}/peer" --exact worker::tests::vivid_and_monitor::vivid_images::vivid_image_monitor_peer"#;
            crate::vivid::write_script(&config.monitor_bin, &script.replace("PROBE", probe));
            for tool in ["mke2fs", "debugfs"] {
                crate::vivid::write_script(&tmp.0.join(tool), "exit 0");
            }
            let mut host = crate::probe::probe_host(&crate::probe::ProbeOptions {
                reclaimable: false,
                reclaim_notice_ms: 0,
                warden_bin: tmp.0.join("absent"),
            });
            host.has_kvm = true;
            let monitor =
                crate::vivid::advertise(Some(config), &mut host, std::slice::from_ref(&tmp.0))
                    .unwrap();
            let (shared, writer, replies) = vivid_test_worker(tmp, Some(monitor), Vec::new());
            let store = LocalDirStore::open(&shared.blob_dir).unwrap();
            Self {
                shared,
                store,
                writer,
                replies,
                supervisors: Vec::new(),
            }
        }

        fn image(&self, data: &[u8]) -> (BlobId, SpawnSource) {
            let image = rvisor_image::ingest_single_binary(
                &self.store,
                "/bin/app",
                data,
                Default::default(),
                &Default::default(),
            )
            .unwrap()
            .image_id;
            let spec = self
                .store
                .put_cold_boot_spec(&ColdBootSpec {
                    image,
                    argv: vec![],
                    env: vec![],
                    tty: false,
                    options: Default::default(),
                })
                .unwrap()
                .0;
            (image, SpawnSource::ColdBoot { spec })
        }

        fn reply(&mut self) -> WorkerMessage {
            read_worker_frame(&mut self.replies).unwrap().unwrap().1
        }

        fn start(&mut self, item: SpawnItem) -> PathBuf {
            self.try_start(item).expect("admitted")
        }

        /// The job's directory, or `None` for an item the worker refused.
        fn try_start(&mut self, item: SpawnItem) -> Option<PathBuf> {
            let (_, journal) = self
                .shared
                .sandbox_paths(item.job_id, item.attempt, item.epoch);
            let thread = process_single_spawn_item(
                &self.shared,
                &self.writer,
                1,
                LeaderTerm(1),
                LeaseTerm(1),
                item,
            )
            .unwrap();
            assert!(
                matches!(self.reply(), WorkerMessage::SpawnAdmitReply(r) if r.job_id == item.job_id && (r.decision == AdmitDecision::Admitted) == thread.is_some())
            );
            self.supervisors.push(thread?);
            Some(bare::job_dir(&journal))
        }

        fn ready(&mut self, items: &[SpawnItem]) {
            let mut pending: HashSet<_> = items.iter().map(|i| i.job_id).collect();
            while !pending.is_empty() {
                let reply = self.reply();
                assert!(
                    matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(e.outcome, ReadyOutcome::Ready { .. }) && pending.remove(&e.job_id)),
                    "{reply:?}"
                );
            }
        }

        fn failed(&mut self, dir: &Path, why: &str) -> String {
            let reply = self.reply();
            let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                outcome: ReadyOutcome::Failed { message, .. },
                ..
            }) = reply
            else {
                panic!("{reply:?}")
            };
            assert!(message.contains(why), "{message}");
            assert!(!dir.with_extension("d.started").exists(), "monitor started");
            assert!(!dir.exists(), "failed job directory survived");
            message
        }

        fn terminate(&mut self, item: SpawnItem) {
            handle_terminate_request(
                &self.shared,
                &self.writer,
                1,
                TerminateRequest {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    job_id: item.job_id,
                    epoch: item.epoch,
                    grace_ms: 0,
                },
                false,
            )
            .unwrap();
            assert!(
                matches!(self.reply(), WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
            );
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            for entry in self.shared.state.lock().unwrap().sandboxes.values() {
                entry.control.mark_force_fence_killed();
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            for handle in self.supervisors.drain(..) {
                while !handle.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                } else if !thread::panicking() {
                    panic!("supervisor did not stop")
                }
            }
        }
    }

    fn item(seq: u64, source: SpawnSource) -> SpawnItem {
        vivid_item(JobId::new(3, seq), source)
    }

    fn cached(tmp: &TestTempDir, image: BlobId) -> PathBuf {
        tmp.0.join("cache").join(format!(
            "{}.erofs",
            hex_encode(&rvisor_image::root_lower_key(&image))
        ))
    }

    fn assert_args(
        worker: &Worker,
        item: SpawnItem,
        dir: &Path,
        cpio: Option<&Path>,
        operator_args: &[&str],
    ) {
        let (socket, journal) = worker
            .shared
            .sandbox_paths(item.job_id, item.attempt, item.epoch);
        let mut want: Vec<PathBuf> = vec![
            "--job-dir".into(),
            dir.into(),
            "--control-socket".into(),
            socket,
            "--exit-journal".into(),
            journal,
        ];
        if let Some(cpio) = cpio {
            want.extend([
                "--initrd".into(),
                cpio.into(),
                "--lower-disk".into(),
                dir.join("lower.erofs"),
                "--upper-disk".into(),
                dir.join("upper.ext4"),
                "--agent".into(),
            ]);
        }
        want.extend(operator_args.iter().map(PathBuf::from));
        assert_eq!(
            fs::read_to_string(dir.join("argv"))
                .unwrap()
                .lines()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            want
        );
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !condition() {
            assert!(Instant::now() < deadline, "wait expired");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn vivid_image_monitor_peer() {
        use std::os::unix::net::UnixListener;
        let Some(sock) = env::var_os("RVISOR_TEST_VIVID_SOCKET") else {
            return;
        };
        let dir = PathBuf::from(env::var_os("RVISOR_TEST_VIVID_DIR").unwrap());
        let lower = dir.join("lower.erofs");
        if lower.exists() {
            // Whether mode 0444 refuses this process a write is the host's to say: a file
            // of this process's own with that mode tells.
            let own = dir.join("mode-probe");
            let write = |path: &Path| fs::OpenOptions::new().write(true).open(path);
            fs::write(&own, b"").unwrap();
            fs::set_permissions(&own, fs::Permissions::from_mode(0o444)).unwrap();
            if write(&own).is_err() {
                assert_eq!(
                    write(&lower).unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
            }
            fs::remove_file(own).unwrap();
        }
        let listener = UnixListener::bind(sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + WAIT;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        let start = crate::wire::WardenFrameReader::new()
            .read_next(&mut stream)
            .unwrap();
        assert!(matches!(
            start,
            crate::wire::FrameRead::Frame(_, WardenControlMessage::StartColdBoot(_))
        ));
        crate::wire::write_warden_frame(&mut stream, &WardenControlMessage::Ready, 1).unwrap();
        let exit = dir.join("exit");
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until {
            if exit.exists() {
                stream.write_all(&fs::read(exit).unwrap()).unwrap();
                return;
            }
            // An exec comes on a connection of its own; answer it as a monitor with an
            // agent would, with the command line for output.
            if let Ok((mut conn, _)) = listener.accept() {
                use crate::wire::{FrameRead, write_warden_frame_with_version as write};
                use rvisor_protocol::{PROTOCOL_VERSION, WardenExecResult};
                conn.set_nonblocking(false).unwrap();
                conn.set_read_timeout(Some(WAIT)).unwrap();
                let mut reader = crate::wire::WardenFrameReader::new();
                let hello = reader.read_next(&mut conn).unwrap();
                assert!(matches!(
                    hello,
                    FrameRead::Frame(_, WardenControlMessage::Hello { .. })
                ));
                let ack = WardenControlMessage::HelloAck {
                    negotiated_protocol_version: PROTOCOL_VERSION,
                };
                write(&mut conn, PROTOCOL_VERSION, &ack, 1).unwrap();
                let FrameRead::Frame(_, WardenControlMessage::Exec(exec)) =
                    reader.read_next(&mut conn).unwrap()
                else {
                    panic!("not an exec")
                };
                let result = WardenControlMessage::ExecResult(WardenExecResult::Exited {
                    exit_code: 7,
                    stdout: exec.argv.join(" ").into_bytes(),
                    stderr: Vec::new(),
                });
                write(&mut conn, PROTOCOL_VERSION, &result, 2).unwrap();
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn vivid_image_jobs_share_only_the_lower_through_exit_and_terminate() {
        let tmp = TestTempDir::new("vi-share");
        let mut cfg = config(&tmp);
        let operator = [
            "--kernel=test",
            "--initrd=operator.cpio",
            "--lower-disk=operator",
        ];
        cfg.monitor_args = operator.map(String::from).to_vec();
        let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
        let (image, source) = w.image(b"first");
        let cache = cached(&tmp, image);
        let a = item(1, source);
        let ad = w.start(a);
        w.ready(&[a]);
        let before = cache.metadata().unwrap();
        w.store.delete(&image, None).unwrap();
        let b = item(2, source);
        let bd = w.start(b);
        w.ready(&[b]);
        for (job, dir) in [(a, &ad), (b, &bd)] {
            assert_args(&w, job, dir, cfg.initrd.as_deref(), &operator);
            let lower = dir.join("lower.erofs").metadata().unwrap();
            assert_eq!(lower.ino(), before.ino());
            assert_eq!(lower.permissions().mode() & 0o777, 0o444);
            assert_eq!(dir.join("upper.ext4").metadata().unwrap().len(), 4 << 20);
        }
        assert_eq!(
            before.modified().unwrap(),
            cache.metadata().unwrap().modified().unwrap()
        );
        assert_ne!(
            ad.join("upper.ext4").metadata().unwrap().ino(),
            bd.join("upper.ext4").metadata().unwrap().ino()
        );
        let rec = ExitRecord {
            record_version: rvisor_protocol::RECORD_VERSION,
            job_id: a.job_id,
            worker_id: 1,
            attempt: a.attempt,
            epoch: a.epoch,
            reason: ExitReason::Exited,
            exit_code: 42,
            exited_at_unix_ms: now_unix_ms(),
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        fs::write(
            ad.join("exit.tmp"),
            WardenControlMessage::Exited(rec).encode_frame(2).unwrap(),
        )
        .unwrap();
        fs::rename(ad.join("exit.tmp"), ad.join("exit")).unwrap();
        wait_for(|| !ad.exists());
        assert!(bd.join("upper.ext4").is_file());
        w.terminate(b);
        wait_for(|| !bd.exists());
        assert_eq!(cache.metadata().unwrap().ino(), before.ino());
        assert_eq!(cache.metadata().unwrap().nlink(), 1);
    }

    fn hold_build(tmp: &TestTempDir, image: BlobId) -> File {
        let path = cached(tmp, image).with_extension("lock");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock = File::create_new(path).unwrap();
        lock.try_lock().unwrap();
        lock
    }

    #[test]
    fn vivid_image_builds_once_while_a_different_image_can_start() {
        let tmp = TestTempDir::new("vi-build");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (image, source) = w.image(b"one");
        let (other, different) = w.image(b"two");
        let (a, b, c) = (item(1, source), item(2, source), item(3, different));
        let lock = hold_build(&tmp, image);
        let ad = w.start(a);
        let bd = w.start(b);
        let cd = w.start(c);
        w.ready(&[c]);
        assert!(!cached(&tmp, image).exists());
        drop(lock);
        w.ready(&[a, b]);
        let inode = cached(&tmp, image).metadata().unwrap().ino();
        for dir in [ad, bd] {
            assert_eq!(dir.join("lower.erofs").metadata().unwrap().ino(), inode);
        }
        assert_eq!(
            cd.join("lower.erofs").metadata().unwrap().ino(),
            cached(&tmp, other).metadata().unwrap().ino()
        );
        assert_ne!(inode, cached(&tmp, other).metadata().unwrap().ino());
    }

    #[test]
    fn vivid_job_directory_name_in_use_fails_the_start_and_is_left() {
        for link in [true, false] {
            let tmp = TestTempDir::new("vi-occupied");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (_, source) = w.image(b"app");
            let job = item(1, source);
            let (_, journal) = w.shared.sandbox_paths(job.job_id, job.attempt, job.epoch);
            let dir = bare::job_dir(&journal);
            let held = if link {
                tmp.0.join("elsewhere")
            } else {
                dir.clone()
            };
            fs::create_dir(&held).unwrap();
            fs::write(held.join("upper.ext4"), b"kept").unwrap();
            if link {
                std::os::unix::fs::symlink(&held, &dir).unwrap();
            }
            w.start(job);
            let reply = w.reply();
            let WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                outcome: ReadyOutcome::Failed { message, .. },
                ..
            }) = reply
            else {
                panic!("{reply:?}")
            };
            assert!(
                message.contains(&format!("job directory {}: File exists", dir.display())),
                "{message}"
            );
            assert_eq!(dir.symlink_metadata().unwrap().is_symlink(), link);
            assert_eq!(fs::read(held.join("upper.ext4")).unwrap(), b"kept");
            assert!(!held.join("lower.erofs").exists());
        }
    }

    #[test]
    fn vivid_self_fence_before_the_launch_leaves_a_taken_name() {
        let tmp = TestTempDir::new("vi-fenced");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let admission = admit_fresh_item(
            &w.shared,
            &mut w.shared.state.lock().unwrap(),
            &w.writer,
            1,
            LeaderTerm(1),
            now_unix_ms(),
            Ok(()),
            item(1, VIVID_COLD_BOOT),
        )
        .unwrap();
        let ItemAdmission::Launch(spec) = admission else {
            panic!("not admitted")
        };
        let dir = bare::job_dir(&spec.exit_journal_path);
        fs::create_dir(&dir).unwrap();
        spec.control.mark_force_fence_killed();
        spawn_fresh_supervisor(Arc::clone(&w.shared), *spec)
            .unwrap()
            .join()
            .unwrap();
        let reply = w.reply();
        assert!(
            matches!(&reply, WorkerMessage::SpawnReadyEvent(e) if matches!(&e.outcome, ReadyOutcome::Failed { message, .. } if message.contains("self-fenced"))),
            "{reply:?}"
        );
        assert!(dir.is_dir());
    }

    #[test]
    fn vivid_job_answers_an_exec_through_its_monitor() {
        use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};
        let tmp = TestTempDir::new("vi-exec");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (_, source) = w.image(b"app");
        let job = item(1, source);
        w.start(job);
        w.ready(&[job]);
        let request = |id: u8| WorkerExecRequest {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            job_id: job.job_id,
            epoch: job.epoch,
            request_id: [id; 16],
            issued_unix_ms: now_unix_ms(),
            exec: WardenExec {
                argv: vec!["/bin/echo".into(), "hi".into()],
                env: vec![],
                workdir: None,
                timeout_ms: 1000,
            },
            auth: [0; 32],
        };
        assert_eq!(
            exec::run(&w.shared, request(1), true),
            WardenExecResult::Exited {
                exit_code: 7,
                stdout: b"/bin/echo hi".to_vec(),
                stderr: Vec::new(),
            }
        );
        // A self-supervised job has nothing to exec in.
        let mut state = w.shared.state.lock().unwrap();
        state.sandboxes.get_mut(&job.job_id).unwrap().record.runtime = JobRuntime::Bare;
        drop(state);
        assert!(matches!(
            exec::run(&w.shared, request(2), true),
            WardenExecResult::Failed { code: -95, .. }
        ));
        w.shared
            .state
            .lock()
            .unwrap()
            .sandboxes
            .get_mut(&job.job_id)
            .unwrap()
            .record
            .runtime = JobRuntime::Vivid;
    }

    #[test]
    fn vivid_image_build_counts_against_start_deadline() {
        let tmp = TestTempDir::new("vi-deadline");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (image, source) = w.image(b"slow");
        let lock = hold_build(&tmp, image);
        // An item this thread is kept from handing over for its 500 ms is refused as
        // expired: the next one is tried.
        let (job, dir) = (1..=20)
            .find_map(|seq| {
                let mut job = item(seq, source);
                job.deadline_unix_ms = now_unix_ms() + 500;
                w.try_start(job).map(|dir| (job, dir))
            })
            .expect("an item admitted before its deadline");
        // The supervisor has made the directory, so the build is what it does next.
        wait_for(|| dir.exists());
        wait_for(|| now_unix_ms() > job.deadline_unix_ms + 20);
        assert!(!cached(&tmp, image).exists());
        drop(lock);
        w.failed(&dir, "create deadline");
        assert!(cached(&tmp, image).is_file());
    }

    #[test]
    fn vivid_image_requires_all_four_prerequisites_only_for_an_image() {
        for why in [
            "--vivid-cache-dir",
            "--vivid-initrd",
            "overlay=1",
            "agent=1",
        ] {
            let tmp = TestTempDir::new("vi-cap");
            let mut cfg = config(&tmp);
            let mut probe = IMAGES;
            match why {
                "--vivid-cache-dir" => cfg.cache_dir = None,
                "--vivid-initrd" => cfg.initrd = None,
                "overlay=1" => probe = "other_overlay=1 overlay=0 agent=1",
                _ => probe = "overlay=1 agent=0",
            }
            let mut w = Worker::new(&tmp, cfg, probe);
            let (image, source) = w.image(b"app");
            let dir = w.start(item(1, source));
            w.failed(&dir, why);
            assert!(!cached(&tmp, image).exists());
            let plain = item(2, VIVID_COLD_BOOT);
            let dir = w.start(plain);
            w.ready(&[plain]);
            assert_args(&w, plain, &dir, None, &["--kernel=test"]);
            assert!(!dir.join("upper.ext4").exists());
            assert!(!dir.join("lower.erofs").exists());
        }
    }

    #[test]
    fn vivid_image_missing_content_fails_before_monitor_start() {
        let tmp = TestTempDir::new("vi-missing");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let bytes = vec![42; 65536];
        let (image, source) = w.image(&bytes);
        let data = w.store.list(Some(BlobClass::Data)).unwrap()[0].0;
        assert!(w.store.delete(&data, None).unwrap());
        let dir = w.start(item(1, source));
        w.failed(&dir, &rvisor_blob::format_key(&data).unwrap());
        assert!(!cached(&tmp, image).exists());
    }

    #[test]
    fn vivid_zero_spec_launch_forwards_operator_words() {
        use crate::cli::{CliAction, parse_args};
        for words in [
            &["--cmdline", "--lower-disk"][..],
            &[
                "--initrd",
                "operator.cpio",
                "--lower-disk",
                "lower",
                "--upper-disk",
                "upper",
            ],
            &["--initrd=operator.cpio"],
        ] {
            for worker_initrd in [false, true] {
                let tmp = TestTempDir::new("vi-argv");
                let cfg = config(&tmp);
                let mut argv = vec![
                    "--control-plane=127.0.0.1:0".into(),
                    "--listen=127.0.0.1:0".into(),
                    "--blob-dir=blobs".into(),
                    "--journal-dir=journal".into(),
                    format!("--vivid-monitor-bin={}", cfg.monitor_bin.display()),
                ];
                if worker_initrd {
                    argv.push(format!("--vivid-initrd={}", cfg.initrd.unwrap().display()));
                }
                argv.extend(
                    words
                        .iter()
                        .map(|word| format!("--vivid-monitor-arg={word}")),
                );
                let CliAction::RunWorker(cfg) = parse_args("rvisor-worker", &argv).unwrap() else {
                    panic!("expected worker");
                };
                let mut w = Worker::new(&tmp, cfg.vivid.unwrap(), IMAGES);
                let job = item(1, VIVID_COLD_BOOT);
                let dir = w.start(job);
                w.ready(&[job]);
                assert_args(&w, job, &dir, None, words);
            }
        }
    }

    #[test]
    fn vivid_image_missing_spec_fails_before_monitor_start() {
        let tmp = TestTempDir::new("vi-no-spec");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (_, source) = w.image(b"app");
        let SpawnSource::ColdBoot { spec } = source else {
            unreachable!()
        };
        assert!(w.store.delete(&spec, None).unwrap());
        let dir = w.start(item(1, source));
        let msg = w.failed(&dir, &hex_encode(&spec.digest));
        assert!(
            msg.contains("cold-boot spec") && msg.contains("blob not found"),
            "{msg}"
        );
    }

    #[test]
    fn vivid_image_wrong_spec_kind_fails_before_monitor_start() {
        let tmp = TestTempDir::new("vi-spec-kind");
        let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
        let (image, _) = w.image(b"app");
        let dir = w.start(item(1, SpawnSource::ColdBoot { spec: image }));
        let msg = w.failed(&dir, &hex_encode(&image.digest));
        assert!(msg.contains("expected IndexKind::Spec"), "{msg}");
    }

    #[test]
    fn vivid_image_unusable_cache_fails_at_job_start() {
        let tmp = TestTempDir::new("vi-cache");
        let cfg = config(&tmp);
        let cache = cfg.cache_dir.clone().unwrap();
        let mut w = Worker::new(&tmp, cfg, IMAGES);
        assert!(!cache.exists());
        fs::write(&cache, b"occupied").unwrap();
        let (image, source) = w.image(b"app");
        let dir = w.start(item(1, source));
        let msg = w.failed(&dir, cache.to_str().unwrap());
        assert!(
            msg.contains(&hex_encode(&image.digest)) && msg.contains("Not a directory"),
            "{msg}"
        );
        fs::remove_file(cache).unwrap();
        let next = item(2, source);
        w.start(next);
        w.ready(&[next]);
    }

    #[test]
    fn vivid_image_restart_reuses_lower_and_restores_read_only_mode() {
        let tmp = TestTempDir::new("vi-hit");
        let cfg = config(&tmp);
        let mut w = Worker::new(&tmp, cfg.clone(), IMAGES);
        let (image, source) = w.image(b"app");
        let first = item(1, source);
        w.start(first);
        w.ready(&[first]);
        let cache = cached(&tmp, image);
        let before = File::open(&cache).unwrap();
        assert!(w.store.delete(&image, None).unwrap());
        drop(w);
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o644)).unwrap();
        let mut w = Worker::new(&tmp, cfg, IMAGES);
        let job = item(2, source);
        let dir = w.start(job);
        w.ready(&[job]);
        for path in [cache, dir.join("lower.erofs")] {
            let meta = path.symlink_metadata().unwrap();
            assert_eq!(meta.ino(), before.metadata().unwrap().ino());
            assert_eq!(meta.mode() & 0o7777, 0o444);
        }
    }

    #[test]
    fn vivid_image_cache_symlink_is_rebuilt_without_touching_its_target() {
        for relative in [false, true] {
            let tmp = TestTempDir::new("vi-symlink");
            let mut w = Worker::new(&tmp, config(&tmp), IMAGES);
            let (image, source) = w.image(b"app");
            let (other, _) = w.image(b"other app");
            let outside = tmp.0.join("other.erofs");
            rvisor_image::build_root_lower(&w.store, &other, &outside).unwrap();
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).unwrap();
            let contents = fs::read(&outside).unwrap();
            let expected = tmp.0.join("expected.erofs");
            rvisor_image::build_root_lower(&w.store, &image, &expected).unwrap();
            let cache = cached(&tmp, image);
            fs::create_dir(cache.parent().unwrap()).unwrap();
            let target = if relative {
                Path::new("../other.erofs")
            } else {
                &outside
            };
            std::os::unix::fs::symlink(target, &cache).unwrap();
            let job = item(1, source);
            let dir = w.start(job);
            w.ready(&[job]);
            let lower = dir.join("lower.erofs");
            assert!(lower.symlink_metadata().unwrap().is_file());
            assert_eq!(
                lower.metadata().unwrap().ino(),
                cache.metadata().unwrap().ino()
            );
            assert!(fs::read(lower).unwrap() == fs::read(expected).unwrap());
            assert!(fs::read(&outside).unwrap() == contents);
            assert_eq!(outside.metadata().unwrap().mode() & 0o7777, 0o640);
        }
    }

    #[test]
    fn vivid_image_hard_link_failure_names_both_directories() {
        let tmp = TestTempDir::new("vi-link");
        let mut cfg = config(&tmp);
        // The cache on another file system, where this host has one that holds a lower.
        let skip = || eprintln!("skipped: no second file system that holds a lower");
        let path = Path::new("/dev/shm").join(tmp.0.file_name().unwrap());
        if fs::create_dir(&path).is_err() {
            return skip();
        }
        let cache = TestTempDir(path);
        if cache.0.metadata().unwrap().dev() == tmp.0.metadata().unwrap().dev() {
            return skip();
        }
        cfg.cache_dir = Some(cache.0.clone());
        let mut w = Worker::new(&tmp, cfg, IMAGES);
        let (image, source) = w.image(b"link");
        if rvisor_image::ensure_root_lower(&w.store, &image, &cache.0).is_err() {
            return skip();
        }
        let dir = w.start(item(1, source));
        let message = w.failed(&dir, "hard link");
        for path in [&dir, &cache.0] {
            assert!(message.contains(path.to_str().unwrap()), "{message}");
        }
    }
}

#[test]
fn terminate_tombstones_bounded_fifo_eviction() {
    let mut state = test_worker_state(30_000, 2_000);
    let overflow = 64usize;
    let total = MAX_TERMINATE_TOMBSTONES + overflow;

    for i in 0..total {
        let job_id = JobId::new(1, i as u64 + 1);
        let epoch = PlacementEpoch(1);
        state.record_terminate_tombstone(job_id, epoch);
        // Duplicate insert must not grow the queue or evict other entries.
        state.record_terminate_tombstone(job_id, epoch);
        assert!(state.terminate_tombstones.len() <= MAX_TERMINATE_TOMBSTONES);
        assert_eq!(
            state.terminate_tombstones.len(),
            state.terminate_tombstone_order.len()
        );
    }

    assert_eq!(state.terminate_tombstones.len(), MAX_TERMINATE_TOMBSTONES);
    assert_eq!(
        state.terminate_tombstone_order.len(),
        MAX_TERMINATE_TOMBSTONES
    );

    // Oldest `overflow` entries were evicted in FIFO order.
    for i in 0..overflow {
        assert!(
            !state
                .terminate_tombstones
                .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
        );
    }
    // Newest `MAX_TERMINATE_TOMBSTONES` entries remain present.
    for i in overflow..total {
        assert!(
            state
                .terminate_tombstones
                .contains(&(JobId::new(1, i as u64 + 1), PlacementEpoch(1)))
        );
    }
}

#[test]
fn exec_replay_full_returns_busy_without_evicting_and_admits_after_expiry() {
    use rvisor_protocol::{
        EXEC_REQUEST_WINDOW_MS, JobLimits, JobRuntime, WardenExec, WardenExecResult,
        WorkerExecRequest,
    };
    let tmp = TestTempDir::new("rvisor-unit-exec-replay");
    let shared = make_test_shared(
        &tmp,
        test_worker_state(30_000, 5_000),
        Arc::new(LocalSnapshotBackend),
        None,
    );
    *shared.exec_replay.lock().unwrap() =
        ExecReplayCache::with_capacity_and_window(2, EXEC_REQUEST_WINDOW_MS);

    let make_req_for = |job_id: JobId, id: u8, issued: u64| WorkerExecRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch: PlacementEpoch(1),
        request_id: [id; 16],
        issued_unix_ms: issued,
        exec: WardenExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 1000,
        },
        auth: [0; 32],
    };
    let t0 = 1_700_000_000_000u64;

    // Missing or unready sandboxes must fail placement lookup without consuming a replay entry.
    assert!(matches!(
        exec::run_at(&shared, make_req_for(JobId::new(0, 99), 9, t0), true, t0),
        WardenExecResult::Failed { code: -3, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

    let add_sandbox = |job_id: JobId, ready: bool| {
        let control = Arc::new(SandboxControl::new());
        if ready {
            control.mark_ready();
        }
        shared.state.lock().unwrap().sandboxes.insert(
            job_id,
            ActiveSandboxEntry {
                record: ActiveSandboxRecord {
                    job_id,
                    request_id: [0; 16],
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    worker_id: 1,
                    limits: JobLimits {
                        cpu_millis: 100,
                        memory_mib: 64,
                    },
                    deadline_unix_ms: u64::MAX,
                    control_socket_path: tmp.0.join(format!("no-{}.sock", job_id.sequence)),
                    exit_journal_path: tmp.0.join(format!("exit-{}.bin", job_id.sequence)),
                    runtime: JobRuntime::Rvisor,
                    is_image_build: false,
                    process_pid: 0,
                    process_start_ticks: 0,
                },
                control,
                console: None,
                tenant_id: 1,
                is_checkpointable: true,
                has_gpu: false,
                gpu_vram_mib: 0,
            },
        );
    };
    add_sandbox(JobId::new(0, 2), false);
    assert!(matches!(
        exec::run_at(&shared, make_req_for(JobId::new(0, 2), 9, t0), true, t0),
        WardenExecResult::Failed { code: -3, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 0);

    // Out-of-window fails with -74 before placement lookup.
    assert!(matches!(
        exec::run_at(
            &shared,
            make_req_for(JobId::new(0, 99), 9, t0 + EXEC_REQUEST_WINDOW_MS + 1),
            true,
            t0,
        ),
        WardenExecResult::Failed { code: -74, ref message }
            if message.contains("time window")
    ));

    let ready_job = JobId::new(0, 1);
    add_sandbox(ready_job, true);
    let make_req = |id: u8, issued: u64| make_req_for(ready_job, id, issued);

    // Admitted into the replay cache (reaches warden connect, which fails with -5 on missing sock).
    assert!(matches!(
        exec::run_at(&shared, make_req(1, t0), true, t0),
        WardenExecResult::Failed { code: -5, .. }
    ));
    assert!(matches!(
        exec::run_at(&shared, make_req(2, t0), true, t0),
        WardenExecResult::Failed { code: -5, .. }
    ));
    // Cache is full of live entries -> refuses with -16 (busy) without evicting id 1 or 2.
    assert!(matches!(
        exec::run_at(&shared, make_req(3, t0), true, t0),
        WardenExecResult::Failed { code: -16, .. }
    ));
    // Live entries 1 and 2 are still present (duplicate -> -74, not -16).
    assert!(matches!(
        exec::run_at(&shared, make_req(1, t0), true, t0),
        WardenExecResult::Failed { code: -74, ref message }
            if message.contains("duplicate")
    ));
    // At exact expiry boundary (t0 + window), entries are still live -> still busy (-16).
    let at_edge = t0 + EXEC_REQUEST_WINDOW_MS;
    assert!(matches!(
        exec::run_at(&shared, make_req(3, at_edge), true, at_edge),
        WardenExecResult::Failed { code: -16, .. }
    ));
    // One millisecond past expiry, entries 1 and 2 age out and id 3 is admitted.
    let after = at_edge + 1;
    assert!(matches!(
        exec::run_at(&shared, make_req(3, after), true, after),
        WardenExecResult::Failed { code: -5, .. }
    ));
    assert_eq!(shared.exec_replay.lock().unwrap().len(), 1);
}

#[test]
fn resolve_exit_result_enforces_build_receipt_invariants() {
    let tmp = TestTempDir::new("resolve-exit-result");
    let exit_journal = tmp.0.join("j-1-1-1.exit");
    let job_dir = bare::job_dir(&exit_journal);
    let receipt = BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x42; 32],
    );
    let base_record = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: 100,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Successful image build with no result file downgrades to Failed + ZERO.
    let mut rec = base_record;
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Failed);
    assert_eq!(rec.exit_code, -1);

    // Successful image build with valid result file returns receipt id.
    bare::write_result_atomic(&job_dir, receipt).unwrap();
    let mut rec = base_record;
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, receipt);
    assert_eq!(rec.reason, ExitReason::Exited);
    assert_eq!(rec.exit_code, 0);

    // Non-build Exited job always returns ZERO even if a result file or stop_manifest is present.
    let mut rec = base_record;
    let resolved = resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt));
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Exited);

    // Non-build Moved job with committed stop manifest carries it; without one returns ZERO.
    let mut rec = ExitRecord {
        reason: ExitReason::Moved,
        ..base_record
    };
    assert_eq!(
        resolve_exit_result(false, &mut rec, &exit_journal, Some(receipt)),
        receipt
    );
    assert_eq!(
        resolve_exit_result(false, &mut rec, &exit_journal, None),
        BlobId::ZERO
    );

    // Failed / non-zero image build returns ZERO without altering reason.
    let mut rec = ExitRecord {
        reason: ExitReason::Killed,
        exit_code: -1,
        ..base_record
    };
    let resolved = resolve_exit_result(true, &mut rec, &exit_journal, None);
    assert_eq!(resolved, BlobId::ZERO);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn drain_for_reclaim_uncommitted_snapshot_terminates_as_killed() {
    struct ShutdownDuringSnapshotBackend {
        manifest: BlobId,
        on_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl SnapshotBackend for ShutdownDuringSnapshotBackend {
        fn execute_snapshot(
            &self,
            task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            if let Some(cb) = self.on_snapshot.lock().unwrap().take() {
                cb();
            }
            Ok(crate::exposure::SnapshotExecution {
                manifest: self.manifest,
                captured_parts: task.parts,
                uploaded_bytes: 4096,
                cleared_dirty_bytes: 0,
                elapsed: Duration::from_millis(5),
                message: String::new(),
            })
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-reclaim-uncommitted");
    let manifest = BlobId::new(
        rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        [0x5A; 32],
    );
    let backend = Arc::new(ShutdownDuringSnapshotBackend {
        manifest,
        on_snapshot: Mutex::new(None),
    });
    let exposure_cfg =
        ExposureConfig::from_worker_flags(true, 120_000, Some(15_000), Some(100 * 1024 * 1024));
    let shared = Arc::new(
        WorkerShared::new_standalone(
            7,
            tmp.0.join("blobs"),
            tmp.0.join("journal"),
            exposure_cfg,
            Arc::clone(&backend) as Arc<dyn SnapshotBackend>,
        )
        .expect("create standalone worker"),
    );

    // Simulate shutdown flipping while the reclaim snapshot is in flight so `committed == false`.
    let shared_for_cb = Arc::clone(&shared);
    *backend.on_snapshot.lock().unwrap() = Some(Box::new(move || {
        shared_for_cb.state.lock().unwrap().shutdown = true;
    }));

    let job_id = JobId::new(1, 501);
    let epoch = PlacementEpoch(2);
    let control = Arc::new(SandboxControl::new());
    shared.register_live_sandbox(
        ActiveSandboxRecord {
            job_id,
            request_id: [0x11; 16],
            attempt: Attempt(1),
            epoch,
            worker_id: 7,
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 128,
            },
            deadline_unix_ms: u64::MAX,
            control_socket_path: tmp.0.join("ctrl.sock"),
            exit_journal_path: tmp.0.join("j.exit"),
            runtime: JobRuntime::Rvisor,
            is_image_build: false,
            process_pid: 0,
            process_start_ticks: 0,
        },
        Arc::clone(&control),
        PreemptionOutcome::Stop,
        16 * 1024 * 1024,
        false,
        true,
    );

    let report = shared.drain_for_reclaim(Duration::from_secs(5));
    assert_eq!(
        report,
        ReclaimDrainReport {
            total_jobs: 1,
            checkpointed: 0,
            terminated: 0,
            fallback_terminated: 1,
            unaccounted_jobs: 0,
        }
    );
    assert!(control.was_terminated());

    // Finalizing the resulting forced exit must keep `Killed` (not rewrite to `Moved`)
    // and carry no stop manifest.
    let mut exit_rec = ExitRecord {
        record_version: rvisor_protocol::RECORD_VERSION,
        job_id,
        worker_id: 7,
        epoch,
        attempt: Attempt(1),
        exit_code: -9,
        reason: ExitReason::Killed,
        exited_at_unix_ms: 200,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    assert_eq!(control.finalize_exit(&mut exit_rec), None);
    assert_eq!(exit_rec.reason, ExitReason::Killed);
}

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

#[test]
fn reattached_jobs_are_sampled_take_exit_sample_and_unregister_on_rollback() {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    use rvisor_warden_control::{WardenControlMessage, WardenStatus};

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
        (cg_job, 0x41u8, JobRuntime::Rvisor),
        (bare_job, 0x42u8, JobRuntime::Bare),
        (missing_job, 0x43u8, JobRuntime::Rvisor),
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
            let FrameRead::Frame(hdr, WardenControlMessage::QueryStatus) =
                reader.read_next(&mut stream).expect("read QueryStatus")
            else {
                panic!("expected QueryStatus");
            };
            write_warden_frame(
                &mut stream,
                &WardenControlMessage::Status(WardenStatus::Running),
                hdr.correlation_id,
            )
            .expect("write Status(Running)");
            if let Ok(rec) = rx.recv() {
                let _ = write_warden_frame(&mut stream, &WardenControlMessage::Exited(rec), 0);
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
        runtime: JobRuntime::Rvisor,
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

#[test]
fn gpu_retry_series_fake_warden_helper() {
    use std::os::unix::net::UnixListener;

    use rvisor_warden_control::WardenControlMessage;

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
    let WardenControlMessage::StartColdBoot(start) = msg else {
        panic!("expected StartColdBoot, got {msg:?}");
    };

    if attempt_num == 1 {
        // Drop socket after StartColdBoot so `after_spawn_ran == true` hits RetryableFailure.
        drop(stream);
        std::process::exit(1);
    }

    write_warden_frame(
        &mut stream,
        &WardenControlMessage::Ready,
        hdr.correlation_id,
    )
    .expect("send Ready");

    // Wait for Terminate from the test, then send clean Exited.
    loop {
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Terminate { .. })) => {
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
                let _ = write_warden_frame(&mut stream, &WardenControlMessage::Exited(rec), 0);
                break;
            }
            Ok(FrameRead::Timeout) => continue,
            _ => break,
        }
    }
}
