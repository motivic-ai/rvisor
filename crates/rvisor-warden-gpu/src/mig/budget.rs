//! Proportional MIG host-share entitlement math, pooled `same_host` `JobGroup`
//! MIG budgets, and card-affinity MIG packing selection.
//!
//! Enforces the Wave 4 proportional MIG scheduling invariant:
//! - **Single sandbox (hard proportional cap):** requesting `k` base MIG units on a
//!   card with `max_mig_units` (e.g. `7` on H100/A100, `4` on A30) hard-caps CPU,
//!   RAM, NVMe, and network at `<= k / max_mig_units` of that card's proportional
//!   share of the host (`host_resources / host_gpu_count`). Because integer floor
//!   division satisfies `sum(floor(R * k_i / (G * M))) <= floor(R / G)` whenever
//!   `sum(k_i) <= M`, slices can never strand each other and host resources are
//!   never oversubscribed.
//! - **Pooled `same_host` `JobGroup` MIG budget:** claiming `K` total MIG units
//!   across a `same_host` `JobGroup` entitles the group to `K / max_mig_units` of a
//!   card's proportional host share, freely distributable across the group's
//!   sandboxes as long as the sum of every resource stays within the group budget.
//! - **Card affinity:** pack MIG workloads onto already-sliced cards with the fewest
//!   free units first (preserving whole-GPU cards); `exclusive_gpu` and `sensitive`
//!   workloads require whole cards and never share a sliced GPU.

use std::fmt;

use super::{MigCardInventory, MigCardMode};

/// Allocatable non-GPU host resources shared proportionally across physical GPUs.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostResources {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub nvme_bytes: u64,
    pub net_egress_bps: u64,
}

impl HostResources {
    /// Checked element-wise addition of two resource vectors.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            cpu_millicores: self.cpu_millicores.checked_add(other.cpu_millicores)?,
            memory_bytes: self.memory_bytes.checked_add(other.memory_bytes)?,
            nvme_bytes: self.nvme_bytes.checked_add(other.nvme_bytes)?,
            net_egress_bps: self.net_egress_bps.checked_add(other.net_egress_bps)?,
        })
    }

    /// Computes the exact integer floor proportional share:
    /// `floor(resource * claimed_units / (host_gpu_count * max_mig_units))`.
    fn proportional_floor(
        self,
        claimed_units: u32,
        max_mig_units: u16,
        host_gpu_count: u16,
    ) -> Self {
        let num = u128::from(claimed_units);
        let denom = u128::from(host_gpu_count) * u128::from(max_mig_units);
        let scale = |v: u64| -> u64 { ((u128::from(v) * num) / denom) as u64 };
        Self {
            cpu_millicores: scale(self.cpu_millicores),
            memory_bytes: scale(self.memory_bytes),
            nvme_bytes: scale(self.nvme_bytes),
            net_egress_bps: scale(self.net_egress_bps),
        }
    }

    /// Validates that `self` (requested resources) stays within `limit` on every dimension.
    pub fn check_within(self, limit: Self) -> Result<(), MigBudgetError> {
        if self.cpu_millicores > limit.cpu_millicores {
            return Err(MigBudgetError::CpuCapExceeded {
                requested: self.cpu_millicores,
                limit: limit.cpu_millicores,
            });
        }
        if self.memory_bytes > limit.memory_bytes {
            return Err(MigBudgetError::MemoryCapExceeded {
                requested: self.memory_bytes,
                limit: limit.memory_bytes,
            });
        }
        if self.nvme_bytes > limit.nvme_bytes {
            return Err(MigBudgetError::NvmeCapExceeded {
                requested: self.nvme_bytes,
                limit: limit.nvme_bytes,
            });
        }
        if self.net_egress_bps > limit.net_egress_bps {
            return Err(MigBudgetError::NetworkCapExceeded {
                requested: self.net_egress_bps,
                limit: limit.net_egress_bps,
            });
        }
        Ok(())
    }
}

/// Errors returned when validating proportional MIG host-share entitlements or budgets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MigBudgetError {
    /// Physical host GPU count must be non-zero.
    InvalidHostGpuCount,
    /// Card `max_mig_units` must be non-zero.
    InvalidMaxMigUnits,
    /// Requested MIG units must be within `1..=max_allowed_units`.
    InvalidMigUnits { requested: u32, max_allowed: u32 },
    /// CPU request exceeds the proportional MIG host-share cap.
    CpuCapExceeded { requested: u64, limit: u64 },
    /// Memory request exceeds the proportional MIG host-share cap.
    MemoryCapExceeded { requested: u64, limit: u64 },
    /// NVMe storage request exceeds the proportional MIG host-share cap.
    NvmeCapExceeded { requested: u64, limit: u64 },
    /// Network egress request exceeds the proportional MIG host-share cap.
    NetworkCapExceeded { requested: u64, limit: u64 },
    /// Resource sum across sandboxes overflowed `u64`.
    ResourceOverflow,
    /// `exclusive_gpu` or `sensitive` sandboxes cannot share a MIG-sliced card.
    ExclusiveOrSensitiveRequiresWholeCard,
}

