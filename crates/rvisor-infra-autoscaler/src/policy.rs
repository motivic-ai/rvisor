//! Pure-function autoscaler policy interface, built-in target-band policy, and Wasm plugin adapter seam.
//!
//! Matches `contracts.md` section 7: `scale(signals) -> actions, trace` is a pure deterministic
//! function of [`FleetSignals`], enabling live swap, shadow evaluation, replay, and Wasm embedding
//! by C4 without changing autoscaler core.

use std::collections::BTreeMap;

use rvisor_protocol::{HostArch, ShapeClassId};

use crate::error::AutoscalerError;
use crate::signals::{CapacityPool, ClassSignals, FleetSignals, GpuClassSpec, ShapeClassSpec};

/// Current binary ABI version for [`ScalePluginRuntime`] (C4 Wasm plugin seam).
pub const SCALE_PLUGIN_ABI_VERSION: u32 = 1;

/// Magic header for binary-encoded [`FleetSignals`] / [`ScaleDecision`] plugin frames.
const PLUGIN_CODEC_MAGIC: [u8; 4] = *b"RVAS";

/// Hard upper bound on plugin binary frame size (4 MiB) guarding decoders against hostile plugins.
pub const MAX_PLUGIN_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Hard upper bound on shape classes per encoded plugin frame.
pub const MAX_PLUGIN_CLASSES: usize = 4_096;

/// Hard upper bound on actions per plugin [`ScaleDecision`].
pub const MAX_PLUGIN_ACTIONS: usize = 4_096;

/// Hard upper bound on trace entries per plugin [`ScaleDecision`].
pub const MAX_PLUGIN_TRACE_ENTRIES: usize = 4_096;

/// Hard upper bound on individual string length inside plugin frames (4 KiB).
pub const MAX_PLUGIN_STRING_LEN: usize = 4_096;

/// Reason explaining why a [`ScaleAction`] was emitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleReason {
    QueueBacklog,
    HighRefusalRate,
    HighUtilization,
    MinWorkersFloor,
    MaxWorkersCap,
    LowUtilization,
    SpotReplacement,
    PluginCustom(String),
}

/// Concrete fleet scaling action targeting one specific [`ShapeClassId`] and [`CapacityPool`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleAction {
    Launch {
        shape_class: ShapeClassId,
        count: u32,
        pool: CapacityPool,
        reason: ScaleReason,
    },
    Terminate {
        shape_class: ShapeClassId,
        count: u32,
        pool: CapacityPool,
        reason: ScaleReason,
    },
}

impl ScaleAction {
    pub fn shape_class(&self) -> ShapeClassId {
        match self {
            Self::Launch { shape_class, .. } | Self::Terminate { shape_class, .. } => *shape_class,
        }
    }

    pub fn pool(&self) -> CapacityPool {
        match self {
            Self::Launch { pool, .. } | Self::Terminate { pool, .. } => *pool,
        }
    }

    pub fn count(&self) -> u32 {
        match self {
            Self::Launch { count, .. } | Self::Terminate { count, .. } => *count,
        }
    }
}

/// Per-shape-class diagnostic trace emitted alongside [`ScaleDecision`].
#[derive(Clone, Debug, PartialEq)]
pub struct ClassTraceEntry {
    pub shape_class: ShapeClassId,
    pub effective_workers: u32,
    pub desired_workers: u32,
    pub delta: i32,
    pub max_utilization: f64,
    pub queue_depth: u32,
    pub refusal_rate_per_sec: f64,
    pub suppressed_by_cooldown: bool,
    pub suppressed_by_hysteresis: bool,
    pub reason: String,
}

/// Deterministic trace explaining every shape-class decision in a [`ScaleDecision`].
#[derive(Clone, Debug, PartialEq)]
pub struct ScaleTrace {
    pub policy_name: String,
    pub policy_version: u32,
    pub timestamp_ms: u64,
    pub entries: Vec<ClassTraceEntry>,
}

/// Result returned by [`ScalePolicy::scale`].
#[derive(Clone, Debug, PartialEq)]
pub struct ScaleDecision {
    pub actions: Vec<ScaleAction>,
    pub trace: ScaleTrace,
}

/// Pure-function autoscaling policy trait.
pub trait ScalePolicy: Send + Sync {
    /// Human-readable policy name included in [`ScaleTrace`].
    fn name(&self) -> &str;

    /// Policy schema/revision identifier.
    fn version(&self) -> u32 {
        1
    }

    /// Low-utilization threshold used by host-side hysteresis tracking (default `0.30`).
    fn low_utilization_threshold(&self) -> f64 {
        0.30
    }

    /// Evaluate `signals` and return scaling actions plus a full decision trace.
    fn scale(&self, signals: &FleetSignals) -> ScaleDecision;
}

/// Tuning parameters for [`TargetBandScalePolicy`].
#[derive(Clone, Debug, PartialEq)]
pub struct TargetBandConfig {
    /// Utilization below this floor (with zero queue and zero refusals) becomes eligible for scale-down.
    pub target_util_low: f64,
    /// Utilization above this ceiling triggers scale-up toward `target_util_ideal`.
    pub target_util_high: f64,
    /// Target steady-state utilization when scaling up or down.
    pub target_util_ideal: f64,
    /// Refusal rate (refusals/sec) triggering refusal-driven fast scale-up (must be finite and `> 0.0`).
    pub refusal_rate_threshold: f64,
    /// Refusal count in the current window triggering refusal-driven fast scale-up (must be `>= 1`).
    pub refusal_count_threshold: u64,
    /// Fallback queued jobs per worker when `pending_cpu_millis` / `pending_memory_mib` are zero.
    pub queue_jobs_per_worker: u32,
    /// Cooldown after a utilization-driven scale-up (ms).
    pub scale_up_cooldown_ms: u64,
    /// Shorter cooldown for urgent refusal- or zero-capacity queue-driven scale-up (ms).
    pub urgent_scale_up_cooldown_ms: u64,
    /// Cooldown after a scale-up or scale-down before shrinking again (ms).
    pub scale_down_cooldown_ms: u64,
    /// Number of consecutive low-utilization ticks required before scaling down (hysteresis).
    pub scale_down_hysteresis_samples: u32,
    /// Maximum workers launched per shape class in a single decision tick.
    pub max_scale_up_step: u32,
    /// Maximum workers terminated per shape class in a single decision tick.
    pub max_scale_down_step: u32,
}

