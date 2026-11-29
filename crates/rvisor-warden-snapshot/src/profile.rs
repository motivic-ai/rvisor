#![forbid(unsafe_code)]

//! Logical working-set [`BlobProfile`] (`IndexKind::WorkingSetList`).
//!
//! Unlike raw physical blob ranges, a [`BlobProfile`] records first-touch
//! ordered **logical** `(object_id, page_start, page_count)` ranges and is
//! resolved through any snapshot's [`ExtentTreeReader`] on restore or full
//! repack:
//! - Survives full snapshot repacks and child snapshots without invalidation.
//! - Preserves exact first-touch order so a loader can preload as much of the
//!   hot front as its byte budget allows.
//! - Guides `Full` snapshot layout so hot ranges are packed contiguously at the
//!   front of fresh data blobs.
//! - Stored beside a manifest as an [`IndexEnvelope`] of kind
//!   [`IndexKind::WorkingSetList`] with zero pinned data-blob references so
//!   garbage collection never holds old blobs alive through a hint.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use rvisor_blob::{BlobId, BlobMeta, BlobStore, IndexEnvelope, IndexKind};
use rvisor_kernel_frames::PAGE_SIZE;

use crate::error::SnapshotError;
use crate::extent_tree::{ExtentBacking, ExtentTreeReader};

/// Binary magic header distinguishing multi-object warden [`BlobProfile`] payloads inside
/// [`IndexKind::WorkingSetList`] envelopes (`"RVWP"`), distinct from
/// `rvisor_worker_pager::BLOB_PROFILE_MAGIC` (`"RVBP"`).
pub const BLOB_PROFILE_MAGIC: [u8; 4] = *b"RVWP";

/// Current wire version for [`BlobProfile`] payloads.
pub const BLOB_PROFILE_VERSION: u16 = 1;

const PROFILE_HEADER_MIN_LEN: usize = 16;
const PROFILE_ENTRY_LEN: usize = 20;
const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Single logical page range recorded in first-touch order.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LogicalPageRange {
    pub object_id: u64,
    pub page_start: u64,
    pub page_count: u32,
}

impl LogicalPageRange {
    #[inline]
    pub const fn new(object_id: u64, page_start: u64, page_count: u32) -> Self {
        Self {
            object_id,
            page_start,
            page_count,
        }
    }

    #[inline]
    pub const fn end_page(self) -> Option<u64> {
        self.page_start.checked_add(self.page_count as u64)
    }

    #[inline]
    pub const fn byte_len(self) -> u64 {
        (self.page_count as u64) * PAGE_SIZE_U64
    }
}

/// Physical blob range resolved from a [`BlobProfile`] through a snapshot's
/// [`ExtentTreeReader`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ResolvedProfileRange {
    pub object_id: u64,
    pub page_start: u64,
    pub page_count: u32,
    pub blob_id: BlobId,
    pub blob_offset: u32,
    pub len: u32,
}

/// Coalesced physical blob read batch for efficient warm preloading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoalescedBlobRead {
    pub blob_id: BlobId,
    pub blob_offset: u32,
    pub len: u32,
    /// Logical entries covered by `[blob_offset, blob_offset + len)`.
    pub segments: Vec<ResolvedProfileRange>,
}

/// First-touch ordered logical working-set hint persisted as
/// [`IndexKind::WorkingSetList`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BlobProfile {
    /// Workload / function / tenant-scoped profile key (never shared across tenants).
    pub profile_key: String,
    /// Ordered logical ranges in first-touch order.
    pub entries: Vec<LogicalPageRange>,
}

impl BlobProfile {
    /// Construct a new [`BlobProfile`].
    pub fn new(profile_key: impl Into<String>, entries: Vec<LogicalPageRange>) -> Self {
        Self {
            profile_key: profile_key.into(),
            entries,
        }
    }

