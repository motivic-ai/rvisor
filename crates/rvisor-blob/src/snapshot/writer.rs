//! Streaming writers for full ([`ExtentTreeWriter`]) and delta ([`ExtentDeltaWriter`]) extent trees.

use std::collections::{BTreeMap, HashMap};

use rvisor_protocol::BlobId;

use crate::DEFAULT_BLOB_CAP;
use crate::error::BlobError;
use crate::store::BlobStore;

use super::{
    EXTENT_LEAF_SPAN, EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree, ExtentWriteStats,
    apply_bucket_overrides, push_coalesced, required_height, slice_extent_source,
    validate_blob_cap, validate_page_aligned_len,
};

/// Bounded-memory streaming blob packer shared by [`ExtentTreeWriter`] and [`ExtentDeltaWriter`].
struct StreamingBlobPacker<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    cap: usize,
    buf: Vec<u8>,
    /// Coalesced `(guest_offset, buf_offset, len)` segments currently buffered in `buf`.
    pending: Vec<(u64, u32, u32)>,
    seen_blobs: HashMap<BlobId, u64>,
}

impl<'a, S: BlobStore + ?Sized> StreamingBlobPacker<'a, S> {
    fn new(store: &'a S, cap: usize) -> Self {
        Self {
            store,
            cap,
            buf: Vec::new(),
            pending: Vec::new(),
            seen_blobs: HashMap::new(),
        }
    }

    fn push_page(
        &mut self,
        guest_offset: u64,
        page: &[u8; EXTENT_PAGE_SIZE as usize],
        buckets: &mut BTreeMap<u64, Vec<ExtentRun>>,
    ) -> Result<(), BlobError> {
        if self.buf.capacity() == 0 {
            self.buf.reserve_exact(self.cap);
        }
        let buf_offset = self.buf.len() as u32;
        self.buf.extend_from_slice(page);
        let page_len = EXTENT_PAGE_SIZE as u32;
        if let Some(last) = self.pending.last_mut()
            && last.0 + u64::from(last.2) == guest_offset
            && last.1 + last.2 == buf_offset
        {
            last.2 += page_len;
        } else {
            self.pending.push((guest_offset, buf_offset, page_len));
        }
        if self.buf.len() >= self.cap {
            self.flush(buckets)?;
        }
        Ok(())
    }

    fn flush(&mut self, buckets: &mut BTreeMap<u64, Vec<ExtentRun>>) -> Result<(), BlobError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let (blob_id, _) = self.store.put_data(&self.buf)?;
        let blob_len = self.buf.len() as u64;
        self.seen_blobs
            .entry(blob_id)
            .and_modify(|m| *m = (*m).max(blob_len))
            .or_insert(blob_len);

        for (guest_offset, blob_offset, len) in self.pending.drain(..) {
            let run = ExtentRun {
                guest_offset,
                len: u64::from(len),
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                },
            };
            push_run_into_buckets(buckets, run);
        }
        self.buf.clear();
        Ok(())
    }

    fn record_stats(&self, stats: &mut ExtentWriteStats) {
        stats.data_blobs_written = self.seen_blobs.len();
        stats.data_bytes_written = self.seen_blobs.values().sum();
    }
}

fn push_run_into_buckets(buckets: &mut BTreeMap<u64, Vec<ExtentRun>>, run: ExtentRun) {
    let mut cur = run.guest_offset;
    let end = run.end();
    while cur < end {
        let bucket = cur / EXTENT_LEAF_SPAN;
        let bucket_end = bucket.saturating_add(1).saturating_mul(EXTENT_LEAF_SPAN);
        let piece_end = end.min(bucket_end);
        let delta = cur - run.guest_offset;
        let len = piece_end - cur;
        let source = slice_extent_source(run.source, delta)
            .expect("validated ExtentRun slice offset must not overflow");
        push_coalesced(
            buckets.entry(bucket).or_default(),
            ExtentRun {
                guest_offset: cur,
                len,
                source,
            },
        );
        cur = piece_end;
    }
}

#[inline]
fn is_page_all_zero(page: &[u8; EXTENT_PAGE_SIZE as usize]) -> bool {
    let (words, _) = page.as_chunks::<8>();
    words.iter().all(|w| u64::from_ne_bytes(*w) == 0)
}

