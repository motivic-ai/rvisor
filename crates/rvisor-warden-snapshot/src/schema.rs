#![forbid(unsafe_code)]

//! Schema upgrade registry, multi-hop migration chaining, build compatibility
//! enforcement, and deterministic table schema digesting (Package S1).
//!
//! Wraps `rvisor-kernel-table`'s [`TableSchemaUpgrade`] and
//! [`AdditiveZeroUpgrade`] hooks, allowing upgrades to be registered per
//! `(table_name, from_schema_epoch)` and chained cleanly across multiple epochs
//! (`v1 -> v2 -> v3`) while preserving zero-copy `DirectFromSource` mapping for
//! unchanged columns.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use rvisor_kernel_table::{
    AdditiveZeroUpgrade, ColumnDescriptor, ColumnUpgradePlan, PersistError, SourceRowView,
    TableSchemaDescriptor, TableSchemaUpgrade,
};

use crate::error::SnapshotError;

/// Compute a deterministic 64-bit FNV-1a digest over a table's persisted schema
/// descriptor (used in [`crate::TableImageRef::schema_digest`]).
pub fn table_schema_digest(schema: &TableSchemaDescriptor) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut h = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
    };

    feed(&schema.kind_id.to_le_bytes());
    feed(&(schema.kind_name.len() as u32).to_le_bytes());
    feed(schema.kind_name.as_bytes());
    feed(&schema.schema_version.to_le_bytes());
    feed(&schema.chunk_shift.to_le_bytes());
    feed_column(&mut feed, &schema.header);
    feed(&(schema.columns.len() as u32).to_le_bytes());
    for col in &schema.columns {
        feed_column(&mut feed, col);
    }

    if h == 0 { 1 } else { h }
}

fn feed_column(feed: &mut impl FnMut(&[u8]), col: &ColumnDescriptor) {
    feed(&col.column_id.to_le_bytes());
    feed(&(col.name.len() as u32).to_le_bytes());
    feed(col.name.as_bytes());
    feed(&[col.kind as u8]);
    feed(&col.elem_size.to_le_bytes());
    feed(&col.elem_stride.to_le_bytes());
    feed(&col.schema_version.to_le_bytes());
    feed(&[u8::from(col.persisted), u8::from(col.direct_map_compatible)]);
}

/// Public row view used by [`MultiHopSchemaStep`] so arbitrary multi-hop chains
/// (`v1 -> v2 -> v3`) can transform rows through intermediate schemas without
/// allocating intermediate tables.
pub struct MigrationRowView<'a> {
    source_schema: &'a TableSchemaDescriptor,
    row_index: u32,
    generation: u32,
    cols: Vec<&'a [u8]>,
}

impl<'a> MigrationRowView<'a> {
    fn from_table_row(row: &'a SourceRowView<'a>) -> Self {
        let source_schema = row.source_schema();
        let mut cols = Vec::with_capacity(source_schema.columns.len());
        for idx in 0..source_schema.columns.len() {
            cols.push(row.column_bytes(idx).unwrap_or(&[]));
        }
        Self {
            source_schema,
            row_index: row.row_index(),
            generation: row.generation(),
            cols,
        }
    }

    fn from_slices(
        source_schema: &'a TableSchemaDescriptor,
        row_index: u32,
        generation: u32,
        cols: Vec<&'a [u8]>,
    ) -> Self {
        Self {
            source_schema,
            row_index,
            generation,
            cols,
        }
    }

    #[inline]
    pub fn row_index(&self) -> u32 {
        self.row_index
    }

    #[inline]
    pub fn generation(&self) -> u32 {
        self.generation
    }

    #[inline]
    pub fn is_live(&self) -> bool {
        (self.generation & 1) == 1
    }

    #[inline]
    pub fn source_schema(&self) -> &'a TableSchemaDescriptor {
        self.source_schema
    }

    #[inline]
    pub fn column_bytes(&self, col_idx: usize) -> Option<&'a [u8]> {
        self.cols.get(col_idx).copied()
    }

    #[inline]
    pub fn column_bytes_by_name(&self, name: &str) -> Option<&'a [u8]> {
        let idx = self.source_schema.column_index_by_name(name)?;
        self.column_bytes(idx)
    }
}

/// Composable row-migration step that works both standalone (as a
/// [`TableSchemaUpgrade`]) and inside arbitrary multi-hop upgrade chains
/// (`epoch v1 -> v2 -> v3 -> ...`).
pub trait MultiHopSchemaStep: Send + Sync {
    /// Plan how each column in `target` is populated from `source`.
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError>;

    /// Transform one live row into `dst` (pre-zeroed, exact length
    /// `target_col.elem_size`) for columns planned as
    /// [`ColumnUpgradePlan::TransformRow`].
    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let _ = (target_col_idx, target_col, source_row, dst);
        Ok(())
    }
}

/// Adapter exposing any [`MultiHopSchemaStep`] directly as an S2
/// [`TableSchemaUpgrade`].
struct StepAsTableUpgrade {
    step: Arc<dyn MultiHopSchemaStep>,
}

impl TableSchemaUpgrade for StepAsTableUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        self.step.plan(source, target)
    }

    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let view = MigrationRowView::from_table_row(source_row);
        self.step
            .transform_row(target_col_idx, target_col, &view, dst)
    }
}