impl fmt::Display for MigBudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHostGpuCount => write!(f, "host GPU count must be >= 1"),
            Self::InvalidMaxMigUnits => write!(f, "card max_mig_units must be >= 1"),
            Self::InvalidMigUnits {
                requested,
                max_allowed,
            } => write!(
                f,
                "invalid MIG units {requested}: must be in 1..={max_allowed}"
            ),
            Self::CpuCapExceeded { requested, limit } => {
                write!(
                    f,
                    "CPU request {requested} mCPU exceeds MIG cap {limit} mCPU"
                )
            }
            Self::MemoryCapExceeded { requested, limit } => {
                write!(f, "memory request {requested} B exceeds MIG cap {limit} B")
            }
            Self::NvmeCapExceeded { requested, limit } => {
                write!(f, "NVMe request {requested} B exceeds MIG cap {limit} B")
            }
            Self::NetworkCapExceeded { requested, limit } => {
                write!(
                    f,
                    "network egress request {requested} B/s exceeds MIG cap {limit} B/s"
                )
            }
            Self::ResourceOverflow => write!(f, "pooled MIG JobGroup resource sum overflowed u64"),
            Self::ExclusiveOrSensitiveRequiresWholeCard => {
                write!(
                    f,
                    "exclusive_gpu / sensitive workloads require whole-card isolation"
                )
            }
        }
    }
}

impl std::error::Error for MigBudgetError {}

/// Single-sandbox hard proportional host-share cap (`k / max_mig_units` of one card's
/// share of the host).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ProportionalHostShare {
    pub host_gpu_count: u16,
    pub max_mig_units: u16,
    pub claimed_units: u16,
    pub cap: HostResources,
}

impl ProportionalHostShare {
    /// Computes the hard proportional host-share cap for a single sandbox requesting
    /// `claimed_units` (`k`) on a card with `max_mig_units` in a host with `host_gpu_count` GPUs.
    pub fn for_single_sandbox(
        host_resources: HostResources,
        host_gpu_count: u16,
        max_mig_units: u16,
        claimed_units: u16,
    ) -> Result<Self, MigBudgetError> {
        if host_gpu_count == 0 {
            return Err(MigBudgetError::InvalidHostGpuCount);
        }
        if max_mig_units == 0 {
            return Err(MigBudgetError::InvalidMaxMigUnits);
        }
        if claimed_units == 0 || claimed_units > max_mig_units {
            return Err(MigBudgetError::InvalidMigUnits {
                requested: u32::from(claimed_units),
                max_allowed: u32::from(max_mig_units),
            });
        }
        let cap = host_resources.proportional_floor(
            u32::from(claimed_units),
            max_mig_units,
            host_gpu_count,
        );
        Ok(Self {
            host_gpu_count,
            max_mig_units,
            claimed_units,
            cap,
        })
    }

    /// Validates that `requested` fits within this sandbox's hard proportional cap.
    pub fn validate(&self, requested: HostResources) -> Result<(), MigBudgetError> {
        requested.check_within(self.cap)
    }
}

/// Pooled `same_host` `JobGroup` MIG budget (`K / max_mig_units` of one card's
/// proportional share of the host, freely distributed across member sandboxes).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobGroupMigBudget {
    pub host_gpu_count: u16,
    pub max_mig_units: u16,
    pub total_claimed_units: u32,
    pub total_budget: HostResources,
}

impl JobGroupMigBudget {
    /// Computes the pooled host-share budget for a `same_host` `JobGroup` claiming
    /// `total_claimed_units` (`K`) MIG units across a host of `host_gpu_count` GPUs
    /// of `max_mig_units` each.
    pub fn new(
        host_resources: HostResources,
        host_gpu_count: u16,
        max_mig_units: u16,
        total_claimed_units: u32,
    ) -> Result<Self, MigBudgetError> {
        if host_gpu_count == 0 {
            return Err(MigBudgetError::InvalidHostGpuCount);
        }
        if max_mig_units == 0 {
            return Err(MigBudgetError::InvalidMaxMigUnits);
        }
        let max_host_units = u32::from(host_gpu_count) * u32::from(max_mig_units);
        if total_claimed_units == 0 || total_claimed_units > max_host_units {
            return Err(MigBudgetError::InvalidMigUnits {
                requested: total_claimed_units,
                max_allowed: max_host_units,
            });
        }
        let total_budget =
            host_resources.proportional_floor(total_claimed_units, max_mig_units, host_gpu_count);
        Ok(Self {
            host_gpu_count,
            max_mig_units,
            total_claimed_units,
            total_budget,
        })
    }

    /// Validates that the sum of member sandbox resource requests fits inside the
    /// pooled `JobGroup` budget (allowing arbitrary skew between individual members).
    pub fn validate_members(
        &self,
        member_requests: &[HostResources],
    ) -> Result<HostResources, MigBudgetError> {
        let mut sum = HostResources::default();
        for &req in member_requests {
            sum = sum
                .checked_add(req)
                .ok_or(MigBudgetError::ResourceOverflow)?;
        }
        sum.check_within(self.total_budget)?;
        Ok(sum)
    }
}

