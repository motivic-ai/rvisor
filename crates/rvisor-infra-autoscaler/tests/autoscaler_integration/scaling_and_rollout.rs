use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use rvisor_infra_autoscaler::{
    AutoscalerHost, AwsDriver, AwsDriverConfig, CapacityPool, ClassSignals, CloudInstanceId,
    EventClassification, FleetSignals, GpuClassSpec, RolloutAction, RolloutConfig,
    RolloutController, RolloutPhase, RolloutStatus, ScaleAction, ScaleReason, ShapeClassSpec,
    StaticDriver, TargetBandConfig, TargetBandScalePolicy, WorkerEvent, WorkerRolloutState,
};
use rvisor_protocol::HostArch;

use crate::harness::{MockAwsTransport, make_probe};

// ---------------------------------------------------------------------------
// 1. M5 Demo 4: Asymmetric Fleet Scaling + StaticDriver no-op
// ---------------------------------------------------------------------------

#[test]
fn m5_demo4_asymmetric_fleet_scaling_and_static_driver_noop() {
    let build = [0xAA; 32];
    let arm64_kvm_spot = ShapeClassSpec {
        id: 1,
        name: "arm64-kvm-spot".to_owned(),
        arch: HostArch::Arm64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::Spot,
        worker_cpu_millis: 16_000,
        worker_memory_mib: 32_768,
        default_notice_ms: 120_000,
        instance_type: "c7g.4xlarge".to_owned(),
        min_workers: 1,
        max_workers: 12,
    };
    let x86_nokvm_ondemand = ShapeClassSpec {
        id: 2,
        name: "x86-nokvm-ondemand".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: false,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 8_000,
        worker_memory_mib: 16_384,
        default_notice_ms: 0,
        instance_type: "c7i.2xlarge".to_owned(),
        min_workers: 1,
        max_workers: 8,
    };
    let x86_gpu_spot = ShapeClassSpec {
        id: 3,
        name: "x86-h100-spot".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: true,
        gpu: Some(GpuClassSpec::new("H100-80GB", 1, true)),
        pool: CapacityPool::Spot,
        worker_cpu_millis: 32_000,
        worker_memory_mib: 131_072,
        default_notice_ms: 120_000,
        instance_type: "p5.4xlarge".to_owned(),
        min_workers: 0,
        max_workers: 6,
    };
    let arm64_kvm_ondemand = ShapeClassSpec {
        id: 4,
        name: "arm64-kvm-ondemand".to_owned(),
        arch: HostArch::Arm64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 16_000,
        worker_memory_mib: 32_768,
        default_notice_ms: 0,
        instance_type: "c7g.4xlarge".to_owned(),
        min_workers: 1,
        max_workers: 8,
    };

    let arm_spot_probe = make_probe(HostArch::Arm64, true, true, 0, 16_000, 32_768, build);
    let x86_nokvm_probe = make_probe(HostArch::X86_64, false, false, 0, 8_000, 16_384, build);
    let gpu_spot_probe = make_probe(HostArch::X86_64, true, true, 1, 32_000, 131_072, build);
    let arm_od_probe = make_probe(HostArch::Arm64, true, false, 0, 16_000, 32_768, build);

    assert!(arm64_kvm_spot.matches_probe(&arm_spot_probe));
    assert!(!arm64_kvm_spot.matches_probe(&arm_od_probe));
    assert!(!arm64_kvm_spot.matches_probe(&x86_nokvm_probe));
    assert!(x86_nokvm_ondemand.matches_probe(&x86_nokvm_probe));
    assert!(!x86_nokvm_ondemand.matches_probe(&gpu_spot_probe));
    assert!(x86_gpu_spot.matches_probe(&gpu_spot_probe));
    assert!(!x86_gpu_spot.matches_probe(&x86_nokvm_probe));
    assert!(arm64_kvm_ondemand.matches_probe(&arm_od_probe));
    assert!(!arm64_kvm_ondemand.matches_probe(&arm_spot_probe));

    let transport = MockAwsTransport::default();
    let clock = Arc::new(AtomicU64::new(100_000));
    let clock_clone = Arc::clone(&clock);
    let aws_cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-main", "http://ec2.mock");
    let driver = AwsDriver::with_clock(
        aws_cfg,
        transport,
        Arc::new(move || clock_clone.load(Ordering::Relaxed)),
    );
    let policy = TargetBandScalePolicy::new(TargetBandConfig {
        target_util_low: 0.25,
        scale_up_cooldown_ms: 10_000,
        urgent_scale_up_cooldown_ms: 1_000,
        scale_down_cooldown_ms: 30_000,
        scale_down_hysteresis_samples: 3,
        ..TargetBandConfig::default()
    })
    .unwrap();
    let mut host = AutoscalerHost::new(policy, driver);
    // M7: AutoscalerHost inherits `target_util_low` directly from policy.
    assert!((host.low_util_threshold() - 0.25).abs() < f64::EPSILON);

    let specs = [
        arm64_kvm_spot.clone(),
        x86_nokvm_ondemand.clone(),
        x86_gpu_spot.clone(),
        arm64_kvm_ondemand.clone(),
    ];

    let mut sig1 = FleetSignals::new(100_000);
    for spec in &specs {
        let mut cs = ClassSignals::empty(spec.id);
        match spec.id {
            1 => {
                cs.active_workers = 2;
                cs.reclaimable_workers = 2;
                cs.queue_depth = 12;
                cs.cpu_utilization = 0.80;
            }
            2 => {
                cs.active_workers = 2;
                cs.cpu_utilization = 0.50;
            }
            3 => {
                cs.active_workers = 0;
                cs.refusal_count = 5;
                cs.refusal_rate_per_sec = 8.0;
            }
            4 => {
                cs.active_workers = 2;
                cs.cpu_utilization = 0.55;
            }
            _ => {}
        }
        sig1.insert_class(spec.clone(), cs);
    }

    let r1 = host
        .reconcile_fleet(sig1, &BTreeMap::new(), &BTreeMap::new())
        .unwrap();
    assert_eq!(r1.decision.actions.len(), 2);
    assert!(r1.decision.actions.iter().any(|a| matches!(
        a,
        ScaleAction::Launch {
            shape_class: 1,
            count: 3,
            pool: CapacityPool::Spot,
            reason: ScaleReason::QueueBacklog
        }
    )));
    assert!(r1.decision.actions.iter().any(|a| matches!(
        a,
        ScaleAction::Launch {
            shape_class: 3,
            count: 2,
            pool: CapacityPool::Spot,
            reason: ScaleReason::HighRefusalRate
        }
    )));
    assert!(
        !r1.decision
            .actions
            .iter()
            .any(|a| a.shape_class() == 2 || a.shape_class() == 4)
    );
    assert_eq!(r1.launched.len(), 5);

    clock.store(105_000, Ordering::Relaxed);
    let mut sig2 = FleetSignals::new(105_000);
    for spec in &specs {
        let mut cs = ClassSignals::empty(spec.id);
        match spec.id {
            1 => {
                cs.active_workers = 5;
                cs.reclaimable_workers = 5;
                cs.cpu_utilization = 0.55;
            }
            2 => {
                cs.active_workers = 2;
                cs.cpu_utilization = 0.50;
            }
            3 => {
                cs.active_workers = 2;
                cs.reclaimable_workers = 2;
                cs.cpu_utilization = 0.60;
            }
            4 => {
                cs.active_workers = 2;
                cs.queue_depth = 8;
                cs.pending_memory_mib = 65_536;
            }
            _ => {}
        }
        sig2.insert_class(spec.clone(), cs);
    }
    let r2 = host
        .reconcile_fleet(sig2, &BTreeMap::new(), &BTreeMap::new())
        .unwrap();
    assert_eq!(
        r2.decision.actions,
        vec![ScaleAction::Launch {
            shape_class: 4,
            count: 2,
            pool: CapacityPool::OnDemand,
            reason: ScaleReason::QueueBacklog,
        }]
    );
    assert_eq!(r2.launched.len(), 2);

    for (tick_idx, ts) in [(1usize, 140_000u64), (2, 145_000), (3, 150_000)] {
        clock.store(ts, Ordering::Relaxed);
        let mut sig = FleetSignals::new(ts);
        for spec in &specs {
            let mut cs = ClassSignals::empty(spec.id);
            match spec.id {
                1 => {
                    cs.active_workers = 5;
                    cs.reclaimable_workers = 5;
                    cs.cpu_utilization = 0.05;
                }
                2 => {
                    cs.active_workers = 2;
                    cs.cpu_utilization = 0.55;
                }
                3 => {
                    cs.active_workers = 2;
                    cs.reclaimable_workers = 2;
                    cs.cpu_utilization = 0.0;
                }
                4 => {
                    cs.active_workers = 4;
                    cs.cpu_utilization = 0.55;
                }
                _ => {}
            }
            sig.insert_class(spec.clone(), cs);
        }
        let outcome = host
            .reconcile_fleet(sig, &BTreeMap::new(), &BTreeMap::new())
            .unwrap();
        if tick_idx < 3 {
            assert!(outcome.decision.actions.is_empty());
            assert!(outcome.terminated.is_empty());
        } else {
            assert!(outcome.decision.actions.iter().any(|a| matches!(
                a,
                ScaleAction::Terminate {
                    shape_class: 1,
                    pool: CapacityPool::Spot,
                    reason: ScaleReason::LowUtilization,
                    ..
                }
            )));
            assert!(outcome.decision.actions.iter().any(|a| matches!(
                a,
                ScaleAction::Terminate {
                    shape_class: 3,
                    count: 2,
                    pool: CapacityPool::Spot,
                    reason: ScaleReason::LowUtilization,
                }
            )));
            assert!(!outcome.terminated.is_empty());
        }
    }

    // Verify StaticDriver stays strictly no-op.
    let mut static_host =
        AutoscalerHost::new(TargetBandScalePolicy::default(), StaticDriver::new());
    let mut surge = FleetSignals::new(200_000);
    let mut cs = ClassSignals::empty(1);
    cs.queue_depth = 100;
    cs.refusal_rate_per_sec = 50.0;
    surge.insert_class(arm64_kvm_spot, cs);
    let static_out = static_host
        .reconcile_fleet(surge, &BTreeMap::new(), &BTreeMap::new())
        .unwrap();
    assert!(!static_out.decision.actions.is_empty());
    assert!(static_out.launched.is_empty());
    assert!(static_out.terminated.is_empty());
}

