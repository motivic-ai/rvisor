//! Live shadow mode for autoscaler policy promotion (architecture issue #687, Section 7).
//!
//! Runs a **production** [`ScalePolicy`] alongside one or more **candidate** [`ScalePolicy`]
//! instances on identical [`FleetSignals`] ticks while structurally guaranteeing that candidates
//! can NEVER invoke [`CloudDriver::launch_instances`] or [`CloudDriver::terminate_instances`].
//!
//! Tracks per-tick [`ShadowTickDiff`]s, aggregated [`ShadowSummary`] metrics (ticks observed,
//! per-shape-class net instance delta, estimated hourly cost delta, scale-up/scale-down
//! agreement vs divergence counts, max pending-SLO divergence), a bounded ring buffer of
//! [`ShadowDivergenceEvent`]s, and renders a Markdown promotion report via
//! [`ShadowPolicyRunner::render_markdown_report`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use rvisor_protocol::ShapeClassId;

use crate::cloud::{CloudDriver, CloudInstance, CloudInstanceId};
use crate::error::AutoscalerError;
use crate::policy::{ScaleAction, ScaleDecision, ScalePolicy};
use crate::signals::{ClassSignals, FleetSignals, Locality};

/// Default bounded capacity of the per-candidate [`ShadowDivergenceEvent`] ring buffer.
pub const DEFAULT_MAX_DIVERGENCE_EVENTS: usize = 256;

/// Per-tick comparison between the production policy and one shadow candidate policy.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowTickDiff {
    pub tick_index: u64,
    pub timestamp_ms: u64,
    pub candidate_name: String,
    pub actions_identical: bool,
    pub production_actions: Vec<ScaleAction>,
    pub candidate_actions: Vec<ScaleAction>,
    /// Per-shape-class net instance delta (`candidate_net - production_net`).
    /// Positive means candidate wanted more capacity than production; negative means less.
    pub per_class_net_delta: BTreeMap<ShapeClassId, i64>,
    /// Estimated hourly cost delta in USD (`sum(per_class_net_delta[c] * hourly_cost[c])`).
    pub estimated_hourly_cost_delta_usd: f64,
    /// Number of shape classes on this tick where scale-up decisions agreed exactly.
    pub scale_up_agreements: u64,
    /// Number of shape classes on this tick where scale-up decisions diverged.
    pub scale_up_divergences: u64,
    /// Number of shape classes on this tick where scale-down decisions agreed exactly.
    pub scale_down_agreements: u64,
    /// Number of shape classes on this tick where scale-down decisions diverged.
    pub scale_down_divergences: u64,
    /// Maximum worker-count divergence across classes currently experiencing pending queue
    /// backlog or admission refusals (SLO-sensitive classes).
    pub pending_slo_divergence: u64,
}

/// Bounded ring-buffer record capturing a single tick where a candidate diverged from production.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowDivergenceEvent {
    pub tick_index: u64,
    pub timestamp_ms: u64,
    pub candidate_name: String,
    pub per_class_net_delta: BTreeMap<ShapeClassId, i64>,
    pub estimated_hourly_cost_delta_usd: f64,
    pub pending_slo_divergence: u64,
    pub production_actions: Vec<ScaleAction>,
    pub candidate_actions: Vec<ScaleAction>,
}

/// Aggregated shadow evaluation summary for one candidate policy.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowSummary {
    pub candidate_name: String,
    pub ticks_observed: u64,
    pub exact_agreement_ticks: u64,
    pub divergence_ticks: u64,
    pub scale_up_agreements: u64,
    pub scale_up_divergences: u64,
    pub scale_down_agreements: u64,
    pub scale_down_divergences: u64,
    /// Cumulative per-shape-class net instance delta (`candidate - production`) across all ticks.
    pub cumulative_net_instance_delta_by_class: BTreeMap<ShapeClassId, i64>,
    /// Cumulative sum of per-tick estimated hourly cost deltas (USD).
    pub cumulative_hourly_cost_delta_usd: f64,
    /// Mean per-tick estimated hourly cost delta (USD).
    pub mean_hourly_cost_delta_usd: f64,
    /// Worst-case worker-count divergence observed on any SLO-sensitive (queued/refusing) class.
    pub max_pending_slo_divergence: u64,
    /// Bounded ring buffer of the most recent divergence events.
    pub recent_divergences: VecDeque<ShadowDivergenceEvent>,
}

