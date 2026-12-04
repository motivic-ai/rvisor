use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore, ExtentPacker};
use rvisor_kernel_frames::{DirtyPageSet, ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};

use super::frozen::{dirty_page_at, is_in_ranges, is_provably_clean_page};
use super::{
    CaptureOptions, CleanPageRecord, FrozenPageRun, FrozenRunSource, LazyBackedRange,
    PAGE_SIZE_U64, SnapshotCommitStats, SnapshotLineage,
};
use crate::error::SnapshotError;
use crate::extent_tree::{
    ExtentBacking, ExtentEntry, ExtentTreeReader, ExtentTreeWriter, ExtentUpdate,
};

// ===========================================================================
// Background commit: Delta vs Full memory packing + ExtentTree update
// ===========================================================================

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_memory_delta(
    store: &Arc<dyn BlobStore>,
    pool: &ExtentPool,
    options: &CaptureOptions,
    lineage: &mut SnapshotLineage,
    frozen_runs: &[FrozenPageRun],
    surviving_lazy_ranges: &HashMap<u64, Vec<LazyBackedRange>>,
    invalidated_lazy_ranges: &HashMap<u64, Vec<(u64, u64)>>,
    dirty_pages: &DirtyPageSet,
    stats: &mut SnapshotCommitStats,
) -> Result<BlobId, SnapshotError> {
    // Pending true-dirty contiguous runs to pack into ExtentPacker.
    struct PendingPackRun {
        object_id: u64,
        page_start: u64,
        extents: Vec<(Option<ExtentId>, u32)>,
        bytes: Vec<u8>,
    }

    // Lazily open the prior tree ONLY for on-demand lookup of faulted/dirty pages
    // that have no local `CleanPageRecord` yet (never calling `collect_all()`).
    let prev_tree = lineage
        .last_memory_tree_root
        .map(|root| ExtentTreeReader::new(Arc::clone(store), root));

    let mut updates: Vec<ExtentUpdate> = Vec::new();

    // Emit removals for invalidated lazy ranges FIRST (chronological order in
    // `normalize_updates` ensures any newly allocated/faulted pages at the same VA
    // cleanly override these removals below).
    for (&oid, ranges) in invalidated_lazy_ranges {
        for &(s, e) in ranges {
            push_remove_range(&mut updates, oid, s, e);
        }
    }

    let mut pending_packs: Vec<PendingPackRun> = Vec::new();
    let mut zero_updates: Vec<(u64, u64, Option<ExtentId>, u32)> = Vec::new();
    let mut preserved_reused_updates: Vec<(u64, u64, ExtentBacking)> = Vec::new();
    let mut visited_pages: HashMap<u64, HashSet<u64>> = HashMap::new();
    let mut page_buf = [0u8; PAGE_SIZE];
    let mut discard = ZeroDiscard::new(pool, options);

    for run in frozen_runs {
        let visited = visited_pages.entry(run.object_id).or_default();
        if matches!(run.source, FrozenRunSource::CleanSharedAnon) {
            for rel in 0..run.page_count {
                let logical_page = run.page_start.checked_add(u64::from(rel)).ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("logical page overflow".into())
                })?;
                visited.insert(logical_page);
            }
            stats.clean_pages_reused += u64::from(run.page_count);
            continue;
        }

        let obj_clean = lineage.clean_pages.entry(run.object_id).or_default();
        let inv_ranges = invalidated_lazy_ranges.get(&run.object_id);
        let dirty_base = match &run.source {
            FrozenRunSource::Extent(slice) => {
                pool.dirty_page_for(slice.extent, slice.start_page).ok()
            }
            FrozenRunSource::CopiedBytes { .. } | FrozenRunSource::CleanSharedAnon => None,
        };

        for rel in 0..run.page_count {
            let logical_page = run
                .page_start
                .checked_add(u64::from(rel))
                .ok_or_else(|| SnapshotError::InvalidExtentTree("logical page overflow".into()))?;
            visited.insert(logical_page);

            let prev_rec = obj_clean.get(&logical_page).copied();
            let in_invalidated = is_in_ranges(inv_ranges, logical_page);

            let (cur_ext_id, cur_ext_page) = match &run.source {
                FrozenRunSource::Extent(slice) => {
                    let ext_page = slice.start_page + rel;
                    if is_provably_clean_page(
                        dirty_pages,
                        prev_rec,
                        in_invalidated,
                        slice.extent,
                        ext_page,
                        dirty_page_at(dirty_base, rel),
                    ) {
                        stats.clean_pages_reused += 1;
                        continue;
                    }
                    (Some(slice.extent), ext_page)
                }
                FrozenRunSource::CopiedBytes { slice, .. } => match slice {
                    Some(s) => (Some(s.extent), s.start_page + rel),
                    None => (None, 0),
                },
                FrozenRunSource::CleanSharedAnon => unreachable!(),
            };

            // Candidate dirty page: read frozen bytes.
            stats.dirty_pages_scanned += 1;
            read_frozen_page(pool, &run.source, rel, &mut page_buf)?;

            // False-dirt filtering (Issue #100): resolve base backing from `clean_pages`
            // or on-demand from `prev_tree` (O(log N), zero eager full-tree scan!).
            if options.filter_false_dirty {
                let base_backing = if let Some(prev) = prev_rec {
                    Some(prev.backing)
                } else if let Some(ref tree) = prev_tree {
                    lookup_single_page_backing(tree, run.object_id, logical_page)?
                } else {
                    None
                };
                if let Some(base_b) = base_backing
                    && page_matches_backing(store.as_ref(), &page_buf, base_b)?
                {
                    stats.false_dirty_pages += 1;
                    if matches!(base_b, ExtentBacking::Zero { .. }) {
                        discard.push(run.discardable, cur_ext_id, cur_ext_page);
                    }
                    // Update clean tracking to current (ExtentId, extent_page) keeping old blob pointer!
                    obj_clean.insert(
                        logical_page,
                        CleanPageRecord {
                            extent_id: cur_ext_id,
                            extent_page: cur_ext_page,
                            backing: base_b,
                        },
                    );
                    if in_invalidated {
                        // Override the earlier invalidated-range removal while still uploading 0 data bytes!
                        preserved_reused_updates.push((run.object_id, logical_page, base_b));
                    }
                    continue;
                }
            }

            // Zero-page folding: avoid packing 4 KiB of zeros.
            if options.fold_zero_pages && is_all_zero(&page_buf) {
                stats.dirty_pages_committed += 1;
                stats.zero_pages_folded += 1;
                discard.push(run.discardable, cur_ext_id, cur_ext_page);
                zero_updates.push((run.object_id, logical_page, cur_ext_id, cur_ext_page));
                continue;
            }

            // True dirty non-zero page: coalesce into contiguous PendingPackRun.
            stats.dirty_pages_committed += 1;
            if let Some(last) = pending_packs.last_mut()
                && last.object_id == run.object_id
                && last.page_start.checked_add(last.extents.len() as u64) == Some(logical_page)
            {
                last.extents.push((cur_ext_id, cur_ext_page));
                last.bytes.extend_from_slice(&page_buf);
            } else {
                let mut bytes = Vec::with_capacity(PAGE_SIZE);
                bytes.extend_from_slice(&page_buf);
                pending_packs.push(PendingPackRun {
                    object_id: run.object_id,
                    page_start: logical_page,
                    extents: vec![(cur_ext_id, cur_ext_page)],
                    bytes,
                });
            }
        }
    }
    stats.zero_pages_discarded += discard.finish();

    // Pack all true-dirty runs into ExtentPacker.
    let mut packer = ExtentPacker::new(store.as_ref(), options.blob_cap)?;
    for run in &pending_packs {
        let _ = packer.push(&run.bytes)?;
    }
    let data_blobs_written = packer.blobs_written() as u64;
    let packed_slices = packer.finish()?;
    let mut unique_blobs_written: HashSet<BlobId> = HashSet::new();

    for (run, slices) in pending_packs.into_iter().zip(packed_slices) {
        let obj_clean = lineage.clean_pages.entry(run.object_id).or_default();
        let mut rel_page = 0usize;
        for slice in slices {
            unique_blobs_written.insert(slice.blob_id);
            stats.data_bytes_written += slice.len as u64;
            stats.memory_data_bytes_written += slice.len as u64;
            let count = (slice.len as usize) / PAGE_SIZE;
            let backing = ExtentBacking::Blob {
                blob_id: slice.blob_id,
                blob_offset: slice.offset,
                len: slice.len,
            };
            updates.push(ExtentUpdate::set(
                run.object_id,
                run.page_start + (rel_page as u64),
                count as u32,
                backing,
            ));
            for i in 0..count {
                let (ext_id, ext_page) = run.extents[rel_page + i];
                let p_backing = ExtentBacking::Blob {
                    blob_id: slice.blob_id,
                    blob_offset: slice.offset + ((i * PAGE_SIZE) as u32),
                    len: PAGE_SIZE as u32,
                };
                obj_clean.insert(
                    run.page_start + ((rel_page + i) as u64),
                    CleanPageRecord {
                        extent_id: ext_id,
                        extent_page: ext_page,
                        backing: p_backing,
                    },
                );
            }
            rel_page += count;
        }
    }
    stats.memory_data_blobs_written =
        unique_blobs_written.len().max(data_blobs_written as usize) as u64;

    // Emit preserved-backing overrides for pages inside invalidated ranges whose new
    // bytes matched prior backing (0 new data bytes uploaded).
    for (oid, page, backing) in preserved_reused_updates {
        updates.push(ExtentUpdate::set(oid, page, 1, backing));
    }

    // Emit zero-folded updates.
    for (oid, page, ext_id, ext_page) in zero_updates {
        let backing = ExtentBacking::Zero {
            len: PAGE_SIZE as u32,
        };
        updates.push(ExtentUpdate::set(oid, page, 1, backing));
        lineage.clean_pages.entry(oid).or_default().insert(
            page,
            CleanPageRecord {
                extent_id: ext_id,
                extent_page: ext_page,
                backing,
            },
        );
    }

    // Detect pages that were previously in `clean_pages` and are now unmapped or zapped
    // (preserving only pages covered by a surviving exact-identity lazy range).
    let mut removed_keys: Vec<(u64, u64)> = Vec::new();
    for (&oid, pages_map) in &lineage.clean_pages {
        let visited = visited_pages.get(&oid);
        let lazy_ranges = surviving_lazy_ranges.get(&oid);
        for &page in pages_map.keys() {
            if visited.is_some_and(|v| v.contains(&page)) {
                continue;
            }
            if lazy_ranges
                .is_some_and(|rs| rs.iter().any(|r| page >= r.page_start && page < r.page_end))
            {
                stats.clean_pages_reused += 1;
                continue;
            }
            removed_keys.push((oid, page));
        }
    }
    for (oid, page) in removed_keys {
        if let Some(m) = lineage.clean_pages.get_mut(&oid) {
            m.remove(&page);
        }
        updates.push(ExtentUpdate::remove(oid, page, 1));
    }

    // Update `lineage.lazy_backed_ranges` to strictly the surviving unfaulted intervals
    // (promoting all visited/faulted runs into `clean_pages` so the two sets stay disjoint).
    update_lineage_lazy_ranges(lineage, surviving_lazy_ranges, frozen_runs);

    let writer = ExtentTreeWriter::new(store.as_ref(), options.tree_config)?;
    let (new_root, tree_stats) = writer.apply_updates(lineage.last_memory_tree_root, &updates)?;
    stats.index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_nodes_written += tree_stats.index_nodes_written;
    stats.extent_tree_subtrees_reused += tree_stats.subtrees_reused;

    Ok(new_root)
}