/// Streaming full [`ExtentTree`] writer operating in bounded `O(blob_cap)` memory.
///
/// Callers feed non-overlapping, page-aligned ranges in strictly ascending `guest_offset` order
/// via [`Self::write_range`]. Unwritten gaps and all-zero 4 KiB pages become zero runs and store
/// no data blobs. Non-zero pages are packed contiguously into exact `blob_cap`-byte data blobs
/// (with a shorter final blob if needed), so the resulting blobs and tree root are identical for
/// the same logical content regardless of how the caller chunks or skips holes.
///
/// Any error returned by [`Self::write_range`] poisons the writer: all subsequent `write_range`
/// and `finish` calls fail closed without putting any further blobs.
pub struct ExtentTreeWriter<'a, S: BlobStore + ?Sized> {
    packer: StreamingBlobPacker<'a, S>,
    total_size: u64,
    cursor: u64,
    buckets: BTreeMap<u64, Vec<ExtentRun>>,
    zero_pages_skipped: u64,
    poisoned: bool,
}

impl<'a, S: BlobStore + ?Sized> ExtentTreeWriter<'a, S> {
    /// Start a new streaming writer for an image of `total_size` bytes (a multiple of
    /// [`EXTENT_PAGE_SIZE`]). Passing `blob_cap == 0` uses [`DEFAULT_BLOB_CAP`].
    pub fn new(store: &'a S, total_size: u64, blob_cap: usize) -> Result<Self, BlobError> {
        validate_page_aligned_len(total_size)?;
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        Ok(Self {
            packer: StreamingBlobPacker::new(store, cap),
            total_size,
            cursor: 0,
            buckets: BTreeMap::new(),
            zero_pages_skipped: 0,
            poisoned: false,
        })
    }

    /// Return the number of all-zero 4 KiB pages encountered inside supplied `write_range` slices.
    pub const fn zero_pages_skipped(&self) -> u64 {
        self.zero_pages_skipped
    }

    /// Feed a page-aligned slice covering `[guest_offset, guest_offset + data.len())`.
    ///
    /// `guest_offset` must be `>=` the end of the previous range (any skipped gap is treated as
    /// zero runs), and `guest_offset + data.len()` must not exceed `total_size`.
    ///
    /// Any error returned by this method poisons the writer.
    pub fn write_range(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentTreeWriter is poisoned after a prior write_range error".into(),
            ));
        }
        let res = self.write_range_inner(guest_offset, data);
        if res.is_err() {
            self.poisoned = true;
        }
        res
    }

    fn write_range_inner(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        validate_page_aligned_len(guest_offset)?;
        validate_page_aligned_len(data.len() as u64)?;
        let end = guest_offset
            .checked_add(data.len() as u64)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.total_size,
            })?;
        if end > self.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.total_size,
            });
        }
        if guest_offset < self.cursor {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentTreeWriter range start {guest_offset} precedes cursor {}",
                self.cursor
            )));
        }

        let (pages, _) = data.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
        let mut off = guest_offset;
        for page in pages {
            if is_page_all_zero(page) {
                self.zero_pages_skipped += 1;
            } else {
                self.packer.push_page(off, page, &mut self.buckets)?;
            }
            off += EXTENT_PAGE_SIZE;
        }
        self.cursor = end;
        Ok(())
    }

    /// Flush any buffered data blob, persist the radix tree once, and return `(tree, stats)`.
    pub fn finish(mut self) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentTreeWriter is poisoned after a prior write_range error".into(),
            ));
        }
        self.packer.flush(&mut self.buckets)?;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: self.total_size,
            ..ExtentWriteStats::default()
        };
        self.packer.record_stats(&mut stats);
        let height = required_height(self.total_size);
        let tree = ExtentTree::persist_from_buckets(
            self.packer.store,
            self.total_size,
            height,
            BTreeMap::new(),
            BTreeMap::new(),
            self.buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }
}

/// Streaming incremental delta [`ExtentTree`] writer operating in bounded `O(blob_cap)` memory.
///
/// Callers feed non-overlapping, page-aligned dirty ranges in strictly ascending `guest_offset`
/// order via [`Self::write_range`]. All-zero dirty pages become zero overrides (writing no data
/// blobs), non-zero dirty pages are packed into exact `blob_cap`-byte data blobs, and untouched
/// leaves and internal subtrees are reused directly from the base tree.
///
/// Any error returned by [`Self::write_range`] poisons the writer: all subsequent `write_range`
/// and `finish` calls fail closed without putting any further blobs.
pub struct ExtentDeltaWriter<'a, S: BlobStore + ?Sized> {
    base: &'a ExtentTree,
    packer: StreamingBlobPacker<'a, S>,
    cursor: u64,
    dirty_bytes_submitted: u64,
    zero_pages_skipped: u64,
    overrides_by_bucket: BTreeMap<u64, Vec<ExtentRun>>,
    poisoned: bool,
}