impl ShadowSummary {
    fn new(candidate_name: String, max_divergence_events: usize) -> Self {
        Self {
            candidate_name,
            ticks_observed: 0,
            exact_agreement_ticks: 0,
            divergence_ticks: 0,
            scale_up_agreements: 0,
            scale_up_divergences: 0,
            scale_down_agreements: 0,
            scale_down_divergences: 0,
            cumulative_net_instance_delta_by_class: BTreeMap::new(),
            cumulative_hourly_cost_delta_usd: 0.0,
            mean_hourly_cost_delta_usd: 0.0,
            max_pending_slo_divergence: 0,
            recent_divergences: VecDeque::with_capacity(max_divergence_events.min(256)),
        }
    }

    /// Fraction of ticks where candidate actions matched production exactly, in `[0.0, 1.0]`.
    pub fn agreement_ratio(&self) -> f64 {
        if self.ticks_observed == 0 {
            1.0
        } else {
            (self.exact_agreement_ticks as f64) / (self.ticks_observed as f64)
        }
    }

    /// Total cumulative net instance delta summed across all shape classes.
    pub fn total_net_instance_delta(&self) -> i64 {
        self.cumulative_net_instance_delta_by_class
            .values()
            .copied()
            .fold(0i64, i64::saturating_add)
    }

    fn record_diff(&mut self, diff: &ShadowTickDiff, max_divergence_events: usize) {
        self.ticks_observed = self.ticks_observed.saturating_add(1);
        if diff.actions_identical {
            self.exact_agreement_ticks = self.exact_agreement_ticks.saturating_add(1);
        } else {
            self.divergence_ticks = self.divergence_ticks.saturating_add(1);
            if max_divergence_events > 0 {
                while self.recent_divergences.len() >= max_divergence_events {
                    self.recent_divergences.pop_front();
                }
                self.recent_divergences.push_back(ShadowDivergenceEvent {
                    tick_index: diff.tick_index,
                    timestamp_ms: diff.timestamp_ms,
                    candidate_name: diff.candidate_name.clone(),
                    per_class_net_delta: diff.per_class_net_delta.clone(),
                    estimated_hourly_cost_delta_usd: diff.estimated_hourly_cost_delta_usd,
                    pending_slo_divergence: diff.pending_slo_divergence,
                    production_actions: diff.production_actions.clone(),
                    candidate_actions: diff.candidate_actions.clone(),
                });
            }
        }

        self.scale_up_agreements = self
            .scale_up_agreements
            .saturating_add(diff.scale_up_agreements);
        self.scale_up_divergences = self
            .scale_up_divergences
            .saturating_add(diff.scale_up_divergences);
        self.scale_down_agreements = self
            .scale_down_agreements
            .saturating_add(diff.scale_down_agreements);
        self.scale_down_divergences = self
            .scale_down_divergences
            .saturating_add(diff.scale_down_divergences);

        for (&class_id, &delta) in &diff.per_class_net_delta {
            if delta != 0 {
                let entry = self
                    .cumulative_net_instance_delta_by_class
                    .entry(class_id)
                    .or_insert(0);
                *entry = entry.saturating_add(delta);
            }
        }

        self.cumulative_hourly_cost_delta_usd += diff.estimated_hourly_cost_delta_usd;
        self.mean_hourly_cost_delta_usd =
            self.cumulative_hourly_cost_delta_usd / (self.ticks_observed as f64);
        self.max_pending_slo_divergence = self
            .max_pending_slo_divergence
            .max(diff.pending_slo_divergence);
    }
}

/// Output of one pure [`ShadowPolicyRunner::evaluate_tick`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowTickReport {
    pub tick_index: u64,
    pub production_decision: ScaleDecision,
    pub candidate_diffs: Vec<ShadowTickDiff>,
}

/// Output of [`ShadowPolicyRunner::evaluate_and_apply_production`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowAppliedTick {
    pub tick: ShadowTickReport,
    pub launched: Vec<CloudInstance>,
    pub terminated: Vec<CloudInstanceId>,
}

struct CandidateSlot {
    label: String,
    policy: Box<dyn ScalePolicy>,
    summary: ShadowSummary,
}

