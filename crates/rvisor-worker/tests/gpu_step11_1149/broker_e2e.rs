use std::collections::HashSet;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    AdmitDecision, ExitReason, JobId, LeaderTerm, LeaseTerm, ReadyOutcome, SpawnBatch, SpawnSource,
    WorkerMessage,
};
use rvisor_warden_gpu::scrub::{GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber};
use rvisor_worker::{
    DEFAULT_IMDS_POLL_INTERVAL_MS, GpuBrokerConfig, GpuBrokerManager, GpuScrubAdapter,
    PersistedGpuScrubAdapter, WorkerConfig,
};

use crate::harness::{
    BrokerCleanupGuard, MockCgroupFactory, MockCgroupOp, TempDir, accept_and_join_with_probe,
    make_spawn_item, non_root_uid_gid, recv_worker_msg, send_worker_msg,
    setup_synthetic_nvidia_sysfs, wait_for_exit_report, wait_for_ready_or_fail, wait_until,
    write_executable_script,
};

#[test]
fn worker_gpu_job_bypasses_pool_restarts_broker_on_failed_launch_and_cleans_up_in_order() {
    run_broker_job(BrokerJob::Gpu);
}

#[test]
fn gpu_scrub_no_card_by_accident() {
    run_broker_job(BrokerJob::Cpu);
}

#[test]
fn gpu_scrub_changed_uuid_fails_start_and_releases_dirty() {
    run_broker_job(BrokerJob::ReplaceUuid);
}

