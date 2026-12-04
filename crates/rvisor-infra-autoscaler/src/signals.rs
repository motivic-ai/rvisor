//! Fleet shape-class specifications, hardware compatibility profiles, locality ranking,
//! and autoscaler signal snapshots.

use std::collections::BTreeMap;

use rvisor_infra_scheduler::check_host_guardrails;
use rvisor_protocol::{GpuSlotClass, HostArch, HostProbe, JobTier, ShapeClassId};

/// Capacity pool backing a worker or shape class.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum CapacityPool {
    /// Non-reclaimable on-demand capacity (eligible for [`JobTier::OnDemand`] and overflow [`JobTier::Spot`]).
    OnDemand = 0,
    /// Reclaimable spot capacity (eligible ONLY for [`JobTier::Spot`] and [`JobTier::Batch`]; never hosts [`JobTier::OnDemand`]).
    Spot = 1,
}

impl CapacityPool {
    /// Returns `true` when machines in this pool can be reclaimed by the cloud provider.
    pub const fn is_reclaimable(self) -> bool {
        matches!(self, Self::Spot)
    }

    /// Returns `true` if a job of `tier` is permitted to run in this capacity pool.
    pub const fn accepts_tier(self, tier: JobTier) -> bool {
        match (self, tier) {
            (Self::OnDemand, JobTier::OnDemand | JobTier::Spot | JobTier::Batch) => true,
            (Self::Spot, JobTier::Spot | JobTier::Batch) => true,
            (Self::Spot, JobTier::OnDemand) => false,
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::OnDemand),
            1 => Some(Self::Spot),
            _ => None,
        }
    }
}

/// Network / cloud placement locality of a worker (`VPC -> AZ -> region`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Locality {
    pub region: String,
    pub az: String,
    pub vpc: String,
}

impl Locality {
    pub fn new(region: impl Into<String>, az: impl Into<String>, vpc: impl Into<String>) -> Self {
        Self {
            region: region.into(),
            az: az.into(),
            vpc: vpc.into(),
        }
    }

    /// Compute the relative locality tier between `self` (source) and `target`.
    ///
    /// Follows `spot.md` / `contracts.md` preference ranking:
    /// same VPC (even across AZs within the same region) -> same AZ -> same region -> remote region.
    pub fn tier_relative_to(&self, target: &Self) -> LocalityTier {
        if !self.region.is_empty() && self.region == target.region {
            if !self.vpc.is_empty() && self.vpc == target.vpc {
                LocalityTier::SameVpc
            } else if !self.az.is_empty() && self.az == target.az {
                LocalityTier::SameAz
            } else {
                LocalityTier::SameRegion
            }
        } else {
            LocalityTier::RemoteRegion
        }
    }

    /// Returns `true` when both localities are in the same non-empty region and availability zone.
    pub fn same_az_as(&self, target: &Self) -> bool {
        !self.region.is_empty()
            && !self.az.is_empty()
            && self.region == target.region
            && self.az == target.az
    }
}

/// Relative distance tier between two worker localities (smaller compares nearer).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum LocalityTier {
    SameVpc = 0,
    SameAz = 1,
    SameRegion = 2,
    RemoteRegion = 3,
}

/// GPU class specification attached to a [`ShapeClassSpec`] or [`HardwareProfile`].
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct GpuClassSpec {
    /// Exact GPU model/profile identifier (e.g. `"H100-80GB"`, `"L4"`).
    pub model: String,
    /// Number of GPUs per worker in this shape class.
    pub count: u16,
    /// Whether GPU state on this class can be checkpointed on reclaim (`false` for MIG/unified memory).
    pub checkpoint_supported: bool,
}

impl GpuClassSpec {
    pub fn new(model: impl Into<String>, count: u16, checkpoint_supported: bool) -> Self {
        Self {
            model: model.into(),
            count,
            checkpoint_supported,
        }
    }