/// Live shadow policy runner evaluating a production [`ScalePolicy`] alongside one or more
/// candidate [`ScalePolicy`] instances on identical [`FleetSignals`] ticks.
///
/// Candidates are evaluated purely in memory; even when using
/// [`Self::evaluate_and_apply_production`], only `production_decision.actions` are ever
/// dispatched to the [`CloudDriver`].
pub struct ShadowPolicyRunner {
    production: Box<dyn ScalePolicy>,
    candidates: Vec<CandidateSlot>,
    hourly_cost_by_class: BTreeMap<ShapeClassId, f64>,
    max_divergence_events: usize,
    ticks_observed: u64,
}

impl ShadowPolicyRunner {
    /// Construct a runner with the active `production` policy and zero candidates.
    pub fn new(production: Box<dyn ScalePolicy>) -> Self {
        Self {
            production,
            candidates: Vec::new(),
            hourly_cost_by_class: BTreeMap::new(),
            max_divergence_events: DEFAULT_MAX_DIVERGENCE_EVENTS,
            ticks_observed: 0,
        }
    }

    /// Configure the bounded ring buffer capacity for stored [`ShadowDivergenceEvent`]s per
    /// candidate.
    pub fn with_max_divergence_events(mut self, max_events: usize) -> Self {
        self.max_divergence_events = max_events;
        for slot in &mut self.candidates {
            while slot.summary.recent_divergences.len() > max_events {
                slot.summary.recent_divergences.pop_front();
            }
        }
        self
    }

    /// Set the estimated hourly instance cost (USD/hr) for `shape_class`.
    pub fn with_hourly_cost(mut self, shape_class: ShapeClassId, usd_per_hour: f64) -> Self {
        if usd_per_hour.is_finite() && usd_per_hour >= 0.0 {
            self.hourly_cost_by_class.insert(shape_class, usd_per_hour);
        }
        self
    }

    /// Set multiple shape-class hourly costs (USD/hr) at once.
    pub fn with_hourly_costs(
        mut self,
        costs: impl IntoIterator<Item = (ShapeClassId, f64)>,
    ) -> Self {
        for (class_id, cost) in costs {
            if cost.is_finite() && cost >= 0.0 {
                self.hourly_cost_by_class.insert(class_id, cost);
            }
        }
        self
    }

    /// Attach a shadow candidate policy with a human-readable `label`.
    pub fn add_candidate(&mut self, label: impl Into<String>, policy: Box<dyn ScalePolicy>) {
        let label = label.into();
        let summary = ShadowSummary::new(label.clone(), self.max_divergence_events);
        self.candidates.push(CandidateSlot {
            label,
            policy,
            summary,
        });
    }

    /// Builder-style variant of [`Self::add_candidate`].
    pub fn with_candidate(
        mut self,
        label: impl Into<String>,
        policy: Box<dyn ScalePolicy>,
    ) -> Self {
        self.add_candidate(label, policy);
        self
    }

    pub fn production_policy_name(&self) -> &str {
        self.production.name()
    }

    pub fn ticks_observed(&self) -> u64 {
        self.ticks_observed
    }

    pub fn candidate_count(&self) -> usize {
        self.candidates.len()
    }

    /// Return aggregated summaries for all attached shadow candidates in registration order.
    pub fn summaries(&self) -> Vec<&ShadowSummary> {
        self.candidates.iter().map(|c| &c.summary).collect()
    }

    /// Look up the aggregated [`ShadowSummary`] for a candidate by its registered `label`.
    pub fn summary(&self, label: &str) -> Option<&ShadowSummary> {
        self.candidates
            .iter()
            .find(|c| c.label == label)
            .map(|c| &c.summary)
    }

    /// Evaluate `signals` through the production policy and all candidate policies with zero
    /// cloud side effects, updating all aggregated summaries and bounded divergence buffers.
    pub fn evaluate_tick(&mut self, signals: &FleetSignals) -> ShadowTickReport {
        self.ticks_observed = self.ticks_observed.saturating_add(1);
        let tick_index = self.ticks_observed;
        let production_decision = self.production.scale(signals);
        let prod_net_by_class = net_deltas_by_class(&production_decision.actions);

        let mut candidate_diffs = Vec::with_capacity(self.candidates.len());
        for slot in &mut self.candidates {
            let candidate_decision = slot.policy.scale(signals);
            let diff = compute_tick_diff(
                tick_index,
                signals,
                &slot.label,
                &production_decision,
                &prod_net_by_class,
                &candidate_decision,
                &self.hourly_cost_by_class,
            );
            slot.summary.record_diff(&diff, self.max_divergence_events);
            candidate_diffs.push(diff);
        }

        ShadowTickReport {
            tick_index,
            production_decision,
            candidate_diffs,
        }
    }

