use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_infra_autoscaler::{
    AutoscalerHost, AwsDriver, AwsDriverConfig, CloudEventOutcome, CloudInstanceId, CommittedPass,
    DrainConfig, DrainOrchestrator, DrainTrigger, DrainTriggerKind, HardLossTrigger, HostedJob,
    JobDrainDisposition, Locality, MaintenanceKind, NoticeSource, SourceWorkerState,
    TargetBandScalePolicy, WorkerDrainTarget, format_rfc3339_unix_ms, parse_rfc3339_unix_ms,
};
use rvisor_protocol::{
    HostArch, JobId, JobRuntime, JobTier, LeaseTerm, PlacementEpoch, PreemptionOutcome,
};

use crate::harness::{MockAwsTransport, RecordingDrainBackend, make_blob, make_probe};

// ---------------------------------------------------------------------------
// 2. M5 Demo 6 (With Notice): Smallest-Residue-First Drain & Locality Ranking
// ---------------------------------------------------------------------------

#[test]
fn m5_demo6_reclaim_with_notice_smallest_residue_locality_and_zero_loss() {
    let build = [0x55; 32];
    let src_loc = Locality::new("us-east-1", "us-east-1a", "vpc-alpha");
    let now_ms = parse_rfc3339_unix_ms("2026-11-29T03:03:00Z").unwrap();
    let deadline_ms = now_ms + 120_000;

    let transport = MockAwsTransport::default();
    transport.set_imds_spot_action(Some(format!(
        r#"{{"action":"terminate","time":"{}"}}"#,
        format_rfc3339_unix_ms(deadline_ms)
    )));
    let mut aws_cfg =
        AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-alpha", "http://ec2.mock");
    aws_cfg.imds_endpoint = Some("http://169.254.169.254".to_owned());
    aws_cfg.local_instance_id = Some(CloudInstanceId::new("i-spot-src-01"));

    let driver = AwsDriver::with_clock(aws_cfg, transport, Arc::new(move || now_ms));
    driver
        .register_worker_instance(CloudInstanceId::new("i-spot-src-01"), 100)
        .unwrap();

    let mib = 1024 * 1024;
    let job_a_large_move = HostedJob {
        job_id: JobId::new(1, 10),
        tenant_id: 1,
        shape_class: 1,
        hardware: None,
        runtime: JobRuntime::Rvisor,
        tier: JobTier::Spot,
        preemption_outcome: PreemptionOutcome::Move,
        epoch: PlacementEpoch(1),
        cpu_millis: 1000,
        memory_mib: 2048,
        dirty_bytes: 500 * mib,
        checkpointable: true,
        warden_build_digest: build,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(1),
            committed_at_unix_ms: now_ms - 5_000,
        }),
        pass_interval_ms: 15_000,
        region_pinned: false,
    };
    let job_b_small_move = HostedJob {
        job_id: JobId::new(1, 11),
        dirty_bytes: 40 * mib,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(2),
            committed_at_unix_ms: now_ms - 4_000,
        }),
        ..job_a_large_move.clone()
    };
    let job_c_stop = HostedJob {
        job_id: JobId::new(1, 12),
        preemption_outcome: PreemptionOutcome::Stop,
        dirty_bytes: 120 * mib,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(3),
            committed_at_unix_ms: now_ms - 3_000,
        }),
        ..job_a_large_move.clone()
    };
    let job_d_mid_move = HostedJob {
        job_id: JobId::new(1, 13),
        dirty_bytes: 200 * mib,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(4),
            committed_at_unix_ms: now_ms - 2_000,
        }),
        ..job_a_large_move.clone()
    };
    let job_e_terminate = HostedJob {
        job_id: JobId::new(1, 14),
        preemption_outcome: PreemptionOutcome::Terminate,
        dirty_bytes: 2048 * mib,
        last_committed_pass: None,
        ..job_a_large_move.clone()
    };

    let source = SourceWorkerState {
        worker_id: 100,
        instance_id: Some(CloudInstanceId::new("i-spot-src-01")),
        lease_term: LeaseTerm(7),
        shape_class: 1,
        locality: src_loc.clone(),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 3,
        jobs: vec![
            job_a_large_move.clone(),
            job_b_small_move.clone(),
            job_c_stop.clone(),
            job_d_mid_move.clone(),
            job_e_terminate.clone(),
        ],
    };

    let probe = make_probe(HostArch::Arm64, true, true, 0, 4000, 8192, build);
    let targets = vec![
        WorkerDrainTarget {
            worker_id: 201,
            shape_class: 1,
            hardware: None,
            locality: Locality::new("us-west-2", "us-west-2a", "vpc-west"),
            probe: probe.clone(),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 1000,
            free_memory_mib: 2048,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 202,
            shape_class: 1,
            hardware: None,
            locality: Locality::new("us-east-1", "us-east-1b", "vpc-other"),
            probe: probe.clone(),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 1000,
            free_memory_mib: 2048,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 203,
            shape_class: 1,
            hardware: None,
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-beta"),
            probe: probe.clone(),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 1000,
            free_memory_mib: 2048,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 204,
            shape_class: 1,
            hardware: None,
            locality: src_loc,
            probe: probe.clone(),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 1000,
            free_memory_mib: 2048,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 205,
            shape_class: 1,
            hardware: None,
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
            probe: probe.clone(),
            draining: true,
            rebalance_cordoned: false,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 206,
            shape_class: 1,
            hardware: None,
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
            probe,
            draining: false,
            rebalance_cordoned: true,
            free_cpu_millis: 4000,
            free_memory_mib: 8192,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
    ];

    let mut host = AutoscalerHost::new(TargetBandScalePolicy::default(), driver);
    let mut sources = BTreeMap::new();
    sources.insert(100, source);
    let mut backend = RecordingDrainBackend::new(100 * mib, 3);

    let events = host
        .process_cloud_events(now_ms, &sources, &targets, &mut backend)
        .unwrap();
    assert_eq!(events.len(), 1);
    let CloudEventOutcome::ReclaimDrained(report) = &events[0] else {
        panic!("expected ReclaimDrained outcome, got {:?}", events[0]);
    };

    assert!(report.cordoned);
    assert!(!report.duplicate_suppressed);
    assert_eq!(report.flushed_exits, 3);
    assert_eq!(backend.cordons, vec![(100, LeaseTerm(7), deadline_ms)]);
    assert_eq!(report.exposure_bytes_excluding_terminate, 860 * mib);
    assert!(report.exposure_within_invariant);

    let expected_order = vec![
        job_b_small_move.job_id,
        job_c_stop.job_id,
        job_d_mid_move.job_id,
        job_a_large_move.job_id,
    ];
    assert_eq!(report.drain_order, expected_order);
    assert_eq!(backend.uploaded_order, expected_order);

    assert_eq!(backend.resumed.len(), 3);
    assert_eq!(backend.resumed[0].0, job_b_small_move.job_id);
    assert_eq!(backend.resumed[0].1, 204);
    assert_eq!(backend.resumed[1].0, job_d_mid_move.job_id);
    assert_eq!(backend.resumed[1].1, 203);
    assert_eq!(backend.resumed[2].0, job_a_large_move.job_id);
    assert_eq!(backend.resumed[2].1, 202);

    assert_eq!(backend.maintenance_notices.len(), 5);
    assert!(backend.maintenance_notices.iter().any(|(_, jid, n)| {
        *jid == job_b_small_move.job_id
            && n.kind == MaintenanceKind::Migrate
            && n.format_line(now_ms).ends_with(" migrate 120000")
    }));

    assert_eq!(report.continued_without_rollback, 3);
    assert_eq!(report.continued_after_rollback, 0);
    assert_eq!(report.max_rollback_age_ms, 0);
    assert_eq!(report.stopped_with_snapshot, 1);
    assert_eq!(report.stopped_with_rollback_snapshot, 0);
    assert_eq!(report.terminated_by_policy, 1);
    assert_eq!(report.lost, 0);
    assert!(report.is_complete());
    assert!(report.zero_rollback_and_loss());
}

