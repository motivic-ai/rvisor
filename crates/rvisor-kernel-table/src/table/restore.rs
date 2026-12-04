use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::{HostError, ObjectKind, host};

use crate::persist::{
    BaseChunkPlacement, ChunkFreeState, ColumnUpgradePlan, DeltaChunkMode, ParsedDelta,
    PersistError, SNAPSHOT_PAGE_SIZE, SourceChunkCol, SourceRowView, TableBaseLayout,
    TableSchemaUpgrade, TableSnapshotInfo, checked_align_up, parse_delta,
};
use crate::storage::{RegionGuard, StagedChunk};

use super::config::{ChunkDirEntry, ChunkState, ColumnChunkOps, Header, RETIRED_GEN};
use super::core::Table;

impl<K: ObjectKind> Table<K> {
    pub(super) fn restore_internal(
        &mut self,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError> {
        if !self.is_freshly_empty_exclusive() {
            return Err(PersistError::TargetTableNotEmpty);
        }

        let target_schema = self.schema_descriptor();
        let source_schema = &base_layout.info.schema;

        // 0. Validate `initial_generation` matches the target table.
        if base_layout.info.initial_generation != self.initial_generation {
            return Err(PersistError::InitialGenerationMismatch {
                expected: self.initial_generation,
                found: base_layout.info.initial_generation,
            });
        }

        // 1. Validate schema & construct per-target-column upgrade plans.
        let plans = match upgrade {
            None => {
                target_schema.validate_exact_match(source_schema)?;
                (0..target_schema.columns.len())
                    .map(|i| ColumnUpgradePlan::DirectFromSource { source_col_idx: i })
                    .collect::<Vec<_>>()
            }
            Some(hook) => {
                if source_schema.kind_id != target_schema.kind_id {
                    return Err(PersistError::KindMismatch {
                        expected: target_schema.kind_id,
                        found: source_schema.kind_id,
                    });
                }
                if source_schema.chunk_shift != target_schema.chunk_shift {
                    return Err(PersistError::ChunkShiftMismatch {
                        expected: target_schema.chunk_shift,
                        found: source_schema.chunk_shift,
                    });
                }
                let plans = hook.plan(source_schema, &target_schema)?;
                if plans.len() != target_schema.columns.len() {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source_schema.schema_version,
                        to_version: target_schema.schema_version,
                        reason: format!(
                            "upgrade plan length {} != target column count {}",
                            plans.len(),
                            target_schema.columns.len()
                        ),
                    });
                }
                for (dst_idx, plan) in plans.iter().enumerate() {
                    if let ColumnUpgradePlan::DirectFromSource { source_col_idx } = *plan {
                        let Some(src_col) = source_schema.columns.get(source_col_idx) else {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: source_schema.schema_version,
                                to_version: target_schema.schema_version,
                                reason: format!(
                                    "DirectFromSource index {source_col_idx} out of range"
                                ),
                            });
                        };
                        let dst_col = &target_schema.columns[dst_idx];
                        if src_col.kind != dst_col.kind
                            || src_col.elem_size != dst_col.elem_size
                            || src_col.elem_stride != dst_col.elem_stride
                        {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: source_schema.schema_version,
                                to_version: target_schema.schema_version,
                                reason: format!(
                                    "DirectFromSource column `{}` layout mismatch with source `{}`",
                                    dst_col.name, src_col.name
                                ),
                            });
                        }
                    }
                }
                plans
            }
        };

        // 2. Parse & validate all delta layers and strictly linear parent-digest lineage.
        let mut parsed_deltas: Vec<ParsedDelta<'_>> = Vec::with_capacity(deltas.len());
        let mut prev_digest = base_layout.info.image_digest;
        for delta_bytes in deltas {
            let parsed = parse_delta(delta_bytes)?;
            source_schema.validate_exact_match(&parsed.info.schema)?;
            if parsed.info.initial_generation != self.initial_generation {
                return Err(PersistError::InitialGenerationMismatch {
                    expected: self.initial_generation,
                    found: parsed.info.initial_generation,
                });
            }
            let pd = parsed.info.parent_digest;
            if pd != 0 && pd != prev_digest {
                return Err(PersistError::ParentDigestMismatch {
                    expected: prev_digest,
                    found: pd,
                });
            }
            prev_digest = parsed.info.image_digest;
            parsed_deltas.push(parsed);
        }

        self.fresh_zero_direct.store(0, Ordering::Release);
        let final_info = parsed_deltas
            .last()
            .map(|d| &d.info)
            .unwrap_or(&base_layout.info);
        let final_dir = &final_info.chunk_directory;

        // 3. Pre-validate per-chunk lineage (Present chunk must either descend
        //    unbroken from base or have a ReplaceZeroed delta record).
        let mut chunk_last_replace: Vec<Option<usize>> = vec![None; final_dir.len()];
        for (chunk_idx, final_entry) in final_dir.iter().enumerate() {
            if final_entry.state != ChunkState::Present {
                continue;
            }
            let mut last_replace = None;
            for (d_idx, delta) in parsed_deltas.iter().enumerate() {
                if let Some(cd) = delta.chunk_delta(chunk_idx)
                    && cd.mode == DeltaChunkMode::ReplaceZeroed
                {
                    last_replace = Some(d_idx);
                }
            }
            if let Some(k_last) = last_replace {
                // Ensure chunk was not marked non-Present AFTER `k_last`.
                for delta in &parsed_deltas[k_last + 1..] {
                    if delta
                        .info
                        .chunk_directory
                        .get(chunk_idx)
                        .is_none_or(|e| e.state != ChunkState::Present)
                    {
                        return Err(PersistError::CorruptImage(
                            "Present chunk was Absent in an intermediate delta without subsequent ReplaceZeroed",
                        ));
                    }
                }
                chunk_last_replace[chunk_idx] = Some(k_last);
            } else {
                if base_layout.placement(chunk_idx).is_none() {
                    return Err(PersistError::CorruptImage(
                        "Present chunk has neither base placement nor ReplaceZeroed delta",
                    ));
                }
                for delta in &parsed_deltas {
                    if delta
                        .info
                        .chunk_directory
                        .get(chunk_idx)
                        .is_none_or(|e| e.state != ChunkState::Present)
                    {
                        return Err(PersistError::CorruptImage(
                            "Present chunk was released in an intermediate delta without subsequent ReplaceZeroed",
                        ));
                    }
                }
            }
        }

        // 4. Stage, overlay, transform, and validate EVERY chunk into private,
        //    unshared `StagedChunk` + `StagedRadix` regions BEFORE publishing a
        //    single pointer into any `ChunkedArray` spine or mutating `self`.
        //    On any error or panic (e.g. inside `transform_row` or `read_plain`),
        //    dropping the private `RegionGuard`s releases every staged region
        //    with zero quiescence hazards and zero visibility to concurrent
        //    column readers. Only after every chunk & radix node succeeds does
        //    the infallible commit phase publish lock columns, persisted
        //    columns, and finally `Header` chunks last.
        self.apply_restore_exclusive(
            source,
            base_layout,
            &parsed_deltas,
            &plans,
            &chunk_last_replace,
            upgrade,
        )?;

        Ok(final_info.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_restore_exclusive(
        &mut self,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        parsed_deltas: &[ParsedDelta<'_>],
        plans: &[ColumnUpgradePlan],
        chunk_last_replace: &[Option<usize>],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<(), PersistError> {
        self.fresh_zero_direct.store(0, Ordering::Release);
        let final_info = parsed_deltas
            .last()
            .map(|d| &d.info)
            .unwrap_or(&base_layout.info);
        let final_dir = &final_info.chunk_directory;
        let source_schema = &base_layout.info.schema;
        let host_ps = host().page_size().max(SNAPSHOT_PAGE_SIZE);
        let needs_transform = plans
            .iter()
            .any(|p| matches!(p, ColumnUpgradePlan::TransformRow));

        let (persisted_cols, lock_cols) = {
            let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            let persisted: Vec<Arc<dyn ColumnChunkOps>> = st
                .columns
                .iter()
                .filter(|c| c.descriptor().persisted)
                .cloned()
                .collect();
            let locks: Vec<Arc<dyn ColumnChunkOps>> = st
                .columns
                .iter()
                .filter(|c| !c.descriptor().persisted)
                .cloned()
                .collect();
            (persisted, locks)
        };

        // Private, unshared staged backing regions per column & for `Header`.
        // Dropping these on any error or unwind cleanly releases all staged
        // `HostRegion`s without ever having published a single pointer.
        let mut staged_lock_chunks: Vec<Vec<StagedChunk>> =
            (0..lock_cols.len()).map(|_| Vec::new()).collect();
        let mut staged_col_chunks: Vec<Vec<StagedChunk>> =
            (0..persisted_cols.len()).map(|_| Vec::new()).collect();
        let mut staged_hdr_chunks: Vec<StagedChunk> = Vec::new();
        let mut present_chunk_indices: Vec<usize> = Vec::new();

        let mut new_chunks: Vec<ChunkDirEntry> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_free: Vec<Vec<u32>> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_in_flight: Vec<u32> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_allocated_since_baseline: Vec<bool> = Vec::with_capacity(final_dir.len());

        let mut total_live: i64 = 0;
        let mut total_retired: usize = 0;

        for (chunk_idx, final_entry) in final_dir.iter().enumerate() {
            if (final_entry.gen_floor & 1) != 0 || final_entry.gen_floor > RETIRED_GEN {
                return Err(PersistError::CorruptImage(
                    "invalid gen_floor in final chunk directory",
                ));
            }
            match final_entry.state {
                ChunkState::Absent => {
                    if final_entry.live_count != 0 || final_entry.retired_count != 0 {
                        return Err(PersistError::CorruptImage(
                            "Absent chunk has non-zero live or retired counts",
                        ));
                    }
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Absent,
                        gen_floor: final_entry.gen_floor,
                        live_count: 0,
                        retired_count: 0,
                        dirty: false,
                    });
                    new_chunk_free.push(Vec::new());
                    new_chunk_in_flight.push(0);
                    new_chunk_allocated_since_baseline.push(false);
                }
                ChunkState::Retired => {
                    if final_entry.live_count != 0 || final_entry.retired_count > self.chunk_len {
                        return Err(PersistError::CorruptImage(
                            "Retired chunk has invalid live or retired counts",
                        ));
                    }
                    total_retired = total_retired
                        .checked_add(final_entry.retired_count as usize)
                        .ok_or(PersistError::CorruptImage("retired_total overflow"))?;
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Retired,
                        gen_floor: final_entry.gen_floor,
                        live_count: 0,
                        retired_count: final_entry.retired_count,
                        dirty: false,
                    });
                    new_chunk_free.push(Vec::new());
                    new_chunk_in_flight.push(0);
                    new_chunk_allocated_since_baseline.push(false);
                }
                ChunkState::Releasing => {
                    return Err(PersistError::CorruptImage(
                        "Releasing chunk state cannot appear in snapshot",
                    ));
                }
                ChunkState::Present => {
                    let base_row_u64 = (chunk_idx as u64)
                        .checked_shl(self.chunk_shift)
                        .ok_or(PersistError::CorruptImage("chunk_idx row index overflow"))?;
                    let max_row_u64 = base_row_u64
                        .checked_add((self.chunk_len - 1) as u64)
                        .ok_or(PersistError::CorruptImage("chunk_idx row index overflow"))?;
                    let base_row = u32::try_from(base_row_u64).map_err(|_| {
                        PersistError::CorruptImage("chunk_idx exceeds u32 row space")
                    })?;
                    if u32::try_from(max_row_u64).is_err() {
                        return Err(PersistError::CorruptImage(
                            "chunk_idx exceeds u32 row space",
                        ));
                    }

                    // 1. Stage freshly unlocked lock columns privately (never persisted!).
                    for (lc_idx, lc) in lock_cols.iter().enumerate() {
                        staged_lock_chunks[lc_idx].push(lc.stage_zero_chunk(chunk_idx)?);
                    }

                    let last_replace = chunk_last_replace[chunk_idx];
                    let placement = if last_replace.is_none() {
                        Some(
                            base_layout
                                .placement(chunk_idx)
                                .expect("validated base placement"),
                        )
                    } else {
                        None
                    };

                    let mut chunk_dirty_hint = last_replace.is_some();

                    // 2. If any target column uses `TransformRow`, materialize
                    //    effective source Header bytes & source column buffers
                    //    and validate every header word (`g != u32::MAX`,
                    //    `g >= gen_floor`, and parity counts) BEFORE invoking
                    //    `hook.transform_row`.
                    let (source_hdr_gens, source_col_bufs) = if needs_transform {
                        let hdr_buf = self.materialize_source_header_for_chunk(
                            chunk_idx,
                            source,
                            base_layout,
                            placement,
                            parsed_deltas,
                            last_replace,
                            host_ps,
                        )?;
                        let mut gens = Vec::with_capacity(self.chunk_len as usize);
                        let mut src_live = 0u32;
                        let mut src_retired = 0u32;
                        for slot in 0..self.chunk_len as usize {
                            let off = slot * 4;
                            let g = u32::from_le_bytes([
                                hdr_buf[off],
                                hdr_buf[off + 1],
                                hdr_buf[off + 2],
                                hdr_buf[off + 3],
                            ]);
                            if g == u32::MAX {
                                return Err(PersistError::CorruptImage(
                                    "source Header contains forbidden generation u32::MAX",
                                ));
                            }
                            if g < final_entry.gen_floor {
                                return Err(PersistError::CorruptImage(
                                    "source Header generation below chunk gen_floor",
                                ));
                            }
                            if (g & 1) == 1 {
                                src_live += 1;
                            } else if g >= RETIRED_GEN {
                                src_retired += 1;
                            }
                            gens.push(g);
                        }
                        if src_live != final_entry.live_count
                            || src_retired != final_entry.retired_count
                        {
                            return Err(PersistError::CorruptImage(
                                "source Header parity counts do not match ChunkDirectory metadata",
                            ));
                        }
                        let bufs = self.materialize_source_columns_for_chunk(
                            chunk_idx,
                            source,
                            base_layout,
                            placement,
                            parsed_deltas,
                            last_replace,
                            host_ps,
                        )?;
                        (Some(gens), Some(bufs))
                    } else {
                        (None, None)
                    };

                    // 3. Stage EVERY persisted target column privately (apply
                    //    all overlays and `transform_row` BEFORE publication!).
                    for (dst_idx, dst_col) in persisted_cols.iter().enumerate() {
                        match plans[dst_idx] {
                            ColumnUpgradePlan::ZeroDefault => {
                                let staged = dst_col.stage_zero_chunk(chunk_idx)?;
                                staged_col_chunks[dst_idx].push(staged);
                                chunk_dirty_hint = true;
                            }
                            ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                                let (staged, col_touched) = self.stage_direct_column_chunk(
                                    chunk_idx,
                                    dst_col.as_ref(),
                                    source_col_idx,
                                    source,
                                    placement,
                                    parsed_deltas,
                                    last_replace,
                                    host_ps,
                                )?;
                                staged_col_chunks[dst_idx].push(staged);
                                if col_touched {
                                    chunk_dirty_hint = true;
                                }
                            }
                            ColumnUpgradePlan::TransformRow => {
                                let hook =
                                    upgrade.expect("TransformRow requires TableSchemaUpgrade hook");
                                let bufs = source_col_bufs
                                    .as_ref()
                                    .expect("source buffers materialized for TransformRow");
                                let hdr_gens = source_hdr_gens.as_ref().expect(
                                    "source header generations materialized for TransformRow",
                                );
                                let mut staged = dst_col.stage_zero_chunk(chunk_idx)?;
                                chunk_dirty_hint = true;

                                let mut src_cols_view =
                                    Vec::with_capacity(source_schema.columns.len());
                                for (i, desc) in source_schema.columns.iter().enumerate() {
                                    let bytes = bufs.get(i).ok_or(PersistError::CorruptImage(
                                        "missing materialized source column buffer",
                                    ))?;
                                    src_cols_view.push(SourceChunkCol {
                                        elem_size: desc.elem_size as usize,
                                        elem_stride: desc.elem_stride as usize,
                                        bytes: bytes.as_slice(),
                                    });
                                }

                                let dst_desc = dst_col.descriptor();
                                let mut row_dst = vec![0u8; dst_desc.elem_size as usize];

                                for (slot, &g) in hdr_gens.iter().enumerate() {
                                    if (g & 1) == 1 {
                                        row_dst.fill(0);
                                        let row_view = SourceRowView::new(
                                            source_schema,
                                            base_row + slot as u32,
                                            g,
                                            &src_cols_view,
                                            slot,
                                        );
                                        hook.transform_row(
                                            dst_idx,
                                            dst_desc,
                                            &row_view,
                                            &mut row_dst,
                                        )?;
                                        dst_col.write_staged_slot_from_plain_bytes(
                                            &mut staged,
                                            slot,
                                            &row_dst,
                                        )?;
                                    }
                                }
                                staged_col_chunks[dst_idx].push(staged);
                            }
                        }
                    }

                    // 4. Stage the `Header` chunk privately (still NOT published!).
                    let (staged_hdr, hdr_touched) = self.stage_header_chunk(
                        chunk_idx,
                        source,
                        placement,
                        parsed_deltas,
                        last_replace,
                        host_ps,
                    )?;
                    if hdr_touched {
                        chunk_dirty_hint = true;
                    }

                    // 5. Defense-in-depth validation of `chunk_free_state` and
                    //    per-chunk free list reconstruction:
                    //    - For clean `MappedBase` chunks (no ReplaceZeroed, no
                    //      delta header overlays, no TransformRow), verify that
                    //      `final_info`'s `chunk_free_state` and `gen_floor`
                    //      match `base_layout.info` (rejecting deltas that spoof
                    //      `chunk_free_state` without touching Header pages!),
                    //      and reconstruct `free_list` strictly from the
                    //      validated bitmap WITHOUT touching any `Header` page
                    //      (keeping `Header` pages genuinely unfaulted for lazy
                    //      pager restore!).
                    //    - Otherwise, scan and validate every `Header` word on
                    //      the private `staged_hdr` (`g != u32::MAX`,
                    //      `g >= gen_floor`, parity counts, and exact bitmap
                    //      agreement with `chunk_free_state`).
                    let free_state = final_info
                        .chunk_free_state
                        .binary_search_by_key(&chunk_idx, |fs| fs.chunk_idx)
                        .ok()
                        .map(|pos| &final_info.chunk_free_state[pos])
                        .ok_or(PersistError::CorruptImage(
                            "missing chunk_free_state entry for Present chunk",
                        ))?;
                    validate_chunk_free_state(free_state, final_entry, self.chunk_len as usize)?;

                    let (live_count, retired_count, free_list) = if matches!(
                        source,
                        RestoreSource::MappedBase { .. }
                    ) && last_replace.is_none()
                        && !hdr_touched
                        && !needs_transform
                    {
                        let base_entry = base_layout.info.chunk_directory.get(chunk_idx).ok_or(
                            PersistError::CorruptImage(
                                "missing base chunk directory entry for untouched MappedBase chunk",
                            ),
                        )?;
                        if base_entry.state != ChunkState::Present {
                            return Err(PersistError::CorruptImage(
                                "untouched MappedBase chunk is not Present in base layout",
                            ));
                        }
                        let base_free_state = base_layout
                            .info
                            .chunk_free_state
                            .binary_search_by_key(&chunk_idx, |fs| fs.chunk_idx)
                            .ok()
                            .map(|pos| &base_layout.info.chunk_free_state[pos])
                            .ok_or(PersistError::CorruptImage(
                                "missing base chunk_free_state for untouched MappedBase chunk",
                            ))?;
                        if final_entry.gen_floor != base_entry.gen_floor
                            || final_entry.live_count != base_entry.live_count
                            || final_entry.retired_count != base_entry.retired_count
                            || free_state != base_free_state
                        {
                            return Err(PersistError::CorruptImage(
                                "untouched MappedBase chunk free_state or gen_floor differs from base",
                            ));
                        }

                        let mut fl = Vec::with_capacity(free_state.free_count as usize);
                        for word_idx in (0..free_state.free_bitmap.len()).rev() {
                            let mut w = free_state.free_bitmap[word_idx];
                            while w != 0 {
                                let bit = 63 - w.leading_zeros() as usize;
                                let offset = word_idx * 64 + bit;
                                debug_assert!(offset < self.chunk_len as usize);
                                fl.push(base_row + offset as u32);
                                w &= !(1u64 << bit);
                            }
                        }
                        (free_state.live_count, free_state.retired_count, fl)
                    } else {
                        let hdr_base = staged_hdr.region().base as *const Header;
                        debug_assert!(!hdr_base.is_null());
                        let mut live_count = 0u32;
                        let mut retired_count = 0u32;
                        let mut fl = Vec::new();
                        for offset in (0..self.chunk_len).rev() {
                            // SAFETY: `staged_hdr` is privately owned and holds
                            // `chunk_len` initialized `Header`s.
                            let g = unsafe {
                                (*hdr_base.add(offset as usize))
                                    .generation
                                    .load(Ordering::Acquire)
                            };
                            if g == u32::MAX {
                                return Err(PersistError::CorruptImage(
                                    "restored Header contains forbidden generation u32::MAX",
                                ));
                            }
                            if g < final_entry.gen_floor {
                                return Err(PersistError::CorruptImage(
                                    "restored Header generation below chunk gen_floor",
                                ));
                            }
                            if (g & 1) == 1 {
                                live_count += 1;
                            } else if g >= RETIRED_GEN {
                                retired_count += 1;
                            } else {
                                if !free_state.is_free(offset as usize) {
                                    return Err(PersistError::CorruptImage(
                                        "restored Header free slot missing from chunk_free_state bitmap",
                                    ));
                                }
                                fl.push(base_row + offset);
                            }
                        }

                        if live_count != final_entry.live_count
                            || retired_count != final_entry.retired_count
                            || fl.len() != free_state.free_count as usize
                        {
                            return Err(PersistError::CorruptImage(
                                "restored Header parity counts do not match ChunkDirectory/free metadata",
                            ));
                        }
                        (live_count, retired_count, fl)
                    };

                    total_live += live_count as i64;
                    total_retired = total_retired
                        .checked_add(retired_count as usize)
                        .ok_or(PersistError::CorruptImage("retired_total overflow"))?;
                    staged_hdr_chunks.push(staged_hdr);
                    present_chunk_indices.push(chunk_idx);
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Present,
                        gen_floor: final_entry.gen_floor,
                        live_count,
                        retired_count,
                        dirty: chunk_dirty_hint,
                    });
                    new_chunk_free.push(free_list);
                    new_chunk_in_flight.push(live_count);
                    new_chunk_allocated_since_baseline.push(false);
                }
            }
        }

        // 6. Stage ALL overflow radix index nodes privately BEFORE entering the
        //    infallible commit phase so even OOM during radix allocation drops
        //    every staged chunk/radix node cleanly with zero published pointers.
        let mut staged_lock_radix = Vec::with_capacity(lock_cols.len());
        for lc in &lock_cols {
            staged_lock_radix.push(lc.stage_radix_for_chunks(&present_chunk_indices)?);
        }
        let mut staged_col_radix = Vec::with_capacity(persisted_cols.len());
        for col in &persisted_cols {
            staged_col_radix.push(col.stage_radix_for_chunks(&present_chunk_indices)?);
        }
        let staged_hdr_radix = self
            .headers
            .stage_radix_for_chunks(&present_chunk_indices)?;

        // 7. INFALLIBLE COMMIT PHASE (zero `Host` calls, zero fallible steps!):
        //    Publish lock columns first, then persisted data columns, and
        //    publish ALL `Header` chunks LAST so any resolved handle always
        //    observes fully restored, overlaid, and validated column chunks.
        for ((lc, radix), chunks) in lock_cols
            .iter()
            .zip(staged_lock_radix)
            .zip(staged_lock_chunks)
        {
            lc.commit_staged_chunks(radix, chunks);
        }
        for ((col, radix), chunks) in persisted_cols
            .iter()
            .zip(staged_col_radix)
            .zip(staged_col_chunks)
        {
            col.commit_staged_chunks(radix, chunks);
        }
        self.headers
            .commit_staged_chunks(staged_hdr_radix, staged_hdr_chunks);

        {
            let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            st.chunks = new_chunks;
            st.chunk_free = new_chunk_free;
            st.chunk_in_flight = new_chunk_in_flight;
            st.chunk_allocated_since_baseline = new_chunk_allocated_since_baseline;
            st.restored_live_base = total_live;
            st.retired_total = total_retired;
            st.last_snapshot_digest = final_info.image_digest;
        }
        for mag_cell in &mut self.mags {
            let mag = mag_cell.get_mut().unwrap_or_else(|e| e.into_inner());
            mag.free.clear();
            mag.limbo.clear();
            mag.frees_since_drain = 0;
            mag.live_delta = 0;
        }
        Ok(())
    }

    fn stage_header_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<(StagedChunk, bool), PersistError> {
        let mut touched = false;
        let min_hdr_bytes = (self.chunk_len as usize)
            .checked_mul(4)
            .ok_or(PersistError::CorruptImage("header chunk byte overflow"))?;
        let (mut staged, delta_start) =
            match last_replace {
                Some(k_last) => {
                    let staged = self.headers.stage_chunk_with(chunk_idx, |hdr_ptr, _| {
                        // SAFETY: Freshly allocated private unshared staged region slot.
                        unsafe {
                            ptr::write(
                                hdr_ptr,
                                Header {
                                    generation: AtomicU32::new(0),
                                },
                            );
                        }
                    })?;
                    touched = true;
                    (staged, k_last)
                }
                None => {
                    let p = placement.expect("base placement required when last_replace is None");
                    let staged =
                        match source {
                            RestoreSource::FullBytes(full_bytes) => {
                                let start = usize::try_from(p.header_offset).map_err(|_| {
                                    PersistError::CorruptImage("header offset exceeds usize")
                                })?;
                                let end = start.checked_add(p.header_len as usize).ok_or(
                                    PersistError::CorruptImage("header chunk byte range overflow"),
                                )?;
                                let hdr_slice = full_bytes.get(start..end).ok_or(
                                    PersistError::CorruptImage("header chunk bytes out of bounds"),
                                )?;
                                if hdr_slice.len() < min_hdr_bytes {
                                    return Err(PersistError::CorruptImage(
                                        "header chunk bytes shorter than chunk_len * 4",
                                    ));
                                }
                                self.headers.stage_chunk_with(chunk_idx, |hdr_ptr, slot| {
                                    let off = slot * 4;
                                    let val = u32::from_le_bytes([
                                        hdr_slice[off],
                                        hdr_slice[off + 1],
                                        hdr_slice[off + 2],
                                        hdr_slice[off + 3],
                                    ]);
                                    // SAFETY: Freshly allocated private unshared staged region slot.
                                    unsafe {
                                        ptr::write(
                                            hdr_ptr,
                                            Header {
                                                generation: AtomicU32::new(val),
                                            },
                                        );
                                    }
                                })?
                            }
                            RestoreSource::MappedBase { source_id } => {
                                let expected_len = self.headers.chunk_byte_len();
                                if !p.header_offset.is_multiple_of(host_ps as u64)
                                    || (p.header_len as usize) != expected_len
                                {
                                    return Err(PersistError::IncompatibleBaseAlignment {
                                        host_page_size: host_ps,
                                        offset: p.header_offset,
                                        stored_len: p.header_len,
                                        expected_len,
                                    });
                                }
                                // SAFETY: Validated base image alignment, schema, and
                                // placement for `Header` generation words.
                                unsafe {
                                    self.headers.stage_readonly_private_chunk(
                                        chunk_idx,
                                        source_id,
                                        p.header_offset,
                                    )?
                                }
                            }
                        };
                    (staged, 0)
                }
            };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for page in &cd.header_pages {
                    self.overlay_staged_header_page(&mut staged, page.page_offset, page.bytes)?;
                    touched = true;
                }
            }
        }
        Ok((staged, touched))
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_direct_column_chunk(
        &self,
        chunk_idx: usize,
        dst_col: &dyn ColumnChunkOps,
        source_col_idx: usize,
        source: RestoreSource<'_>,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<(StagedChunk, bool), PersistError> {
        let mut touched = false;
        let (mut staged, delta_start) = match last_replace {
            Some(k_last) => {
                let staged = dst_col.stage_zero_chunk(chunk_idx)?;
                touched = true;
                (staged, k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                let &(src_off, src_len) =
                    p.column_offsets
                        .get(source_col_idx)
                        .ok_or(PersistError::CorruptImage(
                            "source_col_idx out of bounds in base placement",
                        ))?;
                let staged = match source {
                    RestoreSource::FullBytes(full_bytes) => {
                        let start = usize::try_from(src_off).map_err(|_| {
                            PersistError::CorruptImage("column offset exceeds usize")
                        })?;
                        let end = start.checked_add(src_len as usize).ok_or(
                            PersistError::CorruptImage("column chunk byte range overflow"),
                        )?;
                        let col_slice =
                            full_bytes
                                .get(start..end)
                                .ok_or(PersistError::CorruptImage(
                                    "column chunk bytes out of bounds",
                                ))?;
                        dst_col.stage_chunk_from_bytes(chunk_idx, col_slice)?
                    }
                    RestoreSource::MappedBase { source_id } => {
                        if !dst_col.descriptor().direct_map_compatible {
                            return Err(PersistError::ColumnNotDirectMappable {
                                column_name: dst_col.descriptor().name.clone(),
                            });
                        }
                        let expected_len = dst_col.chunk_byte_len();
                        if !src_off.is_multiple_of(host_ps as u64)
                            || (src_len as usize) != expected_len
                        {
                            return Err(PersistError::IncompatibleBaseAlignment {
                                host_page_size: host_ps,
                                offset: src_off,
                                stored_len: src_len,
                                expected_len,
                            });
                        }
                        // SAFETY: Validated schema, `direct_map_compatible`,
                        // alignment, and byte length against base layout.
                        unsafe {
                            dst_col.stage_readonly_private_chunk(chunk_idx, source_id, src_off)?
                        }
                    }
                };
                (staged, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for col_d in &cd.col_deltas {
                    if col_d.col_idx == source_col_idx {
                        for page in &col_d.pages {
                            dst_col.overlay_staged_chunk_page_bytes(
                                &mut staged,
                                page.page_offset,
                                page.bytes,
                            )?;
                            touched = true;
                        }
                    }
                }
            }
        }
        Ok((staged, touched))
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_source_header_for_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<Vec<u8>, PersistError> {
        let base_ps = base_layout.info.page_size as usize;
        let min_hdr_bytes = (self.chunk_len as usize)
            .checked_mul(4)
            .ok_or(PersistError::CorruptImage("source header size overflow"))?;

        let (mut hdr_buf, delta_start) = match last_replace {
            Some(k_last) => {
                let len = checked_align_up(min_hdr_bytes.max(base_ps), base_ps).ok_or(
                    PersistError::CorruptImage("source header alignment overflow"),
                )?;
                (vec![0u8; len], k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                let hdr_len = p.header_len as usize;
                if hdr_len < min_hdr_bytes {
                    return Err(PersistError::CorruptImage(
                        "source header chunk shorter than chunk_len * 4",
                    ));
                }
                let buf = match source {
                    RestoreSource::FullBytes(full_bytes) => {
                        let start = usize::try_from(p.header_offset).map_err(|_| {
                            PersistError::CorruptImage("source header offset exceeds usize")
                        })?;
                        let end = start
                            .checked_add(hdr_len)
                            .ok_or(PersistError::CorruptImage(
                                "source header byte range overflow",
                            ))?;
                        let slice =
                            full_bytes
                                .get(start..end)
                                .ok_or(PersistError::CorruptImage(
                                    "source header bytes out of bounds",
                                ))?;
                        slice.to_vec()
                    }
                    RestoreSource::MappedBase { source_id } => {
                        let aligned_len = checked_align_up(hdr_len, host_ps).ok_or(
                            PersistError::CorruptImage("source header length alignment overflow"),
                        )?;
                        if !p.header_offset.is_multiple_of(host_ps as u64)
                            || !hdr_len.is_multiple_of(host_ps)
                        {
                            return Err(PersistError::IncompatibleBaseAlignment {
                                host_page_size: host_ps,
                                offset: p.header_offset,
                                stored_len: p.header_len,
                                expected_len: aligned_len,
                            });
                        }
                        let tmp =
                            host().map_readonly_private(source_id, p.header_offset, hdr_len)?;
                        let tmp_guard = RegionGuard::new(tmp);
                        let reg = tmp_guard.region();
                        if reg.base == 0 || reg.len < hdr_len {
                            return Err(PersistError::Host(HostError::InvalidArgument));
                        }
                        // SAFETY: `reg.base` is non-null and `reg.len >= hdr_len`
                        // bytes from `Host::map_readonly_private`; `tmp_guard`
                        // guarantees `release_region` even on panic.
                        unsafe {
                            core::slice::from_raw_parts(reg.base as *const u8, hdr_len).to_vec()
                        }
                    }
                };
                (buf, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for page in &cd.header_pages {
                    let end = page.page_offset.checked_add(page.bytes.len()).ok_or(
                        PersistError::CorruptImage("source header delta overlay offset overflow"),
                    )?;
                    if end > hdr_buf.len() {
                        return Err(PersistError::CorruptImage(
                            "source header delta overlay exceeds header chunk length",
                        ));
                    }
                    hdr_buf[page.page_offset..end].copy_from_slice(page.bytes);
                }
            }
        }
        Ok(hdr_buf)
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_source_columns_for_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<Vec<Vec<u8>>, PersistError> {
        let source_schema = &base_layout.info.schema;
        let base_ps = base_layout.info.page_size as usize;
        let chunk_len = self.chunk_len as usize;

        let (mut bufs, delta_start) = match last_replace {
            Some(k_last) => {
                let mut v = Vec::with_capacity(source_schema.columns.len());
                for desc in &source_schema.columns {
                    let raw = chunk_len.checked_mul(desc.elem_stride as usize).ok_or(
                        PersistError::CorruptImage("source column byte size overflow"),
                    )?;
                    let len = checked_align_up(raw.max(base_ps), base_ps).ok_or(
                        PersistError::CorruptImage("source column alignment overflow"),
                    )?;
                    v.push(vec![0u8; len]);
                }
                (v, k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                if p.column_offsets.len() != source_schema.columns.len() {
                    return Err(PersistError::CorruptImage(
                        "base chunk placement column count does not match source schema",
                    ));
                }
                let mut v = Vec::with_capacity(source_schema.columns.len());
                for &(src_off, src_len) in &p.column_offsets {
                    let src_len_usize = src_len as usize;
                    match source {
                        RestoreSource::FullBytes(full_bytes) => {
                            let start = usize::try_from(src_off).map_err(|_| {
                                PersistError::CorruptImage("source column offset exceeds usize")
                            })?;
                            let end = start.checked_add(src_len_usize).ok_or(
                                PersistError::CorruptImage("source column byte range overflow"),
                            )?;
                            let slice =
                                full_bytes
                                    .get(start..end)
                                    .ok_or(PersistError::CorruptImage(
                                        "source column bytes out of bounds",
                                    ))?;
                            v.push(slice.to_vec());
                        }
                        RestoreSource::MappedBase { source_id } => {
                            let expected_len = checked_align_up(src_len_usize, host_ps).ok_or(
                                PersistError::CorruptImage("source column alignment overflow"),
                            )?;
                            if !src_off.is_multiple_of(host_ps as u64)
                                || !src_len_usize.is_multiple_of(host_ps)
                            {
                                return Err(PersistError::IncompatibleBaseAlignment {
                                    host_page_size: host_ps,
                                    offset: src_off,
                                    stored_len: src_len,
                                    expected_len,
                                });
                            }
                            let tmp =
                                host().map_readonly_private(source_id, src_off, src_len_usize)?;
                            let tmp_guard = RegionGuard::new(tmp);
                            let reg = tmp_guard.region();
                            if reg.base == 0 || reg.len < src_len_usize {
                                return Err(PersistError::Host(HostError::InvalidArgument));
                            }
                            // SAFETY: `reg.base` is non-null and `reg.len >= src_len_usize`
                            // readable bytes from `Host::map_readonly_private`;
                            // `tmp_guard` guarantees `release_region` even on panic.
                            let copy = unsafe {
                                core::slice::from_raw_parts(reg.base as *const u8, src_len_usize)
                                    .to_vec()
                            };
                            drop(tmp_guard);
                            v.push(copy);
                        }
                    }
                }
                (v, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for col_d in &cd.col_deltas {
                    let buf = bufs
                        .get_mut(col_d.col_idx)
                        .ok_or(PersistError::CorruptImage(
                            "source delta col_idx out of bounds",
                        ))?;
                    for page in &col_d.pages {
                        let end = page.page_offset.checked_add(page.bytes.len()).ok_or(
                            PersistError::CorruptImage("source delta overlay offset overflow"),
                        )?;
                        if end > buf.len() {
                            return Err(PersistError::CorruptImage(
                                "source delta overlay exceeds column chunk length",
                            ));
                        }
                        buf[page.page_offset..end].copy_from_slice(page.bytes);
                    }
                }
            }
        }
        Ok(bufs)
    }
}

/// Defense-in-depth validation of `ChunkFreeState` invariants right inside
/// `apply_restore_exclusive` (guards against callers mutating public fields on
/// `TableBaseLayout` / `TableSnapshotInfo` after parsing).
fn validate_chunk_free_state(
    free_state: &ChunkFreeState,
    dir_entry: &ChunkDirEntry,
    chunk_len: usize,
) -> Result<(), PersistError> {
    if free_state.live_count != dir_entry.live_count
        || free_state.retired_count != dir_entry.retired_count
    {
        return Err(PersistError::CorruptImage(
            "chunk_free_state counts do not match ChunkDirectory",
        ));
    }
    let total = (free_state.live_count as u64)
        + (free_state.retired_count as u64)
        + (free_state.free_count as u64);
    if total != chunk_len as u64 {
        return Err(PersistError::CorruptImage(
            "chunk_free_state live + retired + free != chunk_len",
        ));
    }
    let expected_words = chunk_len.div_ceil(64);
    if free_state.free_bitmap.len() != expected_words {
        return Err(PersistError::CorruptImage(
            "chunk_free_state bitmap word count mismatch",
        ));
    }
    let tail_bits = chunk_len % 64;
    let last_word_mask = if tail_bits == 0 {
        u64::MAX
    } else {
        (1u64 << tail_bits) - 1
    };
    let mut popcount = 0u64;
    for (w_idx, &word) in free_state.free_bitmap.iter().enumerate() {
        if w_idx + 1 == expected_words && (word & !last_word_mask) != 0 {
            return Err(PersistError::CorruptImage(
                "chunk_free_state bitmap has out-of-range bits set",
            ));
        }
        popcount += word.count_ones() as u64;
    }
    if popcount != free_state.free_count as u64 {
        return Err(PersistError::CorruptImage(
            "chunk_free_state bitmap popcount does not match free_count",
        ));
    }
    Ok(())
}

#[derive(Copy, Clone)]
pub(super) enum RestoreSource<'a> {
    FullBytes(&'a [u8]),
    MappedBase { source_id: u64 },
}
