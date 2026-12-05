#![forbid(unsafe_code)]

//! Integration tests for startup cloud reconciliation, orphan/ghost repair with C0 `LeaseTerm`
//! fencing, worker-pushed IMDSv2 + EventBridge `SpotNoticeHub` driving `DrainOrchestrator`,
//! and multi-candidate live shadow mode (`ShadowPolicyRunner`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_autoscaler::reconcile::{
    CloudReconciler, MarkCloudTerminatedAction, MembershipWorkerState, MembershipWorkerView,
    ReconcileAction, ReconcileConfig, ReplacementDemand, SpotNoticeHub, SpotReactionAction,
};
use rvisor_infra_autoscaler::shadow::ShadowPolicyRunner;
use rvisor_infra_autoscaler::{
    AutoscalerError, CapacityPool, ClassSignals, CloudDriver, CloudEvent, CloudInstance,
    CloudInstanceId, CordonAck, DrainBackend, DrainConfig, DrainOrchestrator, FleetSignals,
    HostedJob, InstanceState, Locality, MaintenanceNotice, MembershipAutoscalerClient,
    NoticeSource, ScalePolicy, ShapeClassSpec, SnapshotUploadOutcome, SourceWorkerState,
    TargetBandConfig, TargetBandScalePolicy, TerminationConfirmation, WorkerDrainTarget,
};
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    DepartureReason, Locality as MembershipLocality, MembershipConfig, MembershipNode, WorkerStatus,
};
use rvisor_protocol::{
    BlobId, HostArch, HostProbe, JobId, JobRuntime, JobTier, JoinRequest, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, PreemptionOutcome, ShapeClassId, WorkerId,
};

struct RecordingCloudDriver {
    instances: Mutex<Vec<CloudInstance>>,
    launches: Mutex<Vec<(ShapeClassId, u32)>>,
    terminations: Mutex<Vec<CloudInstanceId>>,
}

impl RecordingCloudDriver {
    fn new(instances: Vec<CloudInstance>) -> Self {
        Self {
            instances: Mutex::new(instances),
            launches: Mutex::new(Vec::new()),
            terminations: Mutex::new(Vec::new()),
        }
    }

    fn launches(&self) -> Vec<(ShapeClassId, u32)> {
        self.launches.lock().expect("lock").clone()
    }

    fn terminations(&self) -> Vec<CloudInstanceId> {
        self.terminations.lock().expect("lock").clone()
    }
}

impl CloudDriver for RecordingCloudDriver {
    fn name(&self) -> &str {
        "recording-integration"
    }

    fn launch_instances(
        &self,
        spec: &ShapeClassSpec,
        count: u32,
        locality_hint: Option<&Locality>,
    ) -> Result<Vec<CloudInstance>, AutoscalerError> {
        self.launches.lock().expect("lock").push((spec.id, count));
        let loc = locality_hint.cloned().unwrap_or_default();
        Ok((0..count)
            .map(|i| CloudInstance {
                instance_id: CloudInstanceId::new(format!("i-launched-{}-{i}", spec.id)),
                shape_class: spec.id,
                pool: spec.pool,
                locality: loc.clone(),
                state: InstanceState::Pending,
                launched_at_ms: 100_000,
                private_ip: None,
            })
            .collect())
    }

    fn terminate_instances(
        &self,
        instance_ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
        self.terminations
            .lock()
            .expect("lock")
            .extend(instance_ids.iter().cloned());
        Ok(instance_ids.to_vec())
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError> {
        Ok(self.instances.lock().expect("lock").clone())
    }

    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn confirm_terminated(
        &self,
        instance_id: &CloudInstanceId,
    ) -> Result<TerminationConfirmation, AutoscalerError> {
        Ok(TerminationConfirmation {
            instance_id: instance_id.clone(),
            confirmed_terminated: false,
            state: InstanceState::Running,
            checked_at_unix_ms: 0,
            reason: None,
        })
    }
}

fn spawn_single_node_membership() -> Arc<MembershipNode> {
    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn membership"),
    );
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader(), "membership node failed to elect leader");
    node
}

