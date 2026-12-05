//! Structured MIG card inventory, proportional host-share budgeting, and card-affinity
//! packing for Wave 4 scheduling.

pub mod budget;
pub mod geometry;

pub use budget::{
    HostResources, JobGroupMigBudget, MigBudgetError, MigPlacementDecision, MigPlacementRequest,
    ProportionalHostShare, select_mig_card_for_units, select_whole_card,
};
pub use geometry::{MigProfileSpec, NVIDIA_PCI_VENDOR_ID, infer_max_mig_units, parse_mig_profile};

use std::collections::{BTreeMap, BTreeSet};

use crate::inventory::{GpuSlotDetail, NvidiaGpu, NvidiaHost};
use crate::nvidia::GpuUuid;
use crate::scrub::GpuSlotKey;

/// Operating mode of a physical GPU with respect to MIG partitioning.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MigCardMode {
    /// Card does not support MIG (`max_mig_units == None`).
    NotMigCapable,
    /// MIG-capable card currently unpartitioned and offered as a whole GPU.
    WholeCard,
    /// Card currently partitioned into one or more complete MIG slices.
    Sliced,
    /// Card has incomplete/orphan MIG capabilities or MIG mode enabled with zero
    /// usable slices (fail-closed: neither whole-GPU nor MIG-schedulable).
    IncompleteMig,
    /// Card is excluded or missing a valid UUID / mismatched with driver details.
    Excluded,
}

/// Geometry and occupancy record for one configured MIG slice on a card.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigSliceGeometry {
    pub host_minor: u32,
    pub gi_id: u32,
    pub ci_id: u32,
    pub slot_key: Option<GpuSlotKey>,
    /// Parsed MIG profile (from [`GpuSlotDetail::mig_profile`]), if supplied and valid.
    pub profile: Option<MigProfileSpec>,
    /// Base MIG slice units consumed by this slice (`0` when `profile` is unknown).
    pub units: u16,
    /// Memory in MiB reported by [`GpuSlotDetail::memory_mib`] (or `0` if unsupplied).
    pub memory_mib: u32,
    /// Whether this slice is currently leased/occupied by a sandbox.
    pub occupied: bool,
}

/// Structured per-card MIG capacity, slice geometry, occupancy, and free-unit view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigCardInventory {
    pub host_minor: u32,
    pub bus_location: String,
    pub model: String,
    pub uuid: Option<GpuUuid>,
    pub pci_vendor_id: Option<u16>,
    pub pci_device_id: Option<u16>,
    pub mode: MigCardMode,
    /// Maximum base MIG slice units on this card (e.g. `Some(7)` on H100/A100,
    /// `Some(4)` on A30, `None` on non-MIG GPUs).
    pub max_mig_units: Option<u16>,
    /// Configured MIG slices on this card, sorted deterministically by `(gi_id, ci_id)`.
    pub slices: Vec<MigSliceGeometry>,
    /// Total base MIG units configured across all slices with known geometry.
    pub configured_units: u16,
    /// Base MIG units currently occupied by running/assigned sandboxes.
    pub occupied_units: u16,
    /// Base MIG units of configured slices that are currently unoccupied (immediately schedulable).
    pub free_configured_units: u16,
    /// Unpartitioned capacity units remaining on the card (`max_mig_units - configured_units`).
    pub unallocated_capacity_units: u16,
    /// Total remaining MIG units (`max_mig_units - occupied_units`), including both
    /// free configured slices and unpartitioned capacity.
    pub total_remaining_units: u16,
    /// Whether this whole card is currently occupied (meaningful for whole-card modes).
    pub whole_card_occupied: bool,
    /// `true` if any configured slice is missing a valid MIG profile/unit count or
    /// configured units exceed `max_mig_units` (causes budget/packing callers to fail closed).
    pub has_unknown_slice_geometry: bool,
}

/// Optional worker-supplied inputs enriching procfs/sysfs MIG inventory with driver
/// profile details, live slot occupancy, and explicit per-card `max_mig_units` overrides.
#[derive(Clone, Debug)]
pub struct MigInventoryQuery<'a> {
    /// Worker-reported slot details (supplying `mig_profile` and `memory_mib` per `(minor, gi_id)`).
    pub slot_details: &'a [GpuSlotDetail],
    /// Currently occupied whole-GPU and MIG slots (e.g. from `GpuScrubManager` / worker leases).
    pub occupied_slots: &'a BTreeSet<GpuSlotKey>,
    /// Optional per-minor override for `max_mig_units` (for future GPUs or direct NVML queries).
    pub max_mig_units_overrides: &'a BTreeMap<u32, u16>,
}