    /// Convert a wire [`GpuSlotClass`] into an autoscaler [`GpuClassSpec`].
    ///
    /// Whole-card compute GPUs (`mig_profile.is_empty()`) are checkpointable; MIG slices
    /// (`!mig_profile.is_empty()`) are non-checkpointable and include the MIG profile in `model`.
    pub fn from_slot_class(slot: &GpuSlotClass) -> Self {
        let checkpoint_supported = slot.class.mig_profile.is_empty();
        let model = if checkpoint_supported {
            slot.model.clone()
        } else {
            format!("{} ({})", slot.model, slot.class.mig_profile)
        };
        Self {
            model,
            count: slot.count,
            checkpoint_supported,
        }
    }

    /// Convert a slice of wire [`GpuSlotClass`] entries (e.g. `HostProbe::gpu_classes`) into
    /// autoscaler [`GpuClassSpec`] descriptors.
    pub fn from_gpu_slot_classes(slots: &[GpuSlotClass]) -> Vec<Self> {
        slots.iter().map(Self::from_slot_class).collect()
    }

    /// Derive the primary [`GpuClassSpec`] from a [`HostProbe`]'s `gpu_classes`, preferring
    /// whole-card entries when both whole-card and MIG slots are present.
    ///
    /// Returns `None` when `probe.gpu_classes` is empty (including CPU-only hosts and legacy
    /// probes that report only `gpu_count`).
    pub fn primary_from_probe(probe: &HostProbe) -> Option<Self> {
        if probe.gpu_classes.is_empty() {
            return None;
        }
        let chosen = probe
            .gpu_classes
            .iter()
            .find(|s| s.class.mig_profile.is_empty())
            .unwrap_or(&probe.gpu_classes[0]);
        Some(Self::from_slot_class(chosen))
    }

    /// Returns `true` when `slot` matches this [`GpuClassSpec`]'s model, count, and
    /// checkpointability.
    pub fn matches_slot_class(&self, slot: &GpuSlotClass) -> bool {
        let slot_checkpointable = slot.class.mig_profile.is_empty();
        if self.checkpoint_supported && !slot_checkpointable {
            return false;
        }
        if slot.count < self.count {
            return false;
        }
        gpu_spec_model_matches(&slot.model, &slot.class.mig_profile, &self.model)
    }
}

fn gpu_spec_model_matches(advertised_model: &str, mig_profile: &str, expected: &str) -> bool {
    let expected_tokens: Vec<String> = split_gpu_tokens(expected);
    if expected_tokens.is_empty() {
        return false;
    }
    let mut adv_tokens: Vec<String> = split_gpu_tokens(advertised_model);
    if !mig_profile.is_empty() {
        adv_tokens.extend(split_gpu_tokens(mig_profile));
    }
    expected_tokens
        .iter()
        .all(|et| adv_tokens.iter().any(|at| at == et))
}

fn split_gpu_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

/// Pool-independent hardware compatibility profile (architecture, KVM, and GPU class).
///
/// Decoupled from [`CapacityPool`] so [`JobTier::Spot`] workloads can spill over from
/// reclaimable spot capacity onto hardware-compatible on-demand workers when spot capacity
/// is exhausted, while still enforcing strict arch/KVM/GPU compatibility.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct HardwareProfile {
    pub arch: HostArch,
    pub requires_kvm: bool,
    pub gpu: Option<GpuClassSpec>,
}

impl HardwareProfile {
    pub fn new(arch: HostArch, requires_kvm: bool, gpu: Option<GpuClassSpec>) -> Self {
        Self {
            arch,
            requires_kvm,
            gpu,
        }
    }

    /// Build a [`HardwareProfile`] from a [`HostProbe`] when GPU class information is
    /// unambiguous (CPU-only host with `gpu_count == 0`, or GPU host with populated
    /// `probe.gpu_classes`). Returns `None` for legacy GPU probes with `gpu_count > 0` and
    /// empty `gpu_classes`.
    pub fn from_probe(probe: &HostProbe) -> Option<Self> {
        if !probe.gpu_classes.is_empty() {
            return Some(Self::new(
                probe.arch,
                probe.has_kvm,
                GpuClassSpec::primary_from_probe(probe),
            ));
        }
        if probe.gpu_count == 0 {
            return Some(Self::new(probe.arch, probe.has_kvm, None));
        }
        None
    }