#[derive(Default)]
struct FullMemoryChunk {
    object_id: u64,
    page_start: u64,
    extents: Vec<(Option<ExtentId>, u32, bool)>,
    bytes: Vec<u8>,
}

impl FullMemoryChunk {
    fn flush(
        &mut self,
        store: &dyn BlobStore,
        entries: &mut Vec<ExtentEntry>,
        clean: &mut HashMap<u64, HashMap<u64, CleanPageRecord>>,
        written: &mut HashSet<BlobId>,
        stats: &mut SnapshotCommitStats,
    ) -> Result<(), SnapshotError> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let (blob_id, _) = store.put_data(&self.bytes)?;
        let len = self.bytes.len() as u32;
        written.insert(blob_id);
        stats.data_bytes_written += u64::from(len);
        stats.memory_data_bytes_written += u64::from(len);
        entries.push(ExtentEntry::new(
            self.object_id,
            self.page_start,
            self.extents.len() as u32,
            ExtentBacking::Blob {
                blob_id,
                blob_offset: 0,
                len,
            },
        ));
        let clean = clean.entry(self.object_id).or_default();
        for (i, (extent_id, extent_page, is_resident)) in self.extents.drain(..).enumerate() {
            if is_resident {
                clean.insert(
                    self.page_start + i as u64,
                    CleanPageRecord {
                        extent_id,
                        extent_page,
                        backing: ExtentBacking::Blob {
                            blob_id,
                            blob_offset: (i * PAGE_SIZE) as u32,
                            len: PAGE_SIZE as u32,
                        },
                    },
                );
            }
        }
        self.bytes.clear();
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn commit_memory_full(
    store: &Arc<dyn BlobStore>,
    pool: &ExtentPool,
    options: &CaptureOptions,
    lineage: &mut SnapshotLineage,
    frozen_runs: &[FrozenPageRun],
    surviving_lazy_ranges: &HashMap<u64, Vec<LazyBackedRange>>,
    stats: &mut SnapshotCommitStats,
) -> Result<BlobId, SnapshotError> {
    // Hold page locations only. The frozen extent (or the prior tree's immutable
    // blob) already owns the bytes until commit completes.
    enum PageSource<'a> {
        Resident(&'a FrozenRunSource, u32),
        Blob(BlobId, u32, u32),
    }

    impl PageSource<'_> {
        fn read(
            &self,
            pool: &ExtentPool,
            store: &dyn BlobStore,
            buf: &mut [u8; PAGE_SIZE],
        ) -> Result<(), SnapshotError> {
            match self {
                Self::Resident(source, rel) => read_frozen_page(pool, source, *rel, buf),
                Self::Blob(id, offset, len) => {
                    let (data, padding) = buf.split_at_mut(*len as usize);
                    store.get_range_into(id, u64::from(*offset), data)?;
                    padding.fill(0);
                    Ok(())
                }
            }
        }
    }