/// Host-wide structured MIG inventory across all discovered NVIDIA GPUs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostMigInventory {
    pub driver_version: String,
    pub cards: Vec<MigCardInventory>,
}

impl HostMigInventory {
    /// Returns the card inventory for `host_minor`, if present.
    #[must_use]
    pub fn card(&self, host_minor: u32) -> Option<&MigCardInventory> {
        self.cards.iter().find(|c| c.host_minor == host_minor)
    }

    /// Number of non-excluded physical GPUs on this host (denominator for per-card host share).
    #[must_use]
    pub fn schedulable_card_count(&self) -> u16 {
        self.cards
            .iter()
            .filter(|c| c.mode != MigCardMode::Excluded)
            .count()
            .min(usize::from(u16::MAX)) as u16
    }

    /// Total free configured MIG units across all currently sliced cards with known geometry.
    #[must_use]
    pub fn total_free_configured_mig_units(&self) -> u32 {
        self.cards
            .iter()
            .filter(|c| c.mode == MigCardMode::Sliced && !c.has_unknown_slice_geometry)
            .map(|c| u32::from(c.free_configured_units))
            .sum()
    }

    /// Selects the best card for a MIG placement request using card-affinity packing
    /// (already-sliced cards with fewest free units first, preserving whole-GPU cards).
    pub fn select_mig_card(
        &self,
        req: MigPlacementRequest,
    ) -> Result<Option<MigPlacementDecision>, MigBudgetError> {
        select_mig_card_for_units(&self.cards, req)
    }

    /// Selects an unoccupied whole GPU card for `exclusive_gpu` / `sensitive` / whole-card jobs.
    #[must_use]
    pub fn select_whole_card(&self) -> Option<u32> {
        select_whole_card(&self.cards)
    }
}

impl NvidiaGpu {
    /// Returns the inferred maximum base MIG slice units for this card (e.g. `Some(7)`
    /// on H100/A100/H200/B200, `Some(4)` on A30, `None` on non-MIG GPUs).
    #[must_use]
    pub fn max_mig_units(&self) -> Option<u16> {
        infer_max_mig_units(self.pci_vendor_id, self.pci_device_id, &self.model)
    }