    pub fn gpu_count(&self) -> u16 {
        self.gpu.as_ref().map_or(0, |g| g.count)
    }

    /// Returns `true` when `probe` satisfies built-in host guardrails and matches this
    /// hardware profile's architecture, KVM capability, and GPU class/count.
    ///
    /// When `probe.gpu_classes` is populated, validates exact model, slot count, and
    /// checkpointability against [`Self::gpu`]. When `probe.gpu_classes` is empty (legacy
    /// probes), falls back to strict `probe.gpu_count == self.gpu_count()`.
    pub fn matches_probe(&self, probe: &HostProbe) -> bool {
        if check_host_guardrails(probe).is_err()
            || probe.arch != self.arch
            || probe.has_kvm != self.requires_kvm
        {
            return false;
        }
        if !probe.gpu_classes.is_empty() {
            return match &self.gpu {
                Some(spec) => probe
                    .gpu_classes
                    .iter()
                    .any(|slot| spec.matches_slot_class(slot)),
                None => false,
            };
        }
        probe.gpu_count == self.gpu_count()
    }
}

/// Definition of a distinct worker shape class managed independently by the autoscaler.
///
/// The autoscaler enforces strict per-shape-class separation across architecture (`arm64` vs
/// `x86_64`), KVM availability, GPU class/count, and capacity pool (`on-demand` vs `spot`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShapeClassSpec {
    pub id: ShapeClassId,
    pub name: String,
    pub arch: HostArch,
    pub requires_kvm: bool,
    pub gpu: Option<GpuClassSpec>,
    pub pool: CapacityPool,
    pub worker_cpu_millis: u32,
    pub worker_memory_mib: u32,
    /// Expected provider reclaim notice window in milliseconds (`0` for non-reclaimable pools).
    pub default_notice_ms: u32,
    /// Provider instance type / machine family identifier (e.g. `"c7g.4xlarge"`).
    pub instance_type: String,
    pub min_workers: u32,
    pub max_workers: u32,
}

impl ShapeClassSpec {
    /// Number of GPUs per worker (`0` for CPU-only classes).
    pub fn gpu_count(&self) -> u16 {
        self.gpu.as_ref().map_or(0, |g| g.count)
    }

    /// Extract the pool-independent [`HardwareProfile`] for cross-pool compatibility checks.
    pub fn hardware_profile(&self) -> HardwareProfile {
        HardwareProfile {
            arch: self.arch,
            requires_kvm: self.requires_kvm,
            gpu: self.gpu.clone(),
        }
    }

    /// Returns `true` if `probe` strictly matches this shape class and passes built-in host guardrails.
    ///
    /// Strict equality on `arch`, `has_kvm`, `reclaimable`, and `gpu_count` prevents asymmetric
    /// classes (e.g. `arm64+KVM` vs `x86_64+no-KVM`, GPU vs CPU, spot vs on-demand) from cross-matching.
    ///
    /// Limitation: [`HostProbe`] currently reports `gpu_count` without a GPU model string; exact
    /// GPU model and checkpointability matching must also compare [`GpuClassSpec`] / [`HardwareProfile`].
    pub fn matches_probe(&self, probe: &HostProbe) -> bool {
        self.hardware_profile().matches_probe(probe)
            && probe.reclaimable == self.pool.is_reclaimable()
            && probe.total_cpu_millis >= self.worker_cpu_millis
            && probe.total_memory_mib >= self.worker_memory_mib
    }
}