    /// Total logical bytes named by this profile.
    pub fn total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.byte_len()))
    }

    /// Resolve logical ranges through `tree` in exact first-touch order up to
    /// `budget_bytes` (pass `usize::MAX` for unlimited), skipping sparse zero
    /// holes and unmapped pages.
    pub fn resolve(
        &self,
        tree: &ExtentTreeReader,
        budget_bytes: usize,
    ) -> Result<Vec<ResolvedProfileRange>, SnapshotError> {
        let mut out = Vec::new();
        let mut remaining = budget_bytes;
        let mut seen_pages: HashSet<(u64, u64)> = HashSet::new();

        for &range in &self.entries {
            if remaining == 0 {
                break;
            }
            if range.page_count == 0 {
                continue;
            }
            let extents = tree.lookup_range(range.object_id, range.page_start, range.page_count)?;
            for ext in extents {
                if remaining == 0 {
                    break;
                }
                let ExtentBacking::Blob {
                    blob_id,
                    blob_offset,
                    len,
                } = ext.backing
                else {
                    continue;
                };

                // Deduplicate individual pages while keeping contiguous sub-runs intact.
                let mut run_start: Option<u32> = None;
                for rel in 0..ext.page_count {
                    let abs_page = ext.page_start + (rel as u64);
                    let fresh = seen_pages.insert((ext.object_id, abs_page));
                    if fresh {
                        if run_start.is_none() {
                            run_start = Some(rel);
                        }
                    } else if let Some(rs) = run_start.take() {
                        emit_subrun(
                            ext.object_id,
                            ext.page_start,
                            blob_id,
                            blob_offset,
                            len,
                            rs,
                            rel - rs,
                            &mut remaining,
                            &mut out,
                        );
                        if remaining == 0 {
                            break;
                        }
                    }
                }
                if remaining > 0
                    && let Some(rs) = run_start
                {
                    emit_subrun(
                        ext.object_id,
                        ext.page_start,
                        blob_id,
                        blob_offset,
                        len,
                        rs,
                        ext.page_count - rs,
                        &mut remaining,
                        &mut out,
                    );
                }
            }
        }

        Ok(out)
    }

    /// Group and coalesce resolved ranges by `BlobId` (merging adjacent or
    /// close ranges separated by at most `max_gap_bytes`, up to `max_read_bytes`)
    /// so warm preload issues minimal ranged reads against `BlobStore`.
    pub fn coalesce_reads(
        resolved: &[ResolvedProfileRange],
        max_gap_bytes: u32,
        max_read_bytes: u32,
    ) -> Vec<CoalescedBlobRead> {
        if resolved.is_empty() {
            return Vec::new();
        }
        // Group by BlobId preserving first-appearance blob order, then sort offsets within each blob.
        let mut blob_order: Vec<BlobId> = Vec::new();
        let mut per_blob: HashMap<BlobId, Vec<ResolvedProfileRange>> = HashMap::new();
        for &r in resolved {
            per_blob
                .entry(r.blob_id)
                .or_insert_with(|| {
                    blob_order.push(r.blob_id);
                    Vec::new()
                })
                .push(r);
        }

        let mut batches = Vec::new();
        for blob_id in blob_order {
            let mut segs = per_blob.remove(&blob_id).unwrap();
            segs.sort_by_key(|s| (s.blob_offset, s.len));

            let mut cur: Option<CoalescedBlobRead> = None;
            for seg in segs {
                let seg_end = seg.blob_offset.saturating_add(seg.len);
                if let Some(ref mut batch) = cur {
                    let batch_end = batch.blob_offset.saturating_add(batch.len);
                    let new_end = batch_end.max(seg_end);
                    let gap = seg.blob_offset.saturating_sub(batch_end);
                    let merged_len = new_end.saturating_sub(batch.blob_offset);
                    if gap <= max_gap_bytes && merged_len <= max_read_bytes {
                        batch.len = merged_len;
                        batch.segments.push(seg);
                        continue;
                    }
                }
                if let Some(finished) = cur.take() {
                    batches.push(finished);
                }
                cur = Some(CoalescedBlobRead {
                    blob_id,
                    blob_offset: seg.blob_offset,
                    len: seg.len,
                    segments: vec![seg],
                });
            }
            if let Some(finished) = cur {
                batches.push(finished);
            }
        }

        batches
    }

    /// Encode this [`BlobProfile`] into an [`IndexEnvelope`] of kind
    /// [`IndexKind::WorkingSetList`] with zero pinned data-blob references.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, SnapshotError> {
        let key_bytes = self.profile_key.as_bytes();
        let key_len = u32::try_from(key_bytes.len())
            .map_err(|_| SnapshotError::InvalidProfile("profile_key exceeds u32 bytes".into()))?;
        let entry_count = u32::try_from(self.entries.len())
            .map_err(|_| SnapshotError::InvalidProfile("profile entry count exceeds u32".into()))?;

        let cap = PROFILE_HEADER_MIN_LEN
            .saturating_add(key_bytes.len())
            .saturating_add(self.entries.len().saturating_mul(PROFILE_ENTRY_LEN));
        let mut payload = Vec::with_capacity(cap);
        payload.extend_from_slice(&BLOB_PROFILE_MAGIC);
        payload.extend_from_slice(&BLOB_PROFILE_VERSION.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        payload.extend_from_slice(&key_len.to_le_bytes());
        payload.extend_from_slice(&entry_count.to_le_bytes());
        payload.extend_from_slice(key_bytes);

        for &entry in &self.entries {
            if entry.page_count == 0 || entry.end_page().is_none() {
                return Err(SnapshotError::InvalidProfile(
                    "profile contains zero-length or overflowing LogicalPageRange".into(),
                ));
            }
            payload.extend_from_slice(&entry.object_id.to_le_bytes());
            payload.extend_from_slice(&entry.page_start.to_le_bytes());
            payload.extend_from_slice(&entry.page_count.to_le_bytes());
        }

        Ok(IndexEnvelope::new(
            IndexKind::WorkingSetList,
            Vec::new(),
            payload,
        ))
    }

    /// Decode a [`BlobProfile`] from an [`IndexEnvelope`], validating kind,
    /// magic, version, flags, UTF-8 key, entries, and absence of trailing bytes.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, SnapshotError> {
        if env.kind != IndexKind::WorkingSetList {
            return Err(SnapshotError::InvalidProfile(format!(
                "expected IndexKind::WorkingSetList, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        if p.len() < PROFILE_HEADER_MIN_LEN {
            return Err(SnapshotError::InvalidProfile(
                "BlobProfile payload shorter than header".into(),
            ));
        }
        if p[0..4] != BLOB_PROFILE_MAGIC {
            return Err(SnapshotError::InvalidProfile(
                "invalid BlobProfile magic header".into(),
            ));
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != BLOB_PROFILE_VERSION {
            return Err(SnapshotError::InvalidProfile(format!(
                "unsupported BlobProfile version {version}"
            )));
        }
        let flags = u16::from_le_bytes([p[6], p[7]]);
        if flags != 0 {
            return Err(SnapshotError::InvalidProfile(format!(
                "non-zero BlobProfile flags {flags:#x}"
            )));
        }
        let key_len = u32::from_le_bytes(p[8..12].try_into().expect("4 bytes")) as usize;
        let entry_count = u32::from_le_bytes(p[12..16].try_into().expect("4 bytes")) as usize;

        let entries_start = PROFILE_HEADER_MIN_LEN
            .checked_add(key_len)
            .ok_or_else(|| SnapshotError::InvalidProfile("profile_key length overflow".into()))?;
        let entries_bytes = entry_count
            .checked_mul(PROFILE_ENTRY_LEN)
            .ok_or_else(|| SnapshotError::InvalidProfile("profile entry byte overflow".into()))?;
        let expected_len = entries_start.checked_add(entries_bytes).ok_or_else(|| {
            SnapshotError::InvalidProfile("profile payload length overflow".into())
        })?;
        if p.len() != expected_len {
            return Err(SnapshotError::InvalidProfile(format!(
                "BlobProfile payload length {} != expected {expected_len}",
                p.len()
            )));
        }

        let profile_key = std::str::from_utf8(&p[PROFILE_HEADER_MIN_LEN..entries_start])
            .map_err(|_| SnapshotError::InvalidProfile("invalid UTF-8 in profile_key".into()))?
            .to_owned();

        let mut entries = Vec::with_capacity(entry_count);
        let mut cur = entries_start;
        for _ in 0..entry_count {
            let object_id = u64::from_le_bytes(p[cur..cur + 8].try_into().expect("8 bytes"));
            let page_start = u64::from_le_bytes(p[cur + 8..cur + 16].try_into().expect("8 bytes"));
            let page_count = u32::from_le_bytes(p[cur + 16..cur + 20].try_into().expect("4 bytes"));
            cur += PROFILE_ENTRY_LEN;
            if page_count == 0 || page_start.checked_add(page_count as u64).is_none() {
                return Err(SnapshotError::InvalidProfile(
                    "invalid LogicalPageRange in BlobProfile".into(),
                ));
            }
            entries.push(LogicalPageRange {
                object_id,
                page_start,
                page_count,
            });
        }

        Ok(Self {
            profile_key,
            entries,
        })
    }

    /// Persist this [`BlobProfile`] into `store` as an
    /// [`IndexKind::WorkingSetList`] index blob.
    pub fn store_to(&self, store: &dyn BlobStore) -> Result<(BlobId, BlobMeta), SnapshotError> {
        let env = self.to_envelope()?;
        Ok(store.put_index(&env)?)
    }

    /// Fetch, verify, and decode a [`BlobProfile`] from `store`.
    pub fn load_from(store: &dyn BlobStore, id: &BlobId) -> Result<Self, SnapshotError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_subrun(
    object_id: u64,
    ext_page_start: u64,
    blob_id: BlobId,
    ext_blob_offset: u32,
    ext_len: u32,
    rel_start: u32,
    rel_count: u32,
    remaining_bytes: &mut usize,
    out: &mut Vec<ResolvedProfileRange>,
) {
    if rel_count == 0 || *remaining_bytes == 0 {
        return;
    }
    let max_pages_by_budget = (*remaining_bytes / PAGE_SIZE).max(1) as u32;
    let take_pages = rel_count.min(max_pages_by_budget);
    let byte_skip = (rel_start as u64) * PAGE_SIZE_U64;
    let max_bytes = (take_pages as u64) * PAGE_SIZE_U64;
    let avail = (ext_len as u64).saturating_sub(byte_skip).min(max_bytes);
    if avail == 0 {
        return;
    }
    let seg_len = avail as u32;
    let seg_off = ext_blob_offset.saturating_add(byte_skip as u32);
    *remaining_bytes = remaining_bytes.saturating_sub(seg_len as usize);
    out.push(ResolvedProfileRange {
        object_id,
        page_start: ext_page_start + (rel_start as u64),
        page_count: take_pages,
        blob_id,
        blob_offset: seg_off,
        len: seg_len,
    });
}

#[derive(Default)]
struct RecorderInner {
    seen_pages: HashSet<(u64, u64)>,
    entries: Vec<LogicalPageRange>,
}

/// Thread-safe first-touch recorder attached to a restored sandbox to produce a
/// [`BlobProfile`].
///
/// Deduplicates repeated faults on already-touched pages while preserving exact
/// first-touch order and coalescing immediately contiguous touches.
pub struct BlobProfileRecorder {
    profile_key: String,
    inner: Mutex<RecorderInner>,
}

impl BlobProfileRecorder {
    /// Create a new [`BlobProfileRecorder`] tagged with `profile_key`.
    pub fn new(profile_key: impl Into<String>) -> Self {
        Self {
            profile_key: profile_key.into(),
            inner: Mutex::new(RecorderInner::default()),
        }
    }

    /// Record a fault or read touching `(object_id, [page_start, page_start + page_count))`.
    ///
    /// Returns the number of newly recorded (previously unseen) 4 KiB pages.
    pub fn record(&self, object_id: u64, page_start: u64, page_count: u32) -> usize {
        if page_count == 0 {
            return 0;
        }
        let mut guard = self.inner.lock().expect("BlobProfileRecorder lock");
        let mut added = 0usize;
        for rel in 0..page_count {
            let Some(page) = page_start.checked_add(rel as u64) else {
                break;
            };
            if guard.seen_pages.insert((object_id, page)) {
                added += 1;
                if let Some(last) = guard.entries.last_mut()
                    && last.object_id == object_id
                    && last.end_page() == Some(page)
                    && let Some(new_cnt) = last.page_count.checked_add(1)
                {
                    last.page_count = new_cnt;
                } else {
                    guard
                        .entries
                        .push(LogicalPageRange::new(object_id, page, 1));
                }
            }
        }
        added
    }

    /// Total unique 4 KiB pages recorded so far.
    pub fn unique_pages(&self) -> usize {
        self.inner
            .lock()
            .expect("BlobProfileRecorder lock")
            .seen_pages
            .len()
    }

    /// Snapshot the current first-touch ordered [`BlobProfile`] without stopping recording.
    pub fn snapshot(&self) -> BlobProfile {
        let guard = self.inner.lock().expect("BlobProfileRecorder lock");
        BlobProfile {
            profile_key: self.profile_key.clone(),
            entries: guard.entries.clone(),
        }
    }
}
