//! Snapshot restore/clone engine entrypoints (`RestoreOptions`, `RestoreInput`,
//! `RestoreResult`, image-mapping restore, and `SnapshotEngine::restore_*`).

use std::collections::HashMap;
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore, DEFAULT_FETCH_UNIT};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, MAP_STACK};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{Platform, Prot, host};
use rvisor_kernel_frames::{ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{FileBacking, Madvise, MappingFlags, MmManager};
use rvisor_kernel_table::{
    DeferredList, Handle, PersistError, RegisteredThread, TableSchemaUpgrade, TableSnapshotInfo,
};
use rvisor_kernel_task::{ClockOffsets, ClockRebase, TaskTables};
use rvisor_protocol::JobId;

#[cfg(doc)]
use super::backing::WAN_PRELOAD_MAX_GAP_BYTES;
use super::backing::{
    DEFAULT_PRELOAD_MAX_GAP_BYTES, PreloadReport, SnapshotExtentBacking, WarmPageCache,
};
use super::shared::{
    RestoreMmCleanupGuard, SharedObjectKind, SharedSliceReleaseGuard, classify_shared_objects,
    populate_fc_from_warm_runs, restore_shared_anon_extent,
};
use super::{
    CloneContext, CloneResetHook, HostResourceRebuilder, IdentityRewriteHook, PAGE_SIZE_U64,
    RebuildContext, RestoreMode, SnapshotTableTarget,
};
use crate::capture::{
    LazyBackedRange, SnapshotEngine, SnapshotLineage, TableLineage, hash_dir_and_free,
};
use crate::error::SnapshotError;
use crate::extent_tree::{
    ExtentBacking, ExtentTreeReader, is_shared_anon_object_id, shared_anon_raw_id,
};
use crate::manifest::{SnapshotManifest, SnapshotParts, TableImageIndex, VmaSnapshotDesc};
use crate::profile::{BlobProfile, BlobProfileRecorder};
use crate::schema::SchemaRegistry;

/// Options controlling [`SnapshotEngine::restore_snapshot`].
#[derive(Clone, Debug)]
pub struct RestoreOptions {
    pub mode: RestoreMode,
    /// Running warden build number checked against `manifest.min_build`.
    pub current_build: u32,
    /// Fetch unit in 4 KiB pages for lazy [`SnapshotExtentBacking`] (default:
    /// `DEFAULT_FETCH_UNIT / PAGE_SIZE` = 64 pages = 256 KiB).
    pub fetch_unit_pages: u32,
    /// When `true`, a lazy page-in reads the whole fetch unit that holds the faulting
    /// page, at a multiple of the unit from byte zero of its blob (clamped to the extent
    /// and the mapping). When `false`, it reads from the faulting page forward. Default
    /// `true`: see "Fetch from the fault or from the blob unit" in `BENCHMARKS.md`.
    pub blob_aligned_fetch: bool,
    /// Optional [`BlobProfile`] used to warm-preload hot ranges on restore.
    pub preload_profile: Option<BlobProfile>,
    /// Maximum byte budget for [`Self::preload_profile`] (default: `usize::MAX`).
    pub preload_budget_bytes: usize,
    /// Maximum inter-range byte gap coalesced during [`Self::preload_profile`]
    /// (default: [`DEFAULT_PRELOAD_MAX_GAP_BYTES`] = `0`; set to
    /// [`WAN_PRELOAD_MAX_GAP_BYTES`] for high-RTT remote object stores).
    pub preload_max_gap_bytes: u32,
    /// When `true` and [`Self::preload_profile`] populated warm pages, bulk-install
    /// contiguous preloaded runs into `FileContent` and guest page tables during
    /// restore instead of demand-faulting them page-by-page.
    pub bulk_map_preloaded: bool,
    /// Optional profile key enabling first-touch recording into a new [`BlobProfileRecorder`].
    pub record_profile_key: Option<String>,
    /// Poll event mask broadcast to wait queues during S5b clone reset (`POLLERR | POLLHUP`).
    pub clone_reset_events: u32,
}

impl RestoreOptions {
    /// Construct options for `RestoreMode::Resume`.
    pub fn resume(current_build: u32) -> Self {
        Self {
            mode: RestoreMode::Resume,
            current_build,
            fetch_unit_pages: (DEFAULT_FETCH_UNIT / PAGE_SIZE) as u32,
            blob_aligned_fetch: true,
            preload_profile: None,
            preload_budget_bytes: usize::MAX,
            preload_max_gap_bytes: DEFAULT_PRELOAD_MAX_GAP_BYTES,
            bulk_map_preloaded: true,
            record_profile_key: None,
            clone_reset_events: 0x18, // POLLERR | POLLHUP
        }
    }

    /// Construct options for `RestoreMode::Clone`.
    pub fn clone_sandbox(
        current_build: u32,
        new_job_id: JobId,
        new_network_identity: Option<String>,
    ) -> Self {
        let mut opts = Self::resume(current_build);
        opts.mode = RestoreMode::Clone {
            new_job_id,
            new_network_identity,
        };
        opts
    }
}

/// Subsystems and hooks supplied to [`SnapshotEngine::restore_snapshot`].
pub struct RestoreInput<'a, P: Platform> {
    pub schema_registry: &'a SchemaRegistry,
    pub clock_rebase: &'a ClockRebase,
    pub tasks: Option<&'a TaskTables>,
    pub mm: Option<&'a MmManager<P>>,
    pub thread: Option<&'a RegisteredThread>,
    pub deferred: Option<&'a mut DeferredList>,
    pub tables: &'a mut [&'a mut dyn SnapshotTableTarget],
    pub resource_rebuilders: &'a [&'a dyn HostResourceRebuilder],
    pub identity_hook: Option<&'a dyn IdentityRewriteHook>,
    pub clone_hooks: &'a [&'a dyn CloneResetHook],
}

