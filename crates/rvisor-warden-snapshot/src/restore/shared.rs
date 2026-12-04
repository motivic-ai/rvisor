//! Cleanup RAII guards, shared-anonymous object classification/restore, and
//! warm-preload bulk population helpers used during snapshot restore.

use std::collections::HashMap;
use std::sync::Arc;

use rvisor_blob::BlobStore;
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{MappingFlags, MmError, MmManager};
use rvisor_kernel_table::{Handle, RegisteredThread};

use super::PAGE_SIZE_U64;
use super::backing::{WarmPageCache, WarmPageSlice};
use crate::capture::SnapshotLineage;
use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeReader, is_shared_anon_object_id};
use crate::manifest::SnapshotManifest;
use crate::profile::BlobProfileRecorder;

/// RAII rollback guard destroying partially-restored address spaces and file
/// contents (spaces first so all VMA/rmap references drop cleanly) if
/// [`crate::capture::SnapshotEngine::restore_snapshot`] returns an error before completing.
pub(super) struct RestoreMmCleanupGuard<'a, P: Platform> {
    pub(super) mm: Option<&'a MmManager<P>>,
    pub(super) thread: Option<&'a RegisteredThread>,
    pub(super) spaces: Vec<(u64, Handle<AddressSpace>)>,
    pub(super) files: Vec<(u64, Handle<FileContent>)>,
    pub(super) lazy_files: Vec<Handle<FileContent>>,
    pub(super) armed: bool,
}

impl<P: Platform> Drop for RestoreMmCleanupGuard<'_, P> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let (Some(mm), Some(thread)) = (self.mm, self.thread) {
            for (_, as_h) in self.spaces.drain(..) {
                let _ = mm.destroy_address_space(thread, as_h);
            }
            for fc in self.lazy_files.drain(..) {
                let _ = mm.destroy_file_content(thread, fc);
            }
            for (_, fc) in self.files.drain(..) {
                let _ = mm.destroy_file_content(thread, fc);
            }
        }
    }
}

pub(super) struct SharedSliceReleaseGuard<'a> {
    pub(super) pool: &'a ExtentPool,
    pub(super) slices: Vec<ExtentSlice>,
}