impl Default for TargetBandConfig {
    fn default() -> Self {
        Self {
            target_util_low: 0.30,
            target_util_high: 0.75,
            target_util_ideal: 0.55,
            refusal_rate_threshold: 1.0,
            refusal_count_threshold: 3,
            queue_jobs_per_worker: 4,
            scale_up_cooldown_ms: 10_000,
            urgent_scale_up_cooldown_ms: 1_000,
            scale_down_cooldown_ms: 60_000,
            scale_down_hysteresis_samples: 3,
            max_scale_up_step: 32,
            max_scale_down_step: 8,
        }
    }
}

impl TargetBandConfig {
    /// Validate configuration invariants.
    pub fn validate(&self) -> Result<(), AutoscalerError> {
        if !(self.target_util_low.is_finite()
            && self.target_util_ideal.is_finite()
            && self.target_util_high.is_finite()
            && 0.0 < self.target_util_low
            && self.target_util_low < self.target_util_ideal
            && self.target_util_ideal < self.target_util_high
            && self.target_util_high <= 1.0)
        {
            return Err(AutoscalerError::InvalidConfig(
                "utilization band must satisfy 0 < low < ideal < high <= 1.0",
            ));
        }
        if !self.refusal_rate_threshold.is_finite() || self.refusal_rate_threshold <= 0.0 {
            return Err(AutoscalerError::InvalidConfig(
                "refusal_rate_threshold must be finite and > 0.0",
            ));
        }
        if self.refusal_count_threshold == 0 {
            return Err(AutoscalerError::InvalidConfig(
                "refusal_count_threshold must be >= 1",
            ));
        }
        if self.queue_jobs_per_worker == 0 {
            return Err(AutoscalerError::InvalidConfig(
                "queue_jobs_per_worker must be >= 1",
            ));
        }
        if self.max_scale_up_step == 0 || self.max_scale_down_step == 0 {
            return Err(AutoscalerError::InvalidConfig(
                "max scale step bounds must be >= 1",
            ));
        }
        Ok(())
    }
}

/// Built-in autoscaler policy with target utilization bands, refusal-driven fast scale-up,
/// cooldown/hysteresis scale-down, and strict per-shape-class isolation.
#[derive(Clone, Debug, Default)]
pub struct TargetBandScalePolicy {
    config: TargetBandConfig,
}

impl TargetBandScalePolicy {
    /// Construct a validated built-in policy.
    pub fn new(config: TargetBandConfig) -> Result<Self, AutoscalerError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn config(&self) -> &TargetBandConfig {
        &self.config
    }

    fn evaluate_class(
        &self,
        now_ms: u64,
        spec: &ShapeClassSpec,
        sig: &ClassSignals,
    ) -> (Option<ScaleAction>, ClassTraceEntry) {
        let effective = sig.effective_workers();
        let max_util = sig.max_utilization();
        let mut desired = effective;
        let mut scale_up_reason: Option<ScaleReason> = None;
        let mut urgent = false;

        // 1. Enforce minimum worker floor (also replaces draining-only capacity when active == 0).
        if effective < spec.min_workers {
            desired = desired.max(spec.min_workers);
            scale_up_reason = Some(if sig.draining_workers > 0 {
                ScaleReason::SpotReplacement
            } else {
                ScaleReason::MinWorkersFloor
            });
            urgent = true;
        }

        // 2. Refusal-driven fast scale-up (e.g., admission collisions or stale telemetry saturation).
        let high_refusals = sig.refusal_rate_per_sec >= self.config.refusal_rate_threshold
            || sig.refusal_count >= self.config.refusal_count_threshold;
        if high_refusals {
            let refusal_bump = ((sig.refusal_rate_per_sec.ceil() as u32)
                .div_ceil(self.config.queue_jobs_per_worker))
            .max(1);
            let target = effective.saturating_add(refusal_bump).max(1);
            if target > desired {
                desired = target;
                scale_up_reason = Some(ScaleReason::HighRefusalRate);
            }
            urgent = true;
        }

        // 3. Queue-backlog scale-up sized from CPU/memory demand and job queue depth.
        if sig.queue_depth > 0 {
            let by_jobs = sig.queue_depth.div_ceil(self.config.queue_jobs_per_worker);
            let by_cpu = if spec.worker_cpu_millis > 0 && sig.pending_cpu_millis > 0 {
                sig.pending_cpu_millis
                    .div_ceil(u64::from(spec.worker_cpu_millis))
                    .min(u64::from(u32::MAX)) as u32
            } else {
                0
            };
            let by_mem = if spec.worker_memory_mib > 0 && sig.pending_memory_mib > 0 {
                sig.pending_memory_mib
                    .div_ceil(u64::from(spec.worker_memory_mib))
                    .min(u64::from(u32::MAX)) as u32
            } else {
                0
            };
            let needed_extra = by_jobs.max(by_cpu).max(by_mem).max(1);
            let target = effective.saturating_add(needed_extra);
            if target > desired {
                desired = target;
                scale_up_reason = Some(ScaleReason::QueueBacklog);
            }
            if effective == 0 {
                urgent = true;
            }
        }

        // 4. High-utilization band scale-up.
        if effective > 0 && max_util > self.config.target_util_high {
            let scaled = ((f64::from(effective) * max_util) / self.config.target_util_ideal).ceil();
            let target = (scaled as u32).max(effective.saturating_add(1));
            if target > desired {
                desired = target;
                scale_up_reason = Some(ScaleReason::HighUtilization);
            }
        }

        // Clamp up to max_workers.
        desired = desired.min(spec.max_workers);

        // Handle scale-up path.
        if desired > effective {
            let cooldown = if urgent {
                self.config.urgent_scale_up_cooldown_ms
            } else {
                self.config.scale_up_cooldown_ms
            };
            let in_cooldown = sig
                .last_scale_up_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < cooldown);
            if in_cooldown {
                return (
                    None,
                    ClassTraceEntry {
                        shape_class: spec.id,
                        effective_workers: effective,
                        desired_workers: desired,
                        delta: 0,
                        max_utilization: max_util,
                        queue_depth: sig.queue_depth,
                        refusal_rate_per_sec: sig.refusal_rate_per_sec,
                        suppressed_by_cooldown: true,
                        suppressed_by_hysteresis: false,
                        reason: "scale-up suppressed by cooldown".to_owned(),
                    },
                );
            }
            let step = (desired - effective).min(self.config.max_scale_up_step);
            let reason = scale_up_reason.unwrap_or(ScaleReason::HighUtilization);
            let action = ScaleAction::Launch {
                shape_class: spec.id,
                count: step,
                pool: spec.pool,
                reason: reason.clone(),
            };
            return (
                Some(action),
                ClassTraceEntry {
                    shape_class: spec.id,
                    effective_workers: effective,
                    desired_workers: effective.saturating_add(step),
                    delta: u32_to_pos_delta(step),
                    max_utilization: max_util,
                    queue_depth: sig.queue_depth,
                    refusal_rate_per_sec: sig.refusal_rate_per_sec,
                    suppressed_by_cooldown: false,
                    suppressed_by_hysteresis: false,
                    reason: format!("scale-up +{step}: {reason:?}"),
                },
            );
        }