/// Adapter exposing an `Arc<dyn TableSchemaUpgrade + Send + Sync>` as a boxed
/// [`TableSchemaUpgrade`].
struct ArcTableUpgrade(Arc<dyn TableSchemaUpgrade + Send + Sync>);

impl TableSchemaUpgrade for ArcTableUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        self.0.plan(source, target)
    }

    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        self.0
            .transform_row(target_col_idx, target_col, source_row, dst)
    }
}

#[derive(Clone)]
pub(crate) enum RegisteredUpgradeKind {
    Direct(Arc<dyn TableSchemaUpgrade + Send + Sync>),
    MultiHop(Arc<dyn MultiHopSchemaStep>),
}

impl RegisteredUpgradeKind {
    pub(crate) fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        match self {
            Self::Direct(u) => u.plan(source, target),
            Self::MultiHop(s) => s.plan(source, target),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RegisteredStep {
    pub(crate) from_epoch: u32,
    pub(crate) to_epoch: u32,
    pub(crate) target_schema: Option<TableSchemaDescriptor>,
    pub(crate) kind: RegisteredUpgradeKind,
}

// ===========================================================================
// U4: Add-then-switch schema activation lifecycle & migration audit
// ===========================================================================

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

/// Registry mapping `(table_name, from_schema_epoch)` to registered schema
/// upgrade steps (supporting single-hop S2 [`TableSchemaUpgrade`],
/// [`AdditiveZeroUpgrade`], and multi-hop chains `v1 -> v2 -> v3`),
/// add-then-switch feature activation states (M8 U4), and `min_build`
/// compatibility enforcement.
#[derive(Default)]
pub struct SchemaRegistry {
    steps: HashMap<(String, u32), RegisteredStep>,
    /// Validated add-then-switch activation lifecycles keyed by
    /// `(table_name, feature_name)`.
    activations: HashMap<(String, String), SchemaActivationState>,
    /// Optional fallback allowing automatic [`AdditiveZeroUpgrade`] when no
    /// explicit step is registered for `(table_name, from_epoch)`.
    fallback_additive_zero: bool,
}

impl SchemaRegistry {
    /// Create an empty [`SchemaRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable automatic [`AdditiveZeroUpgrade`] fallback for
    /// unregistered forward upgrades.
    pub fn with_fallback_additive_zero(mut self, enabled: bool) -> Self {
        self.fallback_additive_zero = enabled;
        self
    }

    /// Enforce `manifest.min_build <= current_build`.
    pub fn check_build_compat(min_build: u32, current_build: u32) -> Result<(), SnapshotError> {
        if min_build > current_build {
            return Err(SnapshotError::IncompatibleBuild {
                required: min_build,
                current: current_build,
            });
        }
        Ok(())
    }

    /// Register an S2 [`TableSchemaUpgrade`] stepping `(table_name, from_epoch)`
    /// directly to `from_epoch + 1`.
    pub fn register(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        upgrade: Box<dyn TableSchemaUpgrade + Send + Sync>,
    ) {
        self.register_step_with_schema(
            table_name,
            from_epoch,
            from_epoch.saturating_add(1),
            None,
            upgrade,
        );
    }

    /// Register an S2 [`TableSchemaUpgrade`] stepping `(table_name, from_epoch)`
    /// to `to_epoch`, with an optional intermediate `target_schema` for multi-hop
    /// chaining.
    pub fn register_step_with_schema(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        upgrade: Box<dyn TableSchemaUpgrade + Send + Sync>,
    ) {
        self.steps.insert(
            (table_name.into(), from_epoch),
            RegisteredStep {
                from_epoch,
                to_epoch,
                target_schema,
                kind: RegisteredUpgradeKind::Direct(Arc::from(upgrade)),
            },
        );
    }

    /// Register a composable [`MultiHopSchemaStep`] stepping
    /// `(table_name, from_epoch)` to `to_epoch`. Provide `target_schema` when
    /// this step sits before another hop in a multi-hop chain (`v1 -> v2 -> v3`).
    pub fn register_multi_hop_step(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        step: Box<dyn MultiHopSchemaStep>,
    ) {
        self.steps.insert(
            (table_name.into(), from_epoch),
            RegisteredStep {
                from_epoch,
                to_epoch,
                target_schema,
                kind: RegisteredUpgradeKind::MultiHop(Arc::from(step)),
            },
        );
    }

    /// Convenience helper registering S2's built-in [`AdditiveZeroUpgrade`] for
    /// `(table_name, from_epoch -> to_epoch)`.
    pub fn register_additive_zero(
        &mut self,
        table_name: impl Into<String>,
        from_epoch: u32,
        to_epoch: u32,
        target_schema: Option<TableSchemaDescriptor>,
        allow_drop_unknown_columns: bool,
    ) {
        let up = AdditiveZeroUpgrade::new().with_drop_unknown_columns(allow_drop_unknown_columns);
        self.register_step_with_schema(
            table_name,
            from_epoch,
            to_epoch,
            target_schema,
            Box::new(up),
        );
    }

    /// Resolve an upgrade plan for `table_name` from `from_epoch` to `to_epoch`.
    ///
    /// - Returns `Ok(None)` when `from_epoch == to_epoch` (exact match).
    /// - Returns `Ok(Some(upgrade))` for a single registered hop OR a composed
    ///   multi-hop chain (`v1 -> v2 -> ... -> to_epoch`).
    /// - Returns [`SnapshotError::SchemaUpgradeMissing`] if no path exists.
    pub fn resolve_upgrade(
        &self,
        table_name: &str,
        from_epoch: u32,
        to_epoch: u32,
    ) -> Result<Option<Box<dyn TableSchemaUpgrade + Send + Sync>>, SnapshotError> {
        if from_epoch == to_epoch {
            return Ok(None);
        }

        let mut chain: Vec<RegisteredStep> = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cursor = from_epoch;

        while cursor != to_epoch {
            if !visited.insert(cursor) {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                    reason: format!("cycle detected at schema epoch {cursor}"),
                });
            }
            let Some(step) = self.steps.get(&(table_name.to_owned(), cursor)) else {
                if chain.is_empty() && self.fallback_additive_zero && from_epoch < to_epoch {
                    return Ok(Some(Box::new(AdditiveZeroUpgrade::new())));
                }
                return Err(SnapshotError::SchemaUpgradeMissing {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                });
            };
            cursor = step.to_epoch;
            chain.push(step.clone());
        }

        if chain.len() == 1 {
            let single = chain.pop().unwrap();
            let boxed: Box<dyn TableSchemaUpgrade + Send + Sync> = match single.kind {
                RegisteredUpgradeKind::Direct(u) => Box::new(ArcTableUpgrade(u)),
                RegisteredUpgradeKind::MultiHop(s) => Box::new(StepAsTableUpgrade { step: s }),
            };
            return Ok(Some(boxed));
        }

        // Validate that every intermediate hop carries its `target_schema`.
        for hop in &chain[..chain.len() - 1] {
            if hop.target_schema.is_none() {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch,
                    reason: format!(
                        "intermediate upgrade step v{} -> v{} is missing target_schema",
                        hop.from_epoch, hop.to_epoch
                    ),
                });
            }
        }

        Ok(Some(Box::new(ChainedTableUpgrade {
            hops: chain,
            cached: RwLock::new(None),
        })))
    }

    // -----------------------------------------------------------------------
    // U4: Add-then-switch activation lifecycle & migration audit
    // -----------------------------------------------------------------------

    /// Enforce roll-forward-only schema compatibility (`contracts.md` §9):
    /// a build at `target_epoch` can load manifests from any `source_epoch <= target_epoch`
    /// via chained upgrade steps, and MUST reject `source_epoch > target_epoch`.
    pub fn check_epoch_roll_forward(
        table_name: &str,
        source_epoch: u32,
        target_epoch: u32,
    ) -> Result<(), SnapshotError> {
        if source_epoch > target_epoch {
            return Err(SnapshotError::SchemaUpgradeFailed {
                table_name: table_name.to_owned(),
                from_epoch: source_epoch,
                to_epoch: target_epoch,
                reason: format!(
                    "roll-forward-only violation: cannot downgrade schema epoch {source_epoch} -> {target_epoch}"
                ),
            });
        }
        Ok(())
    }

    /// Register or advance an add-then-switch lifecycle transition for
    /// `(table_name, feature_name)` at `epoch` (`M8 U4`).
    ///
    /// - The first transition for a `(table_name, feature_name)` MUST be
    ///   [`SchemaPhase::Added`].
    /// - Subsequent transitions MUST progress monotonically one step at a time
    ///   (`Added -> Switched -> Retired`) at strictly increasing `epoch`s.
    /// - Invalid skips (e.g. `Added -> Retired`), downgrades (`Switched -> Added`),
    ///   or non-increasing epochs return [`SnapshotError::SchemaUpgradeFailed`].
    pub fn register_activation(
        &mut self,
        table_name: impl Into<String>,
        feature_name: impl Into<String>,
        epoch: u32,
        phase: SchemaPhase,
    ) -> Result<&SchemaActivationState, SnapshotError> {
        let table = table_name.into();
        let feature = feature_name.into();
        let key = (table.clone(), feature.clone());

        if let Some(existing) = self.activations.get_mut(&key) {
            existing.advance(phase, epoch)?;
        } else {
            if phase != SchemaPhase::Added {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table,
                    from_epoch: epoch,
                    to_epoch: epoch,
                    reason: format!(
                        "initial add-then-switch activation for `{feature}` must start in \
                         SchemaPhase::Added (got {phase:?})"
                    ),
                });
            }
            self.activations.insert(
                key.clone(),
                SchemaActivationState::new(table, feature, epoch),
            );
        }

        Ok(self
            .activations
            .get(&key)
            .expect("activation just inserted or updated"))
    }

    /// Look up the registered add-then-switch activation state for
    /// `(table_name, feature_name)`.
    pub fn activation_state(
        &self,
        table_name: &str,
        feature_name: &str,
    ) -> Option<&SchemaActivationState> {
        self.activations
            .get(&(table_name.to_owned(), feature_name.to_owned()))
    }

    /// Return all registered add-then-switch activation states for `table_name`,
    /// sorted deterministically by `feature_name`.
    pub fn table_activations(&self, table_name: &str) -> Vec<&SchemaActivationState> {
        let mut out: Vec<&SchemaActivationState> = self
            .activations
            .values()
            .filter(|a| a.table_name == table_name)
            .collect();
        out.sort_by(|a, b| a.feature_name.cmp(&b.feature_name));
        out
    }

    /// Compute the exact ordered roll-forward upgrade plan and add-then-switch
    /// lifecycle report for `table_name` from `from_epoch` to `target_epoch`.
    ///
    /// Rejects:
    /// - downgrades (`from_epoch > target_epoch`),
    /// - cycles or non-forward hops (`step.to_epoch <= step.from_epoch`),
    /// - overshooting hops (`step.to_epoch > target_epoch`),
    /// - missing steps / gaps (`SnapshotError::SchemaUpgradeMissing`), and
    /// - intermediate multi-hop steps missing `target_schema`.
    pub fn plan_activation(
        &self,
        table_name: &str,
        from_epoch: u32,
        target_epoch: u32,
    ) -> Result<SchemaActivationPlan, SnapshotError> {
        let chain = self.resolve_roll_forward_chain(table_name, from_epoch, target_epoch)?;

        let hops: Vec<SchemaHopSummary> = chain
            .iter()
            .map(|step| SchemaHopSummary {
                from_epoch: step.from_epoch,
                to_epoch: step.to_epoch,
                has_target_schema: step.target_schema.is_some(),
                target_schema_digest: step.target_schema.as_ref().map(table_schema_digest),
            })
            .collect();

        let mut transitions_in_range = Vec::new();
        let mut dual_write_features = Vec::new();
        let mut active_features = Vec::new();
        let mut retired_features = Vec::new();

        for act in self.table_activations(table_name) {
            for &(t_epoch, phase) in &act.history {
                if t_epoch > from_epoch && t_epoch <= target_epoch {
                    transitions_in_range.push(SchemaActivationTransition {
                        table_name: act.table_name.clone(),
                        feature_name: act.feature_name.clone(),
                        epoch: t_epoch,
                        phase,
                    });
                }
            }
            if let Some(phase) = act.phase_at_epoch(target_epoch) {
                match phase {
                    SchemaPhase::Added => dual_write_features.push(act.feature_name.clone()),
                    SchemaPhase::Switched => active_features.push(act.feature_name.clone()),
                    SchemaPhase::Retired => retired_features.push(act.feature_name.clone()),
                }
            }
        }
        transitions_in_range.sort_by(|a, b| {
            a.epoch
                .cmp(&b.epoch)
                .then_with(|| a.feature_name.cmp(&b.feature_name))
        });

        Ok(SchemaActivationPlan {
            table_name: table_name.to_owned(),
            from_epoch,
            target_epoch,
            hops,
            transitions_in_range,
            dual_write_features,
            active_features,
            retired_features,
        })
    }

    /// Audit a multi-table schema migration targeting `target_epoch`, verifying
    /// roll-forward-only upgrade chains for every `(table_name, from_epoch)` pair.
    pub fn audit_migration(
        &self,
        table_epochs: &[(&str, u32)],
        target_epoch: u32,
    ) -> Result<SchemaMigrationAudit, SnapshotError> {
        let mut table_plans = Vec::with_capacity(table_epochs.len());
        let mut total_steps = 0usize;
        for &(table_name, from_epoch) in table_epochs {
            let plan = self.plan_activation(table_name, from_epoch, target_epoch)?;
            total_steps = total_steps.saturating_add(plan.step_count());
            table_plans.push(plan);
        }
        Ok(SchemaMigrationAudit {
            target_epoch,
            table_plans,
            total_steps,
        })
    }

    /// Resolve a strictly roll-forward upgrade chain (`from_epoch <= target_epoch`)
    /// for `table_name`, rejecting cycles, downgrades, overshoots, gaps, and
    /// intermediate steps missing `target_schema`.
    pub(crate) fn resolve_roll_forward_chain(
        &self,
        table_name: &str,
        from_epoch: u32,
        target_epoch: u32,
    ) -> Result<Vec<RegisteredStep>, SnapshotError> {
        Self::check_epoch_roll_forward(table_name, from_epoch, target_epoch)?;
        if from_epoch == target_epoch {
            return Ok(Vec::new());
        }

        let mut chain: Vec<RegisteredStep> = Vec::new();
        let mut visited: HashSet<u32> = HashSet::new();
        let mut cursor = from_epoch;

        while cursor != target_epoch {
            if !visited.insert(cursor) {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!("cycle detected at schema epoch {cursor}"),
                });
            }
            let Some(step) = self.steps.get(&(table_name.to_owned(), cursor)) else {
                if chain.is_empty() && self.fallback_additive_zero {
                    return Ok(vec![RegisteredStep {
                        from_epoch,
                        to_epoch: target_epoch,
                        target_schema: None,
                        kind: RegisteredUpgradeKind::Direct(Arc::new(AdditiveZeroUpgrade::new())),
                    }]);
                }
                return Err(SnapshotError::SchemaUpgradeMissing {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                });
            };
            if step.to_epoch <= step.from_epoch {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "non-forward registered step v{} -> v{} violates roll-forward-only invariant",
                        step.from_epoch, step.to_epoch
                    ),
                });
            }
            if step.to_epoch > target_epoch {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "registered step v{} -> v{} overshoots target epoch {target_epoch}",
                        step.from_epoch, step.to_epoch
                    ),
                });
            }
            cursor = step.to_epoch;
            chain.push(step.clone());
        }

        // Validate that every intermediate hop carries its `target_schema`.
        for hop in &chain[..chain.len().saturating_sub(1)] {
            if hop.target_schema.is_none() {
                return Err(SnapshotError::SchemaUpgradeFailed {
                    table_name: table_name.to_owned(),
                    from_epoch,
                    to_epoch: target_epoch,
                    reason: format!(
                        "intermediate upgrade step v{} -> v{} is missing target_schema",
                        hop.from_epoch, hop.to_epoch
                    ),
                });
            }
        }

        Ok(chain)
    }
}

