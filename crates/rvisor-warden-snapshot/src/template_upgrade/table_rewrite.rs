//! Offline `RVTB0001` table image materialization, delta folding, row
//! transformation, and canonical re-encoding via `rvisor_kernel_table::persist::wire`.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use rvisor_common::bin::BinReader;
use rvisor_kernel_table::persist::wire::{self, OfflineChunk, align_up};
use rvisor_kernel_table::{
    ChunkState, ColumnKind, ColumnUpgradePlan, DeltaChunkMode, PersistError, SNAPSHOT_PAGE_SIZE,
    SNAPSHOT_PREAMBLE_LEN, SnapshotImageKind, TableSchemaDescriptor, TableSnapshotInfo,
    inspect_snapshot, parse_base_layout,
};

use crate::error::SnapshotError;
use crate::manifest::{TableImageIndex, TableImageRef};
use crate::schema::{OfflineChainExecutor, RegisteredStep, table_schema_digest};

struct MaterializedChunk {
    header_bytes: Vec<u8>,
    column_bytes: Vec<Vec<u8>>,
}

pub(super) fn verify_table_image_index_matches_ref(
    entry: &TableImageRef,
    idx: &TableImageIndex,
) -> Result<(), SnapshotError> {
    if idx.table_name != entry.table_name {
        return Err(SnapshotError::InvalidManifest(format!(
            "TableImageIndex.table_name (`{}`) does not match manifest TableImageRef.table_name (`{}`)",
            idx.table_name, entry.table_name
        )));
    }
    if idx.kind_id != entry.kind_id {
        return Err(SnapshotError::InvalidManifest(format!(
            "TableImageIndex.kind_id ({}) does not match manifest TableImageRef.kind_id ({}) for table `{}`",
            idx.kind_id, entry.kind_id, entry.table_name
        )));
    }
    if idx.schema_version != entry.schema_version {
        return Err(SnapshotError::InvalidManifest(format!(
            "TableImageIndex.schema_version ({}) does not match manifest TableImageRef.schema_version ({}) for table `{}`",
            idx.schema_version, entry.schema_version, entry.table_name
        )));
    }
    if idx.schema_digest != entry.schema_digest {
        return Err(SnapshotError::InvalidManifest(format!(
            "TableImageIndex.schema_digest ({:#018x}) does not match manifest TableImageRef.schema_digest ({:#018x}) for table `{}`",
            idx.schema_digest, entry.schema_digest, entry.table_name
        )));
    }
    Ok(())
}

fn validate_target_schema(
    table_name: &str,
    from_epoch: u32,
    to_epoch: u32,
    target_schema: &TableSchemaDescriptor,
    page_size: usize,
) -> Result<(), SnapshotError> {
    let fail = |reason: String| SnapshotError::SchemaUpgradeFailed {
        table_name: table_name.to_owned(),
        from_epoch,
        to_epoch,
        reason,
    };

    if target_schema.chunk_shift > 20 {
        return Err(fail(format!(
            "target_schema.chunk_shift ({}) exceeds maximum (20)",
            target_schema.chunk_shift
        )));
    }
    if u16::try_from(target_schema.kind_name.len()).is_err() {
        return Err(fail(format!(
            "target_schema.kind_name length ({}) exceeds u16::MAX",
            target_schema.kind_name.len()
        )));
    }
    if target_schema.header.kind != ColumnKind::Header
        || !target_schema.header.persisted
        || target_schema.header.elem_size != 4
        || target_schema.header.elem_stride != 4
    {
        return Err(fail("invalid target_schema.header descriptor".into()));
    }
    if target_schema.columns.len() > 4096 {
        return Err(fail(format!(
            "target_schema.columns length ({}) exceeds maximum (4096)",
            target_schema.columns.len()
        )));
    }

    let chunk_len = 1usize << target_schema.chunk_shift;
    let hdr_raw = chunk_len
        .checked_mul(4)
        .ok_or_else(|| fail("target_schema header byte size overflow".into()))?;
    let hdr_aligned = align_up(hdr_raw, page_size)
        .map_err(|_| fail("target_schema header byte size alignment overflow".into()))?;
    if u32::try_from(hdr_aligned).is_err() {
        return Err(fail(
            "target_schema header byte size exceeds u32::MAX".into(),
        ));
    }

    for col in &target_schema.columns {
        if col.elem_stride == 0 {
            return Err(fail(format!(
                "target column `{}` has elem_stride == 0",
                col.name
            )));
        }
        if col.elem_size > col.elem_stride {
            return Err(fail(format!(
                "target column `{}` has elem_size ({}) > elem_stride ({})",
                col.name, col.elem_size, col.elem_stride
            )));
        }
        if !col.persisted || col.kind.is_lock() || col.kind == ColumnKind::Header {
            return Err(fail(format!(
                "target column `{}` is non-persisted or has invalid kind {:?}",
                col.name, col.kind
            )));
        }
        if u16::try_from(col.name.len()).is_err() {
            return Err(fail(format!(
                "target column name length ({}) exceeds u16::MAX",
                col.name.len()
            )));
        }
        let col_raw = chunk_len
            .checked_mul(col.elem_stride as usize)
            .ok_or_else(|| {
                fail(format!(
                    "target column `{}` chunk byte size overflow (chunk_len={}, elem_stride={})",
                    col.name, chunk_len, col.elem_stride
                ))
            })?;
        let col_aligned = align_up(col_raw, page_size).map_err(|_| {
            fail(format!(
                "target column `{}` aligned byte size overflow",
                col.name
            ))
        })?;
        if u32::try_from(col_aligned).is_err() {
            return Err(fail(format!(
                "target column `{}` chunk byte size ({col_aligned}) exceeds u32::MAX",
                col.name
            )));
        }
    }

    Ok(())
}

