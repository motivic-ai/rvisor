//! Add-then-switch schema activation lifecycle and migration audit types (M8 U4).

use crate::error::SnapshotError;

/// Lifecycle phase of an add-then-switch schema feature or column transition
/// (M8 U4, `contracts.md` §9).
///
/// Every non-trivial schema change progresses monotonically across distinct
/// schema epochs:
/// `Added` (dual-write / additive) -> `Switched` (active reader/writer switchover)
/// -> `Retired` (old representation removed).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u8)]
pub enum SchemaPhase {
    /// New column/feature is added and populated alongside the old
    /// representation (dual-write / additive phase).
    Added = 0,
    /// Readers and writers have switched to the new column/feature as the
    /// authoritative representation.
    Switched = 1,
    /// Previous representation has been retired once no live build or
    /// in-flight manifest depends on it.
    Retired = 2,
}

impl SchemaPhase {
    /// Returns `true` iff transitioning directly from `self` to `next` is a
    /// valid single-step monotonic add-then-switch progression
    /// (`Added -> Switched` or `Switched -> Retired`).
    #[inline]
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Added, Self::Switched) | (Self::Switched, Self::Retired)
        )
    }

    /// Validate a direct transition from `self` to `next`, rejecting skips
    /// (such as `Added -> Retired`), duplicates, and downgrades
    /// (`Switched -> Added`, `Retired -> *`).
    pub fn validate_transition(
        self,
        next: Self,
        table_name: &str,
        feature_name: &str,
        epoch: u32,
    ) -> Result<(), SnapshotError> {
        if self.can_transition_to(next) {
            return Ok(());
        }
        Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch: epoch,
            to_epoch: epoch,
            reason: format!(
                "invalid add-then-switch transition for `{feature_name}`: {self:?} -> {next:?} \
                 (must progress monotonically Added -> Switched -> Retired without skipping or downgrading)"
            ),
        })
    }

    /// Returns `true` when the feature is in the dual-write (`Added`) phase.
    #[inline]
    pub const fn is_dual_write(self) -> bool {
        matches!(self, Self::Added)
    }

    /// Returns `true` when the feature is in the switched/active (`Switched`) phase.
    #[inline]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Switched)
    }

    /// Returns `true` when the legacy representation has been retired (`Retired`).
    #[inline]
    pub const fn is_retired(self) -> bool {
        matches!(self, Self::Retired)
    }
}

/// One validated add-then-switch lifecycle transition event recorded for a
/// `(table_name, feature_name)` at a specific `schema_epoch`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaActivationTransition {
    pub table_name: String,
    pub feature_name: String,
    pub epoch: u32,
    pub phase: SchemaPhase,
}

/// Validated monotonic add-then-switch activation state for one
/// `(table_name, feature_name)` pair.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaActivationState {
    pub table_name: String,
    pub feature_name: String,
    pub current_phase: SchemaPhase,
    pub added_epoch: u32,
    pub switched_epoch: Option<u32>,
    pub retired_epoch: Option<u32>,
    pub history: Vec<(u32, SchemaPhase)>,
}

impl SchemaActivationState {
    /// Create a new activation state starting in [`SchemaPhase::Added`] at
    /// `added_epoch`.
    pub fn new(
        table_name: impl Into<String>,
        feature_name: impl Into<String>,
        added_epoch: u32,
    ) -> Self {
        Self {
            table_name: table_name.into(),
            feature_name: feature_name.into(),
            current_phase: SchemaPhase::Added,
            added_epoch,
            switched_epoch: None,
            retired_epoch: None,
            history: vec![(added_epoch, SchemaPhase::Added)],
        }
    }

    /// Advance this activation to `next_phase` at `epoch`, enforcing:
    /// - monotonic single-step phase progression (`Added -> Switched -> Retired`), and
    /// - strictly increasing schema epoch (`epoch > last_epoch`).
    pub fn advance(&mut self, next_phase: SchemaPhase, epoch: u32) -> Result<(), SnapshotError> {
        self.current_phase.validate_transition(
            next_phase,
            &self.table_name,
            &self.feature_name,
            epoch,
        )?;
        let last_epoch = self
            .history
            .last()
            .map(|(e, _)| *e)
            .unwrap_or(self.added_epoch);
        if epoch <= last_epoch {
            return Err(SnapshotError::SchemaUpgradeFailed {
                table_name: self.table_name.clone(),
                from_epoch: last_epoch,
                to_epoch: epoch,
                reason: format!(
                    "add-then-switch transition `{}` ({:?} -> {:?}) requires strictly increasing \
                     schema epoch (previous={last_epoch}, new={epoch})",
                    self.feature_name, self.current_phase, next_phase
                ),
            });
        }
        self.current_phase = next_phase;
        match next_phase {
            SchemaPhase::Added => unreachable!("Added cannot be a target of advance"),
            SchemaPhase::Switched => self.switched_epoch = Some(epoch),
            SchemaPhase::Retired => self.retired_epoch = Some(epoch),
        }
        self.history.push((epoch, next_phase));
        Ok(())
    }