/// Request parameters for MIG card-affinity placement selection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MigPlacementRequest {
    /// Base MIG slice units requested (`k`).
    pub requested_units: u16,
    /// When `true`, workload requires whole-card isolation (cannot share a MIG card).
    pub exclusive_gpu: bool,
    /// When `true`, workload is sensitive and requires whole-card isolation + HBM scrub.
    pub sensitive: bool,
    /// When `true`, allows using unallocated capacity on an already-sliced card
    /// (for workers that dynamically create MIG slices on demand).
    pub allow_dynamic_slice_creation: bool,
    /// When `true`, allows partitioning an unoccupied whole MIG-capable card only
    /// when no already-sliced card can satisfy `requested_units`.
    pub allow_slicing_whole_card: bool,
    /// When `true` (and `allow_dynamic_slice_creation == false`), requires at least
    /// one individual unoccupied configured slice with `slice.units >= requested_units`
    /// (single-sandbox placement) rather than matching aggregate free units across
    /// multiple smaller slices (pooled `same_host` `JobGroup` placement).
    pub require_single_fitting_slice: bool,
}

/// Placement choice returned by [`select_mig_card_for_units`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MigPlacementDecision {
    pub host_minor: u32,
    /// `true` if the card was already in [`MigCardMode::Sliced`]; `false` if a fresh
    /// whole card would need to be sliced.
    pub packed_on_existing_sliced_card: bool,
    /// Free units available on the chosen card prior to this placement.
    pub available_units_before: u16,
}

/// Selects the best physical card on a host for a MIG placement request, packing
/// onto already-sliced cards with the fewest free units first while preserving
/// whole-GPU cards.
///
/// Refuses immediately with [`MigBudgetError::ExclusiveOrSensitiveRequiresWholeCard`]
/// if `req.exclusive_gpu` or `req.sensitive` is set (callers should use
/// [`select_whole_card`] instead).
pub fn select_mig_card_for_units(
    cards: &[MigCardInventory],
    req: MigPlacementRequest,
) -> Result<Option<MigPlacementDecision>, MigBudgetError> {
    if req.exclusive_gpu || req.sensitive {
        return Err(MigBudgetError::ExclusiveOrSensitiveRequiresWholeCard);
    }
    if req.requested_units == 0 {
        return Err(MigBudgetError::InvalidMigUnits {
            requested: 0,
            max_allowed: u32::from(u16::MAX),
        });
    }

    // 1. Prefer already-sliced cards with known geometry and FEWEST free units >= k
    //    (tightest fit first, deterministic tie-break by lowest host_minor).
    let best_sliced = cards
        .iter()
        .filter(|card| {
            card.mode == MigCardMode::Sliced
                && !card.has_unknown_slice_geometry
                && card.max_mig_units.is_some()
        })
        .filter_map(|card| {
            let avail = if req.allow_dynamic_slice_creation {
                card.total_remaining_units
            } else {
                if req.require_single_fitting_slice
                    && !card
                        .slices
                        .iter()
                        .any(|s| !s.occupied && s.units >= req.requested_units)
                {
                    return None;
                }
                card.free_configured_units
            };
            (avail >= req.requested_units).then_some((avail, card.host_minor))
        })
        .min();

    if let Some((avail, host_minor)) = best_sliced {
        return Ok(Some(MigPlacementDecision {
            host_minor,
            packed_on_existing_sliced_card: true,
            available_units_before: avail,
        }));
    }

    // 2. Only fall back to slicing an unoccupied whole MIG-capable card if allowed.
    if !req.allow_slicing_whole_card {
        return Ok(None);
    }

    let best_whole = cards
        .iter()
        .filter(|card| card.mode == MigCardMode::WholeCard && !card.whole_card_occupied)
        .filter_map(|card| {
            let max_units = card.max_mig_units?;
            (max_units >= req.requested_units).then_some((max_units, card.host_minor))
        })
        .min();

    Ok(best_whole.map(|(avail, host_minor)| MigPlacementDecision {
        host_minor,
        packed_on_existing_sliced_card: false,
        available_units_before: avail,
    }))
}

/// Selects an unoccupied whole GPU card (for `exclusive_gpu=True`, `sensitive=True`,
/// or whole-GPU jobs), never picking a sliced, incomplete-MIG, or excluded card.
///
/// Prefers non-MIG-capable whole cards first (preserving MIG-capable cards for future
/// slicing when mixed on a host), then lowest `host_minor`.
#[must_use]
pub fn select_whole_card(cards: &[MigCardInventory]) -> Option<u32> {
    cards
        .iter()
        .filter(|card| {
            matches!(
                card.mode,
                MigCardMode::WholeCard | MigCardMode::NotMigCapable
            ) && !card.whole_card_occupied
        })
        .map(|card| (card.mode == MigCardMode::WholeCard, card.host_minor))
        .min()
        .map(|(_, minor)| minor)
}
