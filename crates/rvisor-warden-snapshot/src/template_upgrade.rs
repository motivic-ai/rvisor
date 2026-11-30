#![forbid(unsafe_code)]

//! Offline zero-copy template schema upgrade (M8 U8, `contracts.md` §9 hazard `B:F10.4`).
//!
//! When a new warden build becomes current, template snapshots can be upgraded
//! once offline so every subsequent clone/restore loads directly at the target
//! schema epoch with zero runtime migration cost:
//! - Reads **only** the `TableImageIndex` and table data blobs referenced by
//!   `source.table_entries` (never reading or rewriting guest memory data blobs!).
//! - Runs the chained [`SchemaRegistry`] upgrade steps in fresh memory.
//! - Writes **only** the upgraded table blobs and a new content-addressed
//!   [`SnapshotManifest`] whose `IndexEnvelope::refs` preserves reachability of
//!   all reused memory extent-tree, filesystem, and GPU blobs for GC.
//! - Idempotent: running [`upgrade_template_snapshot`] on a manifest already at
//!   `target_schema_epoch` (with `source.min_build >= options.min_build`) is a
//!   zero-write no-op returning `source_digest`.

use std::collections::{BTreeMap, HashMap, HashSet};

use rvisor_blob::{BlobId, BlobStore, DEFAULT_BLOB_CAP};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{
    ChunkDirEntry, ChunkFreeState, ChunkState, ColumnDescriptor, ColumnUpgradePlan, DeltaChunkMode,
    PersistError, RETIRED_GEN, SNAPSHOT_MAGIC, SNAPSHOT_PAGE_SIZE, SNAPSHOT_PREAMBLE_LEN,
    SnapshotImageKind, TableSchemaDescriptor, TableSnapshotInfo, inspect_snapshot,
    parse_base_layout,
};

use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeNode};
use crate::manifest::{SnapshotManifest, TableImageIndex, TableImageRef, TablePersistMode};
use crate::schema::{
    OfflineChainExecutor, SchemaMigrationAudit, SchemaRegistry, table_schema_digest,
};

/// Content-addressed digest identifying a persisted [`SnapshotManifest`] in a [`BlobStore`].
pub type ManifestDigest = BlobId;

const DIGEST_FIELD_OFFSET: usize = 20;
const METADATA_LEN_FIELD_OFFSET: usize = 36;

/// Options controlling [`upgrade_template_snapshot`].
#[derive(Clone, Debug)]
pub struct TemplateUpgradeOptions {
    /// Target schema epoch to upgrade the template manifest and its tables to.
    pub target_schema_epoch: u32,
    /// Minimum warden build required to load the upgraded template manifest.
    /// The resulting manifest records `max(source.min_build, options.min_build)`.
    pub min_build: u32,
    /// Maximum data blob size cap when writing upgraded table images
    /// (defaults to [`DEFAULT_BLOB_CAP`]).
    pub blob_cap: usize,
    /// Optional explicit target [`TableSchemaDescriptor`]s keyed by table name.
    /// When omitted for a table, the final hop's registered `target_schema` in
    /// [`SchemaRegistry`] is used.
    pub target_schemas: HashMap<String, TableSchemaDescriptor>,
}

impl TemplateUpgradeOptions {
    /// Construct template upgrade options targeting `target_schema_epoch` and
    /// `min_build` with [`DEFAULT_BLOB_CAP`].
    pub fn new(target_schema_epoch: u32, min_build: u32) -> Self {
        Self {
            target_schema_epoch,
            min_build,
            blob_cap: DEFAULT_BLOB_CAP,
            target_schemas: HashMap::new(),
        }
    }

    /// Override the data blob size cap used when writing upgraded table images.
    pub fn with_blob_cap(mut self, blob_cap: usize) -> Self {
        self.blob_cap = blob_cap;
        self
    }