    /// Evaluate `signals` across production and all candidates, then execute **ONLY** the
    /// production policy's [`ScaleAction`]s against `driver`.
    ///
    /// Candidate decisions are strictly observational and never reach `driver`.
    pub fn evaluate_and_apply_production(
        &mut self,
        signals: &FleetSignals,
        driver: &dyn CloudDriver,
        locality_hints: &BTreeMap<ShapeClassId, Locality>,
        termination_candidates: &BTreeMap<ShapeClassId, Vec<CloudInstanceId>>,
    ) -> Result<ShadowAppliedTick, AutoscalerError> {
        let tick = self.evaluate_tick(signals);
        let mut launched = Vec::new();
        let mut terminated = Vec::new();

        for action in &tick.production_decision.actions {
            match action {
                ScaleAction::Launch {
                    shape_class, count, ..
                } => {
                    let Some(spec) = signals.specs.get(shape_class) else {
                        continue;
                    };
                    let hint = locality_hints.get(shape_class);
                    let instances = driver.launch_instances(spec, *count, hint)?;
                    launched.extend(instances);
                }
                ScaleAction::Terminate {
                    shape_class, count, ..
                } => {
                    let mut ids: Vec<CloudInstanceId> = termination_candidates
                        .get(shape_class)
                        .cloned()
                        .unwrap_or_else(|| {
                            driver
                                .list_instances()
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|i| i.shape_class == *shape_class)
                                .map(|i| i.instance_id)
                                .collect()
                        });
                    ids.truncate(*count as usize);
                    if !ids.is_empty() {
                        let done = driver.terminate_instances(&ids)?;
                        terminated.extend(done);
                    }
                }
            }
        }

        Ok(ShadowAppliedTick {
            tick,
            launched,
            terminated,
        })
    }

    /// Render a Markdown promotion-readiness report summarizing all shadow candidates against
    /// the production policy.
    pub fn render_markdown_report(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# Autoscaler Shadow Policy Report");
        let _ = writeln!(out);
        let _ = writeln!(out, "- **Production policy:** `{}`", self.production.name());
        let _ = writeln!(out, "- **Ticks observed:** {}", self.ticks_observed);
        let _ = writeln!(out, "- **Candidates evaluated:** {}", self.candidates.len());
        let _ = writeln!(out);

        if self.candidates.is_empty() {
            let _ = writeln!(out, "_No shadow candidates registered._");
            return out;
        }

        let _ = writeln!(out, "## Candidate Summary");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Candidate | Ticks | Agreement | Scale-Up (Agree/Div) | Scale-Down (Agree/Div) | Net Instance Delta | Mean Cost Delta ($/hr) | Max Pending-SLO Div |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );

        for slot in &self.candidates {
            let s = &slot.summary;
            let agree_pct = s.agreement_ratio() * 100.0;
            let _ = writeln!(
                out,
                "| `{}` | {} | {:.1}% | {}/{} | {}/{} | {:+} | {:+.2} | {} |",
                s.candidate_name,
                s.ticks_observed,
                agree_pct,
                s.scale_up_agreements,
                s.scale_up_divergences,
                s.scale_down_agreements,
                s.scale_down_divergences,
                s.total_net_instance_delta(),
                s.mean_hourly_cost_delta_usd,
                s.max_pending_slo_divergence,
            );
        }

        let _ = writeln!(out);
        let _ = writeln!(out, "## Per-Shape-Class Net Instance Delta");
        let _ = writeln!(out);
        for slot in &self.candidates {
            let s = &slot.summary;
            let _ = writeln!(out, "### Candidate `{}`", s.candidate_name);
            if s.cumulative_net_instance_delta_by_class.is_empty() {
                let _ = writeln!(out, "- No net instance divergence across any shape class.");
            } else {
                for (&class_id, &delta) in &s.cumulative_net_instance_delta_by_class {
                    let _ = writeln!(out, "- Shape class `{class_id}`: {:+} instances", delta);
                }
            }
            if !s.recent_divergences.is_empty() {
                let _ = writeln!(
                    out,
                    "- Recent divergence events buffered: {} (latest tick #{}, timestamp {}ms, pending-SLO div={})",
                    s.recent_divergences.len(),
                    s.recent_divergences.back().map_or(0, |e| e.tick_index),
                    s.recent_divergences.back().map_or(0, |e| e.timestamp_ms),
                    s.recent_divergences
                        .back()
                        .map_or(0, |e| e.pending_slo_divergence),
                );
            }
            let _ = writeln!(out);
        }

        out
    }
}

