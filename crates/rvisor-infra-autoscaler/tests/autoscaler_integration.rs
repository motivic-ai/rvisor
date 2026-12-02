#![forbid(unsafe_code)]

//! End-to-end and adversarial integration tests for M5 Package C5 (`rvisor-infra-autoscaler`).
//!
//! Covers:
//! - M5 Demo 4: asymmetric fleet scaling (`arm64+KVM`, `x86_64+no-KVM`, `x86_64+GPU`,
//!   on-demand vs spot) against mocked `AwsDriver` plus `StaticDriver` no-op verification.
//! - M5 Demo 6 (with notice & without notice): smallest-residue-first drain, locality ranking,
//!   zero-spare-capacity fallback, deadline-reserve cutoff, cloud-confirmed termination, and lease expiry.
//! - On-demand preemption of spot sharing the same drain engine.
//! - Rebalance recommendation cordoning + tightening passes without draining.
//! - Spot-aware rollout controller ignoring spot churn storms, halting/rolling back on real
//!   build failures, skipping notice-blocked workers, and M6 cohort/completion/dedup invariants.
//! - Real TCP loopback (`127.0.0.1:0`) IMDSv2 + EC2 + EventBridge HTTP/1.1 transport & parsers.
//! - Adversarial regression suites for review findings B1-B5, M1-M8, and m1-m8.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_autoscaler::{
    AWS_SPOT_DEFAULT_NOTICE_MS, AutoscalerError, AutoscalerHost, AwsDriver, AwsDriverConfig,
    AwsTransport, CapacityPool, ClassSignals, CloudDriver, CloudEvent, CloudEventOutcome,
    CloudInstanceId, CommittedPass, CordonAck, DrainBackend, DrainConfig, DrainOrchestrator,
    DrainTrigger, DrainTriggerKind, EventClassification, FleetSignals, GpuClassSpec,
    HardLossTrigger, HardwareProfile, HostedJob, HttpAwsTransport, HttpMethod, HttpRequest,
    HttpResponse, InstanceState, JobDrainDisposition, Locality, LocalityTier, MAX_PLUGIN_ACTIONS,
    MaintenanceKind, MaintenanceNotice, NoticeSource, PreemptionDemand, RolloutAction,
    RolloutConfig, RolloutController, RolloutPhase, RolloutStatus, ScaleAction, ScaleDecision,
    ScalePluginAdapter, ScalePluginRuntime, ScalePolicy, ScaleReason, ScaleTrace,
    ShadowPolicyRunner, ShapeClassSpec, SnapshotUploadOutcome, SourceWorkerState, SpotAction,
    StaticDriver, TargetBandConfig, TargetBandScalePolicy, WorkerDrainLifecycle, WorkerDrainTarget,
    WorkerEvent, WorkerRolloutState, decode_fleet_signals, decode_scale_decision,
    encode_scale_decision, format_rfc3339_unix_ms, json_quote, parse_eventbridge_event,
    parse_imds_rebalance, parse_imds_spot_action, parse_json, parse_rfc3339_unix_ms,
};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, Digest, HashAlgorithm, HostArch, HostProbe, JobId, JobRuntime,
    JobTier, LeaseTerm, PlacementEpoch, PreemptionOutcome, ShapeClassId, WorkerId,
};

// ---------------------------------------------------------------------------
// Shared test fixtures & mocks
// ---------------------------------------------------------------------------

fn make_probe(
    arch: HostArch,
    has_kvm: bool,
    reclaimable: bool,
    gpu_count: u16,
    cpu_millis: u32,
    mem_mib: u32,
    build: Digest,
) -> HostProbe {
    HostProbe {
        arch,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: mem_mib,
        total_cpu_millis: cpu_millis,
        has_kvm,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: match arch {
            HostArch::Arm64 => 48,
            HostArch::X86_64 => 47,
        },
        warden_build_digest: build,
        gpu_classes: Vec::new(),
    }
}

fn make_blob(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [seed; 32],
    )
}

#[derive(Clone)]
struct MockEc2State {
    next_id: u64,
    instances: BTreeMap<String, (ShapeClassId, String, String, String, String)>,
    imds_token: String,
    imds_token_calls: u32,
    imds_spot_action: Option<String>,
    imds_rebalance: Option<String>,
    describe_override: Option<(u16, String)>,
    launch_requests: Vec<(ShapeClassId, String, u32)>,
    terminate_requests: Vec<Vec<String>>,
}