/// Prepared offline multi-hop upgrade executor used by `template_upgrade` to
/// materialize upgraded `RVTB0001` table images without instantiating live
/// typed `Table<K>` instances.
pub(crate) struct OfflineChainExecutor {
    hops: Vec<RegisteredStep>,
    schemas: Vec<TableSchemaDescriptor>,
    hop_plans: Vec<Vec<ColumnUpgradePlan>>,
    composed_plan: Vec<ColumnUpgradePlan>,
}

impl OfflineChainExecutor {
    pub(crate) fn prepare(
        hops: Vec<RegisteredStep>,
        source: &TableSchemaDescriptor,
        final_target: &TableSchemaDescriptor,
    ) -> Result<Self, PersistError> {
        let mut schemas = Vec::with_capacity(hops.len() + 1);
        schemas.push(source.clone());
        for hop in &hops[..hops.len().saturating_sub(1)] {
            let inter = hop.target_schema.clone().ok_or_else(|| {
                PersistError::UnsupportedSchemaUpgrade {
                    from_version: hop.from_epoch,
                    to_version: hop.to_epoch,
                    reason: "missing intermediate target_schema in upgrade chain".into(),
                }
            })?;
            schemas.push(inter);
        }
        schemas.push(final_target.clone());

        let mut hop_plans = Vec::with_capacity(hops.len());
        for (i, hop) in hops.iter().enumerate() {
            let src_schema = &schemas[i];
            let dst_schema = &schemas[i + 1];
            let p = hop.kind.plan(src_schema, dst_schema)?;
            if p.len() != dst_schema.columns.len() {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: hop.from_epoch,
                    to_version: hop.to_epoch,
                    reason: "upgrade step returned wrong column plan length".into(),
                });
            }
            for (dst_col_idx, plan) in p.iter().enumerate() {
                match *plan {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        let src_col = src_schema.columns.get(source_col_idx).ok_or_else(|| {
                            PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource source_col_idx {source_col_idx} out of bounds (source has {} columns)",
                                    src_schema.columns.len()
                                ),
                            }
                        })?;
                        let dst_col = &dst_schema.columns[dst_col_idx];
                        if src_col.elem_size != dst_col.elem_size
                            || src_col.elem_stride != dst_col.elem_stride
                        {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource layout mismatch for column `{}` (size {}!={} or stride {}!={})",
                                    dst_col.name,
                                    src_col.elem_size,
                                    dst_col.elem_size,
                                    src_col.elem_stride,
                                    dst_col.elem_stride
                                ),
                            });
                        }
                    }
                    ColumnUpgradePlan::TransformRow => {
                        if matches!(hop.kind, RegisteredUpgradeKind::Direct(_)) {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: "offline template upgrade TransformRow requires register_multi_hop_step"
                                    .into(),
                            });
                        }
                    }
                    ColumnUpgradePlan::ZeroDefault => {}
                }
            }
            hop_plans.push(p);
        }

        // Compose end-to-end column provenance across all hops.
        let mut composed_plan = Vec::with_capacity(final_target.columns.len());
        for final_col in 0..final_target.columns.len() {
            let mut cur_col = final_col;
            let mut result_plan: Option<ColumnUpgradePlan> = None;
            let mut all_direct = true;
            for hop_idx in (0..hop_plans.len()).rev() {
                match hop_plans[hop_idx][cur_col] {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        cur_col = source_col_idx;
                    }
                    ColumnUpgradePlan::ZeroDefault => {
                        all_direct = false;
                        result_plan = Some(ColumnUpgradePlan::ZeroDefault);
                        break;
                    }
                    ColumnUpgradePlan::TransformRow => {
                        all_direct = false;
                        result_plan = Some(ColumnUpgradePlan::TransformRow);
                        break;
                    }
                }
            }
            if all_direct {
                composed_plan.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: cur_col,
                });
            } else {
                composed_plan.push(result_plan.unwrap_or(ColumnUpgradePlan::TransformRow));
            }
        }

        Ok(Self {
            hops,
            schemas,
            hop_plans,
            composed_plan,
        })
    }

    #[inline]
    pub(crate) fn composed_plan(&self) -> &[ColumnUpgradePlan] {
        &self.composed_plan
    }

    /// Transform a single live row through all hops and populate `dst` for
    /// `target_col_idx` (whose `composed_plan` is `TransformRow`).
    pub(crate) fn transform_row(
        &self,
        row_index: u32,
        generation: u32,
        source_cols: &[&[u8]],
        target_col_idx: usize,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let mut current_cols: Vec<Vec<u8>> = source_cols.iter().map(|s| s.to_vec()).collect();

        for (hop_idx, hop) in self.hops.iter().enumerate() {
            let is_last = hop_idx + 1 == self.hops.len();
            let current_schema = &self.schemas[hop_idx];
            let next_schema = &self.schemas[hop_idx + 1];
            let plans = &self.hop_plans[hop_idx];

            if is_last {
                let target_col = &next_schema.columns[target_col_idx];
                match plans[target_col_idx] {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        let src = &current_cols[source_col_idx];
                        dst.copy_from_slice(src);
                    }
                    ColumnUpgradePlan::ZeroDefault => {
                        dst.fill(0);
                    }
                    ColumnUpgradePlan::TransformRow => {
                        let slices: Vec<&[u8]> = current_cols.iter().map(Vec::as_slice).collect();
                        let view = MigrationRowView::from_slices(
                            current_schema,
                            row_index,
                            generation,
                            slices,
                        );
                        match &hop.kind {
                            RegisteredUpgradeKind::MultiHop(step) => {
                                step.transform_row(target_col_idx, target_col, &view, dst)?;
                            }
                            RegisteredUpgradeKind::Direct(_) => {
                                return Err(PersistError::UnsupportedSchemaUpgrade {
                                    from_version: hop.from_epoch,
                                    to_version: hop.to_epoch,
                                    reason: "offline template upgrade TransformRow requires register_multi_hop_step"
                                        .into(),
                                });
                            }
                        }
                    }
                }
                return Ok(());
            }

            let mut next_cols: Vec<Vec<u8>> = Vec::with_capacity(next_schema.columns.len());
            let slices: Vec<&[u8]> = current_cols.iter().map(Vec::as_slice).collect();
            let view = MigrationRowView::from_slices(current_schema, row_index, generation, slices);
            for (c_idx, (col_desc, col_plan)) in next_schema.columns.iter().zip(plans).enumerate() {
                let mut buf = vec![0u8; col_desc.elem_size as usize];
                match *col_plan {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        buf.copy_from_slice(&current_cols[source_col_idx]);
                    }
                    ColumnUpgradePlan::ZeroDefault => {}
                    ColumnUpgradePlan::TransformRow => match &hop.kind {
                        RegisteredUpgradeKind::MultiHop(step) => {
                            step.transform_row(c_idx, col_desc, &view, &mut buf)?;
                        }
                        RegisteredUpgradeKind::Direct(_) => {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: "offline template upgrade TransformRow requires register_multi_hop_step"
                                    .into(),
                            });
                        }
                    },
                }
                next_cols.push(buf);
            }
            current_cols = next_cols;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct CachedChainPlan {
    source_schema: TableSchemaDescriptor,
    schemas: Vec<TableSchemaDescriptor>,
    hop_plans: Vec<Vec<ColumnUpgradePlan>>,
}