/// Summary returned by [`SnapshotEngine::restore_snapshot`].
pub struct RestoreResult {
    pub manifest_id: BlobId,
    pub manifest: SnapshotManifest,
    pub effective_job_id: JobId,
    pub sandbox_epoch: u64,
    pub clock_offsets: ClockOffsets,
    /// Fresh 32-byte CSPRNG seed generated via `host().fill_random` (present iff `Clone`).
    pub reseeded_rng_seed: Option<[u8; 32]>,
    pub restored_tables: Vec<(String, TableSnapshotInfo)>,
    pub restored_spaces: Vec<(u64, Handle<AddressSpace>)>,
    pub restored_files: Vec<(u64, Handle<FileContent>)>,
    /// Internal lazy-backing [`FileContent`] handles attached to restored anonymous/ELF/brk VMAs.
    /// Callers MUST destroy these via `mm.destroy_file_content(thread, fc)` after
    /// `mm.destroy_address_space(thread, as_handle)` so `ExtentPool::live_frames()` returns `0`.
    pub lazy_backing_files: Vec<Handle<FileContent>>,
    pub extent_tree: Option<Arc<ExtentTreeReader>>,
    pub warm_cache: Option<Arc<WarmPageCache>>,
    pub preload_report: PreloadReport,
    pub profile_recorder: Option<Arc<BlobProfileRecorder>>,
    pub backings: Vec<Arc<SnapshotExtentBacking>>,
    pub lineage: SnapshotLineage,
    pub rebuild_hooks_invoked: Vec<String>,
    pub clone_hooks_invoked: Vec<String>,
    pub clone_waiter_task_wakes: usize,
    pub clone_waiter_deferred_wakes: usize,
}