        // 5. Hard cap enforcement (e.g., max_workers lowered dynamically), clamped to active_workers.
        if effective > spec.max_workers {
            let excess = (effective - spec.max_workers)
                .min(self.config.max_scale_down_step)
                .min(sig.active_workers);
            if excess > 0 {
                return (
                    Some(ScaleAction::Terminate {
                        shape_class: spec.id,
                        count: excess,
                        pool: spec.pool,
                        reason: ScaleReason::MaxWorkersCap,
                    }),
                    ClassTraceEntry {
                        shape_class: spec.id,
                        effective_workers: effective,
                        desired_workers: effective.saturating_sub(excess),
                        delta: u32_to_neg_delta(excess),
                        max_utilization: max_util,
                        queue_depth: sig.queue_depth,
                        refusal_rate_per_sec: sig.refusal_rate_per_sec,
                        suppressed_by_cooldown: false,
                        suppressed_by_hysteresis: false,
                        reason: format!("scale-down -{excess}: MaxWorkersCap"),
                    },
                );
            }
            return (
                None,
                ClassTraceEntry {
                    shape_class: spec.id,
                    effective_workers: effective,
                    desired_workers: spec.max_workers,
                    delta: 0,
                    max_utilization: max_util,
                    queue_depth: sig.queue_depth,
                    refusal_rate_per_sec: sig.refusal_rate_per_sec,
                    suppressed_by_cooldown: false,
                    suppressed_by_hysteresis: false,
                    reason: "above max_workers with zero active workers to terminate".to_owned(),
                },
            );
        }

        // 6. Low-utilization scale-down (only when queue is empty, no refusals, above min_workers,
        //    and hysteresis + cooldown windows are both satisfied).
        let can_consider_shrink = effective > spec.min_workers
            && sig.active_workers > 0
            && sig.queue_depth == 0
            && sig.refusal_count == 0
            && sig.refusal_rate_per_sec == 0.0
            && max_util < self.config.target_util_low;

        if can_consider_shrink {
            let target_from_util = if max_util <= 0.0 {
                spec.min_workers
            } else {
                let raw =
                    ((f64::from(effective) * max_util) / self.config.target_util_ideal).ceil();
                (raw as u32).max(spec.min_workers)
            };
            let target_from_util = target_from_util.min(effective);

            if target_from_util < effective {
                if sig.consecutive_low_util_samples < self.config.scale_down_hysteresis_samples {
                    return (
                        None,
                        ClassTraceEntry {
                            shape_class: spec.id,
                            effective_workers: effective,
                            desired_workers: target_from_util,
                            delta: 0,
                            max_utilization: max_util,
                            queue_depth: sig.queue_depth,
                            refusal_rate_per_sec: sig.refusal_rate_per_sec,
                            suppressed_by_cooldown: false,
                            suppressed_by_hysteresis: true,
                            reason: format!(
                                "scale-down waiting on hysteresis ({}/{})",
                                sig.consecutive_low_util_samples,
                                self.config.scale_down_hysteresis_samples
                            ),
                        },
                    );
                }

                let recent_up = sig
                    .last_scale_up_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < self.config.scale_down_cooldown_ms);
                let recent_down = sig
                    .last_scale_down_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < self.config.scale_down_cooldown_ms);
                if recent_up || recent_down {
                    return (
                        None,
                        ClassTraceEntry {
                            shape_class: spec.id,
                            effective_workers: effective,
                            desired_workers: target_from_util,
                            delta: 0,
                            max_utilization: max_util,
                            queue_depth: sig.queue_depth,
                            refusal_rate_per_sec: sig.refusal_rate_per_sec,
                            suppressed_by_cooldown: true,
                            suppressed_by_hysteresis: false,
                            reason: "scale-down suppressed by cooldown".to_owned(),
                        },
                    );
                }

                // Never terminate more than currently active healthy workers.
                let step = (effective - target_from_util)
                    .min(self.config.max_scale_down_step)
                    .min(sig.active_workers);
                if step > 0 {
                    return (
                        Some(ScaleAction::Terminate {
                            shape_class: spec.id,
                            count: step,
                            pool: spec.pool,
                            reason: ScaleReason::LowUtilization,
                        }),
                        ClassTraceEntry {
                            shape_class: spec.id,
                            effective_workers: effective,
                            desired_workers: effective.saturating_sub(step),
                            delta: u32_to_neg_delta(step),
                            max_utilization: max_util,
                            queue_depth: sig.queue_depth,
                            refusal_rate_per_sec: sig.refusal_rate_per_sec,
                            suppressed_by_cooldown: false,
                            suppressed_by_hysteresis: false,
                            reason: format!("scale-down -{step}: LowUtilization"),
                        },
                    );
                }
            }
        }

        // Steady state inside target utilization band.
        (
            None,
            ClassTraceEntry {
                shape_class: spec.id,
                effective_workers: effective,
                desired_workers: effective,
                delta: 0,
                max_utilization: max_util,
                queue_depth: sig.queue_depth,
                refusal_rate_per_sec: sig.refusal_rate_per_sec,
                suppressed_by_cooldown: false,
                suppressed_by_hysteresis: false,
                reason: "within target utilization band".to_owned(),
            },
        )
    }
}

impl ScalePolicy for TargetBandScalePolicy {
    fn name(&self) -> &str {
        "builtin-target-band"
    }

    fn low_utilization_threshold(&self) -> f64 {
        self.config.target_util_low
    }

