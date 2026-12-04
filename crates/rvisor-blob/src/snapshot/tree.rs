//! Copy-on-write 64-way radix [`ExtentTree`] for delta-written, full-read snapshots.

use std::collections::{BTreeMap, HashMap};

use rvisor_protocol::{BlobId, JobId, PlacementEpoch, WorkerId};

use crate::DEFAULT_BLOB_CAP;
use crate::error::BlobError;
use crate::split::{ExtentPacker, split_fixed};
use crate::store::BlobStore;

use super::{
    EXTENT_INTERNAL_FANOUT, EXTENT_LEAF_SPAN, EXTENT_MAX_HEIGHT, EXTENT_PAGE_SIZE,
    ExtentDeltaWriter, ExtentRun, ExtentSource, ExtentTreeNode, ExtentTreeWriter, ExtentWriteStats,
    apply_bucket_overrides, fetch_bucket_cold, is_all_zero, load_node_recursive, push_coalesced,
    required_height, slice_extent_source, split_runs_into_buckets, split_runs_to_leaf_boundaries,
    validate_blob_cap, validate_page_aligned_len,
};

/// Persistent, copy-on-write 64-way radix extent tree mapping a sparse guest address space
/// to immutable blob ranges, zeros, or same-host peer ranges.
///
/// Each bucket covers [`EXTENT_LEAF_SPAN`] (`512 KiB`). Delta writes rewrite ONLY modified
/// buckets and their ancestor path to the new root; reads resolve directly from `root_blob`
/// without ever walking parent snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentTree {
    pub(super) root_blob: BlobId,
    pub(super) height: u8,
    pub(super) total_size: u64,
    /// Per-bucket cached `(leaf_blob_id, runs)` for O(log N) in-memory delta construction and
    /// instant resolution without re-parsing unchanged leaves.
    pub(super) leaves: BTreeMap<u64, (BlobId, Vec<ExtentRun>)>,
    /// Internal node cache `(level, base_bucket) -> node_blob_id` for O(log N) structural sharing.
    pub(super) internals: BTreeMap<(u8, u64), BlobId>,
}

impl ExtentTree {
    /// Return the content-addressed root [`IndexKind::ExtentTreeNode`] [`BlobId`].
    pub const fn root_blob(&self) -> BlobId {
        self.root_blob
    }

    /// Return the tree height (`0` = single leaf root, `1` = 1 internal level over leaves, etc.).
    pub const fn height(&self) -> u8 {
        self.height
    }

    /// Return the total logical address-space byte length represented by this tree.
    pub const fn total_size(&self) -> u64 {
        self.total_size
    }

    /// Return the number of non-empty 512 KiB leaf buckets currently populated.
    pub fn leaf_count(&self) -> usize {
        self.leaves.len()
    }

    /// Iterate over all non-zero [`ExtentRun`]s across the entire tree in ascending `guest_offset`
    /// order.
    pub fn all_runs(&self) -> Vec<ExtentRun> {
        let mut out = Vec::new();
        for (_, runs) in self.leaves.values() {
            for run in runs {
                if let Some(last) = out.last_mut()
                    && ExtentRun::can_coalesce_with(last, run)
                {
                    last.len += run.len;
                    continue;
                }
                out.push(*run);
            }
        }
        out
    }

    /// Write a brand-new full [`ExtentTree`] from dense `data` (length must be a multiple of
    /// [`EXTENT_PAGE_SIZE`]), cutting blobs at fixed `blob_cap` offsets via [`split_fixed`].
    ///
    /// If `preferred_hot_ranges` is non-empty (e.g. from a [`BlobProfile`] ordered by first touch),
    /// non-zero hot ranges are packed contiguously at the front of the full snapshot's blobs first
    /// so sequential cold restore reads them in minimal contiguous requests, and remaining cold
    /// pages follow at fixed `blob_cap` cuts.
    pub fn write_full<S: BlobStore + ?Sized>(
        store: &S,
        data: &[u8],
        blob_cap: usize,
        preferred_hot_ranges: &[(u64, u64)],
    ) -> Result<(Self, ExtentWriteStats), BlobError> {
        validate_page_aligned_len(data.len() as u64)?;
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;

        let total_size = data.len() as u64;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: total_size,
            ..ExtentWriteStats::default()
        };

