//! Multi-hop schema upgrade chain executors (live and offline).

use std::sync::{Arc, RwLock};

use rvisor_kernel_table::{
    ColumnDescriptor, ColumnUpgradePlan, PersistError, SourceRowView, TableSchemaDescriptor,
    TableSchemaUpgrade,
};

use super::step::{MigrationRowView, RegisteredStep, RegisteredUpgradeKind};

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
pub(super) struct ChainedTableUpgrade {
    hops: Vec<RegisteredStep>,
    cached: RwLock<Option<Arc<CachedChainPlan>>>,
}

impl ChainedTableUpgrade {
    pub(super) fn new(hops: Vec<RegisteredStep>) -> Self {
        Self {
            hops,
            cached: RwLock::new(None),
        }
    }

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
