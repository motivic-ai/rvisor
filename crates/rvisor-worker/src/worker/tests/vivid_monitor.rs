use super::*;

/// What the stand-in monitor does with its start.
#[derive(Clone, Copy, Eq, PartialEq)]
enum MonitorStart {
    Ready,
    Refused,
    /// Keeps answering lease renewals and never says `Ready`.
    AnswersRenewalsOnly,
}

fn exercise_vivid_launch(
    source: SpawnSource,
    monitor: MonitorStart,
    on_ready: impl FnOnce(&WorkerShared, SpawnItem, rvisor_warden_control::RuntimeControlMessage),
) -> JournalData {
    use rvisor_warden_control::{ExitJournal, RuntimeControlMessage};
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
        if let Some(handle) = process_single_spawn_item(
            &shared,
            &writer,
            9,
            LeaderTerm(1),
            LeaseTerm(1),
            item.clone(),
        )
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
                Path::new("--blob-dir"),
                &shared.blob_dir,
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
                        if try_send(RuntimeControlMessage::RenewLeaseAck, 1).is_ok() {
                            sent += 1;
                        }
                        thread::sleep(Duration::from_millis(4));
                    }
                    // Send one final pre-deadline ack around `deadline - 4 ms` and wait for
                    // the worker to process every pre-deadline ack so it re-enters `read_once`
                    // right before `deadline` (20 ms timeout cannot expire until ~`deadline + 16 ms`).
                    if !failed.load(Ordering::Acquire)
                        && now_unix_ms() < item.deadline_unix_ms
                        && try_send(RuntimeControlMessage::RenewLeaseAck, 1).is_ok()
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
                        if try_send(RuntimeControlMessage::RenewLeaseAck, 1).is_err() {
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
                RuntimeControlMessage::Error {
                    code: -95,
                    message: "start refused".into(),
                },
                1,
            );
            assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                if matches!(&ev.outcome, ReadyOutcome::Failed { code: -95, message } if message == "start refused")));
        } else {
            send(RuntimeControlMessage::Ready, 1);
            assert!(matches!(reply(), WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Ready { .. })));
            assert_eq!(*runtimes.lock().unwrap(), [JobRuntime::Vivid]);
            on_ready(&shared, item, start);
            ExitJournal::write_atomic(&journal, &record).unwrap();
            send(RuntimeControlMessage::Exited(record), 2);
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
        assert!(entry.is_checkpointable && !entry.has_gpu && entry.console.is_none());
    });
}