    /// Supply an explicit final [`TableSchemaDescriptor`] for `table_name`.
    pub fn with_target_schema(
        mut self,
        table_name: impl Into<String>,
        schema: TableSchemaDescriptor,
    ) -> Self {
        self.target_schemas.insert(table_name.into(), schema);
        self
    }
}

/// Summary returned by [`upgrade_template_snapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TemplateUpgradeResult {
    /// Content-addressed manifest digest (`source_digest` when `upgraded == false`,
    /// or the newly committed manifest digest when `upgraded == true`).
    pub manifest_digest: ManifestDigest,
    /// `true` if a new upgraded manifest was committed; `false` for a zero-write no-op.
    pub upgraded: bool,
    /// Source manifest's `schema_epoch`.
    pub source_schema_epoch: u32,
    /// Resulting manifest's `schema_epoch`.
    pub target_schema_epoch: u32,
    /// Resulting manifest's `min_build`.
    pub min_build: u32,
    /// Total schema upgrade hops applied across all tables in the template.
    pub steps_applied: usize,
    /// Number of unique memory/extent-tree/FS/GPU blob references reused zero-copy
    /// without reading or rewriting any guest memory data blobs.
    pub memory_blobs_reused: usize,
    /// Number of new table blobs written (distinct table data blobs + `TableImageIndex` blobs).
    pub table_blobs_written: usize,
    /// Total table data bytes written for upgraded table images.
    pub table_data_bytes_written: u64,
    /// Total index bytes written (`TableImageIndex`s + new `SnapshotManifest`).
    pub index_bytes_written: u64,
    /// Roll-forward migration audit covering all tables in the template manifest.
    pub audit: SchemaMigrationAudit,
}

