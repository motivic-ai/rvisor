use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_infra_autoscaler::{
    AutoscalerError, AutoscalerHost, AwsDriver, AwsDriverConfig, CapacityPool, ClassSignals,
    CloudEventOutcome, CloudInstanceId, CommittedPass, DrainOrchestrator, FleetSignals,
    HardLossTrigger, HostedJob, Locality, MAX_PLUGIN_ACTIONS, ScaleAction, ScaleDecision,
    ScalePluginAdapter, ScalePluginRuntime, ScalePolicy, ScaleReason, ScaleTrace,
    ShadowPolicyRunner, ShapeClassSpec, SourceWorkerState, TargetBandScalePolicy,
    WorkerDrainLifecycle, WorkerDrainTarget, decode_fleet_signals, decode_scale_decision,
    encode_scale_decision, format_rfc3339_unix_ms, parse_rfc3339_unix_ms,
};
use rvisor_protocol::{
    HostArch, JobId, JobRuntime, JobTier, LeaseTerm, PlacementEpoch, PreemptionOutcome,
};

use crate::harness::{MockAwsTransport, RecordingDrainBackend, make_blob, make_probe};

// ---------------------------------------------------------------------------
// 8. Blocker Regression Tests (B1, B2, B3, B4, B5) + Majors (M1-M8) + Minors
// ---------------------------------------------------------------------------

struct AdversarialPlugin {
    actions: Vec<ScaleAction>,
}

impl ScalePluginRuntime for AdversarialPlugin {
    fn plugin_name(&self) -> &str {
        "adversarial-wasm-plugin"
    }

    fn invoke_scale(&self, encoded_signals: &[u8]) -> Result<Vec<u8>, AutoscalerError> {
        let signals = decode_fleet_signals(encoded_signals)?;
        encode_scale_decision(&ScaleDecision {
            actions: self.actions.clone(),
            trace: ScaleTrace {
                policy_name: "adversarial-wasm-plugin".to_owned(),
                policy_version: 1,
                timestamp_ms: signals.timestamp_ms,
                entries: Vec::new(),
            },
        })
    }
}

struct FailingMockWasmPlugin;

impl ScalePluginRuntime for FailingMockWasmPlugin {
    fn plugin_name(&self) -> &str {
        "trapping-wasm-plugin"
    }

    fn invoke_scale(&self, _encoded_signals: &[u8]) -> Result<Vec<u8>, AutoscalerError> {
        Err(AutoscalerError::Plugin("wasm fuel exhausted".to_owned()))
    }
}