    struct LivePageData<'a> {
        extent_id: Option<ExtentId>,
        extent_page: u32,
        is_resident: bool,
        discardable: bool,
        source: PageSource<'a>,
    }

    let mut live_pages = BTreeMap::new();
    let mut page_buf = [0u8; PAGE_SIZE];

    for run in frozen_runs {
        for rel in 0..run.page_count {
            let logical_page = run
                .page_start
                .checked_add(u64::from(rel))
                .ok_or_else(|| SnapshotError::InvalidExtentTree("logical page overflow".into()))?;
            let (extent_id, extent_page) = match &run.source {
                FrozenRunSource::Extent(slice)
                | FrozenRunSource::CopiedBytes {
                    slice: Some(slice), ..
                } => (Some(slice.extent), slice.start_page + rel),
                FrozenRunSource::CopiedBytes { slice: None, .. } => (None, 0),
                FrozenRunSource::CleanSharedAnon => {
                    return Err(SnapshotError::InvalidArgument(
                        "clean shared-anon placeholder cannot be committed as a full snapshot"
                            .into(),
                    ));
                }
            };
            stats.dirty_pages_scanned += 1;
            stats.dirty_pages_committed += 1;
            live_pages.insert(
                (run.object_id, logical_page),
                LivePageData {
                    extent_id,
                    extent_page,
                    is_resident: true,
                    discardable: run.discardable,
                    source: PageSource::Resident(&run.source, rel),
                },
            );
        }
    }

    // Materialize untouched lazy pages strictly from `surviving_lazy_ranges` so Full
    // snapshots have ZERO dependency on any earlier family AND never resurrect
    // unmapped / replaced / truncated lazy ranges!
    if !surviving_lazy_ranges.is_empty()
        && let Some(prev_root) = lineage.last_memory_tree_root
    {
        let reader = ExtentTreeReader::new(Arc::clone(store), prev_root);
        for (&oid, ranges) in surviving_lazy_ranges {
            for r in ranges {
                let mut cursor = r.page_start;
                while cursor < r.page_end {
                    let span = (r.page_end - cursor).min(u64::from(u32::MAX)) as u32;
                    for ext in reader.lookup_range(oid, cursor, span)? {
                        for rel in 0..ext.page_count {
                            let Some(p) = ext.page_start.checked_add(u64::from(rel)) else {
                                break;
                            };
                            if live_pages.contains_key(&(oid, p)) {
                                continue;
                            }
                            let source = match ext.backing.subslice_pages(rel, 1)? {
                                ExtentBacking::Zero { .. } => continue,
                                ExtentBacking::Blob {
                                    blob_id,
                                    blob_offset,
                                    len,
                                } => PageSource::Blob(blob_id, blob_offset, len),
                                ExtentBacking::Peer { .. } => {
                                    return Err(SnapshotError::InvalidExtentTree(
                                        "cannot read unhashed peer extent directly from BlobStore"
                                            .into(),
                                    ));
                                }
                            };
                            stats.dirty_pages_scanned += 1;
                            stats.dirty_pages_committed += 1;
                            live_pages.insert(
                                (oid, p),
                                LivePageData {
                                    extent_id: None,
                                    extent_page: 0,
                                    is_resident: false,
                                    discardable: false,
                                    source,
                                },
                            );
                        }
                    }
                    cursor = cursor.saturating_add(u64::from(span));
                }
            }
        }
    }

    let mut entries: Vec<ExtentEntry> = Vec::with_capacity(live_pages.len());
    let mut new_clean: HashMap<u64, HashMap<u64, CleanPageRecord>> = HashMap::new();
    let mut written_blobs: HashSet<BlobId> = HashSet::new();
    let mut discard = ZeroDiscard::new(pool, options);

    // Step 1 (optional BlobProfile hot-first layout): pack hot profile ranges
    // contiguously at the front of fresh data blobs in exact first-touch order!
    if let Some(ref profile) = options.layout_profile {
        let mut packer = ExtentPacker::new(store.as_ref(), options.blob_cap)?;
        let mut hot_order: Vec<(u64, u64, Option<ExtentId>, u32, bool)> = Vec::new();

        for &range in &profile.entries {
            for rel in 0..range.page_count {
                let Some(p) = range.page_start.checked_add(rel as u64) else {
                    break;
                };
                let key = (range.object_id, p);
                let Some(page_data) = live_pages.remove(&key) else {
                    continue;
                };
                page_data.source.read(pool, store.as_ref(), &mut page_buf)?;
                if options.fold_zero_pages && is_all_zero(&page_buf) {
                    stats.zero_pages_folded += 1;
                    discard.push(
                        page_data.discardable,
                        page_data.extent_id,
                        page_data.extent_page,
                    );
                    let backing = ExtentBacking::Zero {
                        len: PAGE_SIZE as u32,
                    };
                    entries.push(ExtentEntry::new(key.0, key.1, 1, backing));
                    if page_data.is_resident {
                        new_clean.entry(key.0).or_default().insert(
                            key.1,
                            CleanPageRecord {
                                extent_id: page_data.extent_id,
                                extent_page: page_data.extent_page,
                                backing,
                            },
                        );
                    }
                    continue;
                }
                let _ = packer.push(&page_buf)?;
                hot_order.push((
                    key.0,
                    key.1,
                    page_data.extent_id,
                    page_data.extent_page,
                    page_data.is_resident,
                ));
            }
        }

        let packed_hot = packer.finish()?;
        for ((oid, page, ext_id, ext_page, is_resident), slices) in
            hot_order.into_iter().zip(packed_hot)
        {
            if let Some(slice) = slices.into_iter().next() {
                written_blobs.insert(slice.blob_id);
                stats.data_bytes_written += slice.len as u64;
                stats.memory_data_bytes_written += slice.len as u64;
                let backing = ExtentBacking::Blob {
                    blob_id: slice.blob_id,
                    blob_offset: slice.offset,
                    len: slice.len,
                };
                entries.push(ExtentEntry::new(oid, page, 1, backing));
                if is_resident {
                    new_clean.entry(oid).or_default().insert(
                        page,
                        CleanPageRecord {
                            extent_id: ext_id,
                            extent_page: ext_page,
                            backing,
                        },
                    );
                }
            }
        }
    }

    // Preserve fixed-offset cuts within each logical run, writing a chunk as
    // soon as it reaches the blob cap or the next page is discontinuous.
    let mut chunk = FullMemoryChunk::default();
    for ((oid, page), page_data) in live_pages {
        page_data.source.read(pool, store.as_ref(), &mut page_buf)?;
        if options.fold_zero_pages && is_all_zero(&page_buf) {
            stats.zero_pages_folded += 1;
            discard.push(
                page_data.discardable,
                page_data.extent_id,
                page_data.extent_page,
            );
            let backing = ExtentBacking::Zero {
                len: PAGE_SIZE as u32,
            };
            entries.push(ExtentEntry::new(oid, page, 1, backing));
            if page_data.is_resident {
                new_clean.entry(oid).or_default().insert(
                    page,
                    CleanPageRecord {
                        extent_id: page_data.extent_id,
                        extent_page: page_data.extent_page,
                        backing,
                    },
                );
            }
            continue;
        }
        if chunk.object_id != oid
            || chunk.page_start.checked_add(chunk.extents.len() as u64) != Some(page)
            || chunk.bytes.len() == options.blob_cap
        {
            chunk.flush(
                store.as_ref(),
                &mut entries,
                &mut new_clean,
                &mut written_blobs,
                stats,
            )?;
        }
        if chunk.bytes.is_empty() {
            chunk.object_id = oid;
            chunk.page_start = page;
        }
        chunk.bytes.extend_from_slice(&page_buf);
        chunk.extents.push((
            page_data.extent_id,
            page_data.extent_page,
            page_data.is_resident,
        ));
    }
    chunk.flush(
        store.as_ref(),
        &mut entries,
        &mut new_clean,
        &mut written_blobs,
        stats,
    )?;
    stats.zero_pages_discarded += discard.finish();

    entries.sort_by_key(|e| (e.object_id, e.page_start));
    stats.memory_data_blobs_written = written_blobs.len() as u64;
    lineage.clean_pages = new_clean;
    update_lineage_lazy_ranges(lineage, surviving_lazy_ranges, frozen_runs);

    let writer = ExtentTreeWriter::new(store.as_ref(), options.tree_config)?;
    let (root, tree_stats) = writer.build_from_sorted(&entries)?;
    stats.index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_index_bytes_written += tree_stats.index_bytes_written;
    stats.extent_tree_nodes_written += tree_stats.index_nodes_written;

    Ok(root)
}