    /// Return the effective [`SchemaPhase`] of this feature at `epoch`, or
    /// `None` if `epoch < self.added_epoch`.
    pub fn phase_at_epoch(&self, epoch: u32) -> Option<SchemaPhase> {
        let mut active: Option<SchemaPhase> = None;
        for &(entry_epoch, phase) in &self.history {
            if entry_epoch <= epoch {
                active = Some(phase);
            } else {
                break;
            }
        }
        active
    }
}

/// Summary of one hop in a planned schema upgrade chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaHopSummary {
    pub from_epoch: u32,
    pub to_epoch: u32,
    pub has_target_schema: bool,
    pub target_schema_digest: Option<u64>,
}

/// Ordered roll-forward upgrade plan and add-then-switch lifecycle report for
/// a single table from `from_epoch` to `target_epoch`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaActivationPlan {
    pub table_name: String,
    pub from_epoch: u32,
    pub target_epoch: u32,
    pub hops: Vec<SchemaHopSummary>,
    /// All add-then-switch transitions for `table_name` whose epoch falls in
    /// `(from_epoch, target_epoch]`, ordered by `(epoch, feature_name)`.
    pub transitions_in_range: Vec<SchemaActivationTransition>,
    /// Features in [`SchemaPhase::Added`] (dual-write) at `target_epoch`.
    pub dual_write_features: Vec<String>,
    /// Features in [`SchemaPhase::Switched`] (active) at `target_epoch`.
    pub active_features: Vec<String>,
    /// Features in [`SchemaPhase::Retired`] at `target_epoch`.
    pub retired_features: Vec<String>,
}

impl SchemaActivationPlan {
    /// Number of registered upgrade hops in this plan (`0` when `from_epoch == target_epoch`).
    #[inline]
    pub fn step_count(&self) -> usize {
        self.hops.len()
    }

    /// Returns `true` when no upgrade hops are needed (`from_epoch == target_epoch`).
    #[inline]
    pub fn is_noop(&self) -> bool {
        self.from_epoch == self.target_epoch
    }
}

/// Aggregate migration audit across one or more tables targeting `target_epoch`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemaMigrationAudit {
    pub target_epoch: u32,
    pub table_plans: Vec<SchemaActivationPlan>,
    pub total_steps: usize,
}

impl SchemaMigrationAudit {
    /// Look up the [`SchemaActivationPlan`] for `table_name`.
    pub fn table_plan(&self, table_name: &str) -> Option<&SchemaActivationPlan> {
        self.table_plans.iter().find(|p| p.table_name == table_name)
    }

    /// All `(table_name, feature_name)` pairs in dual-write (`Added`) phase at `target_epoch`.
    pub fn all_dual_write_features(&self) -> Vec<(&str, &str)> {
        self.table_plans
            .iter()
            .flat_map(|p| {
                p.dual_write_features
                    .iter()
                    .map(move |f| (p.table_name.as_str(), f.as_str()))
            })
            .collect()
    }

    /// All `(table_name, feature_name)` pairs in active (`Switched`) phase at `target_epoch`.
    pub fn all_active_features(&self) -> Vec<(&str, &str)> {
        self.table_plans
            .iter()
            .flat_map(|p| {
                p.active_features
                    .iter()
                    .map(move |f| (p.table_name.as_str(), f.as_str()))
            })
            .collect()
    }

    /// All `(table_name, feature_name)` pairs in retired (`Retired`) phase at `target_epoch`.
    pub fn all_retired_features(&self) -> Vec<(&str, &str)> {
        self.table_plans
            .iter()
            .flat_map(|p| {
                p.retired_features
                    .iter()
                    .map(move |f| (p.table_name.as_str(), f.as_str()))
            })
            .collect()
    }
}