fn sample_probe(reclaimable: bool) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [1; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0xBB; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn sample_join_req(identity: &str, port: u16, reclaimable: bool) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: sample_probe(reclaimable),
    }
}

fn sample_cloud_instance(
    id: &str,
    shape_class: ShapeClassId,
    state: InstanceState,
    launched_at_ms: u64,
) -> CloudInstance {
    CloudInstance {
        instance_id: CloudInstanceId::new(id),
        shape_class,
        pool: CapacityPool::Spot,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        state,
        launched_at_ms,
        private_ip: Some("10.0.1.5".to_owned()),
    }
}

#[test]
fn reconcile_repairs_orphans_and_applies_lease_term_fenced_ghost_terminations_to_c0() {
    let node = spawn_single_node_membership();
    let client = MembershipAutoscalerClient::from_node(Arc::clone(&node));
    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1");

    let live_join = node
        .join_with_locality(sample_join_req("w-live", 42001, true), loc.clone())
        .expect("join live");
    let ghost_term_join = node
        .join_with_locality(sample_join_req("w-ghost-term", 42002, true), loc.clone())
        .expect("join ghost-term");
    let ghost_absent_join = node
        .join_with_locality(sample_join_req("w-ghost-absent", 42003, true), loc)
        .expect("join ghost-absent");

    let views = vec![
        MembershipWorkerView::from_worker_record(
            &live_join.record,
            CloudInstanceId::new("i-live"),
            10_000,
        ),
        MembershipWorkerView::from_worker_record(
            &ghost_term_join.record,
            CloudInstanceId::new("i-ghost-term"),
            10_000,
        ),
        MembershipWorkerView::from_worker_record(
            &ghost_absent_join.record,
            CloudInstanceId::new("i-ghost-absent"),
            10_000,
        ),
    ];

    let driver = RecordingCloudDriver::new(vec![
        sample_cloud_instance("i-live", 1, InstanceState::Running, 10_000),
        sample_cloud_instance("i-pending-join", 1, InstanceState::Pending, 480_000),
        sample_cloud_instance("i-orphan-1", 1, InstanceState::Running, 50_000),
        sample_cloud_instance("i-orphan-2", 1, InstanceState::Running, 60_000),
        sample_cloud_instance("i-ghost-term", 1, InstanceState::Terminated, 10_000),
    ]);

    let reconciler = CloudReconciler::new(ReconcileConfig {
        join_grace_ms: 120_000,
        max_orphan_terminations_per_pass: 1,
        terminate_orphans: true,
    });

    let report = reconciler
        .reconcile_and_apply(&driver, &views, 500_000)
        .expect("reconcile");

    assert_eq!(report.adopted_count(), 1);
    assert_eq!(report.pending_join_count(), 1);
    assert_eq!(report.orphans_terminated_count(), 1);
    assert_eq!(report.orphans_deferred_count(), 1);
    assert_eq!(report.ghosts_marked_count(), 2);
    assert_eq!(
        driver.terminations(),
        vec![CloudInstanceId::new("i-orphan-1")]
    );

    // Apply LeaseTerm-fenced MarkCloudTerminated to live C0 cluster.
    let (applied, errors) = report.apply_ghost_terminations(&client);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    assert_eq!(applied.len(), 2);

    let all_workers = client.list_all_workers(true).expect("list all");
    for wid in [
        ghost_term_join.record.worker_id,
        ghost_absent_join.record.worker_id,
    ] {
        let rec = all_workers
            .iter()
            .find(|w| w.worker_id == wid)
            .expect("worker present");
        assert!(matches!(
            rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated,
                ..
            }
        ));
    }

    // Stale LeaseTerm fence check: re-running with a stale term for live_join must fail in C0
    // without touching the active worker.
    let stale_report = rvisor_infra_autoscaler::reconcile::ReconcileReport {
        observed_at_unix_ms: 500_000,
        actions: vec![ReconcileAction::GhostMarkedCloudTerminated {
            action: MarkCloudTerminatedAction {
                worker_id: live_join.record.worker_id,
                cloud_instance_id: CloudInstanceId::new("i-live"),
                lease_term: LeaseTerm(live_join.record.lease_term.0.saturating_add(99)),
            },
            reason: "stale fence test".to_owned(),
        }],
        errors: Vec::new(),
    };
    let (stale_applied, stale_errors) = stale_report.apply_ghost_terminations(&client);
    assert!(stale_applied.is_empty());
    assert_eq!(stale_errors.len(), 1);

    let live_workers = client.list_workers().expect("list live");
    assert_eq!(live_workers.len(), 1);
    assert_eq!(live_workers[0].worker_id, live_join.record.worker_id);
}

