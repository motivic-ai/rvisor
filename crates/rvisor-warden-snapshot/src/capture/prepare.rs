use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rvisor_blob::BlobStore;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Task};
use rvisor_kernel_core::{Platform, host};
use rvisor_kernel_frames::{DirtyPageSet, ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::{Handle, inspect_snapshot};
use rvisor_kernel_task::WorldStoppedGuard;

use super::commit::{
    compute_invalidated_intervals, hash_dir_and_free, is_all_zero, is_empty_table_delta,
};
use super::freeze_runs::{
    PendingSharedAnon, alloc_shared_anon_oid, capture_live_shared_anon_runs,
    capture_migrated_lazy_file_runs, capture_vma_runs, coalesce_vma_runs,
    freeze_and_capture_file_content, merge_page_ranges, page_u32, refuse_device_mappings,
};
use super::frozen::{FrozenExtentHold, FrozenMemoryGuard, FrozenSnapshot};
use super::{
    CaptureInput, CaptureOptions, CapturedTablePayload, CommittedSnapshot, FrozenPageRun,
    FrozenRunSource, ImageFileInodes, LazyBackedRange, PAGE_SIZE_U64, SnapshotEngine,
    SnapshotLineage,
};
use crate::error::SnapshotError;
use crate::extent_tree::{
    address_space_object_id, file_content_object_id, is_shared_anon_object_id,
};
use crate::manifest::{
    CapturedTaskState, FileContentDesc, MemorySpaceDesc, SavedClocks, SnapshotMode, SnapshotParts,
    VmaSnapshotDesc,
};
use crate::schema::table_schema_digest;

type StoppedResources = (Vec<(u64, Handle<AddressSpace>)>, ImageFileInodes);

impl SnapshotEngine {
    /// Phase 1 (STW): Pause all guest tasks, capture table snapshots,
    /// write-protect memory, take frozen extent holds, record clocks, and
    /// **immediately resume the world** before returning [`FrozenSnapshot`].
    pub fn prepare_snapshot_stw<P: Platform>(
        input: &CaptureInput<'_, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<FrozenSnapshot, SnapshotError> {
        Self::prepare_snapshot_stw_checked(input, options, lineage, kick_vcpu, || Ok(()))
    }

    /// [`Self::prepare_snapshot_stw`], calling `stopped_check` once every guest task is
    /// paused; if it fails the world resumes and nothing is captured.
    pub fn prepare_snapshot_stw_checked<P: Platform>(
        input: &CaptureInput<'_, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        stopped_check: impl FnOnce() -> Result<(), SnapshotError>,
    ) -> Result<FrozenSnapshot, SnapshotError> {
        if options.world_stays_stopped_through_commit {
            return Err(SnapshotError::InvalidArgument(
                "world_stays_stopped_through_commit requires prepare_snapshot_stopped".into(),
            ));
        }
        let (frozen, stopped) =
            Self::prepare_snapshot_stopped(input, options, lineage, kick_vcpu, stopped_check)?;
        let _ = stopped.resume();
        Ok(frozen)
    }

    /// [`Self::prepare_snapshot_stw_checked`] for a snapshot that ends the sandbox: the
    /// world stays stopped until the returned guard is resumed or dropped, so the caller
    /// can commit the capture before any task runs past the captured point.
    pub fn prepare_snapshot_stopped<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        stopped_check: impl FnOnce() -> Result<(), SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        Self::prepare_snapshot_stopped_with(input, options, lineage, kick_vcpu, || {
            stopped_check()?;
            Ok(input.address_spaces.to_vec())
        })
    }

    /// Like [`Self::prepare_snapshot_stopped`], but resolves the `(raw_id, Handle<AddressSpace>)`
    /// list *after* the world has stopped (inside STW, before any table dump, write-protect, or
    /// dirty-page drain). Returning `Err(...)` resumes the world cleanly without freezing or
    /// mutating anything, preventing races with concurrent task exit or `execve` address-space
    /// swaps.
    pub fn prepare_snapshot_stopped_with<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        resolve_stopped: impl FnOnce() -> Result<Vec<(u64, Handle<AddressSpace>)>, SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        Self::prepare_snapshot_with_image_files(input, options, lineage, kick_vcpu, || {
            Ok((resolve_stopped()?, ImageFileInodes::new()))
        })
    }

    /// Resolve both address spaces and durable image inodes atomically under the same stop.
    pub fn prepare_snapshot_with_image_files<'a, P: Platform>(
        input: &CaptureInput<'a, P>,
        options: CaptureOptions,
        lineage: &SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
        resolve_stopped: impl FnOnce() -> Result<StoppedResources, SnapshotError>,
    ) -> Result<(FrozenSnapshot, WorldStoppedGuard<'a>), SnapshotError> {
        options.parts.validate()?;
        options.tree_config.validate()?;
        if options.parts.contains(SnapshotParts::GPU) && options.gpu_meta.is_none() {
            return Err(SnapshotError::InvalidManifest(
                "SnapshotParts::GPU requires gpu_meta".into(),
            ));
        }
        if !options.parts.contains(SnapshotParts::GPU) && options.gpu_meta.is_some() {
            return Err(SnapshotError::InvalidManifest(
                "gpu_meta supplied without SnapshotParts::GPU".into(),
            ));
        }
        if let Some(ref guest_cpu) = options.guest_cpu
            && guest_cpu.arch() != options.arch
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "manifest arch {:?} does not match guest_cpu arch {:?}",
                options.arch,
                guest_cpu.arch()
            )));
        }
        if options.blob_cap < PAGE_SIZE
            || options.blob_cap > u32::MAX as usize
            || !options.blob_cap.is_multiple_of(PAGE_SIZE)
        {
            return Err(SnapshotError::InvalidArgument(format!(
                "CaptureOptions.blob_cap ({}) must be page-aligned and between PAGE_SIZE ({PAGE_SIZE}) and u32::MAX",
                options.blob_cap
            )));
        }

        let mut captured_parts = options.parts;
        if input.tables.is_empty()
            && options.fs_roots.is_empty()
            && options.parts.contains(SnapshotParts::MEMORY)
        {
            captured_parts.0 &= !SnapshotParts::FILESYSTEM.0;
        }

        // Durable snapshots MUST NEVER capture or embed TLS/transient secrets!
        let transient_secrets = if options.durable {
            None
        } else if let Some(provider) = input.secrets_provider {
            provider.capture_transient_secrets()?
        } else {
            None
        };

        // 1. Stop the world (S3). If WaitKind::Short exceeds timeout, cleanly
        //    returns SnapshotError::StopTimedOut without harming the sandbox.
        let stw_guard = input.stw.stop_the_world(
            input.tasks,
            input.quiescence,
            options.stw_timeout,
            kick_vcpu,
        )?;
        let pause_start_ns = host().monotonic_nanos();
        let (address_spaces, image_files) = resolve_stopped()?;
        if let Some(mm) = input.mm {
            refuse_device_mappings(mm, &address_spaces)?;
            // A MAP_SHARED writer may store bytes after EOF within the final
            // cached page. RVIM stores file bytes only. Reject this cache state
            // before publishing a snapshot that would silently zero those bytes.
            for fc in image_files.keys() {
                let size = mm.file_content_size(*fc)?;
                let first = (size % PAGE_SIZE_U64) as usize;
                if first == 0 {
                    continue;
                }
                if let Some((slice, _)) =
                    mm.file_content_extent_for_page(*fc, size / PAGE_SIZE_U64)?
                {
                    let mut tail = [0; PAGE_SIZE];
                    let bytes = &mut tail[first..];
                    mm.pool()
                        .copy_from_guest(slice.extent, slice.byte_offset() + first as u64, bytes)
                        .map_err(|_| {
                            SnapshotError::InvalidArgument("unable to read image cache tail".into())
                        })?;
                    if !is_all_zero(bytes) {
                        return Err(SnapshotError::InvalidArgument(
                            "image mapping contains cached bytes past EOF".into(),
                        ));
                    }
                }
            }
        }

        // 2. Capture guest clocks via ClockRebase or raw host clocks (Rule H1).
        let saved_clocks = match input.clock_rebase {
            Some(rebase) => SavedClocks::from(rebase.capture_snapshot_clocks()),
            None => {
                let h = host();
                SavedClocks {
                    monotonic_ns: h.monotonic_nanos(),
                    realtime_ns: h.realtime_nanos(),
                    boottime_ns: h.boottime_nanos(),
                }
            }
        };
        let sandbox_epoch = input.tasks.sandbox_epoch();

        // 2b. Capture what can refuse the snapshot before anything is frozen or drained.
        let reg_thread = input.tasks.quiescence().register();
        let mut process_states = Vec::new();
        if options.parts.contains(SnapshotParts::MEMORY) {
            let alive = input.tasks.alive_tasks();
            if options.allow_multitask_capture {
                // Keep legacy single-task `live_tasks` populated when the single-task
                // capture succeeds (backwards compatibility), and allow multi-thread /
                // multi-process states to be carried by the caller's `RVPT0002` blob.
                if alive.len() == 1
                    && let Ok(state) = input
                        .tasks
                        .capture_process_snapshot_state(&reg_thread, alive[0])
                {
                    process_states.push((alive[0], state));
                }
            } else {
                for task_h in alive {
                    let state = input
                        .tasks
                        .capture_process_snapshot_state(&reg_thread, task_h)
                        .map_err(SnapshotError::UnsupportedTaskState)?;
                    process_states.push((task_h, state));
                }
            }
        }

        // 3. Dump table snapshots inside STW.
        let t_dump_start = host().monotonic_nanos();
        let mut captured_tables = Vec::with_capacity(input.tables.len());
        let is_full_mode = options.mode == SnapshotMode::Full;
        for &tbl in input.tables {
            let name = tbl.table_name().to_owned();
            let schema = tbl.schema();
            let digest = table_schema_digest(&schema);
            let prev_tbl = lineage.tables.get(&name);
            let need_full = is_full_mode
                || prev_tbl.is_none()
                || (options.max_table_delta_layers > 0
                    && prev_tbl.is_some_and(|p| {
                        p.index.delta_layers.len() >= options.max_table_delta_layers
                    }));

            let (mut bytes, mut dumped_full) = if need_full {
                (tbl.dump_full()?, true)
            } else {
                (tbl.dump_dirty_delta()?, false)
            };
            let mut info = inspect_snapshot(&bytes)?;

            // If an earlier STW capture advanced this table's baseline (and consumed
            // host dirty bits) but was aborted/dropped before committing into `lineage`,
            // `info.parent_digest` diverges from `prev.last_digest`. Fall back cleanly
            // to `dump_full()` so zero table row mutations are ever lost.
            if !dumped_full
                && let Some(prev) = prev_tbl
                && info.parent_digest != prev.last_digest
            {
                bytes = tbl.dump_full()?;
                dumped_full = true;
                info = inspect_snapshot(&bytes)?;
            }

            // Check if a DirtyDelta emitted zero chunk records and identical metadata
            // compared to the previous baseline; if so, skip writing a redundant layer
            // and keep the table's delta baseline at `prev.last_digest`.
            let unchanged_delta = !dumped_full
                && prev_tbl.is_some_and(|prev| {
                    is_empty_table_delta(&bytes, &info)
                        && prev.last_retired_total == info.retired_total
                        && prev.last_dir_free_digest
                            == hash_dir_and_free(&info.chunk_directory, &info.chunk_free_state)
                });
            if !unchanged_delta {
                tbl.mark_delta_baseline(info.image_digest);
            }

            captured_tables.push(CapturedTablePayload {
                table_name: name,
                kind_id: schema.kind_id,
                schema_version: schema.schema_version,
                schema_digest: digest,
                is_full: dumped_full,
                unchanged_delta,
                image_digest: info.image_digest,
                retired_total: info.retired_total,
                dir_free_digest: hash_dir_and_free(&info.chunk_directory, &info.chunk_free_state),
                bytes,
            });
        }
        let table_dump_ns = host().monotonic_nanos().saturating_sub(t_dump_start);

        // 4. Write-protect memory, take frozen extent holds, compute exact lazy-range
        //    survival/invalidation, and drain dirty pages.
        let wp_start = host().monotonic_nanos();
        let mut memory_spaces = Vec::new();
        let mut file_contents = Vec::new();
        let mut surviving_lazy_ranges: HashMap<u64, Vec<LazyBackedRange>> = HashMap::new();
        let mut invalidated_lazy_ranges: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
        let mut next_shared_anon_id = lineage.next_shared_anon_id.max(1);
        let mut new_shared_anon_fcs: HashMap<Handle<FileContent>, u64> = HashMap::new();
        let mut new_shared_anon_extents: HashMap<ExtentId, (u64, u64)> = HashMap::new();

        let mem_guard = if let Some(mm) = input.mm {
            let mut hold = FrozenExtentHold::new(Arc::clone(mm.pool()));
            let mut frozen_runs = Vec::new();
            let mut pending_live_shared_anon: Vec<PendingSharedAnon> = Vec::new();
            let dirty_pages = if options.parts.contains(SnapshotParts::MEMORY) {
                let mut seen_oids: HashSet<u64> = HashSet::new();
                let mut used_shared_anon_oids: HashSet<u64> = HashSet::new();
                for &oid in lineage.shared_anon_fcs.values() {
                    used_shared_anon_oids.insert(oid);
                }
                for &(oid, _) in lineage.shared_anon_extents.values() {
                    used_shared_anon_oids.insert(oid);
                }
                for &oid in lineage.lazy_backed_ranges.keys() {
                    if is_shared_anon_object_id(oid) {
                        used_shared_anon_oids.insert(oid);
                    }
                }

                // Build map from Handle<FileContent> -> logical file object_id.
                let mut fc_handle_to_oid: HashMap<Handle<FileContent>, u64> = input
                    .file_contents
                    .iter()
                    .map(|&(raw_id, h)| (h, file_content_object_id(raw_id)))
                    .collect();

                // Freeze caller-supplied FileContents first (write-protects all MAP_SHARED mappers too).
                for &(raw_id, fc_handle) in input.file_contents {
                    let oid = file_content_object_id(raw_id);
                    freeze_and_capture_file_content(
                        mm,
                        fc_handle,
                        oid,
                        lineage,
                        &mut seen_oids,
                        &mut file_contents,
                        &mut surviving_lazy_ranges,
                        &mut invalidated_lazy_ranges,
                        &mut hold,
                        &mut frozen_runs,
                    )?;
                }

                // Write-protect every AddressSpace and collect its VMAs up front so shared
                // anonymous MAP_SHARED backings (both live `ExtentSlice`s from `fork_cow` /
                // `map_shared_anon_slice` and post-restore shared `FileContent`s) can be
                // deduplicated across all address spaces before emitting `VmaSnapshotDesc`s.
                let mut space_vmas = Vec::with_capacity(address_spaces.len());
                for &(raw_id, as_handle) in &address_spaces {
                    mm.write_protect_address_space(as_handle)?;
                    let oid = address_space_object_id(raw_id);
                    seen_oids.insert(oid);
                    let vmas = mm.list_vmas(as_handle)?;
                    space_vmas.push((oid, as_handle, vmas));
                }

                // Pass 1a: Discover unlisted `MAP_SHARED` `FileContent`s referenced by VMAs
                // (e.g., restored shared-anon `FileContent`s from `lineage.shared_anon_fcs` or
                // unlisted `MAP_SHARED` `FileContent`s shared across spaces).
                let mut unlisted_shared_fc_order: Vec<Handle<FileContent>> = Vec::new();
                let mut unlisted_shared_fc_spaces: HashMap<Handle<FileContent>, HashSet<u64>> =
                    HashMap::new();
                for (space_oid, _, vmas) in &space_vmas {
                    for vma in vmas {
                        if vma.flags.is_immutable() {
                            continue;
                        }
                        if vma.is_file_backed()
                            && let Some(ino) = image_files.get(&vma.file_content)
                        {
                            let ino = ino.ok_or_else(|| {
                                SnapshotError::InvalidArgument(format!("mapped image inode is no longer linked (VMA {:#x}..{:#x}, offset {:#x})", vma.start, vma.end, vma.file_offset))
                            })?;
                            fc_handle_to_oid.insert(
                                vma.file_content,
                                crate::extent_tree::OBJECT_NS_IMAGE_FILE | u64::from(ino),
                            );
                            continue;
                        }
                        if vma.is_file_backed()
                            && vma.flags.is_shared()
                            && !fc_handle_to_oid.contains_key(&vma.file_content)
                        {
                            let spaces = unlisted_shared_fc_spaces
                                .entry(vma.file_content)
                                .or_insert_with(|| {
                                    unlisted_shared_fc_order.push(vma.file_content);
                                    HashSet::new()
                                });
                            spaces.insert(*space_oid);
                        }
                    }
                }

                for fc_handle in unlisted_shared_fc_order {
                    let referencing_spaces = &unlisted_shared_fc_spaces[&fc_handle];
                    let known_oid = lineage.shared_anon_fcs.get(&fc_handle).copied();
                    // Keep a legacy single-space lazy `FileContent` (restored from a pre-change
                    // manifest where `VmaSnapshotDesc::file_object_id` was `None`) on its
                    // original per-space path unless it is now shared across multiple spaces.
                    let is_single_space_legacy_lazy = known_oid.is_none()
                        && referencing_spaces.len() == 1
                        && referencing_spaces.iter().all(|space_oid| {
                            lineage
                                .lazy_backed_ranges
                                .get(space_oid)
                                .is_some_and(|rs| rs.iter().any(|r| r.file_content == fc_handle))
                        });
                    if is_single_space_legacy_lazy {
                        continue;
                    }

                    let oid = match known_oid {
                        Some(existing) => existing,
                        None => alloc_shared_anon_oid(
                            &mut next_shared_anon_id,
                            &mut used_shared_anon_oids,
                        ),
                    };
                    fc_handle_to_oid.insert(fc_handle, oid);
                    new_shared_anon_fcs.insert(fc_handle, oid);

                    let info = mm.file_content_info(fc_handle)?;
                    if known_oid.is_none() && info.has_backing {
                        // Migrating a lazily-backed `FileContent` that has no prior tree entries
                        // under `oid`: freeze it and materialize non-zero bytes so unfaulted pages
                        // are preserved under `oid`.
                        mm.write_protect_file_content(fc_handle)?;
                        seen_oids.insert(oid);
                        file_contents.push(FileContentDesc {
                            object_id: oid,
                            size: info.size,
                        });
                        capture_migrated_lazy_file_runs(
                            mm,
                            fc_handle,
                            oid,
                            info.size,
                            &mut frozen_runs,
                        )?;
                    } else {
                        freeze_and_capture_file_content(
                            mm,
                            fc_handle,
                            oid,
                            lineage,
                            &mut seen_oids,
                            &mut file_contents,
                            &mut surviving_lazy_ranges,
                            &mut invalidated_lazy_ranges,
                            &mut hold,
                            &mut frozen_runs,
                        )?;
                    }
                }

                // Pass 1b: Discover pure anonymous `MAP_SHARED` resident `ExtentSlice`s across all
                // address spaces and deduplicate them by `ExtentId` into shared-anon objects.
                let mut anon_vma_runs: HashMap<(usize, usize), Vec<(u64, ExtentSlice)>> =
                    HashMap::new();
                let mut anon_extent_order: Vec<ExtentId> = Vec::new();
                let mut anon_extent_seen: HashSet<ExtentId> = HashSet::new();
                let mut anon_extent_ranges: Vec<(ExtentId, u64, u64)> = Vec::new();

                for (space_idx, &(_, as_handle, ref vmas)) in space_vmas.iter().enumerate() {
                    for (vma_idx, vma) in vmas.iter().enumerate() {
                        if vma.flags.is_immutable()
                            || vma.is_file_backed()
                            || !vma.flags.is_shared()
                        {
                            continue;
                        }
                        let raw_runs = mm.resident_runs_in_range(as_handle, vma.start, vma.end)?;
                        let runs = coalesce_vma_runs(&raw_runs);
                        for &(_, slice) in &runs {
                            let start_p = u64::from(slice.start_page);
                            let end_p = start_p + u64::from(slice.page_count);
                            if anon_extent_seen.insert(slice.extent) {
                                anon_extent_order.push(slice.extent);
                            }
                            anon_extent_ranges.push((slice.extent, start_p, end_p));
                        }
                        anon_vma_runs.insert((space_idx, vma_idx), runs);
                    }
                }

                let merged_anon_extents = merge_page_ranges(anon_extent_ranges);
                for extent_id in anon_extent_order {
                    let Some(ranges) = merged_anon_extents.get(&extent_id) else {
                        continue;
                    };
                    let Some(&(min_start, _)) = ranges.first() else {
                        continue;
                    };
                    let Some(&(_, max_end)) = ranges.last() else {
                        continue;
                    };
                    let (oid, base_page) = match lineage.shared_anon_extents.get(&extent_id) {
                        Some(&(prev_oid, prev_base))
                            if prev_base <= min_start && !seen_oids.contains(&prev_oid) =>
                        {
                            (prev_oid, prev_base)
                        }
                        _ => (
                            alloc_shared_anon_oid(
                                &mut next_shared_anon_id,
                                &mut used_shared_anon_oids,
                            ),
                            min_start,
                        ),
                    };
                    let total_pages = max_end.saturating_sub(base_page);
                    let size = total_pages.saturating_mul(PAGE_SIZE_U64);
                    seen_oids.insert(oid);
                    file_contents.push(FileContentDesc {
                        object_id: oid,
                        size,
                    });
                    new_shared_anon_extents.insert(extent_id, (oid, base_page));

                    if options.world_stays_stopped_through_commit {
                        for &(r_start, r_end) in ranges {
                            let page_count = page_u32(r_end - r_start)?;
                            let slice = ExtentSlice::new(extent_id, page_u32(r_start)?, page_count);
                            hold.acquire(slice)?;
                            frozen_runs.push(FrozenPageRun {
                                object_id: oid,
                                page_start: r_start - base_page,
                                page_count,
                                source: FrozenRunSource::Extent(slice),
                                discardable: false,
                            });
                        }
                    } else {
                        pending_live_shared_anon.push(PendingSharedAnon {
                            extent_id,
                            oid,
                            base_page,
                            ranges: ranges.clone(),
                        });
                    }
                }

                // Pass 2: Emit `MemorySpaceDesc`s and capture remaining per-space private/anonymous runs.
                for (space_idx, (oid, as_handle, vmas)) in space_vmas.into_iter().enumerate() {
                    let brk_current = mm.current_brk(as_handle).unwrap_or(0);
                    let mut vma_descs = Vec::with_capacity(vmas.len());
                    let mut active_lazy_vmas: Vec<(u64, u64, Handle<FileContent>, u64)> =
                        Vec::new();

                    for (vma_idx, vma) in vmas.iter().enumerate() {
                        if vma.flags.is_immutable() {
                            continue;
                        }

                        // Pure anonymous `MAP_SHARED` VMAs: emit per-extent shared-anon VMA
                        // descriptors for resident runs and plain anonymous descriptors for any
                        // unbacked demand-zero gaps.
                        if !vma.is_file_backed() && vma.flags.is_shared() {
                            let runs = anon_vma_runs
                                .get(&(space_idx, vma_idx))
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let mut cursor = vma.start;
                            for &(run_va, slice) in runs {
                                if run_va > cursor {
                                    vma_descs.push(VmaSnapshotDesc {
                                        start: cursor,
                                        len: run_va - cursor,
                                        prot: vma.prot.0,
                                        kind: vma.kind as u8,
                                        flags: vma.flags.0,
                                        file_object_id: None,
                                        file_offset: 0,
                                    });
                                }
                                let (shared_oid, base_page) =
                                    new_shared_anon_extents[&slice.extent];
                                let run_len = slice.byte_len();
                                let rel_offset = (u64::from(slice.start_page) - base_page)
                                    .saturating_mul(PAGE_SIZE_U64);
                                vma_descs.push(VmaSnapshotDesc {
                                    start: run_va,
                                    len: run_len,
                                    prot: vma.prot.0,
                                    kind: vma.kind as u8,
                                    flags: vma.flags.0,
                                    file_object_id: Some(shared_oid),
                                    file_offset: rel_offset,
                                });
                                cursor = run_va + run_len;
                            }
                            if cursor < vma.end {
                                vma_descs.push(VmaSnapshotDesc {
                                    start: cursor,
                                    len: vma.end - cursor,
                                    prot: vma.prot.0,
                                    kind: vma.kind as u8,
                                    flags: vma.flags.0,
                                    file_object_id: None,
                                    file_offset: 0,
                                });
                            }
                            continue;
                        }

                        let mut file_offset = vma.file_offset;
                        let file_oid = if !vma.is_file_backed() {
                            None
                        } else if let Some(&oid) = fc_handle_to_oid.get(&vma.file_content) {
                            Some(oid)
                        } else if let Some(&(oid, base_page)) =
                            lineage.lazy_file_links.get(&vma.file_content)
                            && seen_oids.contains(&oid)
                        {
                            file_offset = vma
                                .file_offset
                                .saturating_add(base_page.saturating_mul(PAGE_SIZE_U64));
                            Some(oid)
                        } else {
                            None
                        };
                        vma_descs.push(VmaSnapshotDesc {
                            start: vma.start,
                            len: vma.len(),
                            prot: vma.prot.0,
                            kind: vma.kind as u8,
                            flags: vma.flags.0,
                            file_object_id: file_oid,
                            file_offset,
                        });

                        // Only capture private/anonymous pages per AddressSpace
                        // (MAP_SHARED file-backed and shared-anon pages belong canonically to
                        // their FileContent / shared-anon object).
                        let skip_shared_file =
                            vma.is_file_backed() && vma.flags.is_shared() && file_oid.is_some();
                        if skip_shared_file {
                            continue;
                        }

                        if vma.is_file_backed() {
                            active_lazy_vmas.push((
                                vma.start / PAGE_SIZE_U64,
                                vma.end / PAGE_SIZE_U64,
                                vma.file_content,
                                vma.file_offset / PAGE_SIZE_U64,
                            ));
                        }

                        let is_anon_private = !vma.is_file_backed() && !vma.flags.is_shared();
                        capture_vma_runs(
                            mm,
                            as_handle,
                            oid,
                            vma.start,
                            vma.end,
                            file_oid
                                .and_then(crate::extent_tree::image_file_inode)
                                .is_some(),
                            is_anon_private,
                            &mut hold,
                            &mut frozen_runs,
                        )?;
                    }

                    // Compute exact surviving vs invalidated lazy ranges by matching live VMA
                    // `(file_content, aligned file_offset)` identity against `lineage.lazy_backed_ranges`.
                    if let Some(prev_ranges) = lineage.lazy_backed_ranges.get(&oid) {
                        let mut fc_valid_cache: HashMap<Handle<FileContent>, u64> = HashMap::new();
                        let mut kept = Vec::new();
                        for &prev in prev_ranges {
                            for &(vma_s, vma_e, vma_fc, vma_fp) in &active_lazy_vmas {
                                if vma_fc != prev.file_content {
                                    continue;
                                }
                                let ov_s = prev.page_start.max(vma_s);
                                let ov_e = prev.page_end.min(vma_e);
                                if ov_s >= ov_e {
                                    continue;
                                }
                                let expected_fp =
                                    prev.base_file_page.checked_add(ov_s - prev.page_start);
                                let actual_fp = vma_fp.checked_add(ov_s - vma_s);
                                if expected_fp.is_none() || expected_fp != actual_fp {
                                    continue;
                                }
                                let exp_fp = expected_fp.unwrap();
                                let fc_valid_pages =
                                    *fc_valid_cache.entry(vma_fc).or_insert_with(|| {
                                        mm.file_content_backing_valid_bytes(vma_fc)
                                            .unwrap_or(0)
                                            .div_ceil(PAGE_SIZE_U64)
                                    });
                                let max_valid_end =
                                    ov_s.saturating_add(fc_valid_pages.saturating_sub(exp_fp));
                                let clamped_e = ov_e.min(max_valid_end);
                                if ov_s < clamped_e {
                                    kept.push(LazyBackedRange {
                                        page_start: ov_s,
                                        page_end: clamped_e,
                                        file_content: prev.file_content,
                                        base_file_page: exp_fp,
                                    });
                                }
                            }
                        }
                        let inv = compute_invalidated_intervals(prev_ranges, &kept);
                        if !kept.is_empty() {
                            surviving_lazy_ranges.insert(oid, kept);
                        }
                        if !inv.is_empty() {
                            invalidated_lazy_ranges.insert(oid, inv);
                        }
                    }

                    let brk_start = mm
                        .brk_start(as_handle)
                        .ok()
                        .filter(|&b| b != 0)
                        .or_else(|| {
                            vmas.iter()
                                .filter(|v| v.flags.is_brk())
                                .map(|v| v.start)
                                .min()
                        })
                        .unwrap_or(brk_current);
                    memory_spaces.push(MemorySpaceDesc {
                        object_id: oid,
                        brk_start,
                        brk_current,
                        vmas: vma_descs,
                    });
                }

                // Any lazily-backed object that disappeared entirely since the last snapshot
                // has all of its lazy ranges invalidated.
                for (&oid, prev_ranges) in &lineage.lazy_backed_ranges {
                    if !seen_oids.contains(&oid) {
                        let inv = compute_invalidated_intervals(prev_ranges, &[]);
                        if !inv.is_empty() {
                            invalidated_lazy_ranges.insert(oid, inv);
                        }
                    }
                }

                // Drain hardware (Platform::take_dirty) + software (ExtentPool) dirty sets.
                let platform_dirty = mm.platform().take_dirty();
                mm.pool().drain_dirty_with_platform(platform_dirty.as_ref())
            } else {
                DirtyPageSet::new()
            };
            let mut mem_guard = FrozenMemoryGuard {
                hold,
                frozen_runs,
                dirty_pages,
                committed: false,
            };
            if !pending_live_shared_anon.is_empty() {
                capture_live_shared_anon_runs(
                    mm.pool(),
                    options.mode,
                    lineage,
                    &invalidated_lazy_ranges,
                    &pending_live_shared_anon,
                    &mut mem_guard,
                )?;
            }
            mem_guard
        } else {
            FrozenMemoryGuard {
                hold: FrozenExtentHold::new(Arc::new(ExtentPool::new())),
                frozen_runs: Vec::new(),
                dirty_pages: DirtyPageSet::new(),
                committed: false,
            }
        };
        let write_protect_ns = host().monotonic_nanos().saturating_sub(wp_start);

        // 4b. Capture parked live task execution contexts (GPRs, FP/FXSAVE, restart record,
        //     private state) while every task is safely parked under STW.
        let mut live_tasks = Vec::new();
        if options.parts.contains(SnapshotParts::MEMORY) {
            let as_handle_to_oid: HashMap<Handle<AddressSpace>, u64> = address_spaces
                .iter()
                .map(|&(raw_id, h)| (h, address_space_object_id(raw_id)))
                .collect();
            for (task_h, process) in process_states {
                let Some(claim) = input.tasks.try_claim_task(task_h) else {
                    continue;
                };
                let meta = input.tasks.task_meta(&reg_thread, task_h);
                let handles = input.tasks.task_handles(&reg_thread, task_h);
                let as_oid = handles
                    .and_then(|h| as_handle_to_oid.get(&h.address_space).copied())
                    .unwrap_or_else(|| {
                        address_spaces
                            .first()
                            .map(|&(raw_id, _)| address_space_object_id(raw_id))
                            .unwrap_or(0)
                    });
                live_tasks.push(CapturedTaskState {
                    tid: meta.map_or(1, |m| m.tid),
                    tgid: meta.map_or(1, |m| m.tgid),
                    address_space_object_id: as_oid,
                    general_regs: *input.tasks.general_regs_claimed(&claim),
                    fp_state: *input.tasks.fp_state_claimed(&claim),
                    fp_ext: input.tasks.fp_ext_state_claimed(&claim),
                    restart_record: *input.tasks.restart_record_claimed(&claim),
                    private_state: *input.tasks.private_state_claimed(&claim),
                    process,
                });
            }
        }

        let stw_pause_ns = host().monotonic_nanos().saturating_sub(pause_start_ns);

        let frozen = FrozenSnapshot {
            options,
            captured_parts,
            lineage: lineage.clone(),
            saved_clocks,
            sandbox_epoch,
            tables: captured_tables,
            raw_table_blobs: Vec::new(),
            fs_root_blobs: Vec::new(),
            memory_spaces,
            file_contents,
            surviving_lazy_ranges,
            invalidated_lazy_ranges,
            next_shared_anon_id,
            shared_anon_fcs: new_shared_anon_fcs,
            shared_anon_extents: new_shared_anon_extents,
            mem_guard,
            transient_secrets,
            live_tasks,
            stw_pause_ns,
            table_dump_ns,
            write_protect_ns,
        };
        Ok((frozen, stw_guard))
    }

    /// Convenience helper: execute STW capture (resuming the world immediately)
    /// and then commit the frozen snapshot into `store`.
    pub fn capture_snapshot<P: Platform>(
        input: &CaptureInput<'_, P>,
        store: &Arc<dyn BlobStore>,
        options: CaptureOptions,
        lineage: &mut SnapshotLineage,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<CommittedSnapshot, SnapshotError> {
        let frozen = Self::prepare_snapshot_stw(input, options, lineage, kick_vcpu)?;
        let committed = frozen.commit_to_store(store)?;
        *lineage = committed.lineage.clone();
        Ok(committed)
    }
}