impl<'a, S: BlobStore + ?Sized> ExtentDeltaWriter<'a, S> {
    /// Start a new streaming delta writer relative to `base`. Passing `blob_cap == 0` uses
    /// [`DEFAULT_BLOB_CAP`].
    pub fn new(base: &'a ExtentTree, store: &'a S, blob_cap: usize) -> Result<Self, BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        Ok(Self {
            base,
            packer: StreamingBlobPacker::new(store, cap),
            cursor: 0,
            dirty_bytes_submitted: 0,
            zero_pages_skipped: 0,
            overrides_by_bucket: BTreeMap::new(),
            poisoned: false,
        })
    }

    /// Number of supplied all-zero 4 KiB pages written as zero overrides.
    pub const fn zero_pages_skipped(&self) -> u64 {
        self.zero_pages_skipped
    }

    /// Feed a page-aligned dirty slice covering `[guest_offset, guest_offset + data.len())`.
    ///
    /// `guest_offset` must be `>=` the end of the previous range, and `guest_offset + data.len()`
    /// must not exceed `base.total_size()`.
    ///
    /// Any error returned by this method poisons the writer.
    pub fn write_range(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentDeltaWriter is poisoned after a prior write_range error".into(),
            ));
        }
        let res = self.write_range_inner(guest_offset, data);
        if res.is_err() {
            self.poisoned = true;
        }
        res
    }

    fn write_range_inner(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        validate_page_aligned_len(guest_offset)?;
        validate_page_aligned_len(data.len() as u64)?;
        let end = guest_offset
            .checked_add(data.len() as u64)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.base.total_size,
            })?;
        if end > self.base.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.base.total_size,
            });
        }
        if guest_offset < self.cursor {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentDeltaWriter range start {guest_offset} precedes cursor {}",
                self.cursor
            )));
        }

        self.dirty_bytes_submitted += data.len() as u64;
        let (pages, _) = data.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
        let mut off = guest_offset;
        for page in pages {
            if is_page_all_zero(page) {
                self.zero_pages_skipped += 1;
                push_run_into_buckets(
                    &mut self.overrides_by_bucket,
                    ExtentRun {
                        guest_offset: off,
                        len: EXTENT_PAGE_SIZE,
                        source: ExtentSource::Zero,
                    },
                );
            } else {
                self.packer
                    .push_page(off, page, &mut self.overrides_by_bucket)?;
            }
            off += EXTENT_PAGE_SIZE;
        }
        self.cursor = end;
        Ok(())
    }

    /// Flush any buffered data blob, apply overrides to modified leaves, persist modified subtrees
    /// once, and return `(tree, stats)`.
    pub fn finish(mut self) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentDeltaWriter is poisoned after a prior write_range error".into(),
            ));
        }
        self.packer.flush(&mut self.overrides_by_bucket)?;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: self.dirty_bytes_submitted,
            ..ExtentWriteStats::default()
        };
        self.packer.record_stats(&mut stats);

        if self.overrides_by_bucket.is_empty() {
            stats.subtrees_reused = self.base.leaves.len();
            return Ok((self.base.clone(), stats));
        }

        let mut updated_buckets: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for (bucket, ov_runs) in self.overrides_by_bucket {
            let existing = self
                .base
                .leaves
                .get(&bucket)
                .map(|(_, r)| r.as_slice())
                .unwrap_or(&[]);
            let merged = apply_bucket_overrides(existing, &ov_runs);
            if merged != existing {
                updated_buckets.insert(bucket, merged);
            }
        }

        if updated_buckets.is_empty() {
            stats.subtrees_reused = self.base.leaves.len();
            return Ok((self.base.clone(), stats));
        }

        stats.subtrees_reused = self
            .base
            .leaves
            .keys()
            .filter(|b| !updated_buckets.contains_key(b))
            .count();

        let tree = ExtentTree::persist_from_buckets(
            self.packer.store,
            self.base.total_size,
            self.base.height,
            self.base.leaves.clone(),
            self.base.internals.clone(),
            updated_buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }
}