#[test]
fn vivid_cold_boot_carries_the_remaining_fenced_lease() {
    exercise_vivid_launch(
        VIVID_COLD_BOOT,
        MonitorStart::Ready,
        |shared, item, start| {
            let rvisor_warden_control::RuntimeControlMessage::StartColdBoot(start) = start else {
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
            let rvisor_warden_control::RuntimeControlMessage::StartFromManifest(start) = start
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

#[test]
fn vivid_cpu_tag_admission_defaults_and_refuses_unsupported_tag() {
    let tmp = TestTempDir::new("rvisor-unit-vivid-cpu-tag");
    let monitor_bin = tmp.0.join("monitor");
    crate::vivid::write_script(&monitor_bin, "exit 0");
    let monitor = Monitor::new(
        VividConfig {
            monitor_bin,
            cache_dir: None,
            initrd: None,
            upper_mib: 1024,
            monitor_args: vec!["--kernel=/boot/vmlinux".into()],
        },
        crate::vivid::VividCaps {
            partial_restore: true,
            overlay: false,
            agent: false,
            machine_view_digest: [0x55; 32],
            cpu_tags: vec!["x86_64-v2".into(), "x86_64-v3".into()],
        },
    );
    let (shared, writer, _replies) = vivid_test_worker(&tmp, Some(monitor), Vec::new());

    // 1. Cold boot with no explicit tag defaults to monitor's last advertised tag (`x86_64-v3`).
    let mut state = shared.state.lock().unwrap();
    let cold = vivid_item(JobId::new(3, 60), VIVID_COLD_BOOT);
    let admission = admit_fresh_item(
        &shared,
        &mut state,
        &writer,
        1,
        LeaderTerm(1),
        now_unix_ms(),
        Ok(()),
        cold,
    )
    .unwrap();
    let ItemAdmission::Launch(spec) = admission else {
        panic!("expected Launch for default cold boot");
    };
    assert_eq!(spec.vivid_cpu_tag.as_deref(), Some("x86_64-v3"));
    assert_eq!(
        state.sandboxes[&JobId::new(3, 60)].vivid_cpu_tag.as_deref(),
        Some("x86_64-v3")
    );
    assert!(state.sandboxes[&JobId::new(3, 60)].is_checkpointable);

    // 2. Explicit supported tag is honored.
    let mut explicit = vivid_item(JobId::new(3, 61), VIVID_COLD_BOOT);
    explicit.vivid_cpu_tag = Some("x86_64-v2".into());
    let admission = admit_fresh_item(
        &shared,
        &mut state,
        &writer,
        2,
        LeaderTerm(1),
        now_unix_ms(),
        Ok(()),
        explicit,
    )
    .unwrap();
    let ItemAdmission::Launch(spec) = admission else {
        panic!("expected Launch for explicit supported tag");
    };
    assert_eq!(spec.vivid_cpu_tag.as_deref(), Some("x86_64-v2"));
    assert_eq!(
        state.sandboxes[&JobId::new(3, 61)].vivid_cpu_tag.as_deref(),
        Some("x86_64-v2")
    );

    // 3. Explicit unsupported tag is refused with `RefusalReason::UnsupportedBuild`.
    let mut unsupported = vivid_item(JobId::new(3, 62), VIVID_COLD_BOOT);
    unsupported.vivid_cpu_tag = Some("x86_64-v4".into());
    let admission = admit_fresh_item(
        &shared,
        &mut state,
        &writer,
        3,
        LeaderTerm(1),
        now_unix_ms(),
        Ok(()),
        unsupported,
    )
    .unwrap();
    assert!(matches!(
        admission,
        ItemAdmission::Refuse(RefusalReason::UnsupportedBuild)
    ));
    assert!(!state.sandboxes.contains_key(&JobId::new(3, 62)));

    // 4. Manifest restore without explicit tag leaves `vivid_cpu_tag` as `None`.
    let manifest_item = vivid_item(
        JobId::new(3, 63),
        SpawnSource::Manifest {
            manifest: BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0x99; 32]),
            spec: BlobId::ZERO,
        },
    );
    let admission = admit_fresh_item(
        &shared,
        &mut state,
        &writer,
        4,
        LeaderTerm(1),
        now_unix_ms(),
        Ok(()),
        manifest_item,
    )
    .unwrap();
    let ItemAdmission::Launch(spec) = admission else {
        panic!("expected Launch for manifest restore without explicit tag");
    };
    assert_eq!(spec.vivid_cpu_tag, None);
    assert_eq!(state.sandboxes[&JobId::new(3, 63)].vivid_cpu_tag, None);
}

#[test]
fn vivid_snapshot_response_carries_cpu_tag_and_machine_view_digest() {
    use rvisor_blob::{BlobStore, LocalDirStore};

    struct FixedManifestBackend {
        manifest: BlobId,
        payload: Vec<u8>,
    }
    impl SnapshotBackend for FixedManifestBackend {
        fn execute_snapshot(
            &self,
            task: SnapshotTask<'_>,
        ) -> Result<crate::exposure::SnapshotExecution, String> {
            let store = LocalDirStore::open(task.blob_dir).map_err(|e| e.to_string())?;
            store
                .put(&self.manifest, &self.payload)
                .map_err(|e| e.to_string())?;
            Ok(crate::exposure::SnapshotExecution {
                manifest: self.manifest,
                captured_parts: SnapshotParts::FS_AND_MEMORY,
                cleared_dirty_bytes: 0,
                uploaded_bytes: 0,
                elapsed: Duration::from_millis(1),
                message: "ok".into(),
            })
        }
    }

    let tmp = TestTempDir::new("rvisor-unit-vivid-snap-meta");
    let monitor_bin = tmp.0.join("monitor");
    crate::vivid::write_script(&monitor_bin, "exit 0");
    let host_view_digest = [0xAA; 32];
    let manifest_view_digest = [0xBB; 32];
    let make_worker = |manifest_digest_byte: u8, payload: Vec<u8>| {
        let monitor = Monitor::new(
            VividConfig {
                monitor_bin: monitor_bin.clone(),
                cache_dir: None,
                initrd: None,
                upper_mib: 1024,
                monitor_args: Vec::new(),
            },
            crate::vivid::VividCaps {
                partial_restore: true,
                overlay: false,
                agent: false,
                machine_view_digest: host_view_digest,
                cpu_tags: vec!["x86_64-v3".into()],
            },
        );
        let (mut shared, _writer, _replies) = vivid_test_worker(&tmp, Some(monitor), Vec::new());
        Arc::get_mut(&mut shared).unwrap().snapshot_backend = Arc::new(FixedManifestBackend {
            manifest: BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [manifest_digest_byte; 32]),
            payload,
        });
        shared
    };

    // Case 1: RVVM0001 v1 manifest blob embeds `machine_view_digest` at bytes `[24..56]`:
    // magic(8) + version(4) + arch(1) + parts(2) + ram_bytes(8) + vcpus(1) = 24 bytes.
    let mut rvvm_payload = vec![0u8; 64];
    rvvm_payload[..8].copy_from_slice(b"RVVM0001");
    rvvm_payload[8..12].copy_from_slice(&1u32.to_le_bytes());
    rvvm_payload[24..56].copy_from_slice(&manifest_view_digest);
    let shared = make_worker(0x41, rvvm_payload);
    let job_id = JobId::new(3, 70);
    let epoch = PlacementEpoch(1);
    let control = Arc::new(SandboxControl::new());
    control.mark_ready();
    {
        let mut state = shared.state.lock().unwrap();
        let mut entry = starting_entry(job_id, epoch);
        entry.record.runtime = JobRuntime::Vivid;
        entry.control = Arc::clone(&control);
        entry.is_checkpointable = true;
        entry.vivid_cpu_tag = Some("x86_64-v3".into());
        state.sandboxes.insert(job_id, entry);
    }
    let resp = shared.handle_snapshot_request_sync(SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch,
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    });
    assert_eq!(resp.status, SnapshotStatus::Committed);
    assert_eq!(resp.vivid_cpu_tag.as_deref(), Some("x86_64-v3"));
    assert_eq!(resp.vivid_machine_view_digest, manifest_view_digest);

    // Case 2: Non-RVVM0001 manifest blob falls back to monitor's `machine_view_digest()`.
    let shared_fallback = make_worker(0x42, b"plain-manifest".to_vec());
    let control2 = Arc::new(SandboxControl::new());
    control2.mark_ready();
    {
        let mut state = shared_fallback.state.lock().unwrap();
        let mut entry = starting_entry(job_id, epoch);
        entry.record.runtime = JobRuntime::Vivid;
        entry.control = Arc::clone(&control2);
        entry.is_checkpointable = true;
        entry.vivid_cpu_tag = None;
        state.sandboxes.insert(job_id, entry);
    }
    let resp2 = shared_fallback.handle_snapshot_request_sync(SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch,
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    });
    assert_eq!(resp2.status, SnapshotStatus::Committed);
    assert_eq!(resp2.vivid_cpu_tag, None);
    assert_eq!(resp2.vivid_machine_view_digest, host_view_digest);

    // Case 3: Unsupported RVVM0001 manifest version falls back to monitor's `machine_view_digest()`.
    let mut bad_ver_payload = vec![0u8; 64];
    bad_ver_payload[..8].copy_from_slice(b"RVVM0001");
    bad_ver_payload[8..12].copy_from_slice(&2u32.to_le_bytes());
    bad_ver_payload[24..56].copy_from_slice(&manifest_view_digest);
    let shared_bad_ver = make_worker(0x43, bad_ver_payload);
    let control3 = Arc::new(SandboxControl::new());
    control3.mark_ready();
    {
        let mut state = shared_bad_ver.state.lock().unwrap();
        let mut entry = starting_entry(job_id, epoch);
        entry.record.runtime = JobRuntime::Vivid;
        entry.control = Arc::clone(&control3);
        entry.is_checkpointable = true;
        entry.vivid_cpu_tag = None;
        state.sandboxes.insert(job_id, entry);
    }
    let resp3 = shared_bad_ver.handle_snapshot_request_sync(SnapshotRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        job_id,
        epoch,
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    });
    assert_eq!(resp3.status, SnapshotStatus::Committed);
    assert_eq!(resp3.vivid_machine_view_digest, host_view_digest);
}