/// Clean pages fault from the mounted image. Restore only private CoW pages
/// present in the address-space tree, including all-zero overrides.
#[allow(clippy::too_many_arguments)]
fn restore_image_mapping<P: Platform>(
    mm: &MmManager<P>,
    thread: &RegisteredThread,
    space: Handle<AddressSpace>,
    vma: &VmaSnapshotDesc,
    fc: Handle<FileContent>,
    oid: u64,
    tree: &ExtentTreeReader,
    store: &dyn BlobStore,
    lineage: &mut SnapshotLineage,
) -> Result<(), SnapshotError> {
    let flags = MappingFlags(vma.flags);
    let prot = Prot(vma.prot);
    let mut pages = Vec::new();
    if !flags.is_shared() {
        let count = u32::try_from(vma.len.div_ceil(PAGE_SIZE_U64))
            .map_err(|_| SnapshotError::InvalidManifest("image mapping too large".into()))?;
        pages = tree.lookup_range(oid, vma.start / PAGE_SIZE_U64, count)?;
    }
    let install = if pages.is_empty() {
        prot
    } else {
        Prot::READ.union(Prot::WRITE)
    };
    mm.mmap_file_ext(
        thread,
        space,
        vma.start,
        vma.len,
        install,
        MAP_FIXED
            | if flags.contains(MappingFlags::STACK) {
                MAP_STACK
            } else {
                0
            }
            | if flags.is_shared() {
                MAP_SHARED
            } else {
                MAP_PRIVATE
            },
        fc,
        vma.file_offset,
        MappingFlags(flags.0 & MappingFlags::NO_MAYWRITE.0),
    )?;
    for run in pages {
        let start = run.page_start * PAGE_SIZE_U64;
        // The packer bounds data blobs. Explicit zero runs can be much larger,
        // so install them a page at a time.
        match run.backing {
            ExtentBacking::Zero { .. } => {
                for n in 0..run.page_count {
                    mm.copy_out(space, start + u64::from(n) * PAGE_SIZE_U64, &[0; PAGE_SIZE])?;
                }
            }
            ExtentBacking::Blob {
                blob_id,
                blob_offset,
                len,
            } => {
                let bytes = store.get_range(&blob_id, u64::from(blob_offset), len as usize)?;
                if bytes.len() != run.page_count as usize * PAGE_SIZE {
                    return Err(SnapshotError::InvalidExtentTree(
                        "short private image page run".into(),
                    ));
                }
                mm.copy_out(space, start, &bytes)?;
            }
            ExtentBacking::Peer { .. } => {
                return Err(SnapshotError::InvalidManifest(
                    "private image page references a peer".into(),
                ));
            }
        }
        // A later incremental checkpoint must remove a restored CoW page if
        // the guest unmaps it or drops it with madvise before that checkpoint.
        let records = lineage.clean_pages.entry(oid).or_default();
        for p in 0..run.page_count {
            records.insert(
                run.page_start + u64::from(p),
                crate::capture::CleanPageRecord {
                    extent_id: None,
                    extent_page: 0,
                    backing: run.backing.subslice_pages(p, 1)?,
                },
            );
        }
    }
    if install != prot {
        mm.mprotect(thread, space, vma.start, vma.len, prot)?;
    }
    Ok(())
}

impl SnapshotEngine {
    /// Restore a sandbox lazily from `manifest_id` in `store` (supporting both
    /// S5a `Resume` and S5b `Clone`, single/multi-hop schema upgrades, and
    /// `BlobProfile` warm preload).
    ///
    /// **Issue #100 invariant:** `manifest.parent_manifest` is NEVER read!
    pub fn restore_snapshot<P: Platform>(
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        options: RestoreOptions,
        input: &mut RestoreInput<'_, P>,
    ) -> Result<RestoreResult, SnapshotError> {
        // 1. Load & validate ONLY this snapshot's manifest (NEVER read parent_manifest!).
        let manifest = SnapshotManifest::load(store.as_ref(), manifest_id)?;
        Self::restore_with_image_files(store, manifest_id, manifest, options, input, |_, _| {
            Err(SnapshotError::InvalidManifest(
                "image mapping requires a mounted image root".into(),
            ))
        })
    }