#[derive(Default)]
struct MemoryDrainBackend {
    cordoned: Vec<(WorkerId, LeaseTerm, u64)>,
    resumed: Vec<(JobId, WorkerId)>,
}

impl DrainBackend for MemoryDrainBackend {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        self.cordoned
            .push((worker_id, lease_term, drain_until_unix_ms));
        Ok(CordonAck {
            accepted: true,
            flushed_exits: 0,
        })
    }

    fn apply_rebalance_cordon(
        &mut self,
        _worker_id: WorkerId,
        _new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn notify_maintenance(
        &mut self,
        _worker_id: WorkerId,
        _job_id: JobId,
        _notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn stop_and_upload_snapshot(
        &mut self,
        _source_worker: WorkerId,
        job: &HostedJob,
        _cutoff_unix_ms: u64,
        _now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        Ok(SnapshotUploadOutcome::Committed {
            manifest: BlobId::ZERO,
            duration_ms: 100,
            bytes_uploaded: job.dirty_bytes,
        })
    }

    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        _new_epoch: PlacementEpoch,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.resumed.push((job.job_id, target_worker));
        Ok(())
    }

    fn record_stopped_with_snapshot(
        &mut self,
        _job: &HostedJob,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn terminate_job(
        &mut self,
        _source_worker: WorkerId,
        _job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }
}

#[test]
fn spot_notice_hub_feeds_drain_orchestrator_and_deduplicates_eventbridge_echo() {
    let mut hub = SpotNoticeHub::new(64);
    let inst = CloudInstanceId::new("i-spot-worker-1");
    hub.register_instance(inst.clone(), Some(101), 3, CapacityPool::Spot);

    // 1. Worker pushes raw IMDSv2 spot/instance-action payload.
    let imds_payload = r#"{"action":"terminate","time":"2026-11-30T15:02:00Z"}"#;
    let now = rvisor_infra_autoscaler::parse_rfc3339_unix_ms("2026-11-30T15:00:00Z").unwrap();
    let reaction = hub
        .ingest_imds_spot_action_payload(101, inst.clone(), 3, imds_payload, now)
        .expect("parse imds")
        .expect("fresh reaction");

    assert_eq!(reaction.source, NoticeSource::ImdsV2);
    assert_eq!(
        reaction.replacement_demand,
        Some(ReplacementDemand {
            shape_class: 3,
            pool: CapacityPool::Spot,
            count: 1,
            urgent: true,
        })
    );
    let trigger = reaction.drain_trigger.expect("drain trigger");

    // 2. Drive DrainOrchestrator directly with the produced DrainTrigger.
    let mut orchestrator = DrainOrchestrator::new(DrainConfig::default());
    let mut backend = MemoryDrainBackend::default();
    let source = SourceWorkerState {
        worker_id: 101,
        instance_id: Some(inst.clone()),
        lease_term: LeaseTerm(4),
        shape_class: 3,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        reclaimable: true,
        drain_rate_bytes_per_sec: 100_000_000,
        pass_interval_ms: 10_000,
        pending_exits: 0,
        jobs: vec![HostedJob {
            job_id: JobId::new(0, 5001),
            tenant_id: 1,
            shape_class: 3,
            hardware: None,
            runtime: JobRuntime::Rvisor,
            tier: JobTier::Spot,
            preemption_outcome: PreemptionOutcome::Move,
            epoch: PlacementEpoch(1),
            cpu_millis: 1000,
            memory_mib: 1024,
            dirty_bytes: 1_000_000,
            checkpointable: true,
            warden_build_digest: [0xBB; 32],
            last_committed_pass: None,
            pass_interval_ms: 10_000,
            region_pinned: false,
        }],
    };
    let targets = vec![WorkerDrainTarget {
        worker_id: 202,
        shape_class: 3,
        hardware: None,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        probe: sample_probe(true),
        draining: false,
        rebalance_cordoned: false,
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        available_warden_builds: Vec::new(),
    }];

    let drain_report = orchestrator
        .drain_with_notice(&source, &targets, trigger, now, &mut backend)
        .expect("drain");
    assert!(drain_report.zero_rollback_and_loss());
    assert_eq!(drain_report.continued_without_rollback, 1);
    assert_eq!(backend.resumed, vec![(JobId::new(0, 5001), 202)]);

    // 3. EventBridge delivers the same interruption 1s later -> deduplicated cleanly.
    let eb_payload = r#"{
        "source": "aws.ec2",
        "detail-type": "EC2 Spot Instance Interruption Warning",
        "time": "2026-11-30T15:00:00Z",
        "detail": {
            "instance-id": "i-spot-worker-1",
            "instance-action": "terminate"
        }
    }"#;
    let dup = hub
        .ingest_eventbridge_payload(eb_payload, now + 1_000)
        .expect("parse eb");
    assert!(dup.is_none());
    assert_eq!(hub.total_deduplicated(), 1);

    // 4. EventBridge rebalance recommendation for the same instance -> fresh non-drain reaction.
    let eb_rebalance = r#"{
        "source": "aws.ec2",
        "detail-type": "EC2 Instance Rebalance Recommendation",
        "time": "2026-11-30T14:55:00Z",
        "detail": {
            "instance-id": "i-spot-worker-1"
        }
    }"#;
    let reb = hub
        .ingest_eventbridge_payload(eb_rebalance, now + 2_000)
        .expect("parse rebalance")
        .expect("fresh rebalance");
    assert!(matches!(
        reb.action,
        SpotReactionAction::RebalanceCordon {
            source: NoticeSource::EventBridge,
            ..
        }
    ));
    assert!(reb.drain_trigger.is_none());
}