        let mut raw_runs: Vec<ExtentRun> = Vec::new();
        let mut written_mask = vec![false; (total_size / EXTENT_PAGE_SIZE) as usize];
        let mut seen_blobs = HashMap::<BlobId, u64>::new();

        // 1. If a hot-set layout order is provided, pack non-zero hot runs contiguously first.
        if !preferred_hot_ranges.is_empty() {
            let mut hot_segments: Vec<(u64, u64)> = Vec::new();
            for &(off, len) in preferred_hot_ranges {
                if len == 0 || off >= total_size {
                    continue;
                }
                let start = (off / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
                let end = off
                    .saturating_add(len)
                    .div_ceil(EXTENT_PAGE_SIZE)
                    .saturating_mul(EXTENT_PAGE_SIZE)
                    .min(total_size);
                let mut cur = start;
                while cur < end {
                    let page_idx = (cur / EXTENT_PAGE_SIZE) as usize;
                    if !written_mask[page_idx]
                        && !is_all_zero(&data[cur as usize..(cur + EXTENT_PAGE_SIZE) as usize])
                    {
                        written_mask[page_idx] = true;
                        if let Some(last) = hot_segments.last_mut()
                            && last.0 + last.1 == cur
                        {
                            last.1 += EXTENT_PAGE_SIZE;
                        } else {
                            hot_segments.push((cur, EXTENT_PAGE_SIZE));
                        }
                    }
                    cur += EXTENT_PAGE_SIZE;
                }
            }

            if !hot_segments.is_empty() {
                let mut packer = ExtentPacker::new(store, cap)?;
                for &(off, len) in &hot_segments {
                    packer.push(&data[off as usize..(off + len) as usize])?;
                }
                let packed_runs = packer.finish()?;
                for ((off, _len), slices) in hot_segments.into_iter().zip(packed_runs) {
                    let mut cur = off;
                    for s in slices {
                        let blob_end = u64::from(s.offset) + u64::from(s.len);
                        seen_blobs
                            .entry(s.blob_id)
                            .and_modify(|m| *m = (*m).max(blob_end))
                            .or_insert(blob_end);
                        raw_runs.push(ExtentRun {
                            guest_offset: cur,
                            len: u64::from(s.len),
                            source: ExtentSource::Blob {
                                blob_id: s.blob_id,
                                blob_offset: s.offset,
                            },
                        });
                        cur += u64::from(s.len);
                    }
                }
            }
        }

        // 2. Write remaining non-zero ranges cut cleanly at fixed `cap` boundaries.
        let mut cursor = 0u64;
        while cursor < total_size {
            let chunk_end = (cursor + cap as u64).min(total_size);
            let mut seg_start: Option<u64> = None;
            let mut pos = cursor;
            while pos < chunk_end {
                let page_idx = (pos / EXTENT_PAGE_SIZE) as usize;
                let need_write = !written_mask[page_idx]
                    && !is_all_zero(&data[pos as usize..(pos + EXTENT_PAGE_SIZE) as usize]);
                if need_write {
                    written_mask[page_idx] = true;
                    if seg_start.is_none() {
                        seg_start = Some(pos);
                    }
                } else if let Some(s) = seg_start.take() {
                    let slices = split_fixed(store, &data[s as usize..pos as usize], cap)?;
                    let mut cur = s;
                    for sl in slices {
                        let blob_end = u64::from(sl.offset) + u64::from(sl.len);
                        seen_blobs
                            .entry(sl.blob_id)
                            .and_modify(|m| *m = (*m).max(blob_end))
                            .or_insert(blob_end);
                        raw_runs.push(ExtentRun {
                            guest_offset: cur,
                            len: u64::from(sl.len),
                            source: ExtentSource::Blob {
                                blob_id: sl.blob_id,
                                blob_offset: sl.offset,
                            },
                        });
                        cur += u64::from(sl.len);
                    }
                }
                pos += EXTENT_PAGE_SIZE;
            }
            if let Some(s) = seg_start.take() {
                let slices = split_fixed(store, &data[s as usize..chunk_end as usize], cap)?;
                let mut cur = s;
                for sl in slices {
                    let blob_end = u64::from(sl.offset) + u64::from(sl.len);
                    seen_blobs
                        .entry(sl.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    raw_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(sl.len),
                        source: ExtentSource::Blob {
                            blob_id: sl.blob_id,
                            blob_offset: sl.offset,
                        },
                    });
                    cur += u64::from(sl.len);
                }
            }
            cursor = chunk_end;
        }
        stats.data_blobs_written = seen_blobs.len();
        stats.data_bytes_written = seen_blobs.values().sum();