    /// Restore from a verified manifest, resolving image mappings through the same
    /// file cache used by the guest's descriptors and pathname lookups.
    pub fn restore_with_image_files<P: Platform>(
        store: &Arc<dyn BlobStore>,
        manifest_id: &BlobId,
        manifest: SnapshotManifest,
        options: RestoreOptions,
        input: &mut RestoreInput<'_, P>,
        mut with_image_file: impl FnMut(
            u32,
            &mut dyn FnMut(Handle<FileContent>) -> Result<(), SnapshotError>,
        ) -> Result<(), SnapshotError>,
    ) -> Result<RestoreResult, SnapshotError> {
        SchemaRegistry::check_build_compat(manifest.min_build, options.current_build)?;

        if let Some(mm) = input.mm {
            let plat_arch = mm.platform().caps().arch;
            let arch_matches = matches!(
                (manifest.arch, plat_arch),
                (
                    rvisor_protocol::HostArch::Arm64,
                    rvisor_kernel_arch::ArchKind::Arm64
                ) | (
                    rvisor_protocol::HostArch::X86_64,
                    rvisor_kernel_arch::ArchKind::X86_64
                )
            );
            if !arch_matches {
                return Err(SnapshotError::InvalidManifest(format!(
                    "snapshot manifest arch {:?} does not match target platform arch {:?}",
                    manifest.arch, plat_arch
                )));
            }
            let dst_fp = mm.platform().caps().fp_state;
            for task in &manifest.live_tasks {
                if let Some(ref ext) = task.fp_ext {
                    crate::cpu_compat::validate_fp_ext_compat(ext, dst_fp)?;
                }
            }
        }

        let mut lineage = SnapshotLineage::with_family(manifest.family_id);
        lineage.last_manifest = Some(*manifest_id);
        lineage.last_memory_tree_root = manifest.memory_tree_root;

        // 2. Restore every registered table target via TableImageIndex + SchemaRegistry.
        let mut restored_tables = Vec::with_capacity(input.tables.len());
        for target in input.tables.iter_mut() {
            let name = target.table_name().to_owned();
            let entry = manifest
                .table_entry(&name)
                .ok_or_else(|| SnapshotError::TableNotFound(name.clone()))?;
            let target_schema = target.target_schema();
            let upgrade = input.schema_registry.resolve_upgrade(
                &name,
                entry.schema_version,
                target_schema.schema_version,
            )?;

            let idx = TableImageIndex::load_from(store.as_ref(), &entry.image_blob)?;
            let base_bytes = idx.load_base_bytes(store.as_ref())?;
            let delta_vecs = idx.load_delta_layers(store.as_ref())?;
            let delta_slices: Vec<&[u8]> = delta_vecs.iter().map(Vec::as_slice).collect();

            let upgrade_ref: Option<&dyn TableSchemaUpgrade> = match upgrade.as_deref() {
                Some(u) => Some(u),
                None => None,
            };
            let info = target
                .restore_from_images(&base_bytes, &delta_slices, upgrade_ref)
                .map_err(|e| match e {
                    PersistError::UnsupportedSchemaUpgrade {
                        from_version,
                        to_version,
                        reason,
                    } => SnapshotError::SchemaUpgradeFailed {
                        table_name: name.clone(),
                        from_epoch: from_version,
                        to_epoch: to_version,
                        reason,
                    },
                    other => SnapshotError::Persist(other),
                })?;

            lineage.tables.insert(
                name.clone(),
                TableLineage {
                    index: idx,
                    index_blob: entry.image_blob,
                    last_digest: info.image_digest,
                    last_retired_total: info.retired_total,
                    last_dir_free_digest: hash_dir_and_free(
                        &info.chunk_directory,
                        &info.chunk_free_state,
                    ),
                },
            );
            restored_tables.push((name, info));
        }

        // 3. Lazy memory restore over single ExtentTree root + optional BlobProfile preload.
        let profile_recorder = options
            .record_profile_key
            .as_ref()
            .map(|k| Arc::new(BlobProfileRecorder::new(k.clone())));

        let mut mm_guard = RestoreMmCleanupGuard {
            mm: input.mm,
            thread: input.thread,
            spaces: Vec::new(),
            files: Vec::new(),
            lazy_files: Vec::new(),
            armed: true,
        };
        let mut backings = Vec::new();
        let mut extent_tree: Option<Arc<ExtentTreeReader>> = None;
        let mut warm_cache: Option<Arc<WarmPageCache>> = None;
        let mut preload_report = PreloadReport::default();

        if manifest.parts.contains(SnapshotParts::MEMORY)
            && let Some(tree_root) = manifest.memory_tree_root
        {
            let tree = Arc::new(ExtentTreeReader::new(Arc::clone(store), tree_root));
            let cache = Arc::new(WarmPageCache::new());
            if let Some(ref prof) = options.preload_profile {
                preload_report = cache.preload_from_profile_with_gap(
                    store.as_ref(),
                    &tree,
                    prof,
                    options.preload_budget_bytes,
                    options.preload_max_gap_bytes,
                )?;
            }

            if let Some(mm) = input.mm {
                let thread = input.thread.ok_or_else(|| {
                    SnapshotError::InvalidArgument(
                        "RestoreInput.thread is required when restoring into MmManager".into(),
                    )
                })?;

                let mut fc_sizes: HashMap<u64, u64> =
                    HashMap::with_capacity(manifest.file_contents.len());
                for fc_desc in &manifest.file_contents {
                    if fc_sizes.insert(fc_desc.object_id, fc_desc.size).is_some() {
                        return Err(SnapshotError::InvalidManifest(format!(
                            "duplicate FileContentDesc object_id {:#x}",
                            fc_desc.object_id
                        )));
                    }
                }

                let shared_kinds = classify_shared_objects(&manifest, &fc_sizes)?;
                let mut shared_slice_guard = SharedSliceReleaseGuard {
                    pool: mm.pool(),
                    slices: Vec::new(),
                };
                let mut shared_anon_slices: HashMap<u64, ExtentSlice> = HashMap::new();
                let mut fc_by_oid: HashMap<u64, (Handle<FileContent>, u64)> = HashMap::new();
                for fc_desc in &manifest.file_contents {
                    if let Some(raw_shared_id) = shared_anon_raw_id(fc_desc.object_id) {
                        lineage.next_shared_anon_id = lineage
                            .next_shared_anon_id
                            .max(raw_shared_id.saturating_add(1));
                        match shared_kinds.get(&fc_desc.object_id).copied() {
                            Some(SharedObjectKind::Anon) => {
                                let total_pages = u32::try_from(fc_desc.size / PAGE_SIZE_U64)
                                    .map_err(|_| {
                                        SnapshotError::InvalidManifest(format!(
                                            "shared_anon object_id {:#x} exceeds u32 pages",
                                            fc_desc.object_id
                                        ))
                                    })?;
                                let slice = restore_shared_anon_extent(
                                    &mut shared_slice_guard,
                                    store.as_ref(),
                                    &tree,
                                    &cache,
                                    profile_recorder.as_deref(),
                                    fc_desc.object_id,
                                    total_pages,
                                    &mut lineage,
                                )?;
                                shared_anon_slices.insert(fc_desc.object_id, slice);
                                lineage
                                    .shared_anon_extents
                                    .insert(slice.extent, (fc_desc.object_id, 0));
                                continue;
                            }
                            None => {
                                return Err(SnapshotError::InvalidManifest(format!(
                                    "shared_anon object_id {:#x} is not referenced by any VMA",
                                    fc_desc.object_id
                                )));
                            }
                            Some(SharedObjectKind::File) => {}
                        }
                    }
                    let max_file_pages = fc_desc.size.div_ceil(PAGE_SIZE_U64);
                    let backing = Arc::new(
                        SnapshotExtentBacking::new(
                            Arc::clone(store),
                            Arc::clone(&tree),
                            fc_desc.object_id,
                            0,
                            options.fetch_unit_pages,
                            Some(Arc::clone(&cache)),
                            profile_recorder.clone(),
                        )
                        .with_max_file_pages(max_file_pages)
                        .with_blob_aligned_units(options.blob_aligned_fetch),
                    );
                    let fc_handle = mm.create_file_content_with_backing(
                        thread,
                        fc_desc.size,
                        Arc::clone(&backing) as Arc<dyn FileBacking>,
                    )?;
                    if is_shared_anon_object_id(fc_desc.object_id) {
                        mm_guard.lazy_files.push(fc_handle);
                        lineage.shared_anon_fcs.insert(fc_handle, fc_desc.object_id);
                    } else {
                        mm_guard.files.push((fc_desc.object_id, fc_handle));
                    }
                    if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                        let runs =
                            cache.contiguous_runs_in_range(fc_desc.object_id, 0, max_file_pages);
                        if !runs.is_empty() {
                            populate_fc_from_warm_runs(
                                mm,
                                fc_handle,
                                0,
                                runs,
                                profile_recorder.as_deref(),
                                fc_desc.object_id,
                            )?;
                        }
                    }
                    fc_by_oid.insert(fc_desc.object_id, (fc_handle, fc_desc.size));
                    backings.push(backing);
                    if max_file_pages > 0 {
                        lineage.lazy_backed_objects.insert(fc_desc.object_id);
                        lineage
                            .lazy_backed_ranges
                            .entry(fc_desc.object_id)
                            .or_default()
                            .push(LazyBackedRange {
                                page_start: 0,
                                page_end: max_file_pages,
                                file_content: fc_handle,
                                base_file_page: 0,
                            });
                    }
                }

                for space_desc in &manifest.memory_spaces {
                    let as_handle = mm.create_address_space(thread)?;
                    mm_guard.spaces.push((space_desc.object_id, as_handle));
                    if space_desc.brk_start != 0 {
                        let _ = mm.init_brk(as_handle, space_desc.brk_start);
                        if space_desc.brk_current > space_desc.brk_start {
                            let _ = mm.brk(thread, as_handle, space_desc.brk_current);
                        }
                    }
                    let mut space_has_lazy = false;
                    for vma in &space_desc.vmas {
                        let vma_flags = MappingFlags(vma.flags);
                        if vma_flags.is_immutable() {
                            continue;
                        }
                        let prot = Prot(vma.prot);
                        if let Some(inode) = vma
                            .file_object_id
                            .and_then(crate::extent_tree::image_file_inode)
                        {
                            with_image_file(inode, &mut |fc| {
                                restore_image_mapping(
                                    mm,
                                    thread,
                                    as_handle,
                                    vma,
                                    fc,
                                    space_desc.object_id,
                                    &tree,
                                    store.as_ref(),
                                    &mut lineage,
                                )
                            })?;
                            continue;
                        }
                        if vma_flags.is_shared() && vma_flags.is_anonymous() {
                            let abi_flags = MAP_SHARED
                                | MAP_ANONYMOUS
                                | MAP_FIXED
                                | if vma_flags.contains(MappingFlags::STACK) {
                                    MAP_STACK
                                } else {
                                    0
                                };
                            if let Some(fid) = vma.file_object_id
                                && let Some(&slice) = shared_anon_slices.get(&fid)
                            {
                                mm.mmap_anonymous(
                                    thread, as_handle, vma.start, vma.len, prot, abi_flags,
                                )?;
                                let sub = slice.subrange(
                                    (vma.file_offset / PAGE_SIZE_U64) as u32,
                                    (vma.len / PAGE_SIZE_U64) as u32,
                                )?;
                                mm.map_shared_anon_slice(as_handle, vma.start, sub)?;
                                continue;
                            }
                            if vma.file_object_id.is_none() {
                                mm.mmap_anonymous(
                                    thread, as_handle, vma.start, vma.len, prot, abi_flags,
                                )?;
                                continue;
                            }
                        }
                        if vma_flags.is_shared()
                            && let Some(fid) = vma.file_object_id
                            && let Some(&(fc_handle, _)) = fc_by_oid.get(&fid)
                        {
                            mm.mmap_file(
                                thread,
                                as_handle,
                                vma.start,
                                vma.len,
                                prot,
                                MAP_SHARED | MAP_FIXED,
                                fc_handle,
                                vma.file_offset,
                            )?;
                            if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                                preload_report.pages_bulk_mapped +=
                                    mm.prefault_file_range(as_handle, vma.start, vma.len)?;
                            }
                            continue;
                        }

                        // Anonymous / brk / ELF / MAP_PRIVATE file-backed VMA restored lazily!
                        let base_page_offset = vma.start / PAGE_SIZE_U64;
                        let max_vma_pages = vma.len.div_ceil(PAGE_SIZE_U64);
                        let mut backing_raw = SnapshotExtentBacking::new(
                            Arc::clone(store),
                            Arc::clone(&tree),
                            space_desc.object_id,
                            base_page_offset,
                            options.fetch_unit_pages,
                            Some(Arc::clone(&cache)),
                            profile_recorder.clone(),
                        )
                        .with_max_file_pages(max_vma_pages)
                        .with_blob_aligned_units(options.blob_aligned_fetch)
                        .with_direct_private(!vma_flags.is_shared());
                        let file_link = vma
                            .file_object_id
                            .filter(|fid| fc_by_oid.contains_key(fid))
                            .map(|fid| (fid, vma.file_offset / PAGE_SIZE_U64));
                        if let Some((fid, file_page)) = file_link {
                            backing_raw = backing_raw.with_fallback_object(fid, file_page);
                        }
                        let backing = Arc::new(backing_raw);
                        let lazy_fc = mm.create_file_content_with_backing(
                            thread,
                            vma.len,
                            Arc::clone(&backing) as Arc<dyn FileBacking>,
                        )?;
                        mm_guard.lazy_files.push(lazy_fc);
                        let abi_flags = if vma_flags.is_shared() {
                            MAP_SHARED | MAP_FIXED
                        } else {
                            MAP_PRIVATE | MAP_FIXED
                        };
                        mm.mmap_file(
                            thread, as_handle, vma.start, vma.len, prot, abi_flags, lazy_fc, 0,
                        )?;
                        if options.bulk_map_preloaded && preload_report.pages_preloaded > 0 {
                            let vma_page_end = base_page_offset.saturating_add(max_vma_pages);
                            let runs = cache.take_contiguous_runs_in_range(
                                space_desc.object_id,
                                base_page_offset,
                                vma_page_end,
                            );
                            if !runs.is_empty() {
                                populate_fc_from_warm_runs(
                                    mm,
                                    lazy_fc,
                                    base_page_offset,
                                    runs,
                                    profile_recorder.as_deref(),
                                    space_desc.object_id,
                                )?;
                                preload_report.pages_bulk_mapped +=
                                    mm.prefault_file_range(as_handle, vma.start, vma.len)?;
                            }
                        }
                        backings.push(backing);
                        if let Some(link) = file_link {
                            lineage.lazy_file_links.insert(lazy_fc, link);
                        }
                        if max_vma_pages > 0 {
                            let page_end =
                                base_page_offset.checked_add(max_vma_pages).ok_or_else(|| {
                                    SnapshotError::InvalidManifest(
                                        "restored VMA page range overflow".into(),
                                    )
                                })?;
                            lineage
                                .lazy_backed_ranges
                                .entry(space_desc.object_id)
                                .or_default()
                                .push(LazyBackedRange {
                                    page_start: base_page_offset,
                                    page_end,
                                    file_content: lazy_fc,
                                    base_file_page: 0,
                                });
                            space_has_lazy = true;
                        }
                    }
                    for vma in &space_desc.vmas {
                        let vma_flags = MappingFlags(vma.flags);
                        if !vma_flags.is_immutable() && vma_flags.is_dontfork() {
                            mm.madvise(thread, as_handle, vma.start, vma.len, Madvise::DontFork)?;
                        }
                    }
                    if space_has_lazy {
                        lineage.lazy_backed_objects.insert(space_desc.object_id);
                    }
                }
                // NOTE: Do NOT walk `tree.collect_all()` into a per-page `HashMap` here!
                // Startup stays strictly O(VMAs + FileContents + hot BlobProfile); subsequent
                // delta snapshots resolve base pointers on-demand through `ExtentTreeReader`
                // ONLY for pages the guest actually faults in, while `lazy_backed_ranges`
                // tracks exact VMA/FileContent lazy backing identity for unmap invalidation.
            }