#[test]
fn m5_demo6_zero_spare_capacity_falls_back_to_stopped_with_snapshot() {
    let build = [0x33; 32];
    let now_ms = 500_000;
    let deadline_ms = now_ms + 120_000;
    let mib = 1024 * 1024;

    let jobs: Vec<HostedJob> = (1..=3)
        .map(|seq| HostedJob {
            job_id: JobId::new(2, seq),
            tenant_id: 9,
            shape_class: 1,
            hardware: None,
            runtime: JobRuntime::Rvisor,
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            epoch: PlacementEpoch(1),
            cpu_millis: 2000,
            memory_mib: 4096,
            dirty_bytes: seq * 50 * mib,
            checkpointable: true,
            warden_build_digest: build,
            last_committed_pass: Some(CommittedPass {
                manifest: make_blob(seq as u8),
                committed_at_unix_ms: now_ms - 5_000,
            }),
            pass_interval_ms: 15_000,
            region_pinned: false,
        })
        .collect();

    let source = SourceWorkerState {
        worker_id: 300,
        instance_id: Some(CloudInstanceId::new("i-spot-nospare")),
        lease_term: LeaseTerm(2),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 0,
        jobs,
    };

    let mut orch = DrainOrchestrator::default();
    let mut backend = RecordingDrainBackend::new(100 * mib, 0);
    let report = orch
        .drain_with_notice(
            &source,
            &[],
            DrainTrigger::SpotReclaimNotice {
                deadline_unix_ms: deadline_ms,
                source: NoticeSource::ImdsV2,
            },
            now_ms,
            &mut backend,
        )
        .unwrap();

    assert_eq!(report.continued_without_rollback, 0);
    assert_eq!(report.continued_after_rollback, 0);
    assert_eq!(report.stopped_with_snapshot, 3);
    assert_eq!(report.stopped_with_rollback_snapshot, 0);
    assert_eq!(report.lost, 0);
    assert!(report.is_complete());
    assert!(report.zero_rollback_and_loss());
}

