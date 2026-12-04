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

mod table_rewrite;

use std::collections::{HashMap, HashSet};

use rvisor_blob::{BlobId, BlobStore, DEFAULT_BLOB_CAP};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::TableSchemaDescriptor;

use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeNode};
use crate::manifest::{SnapshotManifest, TableImageIndex, TableImageRef, TablePersistMode};
use crate::schema::{SchemaMigrationAudit, SchemaRegistry, table_schema_digest};
use table_rewrite::{upgrade_table_image_bytes, verify_table_image_index_matches_ref};

/// Content-addressed digest identifying a persisted [`SnapshotManifest`] in a [`BlobStore`].
pub type ManifestDigest = BlobId;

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
        verify_table_image_index_matches_ref(entry, &idx)?;
        let base_bytes = idx.load_base_bytes(store)?;
        let delta_vecs = idx.load_delta_layers(store)?;

        let upgraded_full_bytes = upgrade_table_image_bytes(
            entry,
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
