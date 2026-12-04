//! Schema upgrade hooks for `rvisor-warden-snapshot` (`S1` / `X1`).

use std::collections::HashMap;

use super::{ColumnDescriptor, PersistError, TableSchemaDescriptor};

pub(crate) struct SourceChunkCol<'a> {
    pub(crate) elem_size: usize,
    pub(crate) elem_stride: usize,
    pub(crate) bytes: &'a [u8],
}

/// Zero-allocation view of one source row's serialized bytes across all source
/// persisted columns, passed to [`TableSchemaUpgrade::transform_row`].
pub struct SourceRowView<'a> {
    source_schema: &'a TableSchemaDescriptor,
    row_index: u32,
    generation: u32,
    cols: &'a [SourceChunkCol<'a>],
    slot_in_chunk: usize,
}

impl<'a> SourceRowView<'a> {
    pub(crate) fn new(
        source_schema: &'a TableSchemaDescriptor,
        row_index: u32,
        generation: u32,
        cols: &'a [SourceChunkCol<'a>],
        slot_in_chunk: usize,
    ) -> Self {
        Self {
            source_schema,
            row_index,
            generation,
            cols,
            slot_in_chunk,
        }
    }

    /// Global row index (`(chunk_idx << chunk_shift) + slot_in_chunk`).
    #[inline]
    pub fn row_index(&self) -> u32 {
        self.row_index
    }

    /// Raw generation word from `Header[row_index]` (odd = live, even = free).
    #[inline]
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Returns `true` if this row is live (odd generation).
    #[inline]
    pub fn is_live(&self) -> bool {
        (self.generation & 1) == 1
    }

    /// Schema descriptor of the snapshot being upgraded from.
    #[inline]
    pub fn source_schema(&self) -> &'a TableSchemaDescriptor {
        self.source_schema
    }

    /// Serialized row bytes (`len == source_schema.columns[idx].elem_size`) for
    /// source column `source_col_idx`.
    #[inline]
    pub fn column_bytes(&self, source_col_idx: usize) -> Option<&'a [u8]> {
        let col = self.cols.get(source_col_idx)?;
        let start = self.slot_in_chunk.checked_mul(col.elem_stride)?;
        let end = start.checked_add(col.elem_size)?;
        col.bytes.get(start..end)
    }

    /// Serialized row bytes for the source persisted column named `name`.
    #[inline]
    pub fn column_bytes_by_name(&self, name: &str) -> Option<&'a [u8]> {
        let idx = self.source_schema.column_index_by_name(name)?;
        self.column_bytes(idx)
    }
}

/// Strategy for restoring one target persisted column during a schema upgrade.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ColumnUpgradePlan {
    /// Map or copy directly from source column `source_col_idx` (must match
    /// `kind`, `elem_size`, and `elem_stride`). Eligible for zero-copy
    /// `Host::map_readonly_private` in [`crate::Table::restore_mapped_base_with_upgrade`].
    DirectFromSource { source_col_idx: usize },
    /// Initialize every slot of this newly added column to deterministic zeros.
    ZeroDefault,
    /// Invoke [`TableSchemaUpgrade::transform_row`] for every live slot (free
    /// slots remain zero-initialized) to produce the target column's row bytes.
    TransformRow,
}

/// Upgrade hook implemented by `rvisor-warden-snapshot` (`S1`) to inspect an
/// older snapshot's [`TableSchemaDescriptor`] and migrate/transform columns
/// into a newer target table schema during restore.
pub trait TableSchemaUpgrade {
    /// Produce one [`ColumnUpgradePlan`] per target persisted column in
    /// `target.columns` order, or return an error to reject the upgrade.
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError>;

    /// Populate target column `target_col` for one live row from `source_row`.
    ///
    /// Called only for columns whose plan is [`ColumnUpgradePlan::TransformRow`].
    /// `dst` is pre-zeroed and has exact length `target_col.elem_size as usize`.
    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let _ = (target_col_idx, target_col, source_row, dst);
        Ok(())
    }
}

/// Built-in schema upgrade policy supporting additive zero-defaulted columns
/// (and optionally ignoring unknown/dropped source columns for canary rollback).
///
/// - Requires matching `kind_id` and `chunk_shift`.
/// - When `allow_drop_unknown_columns == false` (default), requires
///   `source.schema_version <= target.schema_version` and every source column to
///   exist in `target` with matching `(kind, elem_size, elem_stride)`.
/// - When `allow_drop_unknown_columns == true`, unknown source columns are
///   safely ignored (enabling canary rollback per Hazard O:D11.7).
/// - Any target column absent from `source` receives
///   [`ColumnUpgradePlan::ZeroDefault`], while unchanged columns use
///   [`ColumnUpgradePlan::DirectFromSource`] (keeping zero-copy `MAP_PRIVATE`!).
#[derive(Copy, Clone, Debug, Default)]
pub struct AdditiveZeroUpgrade {
    pub allow_drop_unknown_columns: bool,
}

impl AdditiveZeroUpgrade {
    pub const fn new() -> Self {
        Self {
            allow_drop_unknown_columns: false,
        }
    }

    pub const fn with_drop_unknown_columns(mut self, allow: bool) -> Self {
        self.allow_drop_unknown_columns = allow;
        self
    }
}

impl TableSchemaUpgrade for AdditiveZeroUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        if source.kind_id != target.kind_id {
            return Err(PersistError::KindMismatch {
                expected: target.kind_id,
                found: source.kind_id,
            });
        }
        if source.chunk_shift != target.chunk_shift {
            return Err(PersistError::ChunkShiftMismatch {
                expected: target.chunk_shift,
                found: source.chunk_shift,
            });
        }
        if !self.allow_drop_unknown_columns && source.schema_version > target.schema_version {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: "downgrade not allowed without allow_drop_unknown_columns".to_owned(),
            });
        }

        let mut source_by_name: HashMap<&str, usize> = HashMap::with_capacity(source.columns.len());
        for (idx, col) in source.columns.iter().enumerate() {
            source_by_name.insert(col.name.as_str(), idx);
        }

        if !self.allow_drop_unknown_columns {
            for src_col in &source.columns {
                if target.column_by_name(&src_col.name).is_none() {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "source column `{}` missing from target schema",
                            src_col.name
                        ),
                    });
                }
            }
        }

        let mut plans = Vec::with_capacity(target.columns.len());
        for dst_col in &target.columns {
            if let Some(&src_idx) = source_by_name.get(dst_col.name.as_str()) {
                let src_col = &source.columns[src_idx];
                if src_col.kind != dst_col.kind
                    || src_col.elem_size != dst_col.elem_size
                    || src_col.elem_stride != dst_col.elem_stride
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "column `{}` layout changed (kind/size/stride mismatch); \
                             supply a custom TableSchemaUpgrade",
                            dst_col.name
                        ),
                    });
                }
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }
}