#[test]
fn b1_hostile_plugin_duplicate_and_conflicting_actions_enforced() {
    let mut signals = FleetSignals::new(42_000);
    let spec1 = ShapeClassSpec {
        id: 1,
        name: "arm64-spot".to_owned(),
        arch: HostArch::Arm64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::Spot,
        worker_cpu_millis: 8000,
        worker_memory_mib: 16_384,
        default_notice_ms: 120_000,
        instance_type: "c7g.2xlarge".to_owned(),
        min_workers: 2,
        max_workers: 5,
    };
    let spec2 = ShapeClassSpec {
        id: 2,
        name: "x86-ondemand".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: false,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 8000,
        worker_memory_mib: 16_384,
        default_notice_ms: 0,
        instance_type: "c7i.2xlarge".to_owned(),
        min_workers: 1,
        max_workers: 6,
    };
    let mut cs1 = ClassSignals::empty(1);
    cs1.active_workers = 3; // headroom = 5 - 3 = 2; removable = 3 - 2 = 1
    let mut cs2 = ClassSignals::empty(2);
    cs2.active_workers = 4; // headroom = 2; removable = 3
    signals.insert_class(spec1, cs1);
    signals.insert_class(spec2, cs2);

    // 1. Duplicate Launch actions attempting to bypass `max_workers` (3x Launch(2) = 6 > headroom 2).
    let dup_launch = ScalePluginAdapter::new(AdversarialPlugin {
        actions: vec![
            ScaleAction::Launch {
                shape_class: 1,
                count: 2,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("a".to_owned()),
            },
            ScaleAction::Launch {
                shape_class: 1,
                count: 2,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("b".to_owned()),
            },
            ScaleAction::Launch {
                shape_class: 1,
                count: 2,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("c".to_owned()),
            },
            ScaleAction::Launch {
                shape_class: 1,
                count: 10,
                pool: CapacityPool::OnDemand, // wrong pool -> dropped!
                reason: ScaleReason::PluginCustom("wrong-pool".to_owned()),
            },
            ScaleAction::Launch {
                shape_class: 999, // unknown class -> dropped!
                count: 10,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("unknown".to_owned()),
            },
        ],
    });
    let d_launch = dup_launch.scale(&signals);
    assert_eq!(d_launch.actions.len(), 1);
    assert_eq!(d_launch.actions[0].count(), 2); // strictly clamped to headroom 2!

    // 2. Duplicate Terminate actions attempting to bypass `min_workers` (3x Terminate(1) = 3 > removable 1).
    let dup_term = ScalePluginAdapter::new(AdversarialPlugin {
        actions: vec![
            ScaleAction::Terminate {
                shape_class: 1,
                count: 1,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("t1".to_owned()),
            },
            ScaleAction::Terminate {
                shape_class: 1,
                count: 1,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("t2".to_owned()),
            },
            ScaleAction::Terminate {
                shape_class: 1,
                count: 1,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("t3".to_owned()),
            },
        ],
    });
    let d_term = dup_term.scale(&signals);
    assert_eq!(d_term.actions.len(), 1);
    assert!(matches!(
        d_term.actions[0],
        ScaleAction::Terminate {
            shape_class: 1,
            count: 1,
            ..
        }
    ));

    // 3. Mixed conflicting Launch + Terminate for class 1 -> neutralized; class 2 still passes.
    let mixed = ScalePluginAdapter::new(AdversarialPlugin {
        actions: vec![
            ScaleAction::Launch {
                shape_class: 1,
                count: 2,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("up".to_owned()),
            },
            ScaleAction::Terminate {
                shape_class: 1,
                count: 1,
                pool: CapacityPool::Spot,
                reason: ScaleReason::PluginCustom("down".to_owned()),
            },
            ScaleAction::Launch {
                shape_class: 2,
                count: 1,
                pool: CapacityPool::OnDemand,
                reason: ScaleReason::PluginCustom("ok".to_owned()),
            },
        ],
    });
    let d_mixed = mixed.scale(&signals);
    assert_eq!(d_mixed.actions.len(), 1);
    assert_eq!(d_mixed.actions[0].shape_class(), 2);

    // 4. Failing Wasm plugin falls back seamlessly + ShadowPolicyRunner comparison.
    let mut sig_queue = signals.clone();
    sig_queue.classes.get_mut(&1).unwrap().queue_depth = 8;
    let failing = ScalePluginAdapter::new(FailingMockWasmPlugin);
    let fb = failing.scale(&sig_queue);
    assert!(fb.trace.policy_name.contains("fallback"));
    let shadow = ShadowPolicyRunner::new(TargetBandScalePolicy::default(), dup_launch);
    let cmp = shadow.evaluate(&sig_queue);
    assert_eq!(cmp.primary.actions.len(), 1);
    assert_eq!(cmp.candidate.actions.len(), 1);

    // 5. M7: Hard decode cap rejects fabricated huge `action_count` before allocating.
    let mut bad_frame = Vec::new();
    bad_frame.extend_from_slice(b"RVAS");
    bad_frame.extend_from_slice(&1u32.to_le_bytes()); // ABI
    bad_frame.extend_from_slice(&0u32.to_le_bytes()); // empty policy name
    bad_frame.extend_from_slice(&1u32.to_le_bytes()); // policy version
    bad_frame.extend_from_slice(&0u64.to_le_bytes()); // ts
    bad_frame.extend_from_slice(&((MAX_PLUGIN_ACTIONS as u32) + 1).to_le_bytes()); // excessive!
    assert!(decode_scale_decision(&bad_frame).is_err());
}