            extent_tree = Some(tree);
            warm_cache = Some(cache);
        }

        // 4. S5a (BOTH Resume and Clone): Clock rebase via host() (Rule H1).
        let clock_offsets = input
            .clock_rebase
            .rebase_from_snapshot(manifest.saved_clocks.into());

        // Determine effective JobId and sandbox_epoch before invoking S5a/S5b hooks.
        let (effective_job_id, new_net_id, is_clone) = match &options.mode {
            RestoreMode::Resume => (manifest.job_id, None, false),
            RestoreMode::Clone {
                new_job_id,
                new_network_identity,
            } => (*new_job_id, new_network_identity.as_deref(), true),
        };

        let mut clone_waiter_task_wakes = 0usize;
        let mut clone_waiter_deferred_wakes = 0usize;
        let sandbox_epoch = if is_clone {
            if let Some(tasks) = input.tasks {
                // Atomically advance epoch in O(1) to strictly exceed BOTH the
                // table's current epoch AND manifest's saved epoch (rejecting u64::MAX).
                let bumped = tasks
                    .advance_sandbox_epoch_past(manifest.sandbox_epoch)
                    .ok_or_else(|| {
                        SnapshotError::InvalidManifest(
                            "manifest sandbox_epoch overflow on clone".into(),
                        )
                    })?;
                if let (Some(thread), Some(deferred)) =
                    (input.thread, input.deferred.as_deref_mut())
                {
                    let notify = tasks.wait_table().notify_all_queues_clone_reset(
                        options.clone_reset_events,
                        thread,
                        deferred,
                    )?;
                    clone_waiter_task_wakes = notify.task_wakes;
                    clone_waiter_deferred_wakes = notify.deferred_wakes;
                }
                bumped
            } else {
                manifest.sandbox_epoch.checked_add(1).ok_or_else(|| {
                    SnapshotError::InvalidManifest(
                        "manifest sandbox_epoch overflow on clone".into(),
                    )
                })?
            }
        } else {
            if let Some(tasks) = input.tasks {
                tasks.sync_sandbox_epoch(manifest.sandbox_epoch);
            }
            manifest.sandbox_epoch
        };

        // 5. S5a (BOTH Resume and Clone): Invoke registered HostResourceRebuilder hooks (X2 seam).
        let rebuild_ctx = RebuildContext {
            manifest: &manifest,
            mode: &options.mode,
            effective_job_id,
            clock_offsets,
            sandbox_epoch,
        };
        let mut rebuild_hooks_invoked = Vec::with_capacity(input.resource_rebuilders.len());
        for rebuilder in input.resource_rebuilders {
            rebuilder.rebuild(&rebuild_ctx)?;
            rebuild_hooks_invoked.push(rebuilder.name().to_owned());
        }

        // 6. S5b (CLONE ONLY): Identity rewrite, CSPRNG reseed, eager socket/waiter/epoll resets!
        let mut reseeded_rng_seed = None;
        let mut clone_hooks_invoked = Vec::new();
        if is_clone {
            let mut seed = [0u8; 32];
            host().fill_random(&mut seed)?;
            reseeded_rng_seed = Some(seed);

            if let Some(id_hook) = input.identity_hook {
                id_hook.rewrite_identity(effective_job_id, new_net_id)?;
                clone_hooks_invoked.push(id_hook.name().to_owned());
            }

            let clone_ctx = CloneContext {
                new_job_id: effective_job_id,
                new_network_identity: new_net_id,
                sandbox_epoch,
                reseeded_rng_seed: seed,
                clock_offsets,
            };
            for hook in input.clone_hooks {
                hook.on_clone_reset(&clone_ctx)?;
                clone_hooks_invoked.push(hook.name().to_owned());
            }
        }

        mm_guard.armed = false;
        let restored_spaces = core::mem::take(&mut mm_guard.spaces);
        let restored_files = core::mem::take(&mut mm_guard.files);
        let lazy_backing_files = core::mem::take(&mut mm_guard.lazy_files);

        Ok(RestoreResult {
            manifest_id: *manifest_id,
            manifest,
            effective_job_id,
            sandbox_epoch,
            clock_offsets,
            reseeded_rng_seed,
            restored_tables,
            restored_spaces,
            restored_files,
            lazy_backing_files,
            extent_tree,
            warm_cache,
            preload_report,
            profile_recorder,
            backings,
            lineage,
            rebuild_hooks_invoked,
            clone_hooks_invoked,
            clone_waiter_task_wakes,
            clone_waiter_deferred_wakes,
        })
    }
}
