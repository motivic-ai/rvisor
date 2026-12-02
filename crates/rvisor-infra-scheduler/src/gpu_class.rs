//! GPU slot class interning and placement requirement matching for `rvisor-infra-scheduler`.
//!
//! Workers joining at [`rvisor_protocol::JOIN_GPU_CLASSES_VERSION`] (or replicated via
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

/// Token-based case-insensitive GPU model matcher.
///
/// Splits both `advertised_model` and `requested_kind` on non-alphanumeric separators
/// (`' '`, `'-'`, `'_'`, `'/'`, etc.) and checks that every requested token appears as an
/// exact token in `advertised_model`. This matches `"H100"` or `"H100-80GB"` against
/// `"NVIDIA H100 80GB HBM3"` while preventing false positives such as `"A10"` matching
/// `"NVIDIA A100-SXM4-80GB"` or `"L4"` matching `"NVIDIA L40S"`.
pub fn gpu_model_matches(advertised_model: &str, requested_kind: &str) -> bool {
    let req_tokens: Vec<String> = split_model_tokens(requested_kind);
    if req_tokens.is_empty() {
        return false;
    }
    let adv_tokens: Vec<String> = split_model_tokens(advertised_model);
    if adv_tokens.is_empty() {
        return false;
    }
    req_tokens
        .iter()
        .all(|rt| adv_tokens.iter().any(|at| at == rt))
}

fn split_model_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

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
mod tests {
    use super::*;

    fn h100_whole(count: u16) -> GpuSlotClass {
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 81_920,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count,
        }
    }

    fn h100_mig_1g10gb(count: u16) -> GpuSlotClass {
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 10_240,
                driver_version: "580.105.08".into(),
                mig_profile: "1g.10gb".into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count,
        }
    }

    fn l4_whole(count: u16) -> GpuSlotClass {
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x27b8,
                memory_mib: 23_034,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA L4".into(),
            count,
        }
    }

    #[test]
    fn interner_deduplicates_identical_classes() {
        let mut interner = GpuClassInterner::new();
        assert!(interner.is_empty());

        let c1 = h100_whole(4).class;
        let c2 = h100_mig_1g10gb(7).class;
        let id1 = interner.intern(&c1);
        let id1_again = interner.intern(&c1);
        let id2 = interner.intern(&c2);

        assert_eq!(id1, id1_again);
        assert_ne!(id1, id2);
        assert_eq!(interner.len(), 2);
        assert_eq!(interner.get(id1), Some(&c1));
        assert_eq!(interner.get(id2), Some(&c2));
        assert_eq!(interner.id_of(&c1), Some(id1));
    }

    #[test]
    fn gpu_model_token_matching_avoids_false_positives() {
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "H100"));
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "h100-80gb"));
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "nvidia-h100"));
        assert!(gpu_model_matches("NVIDIA L4", "L4"));
        assert!(!gpu_model_matches("NVIDIA L40S", "L4"));
        assert!(!gpu_model_matches("NVIDIA A100-SXM4-80GB", "A10"));
        assert!(gpu_model_matches("NVIDIA A100-SXM4-80GB", "A100"));
        assert!(!gpu_model_matches("NVIDIA H100 80GB HBM3", ""));
    }

    #[test]
    fn requirement_matching_handles_whole_card_mig_vram_checkpoint_and_legacy_count() {
        let slots = vec![h100_mig_1g10gb(7), h100_whole(2)];

        // Whole-card H100 with checkpointing & >= 80 GiB VRAM matches.
        let req_whole = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
            kind: "H100".into(),
            count: 2,
        })
        .with_min_memory_mib(80_000)
        .whole_card_only()
        .with_require_checkpointable(true);
        assert!(req_whole.matches_inventory(3, &slots));

        // Asking for 3 whole cards fails (only 2 whole cards available, even though 7 MIG slices exist).
        let mut req_3_whole = req_whole.clone();
        req_3_whole.count = 3;
        assert!(!req_3_whole.matches_inventory(3, &slots));

        // Asking for MIG 1g.10gb x 4 succeeds when checkpointability is not required.
        let req_mig = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
            kind: "H100".into(),
            count: 4,
        })
        .with_mig_profile("1g.10gb");
        assert!(req_mig.matches_inventory(3, &slots));

        // MIG slices are non-checkpointable.
        assert!(
            !req_mig
                .clone()
                .with_require_checkpointable(true)
                .matches_inventory(3, &slots)
        );

        // L4 does not match H100 worker.
        let req_l4 = GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
            kind: "L4".into(),
            count: 1,
        });
        assert!(!req_l4.matches_inventory(3, &slots));
        assert!(req_l4.matches_inventory(1, &[l4_whole(1)]));

        // Legacy worker (empty gpu_classes, gpu_count = 4):
        // - count-only requirement succeeds
        assert!(GpuClassRequirement::count_only(4).matches_inventory(4, &[]));
        assert!(!GpuClassRequirement::count_only(5).matches_inventory(4, &[]));
        // - model-specific requirement fails when gpu_classes is empty
        assert!(!req_l4.matches_inventory(4, &[]));
        // - non-GPU requirement always matches
        assert!(GpuClassRequirement::count_only(0).matches_inventory(0, &[]));
    }

    #[test]
    fn exact_class_requirement_matches_only_identical_class_and_rejects_legacy() {
        let mut h100_old_driver = h100_whole(4);
        h100_old_driver.class.driver_version = "570.124.06".into();
        let mut h100_half_vram = h100_whole(4);
        h100_half_vram.class.memory_mib = 40_960;

        let target = h100_whole(4).class;
        let req = GpuClassRequirement::exact(target.clone(), 2);
        assert!(!req.is_count_only());
        assert!(!req.require_checkpointable);

        assert!(req.matches_inventory(4, &[h100_whole(2)]));
        assert!(!req.matches_inventory(4, &[h100_whole(1), h100_whole(1)]));
        assert!(!req.matches_inventory(4, &[h100_whole(1), h100_mig_1g10gb(7)]));
        assert!(!req.matches_inventory(4, &[h100_old_driver]));
        assert!(!req.matches_inventory(4, &[h100_half_vram]));
        assert!(!req.matches_inventory(4, &[h100_mig_1g10gb(7)]));
        assert!(!req.matches_inventory(4, &[]));

        let mig_req = GpuClassRequirement::exact(h100_mig_1g10gb(1).class, 4);
        assert!(mig_req.matches_inventory(1, &[h100_mig_1g10gb(7)]));
        assert!(!mig_req.matches_inventory(4, &[h100_whole(4)]));
    }
}