#[test]
fn m5_demo6_deadline_reserve_cutoff_falls_back_to_last_committed_pass() {
    let build = [0x44; 32];
    let now_ms = 1_000_000;
    let deadline_ms = now_ms + 30_000;
    let pass_interval_ms = 15_000;
    let mib = 1024 * 1024;
    let rate = 10 * mib;

    let base_job = HostedJob {
        job_id: JobId::new(3, 1),
        tenant_id: 1,
        shape_class: 1,
        hardware: None,
        runtime: JobRuntime::Rvisor,
        tier: JobTier::Spot,
        preemption_outcome: PreemptionOutcome::Move,
        epoch: PlacementEpoch(1),
        cpu_millis: 1000,
        memory_mib: 1024,
        dirty_bytes: 50 * mib,
        checkpointable: true,
        warden_build_digest: build,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(97),
            committed_at_unix_ms: now_ms - 1_000,
        }),
        pass_interval_ms,
        region_pinned: false,
    };

    let jobs = vec![
        HostedJob {
            job_id: JobId::new(3, 3),
            dirty_bytes: 200 * mib,
            last_committed_pass: Some(CommittedPass {
                manifest: make_blob(99),
                committed_at_unix_ms: now_ms + 5_000,
            }),
            ..base_job.clone()
        },
        base_job.clone(),
        HostedJob {
            job_id: JobId::new(3, 2),
            dirty_bytes: 100 * mib,
            last_committed_pass: Some(CommittedPass {
                manifest: make_blob(98),
                committed_at_unix_ms: now_ms - 1_000,
            }),
            ..base_job
        },
    ];

    let source = SourceWorkerState {
        worker_id: 400,
        instance_id: Some(CloudInstanceId::new("i-spot-overexposed")),
        lease_term: LeaseTerm(3),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: rate,
        pass_interval_ms,
        pending_exits: 0,
        jobs,
    };

    let target = WorkerDrainTarget {
        worker_id: 401,
        shape_class: 1,
        hardware: None,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        probe: make_probe(HostArch::Arm64, true, true, 0, 16_000, 32_768, build),
        draining: false,
        rebalance_cordoned: false,
        free_cpu_millis: 16_000,
        free_memory_mib: 32_768,
        active_jobs: 0,
        available_warden_builds: vec![],
    };

    let mut orch = DrainOrchestrator::new(DrainConfig {
        reserve_ms: 10_000,
        ..DrainConfig::default()
    });
    let mut backend = RecordingDrainBackend::new(rate, 0);
    let report = orch
        .drain_with_notice(
            &source,
            &[target],
            DrainTrigger::SpotReclaimNotice {
                deadline_unix_ms: deadline_ms,
                source: NoticeSource::EventBridge,
            },
            now_ms,
            &mut backend,
        )
        .unwrap();

    assert!(!report.exposure_within_invariant);
    assert_eq!(report.continued_without_rollback, 2);
    assert_eq!(report.continued_after_rollback, 1);
    assert_eq!(report.lost, 0);
    assert!(report.max_rollback_age_ms <= pass_interval_ms);
    let fallback_outcome = report
        .outcomes
        .iter()
        .find(|o| o.job_id == JobId::new(3, 3))
        .unwrap();
    assert_eq!(
        fallback_outcome.disposition,
        JobDrainDisposition::ContinuedAfterRollback
    );
    assert_eq!(fallback_outcome.manifest, Some(make_blob(99)));
}