        raw_runs.sort_by_key(|r| r.guest_offset);
        let bucketed = split_runs_into_buckets(&raw_runs);
        let height = required_height(total_size);
        let tree = Self::persist_from_buckets(
            store,
            total_size,
            height,
            BTreeMap::new(),
            BTreeMap::new(),
            bucketed,
            &mut stats,
        )?;
        Ok((tree, stats))
    }

    /// Write an incremental delta [`ExtentTree`] on top of `self`.
    ///
    /// - `dirty_writes`: `(guest_offset, bytes)` pairs (each page-aligned, `len % 4096 == 0`).
    /// - `base_image`: optional full base byte slice (or `None` to disable content comparison);
    ///   when supplied, pages whose content is identical to `base_image` are suppressed as false
    ///   dirt and recorded in [`ExtentWriteStats::false_dirt_skipped_bytes`].
    /// - Only truly modified runs are packed into new blobs in `delta_store` via [`ExtentPacker`],
    ///   and ONLY modified leaf buckets and their ancestor path to the root are written.
    pub fn write_delta<S: BlobStore + ?Sized>(
        &self,
        delta_store: &S,
        dirty_writes: &[(u64, &[u8])],
        base_bytes: Option<&[u8]>,
        blob_cap: usize,
    ) -> Result<(Self, ExtentWriteStats), BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        if let Some(base) = base_bytes
            && base.len() as u64 != self.total_size
        {
            return Err(BlobError::InvalidFormat(format!(
                "write_delta base_bytes length {} != tree total_size {}",
                base.len(),
                self.total_size
            )));
        }

        let mut stats = ExtentWriteStats::default();
        // Deduplicate & sort dirty pages by guest_offset (last write wins if overlapping).
        let mut page_writes: BTreeMap<u64, &[u8]> = BTreeMap::new();
        for &(offset, bytes) in dirty_writes {
            validate_page_aligned_len(offset)?;
            validate_page_aligned_len(bytes.len() as u64)?;
            let end = offset
                .checked_add(bytes.len() as u64)
                .ok_or(BlobError::OutOfBounds {
                    offset,
                    len: bytes.len() as u64,
                    total: self.total_size,
                })?;
            if end > self.total_size {
                return Err(BlobError::OutOfBounds {
                    offset,
                    len: bytes.len() as u64,
                    total: self.total_size,
                });
            }
            stats.dirty_bytes_submitted += bytes.len() as u64;
            let mut off = offset;
            let (chunks, _) = bytes.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
            for chunk in chunks {
                page_writes.insert(off, chunk.as_slice());
                off += EXTENT_PAGE_SIZE;
            }
        }

        // Filter out false-dirt pages (identical bytes to base) and group contiguous non-zero
        // writes into packed runs vs zeroed-out runs.
        let mut non_zero_runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut zero_pages: Vec<u64> = Vec::new();

        for (off, page) in page_writes {
            if let Some(base) = base_bytes {
                let start = off as usize;
                let base_slice = &base[start..start + EXTENT_PAGE_SIZE as usize];
                if base_slice == page {
                    stats.false_dirt_pages += 1;
                    stats.false_dirt_skipped_bytes += EXTENT_PAGE_SIZE;
                    continue;
                }
            }
            if is_all_zero(page) {
                zero_pages.push(off);
            } else if let Some(last) = non_zero_runs.last_mut()
                && last.0 + last.1.len() as u64 == off
                && last.1.len() + EXTENT_PAGE_SIZE as usize <= cap
            {
                last.1.extend_from_slice(page);
            } else {
                non_zero_runs.push((off, page.to_vec()));
            }
        }

        // Pack all truly changed non-zero runs into cap-sized data blobs in `delta_store`.
        let mut new_runs: Vec<ExtentRun> = Vec::new();
        if !non_zero_runs.is_empty() {
            let mut packer = ExtentPacker::new(delta_store, cap)?;
            for (_, data) in &non_zero_runs {
                packer.push(data)?;
            }
            let packed = packer.finish()?;
            let mut blob_sizes: HashMap<BlobId, u64> = HashMap::new();
            for ((off, _), slices) in non_zero_runs.into_iter().zip(packed) {
                let mut cur = off;
                for s in slices {
                    let blob_end = u64::from(s.offset) + u64::from(s.len);
                    blob_sizes
                        .entry(s.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    new_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(s.len),
                        source: ExtentSource::Blob {
                            blob_id: s.blob_id,
                            blob_offset: s.offset,
                        },
                    });
                    cur += u64::from(s.len);
                }
            }
            stats.data_blobs_written = blob_sizes.len();
            stats.data_bytes_written = blob_sizes.values().sum();
        }
        for off in zero_pages {
            new_runs.push(ExtentRun {
                guest_offset: off,
                len: EXTENT_PAGE_SIZE,
                source: ExtentSource::Zero,
            });
        }

        // Fast path: 100% false dirt -> zero bytes written, reuse exact root!
        if new_runs.is_empty() {
            stats.subtrees_reused = self.leaves.len();
            return Ok((self.clone(), stats));
        }

        // Apply overrides ONLY to affected 512 KiB buckets.
        let mut overrides_by_bucket: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for run in split_runs_to_leaf_boundaries(&new_runs) {
            let bucket = run.guest_offset / EXTENT_LEAF_SPAN;
            overrides_by_bucket.entry(bucket).or_default().push(run);
        }

        let mut updated_buckets: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for (bucket, ov_runs) in overrides_by_bucket {
            let existing = self
                .leaves
                .get(&bucket)
                .map(|(_, r)| r.as_slice())
                .unwrap_or(&[]);
            let merged = apply_bucket_overrides(existing, &ov_runs);
            if merged != existing {
                updated_buckets.insert(bucket, merged);
            }
        }

        // If every override (e.g. zeroing already-zero pages) produced an identical leaf, reuse root!
        if updated_buckets.is_empty() {
            stats.subtrees_reused = self.leaves.len();
            return Ok((self.clone(), stats));
        }

        stats.subtrees_reused = self
            .leaves
            .keys()
            .filter(|b| !updated_buckets.contains_key(b))
            .count();

        let tree = Self::persist_from_buckets(
            delta_store,
            self.total_size,
            self.height,
            self.leaves.clone(),
            self.internals.clone(),
            updated_buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }

    /// Construct same-host instant fork [`ExtentRun`]s pointing directly at `parent`'s frozen
    /// extents via [`ExtentSource::Peer`] (zero bytes hashed or uploaded!).
    pub fn fork_peer_local(
        total_size: u64,
        worker_id: WorkerId,
        parent_job_id: JobId,
        placement_epoch: PlacementEpoch,
    ) -> Result<Vec<ExtentRun>, BlobError> {
        validate_page_aligned_len(total_size)?;
        if total_size == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![ExtentRun {
            guest_offset: 0,
            len: total_size,
            source: ExtentSource::Peer {
                worker_id,
                job_id: parent_job_id,
                placement_epoch,
                src_offset: 0,
            },
        }])
    }

    /// Load a complete [`ExtentTree`] directly from its root [`BlobId`] (never walks any parent).
    pub fn load<S: BlobStore + ?Sized>(
        store: &S,
        root_blob: BlobId,
        total_size: u64,
    ) -> Result<Self, BlobError> {
        validate_page_aligned_len(total_size)?;
        let min_height = required_height(total_size);
        let mut leaves = BTreeMap::new();
        let mut internals = BTreeMap::new();
        let root_node = ExtentTreeNode::from_envelope(&store.get_index(&root_blob)?)?;
        let height = match &root_node {
            ExtentTreeNode::Leaf { bucket_index, .. } => {
                if *bucket_index != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTree leaf root must have bucket_index 0, got {bucket_index}"
                    )));
                }
                0
            }
            ExtentTreeNode::Internal {
                level, base_bucket, ..
            } => {
                if *base_bucket != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTree internal root must have base_bucket 0, got {base_bucket}"
                    )));
                }
                *level
            }
        };
        if height < min_height || height > EXTENT_MAX_HEIGHT {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentTree root height {height} invalid for total_size {total_size} (need {min_height}..={EXTENT_MAX_HEIGHT})"
            )));
        }
        load_node_recursive(
            store,
            root_blob,
            root_node,
            height,
            0,
            total_size,
            &mut leaves,
            &mut internals,
        )?;
        Ok(Self {
            root_blob,
            height,
            total_size,
            leaves,
            internals,
        })
    }

    /// Resolve a logical byte range `[guest_offset, guest_offset + len)` directly through this
    /// snapshot's own [`ExtentTree`] without touching any parent snapshot.
    ///
    /// Returns ordered [`ExtentRun`] slices covering the exact requested range (including
    /// [`ExtentSource::Zero`] runs for holes).
    pub fn resolve_range(&self, guest_offset: u64, len: u64) -> Result<Vec<ExtentRun>, BlobError> {
        let end = guest_offset
            .checked_add(len)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: self.total_size,
            })?;
        if end > self.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: self.total_size,
            });
        }
        if len == 0 {
            return Ok(Vec::new());
        }

        let first_bucket = guest_offset / EXTENT_LEAF_SPAN;
        let last_bucket = (end - 1) / EXTENT_LEAF_SPAN;
        let mut out: Vec<ExtentRun> = Vec::new();
        let mut cur = guest_offset;

        for bucket in first_bucket..=last_bucket {
            let bucket_end = bucket
                .saturating_add(1)
                .saturating_mul(EXTENT_LEAF_SPAN)
                .min(end);
            if let Some((_, runs)) = self.leaves.get(&bucket) {
                for run in runs {
                    if run.end() <= cur {
                        continue;
                    }
                    if run.guest_offset >= bucket_end {
                        break;
                    }
                    if run.guest_offset > cur {
                        push_coalesced(
                            &mut out,
                            ExtentRun {
                                guest_offset: cur,
                                len: run.guest_offset - cur,
                                source: ExtentSource::Zero,
                            },
                        );
                        cur = run.guest_offset;
                    }
                    let ov_end = run.end().min(bucket_end);
                    let delta = cur - run.guest_offset;
                    let slice_len = ov_end - cur;
                    let sliced_src = slice_extent_source(run.source, delta)?;
                    push_coalesced(
                        &mut out,
                        ExtentRun {
                            guest_offset: cur,
                            len: slice_len,
                            source: sliced_src,
                        },
                    );
                    cur = ov_end;
                }
            }
            if cur < bucket_end {
                push_coalesced(
                    &mut out,
                    ExtentRun {
                        guest_offset: cur,
                        len: bucket_end - cur,
                        source: ExtentSource::Zero,
                    },
                );
                cur = bucket_end;
            }
        }

        Ok(out)
    }

    /// Read exact bytes for `[guest_offset, guest_offset + len)` from `store` (zero-filling holes).
    ///
    /// Returns [`BlobError::InvalidFormat`] if the range contains [`ExtentSource::Peer`] runs that
    /// cannot be satisfied from a plain [`BlobStore`].
    pub fn read_bytes<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        guest_offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let runs = self.resolve_range(guest_offset, len as u64)?;
        let mut out = vec![0u8; len];
        for run in runs {
            match run.source {
                ExtentSource::Zero => {}
                ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } => {
                    let data =
                        store.get_range(&blob_id, u64::from(blob_offset), run.len as usize)?;
                    let dst = (run.guest_offset - guest_offset) as usize;
                    out[dst..dst + run.len as usize].copy_from_slice(&data);
                }
                ExtentSource::Peer {
                    worker_id,
                    job_id,
                    placement_epoch,
                    ..
                } => {
                    return Err(BlobError::InvalidFormat(format!(
                        "cannot read_bytes across ExtentSource::Peer run (worker={worker_id}, job={job_id:?}, epoch={}) without peer transport",
                        placement_epoch.0
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Resolve a logical range directly from `store` starting from `root_blob` (cold index path,
    /// without pre-loading the full tree into memory). Returns `(runs, index_nodes_read)`.
    pub fn resolve_range_cold<S: BlobStore + ?Sized>(
        store: &S,
        root_blob: BlobId,
        guest_offset: u64,
        len: u64,
        total_size: u64,
    ) -> Result<(Vec<ExtentRun>, usize), BlobError> {
        let end = guest_offset
            .checked_add(len)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: total_size,
            })?;
        if end > total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: total_size,
            });
        }
        if len == 0 {
            return Ok((Vec::new(), 0));
        }

        let mut node_cache: HashMap<BlobId, ExtentTreeNode> = HashMap::new();
        let mut reads = 0usize;
        let first_bucket = guest_offset / EXTENT_LEAF_SPAN;
        let last_bucket = (end - 1) / EXTENT_LEAF_SPAN;
        let mut out = Vec::new();
        let mut cur = guest_offset;

        for bucket in first_bucket..=last_bucket {
            let bucket_end = bucket
                .saturating_add(1)
                .saturating_mul(EXTENT_LEAF_SPAN)
                .min(end);
            let leaf_runs =
                fetch_bucket_cold(store, root_blob, bucket, &mut node_cache, &mut reads)?;
            if let Some(runs) = leaf_runs {
                for run in runs {
                    if run.end() <= cur {
                        continue;
                    }
                    if run.guest_offset >= bucket_end {
                        break;
                    }
                    if run.guest_offset > cur {
                        push_coalesced(
                            &mut out,
                            ExtentRun {
                                guest_offset: cur,
                                len: run.guest_offset - cur,
                                source: ExtentSource::Zero,
                            },
                        );
                        cur = run.guest_offset;
                    }
                    let ov_end = run.end().min(bucket_end);
                    let delta = cur - run.guest_offset;
                    let slice_len = ov_end - cur;
                    let sliced_src = slice_extent_source(run.source, delta)?;
                    push_coalesced(
                        &mut out,
                        ExtentRun {
                            guest_offset: cur,
                            len: slice_len,
                            source: sliced_src,
                        },
                    );
                    cur = ov_end;
                }
            }
            if cur < bucket_end {
                push_coalesced(
                    &mut out,
                    ExtentRun {
                        guest_offset: cur,
                        len: bucket_end - cur,
                        source: ExtentSource::Zero,
                    },
                );
                cur = bucket_end;
            }
        }

        Ok((out, reads))
    }

    pub(super) fn persist_from_buckets<S: BlobStore + ?Sized>(
        store: &S,
        total_size: u64,
        height: u8,
        mut leaves: BTreeMap<u64, (BlobId, Vec<ExtentRun>)>,
        mut internals: BTreeMap<(u8, u64), BlobId>,
        changed_buckets: BTreeMap<u64, Vec<ExtentRun>>,
        stats: &mut ExtentWriteStats,
    ) -> Result<Self, BlobError> {
        let mut dirty_parents: BTreeMap<u64, ()> = BTreeMap::new();

        for (bucket, runs) in changed_buckets {
            if runs.is_empty() {
                leaves.remove(&bucket);
            } else {
                let node = ExtentTreeNode::Leaf {
                    bucket_index: bucket,
                    runs: runs.clone(),
                };
                let env = node.to_envelope()?;
                let raw = env.encode()?;
                let (id, _) = store.put_index(&env)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += raw.len() as u64;
                leaves.insert(bucket, (id, runs));
            }
            dirty_parents.insert(bucket / EXTENT_INTERNAL_FANOUT as u64, ());
        }

        if height == 0 {
            let root_blob = if let Some((id, _)) = leaves.get(&0) {
                *id
            } else {
                let empty_leaf = ExtentTreeNode::Leaf {
                    bucket_index: 0,
                    runs: Vec::new(),
                };
                let env = empty_leaf.to_envelope()?;
                let raw = env.encode()?;
                let (id, _) = store.put_index(&env)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += raw.len() as u64;
                id
            };
            return Ok(Self {
                root_blob,
                height: 0,
                total_size,
                leaves,
                internals,
            });
        }

        // Propagate dirty internal nodes bottom-up from level 1 to `height`.
        let fanout = EXTENT_INTERNAL_FANOUT as u64;
        let mut cur_dirty = dirty_parents;
        if cur_dirty.is_empty() && !internals.contains_key(&(height, 0)) {
            cur_dirty.insert(0, ());
        }

        for level in 1..=height {
            let mut next_dirty: BTreeMap<u64, ()> = BTreeMap::new();
            let span_buckets = fanout.pow(u32::from(level));
            let child_span_buckets = fanout.pow(u32::from(level - 1));

            for parent_idx in cur_dirty.keys().copied() {
                let base_bucket = parent_idx * span_buckets;
                let mut children: Vec<(u8, BlobId)> = Vec::new();
                for slot in 0..EXTENT_INTERNAL_FANOUT {
                    let child_base = base_bucket + (slot as u64) * child_span_buckets;
                    let child_id = if level == 1 {
                        leaves.get(&child_base).map(|(id, _)| *id)
                    } else {
                        internals.get(&(level - 1, child_base)).copied()
                    };
                    if let Some(cid) = child_id {
                        children.push((slot as u8, cid));
                    }
                }

                if children.is_empty() && level < height {
                    internals.remove(&(level, base_bucket));
                } else {
                    let node = ExtentTreeNode::Internal {
                        level,
                        base_bucket,
                        children,
                    };
                    let env = node.to_envelope()?;
                    let raw = env.encode()?;
                    let (id, _) = store.put_index(&env)?;
                    stats.index_nodes_written += 1;
                    stats.index_bytes_written += raw.len() as u64;
                    internals.insert((level, base_bucket), id);
                }

                if level < height {
                    next_dirty.insert(parent_idx / fanout, ());
                }
            }
            cur_dirty = next_dirty;
        }

        let root_blob = *internals.get(&(height, 0)).ok_or_else(|| {
            BlobError::InvalidFormat("missing root internal node after persist".into())
        })?;

        Ok(Self {
            root_blob,
            height,
            total_size,
            leaves,
            internals,
        })
    }

    /// Create a streaming [`ExtentTreeWriter`] that builds a full [`ExtentTree`] of `total_size`
    /// bytes in bounded `O(blob_cap)` memory without holding the whole image in RAM.
    pub fn writer<S: BlobStore + ?Sized>(
        store: &S,
        total_size: u64,
        blob_cap: usize,
    ) -> Result<ExtentTreeWriter<'_, S>, BlobError> {
        ExtentTreeWriter::new(store, total_size, blob_cap)
    }

    /// Create a streaming [`ExtentDeltaWriter`] that builds an incremental delta [`ExtentTree`]
    /// over `self` in bounded `O(blob_cap)` memory, sharing every untouched leaf and internal
    /// subtree directly with `self`.
    pub fn delta_writer<'a, S: BlobStore + ?Sized>(
        &'a self,
        store: &'a S,
        blob_cap: usize,
    ) -> Result<ExtentDeltaWriter<'a, S>, BlobError> {
        ExtentDeltaWriter::new(self, store, blob_cap)
    }
}