fn net_deltas_by_class(actions: &[ScaleAction]) -> BTreeMap<ShapeClassId, i64> {
    let mut map = BTreeMap::new();
    for action in actions {
        let entry = map.entry(action.shape_class()).or_insert(0i64);
        match action {
            ScaleAction::Launch { count, .. } => {
                *entry = entry.saturating_add(i64::from(*count));
            }
            ScaleAction::Terminate { count, .. } => {
                *entry = entry.saturating_sub(i64::from(*count));
            }
        }
    }
    map
}

fn compute_tick_diff(
    tick_index: u64,
    signals: &FleetSignals,
    candidate_name: &str,
    production_decision: &ScaleDecision,
    prod_net_by_class: &BTreeMap<ShapeClassId, i64>,
    candidate_decision: &ScaleDecision,
    hourly_cost_by_class: &BTreeMap<ShapeClassId, f64>,
) -> ShadowTickDiff {
    let cand_net_by_class = net_deltas_by_class(&candidate_decision.actions);
    let actions_identical = production_decision.actions == candidate_decision.actions;

    let mut all_classes: BTreeSet<ShapeClassId> = signals.specs.keys().copied().collect();
    all_classes.extend(prod_net_by_class.keys().copied());
    all_classes.extend(cand_net_by_class.keys().copied());

    let mut per_class_net_delta = BTreeMap::new();
    let mut estimated_hourly_cost_delta_usd = 0.0f64;
    let mut scale_up_agreements = 0u64;
    let mut scale_up_divergences = 0u64;
    let mut scale_down_agreements = 0u64;
    let mut scale_down_divergences = 0u64;
    let mut pending_slo_divergence = 0u64;

    for class_id in all_classes {
        let prod_net = prod_net_by_class.get(&class_id).copied().unwrap_or(0);
        let cand_net = cand_net_by_class.get(&class_id).copied().unwrap_or(0);
        let delta = cand_net.saturating_sub(prod_net);
        if delta != 0 {
            per_class_net_delta.insert(class_id, delta);
            let unit_cost = hourly_cost_by_class.get(&class_id).copied().unwrap_or(0.0);
            estimated_hourly_cost_delta_usd += (delta as f64) * unit_cost;
        }

        if prod_net > 0 || cand_net > 0 {
            if prod_net == cand_net {
                scale_up_agreements = scale_up_agreements.saturating_add(1);
            } else {
                scale_up_divergences = scale_up_divergences.saturating_add(1);
            }
        }
        if prod_net < 0 || cand_net < 0 {
            if prod_net == cand_net {
                scale_down_agreements = scale_down_agreements.saturating_add(1);
            } else {
                scale_down_divergences = scale_down_divergences.saturating_add(1);
            }
        }

        let empty = ClassSignals::empty(class_id);
        let sig = signals.classes.get(&class_id).unwrap_or(&empty);
        let slo_sensitive =
            sig.queue_depth > 0 || sig.refusal_count > 0 || sig.refusal_rate_per_sec > 0.0;
        if slo_sensitive {
            pending_slo_divergence = pending_slo_divergence.max(prod_net.abs_diff(cand_net));
        }
    }

    ShadowTickDiff {
        tick_index,
        timestamp_ms: signals.timestamp_ms,
        candidate_name: candidate_name.to_owned(),
        actions_identical,
        production_actions: production_decision.actions.clone(),
        candidate_actions: candidate_decision.actions.clone(),
        per_class_net_delta,
        estimated_hourly_cost_delta_usd,
        scale_up_agreements,
        scale_up_divergences,
        scale_down_agreements,
        scale_down_divergences,
        pending_slo_divergence,
    }
}

#[cfg(test)]
mod tests {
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
}