/// Perform an offline zero-copy schema upgrade of a template snapshot in `store`
/// (M8 U8, `contracts.md` §9 hazard `B:F10.4`).
///
/// - Enforces roll-forward-only compatibility (`source.schema_epoch <= options.target_schema_epoch`
///   and every table's `schema_version <= options.target_schema_epoch`).
/// - Returns a zero-write no-op (`upgraded == false`, `table_blobs_written == 0`)
///   when the source manifest is already at `options.target_schema_epoch` with
///   `source.min_build >= options.min_build` and all tables are already at
///   `options.target_schema_epoch`.
/// - Never reads or rewrites guest memory data blobs; all memory extent blobs,
///   extent-tree nodes, file-content descriptors, filesystem roots, GPU metadata,
///   live tasks, and guest CPU descriptors are preserved zero-copy and kept
///   GC-reachable in the new manifest's `IndexEnvelope::refs`.
pub fn upgrade_template_snapshot(
    store: &dyn BlobStore,
    source_digest: ManifestDigest,
    registry: &SchemaRegistry,
    options: TemplateUpgradeOptions,
) -> Result<TemplateUpgradeResult, SnapshotError> {
    if options.blob_cap < PAGE_SIZE || !options.blob_cap.is_multiple_of(PAGE_SIZE) {
        return Err(SnapshotError::InvalidArgument(format!(
            "TemplateUpgradeOptions.blob_cap ({}) must be >= PAGE_SIZE ({PAGE_SIZE}) and page-aligned",
            options.blob_cap
        )));
    }

    // 1. Load and validate the source manifest.
    let source = SnapshotManifest::load(store, &source_digest)?;

    // 2. Enforce roll-forward-only compatibility at the manifest level and across all tables
    //    BEFORE writing a single blob to `store`.
    SchemaRegistry::check_epoch_roll_forward(
        "<manifest>",
        source.schema_epoch,
        options.target_schema_epoch,
    )?;
    let table_epochs: Vec<(&str, u32)> = source
        .table_entries
        .iter()
        .map(|t| (t.table_name.as_str(), t.schema_version))
        .collect();
    let audit = registry.audit_migration(&table_epochs, options.target_schema_epoch)?;

    // 3. Count reused memory/extent-tree/FS/GPU blobs from index metadata ONLY
    //    (NEVER reading any guest memory data blobs!).
    let memory_blobs_reused = count_reused_non_table_blobs(store, &source)?;

    // 4. Zero-write idempotent no-op check.
    let any_table_needs_upgrade = source
        .table_entries
        .iter()
        .any(|t| t.schema_version < options.target_schema_epoch);
    if source.schema_epoch == options.target_schema_epoch
        && source.min_build >= options.min_build
        && !any_table_needs_upgrade
    {
        return Ok(TemplateUpgradeResult {
            manifest_digest: source_digest,
            upgraded: false,
            source_schema_epoch: source.schema_epoch,
            target_schema_epoch: options.target_schema_epoch,
            min_build: source.min_build,
            steps_applied: 0,
            memory_blobs_reused,
            table_blobs_written: 0,
            table_data_bytes_written: 0,
            index_bytes_written: 0,
            audit,
        });
    }

    // 5. Upgrade ONLY table images whose schema_version < target_schema_epoch.
    let mut new_table_entries = Vec::with_capacity(source.table_entries.len());
    let mut steps_applied = 0usize;
    let mut table_blobs_written = 0usize;
    let mut table_data_bytes_written = 0u64;
    let mut index_bytes_written = 0u64;

    for entry in &source.table_entries {
        if entry.schema_version == options.target_schema_epoch {
            // Already at target epoch: reuse existing TableImageIndex blob zero-copy.
            new_table_entries.push(entry.clone());
            continue;
        }

        let hops = registry.resolve_roll_forward_chain(
            &entry.table_name,
            entry.schema_version,
            options.target_schema_epoch,
        )?;
        let hop_count = hops.len();

        let target_schema = options
            .target_schemas
            .get(&entry.table_name)
            .cloned()
            .or_else(|| hops.last().and_then(|h| h.target_schema.clone()))
            .ok_or_else(|| SnapshotError::SchemaUpgradeFailed {
                table_name: entry.table_name.clone(),
                from_epoch: entry.schema_version,
                to_epoch: options.target_schema_epoch,
                reason: "offline template upgrade requires target_schema on the final \
                         SchemaRegistry step or in TemplateUpgradeOptions::target_schemas"
                    .into(),
            })?;

        if target_schema.schema_version != options.target_schema_epoch {
            return Err(SnapshotError::SchemaUpgradeFailed {
                table_name: entry.table_name.clone(),
                from_epoch: entry.schema_version,
                to_epoch: options.target_schema_epoch,
                reason: format!(
                    "target_schema.schema_version ({}) does not match target_schema_epoch ({})",
                    target_schema.schema_version, options.target_schema_epoch
                ),
            });
        }

        // Read ONLY this table's TableImageIndex and table data slices.
        let idx = TableImageIndex::load_from(store, &entry.image_blob)?;
        let base_bytes = idx.load_base_bytes(store)?;
        let delta_vecs = idx.load_delta_layers(store)?;

        let upgraded_full_bytes = upgrade_table_image_bytes(
            &entry.table_name,
            entry.schema_version,
            options.target_schema_epoch,
            &base_bytes,
            &delta_vecs,
            hops,
            &target_schema,
        )?;

        let target_digest = table_schema_digest(&target_schema);
        let (new_idx, new_idx_id, data_bytes, idx_bytes) = TableImageIndex::store_full(
            store,
            options.blob_cap,
            &entry.table_name,
            target_schema.kind_id,
            target_schema.schema_version,
            target_digest,
            &upgraded_full_bytes,
        )?;

        let distinct_data_blobs: HashSet<BlobId> =
            new_idx.base_slices.iter().map(|s| s.blob_id).collect();
        table_blobs_written = table_blobs_written
            .saturating_add(distinct_data_blobs.len())
            .saturating_add(1);
        table_data_bytes_written = table_data_bytes_written.saturating_add(data_bytes);
        index_bytes_written = index_bytes_written.saturating_add(idx_bytes);
        steps_applied = steps_applied.saturating_add(hop_count);

        new_table_entries.push(TableImageRef {
            table_name: entry.table_name.clone(),
            kind_id: target_schema.kind_id,
            schema_version: target_schema.schema_version,
            schema_digest: target_digest,
            persist_mode: TablePersistMode::Full,
            image_blob: new_idx_id,
        });
    }

    // 6. Commit a brand-new content-addressed SnapshotManifest preserving ALL
    //    memory, extent-tree, file-content, FS, GPU, live-task, and CPU metadata.
    let mut new_manifest = source.clone();
    new_manifest.schema_epoch = options.target_schema_epoch;
    new_manifest.min_build = source.min_build.max(options.min_build);
    new_manifest.table_entries = new_table_entries;

    let (manifest_digest, manifest_meta) = new_manifest.commit(store)?;
    index_bytes_written = index_bytes_written.saturating_add(manifest_meta.size);

    Ok(TemplateUpgradeResult {
        manifest_digest,
        upgraded: true,
        source_schema_epoch: source.schema_epoch,
        target_schema_epoch: new_manifest.schema_epoch,
        min_build: new_manifest.min_build,
        steps_applied,
        memory_blobs_reused,
        table_blobs_written,
        table_data_bytes_written,
        index_bytes_written,
        audit,
    })
}