fn lookup_single_page_backing(
    tree: &ExtentTreeReader,
    object_id: u64,
    page: u64,
) -> Result<Option<ExtentBacking>, SnapshotError> {
    let Some(entry) = tree.lookup_page(object_id, page)? else {
        return Ok(None);
    };
    let next_page = page
        .checked_add(1)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("page index u64::MAX overflow".into()))?;
    Ok(Some(entry.slice_pages(page, next_page)?.backing))
}

fn push_remove_range(updates: &mut Vec<ExtentUpdate>, oid: u64, start: u64, end: u64) {
    let mut cur = start;
    while cur < end {
        let len = (end - cur).min(u64::from(u32::MAX)) as u32;
        updates.push(ExtentUpdate::remove(oid, cur, len));
        cur = cur.saturating_add(u64::from(len));
    }
}

/// Compute exact sorted disjoint page intervals present in `prev` that are NOT
/// covered by `kept`.
pub(super) fn compute_invalidated_intervals(
    prev: &[LazyBackedRange],
    kept: &[LazyBackedRange],
) -> Vec<(u64, u64)> {
    let mut orig: Vec<(u64, u64)> = prev
        .iter()
        .filter(|r| r.page_start < r.page_end)
        .map(|r| (r.page_start, r.page_end))
        .collect();
    let mut keep: Vec<(u64, u64)> = kept
        .iter()
        .filter(|r| r.page_start < r.page_end)
        .map(|r| (r.page_start, r.page_end))
        .collect();
    merge_intervals(&mut orig);
    merge_intervals(&mut keep);

    let mut out = Vec::new();
    let mut ki = 0usize;
    for (mut os, oe) in orig {
        while ki < keep.len() && keep[ki].1 <= os {
            ki += 1;
        }
        let mut j = ki;
        while j < keep.len() && keep[j].0 < oe {
            let (ks, ke) = keep[j];
            if ks > os {
                out.push((os, ks.min(oe)));
            }
            if ke >= oe {
                os = oe;
                break;
            }
            os = ke;
            j += 1;
        }
        if os < oe {
            out.push((os, oe));
        }
    }
    out
}