#[test]
fn shadow_policy_runner_evaluates_multiple_candidates_and_renders_promotion_report() {
    let prod = TargetBandScalePolicy::default();
    let parity = TargetBandScalePolicy::default();
    let faster_scale_up = TargetBandScalePolicy::new(TargetBandConfig {
        target_util_low: 0.25,
        target_util_ideal: 0.45,
        target_util_high: 0.65,
        queue_jobs_per_worker: 2,
        ..TargetBandConfig::default()
    })
    .expect("valid");
    let conservative = TargetBandScalePolicy::new(TargetBandConfig {
        target_util_low: 0.20,
        target_util_ideal: 0.60,
        target_util_high: 0.85,
        queue_jobs_per_worker: 8,
        scale_down_hysteresis_samples: 1,
        ..TargetBandConfig::default()
    })
    .expect("valid");

    let mut runner = ShadowPolicyRunner::new(Box::new(prod))
        .with_candidate("parity", Box::new(parity))
        .with_candidate("faster-up", Box::new(faster_scale_up))
        .with_candidate("conservative", Box::new(conservative))
        .with_hourly_costs([(1, 0.80), (2, 2.50)])
        .with_max_divergence_events(16);

    let spec1 = ShapeClassSpec {
        id: 1,
        name: "cpu-spot".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::Spot,
        worker_cpu_millis: 4_000,
        worker_memory_mib: 8_192,
        default_notice_ms: 120_000,
        instance_type: "c7i.xlarge".to_owned(),
        min_workers: 1,
        max_workers: 20,
    };

    let driver = RecordingCloudDriver::new(vec![
        sample_cloud_instance("i-1", 1, InstanceState::Running, 1_000),
        sample_cloud_instance("i-2", 1, InstanceState::Running, 1_000),
        sample_cloud_instance("i-3", 1, InstanceState::Running, 1_000),
        sample_cloud_instance("i-4", 1, InstanceState::Running, 1_000),
    ]);

    // Tick 1: Queue backlog = 8 jobs (prod +2, parity +2, faster-up +4, conservative +1).
    let mut sig1 = ClassSignals::empty(1);
    sig1.active_workers = 4;
    sig1.queue_depth = 8;
    let mut fleet1 = FleetSignals::new(100_000);
    fleet1.insert_class(spec1.clone(), sig1);
    let t1 = runner
        .evaluate_and_apply_production(&fleet1, &driver, &BTreeMap::new(), &BTreeMap::new())
        .expect("tick 1");
    assert_eq!(t1.launched.len(), 2);

    // Tick 2: Low utilization (0.10) with 2 consecutive samples:
    // prod needs 3 samples -> 0; conservative needs 1 sample -> terminates.
    let mut sig2 = ClassSignals::empty(1);
    sig2.active_workers = 4;
    sig2.cpu_utilization = 0.10;
    sig2.consecutive_low_util_samples = 2;
    let mut fleet2 = FleetSignals::new(200_000);
    fleet2.insert_class(spec1, sig2);
    let t2 = runner
        .evaluate_and_apply_production(&fleet2, &driver, &BTreeMap::new(), &BTreeMap::new())
        .expect("tick 2");
    assert!(t2.terminated.is_empty());

    // Driver MUST have seen ONLY production's +2 launch and 0 terminations.
    assert_eq!(driver.launches(), vec![(1, 2)]);
    assert!(driver.terminations().is_empty());

    let parity_sum = runner.summary("parity").expect("parity");
    assert_eq!(parity_sum.agreement_ratio(), 1.0);
    assert_eq!(parity_sum.divergence_ticks, 0);
    assert_eq!(parity_sum.scale_up_agreements, 1);

    let faster_sum = runner.summary("faster-up").expect("faster-up");
    assert_eq!(faster_sum.scale_up_divergences, 1);
    assert_eq!(faster_sum.total_net_instance_delta(), 2);
    assert_eq!(faster_sum.max_pending_slo_divergence, 2);
    assert!((faster_sum.cumulative_hourly_cost_delta_usd - 1.60).abs() < 1e-9);

    let cons_sum = runner.summary("conservative").expect("conservative");
    assert_eq!(cons_sum.scale_up_divergences, 1);
    assert_eq!(cons_sum.scale_down_divergences, 1);
    assert_eq!(cons_sum.max_pending_slo_divergence, 1);
    assert!(cons_sum.total_net_instance_delta() < 0);

    let report = runner.render_markdown_report();
    assert!(report.contains("| `parity` | 2 | 100.0% |"));
    assert!(report.contains("`faster-up`"));
    assert!(report.contains("`conservative`"));
    assert!(report.contains("Max Pending-SLO Div"));
}

#[test]
fn reconcile_worker_state_matches_membership_live_flag() {
    assert!(MembershipWorkerState::Active.is_live());
    assert!(MembershipWorkerState::Draining.is_live());
    assert!(!MembershipWorkerState::Departed.is_live());
    // Ensure ScalePolicy trait object safety works smoothly in ShadowPolicyRunner.
    let policy: Box<dyn ScalePolicy> = Box::new(TargetBandScalePolicy::default());
    let runner = ShadowPolicyRunner::new(policy);
    assert_eq!(runner.production_policy_name(), "builtin-target-band");
}
