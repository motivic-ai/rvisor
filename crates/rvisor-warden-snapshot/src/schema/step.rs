//! Row views, composable multi-hop schema steps, and step adapters.

use std::sync::Arc;

use rvisor_kernel_table::{
    ColumnDescriptor, ColumnUpgradePlan, PersistError, SourceRowView, TableSchemaDescriptor,
    TableSchemaUpgrade,
};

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
    pub(super) fn from_table_row(row: &'a SourceRowView<'a>) -> Self {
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

    pub(super) fn from_slices(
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
pub(super) struct StepAsTableUpgrade {
    pub(super) step: Arc<dyn MultiHopSchemaStep>,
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
pub(super) struct ArcTableUpgrade(pub(super) Arc<dyn TableSchemaUpgrade + Send + Sync>);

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