fn merge_intervals(intervals: &mut Vec<(u64, u64)>) {
    if intervals.len() < 2 {
        return;
    }
    intervals.sort_unstable();
    let mut write = 0usize;
    for i in 1..intervals.len() {
        let (s, e) = intervals[i];
        if s <= intervals[write].1 {
            intervals[write].1 = intervals[write].1.max(e);
        } else {
            write += 1;
            intervals[write] = (s, e);
        }
    }
    intervals.truncate(write + 1);
}

/// Update `lineage.lazy_backed_ranges` and `lineage.lazy_backed_objects` to hold
/// strictly the surviving unfaulted intervals (subtracting all resident `frozen_runs`
/// that have now been promoted into `lineage.clean_pages`).
fn update_lineage_lazy_ranges(
    lineage: &mut SnapshotLineage,
    surviving: &HashMap<u64, Vec<LazyBackedRange>>,
    frozen_runs: &[FrozenPageRun],
) {
    let mut visited_by_oid: HashMap<u64, Vec<(u64, u64)>> = HashMap::new();
    for run in frozen_runs {
        if let Some(end) = run.page_start.checked_add(u64::from(run.page_count))
            && run.page_start < end
        {
            visited_by_oid
                .entry(run.object_id)
                .or_default()
                .push((run.page_start, end));
        }
    }
    for v in visited_by_oid.values_mut() {
        merge_intervals(v);
    }

    let mut next_ranges: HashMap<u64, Vec<LazyBackedRange>> = HashMap::new();
    for (&oid, ranges) in surviving {
        let visited = visited_by_oid.get(&oid).map(Vec::as_slice).unwrap_or(&[]);
        let mut remaining = Vec::new();
        for &r in ranges {
            if visited.is_empty() {
                remaining.push(r);
                continue;
            }
            let mut cur_s = r.page_start;
            let cur_e = r.page_end;
            let start_idx = visited.partition_point(|&(_, ve)| ve <= cur_s);
            for &(vs, ve) in &visited[start_idx..] {
                if vs >= cur_e {
                    break;
                }
                if vs > cur_s {
                    let sub_e = vs.min(cur_e);
                    remaining.push(LazyBackedRange {
                        page_start: cur_s,
                        page_end: sub_e,
                        file_content: r.file_content,
                        base_file_page: r.base_file_page + (cur_s - r.page_start),
                    });
                }
                if ve >= cur_e {
                    cur_s = cur_e;
                    break;
                }
                cur_s = ve;
            }
            if cur_s < cur_e {
                remaining.push(LazyBackedRange {
                    page_start: cur_s,
                    page_end: cur_e,
                    file_content: r.file_content,
                    base_file_page: r.base_file_page + (cur_s - r.page_start),
                });
            }
        }
        if !remaining.is_empty() {
            next_ranges.insert(oid, remaining);
        }
    }

    lineage.lazy_backed_objects = next_ranges.keys().copied().collect();
    lineage.lazy_backed_ranges = next_ranges;
}