impl Default for MockEc2State {
    fn default() -> Self {
        Self {
            next_id: 1,
            instances: BTreeMap::new(),
            imds_token: "imds-v2-session-token".to_owned(),
            imds_token_calls: 0,
            imds_spot_action: None,
            imds_rebalance: None,
            describe_override: None,
            launch_requests: Vec::new(),
            terminate_requests: Vec::new(),
        }
    }
}

#[derive(Clone, Default)]
struct MockAwsTransport {
    state: Arc<Mutex<MockEc2State>>,
}

impl MockAwsTransport {
    fn set_instance_state(&self, id: &str, new_state: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.instances.get_mut(id) {
            entry.4 = new_state.to_owned();
        } else {
            st.instances.insert(
                id.to_owned(),
                (
                    1,
                    "spot".to_owned(),
                    "us-east-1a".to_owned(),
                    "vpc-1".to_owned(),
                    new_state.to_owned(),
                ),
            );
        }
    }

    fn set_imds_spot_action(&self, body: Option<String>) {
        self.state.lock().unwrap().imds_spot_action = body;
    }

    fn set_imds_rebalance(&self, body: Option<String>) {
        self.state.lock().unwrap().imds_rebalance = body;
    }

    fn set_describe_override(&self, override_resp: Option<(u16, String)>) {
        self.state.lock().unwrap().describe_override = override_resp;
    }

    fn imds_token_calls(&self) -> u32 {
        self.state.lock().unwrap().imds_token_calls
    }
}

impl AwsTransport for MockAwsTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, AutoscalerError> {
        let mut st = self.state.lock().unwrap();
        if request.url.ends_with("/latest/api/token") && request.method == HttpMethod::Put {
            st.imds_token_calls += 1;
            return Ok(HttpResponse::ok_text(st.imds_token.clone()));
        }
        if request
            .url
            .ends_with("/latest/meta-data/spot/instance-action")
        {
            let valid_token = request.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("x-aws-ec2-metadata-token") && v == &st.imds_token
            });
            if !valid_token {
                return Ok(HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"Unauthorized".to_vec(),
                });
            }
            return match &st.imds_spot_action {
                Some(body) => Ok(HttpResponse::ok_json(body.clone())),
                None => Ok(HttpResponse::not_found()),
            };
        }
        if request
            .url
            .ends_with("/latest/meta-data/events/recommendations/rebalance")
        {
            return match &st.imds_rebalance {
                Some(body) => Ok(HttpResponse::ok_json(body.clone())),
                None => Ok(HttpResponse::not_found()),
            };
        }
        if request.url.ends_with("/ec2/run-instances") {
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let class_id = doc.get("shapeClass").unwrap().as_u64().unwrap() as ShapeClassId;
            let market = doc.get_str("marketType").unwrap().to_owned();
            let count = doc.get("count").unwrap().as_u64().unwrap() as u32;
            let az = doc.get_str("availabilityZone").unwrap().to_owned();
            let vpc = doc.get_str("vpcId").unwrap().to_owned();
            st.launch_requests.push((class_id, market.clone(), count));

            let mut entries = Vec::new();
            for _ in 0..count {
                let seq = st.next_id;
                st.next_id += 1;
                let id = format!("i-c{class_id}-{market}-{seq:04}");
                st.instances.insert(
                    id.clone(),
                    (
                        class_id,
                        market.clone(),
                        az.clone(),
                        vpc.clone(),
                        "running".to_owned(),
                    ),
                );
                entries.push(format!(
                    "{{\"instanceId\":{},\"state\":\"running\",\"availabilityZone\":{},\"vpcId\":{},\"privateIp\":\"10.0.{}.{}\"}}",
                    json_quote(&id),
                    json_quote(&az),
                    json_quote(&vpc),
                    class_id,
                    seq % 250
                ));
            }
            return Ok(HttpResponse::ok_json(format!(
                "{{\"instances\":[{}]}}",
                entries.join(",")
            )));
        }
        if request.url.ends_with("/ec2/terminate-instances") {
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let ids: Vec<String> = doc
                .get("instanceIds")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            st.terminate_requests.push(ids.clone());
            for id in &ids {
                if let Some(entry) = st.instances.get_mut(id) {
                    entry.4 = "terminated".to_owned();
                }
            }
            let quoted: Vec<String> = ids.iter().map(|s| json_quote(s)).collect();
            return Ok(HttpResponse::ok_json(format!(
                "{{\"terminatedInstanceIds\":[{}]}}",
                quoted.join(",")
            )));
        }
        if request.url.ends_with("/ec2/describe-instances") {
            if let Some((code, ref resp_body)) = st.describe_override {
                return Ok(HttpResponse {
                    status: code,
                    headers: Vec::new(),
                    body: resp_body.as_bytes().to_vec(),
                });
            }
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let ids: Vec<String> = doc
                .get("instanceIds")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            let mut entries = Vec::new();
            for id in &ids {
                if let Some((_, _, _, _, state)) = st.instances.get(id) {
                    entries.push(format!(
                        "{{\"instanceId\":{},\"state\":{},\"reason\":\"mock-state\"}}",
                        json_quote(id),
                        json_quote(state)
                    ));
                } else {
                    return Ok(HttpResponse::ok_json(
                        r#"{"errorCode":"InvalidInstanceID.NotFound"}"#,
                    ));
                }
            }
            return Ok(HttpResponse::ok_json(format!(
                "{{\"instances\":[{}]}}",
                entries.join(",")
            )));
        }

        Ok(HttpResponse::not_found())
    }
}