// ---------------------------------------------------------------------------
// 3. M5 Demo 6 (Without Notice / Hard Kill): Cloud Confirmation & Lease Expiry
// ---------------------------------------------------------------------------

#[test]
fn m5_demo6_no_notice_hard_kill_cloud_confirmed_and_lease_expiry() {
    let build = [0x66; 32];
    let pass_interval_ms = 10_000;
    let kill_time_ms = 2_000_000;
    let instance_id = CloudInstanceId::new("i-spot-hardkill-01");

    let transport = MockAwsTransport::default();
    transport.set_instance_state(instance_id.as_str(), "running");

    let aws_cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    let driver = AwsDriver::with_clock(aws_cfg, transport.clone(), Arc::new(move || kill_time_ms));

    let source = SourceWorkerState {
        worker_id: 500,
        instance_id: Some(instance_id.clone()),
        lease_term: LeaseTerm(9),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * 1024 * 1024,
        pass_interval_ms,
        pending_exits: 1,
        jobs: vec![
            HostedJob {
                job_id: JobId::new(4, 1),
                tenant_id: 1,
                shape_class: 1,
                hardware: None,
                runtime: JobRuntime::Rvisor,
                tier: JobTier::Spot,
                preemption_outcome: PreemptionOutcome::Move,
                epoch: PlacementEpoch(2),
                cpu_millis: 1000,
                memory_mib: 2048,
                dirty_bytes: 32 * 1024 * 1024,
                checkpointable: true,
                warden_build_digest: build,
                last_committed_pass: Some(CommittedPass {
                    manifest: make_blob(11),
                    committed_at_unix_ms: kill_time_ms - 4_000,
                }),
                pass_interval_ms,
                region_pinned: false,
            },
            HostedJob {
                job_id: JobId::new(4, 2),
                tenant_id: 1,
                shape_class: 1,
                hardware: None,
                runtime: JobRuntime::Rvisor,
                tier: JobTier::Spot,
                preemption_outcome: PreemptionOutcome::Move,
                epoch: PlacementEpoch(5),
                cpu_millis: 1000,
                memory_mib: 2048,
                dirty_bytes: 64 * 1024 * 1024,
                checkpointable: true,
                warden_build_digest: build,
                last_committed_pass: Some(CommittedPass {
                    manifest: make_blob(12),
                    committed_at_unix_ms: kill_time_ms - 8_500,
                }),
                pass_interval_ms,
                region_pinned: false,
            },
            HostedJob {
                job_id: JobId::new(4, 3),
                tenant_id: 1,
                shape_class: 1,
                hardware: None,
                runtime: JobRuntime::Rvisor,
                tier: JobTier::Spot,
                preemption_outcome: PreemptionOutcome::Stop,
                epoch: PlacementEpoch(1),
                cpu_millis: 1000,
                memory_mib: 2048,
                dirty_bytes: 16 * 1024 * 1024,
                checkpointable: true,
                warden_build_digest: build,
                last_committed_pass: Some(CommittedPass {
                    manifest: make_blob(13),
                    committed_at_unix_ms: kill_time_ms - 6_000,
                }),
                pass_interval_ms,
                region_pinned: false,
            },
            HostedJob {
                job_id: JobId::new(4, 4),
                tenant_id: 1,
                shape_class: 1,
                hardware: None,
                runtime: JobRuntime::Rvisor,
                tier: JobTier::Spot,
                preemption_outcome: PreemptionOutcome::Terminate,
                epoch: PlacementEpoch(1),
                cpu_millis: 1000,
                memory_mib: 2048,
                dirty_bytes: 512 * 1024 * 1024,
                checkpointable: true,
                warden_build_digest: build,
                last_committed_pass: None,
                pass_interval_ms,
                region_pinned: false,
            },
        ],
    };

    let targets = vec![WorkerDrainTarget {
        worker_id: 501,
        shape_class: 1,
        hardware: None,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        probe: make_probe(HostArch::Arm64, true, true, 0, 16_000, 32_768, build),
        draining: false,
        rebalance_cordoned: false,
        free_cpu_millis: 16_000,
        free_memory_mib: 32_768,
        active_jobs: 0,
        available_warden_builds: vec![],
    }];

    let mut orch = DrainOrchestrator::default();
    let mut backend = RecordingDrainBackend::new(100 * 1024 * 1024, 0);

    // Running -> refused.
    assert!(
        orch.recover_on_cloud_confirmation(&driver, &source, &targets, &mut backend)
            .is_err()
    );
    assert!(backend.resumed.is_empty());

    // 503 error -> refused.
    transport.set_describe_override(Some((503, "Service Unavailable".to_owned())));
    assert!(
        orch.recover_on_cloud_confirmation(&driver, &source, &targets, &mut backend)
            .is_err()
    );
    transport.set_describe_override(None);

    // Terminated -> immediate recovery!
    transport.set_instance_state(instance_id.as_str(), "terminated");
    let report = orch
        .recover_on_cloud_confirmation(&driver, &source, &targets, &mut backend)
        .unwrap();

    assert_eq!(report.trigger, DrainTriggerKind::NoNoticeCloudConfirmed);
    assert_eq!(report.lost, 0);
    assert_eq!(report.continued_after_rollback, 2);
    assert_eq!(report.stopped_with_snapshot, 1);
    assert_eq!(report.stopped_with_rollback_snapshot, 1);
    assert_eq!(report.terminated_by_policy, 1);
    assert_eq!(report.max_rollback_age_ms, 8_500);
    assert!(report.max_rollback_age_ms <= pass_interval_ms);
    assert!(report.is_complete());
    assert!(!report.zero_rollback_and_loss());
    // Minor 2: exposure_within_invariant is false on no-notice hard kill with discarded dirty residue.
    assert!(!report.exposure_within_invariant);

    // Separate fresh orchestrator verifies LeaseExpired path independently.
    let mut lease_orch = DrainOrchestrator::default();
    let mut lease_backend = RecordingDrainBackend::new(100 * 1024 * 1024, 0);
    let lease_report = lease_orch
        .recover_without_notice(
            &source,
            &targets,
            HardLossTrigger::LeaseExpired {
                expired_at_unix_ms: kill_time_ms + 1_000,
            },
            &mut lease_backend,
        )
        .unwrap();
    assert_eq!(lease_report.trigger, DrainTriggerKind::NoNoticeLeaseExpired);
    assert_eq!(lease_report.lost, 0);
    assert_eq!(lease_report.continued_after_rollback, 2);
    assert!(lease_report.max_rollback_age_ms <= pass_interval_ms);
}