    fn scale(&self, signals: &FleetSignals) -> ScaleDecision {
        let mut actions = Vec::new();
        let mut entries = Vec::with_capacity(signals.specs.len());

        for (&class_id, spec) in &signals.specs {
            let empty = ClassSignals::empty(class_id);
            let sig = signals.classes.get(&class_id).unwrap_or(&empty);
            let (action, trace_entry) = self.evaluate_class(signals.timestamp_ms, spec, sig);
            if let Some(a) = action {
                actions.push(a);
            }
            entries.push(trace_entry);
        }

        ScaleDecision {
            actions,
            trace: ScaleTrace {
                policy_name: self.name().to_owned(),
                policy_version: self.version(),
                timestamp_ms: signals.timestamp_ms,
                entries,
            },
        }
    }
}

fn u32_to_pos_delta(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn u32_to_neg_delta(n: u32) -> i32 {
    i32::try_from(n).map_or(i32::MIN, |v| -v)
}

/// Low-level runtime hook for C4's WebAssembly plugin host (`scale(signals_bytes) -> decision_bytes`).
///
/// Implementing this trait lets a Wasm engine (e.g. Wasmtime with fuel & memory limits in C4)
/// execute untrusted scale plugins behind [`ScalePluginAdapter`] without changing autoscaler core.
pub trait ScalePluginRuntime: Send + Sync {
    /// Plugin identifier reported in decision traces.
    fn plugin_name(&self) -> &str;

    /// Plugin ABI version (must match [`SCALE_PLUGIN_ABI_VERSION`]).
    fn abi_version(&self) -> u32 {
        SCALE_PLUGIN_ABI_VERSION
    }

    /// Execute the plugin's `scale` entry point over binary-encoded [`FleetSignals`].
    fn invoke_scale(&self, encoded_signals: &[u8]) -> Result<Vec<u8>, AutoscalerError>;
}

/// Adapter that wraps a [`ScalePluginRuntime`] as a [`ScalePolicy`] with non-bypassable guardrails.
///
/// Guardrails enforced on every plugin output:
/// - Unknown shape classes are dropped.
/// - Pool mismatches against [`ShapeClassSpec::pool`] are rejected.
/// - Duplicate same-direction actions for the same [`ShapeClassId`] are coalesced and cumulatively
///   clamped so resulting effective workers strictly stay within `[min_workers, max_workers]` and
///   terminations never exceed `active_workers`.
/// - Conflicting `Launch` + `Terminate` actions for the same [`ShapeClassId`] in one decision are
///   disallowed (neutralized to no-op for that class).
/// - On plugin error or ABI mismatch, falls back to the configured fallback [`ScalePolicy`] (if any).
pub struct ScalePluginAdapter<R, F = TargetBandScalePolicy> {
    runtime: R,
    fallback: Option<F>,
}

impl<R: ScalePluginRuntime> ScalePluginAdapter<R, TargetBandScalePolicy> {
    pub fn new(runtime: R) -> Self {
        Self {
            runtime,
            fallback: Some(TargetBandScalePolicy::default()),
        }
    }
}

impl<R: ScalePluginRuntime, F: ScalePolicy> ScalePluginAdapter<R, F> {
    pub fn with_fallback(runtime: R, fallback: Option<F>) -> Self {
        Self { runtime, fallback }
    }

    pub fn runtime(&self) -> &R {
        &self.runtime
    }

    /// Invoke the plugin directly, returning any codec/runtime error without swallowing it.
    pub fn try_scale(&self, signals: &FleetSignals) -> Result<ScaleDecision, AutoscalerError> {
        let abi = self.runtime.abi_version();
        if abi != SCALE_PLUGIN_ABI_VERSION {
            return Err(AutoscalerError::Plugin(format!(
                "unsupported scale plugin ABI version {abi} (expected {SCALE_PLUGIN_ABI_VERSION})"
            )));
        }
        let input = encode_fleet_signals(signals)?;
        let output = self.runtime.invoke_scale(&input)?;
        let raw_decision = decode_scale_decision(&output)?;
        Ok(enforce_decision_guardrails(
            raw_decision,
            signals,
            self.runtime.plugin_name(),
        ))
    }
}

impl<R: ScalePluginRuntime, F: ScalePolicy> ScalePolicy for ScalePluginAdapter<R, F> {
    fn name(&self) -> &str {
        self.runtime.plugin_name()
    }

    fn low_utilization_threshold(&self) -> f64 {
        self.fallback
            .as_ref()
            .map_or(0.30, ScalePolicy::low_utilization_threshold)
    }

    fn scale(&self, signals: &FleetSignals) -> ScaleDecision {
        match self.try_scale(signals) {
            Ok(decision) => decision,
            Err(err) => {
                if let Some(ref fb) = self.fallback {
                    let mut decision = fb.scale(signals);
                    decision.trace.policy_name = format!(
                        "{} (fallback from {}: {err})",
                        fb.name(),
                        self.runtime.plugin_name()
                    );
                    decision
                } else {
                    ScaleDecision {
                        actions: Vec::new(),
                        trace: ScaleTrace {
                            policy_name: format!("{} (error: {err})", self.runtime.plugin_name()),
                            policy_version: 0,
                            timestamp_ms: signals.timestamp_ms,
                            entries: Vec::new(),
                        },
                    }
                }
            }
        }
    }
}

enum ClassActionAccumulator {
    Launch { count: u32, reason: ScaleReason },
    Terminate { count: u32, reason: ScaleReason },
    Conflicting,
}

/// Enforce non-bypassable host guardrails over actions emitted by an external plugin.
///
/// Tracks per-[`ShapeClassId`] cumulative launch headroom and termination budget across the
/// entire decision, coalescing duplicate same-direction actions and rejecting conflicting
/// `Launch` + `Terminate` pairs for the same class.
fn enforce_decision_guardrails(
    mut decision: ScaleDecision,
    signals: &FleetSignals,
    plugin_name: &str,
) -> ScaleDecision {
    let mut per_class: BTreeMap<ShapeClassId, ClassActionAccumulator> = BTreeMap::new();

    for action in decision.actions {
        let class_id = action.shape_class();
        let Some(spec) = signals.specs.get(&class_id) else {
            continue;
        };
        if action.pool() != spec.pool || action.count() == 0 {
            continue;
        }
        match action {
            ScaleAction::Launch { count, reason, .. } => match per_class.get_mut(&class_id) {
                None => {
                    per_class.insert(class_id, ClassActionAccumulator::Launch { count, reason });
                }
                Some(ClassActionAccumulator::Launch { count: acc, .. }) => {
                    *acc = acc.saturating_add(count);
                }
                Some(slot @ ClassActionAccumulator::Terminate { .. }) => {
                    *slot = ClassActionAccumulator::Conflicting;
                }
                Some(ClassActionAccumulator::Conflicting) => {}
            },
            ScaleAction::Terminate { count, reason, .. } => match per_class.get_mut(&class_id) {
                None => {
                    per_class.insert(
                        class_id,
                        ClassActionAccumulator::Terminate { count, reason },
                    );
                }
                Some(ClassActionAccumulator::Terminate { count: acc, .. }) => {
                    *acc = acc.saturating_add(count);
                }
                Some(slot @ ClassActionAccumulator::Launch { .. }) => {
                    *slot = ClassActionAccumulator::Conflicting;
                }
                Some(ClassActionAccumulator::Conflicting) => {}
            },
        }
    }

    let mut safe_actions = Vec::with_capacity(per_class.len());
    for (class_id, acc) in per_class {
        let Some(spec) = signals.specs.get(&class_id) else {
            continue;
        };
        let empty = ClassSignals::empty(spec.id);
        let sig = signals.classes.get(&spec.id).unwrap_or(&empty);
        let effective = sig.effective_workers();

        match acc {
            ClassActionAccumulator::Launch { count, reason } => {
                let headroom = spec.max_workers.saturating_sub(effective);
                let clamped = count.min(headroom);
                if clamped > 0 {
                    safe_actions.push(ScaleAction::Launch {
                        shape_class: class_id,
                        count: clamped,
                        pool: spec.pool,
                        reason,
                    });
                }
            }
            ClassActionAccumulator::Terminate { count, reason } => {
                let removable = effective
                    .saturating_sub(spec.min_workers)
                    .min(sig.active_workers);
                let clamped = count.min(removable);
                if clamped > 0 {
                    safe_actions.push(ScaleAction::Terminate {
                        shape_class: class_id,
                        count: clamped,
                        pool: spec.pool,
                        reason,
                    });
                }
            }
            ClassActionAccumulator::Conflicting => {
                // Conflicting Launch + Terminate for the same ShapeClassId is neutralized.
            }
        }
    }

    decision.actions = safe_actions;
    if decision.trace.policy_name.is_empty() {
        decision.trace.policy_name = plugin_name.to_owned();
    }
    decision.trace.timestamp_ms = signals.timestamp_ms;
    decision
}

/// Comparison result produced by [`ShadowPolicyRunner`].
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowComparison {
    pub primary: ScaleDecision,
    pub candidate: ScaleDecision,
    pub actions_identical: bool,
}

/// Runs an active primary [`ScalePolicy`] alongside a shadow candidate policy on identical signals.
pub struct ShadowPolicyRunner<P, C> {
    primary: P,
    candidate: C,
}

impl<P: ScalePolicy, C: ScalePolicy> ShadowPolicyRunner<P, C> {
    pub fn new(primary: P, candidate: C) -> Self {
        Self { primary, candidate }
    }

    pub fn evaluate(&self, signals: &FleetSignals) -> ShadowComparison {
        let primary = self.primary.scale(signals);
        let candidate = self.candidate.scale(signals);
        let actions_identical = primary.actions == candidate.actions;
        ShadowComparison {
            primary,
            candidate,
            actions_identical,
        }
    }
}

/// Encode [`FleetSignals`] into a deterministic little-endian binary frame for [`ScalePluginRuntime`].
pub fn encode_fleet_signals(signals: &FleetSignals) -> Result<Vec<u8>, AutoscalerError> {
    if signals.specs.len() > MAX_PLUGIN_CLASSES {
        return Err(AutoscalerError::Plugin(format!(
            "shape class count {} exceeds max {}",
            signals.specs.len(),
            MAX_PLUGIN_CLASSES
        )));
    }
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&PLUGIN_CODEC_MAGIC);
    put_u32(&mut buf, SCALE_PLUGIN_ABI_VERSION);
    put_u64(&mut buf, signals.timestamp_ms);
    let count = u32::try_from(signals.specs.len())
        .map_err(|_| AutoscalerError::Plugin("too many shape classes".to_owned()))?;
    put_u32(&mut buf, count);

    for (&id, spec) in &signals.specs {
        let empty = ClassSignals::empty(id);
        let sig = signals.classes.get(&id).unwrap_or(&empty);
        put_u32(&mut buf, spec.id);
        put_str(&mut buf, &spec.name)?;
        buf.push(spec.arch as u8);
        buf.push(u8::from(spec.requires_kvm));
        match &spec.gpu {
            Some(g) => {
                buf.push(1);
                put_str(&mut buf, &g.model)?;
                put_u16(&mut buf, g.count);
                buf.push(u8::from(g.checkpoint_supported));
            }
            None => buf.push(0),
        }
        buf.push(spec.pool as u8);
        put_u32(&mut buf, spec.worker_cpu_millis);
        put_u32(&mut buf, spec.worker_memory_mib);
        put_u32(&mut buf, spec.default_notice_ms);
        put_str(&mut buf, &spec.instance_type)?;
        put_u32(&mut buf, spec.min_workers);
        put_u32(&mut buf, spec.max_workers);

        // Class signals
        put_u32(&mut buf, sig.queue_depth);
        put_u64(&mut buf, sig.pending_cpu_millis);
        put_u64(&mut buf, sig.pending_memory_mib);
        put_u64(&mut buf, sig.refusal_count);
        put_f64(&mut buf, sig.refusal_rate_per_sec);
        put_f64(&mut buf, sig.cpu_utilization);
        put_f64(&mut buf, sig.memory_utilization);
        put_u32(&mut buf, sig.active_workers);
        put_u32(&mut buf, sig.draining_workers);
        put_u32(&mut buf, sig.reclaimable_workers);
        put_u32(&mut buf, sig.pending_launches);
        put_opt_u64(&mut buf, sig.last_scale_up_ms);
        put_opt_u64(&mut buf, sig.last_scale_down_ms);
        put_u32(&mut buf, sig.consecutive_low_util_samples);
    }
    if buf.len() > MAX_PLUGIN_FRAME_BYTES {
        return Err(AutoscalerError::Plugin(format!(
            "encoded FleetSignals frame {} bytes exceeds max {}",
            buf.len(),
            MAX_PLUGIN_FRAME_BYTES
        )));
    }
    Ok(buf)
}

