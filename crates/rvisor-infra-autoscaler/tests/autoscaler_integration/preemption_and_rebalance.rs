use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_infra_autoscaler::{
    AutoscalerHost, AwsDriver, AwsDriverConfig, CloudEventOutcome, CloudInstanceId, CommittedPass,
    DrainOrchestrator, DrainTrigger, DrainTriggerKind, HardLossTrigger, HardwareProfile, HostedJob,
    Locality, LocalityTier, NoticeSource, PreemptionDemand, SourceWorkerState,
    TargetBandScalePolicy, WorkerDrainTarget, format_rfc3339_unix_ms, parse_rfc3339_unix_ms,
};
use rvisor_protocol::{
    HostArch, JobId, JobRuntime, JobTier, LeaseTerm, PlacementEpoch, PreemptionOutcome,
};

use crate::harness::{MockAwsTransport, RecordingDrainBackend, make_blob, make_probe};

// ---------------------------------------------------------------------------
// 4. On-Demand Preemption of Spot ("One mechanism, two triggers")
// ---------------------------------------------------------------------------

#[test]
fn on_demand_preemption_reuses_spot_drain_and_protects_on_demand_jobs() {
    let build = [0x77; 32];
    let now_ms = 3_000_000;
    let mib = 1024 * 1024;

    let od_job = HostedJob {
        job_id: JobId::new(5, 1),
        tenant_id: 1,
        shape_class: 2,
        hardware: None,
        runtime: JobRuntime::Rvisor,
        tier: JobTier::OnDemand,
        preemption_outcome: PreemptionOutcome::Move,
        epoch: PlacementEpoch(1),
        cpu_millis: 4000,
        memory_mib: 8192,
        dirty_bytes: 10 * mib,
        checkpointable: true,
        warden_build_digest: build,
        last_committed_pass: None,
        pass_interval_ms: 0,
        region_pinned: false,
    };
    let spot_term = HostedJob {
        job_id: JobId::new(5, 2),
        tier: JobTier::Spot,
        preemption_outcome: PreemptionOutcome::Terminate,
        cpu_millis: 2000,
        memory_mib: 4096,
        dirty_bytes: 200 * mib,
        ..od_job.clone()
    };
    let spot_move = HostedJob {
        job_id: JobId::new(5, 3),
        tier: JobTier::Spot,
        preemption_outcome: PreemptionOutcome::Move,
        cpu_millis: 2000,
        memory_mib: 4096,
        dirty_bytes: 40 * mib,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(21),
            committed_at_unix_ms: now_ms - 2_000,
        }),
        ..od_job.clone()
    };

    let source = SourceWorkerState {
        worker_id: 600,
        instance_id: None,
        lease_term: LeaseTerm(4),
        shape_class: 2,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: false,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 0,
        jobs: vec![od_job.clone(), spot_term.clone(), spot_move.clone()],
    };
    let spot_target = WorkerDrainTarget {
        worker_id: 601,
        shape_class: 2,
        hardware: None,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        probe: make_probe(HostArch::Arm64, true, true, 0, 8000, 16_384, build),
        draining: false,
        rebalance_cordoned: false,
        free_cpu_millis: 8000,
        free_memory_mib: 16_384,
        active_jobs: 0,
        available_warden_builds: vec![],
    };

    let mut orch = DrainOrchestrator::default();
    let mut backend = RecordingDrainBackend::new(100 * mib, 0);

    let report = orch
        .preempt_spot_for_on_demand(
            &source,
            &[spot_target],
            PreemptionDemand {
                needed_cpu_millis: 3500,
                needed_memory_mib: 6144,
                deadline_unix_ms: now_ms + 60_000,
                now_unix_ms: now_ms,
            },
            &mut backend,
        )
        .unwrap();

    assert_eq!(report.trigger, DrainTriggerKind::OnDemandPreemption);
    assert_eq!(report.continued_without_rollback, 1);
    assert_eq!(report.terminated_by_policy, 1);
    assert_eq!(report.lost, 0);
    assert!(!report.outcomes.iter().any(|o| o.job_id == od_job.job_id));
    assert_eq!(backend.resumed.len(), 1);
    assert_eq!(backend.resumed[0].0, spot_move.job_id);
    assert_eq!(backend.terminated, vec![(600, spot_term.job_id)]);
}

// ---------------------------------------------------------------------------
// 5. Rebalance Recommendation Test
// ---------------------------------------------------------------------------

