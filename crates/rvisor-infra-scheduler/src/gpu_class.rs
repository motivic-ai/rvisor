//! GPU slot class interning and placement requirement matching for `rvisor-infra-scheduler`.
//!
//! Workers joining at [`rvisor_protocol::PROTOCOL_VERSION`] (or replicated via
//! `rvisor-infra-membership`) advertise their assignable GPU slots as [`GpuSlotClass`] entries
//! on [`rvisor_protocol::HostProbe::gpu_classes`]. This module interns [`GpuClass`] values into
//! compact [`GpuClassId`] handles stored alongside [`crate::WorkerTable`] and provides
//! deterministic matching against [`GpuClassRequirement`] (model/kind, minimum VRAM MiB,
//! MIG profile vs whole card, exact class for restore, checkpointability, and slot count).

use std::collections::HashMap;

use rvisor_protocol::{
    GpuClass, GpuRequirement, GpuSlotClass, HostProbe, JobSchedulingConstraints,
};

/// Compact interned identifier for a canonical [`GpuClass`] within a scheduler shard.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct GpuClassId(pub u32);

/// Per-worker GPU slot inventory entry referencing an interned [`GpuClassId`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerGpuSlot {
    pub class_id: GpuClassId,
    /// Driver-reported display model string for this worker's slot class.
    pub model: String,
    /// Number of assignable slots of this class on the worker.
    pub count: u16,
}

/// Interner mapping canonical [`GpuClass`] descriptors to compact [`GpuClassId`] handles.
#[derive(Clone, Debug, Default)]
pub struct GpuClassInterner {
    classes: Vec<GpuClass>,
    class_to_id: HashMap<GpuClass, GpuClassId>,
}

impl GpuClassInterner {
    /// Create an empty [`GpuClassInterner`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Intern `class`, returning its existing [`GpuClassId`] or allocating a new one.
    pub fn intern(&mut self, class: &GpuClass) -> GpuClassId {
        if let Some(&id) = self.class_to_id.get(class) {
            return id;
        }
        let id = GpuClassId(
            u32::try_from(self.classes.len()).expect("interned GpuClass count fits in u32"),
        );
        self.classes.push(class.clone());
        self.class_to_id.insert(class.clone(), id);
        id
    }

    /// Resolve an interned [`GpuClassId`] back to its [`GpuClass`].
    #[inline]
    pub fn get(&self, id: GpuClassId) -> Option<&GpuClass> {
        self.classes.get(id.0 as usize)
    }

    /// Look up the [`GpuClassId`] for `class` without inserting.
    #[inline]
    pub fn id_of(&self, class: &GpuClass) -> Option<GpuClassId> {
        self.class_to_id.get(class).copied()
    }

    /// Number of distinct [`GpuClass`] entries interned so far.
    #[inline]
    pub fn len(&self) -> usize {
        self.classes.len()
    }

    /// Returns `true` when no GPU classes have been interned yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }
}

/// Returns `true` if a [`GpuClass`] supports GPU checkpoint/restore.
///
/// Whole-card compute GPUs (`mig_profile.is_empty()`) are checkpointable; MIG slices
/// (`!mig_profile.is_empty()`) are non-checkpointable.
#[inline]
pub fn is_gpu_slot_checkpointable(class: &GpuClass) -> bool {
    class.mig_profile.is_empty()
}

pub use rvisor_protocol::gpu_model_matches;

/// Scheduler GPU placement requirement matched against a worker's [`HostProbe::gpu_classes`]
/// (or legacy [`HostProbe::gpu_count`] when no class-specific constraint is requested).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuClassRequirement {
    /// Required GPU model/kind (e.g. `"H100"`, `"NVIDIA H100 80GB HBM3"`, `"L4"`).
    pub model: Option<String>,
    /// Minimum VRAM per GPU slot in MiB.
    pub min_memory_mib: u32,
    /// Required MIG profile (`None` = any; `Some("")` = whole card only; `Some("1g.10gb")` = exact MIG slice).
    pub mig_profile: Option<String>,
    /// Exact [`GpuClass`] match (e.g. for GPU snapshot restore).
    pub exact_class: Option<GpuClass>,
    /// Require checkpointable GPU slots (rejects MIG slices where `!mig_profile.is_empty()`).
    pub require_checkpointable: bool,
    /// Minimum number of matching slots required (`0` = no GPU required).
    pub count: u16,
}