    /// Builds the structured per-card MIG inventory for this GPU.
    #[must_use]
    pub fn mig_card_inventory(
        &self,
        query: &MigInventoryQuery<'_>,
        mig_mode_enabled_without_slices: bool,
        driver_mismatch: bool,
    ) -> MigCardInventory {
        let minor = self.device.minor;
        let max_mig_units = query
            .max_mig_units_overrides
            .get(&minor)
            .copied()
            .filter(|&u| u > 0)
            .or_else(|| self.max_mig_units());

        let whole_slot = self.uuid.map(|u| GpuSlotKey::whole_gpu(minor, u));
        let whole_card_occupied = whole_slot
            .as_ref()
            .is_some_and(|slot| query.occupied_slots.contains(slot));

        if self.excluded || driver_mismatch || self.uuid.is_none() {
            return MigCardInventory {
                host_minor: minor,
                bus_location: self.bus_location.clone(),
                model: self.model.clone(),
                uuid: self.uuid,
                pci_vendor_id: self.pci_vendor_id,
                pci_device_id: self.pci_device_id,
                mode: MigCardMode::Excluded,
                max_mig_units,
                slices: Vec::new(),
                configured_units: 0,
                occupied_units: 0,
                free_configured_units: 0,
                unallocated_capacity_units: 0,
                total_remaining_units: 0,
                whole_card_occupied,
                has_unknown_slice_geometry: false,
            };
        }

        if !self.mig_slots.is_empty() {
            let mut slices = Vec::with_capacity(self.mig_slots.len());
            let mut seen_gi_ids = BTreeSet::new();
            let mut configured_units = 0u16;
            let mut occupied_units = 0u16;
            let mut free_configured_units = 0u16;
            let mut has_unknown_slice_geometry = max_mig_units.is_none();

            for slot in &self.mig_slots {
                let is_first_ci_in_gi = seen_gi_ids.insert(slot.gi_id);
                if !is_first_ci_in_gi {
                    // Multiple CIs sharing one GI cannot be budgeted independently from
                    // GI-level `GpuSlotDetail`; fail closed on geometry budgeting.
                    has_unknown_slice_geometry = true;
                }
                let slot_key = self
                    .uuid
                    .map(|u| GpuSlotKey::mig_slice(minor, u, slot.gi_id, slot.ci_id));
                let detail = query
                    .slot_details
                    .iter()
                    .find(|d| d.host_minor == minor && d.mig_gi_id == Some(slot.gi_id));
                let profile = detail.and_then(|d| parse_mig_profile(&d.mig_profile));
                let units = profile.as_ref().map_or(0, |p| p.units);
                let memory_mib = detail.map_or(0, |d| d.memory_mib);
                let occupied = slot_key
                    .as_ref()
                    .is_some_and(|k| query.occupied_slots.contains(k));

                if units == 0 {
                    has_unknown_slice_geometry = true;
                } else if is_first_ci_in_gi {
                    configured_units = configured_units.saturating_add(units);
                    if occupied {
                        occupied_units = occupied_units.saturating_add(units);
                    } else {
                        free_configured_units = free_configured_units.saturating_add(units);
                    }
                }

                slices.push(MigSliceGeometry {
                    host_minor: minor,
                    gi_id: slot.gi_id,
                    ci_id: slot.ci_id,
                    slot_key,
                    profile,
                    units,
                    memory_mib,
                    occupied,
                });
            }

            if let Some(max_u) = max_mig_units
                && configured_units > max_u
            {
                has_unknown_slice_geometry = true;
            }

            let unallocated_capacity_units =
                max_mig_units.map_or(0, |max_u| max_u.saturating_sub(configured_units));
            let total_remaining_units =
                max_mig_units.map_or(0, |max_u| max_u.saturating_sub(occupied_units));

            return MigCardInventory {
                host_minor: minor,
                bus_location: self.bus_location.clone(),
                model: self.model.clone(),
                uuid: self.uuid,
                pci_vendor_id: self.pci_vendor_id,
                pci_device_id: self.pci_device_id,
                mode: MigCardMode::Sliced,
                max_mig_units,
                slices,
                configured_units,
                occupied_units,
                free_configured_units,
                unallocated_capacity_units,
                total_remaining_units,
                whole_card_occupied: false,
                has_unknown_slice_geometry,
            };
        }

        if self.has_mig_instance_caps() || mig_mode_enabled_without_slices {
            return MigCardInventory {
                host_minor: minor,
                bus_location: self.bus_location.clone(),
                model: self.model.clone(),
                uuid: self.uuid,
                pci_vendor_id: self.pci_vendor_id,
                pci_device_id: self.pci_device_id,
                mode: MigCardMode::IncompleteMig,
                max_mig_units,
                slices: Vec::new(),
                configured_units: 0,
                occupied_units: 0,
                free_configured_units: 0,
                unallocated_capacity_units: max_mig_units.unwrap_or(0),
                total_remaining_units: max_mig_units.unwrap_or(0),
                whole_card_occupied,
                has_unknown_slice_geometry: true,
            };
        }

        let mode = if max_mig_units.is_some() {
            MigCardMode::WholeCard
        } else {
            MigCardMode::NotMigCapable
        };
        let capacity = if whole_card_occupied {
            0
        } else {
            max_mig_units.unwrap_or(0)
        };
        let occupied_units = if whole_card_occupied {
            max_mig_units.unwrap_or(0)
        } else {
            0
        };

        MigCardInventory {
            host_minor: minor,
            bus_location: self.bus_location.clone(),
            model: self.model.clone(),
            uuid: self.uuid,
            pci_vendor_id: self.pci_vendor_id,
            pci_device_id: self.pci_device_id,
            mode,
            max_mig_units,
            slices: Vec::new(),
            configured_units: 0,
            occupied_units,
            free_configured_units: 0,
            unallocated_capacity_units: capacity,
            total_remaining_units: capacity,
            whole_card_occupied,
            has_unknown_slice_geometry: false,
        }
    }
}

impl NvidiaHost {
    /// Builds the structured host-wide MIG inventory across all discovered GPUs,
    /// combining procfs/sysfs capability discovery, driver MIG-mode checks (on Linux),
    /// worker-supplied MIG profile details, and live slot occupancy.
    #[must_use]
    pub fn mig_inventory(&self, query: &MigInventoryQuery<'_>) -> HostMigInventory {
        let cards = self
            .gpus
            .iter()
            .map(|gpu| {
                let (mig_mode_without_slices, mismatch) = self.mig_driver_flags(gpu.device.minor);
                gpu.mig_card_inventory(query, mig_mode_without_slices, mismatch)
            })
            .collect();
        HostMigInventory {
            driver_version: self.driver_version.clone(),
            cards,
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
