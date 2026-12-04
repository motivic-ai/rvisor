use std::collections::{HashMap, HashSet};

use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_frames::{ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::MmManager;
use rvisor_kernel_table::Handle;

use super::commit::{compute_invalidated_intervals, is_all_zero};
use super::frozen::{
    FrozenExtentHold, FrozenMemoryGuard, dirty_page_at, is_in_ranges, is_provably_clean_page,
    rollback_slice_dirty,
};
use super::{FrozenPageRun, FrozenRunSource, LazyBackedRange, PAGE_SIZE_U64, SnapshotLineage};
use crate::error::SnapshotError;
use crate::extent_tree::shared_anon_object_id;
use crate::manifest::{FileContentDesc, SnapshotMode};

/// Sort and merge overlapping `[start, end)` page ranges per backing key.
pub(super) fn merge_page_ranges<K: std::hash::Hash + Eq>(
    ranges: Vec<(K, u64, u64)>,
) -> HashMap<K, Vec<(u64, u64)>> {
    let mut by_key: HashMap<K, Vec<(u64, u64)>> = HashMap::new();
    for (key, start, end) in ranges {
        by_key.entry(key).or_default().push((start, end));
    }
    for ranges in by_key.values_mut() {
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for &(start, end) in ranges.iter() {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        *ranges = merged;
    }
    by_key
}

/// A device mapping is host device memory, not guest RAM the format can carry: restoring
/// it as anything else would hand the guest wrong memory at a device address.
pub(super) fn refuse_device_mappings<P: Platform>(
    mm: &MmManager<P>,
    spaces: &[(u64, Handle<AddressSpace>)],
) -> Result<(), SnapshotError> {
    for &(_, space) in spaces {
        if mm.has_device_mappings(space)? {
            return Err(SnapshotError::InvalidArgument(
                "address space has a live device mapping (GPU memory); snapshot and clone \
                 of it are not supported"
                    .into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn page_u32(pages: u64) -> Result<u32, SnapshotError> {
    u32::try_from(pages)
        .map_err(|_| SnapshotError::InvalidArgument("fork_in_memory: page range overflow".into()))
}

/// Read the non-zero bytes of `[file_offset, file_offset + vma_len)` of an unenumerated
/// `MAP_SHARED` file as `(offset relative to file_offset, bytes)` runs for `fork_in_memory`.
pub(super) fn read_file_pages_for_isolation<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    file_offset: u64,
    vma_len: u64,
) -> Result<Vec<(u64, Vec<u8>)>, SnapshotError> {
    let info = mm.file_content_info(fc)?;
    let start_file_page = file_offset / PAGE_SIZE_U64;
    let vma_pages = vma_len / PAGE_SIZE_U64;
    let end_file_page = start_file_page.saturating_add(vma_pages);
    let mut out = Vec::new();

    if info.has_backing {
        // Lazily-backed file: read up to EOF so unfaulted pages are preserved too.
        let eof_end = info.size.min(file_offset.saturating_add(vma_len));
        if eof_end > file_offset {
            let mut cursor = file_offset;
            while cursor < eof_end {
                let chunk_len = ((eof_end - cursor) as usize).min(64 * PAGE_SIZE);
                let mut buf = vec![0u8; chunk_len];
                let n = mm.read_file(fc, cursor, &mut buf)?;
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                if !is_all_zero(&buf) {
                    let va = cursor - file_offset;
                    out.push((va, buf));
                }
                cursor += n as u64;
            }
        }
        return Ok(out);
    }

    // Pure in-memory FileContent: iterate ONLY cached resident extents in O(resident)!
    for (ext_fp, slice, _cow) in mm.file_content_resident_extents(fc)? {
        let ext_end = ext_fp.saturating_add(u64::from(slice.page_count));
        let ov_start = ext_fp.max(start_file_page);
        let ov_end = ext_end.min(end_file_page);
        if ov_start >= ov_end {
            continue;
        }
        let rel_page = (ov_start - ext_fp) as u32;
        let count = (ov_end - ov_start) as u32;
        let sub = slice.subrange(rel_page, count)?;
        let byte_len = (count as usize) * PAGE_SIZE;
        let mut buf = vec![0u8; byte_len];
        mm.pool()
            .copy_from_guest(sub.extent, sub.byte_offset(), &mut buf)
            .map_err(|_| {
                SnapshotError::InvalidArgument(
                    "failed reading MAP_SHARED FileContent extent".into(),
                )
            })?;
        let va = (ov_start - start_file_page) * PAGE_SIZE_U64;
        out.push((va, buf));
    }
    Ok(out)
}

// ===========================================================================
// STW O(resident) extent enumeration helpers (coalescing contiguous slices)
// ===========================================================================

pub(super) fn alloc_shared_anon_oid(next_id: &mut u64, used_oids: &mut HashSet<u64>) -> u64 {
    loop {
        let raw = *next_id;
        *next_id = raw.wrapping_add(1).max(1);
        let oid = shared_anon_object_id(raw);
        if used_oids.insert(oid) {
            return oid;
        }
    }
}

pub(super) fn coalesce_vma_runs(runs: &[(u64, ExtentSlice)]) -> Vec<(u64, ExtentSlice)> {
    let mut out: Vec<(u64, ExtentSlice)> = Vec::with_capacity(runs.len());
    for &(run_va, slice) in runs {
        if let Some((prev_va, prev_slice)) = out.last_mut()
            && prev_va.checked_add(prev_slice.byte_len()) == Some(run_va)
            && prev_slice.extent == slice.extent
            && prev_slice.start_page.checked_add(prev_slice.page_count) == Some(slice.start_page)
            && let Some(new_cnt) = prev_slice.page_count.checked_add(slice.page_count)
        {
            prev_slice.page_count = new_cnt;
        } else {
            out.push((run_va, slice));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn freeze_and_capture_file_content<P: Platform>(
    mm: &MmManager<P>,
    fc_handle: Handle<FileContent>,
    oid: u64,
    lineage: &SnapshotLineage,
    seen_oids: &mut HashSet<u64>,
    file_contents: &mut Vec<FileContentDesc>,
    surviving_lazy_ranges: &mut HashMap<u64, Vec<LazyBackedRange>>,
    invalidated_lazy_ranges: &mut HashMap<u64, Vec<(u64, u64)>>,
    hold: &mut FrozenExtentHold,
    frozen_runs: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    mm.write_protect_file_content(fc_handle)?;
    let info = mm.file_content_info(fc_handle)?;
    seen_oids.insert(oid);
    file_contents.push(FileContentDesc {
        object_id: oid,
        size: info.size,
    });
    let total_pages = info.size.div_ceil(PAGE_SIZE_U64);

    // Compute exact lazy backing survival & invalidation for this FileContent
    // (including `truncate_file` shrink + regrow via `backing_valid_bytes`).
    if let Some(prev_ranges) = lineage.lazy_backed_ranges.get(&oid) {
        let valid_bytes = mm.file_content_backing_valid_bytes(fc_handle)?;
        let valid_lazy_pages = valid_bytes.min(info.size).div_ceil(PAGE_SIZE_U64);
        let mut kept = Vec::new();
        for &prev in prev_ranges {
            if prev.file_content == fc_handle && prev.base_file_page == 0 {
                let end = prev.page_end.min(valid_lazy_pages);
                if prev.page_start < end {
                    kept.push(LazyBackedRange {
                        page_start: prev.page_start,
                        page_end: end,
                        file_content: prev.file_content,
                        base_file_page: prev.base_file_page,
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

    if info.cached_pages > 0 {
        capture_file_content_runs(mm, fc_handle, oid, total_pages, hold, frozen_runs)?;
    }
    Ok(())
}

pub(super) struct PendingSharedAnon {
    pub(super) extent_id: ExtentId,
    pub(super) oid: u64,
    pub(super) base_page: u64,
    pub(super) ranges: Vec<(u64, u64)>,
}

pub(super) fn capture_live_shared_anon_runs(
    pool: &ExtentPool,
    mode: SnapshotMode,
    lineage: &SnapshotLineage,
    invalidated_lazy_ranges: &HashMap<u64, Vec<(u64, u64)>>,
    pending: &[PendingSharedAnon],
    mem_guard: &mut FrozenMemoryGuard,
) -> Result<(), SnapshotError> {
    let copy_subrange = |extent_id: ExtentId,
                         oid: u64,
                         base_page: u64,
                         sub_start: u64,
                         sub_end: u64,
                         out: &mut Vec<FrozenPageRun>|
     -> Result<(), SnapshotError> {
        let page_count = page_u32(sub_end - sub_start)?;
        let slice = ExtentSlice::new(extent_id, page_u32(sub_start)?, page_count);
        let mut buf = vec![0u8; (page_count as usize) * PAGE_SIZE];
        pool.copy_from_guest(slice.extent, slice.byte_offset(), &mut buf)
            .map_err(|_| {
                SnapshotError::InvalidArgument("failed reading shared anonymous run".into())
            })?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: sub_start - base_page,
            page_count,
            source: FrozenRunSource::CopiedBytes {
                slice: Some(slice),
                bytes: buf,
            },
            discardable: false,
        });
        Ok(())
    };

    let rollback_remaining = |mem_guard: &FrozenMemoryGuard, start_idx: usize| {
        for item in &pending[start_idx..] {
            for &(r_start, r_end) in &item.ranges {
                if let (Ok(start), Ok(count)) = (page_u32(r_start), page_u32(r_end - r_start)) {
                    rollback_slice_dirty(
                        pool,
                        &mem_guard.dirty_pages,
                        ExtentSlice::new(item.extent_id, start, count),
                    );
                }
            }
        }
    };

    for (idx, item) in pending.iter().enumerate() {
        let extent_id = item.extent_id;
        let oid = item.oid;
        let base_page = item.base_page;
        let ranges = &item.ranges;

        if mode == SnapshotMode::Full {
            for &(r_start, r_end) in ranges {
                if let Err(err) = copy_subrange(
                    extent_id,
                    oid,
                    base_page,
                    r_start,
                    r_end,
                    &mut mem_guard.frozen_runs,
                ) {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            }
            continue;
        }

        let obj_clean = lineage.clean_pages.get(&oid);
        let inv_ranges = invalidated_lazy_ranges.get(&oid);
        for &(r_start, r_end) in ranges {
            let start_u32 = match page_u32(r_start) {
                Ok(v) => v,
                Err(err) => {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            };
            let page_count = match page_u32(r_end - r_start) {
                Ok(v) => v,
                Err(err) => {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            };
            let dirty_base = pool.dirty_page_for(extent_id, start_u32).ok();

            let mut run_start = r_start;
            let mut run_is_clean: Option<bool> = None;

            for rel in 0..page_count {
                let p = r_start + u64::from(rel);
                let logical_page = p - base_page;
                let ext_page = start_u32 + rel;
                let prev_rec = obj_clean.and_then(|m| m.get(&logical_page).copied());
                let in_inv = is_in_ranges(inv_ranges, logical_page);
                let is_clean = is_provably_clean_page(
                    &mem_guard.dirty_pages,
                    prev_rec,
                    in_inv,
                    extent_id,
                    ext_page,
                    dirty_page_at(dirty_base, rel),
                );
                match run_is_clean {
                    None => {
                        run_start = p;
                        run_is_clean = Some(is_clean);
                    }
                    Some(prev_clean) if prev_clean == is_clean => {}
                    Some(prev_clean) => {
                        if prev_clean {
                            let cnt = (p - run_start) as u32;
                            mem_guard.frozen_runs.push(FrozenPageRun {
                                object_id: oid,
                                page_start: run_start - base_page,
                                page_count: cnt,
                                source: FrozenRunSource::CleanSharedAnon,
                                discardable: false,
                            });
                        } else if let Err(err) = copy_subrange(
                            extent_id,
                            oid,
                            base_page,
                            run_start,
                            p,
                            &mut mem_guard.frozen_runs,
                        ) {
                            rollback_remaining(mem_guard, idx);
                            return Err(err);
                        }
                        run_start = p;
                        run_is_clean = Some(is_clean);
                    }
                }
            }

            if let Some(prev_clean) = run_is_clean {
                if prev_clean {
                    let cnt = (r_end - run_start) as u32;
                    mem_guard.frozen_runs.push(FrozenPageRun {
                        object_id: oid,
                        page_start: run_start - base_page,
                        page_count: cnt,
                        source: FrozenRunSource::CleanSharedAnon,
                        discardable: false,
                    });
                } else if let Err(err) = copy_subrange(
                    extent_id,
                    oid,
                    base_page,
                    run_start,
                    r_end,
                    &mut mem_guard.frozen_runs,
                ) {
                    rollback_remaining(mem_guard, idx);
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn capture_migrated_lazy_file_runs<P: Platform>(
    mm: &MmManager<P>,
    fc_handle: Handle<FileContent>,
    oid: u64,
    size: u64,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    if size == 0 {
        return Ok(());
    }
    let aligned_len = size.div_ceil(PAGE_SIZE_U64).saturating_mul(PAGE_SIZE_U64);
    let runs = read_file_pages_for_isolation(mm, fc_handle, 0, aligned_len)?;
    for (byte_off, mut bytes) in runs {
        let page_start = byte_off / PAGE_SIZE_U64;
        let rem = bytes.len() % PAGE_SIZE;
        if rem != 0 {
            bytes.resize(bytes.len() + (PAGE_SIZE - rem), 0);
        }
        let page_count = page_u32((bytes.len() / PAGE_SIZE) as u64)?;
        if page_count > 0 {
            out.push(FrozenPageRun {
                object_id: oid,
                page_start,
                page_count,
                source: FrozenRunSource::CopiedBytes { slice: None, bytes },
                discardable: false,
            });
        }
    }
    Ok(())
}

pub(super) fn capture_file_content_runs<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    oid: u64,
    total_pages: u64,
    hold: &mut FrozenExtentHold,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    let extents = mm.file_content_resident_extents(fc)?;
    let mut cur: Option<(u64, ExtentSlice)> = None;

    for (file_page, slice, _cow) in extents {
        if file_page >= total_pages {
            break;
        }
        let avail = (total_pages - file_page).min(u64::from(slice.page_count)) as u32;
        if avail == 0 {
            continue;
        }
        let clipped = if avail < slice.page_count {
            slice.subrange(0, avail)?
        } else {
            slice
        };
        if let Some((run_start, ref mut run_slice)) = cur
            && run_start.checked_add(u64::from(run_slice.page_count)) == Some(file_page)
            && run_slice.extent == clipped.extent
            && run_slice.start_page.checked_add(run_slice.page_count) == Some(clipped.start_page)
            && let Some(new_cnt) = run_slice.page_count.checked_add(clipped.page_count)
        {
            run_slice.page_count = new_cnt;
            continue;
        }
        if let Some((run_start, run_slice)) = cur.take() {
            hold.acquire(run_slice)?;
            out.push(FrozenPageRun {
                object_id: oid,
                page_start: run_start,
                page_count: run_slice.page_count,
                source: FrozenRunSource::Extent(run_slice),
                discardable: false,
            });
        }
        cur = Some((file_page, clipped));
    }

    if let Some((run_start, run_slice)) = cur {
        hold.acquire(run_slice)?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: run_start,
            page_count: run_slice.page_count,
            source: FrozenRunSource::Extent(run_slice),
            discardable: false,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn capture_vma_runs<P: Platform>(
    mm: &MmManager<P>,
    as_handle: Handle<AddressSpace>,
    oid: u64,
    vma_start: u64,
    vma_end: u64,
    image_file: bool,
    discardable: bool,
    hold: &mut FrozenExtentHold,
    out: &mut Vec<FrozenPageRun>,
) -> Result<(), SnapshotError> {
    let resident_runs = if image_file {
        mm.private_file_overrides(as_handle, vma_start, vma_end)?
    } else {
        mm.resident_runs_in_range(as_handle, vma_start, vma_end)?
    };
    let mut cur: Option<(u64, ExtentSlice)> = None;

    let flush_run = |run_start: u64,
                     run_slice: ExtentSlice,
                     hold: &mut FrozenExtentHold,
                     out: &mut Vec<FrozenPageRun>|
     -> Result<(), SnapshotError> {
        hold.acquire(run_slice)?;
        out.push(FrozenPageRun {
            object_id: oid,
            page_start: run_start,
            page_count: run_slice.page_count,
            source: FrozenRunSource::Extent(run_slice),
            discardable,
        });
        Ok(())
    };

    for (run_va, slice) in resident_runs {
        let page = run_va / PAGE_SIZE_U64;
        if let Some((run_start, ref mut run_slice)) = cur
            && run_start.checked_add(u64::from(run_slice.page_count)) == Some(page)
            && run_slice.extent == slice.extent
            && run_slice.start_page.checked_add(run_slice.page_count) == Some(slice.start_page)
            && let Some(new_cnt) = run_slice.page_count.checked_add(slice.page_count)
        {
            run_slice.page_count = new_cnt;
            continue;
        }
        if let Some((run_start, run_slice)) = cur.take() {
            flush_run(run_start, run_slice, hold, out)?;
        }
        cur = Some((page, slice));
    }

    if let Some((run_start, run_slice)) = cur {
        flush_run(run_start, run_slice, hold, out)?;
    }
    Ok(())
}