/// Decode a binary-encoded [`FleetSignals`] frame produced by [`encode_fleet_signals`].
pub fn decode_fleet_signals(bytes: &[u8]) -> Result<FleetSignals, AutoscalerError> {
    if bytes.len() > MAX_PLUGIN_FRAME_BYTES {
        return Err(AutoscalerError::Parse(format!(
            "FleetSignals frame {} bytes exceeds max {}",
            bytes.len(),
            MAX_PLUGIN_FRAME_BYTES
        )));
    }
    let mut cur = BinCursor::new(bytes);
    if cur.get_array::<4>()? != PLUGIN_CODEC_MAGIC {
        return Err(AutoscalerError::Parse(
            "invalid scale plugin signals magic".to_owned(),
        ));
    }
    let abi = cur.get_u32()?;
    if abi != SCALE_PLUGIN_ABI_VERSION {
        return Err(AutoscalerError::Parse(format!(
            "unsupported scale plugin signals ABI version {abi}"
        )));
    }
    let timestamp_ms = cur.get_u64()?;
    let count = cur.get_u32()? as usize;
    if count > MAX_PLUGIN_CLASSES {
        return Err(AutoscalerError::Parse(format!(
            "FleetSignals class count {count} exceeds max {MAX_PLUGIN_CLASSES}"
        )));
    }
    let mut signals = FleetSignals::new(timestamp_ms);

    for _ in 0..count {
        let id = cur.get_u32()?;
        let name = cur.get_str()?;
        let arch = match cur.get_u8()? {
            1 => HostArch::Arm64,
            2 => HostArch::X86_64,
            v => {
                return Err(AutoscalerError::Parse(format!(
                    "invalid HostArch discriminant {v}"
                )));
            }
        };
        let requires_kvm = cur.get_bool()?;
        let gpu = if cur.get_bool()? {
            let model = cur.get_str()?;
            let gpu_count = cur.get_u16()?;
            let checkpoint_supported = cur.get_bool()?;
            Some(GpuClassSpec {
                model,
                count: gpu_count,
                checkpoint_supported,
            })
        } else {
            None
        };
        let pool_byte = cur.get_u8()?;
        let pool = CapacityPool::from_u8(pool_byte).ok_or_else(|| {
            AutoscalerError::Parse(format!("invalid CapacityPool discriminant {pool_byte}"))
        })?;
        let worker_cpu_millis = cur.get_u32()?;
        let worker_memory_mib = cur.get_u32()?;
        let default_notice_ms = cur.get_u32()?;
        let instance_type = cur.get_str()?;
        let min_workers = cur.get_u32()?;
        let max_workers = cur.get_u32()?;

        let class_sig = ClassSignals {
            shape_class: id,
            queue_depth: cur.get_u32()?,
            pending_cpu_millis: cur.get_u64()?,
            pending_memory_mib: cur.get_u64()?,
            refusal_count: cur.get_u64()?,
            refusal_rate_per_sec: cur.get_f64()?,
            cpu_utilization: cur.get_f64()?,
            memory_utilization: cur.get_f64()?,
            active_workers: cur.get_u32()?,
            draining_workers: cur.get_u32()?,
            reclaimable_workers: cur.get_u32()?,
            pending_launches: cur.get_u32()?,
            last_scale_up_ms: cur.get_opt_u64()?,
            last_scale_down_ms: cur.get_opt_u64()?,
            consecutive_low_util_samples: cur.get_u32()?,
        };
        signals.insert_class(
            ShapeClassSpec {
                id,
                name,
                arch,
                requires_kvm,
                gpu,
                pool,
                worker_cpu_millis,
                worker_memory_mib,
                default_notice_ms,
                instance_type,
                min_workers,
                max_workers,
            },
            class_sig,
        );
    }
    if cur.remaining() != 0 {
        return Err(AutoscalerError::Parse(format!(
            "unexpected {} trailing bytes in FleetSignals frame",
            cur.remaining()
        )));
    }
    Ok(signals)
}