/// Per-shape-class telemetry and queue signals consumed by [`crate::policy::ScalePolicy`].
#[derive(Clone, Debug, PartialEq)]
pub struct ClassSignals {
    pub shape_class: ShapeClassId,
    /// Number of pending jobs queued waiting for capacity in this shape class.
    pub queue_depth: u32,
    /// Optional aggregate CPU demand (in millicores) of queued jobs.
    pub pending_cpu_millis: u64,
    /// Optional aggregate memory demand (in MiB) of queued jobs.
    pub pending_memory_mib: u64,
    /// Refusal count observed in the current sampling window.
    pub refusal_count: u64,
    /// Observed refusal rate (refusals per second).
    pub refusal_rate_per_sec: f64,
    /// Mean CPU utilization across active workers in `[0.0, 1.0]`.
    pub cpu_utilization: f64,
    /// Mean memory utilization across active workers in `[0.0, 1.0]`.
    pub memory_utilization: f64,
    /// Healthy, non-draining workers currently accepting placements.
    pub active_workers: u32,
    /// Workers currently cordoned or draining (excluded from healthy capacity).
    pub draining_workers: u32,
    /// Subset of active workers in reclaimable capacity pools.
    pub reclaimable_workers: u32,
    /// Instances launched by the cloud driver that have not yet joined membership.
    pub pending_launches: u32,
    /// Timestamp (ms) of the last scale-up action for this shape class, if any.
    pub last_scale_up_ms: Option<u64>,
    /// Timestamp (ms) of the last scale-down action for this shape class, if any.
    pub last_scale_down_ms: Option<u64>,
    /// Consecutive sampling ticks where this class has been below the scale-down threshold
    /// with zero queue backlog and zero refusals.
    pub consecutive_low_util_samples: u32,
}

impl ClassSignals {
    /// Construct a zeroed signal snapshot for `shape_class`.
    pub fn empty(shape_class: ShapeClassId) -> Self {
        Self {
            shape_class,
            queue_depth: 0,
            pending_cpu_millis: 0,
            pending_memory_mib: 0,
            refusal_count: 0,
            refusal_rate_per_sec: 0.0,
            cpu_utilization: 0.0,
            memory_utilization: 0.0,
            active_workers: 0,
            draining_workers: 0,
            reclaimable_workers: 0,
            pending_launches: 0,
            last_scale_up_ms: None,
            last_scale_down_ms: None,
            consecutive_low_util_samples: 0,
        }
    }

    /// Maximum of sanitized CPU and memory utilization clamped to `[0.0, 1.0]`.
    pub fn max_utilization(&self) -> f64 {
        let cpu = sanitize_ratio(self.cpu_utilization);
        let mem = sanitize_ratio(self.memory_utilization);
        cpu.max(mem)
    }

    /// Queue `count` replicas of `cpu_millis` / `memory_mib` each as pending demand.
    pub fn add_pending_replicas(&mut self, count: u32, cpu_millis: u32, memory_mib: u32) {
        self.queue_depth = self.queue_depth.saturating_add(count);
        self.pending_cpu_millis = self
            .pending_cpu_millis
            .saturating_add(u64::from(count) * u64::from(cpu_millis));
        self.pending_memory_mib = self
            .pending_memory_mib
            .saturating_add(u64::from(count) * u64::from(memory_mib));
    }

    /// Total effective supply counting healthy active workers plus already-launched pending instances.
    pub fn effective_workers(&self) -> u32 {
        self.active_workers.saturating_add(self.pending_launches)
    }
}

fn sanitize_ratio(v: f64) -> f64 {
    if v.is_nan() || v <= 0.0 {
        0.0
    } else if v >= 1.0 {
        1.0
    } else {
        v
    }
}

/// Complete fleet signal snapshot passed to a pure-function [`crate::policy::ScalePolicy`].
///
/// Uses [`BTreeMap`] keyed by [`ShapeClassId`] so iteration and traces are strictly deterministic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FleetSignals {
    pub timestamp_ms: u64,
    pub specs: BTreeMap<ShapeClassId, ShapeClassSpec>,
    pub classes: BTreeMap<ShapeClassId, ClassSignals>,
}

impl FleetSignals {
    pub fn new(timestamp_ms: u64) -> Self {
        Self {
            timestamp_ms,
            specs: BTreeMap::new(),
            classes: BTreeMap::new(),
        }
    }

    /// Register a shape class specification and its corresponding signals.
    pub fn insert_class(&mut self, spec: ShapeClassSpec, signals: ClassSignals) {
        let id = spec.id;
        self.specs.insert(id, spec);
        self.classes.insert(id, signals);
    }
}

#[cfg(test)]
#[path = "signals_test.rs"]
mod tests;