// ---------------------------------------------------------------------------
// 6. Spot-Aware Rollout Controller Test (including M6 & Minor 5)
// ---------------------------------------------------------------------------

#[test]
fn rollout_controller_ignores_spot_storm_halts_on_real_failures_and_skips_noticed_workers() {
    let old_build = [0x01; 32];
    let new_build = [0x02; 32];

    let cfg = RolloutConfig {
        phases: vec![
            RolloutPhase::Canary {
                max_workers: 1,
                min_healthy_observations: 1,
            },
            RolloutPhase::Percentage { percent: 50 },
            RolloutPhase::Percentage { percent: 100 },
        ],
        max_unavailable: 2,
        max_canary_failures: 0,
        max_failure_rate: 0.10,
        min_failures_for_rate_halt: 1,
        auto_rollback: true,
        upgrade_reclaimable_by_turnover: true,
        urgent_in_place_on_spot: false,
    };
    let mut ctrl = RolloutController::new(cfg.clone(), old_build, new_build).unwrap();

    // M6.1: Empty fleet MUST NOT transition to Completed.
    assert!(ctrl.plan_step(&[]).is_empty());
    assert_eq!(ctrl.status(), &RolloutStatus::InProgress { phase_index: 0 });

    let mut fleet = vec![
        WorkerRolloutState {
            worker_id: 1,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 2,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 3,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 4,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: true, // temporarily blocked on-demand worker on old_build!
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 10,
            current_build: old_build,
            reclaimable: true,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 11,
            current_build: old_build,
            reclaimable: true,
            has_reclaim_notice: false,
            has_rebalance_cordon: true,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
    ];

    let step1 = ctrl.plan_step(&fleet);
    assert!(step1.contains(&RolloutAction::StartInPlaceUpgrade {
        worker_id: 1,
        target_build: new_build
    }));
    assert!(step1.contains(&RolloutAction::SkipActiveNotice { worker_id: 4 }));
    assert!(step1.contains(&RolloutAction::SkipActiveNotice { worker_id: 11 }));
    assert!(step1.contains(&RolloutAction::DeferToTurnover { worker_id: 10 }));

    // Spot reclaim storm during canary -> 0 real failures.
    for spot_id in 10..15u64 {
        assert_eq!(
            ctrl.observe_event(WorkerEvent::SpotReclaimNotice {
                worker_id: spot_id,
                deadline_unix_ms: 900_000,
            }),
            EventClassification::SpotChurnNonFailure
        );
        assert_eq!(
            ctrl.observe_event(WorkerEvent::CloudInstanceTerminated {
                worker_id: spot_id,
                instance_id: CloudInstanceId::new(format!("i-storm-{spot_id}")),
            }),
            EventClassification::SpotChurnNonFailure
        );
    }
    assert_eq!(ctrl.summary().real_failures, 0);
    assert_eq!(ctrl.summary().ignored_spot_churn_events, 10);

    // M6.2: While worker 1 is still `in_flight_upgrade = true` (even if current_build updated),
    // it MUST NOT be double-counted or advance the phase prematurely.
    fleet[0].current_build = new_build;
    fleet[0].in_flight_upgrade = true;
    let mid_flight = ctrl.plan_step(&fleet);
    assert!(
        !mid_flight
            .iter()
            .any(|a| matches!(a, RolloutAction::StartInPlaceUpgrade { .. }))
    );
    assert_eq!(ctrl.status(), &RolloutStatus::InProgress { phase_index: 0 });

    // Canary completes.
    fleet[0].in_flight_upgrade = false;
    assert_eq!(
        ctrl.observe_event(WorkerEvent::UpgradeSucceeded {
            worker_id: 1,
            build: new_build,
        }),
        EventClassification::Success
    );

    // Phase 1 (50%): upgrades worker 2.
    let step2 = ctrl.plan_step(&fleet);
    assert!(step2.contains(&RolloutAction::StartInPlaceUpgrade {
        worker_id: 2,
        target_build: new_build
    }));
    fleet[1].current_build = new_build;
    ctrl.observe_event(WorkerEvent::UpgradeSucceeded {
        worker_id: 2,
        build: new_build,
    });

    // Phase 2 (100%): upgrades worker 3, skips worker 4 (still noticed).
    let step3 = ctrl.plan_step(&fleet);
    assert!(step3.contains(&RolloutAction::StartInPlaceUpgrade {
        worker_id: 3,
        target_build: new_build
    }));
    fleet[2].current_build = new_build;
    ctrl.observe_event(WorkerEvent::UpgradeSucceeded {
        worker_id: 3,
        build: new_build,
    });

    // M6.1: Worker 4 (on-demand) is STILL blocked on old_build -> MUST NOT declare Completed yet!
    let step4_blocked = ctrl.plan_step(&fleet);
    assert!(step4_blocked.contains(&RolloutAction::SkipActiveNotice { worker_id: 4 }));
    assert_eq!(ctrl.status(), &RolloutStatus::InProgress { phase_index: 2 });

    // Once worker 4's maintenance clears, it gets upgraded cleanly, and THEN rollout completes!
    fleet[3].has_reclaim_notice = false;
    let step5 = ctrl.plan_step(&fleet);
    assert!(step5.contains(&RolloutAction::StartInPlaceUpgrade {
        worker_id: 4,
        target_build: new_build
    }));
    fleet[3].current_build = new_build;
    ctrl.observe_event(WorkerEvent::UpgradeSucceeded {
        worker_id: 4,
        build: new_build,
    });

    let step6 = ctrl.plan_step(&fleet);
    assert!(
        !step6
            .iter()
            .any(|a| matches!(a, RolloutAction::StartInPlaceUpgrade { .. }))
    );
    assert_eq!(ctrl.status(), &RolloutStatus::Completed);
    assert_eq!(ctrl.summary().real_failures, 0);
    assert_eq!(ctrl.summary().ignored_spot_churn_events, 10);

    // M6.3 & Minor 5: Repeated `plan_step` ticks must NOT dilute the percentage failure-rate denominator,
    // and failed workers must live in `failed_workers`, NOT `upgraded_workers`.
    let pct_cfg = RolloutConfig {
        phases: vec![RolloutPhase::Percentage { percent: 100 }],
        max_unavailable: 2,
        max_canary_failures: 0,
        max_failure_rate: 0.25, // 1/2 = 50% > 25% -> MUST halt & roll back!
        min_failures_for_rate_halt: 1,
        auto_rollback: true,
        upgrade_reclaimable_by_turnover: true,
        urgent_in_place_on_spot: false,
    };
    let mut dedup_ctrl = RolloutController::new(pct_cfg, old_build, new_build).unwrap();
    let mut two_workers = vec![
        WorkerRolloutState {
            worker_id: 50,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
        WorkerRolloutState {
            worker_id: 51,
            current_build: old_build,
            reclaimable: false,
            has_reclaim_notice: false,
            has_rebalance_cordon: false,
            draining: false,
            healthy: true,
            in_flight_upgrade: false,
        },
    ];
    // Call plan_step 20 times before workers mark in_flight (previously diluted denominator to 40!).
    for _ in 0..20 {
        let _ = dedup_ctrl.plan_step(&two_workers);
    }
    two_workers[0].current_build = new_build;
    assert_eq!(
        dedup_ctrl.observe_event(WorkerEvent::WorkerCrashOnNewBuild {
            worker_id: 50,
            build: new_build,
            exit_code: 139,
        }),
        EventClassification::RealFailure
    );
    // Denominator is 2 (deduplicated!), so failure rate = 1/2 = 50% > 25% -> RolledBack!
    assert!(matches!(
        dedup_ctrl.status(),
        RolloutStatus::RolledBack { rollback_build, .. } if *rollback_build == old_build
    ));
    // Minor 5: failed worker tracked in `failed_workers`, NOT `upgraded_workers`.
    assert_eq!(dedup_ctrl.summary().upgraded_workers, 0);
    assert_eq!(dedup_ctrl.summary().failed_workers, 1);
    let rb = dedup_ctrl.plan_step(&two_workers);
    assert_eq!(
        rb,
        vec![RolloutAction::RollbackWorker {
            worker_id: 50,
            rollback_build: old_build,
        }]
    );
}