/// Encode [`ScaleDecision`] into a deterministic little-endian binary frame for [`ScalePluginRuntime`].
pub fn encode_scale_decision(decision: &ScaleDecision) -> Result<Vec<u8>, AutoscalerError> {
    if decision.actions.len() > MAX_PLUGIN_ACTIONS {
        return Err(AutoscalerError::Plugin(format!(
            "scale action count {} exceeds max {}",
            decision.actions.len(),
            MAX_PLUGIN_ACTIONS
        )));
    }
    if decision.trace.entries.len() > MAX_PLUGIN_TRACE_ENTRIES {
        return Err(AutoscalerError::Plugin(format!(
            "trace entry count {} exceeds max {}",
            decision.trace.entries.len(),
            MAX_PLUGIN_TRACE_ENTRIES
        )));
    }
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&PLUGIN_CODEC_MAGIC);
    put_u32(&mut buf, SCALE_PLUGIN_ABI_VERSION);
    put_str(&mut buf, &decision.trace.policy_name)?;
    put_u32(&mut buf, decision.trace.policy_version);
    put_u64(&mut buf, decision.trace.timestamp_ms);

    let action_count = u32::try_from(decision.actions.len())
        .map_err(|_| AutoscalerError::Plugin("too many scale actions".to_owned()))?;
    put_u32(&mut buf, action_count);
    for action in &decision.actions {
        match action {
            ScaleAction::Launch {
                shape_class,
                count,
                pool,
                reason,
            } => {
                buf.push(0);
                put_u32(&mut buf, *shape_class);
                put_u32(&mut buf, *count);
                buf.push(*pool as u8);
                encode_reason(&mut buf, reason)?;
            }
            ScaleAction::Terminate {
                shape_class,
                count,
                pool,
                reason,
            } => {
                buf.push(1);
                put_u32(&mut buf, *shape_class);
                put_u32(&mut buf, *count);
                buf.push(*pool as u8);
                encode_reason(&mut buf, reason)?;
            }
        }
    }

    let entry_count = u32::try_from(decision.trace.entries.len())
        .map_err(|_| AutoscalerError::Plugin("too many trace entries".to_owned()))?;
    put_u32(&mut buf, entry_count);
    for entry in &decision.trace.entries {
        put_u32(&mut buf, entry.shape_class);
        put_u32(&mut buf, entry.effective_workers);
        put_u32(&mut buf, entry.desired_workers);
        buf.extend_from_slice(&entry.delta.to_le_bytes());
        put_f64(&mut buf, entry.max_utilization);
        put_u32(&mut buf, entry.queue_depth);
        put_f64(&mut buf, entry.refusal_rate_per_sec);
        buf.push(u8::from(entry.suppressed_by_cooldown));
        buf.push(u8::from(entry.suppressed_by_hysteresis));
        put_str(&mut buf, &entry.reason)?;
    }

    if buf.len() > MAX_PLUGIN_FRAME_BYTES {
        return Err(AutoscalerError::Plugin(format!(
            "encoded ScaleDecision frame {} bytes exceeds max {}",
            buf.len(),
            MAX_PLUGIN_FRAME_BYTES
        )));
    }
    Ok(buf)
}