struct RecordingDrainBackend {
    drain_rate_bytes_per_sec: u64,
    flushed_exits_reply: u32,
    vanish_on_job: Option<JobId>,
    cordons: Vec<(WorkerId, LeaseTerm, u64)>,
    rebalance_cordons: Vec<(WorkerId, u64)>,
    maintenance_notices: Vec<(WorkerId, JobId, MaintenanceNotice)>,
    uploaded_order: Vec<JobId>,
    resumed: Vec<(JobId, WorkerId, PlacementEpoch, BlobId)>,
    stopped_with_snapshot: Vec<(JobId, BlobId)>,
    terminated: Vec<(WorkerId, JobId)>,
    manifest_seq: u8,
}

impl RecordingDrainBackend {
    fn new(drain_rate_bytes_per_sec: u64, flushed_exits_reply: u32) -> Self {
        Self {
            drain_rate_bytes_per_sec,
            flushed_exits_reply,
            vanish_on_job: None,
            cordons: Vec::new(),
            rebalance_cordons: Vec::new(),
            maintenance_notices: Vec::new(),
            uploaded_order: Vec::new(),
            resumed: Vec::new(),
            stopped_with_snapshot: Vec::new(),
            terminated: Vec::new(),
            manifest_seq: 0x40,
        }
    }
}

impl DrainBackend for RecordingDrainBackend {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        self.cordons
            .push((worker_id, lease_term, drain_until_unix_ms));
        Ok(CordonAck {
            accepted: true,
            flushed_exits: self.flushed_exits_reply,
        })
    }

    fn apply_rebalance_cordon(
        &mut self,
        worker_id: WorkerId,
        new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        self.rebalance_cordons
            .push((worker_id, new_pass_interval_ms));
        Ok(())
    }

    fn notify_maintenance(
        &mut self,
        worker_id: WorkerId,
        job_id: JobId,
        notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        self.maintenance_notices.push((worker_id, job_id, *notice));
        Ok(())
    }

    fn stop_and_upload_snapshot(
        &mut self,
        _source_worker: WorkerId,
        job: &HostedJob,
        cutoff_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        if self.vanish_on_job == Some(job.job_id) {
            return Ok(SnapshotUploadOutcome::WorkerVanished {
                reason: "simulated mid-drain power loss".to_owned(),
            });
        }
        let duration_ms = if self.drain_rate_bytes_per_sec == 0 {
            u64::MAX
        } else {
            (u128::from(job.dirty_bytes) * 1000).div_ceil(u128::from(self.drain_rate_bytes_per_sec))
                as u64
        };
        if now_unix_ms.saturating_add(duration_ms) > cutoff_unix_ms {
            let spent = cutoff_unix_ms.saturating_sub(now_unix_ms);
            return Ok(SnapshotUploadOutcome::DeadlineExceeded { elapsed_ms: spent });
        }
        self.uploaded_order.push(job.job_id);
        let seed = self.manifest_seq;
        self.manifest_seq = self.manifest_seq.wrapping_add(1);
        Ok(SnapshotUploadOutcome::Committed {
            manifest: make_blob(seed),
            duration_ms,
            bytes_uploaded: job.dirty_bytes,
        })
    }

    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        new_epoch: PlacementEpoch,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.resumed
            .push((job.job_id, target_worker, new_epoch, manifest));
        Ok(())
    }

    fn record_stopped_with_snapshot(
        &mut self,
        job: &HostedJob,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.stopped_with_snapshot.push((job.job_id, manifest));
        Ok(())
    }

    fn terminate_job(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        self.terminated.push((source_worker, job.job_id));
        Ok(())
    }
}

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

