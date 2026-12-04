use super::*;
use std::sync::Mutex;

use rvisor_protocol::HostArch;

use crate::cloud::{CloudEvent, InstanceState, TerminationConfirmation};
use crate::policy::{TargetBandConfig, TargetBandScalePolicy};
use crate::signals::{CapacityPool, ShapeClassSpec};

struct SpyCloudDriver {
    launches: Mutex<Vec<(ShapeClassId, u32)>>,
    terminations: Mutex<Vec<CloudInstanceId>>,
}

impl SpyCloudDriver {
    fn new() -> Self {
        Self {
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

impl CloudDriver for SpyCloudDriver {
    fn name(&self) -> &str {
        "spy-shadow"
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
            .map(|idx| CloudInstance {
                instance_id: CloudInstanceId::new(format!("i-spy-{}-{idx}", spec.id)),
                shape_class: spec.id,
                pool: spec.pool,
                locality: loc.clone(),
                state: InstanceState::Pending,
                launched_at_ms: 1_000,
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
        Ok(Vec::new())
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

fn sample_spec(id: ShapeClassId, min: u32, max: u32) -> ShapeClassSpec {
    ShapeClassSpec {
        id,
        name: format!("class-{id}"),
        arch: HostArch::X86_64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::Spot,
        worker_cpu_millis: 4_000,
        worker_memory_mib: 8_192,
        default_notice_ms: 120_000,
        instance_type: "c7i.xlarge".to_owned(),
        min_workers: min,
        max_workers: max,
    }
}

#[test]
fn identical_policies_achieve_full_parity_and_zero_divergence() {
    let mut runner = ShadowPolicyRunner::new(Box::new(TargetBandScalePolicy::default()))
        .with_candidate("parity-copy", Box::new(TargetBandScalePolicy::default()))
        .with_hourly_cost(1, 0.50);

    let mut sig = ClassSignals::empty(1);
    sig.active_workers = 2;
    sig.queue_depth = 8;
    let mut fleet = FleetSignals::new(10_000);
    fleet.insert_class(sample_spec(1, 1, 10), sig);

    let report = runner.evaluate_tick(&fleet);
    assert_eq!(report.candidate_diffs.len(), 1);
    let diff = &report.candidate_diffs[0];
    assert!(diff.actions_identical);
    assert_eq!(diff.scale_up_agreements, 1);
    assert_eq!(diff.scale_up_divergences, 0);
    assert_eq!(diff.pending_slo_divergence, 0);
    assert_eq!(diff.estimated_hourly_cost_delta_usd, 0.0);

    let summary = runner.summary("parity-copy").expect("summary");
    assert_eq!(summary.ticks_observed, 1);
    assert_eq!(summary.exact_agreement_ticks, 1);
    assert_eq!(summary.divergence_ticks, 0);
    assert!(summary.recent_divergences.is_empty());
    assert_eq!(summary.agreement_ratio(), 1.0);
}

#[test]
fn candidate_divergence_records_cost_slo_ring_buffer_and_never_touches_cloud_driver() {
    let prod = TargetBandScalePolicy::default();
    let aggressive = TargetBandScalePolicy::new(TargetBandConfig {
        target_util_low: 0.25,
        target_util_ideal: 0.40,
        target_util_high: 0.60,
        queue_jobs_per_worker: 2,
        ..TargetBandConfig::default()
    })
    .expect("valid config");

    let mut runner = ShadowPolicyRunner::new(Box::new(prod))
        .with_candidate("aggressive-v2", Box::new(aggressive))
        .with_hourly_cost(1, 1.25)
        .with_max_divergence_events(2);

    let spy = SpyCloudDriver::new();

    // Tick 1: moderate utilization (0.65) -> production holds steady (0 launches),
    // aggressive candidate wants to scale up. CloudDriver MUST see 0 launches!
    let mut sig1 = ClassSignals::empty(1);
    sig1.active_workers = 4;
    sig1.cpu_utilization = 0.65;
    let mut fleet1 = FleetSignals::new(10_000);
    fleet1.insert_class(sample_spec(1, 1, 20), sig1);

    let applied1 = runner
        .evaluate_and_apply_production(&fleet1, &spy, &BTreeMap::new(), &BTreeMap::new())
        .expect("apply tick 1");
    assert!(applied1.launched.is_empty());
    assert!(spy.launches().is_empty());
    assert!(spy.terminations().is_empty());

    let diff1 = &applied1.tick.candidate_diffs[0];
    assert!(!diff1.actions_identical);
    assert_eq!(diff1.scale_up_divergences, 1);
    let delta1 = *diff1
        .per_class_net_delta
        .get(&1)
        .expect("delta for class 1");
    assert!(delta1 > 0);
    assert!((diff1.estimated_hourly_cost_delta_usd - (delta1 as f64) * 1.25).abs() < 1e-9);

    // Tick 2 & Tick 3: pending queue backlog (8 jobs) -> prod launches +2, aggressive launches +4.
    // Ring buffer cap = 2, so after 3 divergent ticks only the 2 most recent remain.
    for tick_ts in [20_000u64, 30_000u64] {
        let mut sig = ClassSignals::empty(1);
        sig.active_workers = 2;
        sig.queue_depth = 8;
        let mut fleet = FleetSignals::new(tick_ts);
        fleet.insert_class(sample_spec(1, 1, 20), sig);
        let applied = runner
            .evaluate_and_apply_production(&fleet, &spy, &BTreeMap::new(), &BTreeMap::new())
            .expect("apply");
        // Production launched 2 (8 / 4), NOT candidate's 4 (8 / 2).
        assert_eq!(applied.launched.len(), 2);
    }

    // Verify CloudDriver ONLY received production's two +2 launches.
    assert_eq!(spy.launches(), vec![(1, 2), (1, 2)]);
    assert!(spy.terminations().is_empty());

    let summary = runner.summary("aggressive-v2").expect("summary");
    assert_eq!(summary.ticks_observed, 3);
    assert_eq!(summary.divergence_ticks, 3);
    assert_eq!(summary.max_pending_slo_divergence, 2);
    assert_eq!(summary.recent_divergences.len(), 2);
    assert_eq!(summary.recent_divergences[0].tick_index, 2);
    assert_eq!(summary.recent_divergences[1].tick_index, 3);

    let md = runner.render_markdown_report();
    assert!(md.contains("# Autoscaler Shadow Policy Report"));
    assert!(md.contains("`builtin-target-band`"));
    assert!(md.contains("`aggressive-v2`"));
    assert!(md.contains("Shape class `1`"));
}