/// Decode a binary-encoded [`ScaleDecision`] frame produced by [`encode_scale_decision`].
pub fn decode_scale_decision(bytes: &[u8]) -> Result<ScaleDecision, AutoscalerError> {
    if bytes.len() > MAX_PLUGIN_FRAME_BYTES {
        return Err(AutoscalerError::Parse(format!(
            "ScaleDecision frame {} bytes exceeds max {}",
            bytes.len(),
            MAX_PLUGIN_FRAME_BYTES
        )));
    }
    let mut cur = BinCursor::new(bytes);
    if cur.get_array::<4>()? != PLUGIN_CODEC_MAGIC {
        return Err(AutoscalerError::Parse(
            "invalid scale plugin decision magic".to_owned(),
        ));
    }
    let abi = cur.get_u32()?;
    if abi != SCALE_PLUGIN_ABI_VERSION {
        return Err(AutoscalerError::Parse(format!(
            "unsupported scale plugin decision ABI version {abi}"
        )));
    }
    let policy_name = cur.get_str()?;
    let policy_version = cur.get_u32()?;
    let timestamp_ms = cur.get_u64()?;

    let action_count = cur.get_u32()? as usize;
    if action_count > MAX_PLUGIN_ACTIONS {
        return Err(AutoscalerError::Parse(format!(
            "ScaleDecision action count {action_count} exceeds max {MAX_PLUGIN_ACTIONS}"
        )));
    }
    let mut actions = Vec::with_capacity(action_count.min(256));
    for _ in 0..action_count {
        let kind = cur.get_u8()?;
        let shape_class = cur.get_u32()?;
        let count = cur.get_u32()?;
        let pool_byte = cur.get_u8()?;
        let pool = CapacityPool::from_u8(pool_byte).ok_or_else(|| {
            AutoscalerError::Parse(format!("invalid CapacityPool discriminant {pool_byte}"))
        })?;
        let reason = decode_reason(&mut cur)?;
        match kind {
            0 => actions.push(ScaleAction::Launch {
                shape_class,
                count,
                pool,
                reason,
            }),
            1 => actions.push(ScaleAction::Terminate {
                shape_class,
                count,
                pool,
                reason,
            }),
            other => {
                return Err(AutoscalerError::Parse(format!(
                    "invalid ScaleAction discriminant {other}"
                )));
            }
        }
    }

    let entry_count = cur.get_u32()? as usize;
    if entry_count > MAX_PLUGIN_TRACE_ENTRIES {
        return Err(AutoscalerError::Parse(format!(
            "ScaleDecision trace entry count {entry_count} exceeds max {MAX_PLUGIN_TRACE_ENTRIES}"
        )));
    }
    let mut entries = Vec::with_capacity(entry_count.min(256));
    for _ in 0..entry_count {
        entries.push(ClassTraceEntry {
            shape_class: cur.get_u32()?,
            effective_workers: cur.get_u32()?,
            desired_workers: cur.get_u32()?,
            delta: i32::from_le_bytes(cur.get_array::<4>()?),
            max_utilization: cur.get_f64()?,
            queue_depth: cur.get_u32()?,
            refusal_rate_per_sec: cur.get_f64()?,
            suppressed_by_cooldown: cur.get_bool()?,
            suppressed_by_hysteresis: cur.get_bool()?,
            reason: cur.get_str()?,
        });
    }

    if cur.remaining() != 0 {
        return Err(AutoscalerError::Parse(format!(
            "unexpected {} trailing bytes in ScaleDecision frame",
            cur.remaining()
        )));
    }

    Ok(ScaleDecision {
        actions,
        trace: ScaleTrace {
            policy_name,
            policy_version,
            timestamp_ms,
            entries,
        },
    })
}

fn encode_reason(buf: &mut Vec<u8>, reason: &ScaleReason) -> Result<(), AutoscalerError> {
    match reason {
        ScaleReason::QueueBacklog => buf.push(0),
        ScaleReason::HighRefusalRate => buf.push(1),
        ScaleReason::HighUtilization => buf.push(2),
        ScaleReason::MinWorkersFloor => buf.push(3),
        ScaleReason::MaxWorkersCap => buf.push(4),
        ScaleReason::LowUtilization => buf.push(5),
        ScaleReason::SpotReplacement => buf.push(6),
        ScaleReason::PluginCustom(msg) => {
            buf.push(7);
            put_str(buf, msg)?;
        }
    }
    Ok(())
}

fn decode_reason(cur: &mut BinCursor<'_>) -> Result<ScaleReason, AutoscalerError> {
    match cur.get_u8()? {
        0 => Ok(ScaleReason::QueueBacklog),
        1 => Ok(ScaleReason::HighRefusalRate),
        2 => Ok(ScaleReason::HighUtilization),
        3 => Ok(ScaleReason::MinWorkersFloor),
        4 => Ok(ScaleReason::MaxWorkersCap),
        5 => Ok(ScaleReason::LowUtilization),
        6 => Ok(ScaleReason::SpotReplacement),
        7 => Ok(ScaleReason::PluginCustom(cur.get_str()?)),
        other => Err(AutoscalerError::Parse(format!(
            "invalid ScaleReason discriminant {other}"
        ))),
    }
}