// ---------------------------------------------------------------------------
// 7. Real Loopback HTTP/1.1 Transport + IMDSv2 + EventBridge + B5/M8/m7 Tests
// ---------------------------------------------------------------------------

struct MockHttpServerGuard {
    addr: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for MockHttpServerGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_mock_aws_http_server(
    imds_action_json: Arc<Mutex<Option<String>>>,
    imds_rebalance_json: Arc<Mutex<Option<String>>>,
    eb_events_raw: Arc<Mutex<Vec<String>>>,
    force_401_once: Arc<AtomicBool>,
) -> MockHttpServerGuard {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback port 0");
    let addr = listener.local_addr().unwrap().to_string();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown);

    let handle = thread::spawn(move || {
        let mut token_gen = 0u32;
        while !shutdown_clone.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if shutdown_clone.load(Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("/");

            let mut content_len = 0usize;
            let mut token_hdr = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.trim().split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-aws-ec2-metadata-token") {
                        token_hdr = v.trim().to_owned();
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                let _ = reader.read_exact(&mut body);
            }

            let (status, resp_body, chunked) = match (method, path) {
                ("PUT", "/latest/api/token") => {
                    token_gen += 1;
                    ("200 OK", format!("tok-{token_gen}"), false)
                }
                ("GET", "/latest/meta-data/spot/instance-action") => {
                    if force_401_once.swap(false, Ordering::SeqCst) {
                        ("401 Unauthorized", "expired".to_owned(), false)
                    } else if token_hdr.is_empty() {
                        ("401 Unauthorized", "missing token".to_owned(), false)
                    } else if let Some(json) = imds_action_json.lock().unwrap().clone() {
                        ("200 OK", json, false)
                    } else {
                        ("404 Not Found", "not found".to_owned(), false)
                    }
                }
                ("GET", "/latest/meta-data/events/recommendations/rebalance") => {
                    if let Some(json) = imds_rebalance_json.lock().unwrap().clone() {
                        ("200 OK", json, false)
                    } else {
                        ("404 Not Found", "not found".to_owned(), false)
                    }
                }
                ("GET", "/events") => {
                    let drained: Vec<String> = {
                        let mut guard = eb_events_raw.lock().unwrap();
                        std::mem::take(&mut *guard)
                    };
                    // `eb_events_raw` holds pre-formatted JSON elements (both quoted strings AND raw JSON objects!).
                    ("200 OK", format!("{{\"events\":[{}]}}", drained.join(",")), true)
                }
                ("POST", "/ec2/describe-instances") => (
                    "200 OK",
                    r#"{"instances":[{"instanceId":"i-http-01","state":"terminated","reason":"SpotInterruption"}]}"#
                        .to_owned(),
                    false,
                ),
                _ => ("404 Not Found", "unknown".to_owned(), false),
            };

            if chunked {
                let resp = format!(
                    "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{resp_body}\r\n0\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    MockHttpServerGuard {
        addr,
        shutdown,
        handle: Some(handle),
    }
}

#[test]
fn aws_driver_real_http_loopback_imdsv2_ec2_and_eventbridge_parsers() {
    let imds_action = Arc::new(Mutex::new(None::<String>));
    let imds_rebalance = Arc::new(Mutex::new(None::<String>));
    let eb_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let force_401_once = Arc::new(AtomicBool::new(true));

    let server = start_mock_aws_http_server(
        Arc::clone(&imds_action),
        Arc::clone(&imds_rebalance),
        Arc::clone(&eb_events),
        Arc::clone(&force_401_once),
    );
    let base_url = format!("http://{}", server.addr);

    let mut cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", &base_url);
    cfg.imds_endpoint = Some(base_url.clone());
    cfg.eventbridge_endpoint = Some(base_url);
    cfg.local_instance_id = Some(CloudInstanceId::new("i-http-01"));

    let driver = AwsDriver::with_http_transport(cfg);
    driver
        .register_worker_instance(CloudInstanceId::new("i-http-01"), 901)
        .unwrap();

    assert!(driver.poll_imds_spot_action().unwrap().is_none());
    assert!(driver.poll_imds_rebalance().unwrap().is_none());

    *imds_action.lock().unwrap() =
        Some(r#"{"action":"hibernate","time":"2026-11-29T04:10:00Z"}"#.to_owned());
    *imds_rebalance.lock().unwrap() = Some(r#"{"noticeTime":"2026-11-29T04:05:00Z"}"#.to_owned());

    // Push string-encoded EventBridge event AND raw JSON object EventBridge events (Minor 7).
    let eb1 = r#"{
        "version": "0",
        "id": "eb-1",
        "detail-type": "EC2 Spot Instance Interruption Warning",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:08:00Z",
        "region": "us-east-1",
        "resources": ["arn:aws:ec2:us-east-1:111122223333:instance/i-http-01"],
        "detail": {"instance-id": "i-http-01", "instance-action": "stop"}
    }"#;
    let eb2_raw_obj = r#"{
        "version": "0",
        "id": "eb-2",
        "detail-type": "EC2 Instance Rebalance Recommendation",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:04:00Z",
        "region": "us-east-1",
        "resources": [],
        "detail": {"instance-id": "i-http-01"}
    }"#;
    let eb3_raw_obj = r#"{
        "version": "0",
        "id": "eb-3",
        "detail-type": "EC2 Instance State-change Notification",
        "source": "aws.ec2",
        "account": "111122223333",
        "time": "2026-11-29T04:10:01Z",
        "region": "us-east-1",
        "resources": [],
        "detail": {"instance-id": "i-http-01", "state": "terminated"}
    }"#;
    eb_events.lock().unwrap().push(json_quote(eb1));
    eb_events.lock().unwrap().push(eb2_raw_obj.to_owned());
    eb_events.lock().unwrap().push(eb3_raw_obj.to_owned());

    let polled = driver.poll_events().unwrap();
    assert_eq!(polled.len(), 5);
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::ReclaimNotice(n)
            if n.worker_id == Some(901)
                && n.action == SpotAction::Hibernate
                && n.source == NoticeSource::ImdsV2
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::ReclaimNotice(n)
            if n.worker_id == Some(901)
                && n.action == SpotAction::Stop
                && n.source == NoticeSource::EventBridge
                && n.deadline_unix_ms
                    == parse_rfc3339_unix_ms("2026-11-29T04:08:00Z").unwrap()
                        + AWS_SPOT_DEFAULT_NOTICE_MS
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::RebalanceRecommendation(r)
            if r.worker_id == Some(901) && r.source == NoticeSource::EventBridge
    )));
    assert!(polled.iter().any(|e| matches!(
        e,
        CloudEvent::InstanceTerminated {
            worker_id: Some(901),
            ..
        }
    )));

    let conf = driver
        .confirm_terminated(&CloudInstanceId::new("i-http-01"))
        .unwrap();
    assert!(conf.confirmed_terminated);
    assert_eq!(conf.state, InstanceState::Terminated);

    // Negative parser cases.
    assert!(parse_imds_spot_action(CloudInstanceId::new("i-1"), "not-json", 0).is_err());
    assert!(
        parse_imds_spot_action(
            CloudInstanceId::new("i-1"),
            r#"{"action":"explode","time":"2026-11-29T04:00:00Z"}"#,
            0
        )
        .is_err()
    );
    assert!(parse_imds_rebalance(CloudInstanceId::new("i-1"), r#"{}"#).is_err());
    assert!(
        parse_eventbridge_event(
            r#"{"source":"aws.s3","detail-type":"x","time":"2026-11-29T04:00:00Z","detail":{"instance-id":"i-1"}}"#,
            0
        )
        .is_err()
    );
}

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

#[test]
fn b3_confirm_terminated_rejects_bare_404_and_accepts_explicit_not_found_error_code() {
    let transport = MockAwsTransport::default();
    let cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    let driver = AwsDriver::new(cfg, transport.clone());
    let id = CloudInstanceId::new("i-b3-check");

    // Bare text HTTP 404 (e.g. misconfigured proxy/path) MUST return Err, NEVER confirmed_terminated!
    transport.set_describe_override(Some((404, "Not Found".to_owned())));
    assert!(driver.confirm_terminated(&id).is_err());

    // JSON HTTP 404 with unrelated errorCode MUST return Err!
    transport.set_describe_override(Some((404, r#"{"errorCode":"UnknownRoute"}"#.to_owned())));
    assert!(driver.confirm_terminated(&id).is_err());

    // HTTP 400 or 404 with explicit EC2 `InvalidInstanceID.NotFound` JSON confirms terminated!
    for status in [200u16, 400, 404] {
        transport.set_describe_override(Some((
            status,
            r#"{"errorCode":"InvalidInstanceID.NotFound"}"#.to_owned(),
        )));
        let conf = driver.confirm_terminated(&id).unwrap();
        assert!(conf.confirmed_terminated);
        assert_eq!(conf.state, InstanceState::Terminated);
        assert_eq!(conf.reason.as_deref(), Some("InvalidInstanceID.NotFound"));
    }
}

#[test]
fn b4_rfc3339_malformed_utf8_and_m1_json_edge_cases_never_panic() {
    // Exact B4 trigger plus multi-byte UTF-8 across every field boundary.
    let bad_timestamps = [
        "2026-11-29T03:05:0\u{00e9}Z",
        "20\u{00e9}6-11-29T03:05:00Z",
        "2026-1\u{00e9}-29T03:05:00Z",
        "2026-11-2\u{00e9}T03:05:00Z",
        "2026-11-29T0\u{00e9}:05:00Z",
        "2026-11-29T03:0\u{00e9}:00Z",
        "2026-11-29T03:05:00+0\u{00e9}:00",
        "2026-11-29T03:05:00+00:0\u{00e9}",
    ];
    for ts in bad_timestamps {
        assert!(
            parse_rfc3339_unix_ms(ts).is_err(),
            "malformed UTF-8 timestamp `{ts}` must return Err without panicking"
        );
    }

    // M1: Reject leading `+` in `\u` escape, reject `1e30` in `as_u64()`, and parse large UTF-8 string fast.
    assert!(parse_json(r#"{"x":"\u+041"}"#).is_err());
    assert_eq!(parse_json("1e30").unwrap().as_u64(), None);
    let big_utf8 = format!("\"{}\"", "é".repeat(32_768));
    let parsed = parse_json(&big_utf8).unwrap();
    assert_eq!(parsed.as_str().unwrap().chars().count(), 32_768);
}

fn run_one_shot_raw_http_server(
    raw_response: Vec<u8>,
    trickle_delay: Option<Duration>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            if let Some(delay) = trickle_delay {
                for b in raw_response {
                    if stream.write_all(&[b]).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    thread::sleep(delay);
                }
            } else {
                let _ = stream.write_all(&raw_response);
                let _ = stream.flush();
            }
        }
    });
    (addr, handle)
}

#[test]
fn b5_http_transport_framing_injection_204_chunked_and_slowloris_deadline() {
    let transport = HttpAwsTransport::new(Duration::from_secs(1), Duration::from_secs(1))
        .with_total_timeout(Duration::from_millis(250));

    // 1. Request-line CRLF/space injection and invalid header names/values rejected pre-connect.
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/foo HTTP/1.1\r\nX-Evil: 1".to_owned(),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/ok".to_owned(),
                headers: vec![("Bad:Name".to_owned(), "val".to_owned())],
                body: vec![],
            })
            .is_err()
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: "http://127.0.0.1:1/ok".to_owned(),
                headers: vec![("".to_owned(), "val".to_owned())],
                body: vec![],
            })
            .is_err()
    );

    // 2. HTTP 204 No Content returns immediately with empty body even if server holds socket open!
    let listener_204 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_204 = listener_204.local_addr().unwrap().to_string();
    let hold_open = Arc::new(AtomicBool::new(true));
    let hold_open_clone = Arc::clone(&hold_open);
    let h_204 = thread::spawn(move || {
        if let Ok((mut s, _)) = listener_204.accept() {
            let mut req = [0u8; 512];
            let _ = s.read(&mut req);
            let _ = s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            let _ = s.flush();
            while hold_open_clone.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let resp_204 = transport
        .send(&HttpRequest {
            method: HttpMethod::Get,
            url: format!("http://{addr_204}/events"),
            headers: vec![],
            body: vec![],
        })
        .unwrap();
    hold_open.store(false, Ordering::SeqCst);
    h_204.join().unwrap();
    assert_eq!(resp_204.status, 204);
    assert!(resp_204.body.is_empty());

    // 3. Invalid HTTP version rejected.
    let (addr_ver, h_ver) = run_one_shot_raw_http_server(b"GARBAGE 200 OK\r\n\r\n".to_vec(), None);
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_ver}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_ver.join().unwrap();

    // 4. Conflicting duplicate Content-Length rejected.
    let (addr_cl, h_cl) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhi".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_cl}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_cl.join().unwrap();

    // 5. Chunked leading `+` size rejected.
    let (addr_plus, h_plus) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n+4\r\nTEST\r\n0\r\n\r\n".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_plus}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_plus.join().unwrap();

    // 6. Chunk missing exact `\r\n` terminator rejected.
    let (addr_nocrlf, h_nocrlf) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nTESTXX0\r\n\r\n".to_vec(),
        None,
    );
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_nocrlf}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_nocrlf.join().unwrap();

    // 7. Oversized line (> 8 KiB) rejected cleanly without OOM.
    let huge_line = format!("HTTP/1.1 200 OK\r\nX-Huge: {}\r\n\r\n", "A".repeat(10_000));
    let (addr_big, h_big) = run_one_shot_raw_http_server(huge_line.into_bytes(), None);
    assert!(
        transport
            .send(&HttpRequest {
                method: HttpMethod::Get,
                url: format!("http://{addr_big}/"),
                headers: vec![],
                body: vec![],
            })
            .is_err()
    );
    h_big.join().unwrap();

    // 8. Slowloris trickling 1 byte every 40ms aborted by overall total_timeout (250ms).
    let (addr_slow, h_slow) = run_one_shot_raw_http_server(
        b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n01234567890123456789".to_vec(),
        Some(Duration::from_millis(40)),
    );
    let slow_res = transport.send(&HttpRequest {
        method: HttpMethod::Get,
        url: format!("http://{addr_slow}/"),
        headers: vec![],
        body: vec![],
    });
    assert!(slow_res.is_err());
    h_slow.join().unwrap();

    // 9. M8: Short IMDSv2 TTL (2s) caches token cleanly without thrashing on every call.
    let mock_t = MockAwsTransport::default();
    let clock = Arc::new(AtomicU64::new(10_000));
    let clock_c = Arc::clone(&clock);
    let mut cfg = AwsDriverConfig::new("us-east-1", "us-east-1a", "vpc-1", "http://ec2.mock");
    cfg.imds_endpoint = Some("http://169.254.169.254".to_owned());
    cfg.imds_token_ttl_secs = 2; // 2000ms TTL -> proportional margin 1000ms -> caches for 1000ms!
    let drv = AwsDriver::with_clock(
        cfg,
        mock_t.clone(),
        Arc::new(move || clock_c.load(Ordering::Relaxed)),
    );
    let _ = drv.poll_imds_spot_action().unwrap();
    clock.store(10_500, Ordering::Relaxed);
    let _ = drv.poll_imds_spot_action().unwrap();
    assert_eq!(
        mock_t.imds_token_calls(),
        1,
        "2s TTL must cache within first 1s"
    );
    clock.store(11_100, Ordering::Relaxed);
    let _ = drv.poll_imds_spot_action().unwrap();
    assert_eq!(
        mock_t.imds_token_calls(),
        2,
        "token refreshes after proportional margin"
    );

    // M8: Reject IMDSv2 token containing CRLF / control bytes.
    mock_t.state.lock().unwrap().imds_token = "bad\r\ntoken".to_owned();
    clock.store(20_000, Ordering::Relaxed);
    assert!(drv.poll_imds_spot_action().is_err());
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