/// Composed multi-hop [`TableSchemaUpgrade`] executing `v_0 -> v_1 -> ... -> v_k`
/// in a single pass while preserving zero-copy [`ColumnUpgradePlan::DirectFromSource`]
/// for columns untouched across the entire chain.
struct ChainedTableUpgrade {
    hops: Vec<RegisteredStep>,
    cached: RwLock<Option<Arc<CachedChainPlan>>>,
}

impl ChainedTableUpgrade {
    fn build_schemas(
        &self,
        source: &TableSchemaDescriptor,
        final_target: &TableSchemaDescriptor,
    ) -> Result<Vec<TableSchemaDescriptor>, PersistError> {
        let mut schemas = Vec::with_capacity(self.hops.len() + 1);
        schemas.push(source.clone());
        for hop in &self.hops[..self.hops.len() - 1] {
            let inter = hop.target_schema.clone().ok_or_else(|| {
                PersistError::UnsupportedSchemaUpgrade {
                    from_version: hop.from_epoch,
                    to_version: hop.to_epoch,
                    reason: "missing intermediate target_schema in upgrade chain".into(),
                }
            })?;
            schemas.push(inter);
        }
        schemas.push(final_target.clone());
        Ok(schemas)
    }

    fn compute_hop_plans(
        &self,
        schemas: &[TableSchemaDescriptor],
    ) -> Result<Vec<Vec<ColumnUpgradePlan>>, PersistError> {
        let mut all = Vec::with_capacity(self.hops.len());
        for (i, hop) in self.hops.iter().enumerate() {
            let src_schema =
                schemas
                    .get(i)
                    .ok_or_else(|| PersistError::UnsupportedSchemaUpgrade {
                        from_version: hop.from_epoch,
                        to_version: hop.to_epoch,
                        reason: "upgrade chain missing source schema".into(),
                    })?;
            let dst_schema =
                schemas
                    .get(i + 1)
                    .ok_or_else(|| PersistError::UnsupportedSchemaUpgrade {
                        from_version: hop.from_epoch,
                        to_version: hop.to_epoch,
                        reason: "upgrade chain missing target schema".into(),
                    })?;
            let p = hop.kind.plan(src_schema, dst_schema)?;
            if p.len() != dst_schema.columns.len() {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: hop.from_epoch,
                    to_version: hop.to_epoch,
                    reason: "upgrade step returned wrong column plan length".into(),
                });
            }
            for (dst_col_idx, plan) in p.iter().enumerate() {
                if let ColumnUpgradePlan::DirectFromSource { source_col_idx } = *plan {
                    let src_col = src_schema.columns.get(source_col_idx).ok_or_else(|| {
                        PersistError::UnsupportedSchemaUpgrade {
                            from_version: hop.from_epoch,
                            to_version: hop.to_epoch,
                            reason: format!(
                                "DirectFromSource source_col_idx {source_col_idx} out of bounds (source has {} columns)",
                                src_schema.columns.len()
                            ),
                        }
                    })?;
                    let dst_col = &dst_schema.columns[dst_col_idx];
                    if src_col.elem_size != dst_col.elem_size {
                        return Err(PersistError::UnsupportedSchemaUpgrade {
                            from_version: hop.from_epoch,
                            to_version: hop.to_epoch,
                            reason: format!(
                                "DirectFromSource elem_size mismatch for column `{}` ({} != {})",
                                dst_col.name, src_col.elem_size, dst_col.elem_size
                            ),
                        });
                    }
                }
            }
            all.push(p);
        }
        Ok(all)
    }
}