fn read_frozen_page(
    pool: &ExtentPool,
    source: &FrozenRunSource,
    rel_page: u32,
    dst: &mut [u8; PAGE_SIZE],
) -> Result<(), SnapshotError> {
    match source {
        FrozenRunSource::Extent(slice) => {
            let off = ((slice.start_page + rel_page) as u64) * PAGE_SIZE_U64;
            pool.copy_from_guest(slice.extent, off, dst).map_err(|_| {
                SnapshotError::InvalidArgument("failed reading frozen guest extent".into())
            })?;
            Ok(())
        }
        FrozenRunSource::CopiedBytes { bytes, .. } => {
            let start = (rel_page as usize) * PAGE_SIZE;
            dst.copy_from_slice(&bytes[start..start + PAGE_SIZE]);
            Ok(())
        }
        FrozenRunSource::CleanSharedAnon => Err(SnapshotError::InvalidArgument(
            "attempted to read uncopied clean shared-anon run".into(),
        )),
    }
}

/// Returns zero-folded pages of private anonymous VMAs to the host, coalesced into runs.
/// Reading a never-written page through the warden mapping commits it. Only those pages
/// are immutable until commit ends (every writer breaks CoW on the held extent), so only
/// they keep their (zero) content when punched. Clean file pages are not frozen: a
/// `pwrite` lands in place (see `FrozenPageRun::discardable`).
struct ZeroDiscard<'a> {
    pool: &'a ExtentPool,
    enabled: bool,
    run: Option<ExtentSlice>,
    discarded: u64,
}