impl Drop for SharedSliceReleaseGuard<'_> {
    fn drop(&mut self) {
        for slice in self.slices.drain(..) {
            let _ = self.pool.release_range(slice);
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum SharedObjectKind {
    Anon,
    File,
}

pub(super) fn classify_shared_objects(
    manifest: &SnapshotManifest,
    fc_sizes: &HashMap<u64, u64>,
) -> Result<HashMap<u64, SharedObjectKind>, SnapshotError> {
    let mut kinds: HashMap<u64, SharedObjectKind> = HashMap::new();
    for space_desc in &manifest.memory_spaces {
        for vma in &space_desc.vmas {
            let vma_flags = MappingFlags(vma.flags);
            if vma_flags.is_immutable() {
                continue;
            }
            let Some(fid) = vma.file_object_id else {
                continue;
            };
            if !is_shared_anon_object_id(fid) {
                continue;
            }
            if !vma_flags.is_shared() {
                return Err(SnapshotError::InvalidManifest(format!(
                    "non-MAP_SHARED VMA [{:#x}..{:#x}) references shared_anon object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                )));
            }
            let Some(&fc_size) = fc_sizes.get(&fid) else {
                return Err(SnapshotError::InvalidManifest(format!(
                    "VMA [{:#x}..{:#x}) references missing shared_anon object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                )));
            };
            let end = vma.file_offset.checked_add(vma.len).ok_or_else(|| {
                SnapshotError::InvalidManifest(format!(
                    "shared_anon VMA [{:#x}..{:#x}) file_offset {:#x} + len {:#x} overflows u64",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                    vma.file_offset,
                    vma.len,
                ))
            })?;
            if end.div_ceil(PAGE_SIZE_U64) > fc_size.div_ceil(PAGE_SIZE_U64) {
                return Err(SnapshotError::InvalidManifest(format!(
                    "shared_anon VMA [{:#x}..{:#x}) range [{:#x}..{:#x}) exceeds FileContent size {fc_size:#x} for object_id {fid:#x}",
                    vma.start,
                    vma.start.saturating_add(vma.len),
                    vma.file_offset,
                    end,
                )));
            }
            let kind = if vma_flags.is_anonymous() {
                if vma.len == 0
                    || !vma.file_offset.is_multiple_of(PAGE_SIZE_U64)
                    || !vma.len.is_multiple_of(PAGE_SIZE_U64)
                    || !fc_size.is_multiple_of(PAGE_SIZE_U64)
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "shared_anon VMA [{:#x}..{:#x}) has unaligned range [{:#x}..{:#x}) for size {fc_size:#x} (object_id {fid:#x})",
                        vma.start,
                        vma.start.saturating_add(vma.len),
                        vma.file_offset,
                        end,
                    )));
                }
                SharedObjectKind::Anon
            } else {
                SharedObjectKind::File
            };
            if let Some(prev) = kinds.insert(fid, kind)
                && prev != kind
            {
                return Err(SnapshotError::InvalidManifest(format!(
                    "shared_anon object_id {fid:#x} referenced by both anonymous and file VMAs"
                )));
            }
        }
    }
    Ok(kinds)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn restore_shared_anon_extent(
    guard: &mut SharedSliceReleaseGuard<'_>,
    store: &dyn BlobStore,
    tree: &ExtentTreeReader,
    cache: &WarmPageCache,
    recorder: Option<&BlobProfileRecorder>,
    oid: u64,
    total_pages: u32,
    lineage: &mut SnapshotLineage,
) -> Result<ExtentSlice, SnapshotError> {
    let pool = guard.pool;
    let slice = pool.alloc_dense_extent(total_pages)?;
    guard.slices.push(slice);

    let warm_runs = cache.take_contiguous_runs_in_range(oid, 0, u64::from(total_pages));
    let mut warm_intervals: Vec<(u64, u64)> = Vec::with_capacity(warm_runs.len());
    for (run_start, slices) in warm_runs {
        copy_warm_slices_to_extent(pool, slice.extent, run_start, &slices)?;
        let count = slices.len() as u32;
        if let Some(rec) = recorder {
            rec.record(oid, run_start, count);
        }
        warm_intervals.push((run_start, run_start + u64::from(count)));
    }

    for entry in tree.lookup_range(oid, 0, total_pages)? {
        let records = lineage.clean_pages.entry(oid).or_default();
        for p in 0..entry.page_count {
            let logical_page = entry.page_start + u64::from(p);
            let ext_page = slice.start_page + (logical_page as u32);
            records.insert(
                logical_page,
                crate::capture::CleanPageRecord {
                    extent_id: Some(slice.extent),
                    extent_page: ext_page,
                    backing: entry.backing.subslice_pages(p, 1)?,
                },
            );
        }
        match entry.backing {
            ExtentBacking::Zero { .. } => {}
            ExtentBacking::Peer { .. } => {
                return Err(SnapshotError::InvalidExtentTree(
                    "shared_anon extent references a peer".into(),
                ));
            }
            ExtentBacking::Blob { .. } => {
                let entry_end = entry.page_start + u64::from(entry.page_count);
                let mut cur = entry.page_start;
                let mut wi = warm_intervals.partition_point(|&(_, we)| we <= cur);
                while cur < entry_end {
                    let seg_end = if let Some(&(ws, we)) = warm_intervals.get(wi) {
                        if ws <= cur {
                            cur = we.min(entry_end);
                            wi += 1;
                            continue;
                        }
                        ws.min(entry_end)
                    } else {
                        entry_end
                    };
                    let rel = (cur - entry.page_start) as u32;
                    let cnt = (seg_end - cur) as u32;
                    let ExtentBacking::Blob {
                        blob_id,
                        blob_offset,
                        len,
                    } = entry.backing.subslice_pages(rel, cnt)?
                    else {
                        unreachable!()
                    };
                    if len > 0 {
                        let bytes =
                            store.get_range(&blob_id, u64::from(blob_offset), len as usize)?;
                        if bytes.len() != len as usize {
                            return Err(SnapshotError::InvalidExtentTree(
                                "short shared_anon blob read".into(),
                            ));
                        }
                        pool.copy_to_guest(slice.extent, cur * PAGE_SIZE_U64, &bytes)
                            .map_err(|_| SnapshotError::Mm(MmError::BackingIo))?;
                    }
                    if let Some(rec) = recorder {
                        rec.record(oid, cur, cnt);
                    }
                    cur = seg_end;
                }
            }
        }
    }

    // Safe without synchronization: `slice` is freshly allocated and not yet
    // mapped into any address space, and no guest or snapshot drain runs during restore.
    pool.clear_slice_dirty(slice)?;
    Ok(slice)
}

fn copy_warm_slices_to_extent(
    pool: &ExtentPool,
    extent: rvisor_kernel_frames::ExtentId,
    dst_page_offset: u64,
    chunk: &[WarmPageSlice],
) -> Result<(), SnapshotError> {
    let mut idx = 0usize;
    while idx < chunk.len() {
        let first = &chunk[idx];
        if first.len == 0 {
            idx += 1;
            continue;
        }
        let start_idx = idx;
        let buf_start = first.offset;
        let mut buf_end = first.offset + first.len;
        idx += 1;
        if first.len == PAGE_SIZE {
            while idx < chunk.len() {
                let next = &chunk[idx];
                if next.len == 0 || !Arc::ptr_eq(&first.buf, &next.buf) || next.offset != buf_end {
                    break;
                }
                buf_end += next.len;
                idx += 1;
                if next.len != PAGE_SIZE {
                    break;
                }
            }
        }
        let dst_off = dst_page_offset
            .checked_add(start_idx as u64)
            .and_then(|p| p.checked_mul(PAGE_SIZE_U64))
            .ok_or_else(|| SnapshotError::InvalidManifest("warm slice offset overflow".into()))?;
        pool.copy_to_guest(extent, dst_off, &first.buf[buf_start..buf_end])
            .map_err(|_| SnapshotError::Mm(MmError::BackingIo))?;
    }
    Ok(())
}

const MAX_BULK_EXTENT_PAGES: usize = 16 * 1024; // 64 MiB cap per ExtentPool allocation

pub(super) fn populate_fc_from_warm_runs<P: Platform>(
    mm: &MmManager<P>,
    fc: Handle<FileContent>,
    base_page_offset: u64,
    runs: Vec<(u64, Vec<WarmPageSlice>)>,
    recorder: Option<&BlobProfileRecorder>,
    object_id: u64,
) -> Result<(), SnapshotError> {
    let pool = mm.pool();
    for (run_start_logical, slices) in runs {
        let mut cursor = 0usize;
        while cursor < slices.len() {
            let chunk_len = (slices.len() - cursor).min(MAX_BULK_EXTENT_PAGES);
            let chunk = &slices[cursor..cursor + chunk_len];
            let chunk_pages = chunk_len as u32;
            let chunk_logical_start = run_start_logical
                .checked_add(cursor as u64)
                .ok_or_else(|| SnapshotError::InvalidManifest("warm run page overflow".into()))?;
            let file_page_start = chunk_logical_start
                .checked_sub(base_page_offset)
                .ok_or_else(|| {
                    SnapshotError::InvalidManifest("warm run below VMA base page".into())
                })?;

            let ext_slice = pool.alloc_dense_extent(chunk_pages)?;
            if let Err(err) = copy_warm_slices_to_extent(pool, ext_slice.extent, 0, chunk) {
                let _ = pool.release_range(ext_slice);
                return Err(err);
            }

            mm.insert_file_content_extent(fc, file_page_start, ext_slice, true)?;
            if let Some(rec) = recorder {
                rec.record(object_id, chunk_logical_start, chunk_pages);
            }
            cursor += chunk_len;
        }
    }
    Ok(())
}