impl GpuClassRequirement {
    /// Construct a count-only GPU requirement (matches any GPU class or legacy `gpu_count`).
    pub fn count_only(count: u16) -> Self {
        Self {
            count,
            ..Self::default()
        }
    }

    /// Construct from a protocol [`GpuRequirement`] (`kind` + `count`).
    pub fn from_gpu_requirement(req: &GpuRequirement) -> Self {
        Self {
            model: Some(req.kind.clone()),
            count: req.count,
            ..Self::default()
        }
    }

    /// Extract a [`GpuClassRequirement`] from [`JobSchedulingConstraints::gpu`], if present.
    pub fn from_constraints(constraints: &JobSchedulingConstraints) -> Option<Self> {
        constraints.gpu.as_ref().map(Self::from_gpu_requirement)
    }

    /// Require a specific exact [`GpuClass`] (e.g. GPU snapshot restore).
    pub fn exact(class: GpuClass, count: u16) -> Self {
        Self {
            exact_class: Some(class),
            count,
            ..Self::default()
        }
    }

    /// Set minimum VRAM per slot in MiB.
    pub fn with_min_memory_mib(mut self, min_memory_mib: u32) -> Self {
        self.min_memory_mib = min_memory_mib;
        self
    }

    /// Restrict to a specific MIG profile (`""` for whole-card slots only).
    pub fn with_mig_profile(mut self, mig_profile: impl Into<String>) -> Self {
        self.mig_profile = Some(mig_profile.into());
        self
    }

    /// Restrict to whole-card GPU slots only (`mig_profile == ""`).
    pub fn whole_card_only(mut self) -> Self {
        self.mig_profile = Some(String::new());
        self
    }

    /// Require checkpointable GPU slots (rejects MIG slices).
    pub fn with_require_checkpointable(mut self, require: bool) -> Self {
        self.require_checkpointable = require;
        self
    }

    /// Returns `true` if this requirement only constrains slot count (no model, VRAM, MIG,
    /// exact class, or checkpointability constraint).
    pub fn is_count_only(&self) -> bool {
        self.model.is_none()
            && self.min_memory_mib == 0
            && self.mig_profile.is_none()
            && self.exact_class.is_none()
            && !self.require_checkpointable
    }

    /// Evaluate whether a single GPU slot class satisfies this requirement.
    pub fn matches_slot(&self, class: &GpuClass, slot_model: &str, slot_count: u16) -> bool {
        if self.count == 0 {
            return true;
        }
        if slot_count < self.count {
            return false;
        }
        if let Some(ref exact) = self.exact_class
            && class != exact
        {
            return false;
        }
        if self.require_checkpointable && !is_gpu_slot_checkpointable(class) {
            return false;
        }
        if class.memory_mib < self.min_memory_mib {
            return false;
        }
        if let Some(ref req_mig) = self.mig_profile
            && class.mig_profile != *req_mig
        {
            return false;
        }
        if let Some(ref req_model) = self.model
            && !gpu_model_matches(slot_model, req_model)
        {
            return false;
        }
        true
    }

    /// Evaluate whether a worker's advertised `gpu_classes` (with fallback to `gpu_count` for
    /// count-only requirements when `gpu_classes` is empty) satisfies this requirement.
    pub fn matches_inventory(&self, gpu_count: u16, gpu_classes: &[GpuSlotClass]) -> bool {
        if self.count == 0 {
            return true;
        }
        if !gpu_classes.is_empty() {
            return gpu_classes
                .iter()
                .any(|slot| self.matches_slot(&slot.class, &slot.model, slot.count));
        }
        self.is_count_only() && gpu_count >= self.count
    }

    /// Convenience wrapper over [`HostProbe`].
    pub fn matches_probe(&self, probe: &HostProbe) -> bool {
        self.matches_inventory(probe.gpu_count, &probe.gpu_classes)
    }
}

#[cfg(test)]
#[path = "gpu_class_test.rs"]
mod tests;