impl<'a> ZeroDiscard<'a> {
    fn new(pool: &'a ExtentPool, options: &CaptureOptions) -> Self {
        Self {
            pool,
            enabled: options.discard_zero_pages,
            run: None,
            discarded: 0,
        }
    }

    /// Flushes the open run and returns the number of pages discarded.
    fn finish(mut self) -> u64 {
        self.flush();
        self.discarded
    }

    fn push(&mut self, discardable: bool, extent: Option<ExtentId>, page: u32) {
        let Some(extent) = extent.filter(|_| self.enabled && discardable) else {
            return;
        };
        if let Some(run) = &mut self.run
            && run.extent == extent
            && run.start_page + run.page_count == page
        {
            run.page_count += 1;
            return;
        }
        self.flush();
        self.run = Some(ExtentSlice::new(extent, page, 1));
    }

    fn flush(&mut self) {
        if let Some(run) = self.run.take()
            && self.pool.discard_zero_pages(run).is_ok()
        {
            self.discarded += u64::from(run.page_count);
        }
    }
}

impl Drop for ZeroDiscard<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

fn page_matches_backing(
    store: &dyn BlobStore,
    page_bytes: &[u8; PAGE_SIZE],
    backing: ExtentBacking,
) -> Result<bool, SnapshotError> {
    match backing {
        ExtentBacking::Zero { .. } => Ok(is_all_zero(page_bytes)),
        ExtentBacking::Blob {
            blob_id,
            blob_offset,
            len,
        } => {
            let base = store.get_range(&blob_id, blob_offset as u64, len as usize)?;
            if base.len() == PAGE_SIZE {
                Ok(base.as_slice() == page_bytes)
            } else {
                let n = base.len().min(PAGE_SIZE);
                Ok(base[..n] == page_bytes[..n] && is_all_zero(&page_bytes[n..]))
            }
        }
        ExtentBacking::Peer { .. } => Ok(false),
    }
}