pub(super) fn upgrade_table_image_bytes(
    entry: &TableImageRef,
    to_epoch: u32,
    base_bytes: &[u8],
    delta_vecs: &[Vec<u8>],
    hops: Vec<RegisteredStep>,
    target_schema: &TableSchemaDescriptor,
) -> Result<Vec<u8>, SnapshotError> {
    let table_name = entry.table_name.as_str();
    let from_epoch = entry.schema_version;
    let map_persist = |e: PersistError| match e {
        PersistError::UnsupportedSchemaUpgrade {
            from_version,
            to_version,
            reason,
        } => SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch: from_version,
            to_epoch: to_version,
            reason,
        },
        other => SnapshotError::Persist(other),
    };

    // 1. Decode base RVTB0001 Full image and materialize chunks in fresh memory.
    let layout = parse_base_layout(base_bytes).map_err(map_persist)?;
    let mut effective_info = layout.info.clone();
    let page_size = effective_info.page_size;
    let ps = page_size as usize;

    // Validate caller-supplied target_schema upfront before any chunk work or hop execution.
    validate_target_schema(table_name, from_epoch, to_epoch, target_schema, ps)?;

    let mut chunks: BTreeMap<usize, MaterializedChunk> = BTreeMap::new();
    for placement in &layout.chunks {
        let h_start = placement.header_offset as usize;
        let h_end = h_start
            .checked_add(placement.header_len as usize)
            .ok_or(PersistError::CorruptImage("header offset overflow"))
            .map_err(map_persist)?;
        let header_bytes = base_bytes
            .get(h_start..h_end)
            .ok_or(PersistError::CorruptImage("header slice out of bounds"))
            .map_err(map_persist)?
            .to_vec();

        let mut column_bytes = Vec::with_capacity(placement.column_offsets.len());
        for &(col_off, col_len) in &placement.column_offsets {
            let c_start = col_off as usize;
            let c_end = c_start
                .checked_add(col_len as usize)
                .ok_or(PersistError::CorruptImage("column offset overflow"))
                .map_err(map_persist)?;
            let slice = base_bytes
                .get(c_start..c_end)
                .ok_or(PersistError::CorruptImage("column slice out of bounds"))
                .map_err(map_persist)?;
            column_bytes.push(slice.to_vec());
        }
        chunks.insert(
            placement.chunk_idx,
            MaterializedChunk {
                header_bytes,
                column_bytes,
            },
        );
    }

    // 2. Fold any DirtyDelta layers onto the materialized source chunks.
    for delta_bytes in delta_vecs {
        apply_delta_layer(&mut effective_info, &mut chunks, delta_bytes).map_err(map_persist)?;
    }

    let source_schema = &effective_info.schema;
    if source_schema.schema_version != from_epoch {
        return Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch,
            to_epoch,
            reason: format!(
                "RVTB0001 schema_version ({}) does not match TableImageRef.schema_version ({})",
                source_schema.schema_version, from_epoch
            ),
        });
    }
    if source_schema.kind_id != entry.kind_id {
        return Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch,
            to_epoch,
            reason: format!(
                "RVTB0001 kind_id ({}) does not match TableImageRef.kind_id ({})",
                source_schema.kind_id, entry.kind_id
            ),
        });
    }
    let actual_source_digest = table_schema_digest(source_schema);
    if actual_source_digest != entry.schema_digest {
        return Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch,
            to_epoch,
            reason: format!(
                "RVTB0001 schema_digest ({actual_source_digest:#018x}) does not match TableImageRef.schema_digest ({:#018x})",
                entry.schema_digest
            ),
        });
    }
    if source_schema.kind_id != target_schema.kind_id {
        return Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch,
            to_epoch,
            reason: format!(
                "kind_id mismatch: source={} target={}",
                source_schema.kind_id, target_schema.kind_id
            ),
        });
    }
    if source_schema.chunk_shift != target_schema.chunk_shift {
        return Err(SnapshotError::SchemaUpgradeFailed {
            table_name: table_name.to_owned(),
            from_epoch,
            to_epoch,
            reason: format!(
                "chunk_shift mismatch: source={} target={}",
                source_schema.chunk_shift, target_schema.chunk_shift
            ),
        });
    }

    // 3. Prepare multi-hop executor and transform every Present chunk.
    let executor =
        OfflineChainExecutor::prepare(hops, source_schema, target_schema).map_err(map_persist)?;
    let composed_plan = executor.composed_plan();
    let chunk_len = 1usize << target_schema.chunk_shift;

    let mut upgraded_chunks: Vec<(usize, MaterializedChunk)> = Vec::with_capacity(chunks.len());
    for (chunk_idx, src_chunk) in chunks {
        let mut dst_cols = Vec::with_capacity(target_schema.columns.len());

        for (dst_col_idx, (dst_col, plan)) in target_schema
            .columns
            .iter()
            .zip(composed_plan.iter())
            .enumerate()
        {
            let dst_stride = dst_col.elem_stride as usize;
            let dst_elem_size = dst_col.elem_size as usize;
            let dst_raw_len = chunk_len
                .checked_mul(dst_stride)
                .ok_or(PersistError::CorruptImage(
                    "target column byte size overflow",
                ))
                .map_err(map_persist)?;
            let dst_byte_len = align_up(dst_raw_len, ps).map_err(map_persist)?;

            match *plan {
                ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                    let src_bytes = src_chunk
                        .column_bytes
                        .get(source_col_idx)
                        .ok_or(PersistError::CorruptImage(
                            "source column index out of bounds",
                        ))
                        .map_err(map_persist)?;
                    if src_bytes.len() != dst_byte_len {
                        return Err(SnapshotError::SchemaUpgradeFailed {
                            table_name: table_name.to_owned(),
                            from_epoch,
                            to_epoch,
                            reason: format!(
                                "DirectFromSource chunk byte length mismatch for column `{}` ({} != {})",
                                dst_col.name,
                                src_bytes.len(),
                                dst_byte_len
                            ),
                        });
                    }
                    dst_cols.push(src_bytes.clone());
                }
                ColumnUpgradePlan::ZeroDefault => {
                    dst_cols.push(vec![0u8; dst_byte_len]);
                }
                ColumnUpgradePlan::TransformRow => {
                    let mut dst_buf = vec![0u8; dst_byte_len];
                    let mut row_slices: Vec<&[u8]> =
                        Vec::with_capacity(source_schema.columns.len());
                    for slot in 0..chunk_len {
                        let hdr_off = slot
                            .checked_mul(4)
                            .ok_or(PersistError::CorruptImage("header slot offset overflow"))
                            .map_err(map_persist)?;
                        let hdr_end = hdr_off
                            .checked_add(4)
                            .ok_or(PersistError::CorruptImage("header slot end overflow"))
                            .map_err(map_persist)?;
                        let hdr_word = src_chunk
                            .header_bytes
                            .get(hdr_off..hdr_end)
                            .ok_or(PersistError::CorruptImage("header slot out of bounds"))
                            .map_err(map_persist)?;
                        let generation = u32::from_le_bytes([
                            hdr_word[0],
                            hdr_word[1],
                            hdr_word[2],
                            hdr_word[3],
                        ]);
                        if (generation & 1) == 0 {
                            continue; // free or retired slot remains zero-initialized
                        }
                        row_slices.clear();
                        for (src_col_idx, src_col) in source_schema.columns.iter().enumerate() {
                            let s_off = slot
                                .checked_mul(src_col.elem_stride as usize)
                                .ok_or(PersistError::CorruptImage("source row offset overflow"))
                                .map_err(map_persist)?;
                            let s_end = s_off
                                .checked_add(src_col.elem_size as usize)
                                .ok_or(PersistError::CorruptImage("source row end overflow"))
                                .map_err(map_persist)?;
                            let cell = src_chunk
                                .column_bytes
                                .get(src_col_idx)
                                .and_then(|c| c.get(s_off..s_end))
                                .ok_or(PersistError::CorruptImage("source row slice out of bounds"))
                                .map_err(map_persist)?;
                            row_slices.push(cell);
                        }
                        let row_index = ((chunk_idx as u32) << target_schema.chunk_shift)
                            .wrapping_add(slot as u32);
                        let d_off = slot
                            .checked_mul(dst_stride)
                            .ok_or(PersistError::CorruptImage("target row offset overflow"))
                            .map_err(map_persist)?;
                        let d_end = d_off
                            .checked_add(dst_elem_size)
                            .ok_or(PersistError::CorruptImage("target row end overflow"))
                            .map_err(map_persist)?;
                        let dst_cell = dst_buf
                            .get_mut(d_off..d_end)
                            .ok_or(PersistError::CorruptImage("target row slice out of bounds"))
                            .map_err(map_persist)?;
                        executor
                            .transform_row(
                                row_index,
                                generation,
                                &row_slices,
                                dst_col_idx,
                                dst_cell,
                            )
                            .map_err(map_persist)?;
                    }
                    dst_cols.push(dst_buf);
                }
            }
        }

        upgraded_chunks.push((
            chunk_idx,
            MaterializedChunk {
                header_bytes: src_chunk.header_bytes,
                column_bytes: dst_cols,
            },
        ));
    }

    // 4. Re-encode as a canonical RVTB0001 Full image and verify round-trip validity.
    let offline_chunks: Vec<OfflineChunk<'_>> = upgraded_chunks
        .iter()
        .map(|(chunk_idx, chunk)| OfflineChunk {
            chunk_idx: *chunk_idx,
            header_bytes: &chunk.header_bytes,
            column_bytes: chunk.column_bytes.iter().map(Vec::as_slice).collect(),
        })
        .collect();
    let encoded = wire::encode_full_image(
        page_size,
        target_schema,
        effective_info.initial_generation,
        effective_info.retired_total,
        &effective_info.chunk_directory,
        &effective_info.chunk_free_state,
        &offline_chunks,
    )
    .map_err(map_persist)?;
    let _ = parse_base_layout(&encoded).map_err(map_persist)?;
    Ok(encoded)
}