#[test]
fn rebalance_recommendation_cordons_and_tightens_passes_without_drain() {
    let now_ms = parse_rfc3339_unix_ms("2026-11-29T03:00:00Z").unwrap();
    let transport = MockAwsTransport::default();
    transport.set_imds_rebalance(Some(r#"{"noticeTime":"2026-11-29T03:00:00Z"}"#.to_owned()));

    let mut aws_cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    aws_cfg.imds_endpoint = Some("http://169.254.169.254".to_owned());
    aws_cfg.local_instance_id = Some(CloudInstanceId::new("i-spot-rebal-01"));
    let driver = AwsDriver::with_clock(aws_cfg, transport, Arc::new(move || now_ms));
    driver
        .register_worker_instance(CloudInstanceId::new("i-spot-rebal-01"), 700)
        .unwrap();

    let source = SourceWorkerState {
        worker_id: 700,
        instance_id: Some(CloudInstanceId::new("i-spot-rebal-01")),
        lease_term: LeaseTerm(1),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * 1024 * 1024,
        pass_interval_ms: 30_000,
        pending_exits: 0,
        jobs: vec![HostedJob {
            job_id: JobId::new(6, 1),
            tenant_id: 1,
            shape_class: 1,
            hardware: None,
            runtime: JobRuntime::Rvisor,
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            epoch: PlacementEpoch(1),
            cpu_millis: 1000,
            memory_mib: 2048,
            dirty_bytes: 16 * 1024 * 1024,
            checkpointable: true,
            warden_build_digest: [0x11; 32],
            last_committed_pass: None,
            pass_interval_ms: 30_000,
            region_pinned: false,
        }],
    };

    let mut host = AutoscalerHost::new(TargetBandScalePolicy::default(), driver);
    let mut sources = BTreeMap::new();
    sources.insert(700, source);
    let mut backend = RecordingDrainBackend::new(100 * 1024 * 1024, 0);

    let outcomes = host
        .process_cloud_events(now_ms, &sources, &[], &mut backend)
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    match outcomes[0] {
        CloudEventOutcome::Rebalance(r) => {
            assert_eq!(r.worker_id, 700);
            assert!(r.cordoned);
            assert!(!r.duplicate_suppressed);
            assert_eq!(r.previous_pass_interval_ms, 30_000);
            assert_eq!(r.tightened_pass_interval_ms, 15_000);
            assert_eq!(r.drained_jobs, 0);
        }
        ref other => panic!("expected Rebalance outcome, got {other:?}"),
    }
    assert_eq!(backend.rebalance_cordons, vec![(700, 15_000)]);
    assert!(backend.cordons.is_empty());
    assert!(backend.uploaded_order.is_empty());
    assert!(backend.resumed.is_empty());
    assert!(backend.terminated.is_empty());
}

#[test]
fn m2_m3_m4_m5_batch_drain_vpc_cross_az_spot_spillover_and_preemption_guards() {
    let build = [0x99; 32];
    let now_ms = 6_000_000;
    let deadline_ms = now_ms + 120_000;
    let mib = 1024 * 1024;
    let arm_kvm_hw = HardwareProfile::new(HostArch::Arm64, true, None);

    // --- M3 & M4: Same-VPC cross-AZ outranks diff-VPC same-AZ, AND Spot spills over onto OnDemand! ---
    let src_loc = Locality::new("us-east-1", "us-east-1a", "vpc-alpha");
    let job_spot_1 = HostedJob {
        job_id: JobId::new(9, 1),
        tenant_id: 1,
        shape_class: 1, // Spot shape class
        hardware: Some(arm_kvm_hw.clone()),
        runtime: JobRuntime::Rvisor,
        tier: JobTier::Spot,
        preemption_outcome: PreemptionOutcome::Move,
        epoch: PlacementEpoch(1),
        cpu_millis: 2000,
        memory_mib: 4096,
        dirty_bytes: 10 * mib,
        checkpointable: true,
        warden_build_digest: build,
        last_committed_pass: Some(CommittedPass {
            manifest: make_blob(70),
            committed_at_unix_ms: now_ms,
        }),
        pass_interval_ms: 15_000,
        region_pinned: false,
    };
    let job_spot_2 = HostedJob {
        job_id: JobId::new(9, 2),
        dirty_bytes: 20 * mib,
        ..job_spot_1.clone()
    };
    let src_m3 = SourceWorkerState {
        worker_id: 900,
        instance_id: Some(CloudInstanceId::new("i-m3-src")),
        lease_term: LeaseTerm(1),
        shape_class: 1,
        locality: src_loc,
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 0,
        jobs: vec![job_spot_1.clone(), job_spot_2.clone()],
    };

    // Target 901: Same VPC, DIFFERENT AZ, On-Demand (class 4, compatible hardware!) -> M3 + M4!
    // Target 902: DIFFERENT VPC, Same AZ, Spot (class 1).
    // Same-VPC cross-AZ (901) MUST beat Different-VPC same-AZ (902), AND Spot job 1 spills onto OnDemand class 4!
    let targets_m3 = vec![
        WorkerDrainTarget {
            worker_id: 901,
            shape_class: 4, // OnDemand class!
            hardware: Some(arm_kvm_hw.clone()),
            locality: Locality::new("us-east-1", "us-east-1b", "vpc-alpha"), // SameVpc, diff AZ
            probe: make_probe(HostArch::Arm64, true, false, 0, 2000, 4096, build),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 2000,
            free_memory_mib: 4096,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 902,
            shape_class: 1, // Spot class
            hardware: Some(arm_kvm_hw.clone()),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-beta"), // Diff VPC, same AZ
            probe: make_probe(HostArch::Arm64, true, true, 0, 2000, 4096, build),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 2000,
            free_memory_mib: 4096,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
    ];

    let mut orch = DrainOrchestrator::default();
    let mut b_m3 = RecordingDrainBackend::new(100 * mib, 0);
    let rep_m3 = orch
        .drain_with_notice(
            &src_m3,
            &targets_m3,
            DrainTrigger::SpotReclaimNotice {
                deadline_unix_ms: deadline_ms,
                source: NoticeSource::ImdsV2,
            },
            now_ms,
            &mut b_m3,
        )
        .unwrap();
    assert_eq!(rep_m3.continued_without_rollback, 2);
    assert_eq!(b_m3.resumed[0].0, job_spot_1.job_id);
    assert_eq!(
        b_m3.resumed[0].1, 901,
        "SameVpc cross-AZ OnDemand spillover outranks diff-VPC SameAz"
    );
    assert_eq!(
        rep_m3.outcomes[0].locality_tier,
        Some(LocalityTier::SameVpc)
    );
    assert_eq!(b_m3.resumed[1].0, job_spot_2.job_id);
    assert_eq!(b_m3.resumed[1].1, 902);
    assert_eq!(rep_m3.outcomes[1].locality_tier, Some(LocalityTier::SameAz));

    // --- M2 & Minor 1: Concurrent two-worker reclaim batch shares target capacity & pre-cordons peers! ---
    let transport = MockAwsTransport::default();
    let cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-alpha", "http://ec2.mock");
    let driver = AwsDriver::with_clock(cfg, transport, Arc::new(move || now_ms));
    driver
        .register_worker_instance(CloudInstanceId::new("i-batch-w1"), 910)
        .unwrap();
    driver
        .register_worker_instance(CloudInstanceId::new("i-batch-w2"), 911)
        .unwrap();
    driver
        .register_worker_instance(CloudInstanceId::new("i-absent"), 999)
        .unwrap();

    for iid in ["i-batch-w1", "i-batch-w2", "i-absent"] {
        driver
            .ingest_eventbridge_payload(&format!(
                r#"{{
                    "version":"0","id":"eb-{iid}","detail-type":"EC2 Spot Instance Interruption Warning",
                    "source":"aws.ec2","account":"1","time":"{}","region":"us-east-1","resources":[],
                    "detail":{{"instance-id":"{iid}","instance-action":"terminate"}}
                }}"#,
                format_rfc3339_unix_ms(now_ms)
            ))
            .unwrap();
    }

    let w1_src = SourceWorkerState {
        worker_id: 910,
        instance_id: Some(CloudInstanceId::new("i-batch-w1")),
        lease_term: LeaseTerm(1),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 0,
        jobs: vec![job_spot_1.clone()],
    };
    let w2_src = SourceWorkerState {
        worker_id: 911,
        instance_id: Some(CloudInstanceId::new("i-batch-w2")),
        lease_term: LeaseTerm(1),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 15_000,
        pending_exits: 0,
        jobs: vec![job_spot_2.clone()],
    };

    // Only target 912 has room for ONE job; W2 (911) is also in targets but ALSO reclaimed in the same batch!
    let batch_targets = vec![
        WorkerDrainTarget {
            worker_id: 911, // peer being reclaimed in same batch -> MUST be pre-cordoned!
            shape_class: 1,
            hardware: Some(arm_kvm_hw.clone()),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
            probe: make_probe(HostArch::Arm64, true, true, 0, 8000, 16_384, build),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 8000,
            free_memory_mib: 16_384,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
        WorkerDrainTarget {
            worker_id: 912, // only 1 slot available across BOTH drains!
            shape_class: 1,
            hardware: Some(arm_kvm_hw),
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-alpha"),
            probe: make_probe(HostArch::Arm64, true, true, 0, 2000, 4096, build),
            draining: false,
            rebalance_cordoned: false,
            free_cpu_millis: 2000,
            free_memory_mib: 4096,
            active_jobs: 0,
            available_warden_builds: vec![],
        },
    ];

    let mut host = AutoscalerHost::new(TargetBandScalePolicy::default(), driver);
    let mut sources = BTreeMap::new();
    sources.insert(910, w1_src);
    sources.insert(911, w2_src);
    // Worker 999 intentionally absent from `sources` (Minor 1 test!).
    let mut b_m2 = RecordingDrainBackend::new(100 * mib, 0);
    let batch_out = host
        .process_cloud_events(now_ms, &sources, &batch_targets, &mut b_m2)
        .unwrap();
    assert_eq!(batch_out.len(), 3);
    // W1 takes target 912's only slot (and does NOT place onto 911!); W2 falls back cleanly to stopped_with_snapshot!
    assert_eq!(b_m2.resumed.len(), 1);
    assert_eq!(b_m2.resumed[0].1, 912);
    assert_eq!(b_m2.stopped_with_snapshot.len(), 1);
    assert!(matches!(batch_out[2], CloudEventOutcome::Ignored { .. }));

    // --- M5: On-demand preemption rejects reclaimable source AND insufficient spot capacity ---
    let mut b_m5 = RecordingDrainBackend::new(100 * mib, 0);
    assert!(
        orch.preempt_spot_for_on_demand(
            &src_m3, // reclaimable == true -> MUST fail!
            &[],
            PreemptionDemand {
                needed_cpu_millis: 1000,
                needed_memory_mib: 1024,
                deadline_unix_ms: deadline_ms,
                now_unix_ms: now_ms,
            },
            &mut b_m5,
        )
        .is_err()
    );
    let non_reclaim_src = SourceWorkerState {
        reclaimable: false,
        worker_id: 920,
        jobs: vec![job_spot_1.clone()], // only 2000 mCPU / 4096 MiB available
        ..src_m3.clone()
    };
    assert!(
        orch.preempt_spot_for_on_demand(
            &non_reclaim_src,
            &[],
            PreemptionDemand {
                needed_cpu_millis: 8000, // exceeds available 2000 -> MUST fail WITHOUT evicting!
                needed_memory_mib: 4096,
                deadline_unix_ms: deadline_ms,
                now_unix_ms: now_ms,
            },
            &mut b_m5,
        )
        .is_err()
    );
    assert!(b_m5.uploaded_order.is_empty());
    assert!(b_m5.terminated.is_empty());

    // --- Minor 2 & Minor 3: `zero_rollback_and_loss()` false even when rollback_age_ms == 0,
    //     and `JobTier::OnDemand` refuses spot pass rollback on planned drain! ---
    let mut orch_m23 = DrainOrchestrator::default();
    let mut b_m23 = RecordingDrainBackend::new(100 * mib, 0);
    let zero_age_rollback = orch_m23
        .recover_without_notice(
            &SourceWorkerState {
                worker_id: 930,
                jobs: vec![HostedJob {
                    preemption_outcome: PreemptionOutcome::Stop,
                    last_committed_pass: Some(CommittedPass {
                        manifest: make_blob(77),
                        committed_at_unix_ms: now_ms, // rollback_age_ms == 0!
                    }),
                    ..job_spot_1.clone()
                }],
                ..src_m3.clone()
            },
            &[],
            HardLossTrigger::LeaseExpired {
                expired_at_unix_ms: now_ms,
            },
            &mut b_m23,
        )
        .unwrap();
    assert_eq!(zero_age_rollback.max_rollback_age_ms, 0);
    assert_eq!(zero_age_rollback.stopped_with_rollback_snapshot, 1);
    assert!(!zero_age_rollback.zero_rollback_and_loss());

    let od_cutoff_src = SourceWorkerState {
        worker_id: 931,
        reclaimable: false,
        drain_rate_bytes_per_sec: 1, // guaranteed cutoff miss
        jobs: vec![HostedJob {
            tier: JobTier::OnDemand,
            preemption_outcome: PreemptionOutcome::Terminate, // Minor 3: OnDemand forces Move!
            dirty_bytes: 100 * mib,
            ..job_spot_1
        }],
        ..src_m3
    };
    assert_eq!(
        od_cutoff_src.jobs[0].effective_outcome(),
        PreemptionOutcome::Move
    );
    let mut b_od = RecordingDrainBackend::new(1, 0);
    assert!(
        orch_m23
            .drain_with_notice(
                &od_cutoff_src,
                &[],
                DrainTrigger::HostMaintenance {
                    deadline_unix_ms: now_ms + 15_000,
                    reason: "kernel patch".to_owned(),
                },
                now_ms,
                &mut b_od,
            )
            .is_err(),
        "OnDemand job must never silently roll back through spot pass fallback"
    );
}