/// Count all unique memory extent-tree, memory data, FS root, and GPU blobs
/// referenced by `manifest` by inspecting ONLY index envelopes (never reading
/// any guest memory data blobs).
fn count_reused_non_table_blobs(
    store: &dyn BlobStore,
    manifest: &SnapshotManifest,
) -> Result<usize, SnapshotError> {
    let mut reused: HashSet<BlobId> = HashSet::new();

    if let Some(root) = manifest.memory_tree_root {
        collect_extent_tree_blobs(store, root, &mut reused)?;
    }
    for fs_root in &manifest.fs_roots {
        reused.insert(fs_root.root_blob);
    }
    if let Some(ref gpu) = manifest.gpu_meta {
        reused.insert(gpu.driver_state_blob);
        if let Some(gpu_root) = gpu.gpu_memory_tree_root {
            collect_extent_tree_blobs(store, gpu_root, &mut reused)?;
        }
    }

    Ok(reused.len())
}

fn collect_extent_tree_blobs(
    store: &dyn BlobStore,
    root: BlobId,
    reused: &mut HashSet<BlobId>,
) -> Result<(), SnapshotError> {
    let mut stack = vec![root];
    let mut visited_nodes: HashSet<BlobId> = HashSet::new();
    while let Some(node_id) = stack.pop() {
        if !visited_nodes.insert(node_id) {
            continue;
        }
        reused.insert(node_id);
        let node = ExtentTreeNode::load_from(store, &node_id)?;
        match node {
            ExtentTreeNode::Internal(children) => {
                for child in children {
                    stack.push(child.child);
                }
            }
            ExtentTreeNode::Leaf(entries) => {
                for entry in entries {
                    if let ExtentBacking::Blob { blob_id, .. } = entry.backing {
                        reused.insert(blob_id);
                    }
                }
            }
        }
    }
    Ok(())
}

// ===========================================================================
// Offline RVTB0001 table image materialization, upgrade, and re-encoding
// ===========================================================================

struct MaterializedChunk {
    header_bytes: Vec<u8>,
    column_bytes: Vec<Vec<u8>>,
}