#[test]
fn b2_duplicate_imds_eventbridge_reclaim_and_late_termination_are_idempotent() {
    let build = [0x88; 32];
    let now_ms = parse_rfc3339_unix_ms("2026-11-29T05:00:00Z").unwrap();
    let deadline_ms = now_ms + 120_000;
    let mib = 1024 * 1024;
    let inst_id = CloudInstanceId::new("i-spot-dedup-01");

    let transport = MockAwsTransport::default();
    transport.set_imds_rebalance(Some(format!(
        r#"{{"noticeTime":"{}"}}"#,
        format_rfc3339_unix_ms(now_ms)
    )));
    let mut cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    cfg.imds_endpoint = Some("http://169.254.169.254".to_owned());
    cfg.local_instance_id = Some(inst_id.clone());

    let driver = AwsDriver::with_clock(cfg, transport.clone(), Arc::new(move || now_ms));
    driver
        .register_worker_instance(inst_id.clone(), 800)
        .unwrap();

    let source = SourceWorkerState {
        worker_id: 800,
        instance_id: Some(inst_id.clone()),
        lease_term: LeaseTerm(12),
        shape_class: 1,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100 * mib,
        pass_interval_ms: 20_000,
        pending_exits: 1,
        jobs: vec![HostedJob {
            job_id: JobId::new(8, 1),
            tenant_id: 1,
            shape_class: 1,
            hardware: None,
            runtime: JobRuntime::Rvisor,
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            epoch: PlacementEpoch(1),
            cpu_millis: 1000,
            memory_mib: 2048,
            dirty_bytes: 20 * mib,
            checkpointable: true,
            warden_build_digest: build,
            last_committed_pass: Some(CommittedPass {
                manifest: make_blob(55),
                committed_at_unix_ms: now_ms - 5_000,
            }),
            pass_interval_ms: 20_000,
            region_pinned: false,
        }],
    };
    let target = WorkerDrainTarget {
        worker_id: 801,
        shape_class: 1,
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

    let mut host = AutoscalerHost::new(TargetBandScalePolicy::default(), driver);
    let mut sources = BTreeMap::new();
    sources.insert(800, source.clone());
    let mut backend = RecordingDrainBackend::new(100 * mib, 1);

    // 1. Poll sticky IMDSv2 rebalance twice: first emits Rebalance, second is deduplicated to 0 events!
    let ev1 = host
        .process_cloud_events(
            now_ms,
            &sources,
            std::slice::from_ref(&target),
            &mut backend,
        )
        .unwrap();
    assert_eq!(ev1.len(), 1);
    assert!(matches!(ev1[0], CloudEventOutcome::Rebalance(r) if !r.duplicate_suppressed));
    let ev2 = host
        .process_cloud_events(
            now_ms,
            &sources,
            std::slice::from_ref(&target),
            &mut backend,
        )
        .unwrap();
    assert!(ev2.is_empty(), "sticky IMDSv2 rebalance must not re-emit");
    assert_eq!(backend.rebalance_cordons.len(), 1);

    // 2. Both IMDSv2 spot/instance-action AND EventBridge interruption warning fire!
    transport.set_imds_spot_action(Some(format!(
        r#"{{"action":"terminate","time":"{}"}}"#,
        format_rfc3339_unix_ms(deadline_ms)
    )));
    host.driver()
        .ingest_eventbridge_payload(&format!(
            r#"{{
                "version":"0","id":"eb-dup","detail-type":"EC2 Spot Instance Interruption Warning",
                "source":"aws.ec2","account":"1","time":"{}","region":"us-east-1","resources":[],
                "detail":{{"instance-id":"i-spot-dedup-01","instance-action":"terminate"}}
            }}"#,
            format_rfc3339_unix_ms(now_ms)
        ))
        .unwrap();

    let ev3 = host
        .process_cloud_events(
            now_ms,
            &sources,
            std::slice::from_ref(&target),
            &mut backend,
        )
        .unwrap();
    assert_eq!(ev3.len(), 2);
    // First drains cleanly; second is strictly suppressed (no double-drain!).
    match (&ev3[0], &ev3[1]) {
        (CloudEventOutcome::ReclaimDrained(first), CloudEventOutcome::ReclaimDrained(second)) => {
            assert!(!first.duplicate_suppressed);
            assert_eq!(first.continued_without_rollback, 1);
            assert!(second.duplicate_suppressed);
            assert_eq!(second.total_jobs(), 0);
        }
        other => panic!("unexpected outcomes: {other:?}"),
    }
    assert_eq!(backend.cordons.len(), 1);
    assert_eq!(backend.resumed.len(), 1);
    assert_eq!(
        host.drain_mut().worker_lifecycle(800, LeaseTerm(12)),
        Some(WorkerDrainLifecycle::Drained)
    );

    // 3. Subsequent sticky IMDSv2 poll emits NOTHING.
    let ev4 = host
        .process_cloud_events(
            now_ms + 5_000,
            &sources,
            std::slice::from_ref(&target),
            &mut backend,
        )
        .unwrap();
    assert!(ev4.is_empty());

    // 4. Late InstanceTerminated arrives AFTER completed drain -> MUST NOT roll back migrated job!
    host.driver()
        .ingest_eventbridge_payload(&format!(
            r#"{{
                "version":"0","id":"eb-term","detail-type":"EC2 Instance State-change Notification",
                "source":"aws.ec2","account":"1","time":"{}","region":"us-east-1","resources":[],
                "detail":{{"instance-id":"i-spot-dedup-01","state":"terminated"}}
            }}"#,
            format_rfc3339_unix_ms(deadline_ms)
        ))
        .unwrap();
    let ev5 = host
        .process_cloud_events(
            deadline_ms,
            &sources,
            std::slice::from_ref(&target),
            &mut backend,
        )
        .unwrap();
    assert_eq!(ev5.len(), 1);
    assert!(matches!(
        &ev5[0],
        CloudEventOutcome::HardKillRecovered(r) if r.duplicate_suppressed && r.total_jobs() == 0
    ));
    // Still ONLY the original clean zero-rollback resume!
    assert_eq!(backend.resumed.len(), 1);

    // 5. Separate worker: CloudConfirmedTermination followed by LeaseExpired -> second is no-op!
    let mut orch2 = DrainOrchestrator::default();
    let mut b2 = RecordingDrainBackend::new(100 * mib, 0);
    let r_cloud = orch2
        .recover_without_notice(
            &source,
            std::slice::from_ref(&target),
            HardLossTrigger::CloudConfirmedTermination {
                instance_id: inst_id,
                confirmed_at_unix_ms: now_ms,
            },
            &mut b2,
        )
        .unwrap();
    assert!(!r_cloud.duplicate_suppressed);
    assert_eq!(r_cloud.continued_after_rollback, 1);
    let r_lease = orch2
        .recover_without_notice(
            &source,
            &[target],
            HardLossTrigger::LeaseExpired {
                expired_at_unix_ms: now_ms + 10_000,
            },
            &mut b2,
        )
        .unwrap();
    assert!(r_lease.duplicate_suppressed);
    assert_eq!(r_lease.total_jobs(), 0);
    assert_eq!(b2.resumed.len(), 1);
}