fn put_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_f64(buf: &mut Vec<u8>, v: f64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_opt_u64(buf: &mut Vec<u8>, v: Option<u64>) {
    match v {
        Some(n) => {
            buf.push(1);
            put_u64(buf, n);
        }
        None => buf.push(0),
    }
}

fn put_str(buf: &mut Vec<u8>, s: &str) -> Result<(), AutoscalerError> {
    if s.len() > MAX_PLUGIN_STRING_LEN {
        return Err(AutoscalerError::Plugin(format!(
            "string field length {} exceeds max {}",
            s.len(),
            MAX_PLUGIN_STRING_LEN
        )));
    }
    let len = u32::try_from(s.len())
        .map_err(|_| AutoscalerError::Plugin("string field exceeds u32::MAX".to_owned()))?;
    put_u32(buf, len);
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

struct BinCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BinCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], AutoscalerError> {
        if self.remaining() < n {
            return Err(AutoscalerError::Parse(format!(
                "truncated binary plugin buffer: needed {n} bytes, have {}",
                self.remaining()
            )));
        }
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], AutoscalerError> {
        let slice = self.take(N)?;
        Ok(slice.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, AutoscalerError> {
        Ok(self.take(1)?[0])
    }

    fn get_bool(&mut self) -> Result<bool, AutoscalerError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(AutoscalerError::Parse(format!("invalid boolean byte {v}"))),
        }
    }

    fn get_u16(&mut self) -> Result<u16, AutoscalerError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> Result<u32, AutoscalerError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_u64(&mut self) -> Result<u64, AutoscalerError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_opt_u64(&mut self) -> Result<Option<u64>, AutoscalerError> {
        if self.get_bool()? {
            Ok(Some(self.get_u64()?))
        } else {
            Ok(None)
        }
    }

    fn get_f64(&mut self) -> Result<f64, AutoscalerError> {
        Ok(f64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_str(&mut self) -> Result<String, AutoscalerError> {
        let len = self.get_u32()? as usize;
        if len > MAX_PLUGIN_STRING_LEN {
            return Err(AutoscalerError::Parse(format!(
                "string field length {len} exceeds max {MAX_PLUGIN_STRING_LEN}"
            )));
        }
        let slice = self.take(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| AutoscalerError::Parse("invalid UTF-8 in binary plugin frame".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(id: ShapeClassId, pool: CapacityPool) -> ShapeClassSpec {
        ShapeClassSpec {
            id,
            name: format!("class-{id}"),
            arch: HostArch::Arm64,
            requires_kvm: true,
            gpu: None,
            pool,
            worker_cpu_millis: 8_000,
            worker_memory_mib: 16_384,
            default_notice_ms: if pool.is_reclaimable() { 120_000 } else { 0 },
            instance_type: "c7g.2xlarge".to_owned(),
            min_workers: 1,
            max_workers: 10,
        }
    }

    #[test]
    fn binary_plugin_codec_roundtrip() {
        let mut signals = FleetSignals::new(123_456);
        let mut sig = ClassSignals::empty(7);
        sig.queue_depth = 12;
        sig.refusal_rate_per_sec = 2.5;
        sig.active_workers = 2;
        sig.last_scale_up_ms = Some(100_000);
        signals.insert_class(sample_spec(7, CapacityPool::Spot), sig);

        let encoded = encode_fleet_signals(&signals).unwrap();
        let decoded = decode_fleet_signals(&encoded).unwrap();
        assert_eq!(signals, decoded);

        let policy = TargetBandScalePolicy::default();
        let decision = policy.scale(&signals);
        let enc_dec = encode_scale_decision(&decision).unwrap();
        let dec_dec = decode_scale_decision(&enc_dec).unwrap();
        assert_eq!(decision, dec_dec);
    }

    #[test]
    fn config_rejects_nonpositive_or_nan_refusal_thresholds() {
        assert!(
            TargetBandConfig {
                refusal_rate_threshold: 0.0,
                ..TargetBandConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TargetBandConfig {
                refusal_rate_threshold: f64::NAN,
                ..TargetBandConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TargetBandConfig {
                refusal_count_threshold: 0,
                ..TargetBandConfig::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn max_workers_cap_clamps_to_active_workers() {
        let policy = TargetBandScalePolicy::default();
        let mut signals = FleetSignals::new(100_000);
        let mut spec = sample_spec(1, CapacityPool::Spot);
        spec.max_workers = 2;
        let mut sig = ClassSignals::empty(1);
        sig.active_workers = 1;
        sig.pending_launches = 5; // effective = 6 > max 2, but only 1 active worker can be terminated
        signals.insert_class(spec, sig);
        let d = policy.scale(&signals);
        assert_eq!(
            d.actions,
            vec![ScaleAction::Terminate {
                shape_class: 1,
                count: 1,
                pool: CapacityPool::Spot,
                reason: ScaleReason::MaxWorkersCap,
            }]
        );
    }

    #[test]
    fn scale_down_respects_hysteresis_and_cooldown() {
        let policy = TargetBandScalePolicy::default();
        let mut signals = FleetSignals::new(200_000);
        let mut sig = ClassSignals::empty(1);
        sig.active_workers = 5;
        sig.cpu_utilization = 0.10;
        sig.memory_utilization = 0.10;
        sig.consecutive_low_util_samples = 2; // below default 3
        signals.insert_class(sample_spec(1, CapacityPool::OnDemand), sig.clone());

        let d1 = policy.scale(&signals);
        assert!(d1.actions.is_empty());
        assert!(d1.trace.entries[0].suppressed_by_hysteresis);

        // Hit hysteresis threshold, but within cooldown of a recent scale-up.
        sig.consecutive_low_util_samples = 3;
        sig.last_scale_up_ms = Some(180_000);
        signals.classes.insert(1, sig.clone());
        let d2 = policy.scale(&signals);
        assert!(d2.actions.is_empty());
        assert!(d2.trace.entries[0].suppressed_by_cooldown);

        // After cooldown expires, shrink happens cleanly.
        signals.timestamp_ms = 250_000;
        let d3 = policy.scale(&signals);
        assert_eq!(d3.actions.len(), 1);
        assert!(matches!(
            d3.actions[0],
            ScaleAction::Terminate {
                shape_class: 1,
                count: 4,
                pool: CapacityPool::OnDemand,
                reason: ScaleReason::LowUtilization
            }
        ));
    }
}