#[inline]
pub(super) fn is_all_zero(bytes: &[u8]) -> bool {
    // Fast word-sized scan in 100% safe Rust.
    let (chunks, rem) = bytes.as_chunks::<8>();
    chunks.iter().all(|c| *c == [0u8; 8]) && rem.iter().all(|&b| b == 0)
}

/// Returns `true` if a `DirtyDelta` table image contains zero dirty chunk records.
pub(super) fn is_empty_table_delta(
    bytes: &[u8],
    info: &rvisor_kernel_table::TableSnapshotInfo,
) -> bool {
    let meta_len = info.metadata_len as usize;
    if bytes.len() != meta_len.saturating_add(4) {
        return false;
    }
    let chunk_record_count =
        u32::from_le_bytes(bytes[meta_len..meta_len + 4].try_into().expect("4 bytes"));
    chunk_record_count == 0
}

/// Deterministic FNV-1a digest over a table's chunk directory + free-slot state.
pub(crate) fn hash_dir_and_free(
    dir: &[rvisor_kernel_table::ChunkDirEntry],
    free_states: &[rvisor_kernel_table::ChunkFreeState],
) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
    };
    feed(&(dir.len() as u32).to_le_bytes());
    for e in dir {
        feed(&[e.state as u8]);
        feed(&e.gen_floor.to_le_bytes());
        feed(&e.live_count.to_le_bytes());
        feed(&e.retired_count.to_le_bytes());
    }
    feed(&(free_states.len() as u32).to_le_bytes());
    for fs in free_states {
        feed(&(fs.chunk_idx as u32).to_le_bytes());
        feed(&fs.live_count.to_le_bytes());
        feed(&fs.retired_count.to_le_bytes());
        feed(&fs.free_count.to_le_bytes());
        for &w in &fs.free_bitmap {
            feed(&w.to_le_bytes());
        }
    }
    if h == 0 { 1 } else { h }
}