fn apply_delta_layer(
    effective_info: &mut TableSnapshotInfo,
    chunks: &mut BTreeMap<usize, MaterializedChunk>,
    delta_bytes: &[u8],
) -> Result<(), PersistError> {
    let delta_info = inspect_snapshot(delta_bytes)?;
    if delta_info.image_kind != SnapshotImageKind::DirtyDelta {
        return Err(PersistError::UnsupportedImageKind(
            delta_info.image_kind as u8,
        ));
    }
    if delta_info.parent_digest != effective_info.image_digest {
        return Err(PersistError::ParentDigestMismatch {
            expected: effective_info.image_digest,
            found: delta_info.parent_digest,
        });
    }
    if delta_info.page_size != effective_info.page_size {
        return Err(PersistError::CorruptImage(
            "delta page_size does not match base",
        ));
    }
    if delta_info.initial_generation != effective_info.initial_generation {
        return Err(PersistError::InitialGenerationMismatch {
            expected: effective_info.initial_generation,
            found: delta_info.initial_generation,
        });
    }
    effective_info
        .schema
        .validate_exact_match(&delta_info.schema)?;

    let meta_len = delta_info.metadata_len as usize;
    if meta_len < SNAPSHOT_PREAMBLE_LEN || meta_len > delta_bytes.len() {
        return Err(PersistError::CorruptImage(
            "delta snapshot metadata_len out of bounds",
        ));
    }

    let ps = effective_info.page_size as usize;
    let chunk_len = 1usize << effective_info.schema.chunk_shift;
    let hdr_raw = chunk_len.checked_mul(4).ok_or(PersistError::CorruptImage(
        "delta header byte size overflow",
    ))?;
    let hdr_byte_len = align_up(hdr_raw, ps)?;
    let mut col_byte_lens = Vec::with_capacity(effective_info.schema.columns.len());
    for c in &effective_info.schema.columns {
        let col_raw =
            chunk_len
                .checked_mul(c.elem_stride as usize)
                .ok_or(PersistError::CorruptImage(
                    "delta column byte size overflow",
                ))?;
        col_byte_lens.push(align_up(col_raw, ps)?);
    }

    // Drop any chunks that are no longer Present in the updated directory.
    chunks.retain(|&idx, _| {
        delta_info
            .chunk_directory
            .get(idx)
            .is_some_and(|e| e.state == ChunkState::Present)
    });

    // Parse chunk delta records starting at `delta_info.metadata_len`.
    let mut reader = BinReader::new(&delta_bytes[meta_len..]);
    let map_eof = |_| PersistError::CorruptImage("delta unexpected EOF");
    let chunk_record_count = reader.get_u32().map_err(map_eof)? as usize;
    if chunk_record_count > delta_info.chunk_directory.len() {
        return Err(PersistError::CorruptImage(
            "delta chunk_record_count exceeds chunk_directory",
        ));
    }
    for _ in 0..chunk_record_count {
        let chunk_idx = reader.get_u32().map_err(map_eof)? as usize;
        let mode_byte = reader.get_u8().map_err(map_eof)?;
        let mode = match mode_byte {
            0 => DeltaChunkMode::OverlayExisting,
            1 => DeltaChunkMode::ReplaceZeroed,
            _ => return Err(PersistError::CorruptImage("unknown DeltaChunkMode tag")),
        };

        if !delta_info
            .chunk_directory
            .get(chunk_idx)
            .is_some_and(|e| e.state == ChunkState::Present)
        {
            return Err(PersistError::CorruptImage(
                "delta chunk record references non-Present chunk",
            ));
        }

        let entry = match mode {
            DeltaChunkMode::ReplaceZeroed => {
                let fresh = MaterializedChunk {
                    header_bytes: vec![0u8; hdr_byte_len],
                    column_bytes: col_byte_lens.iter().map(|&len| vec![0u8; len]).collect(),
                };
                match chunks.entry(chunk_idx) {
                    Entry::Occupied(mut occ) => {
                        occ.insert(fresh);
                        occ.into_mut()
                    }
                    Entry::Vacant(vac) => vac.insert(fresh),
                }
            }
            DeltaChunkMode::OverlayExisting => {
                chunks
                    .entry(chunk_idx)
                    .or_insert_with(|| MaterializedChunk {
                        header_bytes: vec![0u8; hdr_byte_len],
                        column_bytes: col_byte_lens.iter().map(|&len| vec![0u8; len]).collect(),
                    })
            }
        };

        let hdr_page_count = reader.get_u32().map_err(map_eof)? as usize;
        for _ in 0..hdr_page_count {
            let page_offset = reader.get_u32().map_err(map_eof)? as usize;
            let byte_len = reader.get_u32().map_err(map_eof)? as usize;
            if !page_offset.is_multiple_of(SNAPSHOT_PAGE_SIZE) || byte_len != SNAPSHOT_PAGE_SIZE {
                return Err(PersistError::CorruptImage(
                    "delta header page has invalid offset or byte_len",
                ));
            }
            let page_slice = reader.get_slice(byte_len).map_err(map_eof)?;
            let end = page_offset
                .checked_add(byte_len)
                .ok_or(PersistError::CorruptImage("delta header page overflow"))?;
            let dst =
                entry
                    .header_bytes
                    .get_mut(page_offset..end)
                    .ok_or(PersistError::CorruptImage(
                        "delta header page out of bounds",
                    ))?;
            dst.copy_from_slice(page_slice);
        }

        let col_delta_count = reader.get_u32().map_err(map_eof)? as usize;
        for _ in 0..col_delta_count {
            let col_idx = reader.get_u32().map_err(map_eof)? as usize;
            let page_count = reader.get_u32().map_err(map_eof)? as usize;
            let col_buf = entry
                .column_bytes
                .get_mut(col_idx)
                .ok_or(PersistError::CorruptImage("delta col_idx out of bounds"))?;
            for _ in 0..page_count {
                let page_offset = reader.get_u32().map_err(map_eof)? as usize;
                let byte_len = reader.get_u32().map_err(map_eof)? as usize;
                if !page_offset.is_multiple_of(SNAPSHOT_PAGE_SIZE) || byte_len != SNAPSHOT_PAGE_SIZE
                {
                    return Err(PersistError::CorruptImage(
                        "delta column page has invalid offset or byte_len",
                    ));
                }
                let page_slice = reader.get_slice(byte_len).map_err(map_eof)?;
                let end = page_offset
                    .checked_add(byte_len)
                    .ok_or(PersistError::CorruptImage("delta column page overflow"))?;
                let dst = col_buf
                    .get_mut(page_offset..end)
                    .ok_or(PersistError::CorruptImage(
                        "delta column page out of bounds",
                    ))?;
                dst.copy_from_slice(page_slice);
            }
        }
    }

    reader
        .finish_exact()
        .map_err(|_| PersistError::CorruptImage("unexpected trailing bytes in delta snapshot"))?;

    effective_info.image_digest = delta_info.image_digest;
    effective_info.retired_total = delta_info.retired_total;
    effective_info.chunk_directory = delta_info.chunk_directory;
    effective_info.chunk_free_state = delta_info.chunk_free_state;
    Ok(())
}