#[test]
fn gpu_scrub_disappearing_nvidia_fails_broker_restart() {
    run_broker_job(BrokerJob::RemoveNvidiaOnRetry);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BrokerJob {
    Cpu,
    Gpu,
    ReplaceUuid,
    RemoveNvidiaOnRetry,
    Mixed,
}

#[test]
fn gpu_request_mixed_models_from_admission_to_warden() {
    run_broker_job(BrokerJob::Mixed);
}

fn run_broker_job(case: BrokerJob) {
    let requests_gpu = case != BrokerJob::Cpu;
    let dir = TempDir::new("gpu11-e2e");
    let sysfs = dir.path().join("sysfs");
    let (first, mig) = setup_synthetic_nvidia_sysfs(&sysfs);
    let whole_slot = if case == BrokerJob::Mixed {
        fs::remove_dir_all(sysfs.join("proc/driver/nvidia/capabilities/gpu2")).unwrap();
        GpuSlotKey::whole_gpu(mig.host_minor, mig.uuid)
    } else {
        first
    };

    let cgroup_parent = dir.path().join("broker-cgroups");
    let state_dir = dir.path().join("broker-state");
    let driver_layer = dir.path().join("nvidia-driver-layer");
    let mark_dir = dir.path().join("clean-marks");
    let blob_dir = dir.path().join("blobs");
    let journal_dir = dir.path().join("journal");
    fs::create_dir_all(&cgroup_parent).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&driver_layer).unwrap();
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let broker_log = dir.path().join("broker-spawns.log");
    let broker_script = write_executable_script(
        dir.path(),
        "fake-gpuio-broker.sh",
        &format!(
            "#!/bin/sh\necho \"pid=$$ args=$*\" >> \"{}\"\necho READY\nexec sleep 60\n",
            broker_log.display()
        ),
    );

    let warden_args_log = dir.path().join("warden-args.log");
    let attempt_file = dir.path().join("warden-attempt.txt");
    if !requests_gpu {
        fs::write(&attempt_file, "1").unwrap();
    }
    let test_exe = std::env::current_exe().expect("current_exe");
    let before_warden = if case == BrokerJob::RemoveNvidiaOnRetry {
        format!(
            "case \" $* \" in *' --gpu-broker '*) rm -f '{}';; esac",
            sysfs.join("proc/driver/nvidia/version").display()
        )
    } else {
        String::new()
    };
    let warden_script = write_executable_script(
        dir.path(),
        "fake-warden.sh",
        &format!(
            "#!/bin/sh\n\
             {before_warden}\n\
             echo \"ARGS: $*\" >> \"{args_log}\"\n\
             SOCK=\"\"\n\
             PREV=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$PREV\" = \"--control-socket\" ]; then SOCK=\"$arg\"; fi\n\
               PREV=\"$arg\"\n\
             done\n\
             export RVISOR_GPU11_WARDEN_SOCKET=\"$SOCK\"\n\
             export RVISOR_GPU11_ATTEMPT_FILE=\"{attempt}\"\n\
             exec \"{exe}\" --exact harness::gpu_step11_fake_warden_helper --nocapture\n",
            args_log = warden_args_log.display(),
            attempt = attempt_file.display(),
            exe = test_exe.display(),
        ),
    );

    // Set up injected GpuBrokerManager + PersistedGpuScrubAdapter (1 clean whole-GPU slot).
    let (uid, gid) = non_root_uid_gid();
    let cgroup_factory = MockCgroupFactory::new();
    let mut broker_cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &broker_script, uid, gid);
    broker_cfg.sysfs_root = sysfs;
    broker_cfg.nvidia_driver_layer = Some(driver_layer.clone());
    let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        broker_cfg,
        Arc::new(cgroup_factory.clone()),
    ));

    let scrub_adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            if case == BrokerJob::Mixed {
                vec![first, whole_slot]
            } else {
                vec![whole_slot]
            },
            "boot-e2e",
            &mark_dir,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .expect("scrub adapter"),
    );
    scrub_adapter.scrub_slot(&first).unwrap();
    assert!(scrub_adapter.slot_state(&first).unwrap().is_clean());

    if case == BrokerJob::ReplaceUuid {
        let info = dir
            .path()
            .join("sysfs/proc/driver/nvidia/gpus/0000:01:00.0/information");
        let text = fs::read_to_string(&info).unwrap().replace(
            &whole_slot.uuid.to_string(),
            "GPU-bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        );
        fs::write(info, text).unwrap();
    }

    // Fake control plane TCP listener on ephemeral 127.0.0.1:0.
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind control plane");
    let cp_addr: SocketAddr = cp_listener.local_addr().expect("local_addr");

    let cfg = WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir,
        warden_bin: Some(warden_script),
        identity: Some("w-gpu-step11".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size: usize::from(requests_gpu), // GPU jobs must bypass the idle pool.
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        pager_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: (case == BrokerJob::Mixed).then(|| "/bin/false".into()),
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: Some(driver_layer.clone()),
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        drain_sock: None,
        drain_control: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: Some(Arc::clone(&broker_mgr)),
        gpu_scrub_adapter: Some(Arc::clone(&scrub_adapter) as Arc<dyn GpuScrubAdapter>),
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
        bucket_credential_resolver: None,
    };

    let job_id = JobId::new(3, 42);
    let mut broker_guard = BrokerCleanupGuard::new(broker_mgr.clone());
    broker_guard.track(job_id);
    thread::scope(|scope| {
        let worker_handle = scope.spawn(move || rvisor_worker::worker::run(cfg));
        let (mut cp, probe) = accept_and_join_with_probe(&cp_listener);
        if case == BrokerJob::Mixed {
            assert_eq!(probe.gpu_count, 2);
            assert_eq!(probe.gpu_classes.len(), 2);
        } else {
            assert_eq!(probe.gpu_count, 0);
            assert!(probe.gpu_classes.is_empty());
        }

        if case == BrokerJob::Mixed {
            for (seq, count, kind, bare, reason) in [
                (
                    31,
                    1,
                    "a100",
                    false,
                    rvisor_protocol::RefusalReason::NoCapacity,
                ),
                (
                    32,
                    1,
                    "l40s",
                    false,
                    rvisor_protocol::RefusalReason::NoCapacity,
                ),
                (33, 2, "", false, rvisor_protocol::RefusalReason::NoCapacity),
                (34, 1, "", true, rvisor_protocol::RefusalReason::InvalidSpec),
            ] {
                let mut item = make_spawn_item(JobId::new(3, seq), 99, 1);
                item.gpu_count = count;
                if !kind.is_empty() {
                    item.gpu_kind = rvisor_protocol::GpuKind::new(kind).unwrap();
                }
                if bare {
                    let SpawnSource::ColdBoot { spec } = item.source else {
                        unreachable!()
                    };
                    item.source = SpawnSource::Bare { spec };
                    item.runtime = rvisor_protocol::JobRuntime::Bare;
                }
                send_worker_msg(
                    &mut cp,
                    &WorkerMessage::SpawnBatch(SpawnBatch {
                        leader_term: LeaderTerm(1),
                        lease_term: LeaseTerm(1),
                        items: vec![item],
                    }),
                    seq,
                );
                let (_, reply) = recv_worker_msg(&mut cp);
                assert!(
                    matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(reason)),
                    "{reply:?}"
                );
            }
            scrub_adapter.scrub_slot(&whole_slot).unwrap();
        }
        let mut item = make_spawn_item(job_id, 99, 1);
        if case == BrokerJob::Mixed {
            item.gpu_kind = rvisor_protocol::GpuKind::new("a100").unwrap();
        }
        item.gpu_count = u16::from(requests_gpu);
        send_worker_msg(
            &mut cp,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                items: vec![item],
            }),
            10,
        );

        let (_, admit) = recv_worker_msg(&mut cp);
        assert!(matches!(
            admit,
            WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Admitted
        ));

        let outcome = wait_for_ready_or_fail(&mut cp, job_id);
        if matches!(
            case,
            BrokerJob::ReplaceUuid | BrokerJob::RemoveNvidiaOnRetry
        ) {
            let difference = if case == BrokerJob::ReplaceUuid {
                "GPU-bbbbbbbb"
            } else {
                "backend is absent"
            };
            assert!(
                matches!(&outcome, ReadyOutcome::Failed { message, .. } if message.contains(&whole_slot.uuid.to_string()) && message.contains(difference)),
                "{outcome:?}"
            );
            assert!(wait_until(Duration::from_secs(3), || scrub_adapter
                .slot_state(&whole_slot)
                .unwrap()
                .is_dirty()));
            assert_eq!(
                fs::read_to_string(&broker_log)
                    .unwrap_or_default()
                    .lines()
                    .count(),
                usize::from(case == BrokerJob::RemoveNvidiaOnRetry)
            );
            return;
        }
        assert!(
            matches!(outcome, ReadyOutcome::Ready { .. }),
            "expected Ready after broker restart + retry, got {outcome:?}"
        );

        let exit_rec = wait_for_exit_report(&mut cp, job_id);
        assert_eq!(exit_rec.reason, ExitReason::Exited);
        assert_eq!(exit_rec.exit_code, 0);

        if !requests_gpu {
            drop(cp);
            worker_handle.join().unwrap().unwrap();
            assert!(scrub_adapter.slot_state(&whole_slot).unwrap().is_clean());
            assert!(!broker_log.exists(), "CPU job started a broker");
            let args = fs::read_to_string(warden_args_log).unwrap();
            assert!(args.contains("--control-socket"), "{args}");
            assert!(
                !args.contains("--gpu-") && !args.contains("--nvidia-"),
                "{args}"
            );
            return;
        }

        // Wait for cleanup hook to finish broker teardown + slot dirty mark.
        assert!(
            wait_until(Duration::from_secs(3), || {
                scrub_adapter.slot_state(&whole_slot).unwrap().is_dirty()
                    && cgroup_factory
                        .ops()
                        .iter()
                        .filter(|op| matches!(op, MockCgroupOp::Remove(_)))
                        .count()
                        >= 2
            }),
            "timed out waiting for GPU slot cleanup & broker teardown; slot={:?} ops={:?}",
            scrub_adapter.slot_state(&whole_slot),
            cgroup_factory.ops()
        );

        drop(cp);
        worker_handle
            .join()
            .expect("worker thread")
            .expect("worker exit");

        // 1. Verify broker was spawned TWICE (initial spawn + restart_for_job before warden retry)
        //    with distinct PIDs.
        let broker_lines: Vec<String> = fs::read_to_string(&broker_log)
            .expect("read broker log")
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(
            broker_lines.len(),
            2,
            "expected 2 broker spawns (initial + restart before retry), got: {broker_lines:?}"
        );
        let pids: HashSet<&str> = broker_lines
            .iter()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert_eq!(
            pids.len(),
            2,
            "restarted broker must have a fresh PID: {broker_lines:?}"
        );

        // 2. Verify cgroup ops show 2 creates and >= 2 kills & removes (restart + final cleanup).
        let ops = cgroup_factory.ops();
        let create_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Create { .. }))
            .count();
        let kill_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Kill(_)))
            .count();
        let remove_count = ops
            .iter()
            .filter(|op| matches!(op, MockCgroupOp::Remove(_)))
            .count();
        assert_eq!(create_count, 2, "expected 2 cgroup creates: {ops:?}");
        assert!(
            kill_count >= 2 && remove_count >= 2,
            "expected both initial and restarted brokers to be killed and removed: {ops:?}"
        );

        // 3. Verify warden was invoked with GPU flags (bypassing the idle pool!) on BOTH attempts.
        let warden_lines: Vec<String> = fs::read_to_string(&warden_args_log)
            .expect("read warden args log")
            .lines()
            .map(String::from)
            .collect();
        let gpu_warden_lines: Vec<&String> = warden_lines
            .iter()
            .filter(|l| l.contains("--gpu-broker"))
            .collect();
        assert_eq!(
            gpu_warden_lines.len(),
            2,
            "expected 2 GPU warden launches (attempt 1 fail + attempt 2 retry), got: {warden_lines:?}"
        );
        if case == BrokerJob::Mixed {
            assert!(scrub_adapter.slot_state(&first).unwrap().is_clean());
        }
        for line in &gpu_warden_lines {
            if case == BrokerJob::Mixed {
                assert!(
                    line.contains(&whole_slot.uuid.to_string())
                        && line.contains("model=NVIDIA A100"),
                    "{line}"
                );
                assert!(!line.contains(&first.uuid.to_string()), "{line}");
            }
            assert!(
                line.contains("--nvidia-driver 580.196.11"),
                "missing driver: {line}"
            );
            assert!(
                line.contains("--nvidia-gpu "),
                "missing --nvidia-gpu: {line}"
            );
            assert!(
                line.contains(&format!("--nvidia-driver-layer {}", driver_layer.display())),
                "missing --nvidia-driver-layer: {line}"
            );
        }

        // 4. After job exit and cleanup hook, the slot is marked Dirty awaiting scrub;
        //    scrubbing transitions it cleanly back to Clean.
        assert!(scrub_adapter.slot_state(&whole_slot).unwrap().is_dirty());
        let after_scrub = scrub_adapter.scrub_slot(&whole_slot).expect("scrub slot");
        assert!(after_scrub.is_clean());
    });
}