impl TableSchemaUpgrade for ChainedTableUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let schemas = self.build_schemas(source, target)?;
        let hop_plans = self.compute_hop_plans(&schemas)?;

        // Check that no post-hop-0 `Direct(TableSchemaUpgrade)` step requires `TransformRow`
        // (because `SourceRowView` cannot be constructed for synthesized intermediate rows;
        // multi-hop row transforms should use `register_multi_hop_step`).
        for (i, (hop, plans)) in self.hops.iter().zip(&hop_plans).enumerate() {
            if i > 0
                && matches!(hop.kind, RegisteredUpgradeKind::Direct(_))
                && plans
                    .iter()
                    .any(|p| matches!(p, ColumnUpgradePlan::TransformRow))
            {
                return Err(PersistError::UnsupportedSchemaUpgrade {
                    from_version: hop.from_epoch,
                    to_version: hop.to_epoch,
                    reason: "multi-hop TransformRow after hop 0 requires register_multi_hop_step"
                        .into(),
                });
            }
        }

        let mut composed = Vec::with_capacity(target.columns.len());
        for final_col in 0..target.columns.len() {
            // Trace column provenance backwards through all hops.
            let mut cur_col = final_col;
            let mut result_plan: Option<ColumnUpgradePlan> = None;
            let mut all_direct = true;

            for hop_idx in (0..hop_plans.len()).rev() {
                let hop = &self.hops[hop_idx];
                let plan = hop_plans[hop_idx].get(cur_col).copied().ok_or_else(|| {
                    PersistError::UnsupportedSchemaUpgrade {
                        from_version: hop.from_epoch,
                        to_version: hop.to_epoch,
                        reason: format!(
                            "column index {cur_col} out of bounds for hop plan (len {})",
                            hop_plans[hop_idx].len()
                        ),
                    }
                })?;
                match plan {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        if source_col_idx >= schemas[hop_idx].columns.len() {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource index {source_col_idx} out of bounds"
                                ),
                            });
                        }
                        cur_col = source_col_idx;
                    }
                    ColumnUpgradePlan::ZeroDefault => {
                        all_direct = false;
                        result_plan = Some(ColumnUpgradePlan::ZeroDefault);
                        break;
                    }
                    ColumnUpgradePlan::TransformRow => {
                        all_direct = false;
                        result_plan = Some(ColumnUpgradePlan::TransformRow);
                        break;
                    }
                }
            }

            if all_direct {
                composed.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: cur_col,
                });
            } else {
                composed.push(result_plan.unwrap_or(ColumnUpgradePlan::TransformRow));
            }
        }

        // Cache the real target schema and precomputed hop plans for `transform_row`.
        *self.cached.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(CachedChainPlan {
            source_schema: source.clone(),
            schemas,
            hop_plans,
        }));

        Ok(composed)
    }

    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let source_schema = source_row.source_schema();

        // Use the real target schema and validated hop plans captured by `plan()`.
        // If `transform_row` is invoked directly without `plan()`, require an explicit
        // `target_schema` on the final hop rather than synthesizing a partial fake schema.
        let cached = {
            let cached_guard = self.cached.read().unwrap_or_else(|e| e.into_inner());
            if let Some(ref c) = *cached_guard
                && c.source_schema == *source_schema
            {
                Arc::clone(c)
            } else {
                drop(cached_guard);
                let last_hop =
                    self.hops
                        .last()
                        .ok_or_else(|| PersistError::UnsupportedSchemaUpgrade {
                            from_version: source_schema.schema_version,
                            to_version: source_schema.schema_version,
                            reason: "empty multi-hop upgrade chain".into(),
                        })?;
                let final_target = last_hop.target_schema.as_ref().ok_or_else(|| {
                    PersistError::UnsupportedSchemaUpgrade {
                        from_version: last_hop.from_epoch,
                        to_version: last_hop.to_epoch,
                        reason: "ChainedTableUpgrade::transform_row requires plan() or explicit final target_schema".into(),
                    }
                })?;
                let schemas = self.build_schemas(source_schema, final_target)?;
                let hop_plans = self.compute_hop_plans(&schemas)?;
                Arc::new(CachedChainPlan {
                    source_schema: source_schema.clone(),
                    schemas,
                    hop_plans,
                })
            }
        };
        let (schemas, hop_plans) = (&cached.schemas, &cached.hop_plans);

        let final_schema =
            schemas
                .last()
                .ok_or_else(|| PersistError::UnsupportedSchemaUpgrade {
                    from_version: source_schema.schema_version,
                    to_version: source_schema.schema_version,
                    reason: "upgrade chain missing final target schema".into(),
                })?;
        let final_col_desc = final_schema.columns.get(target_col_idx).ok_or_else(|| {
            PersistError::UnsupportedSchemaUpgrade {
                from_version: source_schema.schema_version,
                to_version: final_schema.schema_version,
                reason: format!(
                    "target_col_idx {target_col_idx} out of bounds for target schema (len {})",
                    final_schema.columns.len()
                ),
            }
        })?;
        if final_col_desc.elem_size != target_col.elem_size
            || dst.len() != (target_col.elem_size as usize)
        {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source_schema.schema_version,
                to_version: final_schema.schema_version,
                reason: format!(
                    "target column `{}` byte width mismatch (schema {}, arg {}, dst {})",
                    target_col.name,
                    final_col_desc.elem_size,
                    target_col.elem_size,
                    dst.len()
                ),
            });
        }

        // Collect all hop-0 source bytes into owned buffers with bounds checks.
        let mut current_cols: Vec<Vec<u8>> = Vec::with_capacity(source_schema.columns.len());
        for i in 0..source_schema.columns.len() {
            let bytes = source_row.column_bytes(i).ok_or_else(|| {
                PersistError::UnsupportedSchemaUpgrade {
                    from_version: source_schema.schema_version,
                    to_version: final_schema.schema_version,
                    reason: format!("source row missing column index {i}"),
                }
            })?;
            current_cols.push(bytes.to_vec());
        }

        for (hop_idx, hop) in self.hops.iter().enumerate() {
            let is_last = hop_idx + 1 == self.hops.len();
            let current_schema = &schemas[hop_idx];
            let next_schema = &schemas[hop_idx + 1];
            let plans = &hop_plans[hop_idx];

            if is_last {
                let col_plan = plans.get(target_col_idx).copied().ok_or_else(|| {
                    PersistError::UnsupportedSchemaUpgrade {
                        from_version: hop.from_epoch,
                        to_version: hop.to_epoch,
                        reason: format!(
                            "target_col_idx {target_col_idx} out of bounds for final hop plan (len {})",
                            plans.len()
                        ),
                    }
                })?;
                match col_plan {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        let src = current_cols.get(source_col_idx).ok_or_else(|| {
                            PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource source_col_idx {source_col_idx} out of bounds (len {})",
                                    current_cols.len()
                                ),
                            }
                        })?;
                        if src.len() != dst.len() {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource byte length mismatch ({} != {})",
                                    src.len(),
                                    dst.len()
                                ),
                            });
                        }
                        dst.copy_from_slice(src);
                    }
                    ColumnUpgradePlan::ZeroDefault => {
                        dst.fill(0);
                    }
                    ColumnUpgradePlan::TransformRow => {
                        let slices: Vec<&[u8]> = current_cols.iter().map(Vec::as_slice).collect();
                        let view = MigrationRowView::from_slices(
                            current_schema,
                            source_row.row_index(),
                            source_row.generation(),
                            slices,
                        );
                        match &hop.kind {
                            RegisteredUpgradeKind::MultiHop(step) => {
                                step.transform_row(target_col_idx, target_col, &view, dst)?;
                            }
                            RegisteredUpgradeKind::Direct(u) if hop_idx == 0 => {
                                u.transform_row(target_col_idx, target_col, source_row, dst)?;
                            }
                            RegisteredUpgradeKind::Direct(_) => {
                                return Err(PersistError::UnsupportedSchemaUpgrade {
                                    from_version: hop.from_epoch,
                                    to_version: hop.to_epoch,
                                    reason: "post-hop-0 Direct TransformRow unsupported".into(),
                                });
                            }
                        }
                    }
                }
                return Ok(());
            }

            let mut next_cols: Vec<Vec<u8>> = Vec::with_capacity(next_schema.columns.len());
            let slices: Vec<&[u8]> = current_cols.iter().map(Vec::as_slice).collect();
            let view = MigrationRowView::from_slices(
                current_schema,
                source_row.row_index(),
                source_row.generation(),
                slices,
            );
            for (c_idx, (col_desc, col_plan)) in next_schema.columns.iter().zip(plans).enumerate() {
                let mut buf = vec![0u8; col_desc.elem_size as usize];
                match *col_plan {
                    ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                        let src = current_cols.get(source_col_idx).ok_or_else(|| {
                            PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource source_col_idx {source_col_idx} out of bounds (len {})",
                                    current_cols.len()
                                ),
                            }
                        })?;
                        if src.len() != buf.len() {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: format!(
                                    "DirectFromSource byte length mismatch ({} != {})",
                                    src.len(),
                                    buf.len()
                                ),
                            });
                        }
                        buf.copy_from_slice(src);
                    }
                    ColumnUpgradePlan::ZeroDefault => {}
                    ColumnUpgradePlan::TransformRow => match &hop.kind {
                        RegisteredUpgradeKind::MultiHop(step) => {
                            step.transform_row(c_idx, col_desc, &view, &mut buf)?;
                        }
                        RegisteredUpgradeKind::Direct(u) if hop_idx == 0 => {
                            u.transform_row(c_idx, col_desc, source_row, &mut buf)?;
                        }
                        RegisteredUpgradeKind::Direct(_) => {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: hop.from_epoch,
                                to_version: hop.to_epoch,
                                reason: "post-hop-0 Direct TransformRow unsupported".into(),
                            });
                        }
                    },
                }
                next_cols.push(buf);
            }
            current_cols = next_cols;
        }

        Ok(())
    }
}