fn upgrade_table_image_bytes(
    table_name: &str,
    from_epoch: u32,
    to_epoch: u32,
    base_bytes: &[u8],
    delta_vecs: &[Vec<u8>],
    hops: Vec<crate::schema::RegisteredStep>,
    target_schema: &TableSchemaDescriptor,
) -> Result<Vec<u8>, SnapshotError> {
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
            let dst_byte_len = align_up(
                chunk_len
                    .checked_mul(dst_stride)
                    .ok_or(PersistError::CorruptImage(
                        "target column byte size overflow",
                    ))
                    .map_err(map_persist)?,
                ps,
            );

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
                        let hdr_off = slot * 4;
                        let generation = u32::from_le_bytes([
                            src_chunk.header_bytes[hdr_off],
                            src_chunk.header_bytes[hdr_off + 1],
                            src_chunk.header_bytes[hdr_off + 2],
                            src_chunk.header_bytes[hdr_off + 3],
                        ]);
                        if (generation & 1) == 0 {
                            continue; // free or retired slot remains zero-initialized
                        }
                        row_slices.clear();
                        for (src_col_idx, src_col) in source_schema.columns.iter().enumerate() {
                            let s_off = slot * (src_col.elem_stride as usize);
                            let s_end = s_off + (src_col.elem_size as usize);
                            let cell = src_chunk.column_bytes[src_col_idx]
                                .get(s_off..s_end)
                                .ok_or(PersistError::CorruptImage("source row slice out of bounds"))
                                .map_err(map_persist)?;
                            row_slices.push(cell);
                        }
                        let row_index = ((chunk_idx as u32) << target_schema.chunk_shift)
                            .wrapping_add(slot as u32);
                        let d_off = slot * dst_stride;
                        let d_end = d_off + dst_elem_size;
                        executor
                            .transform_row(
                                row_index,
                                generation,
                                &row_slices,
                                dst_col_idx,
                                &mut dst_buf[d_off..d_end],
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
    let encoded = encode_full_rvtb_image(
        page_size,
        target_schema,
        effective_info.initial_generation,
        effective_info.retired_total,
        &effective_info.chunk_directory,
        &effective_info.chunk_free_state,
        &upgraded_chunks,
    );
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
    effective_info
        .schema
        .validate_exact_match(&delta_info.schema)?;

    let ps = effective_info.page_size as usize;
    let chunk_len = 1usize << effective_info.schema.chunk_shift;
    let hdr_byte_len = align_up(chunk_len * 4, ps);
    let col_byte_lens: Vec<usize> = effective_info
        .schema
        .columns
        .iter()
        .map(|c| align_up(chunk_len * (c.elem_stride as usize), ps))
        .collect();

    // Drop any chunks that are no longer Present in the updated directory.
    chunks.retain(|&idx, _| {
        delta_info
            .chunk_directory
            .get(idx)
            .is_some_and(|e| e.state == ChunkState::Present)
    });

    // Parse chunk delta records starting at `delta_info.metadata_len`.
    let mut pos = delta_info.metadata_len as usize;
    let chunk_record_count = read_u32(delta_bytes, &mut pos)? as usize;
    for _ in 0..chunk_record_count {
        let chunk_idx = read_u32(delta_bytes, &mut pos)? as usize;
        let mode_byte = read_u8(delta_bytes, &mut pos)?;
        let mode = match mode_byte {
            0 => DeltaChunkMode::OverlayExisting,
            1 => DeltaChunkMode::ReplaceZeroed,
            _ => return Err(PersistError::CorruptImage("unknown DeltaChunkMode tag")),
        };

        let entry = match mode {
            DeltaChunkMode::ReplaceZeroed => {
                let fresh = MaterializedChunk {
                    header_bytes: vec![0u8; hdr_byte_len],
                    column_bytes: col_byte_lens.iter().map(|&len| vec![0u8; len]).collect(),
                };
                chunks.insert(chunk_idx, fresh);
                chunks.get_mut(&chunk_idx).expect("just inserted")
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

        let hdr_page_count = read_u32(delta_bytes, &mut pos)? as usize;
        for _ in 0..hdr_page_count {
            let page_offset = read_u32(delta_bytes, &mut pos)? as usize;
            let byte_len = read_u32(delta_bytes, &mut pos)? as usize;
            let page_slice = read_slice(delta_bytes, &mut pos, byte_len)?;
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

        let col_delta_count = read_u32(delta_bytes, &mut pos)? as usize;
        for _ in 0..col_delta_count {
            let col_idx = read_u32(delta_bytes, &mut pos)? as usize;
            let page_count = read_u32(delta_bytes, &mut pos)? as usize;
            let col_buf = entry
                .column_bytes
                .get_mut(col_idx)
                .ok_or(PersistError::CorruptImage("delta col_idx out of bounds"))?;
            for _ in 0..page_count {
                let page_offset = read_u32(delta_bytes, &mut pos)? as usize;
                let byte_len = read_u32(delta_bytes, &mut pos)? as usize;
                let page_slice = read_slice(delta_bytes, &mut pos, byte_len)?;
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

    if pos != delta_bytes.len() {
        return Err(PersistError::CorruptImage(
            "unexpected trailing bytes in delta snapshot",
        ));
    }

    effective_info.image_digest = delta_info.image_digest;
    effective_info.retired_total = delta_info.retired_total;
    effective_info.chunk_directory = delta_info.chunk_directory;
    effective_info.chunk_free_state = delta_info.chunk_free_state;
    Ok(())
}

fn read_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], PersistError> {
    let end = pos
        .checked_add(len)
        .ok_or(PersistError::CorruptImage("delta reader offset overflow"))?;
    let slice = buf
        .get(*pos..end)
        .ok_or(PersistError::CorruptImage("delta unexpected EOF"))?;
    *pos = end;
    Ok(slice)
}

fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, PersistError> {
    Ok(read_slice(buf, pos, 1)?[0])
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, PersistError> {
    let b = read_slice(buf, pos, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn encode_full_rvtb_image(
    page_size: u32,
    schema: &TableSchemaDescriptor,
    initial_generation: u32,
    retired_total: u64,
    chunk_directory: &[ChunkDirEntry],
    chunk_free_state: &[ChunkFreeState],
    chunks: &[(usize, MaterializedChunk)],
) -> Vec<u8> {
    let ps = page_size as usize;
    let mut out = Vec::new();

    // Preamble (40 bytes)
    out.extend_from_slice(&SNAPSHOT_MAGIC);
    out.push(SnapshotImageKind::Full as u8);
    out.push(0u8); // flags
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&page_size.to_le_bytes());
    out.extend_from_slice(&(SNAPSHOT_PAGE_SIZE as u32).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // image_digest placeholder [20..28]
    out.extend_from_slice(&0u64.to_le_bytes()); // parent_digest = 0 for Full
    out.extend_from_slice(&0u32.to_le_bytes()); // metadata_len placeholder [36..40]
    debug_assert_eq!(out.len(), SNAPSHOT_PREAMBLE_LEN);

    encode_schema(&mut out, schema);
    out.extend_from_slice(&initial_generation.to_le_bytes());
    out.extend_from_slice(&retired_total.to_le_bytes());
    encode_chunk_directory(&mut out, chunk_directory);
    encode_chunk_free_state(&mut out, chunk_free_state);

    let col_count = schema.columns.len();
    let per_chunk_placement = col_count * 12 + 16;
    let placement_table_len = chunks.len() * per_chunk_placement + 4;
    let metadata_end = out.len() + placement_table_len;
    let data_start = align_up(metadata_end, ps);

    out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    let mut cursor = data_start as u64;
    for (chunk_idx, chunk) in chunks {
        out.extend_from_slice(&(*chunk_idx as u32).to_le_bytes());
        out.extend_from_slice(&cursor.to_le_bytes());
        out.extend_from_slice(&(chunk.header_bytes.len() as u32).to_le_bytes());
        cursor += chunk.header_bytes.len() as u64;
        for col_buf in &chunk.column_bytes {
            out.extend_from_slice(&cursor.to_le_bytes());
            out.extend_from_slice(&(col_buf.len() as u32).to_le_bytes());
            cursor += col_buf.len() as u64;
        }
    }
    debug_assert_eq!(out.len(), metadata_end);

    let meta_len_u32 = u32::try_from(metadata_end).expect("RVTB metadata exceeds u32::MAX");
    out[METADATA_LEN_FIELD_OFFSET..METADATA_LEN_FIELD_OFFSET + 4]
        .copy_from_slice(&meta_len_u32.to_le_bytes());

    out.resize(data_start, 0);
    for (_, chunk) in chunks {
        out.extend_from_slice(&chunk.header_bytes);
        for col_buf in &chunk.column_bytes {
            out.extend_from_slice(col_buf);
        }
    }

    let digest = fnv1a_64_image(&out);
    out[DIGEST_FIELD_OFFSET..DIGEST_FIELD_OFFSET + 8].copy_from_slice(&digest.to_le_bytes());
    out
}

fn encode_schema(out: &mut Vec<u8>, schema: &TableSchemaDescriptor) {
    out.extend_from_slice(&schema.kind_id.to_le_bytes());
    encode_str(out, &schema.kind_name);
    out.extend_from_slice(&schema.schema_version.to_le_bytes());
    out.extend_from_slice(&schema.chunk_shift.to_le_bytes());
    encode_column_descriptor(out, &schema.header);
    out.extend_from_slice(&(schema.columns.len() as u32).to_le_bytes());
    for col in &schema.columns {
        encode_column_descriptor(out, col);
    }
}

fn encode_column_descriptor(out: &mut Vec<u8>, col: &ColumnDescriptor) {
    out.extend_from_slice(&col.column_id.to_le_bytes());
    encode_str(out, &col.name);
    out.push(col.kind as u8);
    out.extend_from_slice(&col.elem_size.to_le_bytes());
    out.extend_from_slice(&col.elem_stride.to_le_bytes());
    out.extend_from_slice(&col.schema_version.to_le_bytes());
    out.push(u8::from(col.persisted));
    out.push(u8::from(col.direct_map_compatible));
}

fn encode_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len()).expect("schema name exceeds u16::MAX bytes");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_chunk_directory(out: &mut Vec<u8>, dir: &[ChunkDirEntry]) {
    out.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    for e in dir {
        let state = match e.state {
            ChunkState::Absent => 0u8,
            ChunkState::Present => 1u8,
            ChunkState::Retired => 3u8,
            ChunkState::Releasing => {
                if e.gen_floor >= RETIRED_GEN {
                    3u8
                } else {
                    0u8
                }
            }
        };
        out.push(state);
        out.push(u8::from(e.dirty));
        out.extend_from_slice(&e.gen_floor.to_le_bytes());
        out.extend_from_slice(&e.live_count.to_le_bytes());
        out.extend_from_slice(&e.retired_count.to_le_bytes());
    }
}

fn encode_chunk_free_state(out: &mut Vec<u8>, free_states: &[ChunkFreeState]) {
    out.extend_from_slice(&(free_states.len() as u32).to_le_bytes());
    for fs in free_states {
        out.extend_from_slice(&(fs.chunk_idx as u32).to_le_bytes());
        out.extend_from_slice(&fs.live_count.to_le_bytes());
        out.extend_from_slice(&fs.retired_count.to_le_bytes());
        out.extend_from_slice(&fs.free_count.to_le_bytes());
        out.extend_from_slice(&(fs.free_bitmap.len() as u32).to_le_bytes());
        for &word in &fs.free_bitmap {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
}

#[inline]
fn align_up(len: usize, align: usize) -> usize {
    len.checked_add(align - 1).expect("align_up overflow") & !(align - 1)
}

fn fnv1a_64_image(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET_BASIS;
    let digest_end = DIGEST_FIELD_OFFSET + 8;
    for &b in &bytes[..DIGEST_FIELD_OFFSET] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    for _ in 0..8 {
        h = h.wrapping_mul(PRIME);
    }
    for &b in &bytes[digest_end..] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    if h == 0 { 1 } else { h }
}
