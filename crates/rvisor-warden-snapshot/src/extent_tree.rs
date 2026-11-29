#![forbid(unsafe_code)]

//! Persistent copy-on-write B-tree extent tree (`IndexKind::ExtentTreeNode`).
//!
//! Every snapshot — both `Delta` and `Full` — writes a single self-contained
//! persistent CoW extent tree whose root names every live memory/file extent
//! `(object_id, page_start, page_count) -> ExtentBacking` directly:
//! - **Written as a delta:** only dirty extent runs are updated, and only the
//!   tree nodes along the path from changed leaves to the root are rewritten;
//!   clean subtrees keep their exact existing `BlobId`s untouched.
//! - **Read as a whole:** restoring at depth 1, 10, or 100 never walks a chain
//!   of parent manifests — it opens the snapshot's single root node and
//!   resolves any `(object_id, page)` in O(log N) hops.
//! - **Envelope-only GC invariant:** every child node `BlobId` and every data
//!   `BlobId` referenced by a node is stored in `IndexEnvelope.refs` and
//!   addressed by `u32` `ref_index` inside the binary payload.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind};
use rvisor_kernel_frames::PAGE_SIZE;

use crate::error::SnapshotError;

/// Binary magic header for a multi-object warden [`ExtentTreeNode`] payload (`"RVWT"`),
/// distinct from `rvisor_blob::EXTENT_TREE_MAGIC` (`"RVET"`).
pub const EXTENT_TREE_MAGIC: [u8; 4] = *b"RVWT";

/// Current wire version for [`ExtentTreeNode`] payloads.
pub const EXTENT_TREE_VERSION: u16 = 1;

/// Default maximum leaf entries per [`ExtentTreeNode::Leaf`] (~2–3 KiB/node).
pub const DEFAULT_MAX_LEAF_ENTRIES: usize = 64;

/// Default maximum children per [`ExtentTreeNode::Internal`] (~3.4 KiB/node).
pub const DEFAULT_MAX_INTERNAL_CHILDREN: usize = 64;

const NODE_KIND_LEAF: u8 = 0;
const NODE_KIND_INTERNAL: u8 = 1;

const BACKING_ZERO: u8 = 0;
const BACKING_BLOB: u8 = 1;
const BACKING_PEER: u8 = 2;

const NODE_HEADER_LEN: usize = 12;
const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Object-space namespaces packed into `object_id: u64` top 4 bits so address
/// spaces, file contents, and GPU memory share one unified extent tree cleanly.
pub const OBJECT_NS_ADDRESS_SPACE: u64 = 0u64 << 60;
pub const OBJECT_NS_FILE_CONTENT: u64 = 1u64 << 60;
pub const OBJECT_NS_GPU_MEMORY: u64 = 2u64 << 60;
const OBJECT_ID_MASK: u64 = (1u64 << 60) - 1;

/// Build a canonical extent-tree `object_id` for an address space.
#[inline]
pub const fn address_space_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_ADDRESS_SPACE | (raw_id & OBJECT_ID_MASK)
}

/// Build a canonical extent-tree `object_id` for a `FileContent`.
#[inline]
pub const fn file_content_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_FILE_CONTENT | (raw_id & OBJECT_ID_MASK)
}

/// Build a canonical extent-tree `object_id` for GPU memory.
#[inline]
pub const fn gpu_memory_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_GPU_MEMORY | (raw_id & OBJECT_ID_MASK)
}

/// Tunable branching factors for persistent CoW extent trees.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtentTreeConfig {
    pub max_leaf_entries: usize,
    pub max_internal_children: usize,
}

impl Default for ExtentTreeConfig {
    fn default() -> Self {
        Self {
            max_leaf_entries: DEFAULT_MAX_LEAF_ENTRIES,
            max_internal_children: DEFAULT_MAX_INTERNAL_CHILDREN,
        }
    }
}

impl ExtentTreeConfig {
    pub(crate) fn validate(self) -> Result<(), SnapshotError> {
        if self.max_leaf_entries < 4 {
            return Err(SnapshotError::InvalidArgument(
                "ExtentTreeConfig.max_leaf_entries must be >= 4".into(),
            ));
        }
        if self.max_internal_children < 4 {
            return Err(SnapshotError::InvalidArgument(
                "ExtentTreeConfig.max_internal_children must be >= 4".into(),
            ));
        }
        Ok(())
    }
}

/// Ordered key identifying a 4 KiB page inside a logical guest object.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ExtentKey {
    pub object_id: u64,
    pub page_start: u64,
}

impl ExtentKey {
    pub const MIN: Self = Self {
        object_id: 0,
        page_start: 0,
    };

    #[inline]
    pub const fn new(object_id: u64, page_start: u64) -> Self {
        Self {
            object_id,
            page_start,
        }
    }
}

/// Physical backing for a contiguous page range in an [`ExtentEntry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExtentBacking {
    /// Explicit zero-filled sparse range (requires zero blob reads).
    Zero { len: u32 },
    /// Byte slice inside an immutable data blob in the [`BlobStore`].
    Blob {
        blob_id: BlobId,
        blob_offset: u32,
        len: u32,
    },
    /// Unhashed live peer extent on a source worker (for same-host fork or live move).
    Peer {
        worker_id: u64,
        job_id: u64,
        placement_epoch: u64,
        extent_id: u64,
        start_page: u32,
        len: u32,
    },
}

impl ExtentBacking {
    /// Byte length covered by this backing.
    #[inline]
    pub const fn byte_len(self) -> u32 {
        match self {
            Self::Zero { len } | Self::Blob { len, .. } | Self::Peer { len, .. } => len,
        }
    }

    /// Return a sub-backing starting `rel_start_page` 4 KiB pages into `self`,
    /// spanning `page_count` 4 KiB pages.
    pub fn subslice_pages(
        self,
        rel_start_page: u32,
        page_count: u32,
    ) -> Result<Self, SnapshotError> {
        let byte_skip = (rel_start_page as u64)
            .checked_mul(PAGE_SIZE_U64)
            .ok_or_else(|| {
                SnapshotError::InvalidExtentTree("subslice byte skip overflow".into())
            })?;
        let max_sub_len = (page_count as u64)
            .checked_mul(PAGE_SIZE_U64)
            .ok_or_else(|| SnapshotError::InvalidExtentTree("subslice byte len overflow".into()))?;

        match self {
            Self::Zero { len } => {
                let rem = (len as u64).saturating_sub(byte_skip);
                let new_len = rem.min(max_sub_len);
                let new_len_u32 = u32::try_from(new_len).map_err(|_| {
                    SnapshotError::InvalidExtentTree("subslice zero len exceeds u32".into())
                })?;
                Ok(Self::Zero { len: new_len_u32 })
            }
            Self::Blob {
                blob_id,
                blob_offset,
                len,
            } => {
                let rem = (len as u64).saturating_sub(byte_skip);
                let new_len = rem.min(max_sub_len);
                let new_off = (blob_offset as u64)
                    .checked_add(byte_skip)
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| {
                        SnapshotError::InvalidExtentTree("subslice blob_offset overflow".into())
                    })?;
                let new_len_u32 = u32::try_from(new_len).map_err(|_| {
                    SnapshotError::InvalidExtentTree("subslice blob len exceeds u32".into())
                })?;
                Ok(Self::Blob {
                    blob_id,
                    blob_offset: new_off,
                    len: new_len_u32,
                })
            }
            Self::Peer {
                worker_id,
                job_id,
                placement_epoch,
                extent_id,
                start_page,
                len,
            } => {
                let rem = (len as u64).saturating_sub(byte_skip);
                let new_len = rem.min(max_sub_len);
                let new_start = start_page.checked_add(rel_start_page).ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("subslice peer start_page overflow".into())
                })?;
                let new_len_u32 = u32::try_from(new_len).map_err(|_| {
                    SnapshotError::InvalidExtentTree("subslice peer len exceeds u32".into())
                })?;
                Ok(Self::Peer {
                    worker_id,
                    job_id,
                    placement_epoch,
                    extent_id,
                    start_page: new_start,
                    len: new_len_u32,
                })
            }
        }
    }
}

/// Single contiguous extent run stored inside a leaf [`ExtentTreeNode`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ExtentEntry {
    pub object_id: u64,
    pub page_start: u64,
    pub page_count: u32,
    pub backing: ExtentBacking,
}

impl ExtentEntry {
    /// Construct a new [`ExtentEntry`].
    #[inline]
    pub const fn new(
        object_id: u64,
        page_start: u64,
        page_count: u32,
        backing: ExtentBacking,
    ) -> Self {
        Self {
            object_id,
            page_start,
            page_count,
            backing,
        }
    }

    #[inline]
    pub const fn key(self) -> ExtentKey {
        ExtentKey::new(self.object_id, self.page_start)
    }

    /// Exclusive ending page index (`page_start + page_count`).
    #[inline]
    pub const fn end_page(self) -> Option<u64> {
        self.page_start.checked_add(self.page_count as u64)
    }

    /// Slice `self` to `[sub_start_page, sub_end_page)` (clamped strictly inside `self`).
    pub fn slice_pages(
        self,
        sub_start_page: u64,
        sub_end_page: u64,
    ) -> Result<Self, SnapshotError> {
        let self_end = self
            .end_page()
            .ok_or_else(|| SnapshotError::InvalidExtentTree("extent end_page overflow".into()))?;
        if sub_start_page < self.page_start
            || sub_end_page > self_end
            || sub_start_page >= sub_end_page
        {
            return Err(SnapshotError::InvalidExtentTree(
                "extent slice bounds out of range".into(),
            ));
        }
        let rel = u32::try_from(sub_start_page - self.page_start).map_err(|_| {
            SnapshotError::InvalidExtentTree("extent relative start exceeds u32".into())
        })?;
        let count = u32::try_from(sub_end_page - sub_start_page).map_err(|_| {
            SnapshotError::InvalidExtentTree("extent slice count exceeds u32".into())
        })?;
        let backing = self.backing.subslice_pages(rel, count)?;
        Ok(Self {
            object_id: self.object_id,
            page_start: sub_start_page,
            page_count: count,
            backing,
        })
    }

    /// Attempt to coalesce `next` directly onto the tail of `self`.
    pub fn try_coalesce(self, next: Self) -> Option<Self> {
        if self.object_id != next.object_id {
            return None;
        }
        if self.end_page()? != next.page_start {
            return None;
        }
        let total_pages = self.page_count.checked_add(next.page_count)?;
        let full_self_bytes =
            u32::try_from((self.page_count as u64).checked_mul(PAGE_SIZE_U64)?).ok()?;

        let backing = match (self.backing, next.backing) {
            (ExtentBacking::Zero { len: l1 }, ExtentBacking::Zero { len: l2 })
                if l1 == full_self_bytes =>
            {
                ExtentBacking::Zero {
                    len: l1.checked_add(l2)?,
                }
            }
            (
                ExtentBacking::Blob {
                    blob_id: b1,
                    blob_offset: o1,
                    len: l1,
                },
                ExtentBacking::Blob {
                    blob_id: b2,
                    blob_offset: o2,
                    len: l2,
                },
            ) if b1 == b2 && l1 == full_self_bytes && o1.checked_add(l1) == Some(o2) => {
                ExtentBacking::Blob {
                    blob_id: b1,
                    blob_offset: o1,
                    len: l1.checked_add(l2)?,
                }
            }
            (
                ExtentBacking::Peer {
                    worker_id: w1,
                    job_id: j1,
                    placement_epoch: e1,
                    extent_id: ex1,
                    start_page: s1,
                    len: l1,
                },
                ExtentBacking::Peer {
                    worker_id: w2,
                    job_id: j2,
                    placement_epoch: e2,
                    extent_id: ex2,
                    start_page: s2,
                    len: l2,
                },
            ) if w1 == w2
                && j1 == j2
                && e1 == e2
                && ex1 == ex2
                && l1 == full_self_bytes
                && s1.checked_add(self.page_count) == Some(s2) =>
            {
                ExtentBacking::Peer {
                    worker_id: w1,
                    job_id: j1,
                    placement_epoch: e1,
                    extent_id: ex1,
                    start_page: s1,
                    len: l1.checked_add(l2)?,
                }
            }
            _ => return None,
        };

        Some(Self {
            object_id: self.object_id,
            page_start: self.page_start,
            page_count: total_pages,
            backing,
        })
    }
}

/// One range mutation applied to a persistent CoW extent tree.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtentUpdate {
    pub object_id: u64,
    pub page_start: u64,
    pub page_count: u32,
    /// `Some(backing)` overwrites `[page_start, page_start + page_count)`;
    /// `None` deletes that page range from the tree.
    pub backing: Option<ExtentBacking>,
}

impl ExtentUpdate {
    /// Construct an overwrite update.
    #[inline]
    pub const fn set(
        object_id: u64,
        page_start: u64,
        page_count: u32,
        backing: ExtentBacking,
    ) -> Self {
        Self {
            object_id,
            page_start,
            page_count,
            backing: Some(backing),
        }
    }

    /// Construct a deletion / unmap update.
    #[inline]
    pub const fn remove(object_id: u64, page_start: u64, page_count: u32) -> Self {
        Self {
            object_id,
            page_start,
            page_count,
            backing: None,
        }
    }

    #[inline]
    pub const fn end_page(self) -> Option<u64> {
        self.page_start.checked_add(self.page_count as u64)
    }

    fn slice_pages(self, sub_start: u64, sub_end: u64) -> Result<Self, SnapshotError> {
        let self_end = self
            .end_page()
            .ok_or_else(|| SnapshotError::InvalidExtentTree("update end_page overflow".into()))?;
        if sub_start < self.page_start || sub_end > self_end || sub_start >= sub_end {
            return Err(SnapshotError::InvalidExtentTree(
                "update slice bounds out of range".into(),
            ));
        }
        let rel = u32::try_from(sub_start - self.page_start).map_err(|_| {
            SnapshotError::InvalidExtentTree("update relative start exceeds u32".into())
        })?;
        let count = u32::try_from(sub_end - sub_start).map_err(|_| {
            SnapshotError::InvalidExtentTree("update slice count exceeds u32".into())
        })?;
        let backing = match self.backing {
            Some(b) => Some(b.subslice_pages(rel, count)?),
            None => None,
        };
        Ok(Self {
            object_id: self.object_id,
            page_start: sub_start,
            page_count: count,
            backing,
        })
    }
}

/// Child pointer inside an [`ExtentTreeNode::Internal`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct InternalChild {
    pub first_key: ExtentKey,
    pub child: BlobId,
}

/// Node in the persistent CoW B-tree stored as [`IndexKind::ExtentTreeNode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtentTreeNode {
    Leaf(Vec<ExtentEntry>),
    Internal(Vec<InternalChild>),
}

impl ExtentTreeNode {
    /// Encode this node into an [`IndexEnvelope`] of kind
    /// [`IndexKind::ExtentTreeNode`], placing every referenced data or child
    /// [`BlobId`] into `envelope.refs` and addressing them by `u32` `ref_index`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, SnapshotError> {
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut intern_ref = |id: BlobId| -> Result<u32, SnapshotError> {
            if let Some(&idx) = ref_map.get(&id) {
                return Ok(idx);
            }
            let idx = u32::try_from(refs.len()).map_err(|_| {
                SnapshotError::InvalidExtentTree("extent tree node ref count exceeds u32".into())
            })?;
            refs.push(id);
            ref_map.insert(id, idx);
            Ok(idx)
        };

        let mut payload = Vec::new();
        payload.extend_from_slice(&EXTENT_TREE_MAGIC);
        payload.extend_from_slice(&EXTENT_TREE_VERSION.to_le_bytes());

        match self {
            Self::Leaf(entries) => {
                payload.push(NODE_KIND_LEAF);
                payload.push(0u8); // reserved flags
                let count = u32::try_from(entries.len()).map_err(|_| {
                    SnapshotError::InvalidExtentTree("leaf entry count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());

                let mut prev: Option<(u64, u64)> = None;
                for entry in entries {
                    if entry.page_count == 0 {
                        return Err(SnapshotError::InvalidExtentTree(
                            "leaf entry has page_count == 0".into(),
                        ));
                    }
                    let end_page = entry.end_page().ok_or_else(|| {
                        SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                    })?;
                    if let Some((prev_obj, prev_end)) = prev
                        && (entry.object_id < prev_obj
                            || (entry.object_id == prev_obj && entry.page_start < prev_end))
                    {
                        return Err(SnapshotError::InvalidExtentTree(
                            "leaf entries are not strictly sorted and non-overlapping".into(),
                        ));
                    }
                    prev = Some((entry.object_id, end_page));

                    payload.extend_from_slice(&entry.object_id.to_le_bytes());
                    payload.extend_from_slice(&entry.page_start.to_le_bytes());
                    payload.extend_from_slice(&entry.page_count.to_le_bytes());
                    match entry.backing {
                        ExtentBacking::Zero { len } => {
                            payload.push(BACKING_ZERO);
                            payload.extend_from_slice(&len.to_le_bytes());
                        }
                        ExtentBacking::Blob {
                            blob_id,
                            blob_offset,
                            len,
                        } => {
                            let ref_idx = intern_ref(blob_id)?;
                            payload.push(BACKING_BLOB);
                            payload.extend_from_slice(&ref_idx.to_le_bytes());
                            payload.extend_from_slice(&blob_offset.to_le_bytes());
                            payload.extend_from_slice(&len.to_le_bytes());
                        }
                        ExtentBacking::Peer {
                            worker_id,
                            job_id,
                            placement_epoch,
                            extent_id,
                            start_page,
                            len,
                        } => {
                            payload.push(BACKING_PEER);
                            payload.extend_from_slice(&worker_id.to_le_bytes());
                            payload.extend_from_slice(&job_id.to_le_bytes());
                            payload.extend_from_slice(&placement_epoch.to_le_bytes());
                            payload.extend_from_slice(&extent_id.to_le_bytes());
                            payload.extend_from_slice(&start_page.to_le_bytes());
                            payload.extend_from_slice(&len.to_le_bytes());
                        }
                    }
                }
            }
            Self::Internal(children) => {
                if children.is_empty() {
                    return Err(SnapshotError::InvalidExtentTree(
                        "internal node must have at least one child".into(),
                    ));
                }
                payload.push(NODE_KIND_INTERNAL);
                payload.push(0u8); // reserved flags
                let count = u32::try_from(children.len()).map_err(|_| {
                    SnapshotError::InvalidExtentTree("internal child count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());

                let mut prev_key: Option<ExtentKey> = None;
                for child in children {
                    if let Some(pk) = prev_key
                        && child.first_key <= pk
                    {
                        return Err(SnapshotError::InvalidExtentTree(
                            "internal child keys are not strictly ascending".into(),
                        ));
                    }
                    prev_key = Some(child.first_key);
                    let ref_idx = intern_ref(child.child)?;
                    payload.extend_from_slice(&child.first_key.object_id.to_le_bytes());
                    payload.extend_from_slice(&child.first_key.page_start.to_le_bytes());
                    payload.extend_from_slice(&ref_idx.to_le_bytes());
                }
            }
        }

        Ok(IndexEnvelope::new(IndexKind::ExtentTreeNode, refs, payload))
    }

    /// Decode an [`ExtentTreeNode`] from an [`IndexEnvelope`], validating kind,
    /// magic, version, flags, reference indices, sorting, and no trailing bytes.
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, SnapshotError> {
        if env.kind != IndexKind::ExtentTreeNode {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "expected IndexKind::ExtentTreeNode, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        if p.len() < NODE_HEADER_LEN {
            return Err(SnapshotError::InvalidExtentTree(
                "extent tree node payload shorter than header".into(),
            ));
        }
        if p[0..4] != EXTENT_TREE_MAGIC {
            return Err(SnapshotError::InvalidExtentTree(
                "invalid extent tree node magic".into(),
            ));
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != EXTENT_TREE_VERSION {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "unsupported extent tree node version {version}"
            )));
        }
        let node_kind = p[6];
        let flags = p[7];
        if flags != 0 {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "non-zero extent tree node flags {flags:#x}"
            )));
        }
        let count = u32::from_le_bytes([p[8], p[9], p[10], p[11]]) as usize;
        let mut cur = NODE_HEADER_LEN;

        match node_kind {
            NODE_KIND_LEAF => {
                // Minimum leaf entry is 8 + 8 + 4 + 1 + 4 = 25 bytes.
                if count > (p.len() - cur) / 25 {
                    return Err(SnapshotError::InvalidExtentTree(
                        "leaf entry count exceeds payload bytes".into(),
                    ));
                }
                let mut entries = Vec::with_capacity(count);
                let mut prev: Option<(u64, u64)> = None;
                for _ in 0..count {
                    let object_id = read_u64(p, &mut cur)?;
                    let page_start = read_u64(p, &mut cur)?;
                    let page_count = read_u32(p, &mut cur)?;
                    if page_count == 0 {
                        return Err(SnapshotError::InvalidExtentTree(
                            "leaf entry has page_count == 0".into(),
                        ));
                    }
                    let end_page = page_start.checked_add(page_count as u64).ok_or_else(|| {
                        SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                    })?;
                    if let Some((prev_obj, prev_end)) = prev
                        && (object_id < prev_obj
                            || (object_id == prev_obj && page_start < prev_end))
                    {
                        return Err(SnapshotError::InvalidExtentTree(
                            "leaf entries out of order or overlapping".into(),
                        ));
                    }
                    prev = Some((object_id, end_page));

                    let tag = read_u8(p, &mut cur)?;
                    let backing = match tag {
                        BACKING_ZERO => {
                            let len = read_u32(p, &mut cur)?;
                            ExtentBacking::Zero { len }
                        }
                        BACKING_BLOB => {
                            let ref_idx = read_u32(p, &mut cur)? as usize;
                            let blob_id = *env.refs.get(ref_idx).ok_or_else(|| {
                                SnapshotError::InvalidExtentTree(format!(
                                    "leaf blob ref_index {ref_idx} out of bounds (refs.len() == {})",
                                    env.refs.len()
                                ))
                            })?;
                            let blob_offset = read_u32(p, &mut cur)?;
                            let len = read_u32(p, &mut cur)?;
                            ExtentBacking::Blob {
                                blob_id,
                                blob_offset,
                                len,
                            }
                        }
                        BACKING_PEER => {
                            let worker_id = read_u64(p, &mut cur)?;
                            let job_id = read_u64(p, &mut cur)?;
                            let placement_epoch = read_u64(p, &mut cur)?;
                            let extent_id = read_u64(p, &mut cur)?;
                            let start_page = read_u32(p, &mut cur)?;
                            let len = read_u32(p, &mut cur)?;
                            ExtentBacking::Peer {
                                worker_id,
                                job_id,
                                placement_epoch,
                                extent_id,
                                start_page,
                                len,
                            }
                        }
                        other => {
                            return Err(SnapshotError::InvalidExtentTree(format!(
                                "unknown extent backing tag {other}"
                            )));
                        }
                    };
                    entries.push(ExtentEntry {
                        object_id,
                        page_start,
                        page_count,
                        backing,
                    });
                }
                if cur != p.len() {
                    return Err(SnapshotError::InvalidExtentTree(format!(
                        "leaf node has {} trailing bytes",
                        p.len() - cur
                    )));
                }
                Ok(Self::Leaf(entries))
            }
            NODE_KIND_INTERNAL => {
                if count == 0 {
                    return Err(SnapshotError::InvalidExtentTree(
                        "internal node has zero children".into(),
                    ));
                }
                // Internal child entry is 8 + 8 + 4 = 20 bytes.
                if count > (p.len() - cur) / 20 {
                    return Err(SnapshotError::InvalidExtentTree(
                        "internal child count exceeds payload bytes".into(),
                    ));
                }
                let mut children = Vec::with_capacity(count);
                let mut prev_key: Option<ExtentKey> = None;
                for _ in 0..count {
                    let object_id = read_u64(p, &mut cur)?;
                    let page_start = read_u64(p, &mut cur)?;
                    let ref_idx = read_u32(p, &mut cur)? as usize;
                    let child = *env.refs.get(ref_idx).ok_or_else(|| {
                        SnapshotError::InvalidExtentTree(format!(
                            "internal child ref_index {ref_idx} out of bounds (refs.len() == {})",
                            env.refs.len()
                        ))
                    })?;
                    let first_key = ExtentKey::new(object_id, page_start);
                    if let Some(pk) = prev_key
                        && first_key <= pk
                    {
                        return Err(SnapshotError::InvalidExtentTree(
                            "internal child keys are not strictly ascending".into(),
                        ));
                    }
                    prev_key = Some(first_key);
                    children.push(InternalChild { first_key, child });
                }
                if cur != p.len() {
                    return Err(SnapshotError::InvalidExtentTree(format!(
                        "internal node has {} trailing bytes",
                        p.len() - cur
                    )));
                }
                Ok(Self::Internal(children))
            }
            other => Err(SnapshotError::InvalidExtentTree(format!(
                "unknown extent tree node kind {other}"
            ))),
        }
    }

    /// Persist this node as an [`IndexKind::ExtentTreeNode`] blob in `store`,
    /// returning `(blob_id, encoded_byte_len)`.
    pub fn store_to(&self, store: &dyn BlobStore) -> Result<(BlobId, u64), SnapshotError> {
        let env = self.to_envelope()?;
        let (id, meta) = store.put_index(&env)?;
        Ok((id, meta.size))
    }

    /// Fetch, verify, and decode an [`ExtentTreeNode`] from `store`.
    pub fn load_from(store: &dyn BlobStore, id: &BlobId) -> Result<Self, SnapshotError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

/// Statistics returned by [`ExtentTreeWriter`] operations.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentTreeWriteStats {
    /// Number of [`IndexKind::ExtentTreeNode`] blobs written in this operation.
    pub index_nodes_written: u64,
    /// Total serialized bytes written for those index blobs.
    pub index_bytes_written: u64,
    /// Number of clean subtrees reused without reading or rewriting.
    pub subtrees_reused: u64,
    /// Resulting tree height (`1` for a single leaf root).
    pub tree_height: u32,
}

/// Persistent CoW B-tree builder and incremental updater.
pub struct ExtentTreeWriter<'a> {
    store: &'a dyn BlobStore,
    config: ExtentTreeConfig,
}

impl<'a> ExtentTreeWriter<'a> {
    /// Create a new [`ExtentTreeWriter`] targeting `store`.
    pub fn new(store: &'a dyn BlobStore, config: ExtentTreeConfig) -> Result<Self, SnapshotError> {
        config.validate()?;
        Ok(Self { store, config })
    }

    /// Persist an empty root node (`ExtentTreeNode::Leaf(vec![])`).
    pub fn write_empty(&self) -> Result<(BlobId, ExtentTreeWriteStats), SnapshotError> {
        let (root, bytes) = ExtentTreeNode::Leaf(Vec::new()).store_to(self.store)?;
        Ok((
            root,
            ExtentTreeWriteStats {
                index_nodes_written: 1,
                index_bytes_written: bytes,
                subtrees_reused: 0,
                tree_height: 1,
            },
        ))
    }

    /// Bulk-build a balanced extent tree bottom-up from sorted, non-overlapping
    /// (and automatically coalesced) [`ExtentEntry`]s.
    ///
    /// Used by `Full` snapshots and repacks to build an optimal tree in one pass
    /// with zero dependency on prior trees.
    pub fn build_from_sorted(
        &self,
        entries: &[ExtentEntry],
    ) -> Result<(BlobId, ExtentTreeWriteStats), SnapshotError> {
        let mut stats = ExtentTreeWriteStats::default();
        if entries.is_empty() {
            return self.write_empty();
        }

        // Coalesce adjacent compatible entries.
        let mut coalesced: Vec<ExtentEntry> = Vec::with_capacity(entries.len());
        for &e in entries {
            if e.page_count == 0 {
                continue;
            }
            if let Some(last) = coalesced.last_mut()
                && let Some(merged) = last.try_coalesce(e)
            {
                *last = merged;
                continue;
            }
            coalesced.push(e);
        }
        if coalesced.is_empty() {
            return self.write_empty();
        }

        // Write leaf level.
        let mut level: Vec<InternalChild> = Vec::new();
        for chunk in coalesced.chunks(self.config.max_leaf_entries) {
            let first_key = chunk[0].key();
            let node = ExtentTreeNode::Leaf(chunk.to_vec());
            let (id, bytes) = node.store_to(self.store)?;
            stats.index_nodes_written += 1;
            stats.index_bytes_written += bytes;
            level.push(InternalChild {
                first_key,
                child: id,
            });
        }
        stats.tree_height = 1;

        // Build internal levels bottom-up until a single root remains.
        while level.len() > 1 {
            let mut next_level = Vec::new();
            for chunk in level.chunks(self.config.max_internal_children) {
                let first_key = chunk[0].first_key;
                let node = ExtentTreeNode::Internal(chunk.to_vec());
                let (id, bytes) = node.store_to(self.store)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += bytes;
                next_level.push(InternalChild {
                    first_key,
                    child: id,
                });
            }
            level = next_level;
            stats.tree_height += 1;
        }

        Ok((level[0].child, stats))
    }

    /// Apply a batch of [`ExtentUpdate`]s copy-on-write onto an existing tree
    /// (`base_root: Option<BlobId>`), rewriting ONLY the nodes on paths to
    /// modified leaves while leaving all untouched subtrees intact.
    pub fn apply_updates(
        &self,
        base_root: Option<BlobId>,
        updates: &[ExtentUpdate],
    ) -> Result<(BlobId, ExtentTreeWriteStats), SnapshotError> {
        let normalized = normalize_updates(updates)?;
        if normalized.is_empty() {
            return match base_root {
                Some(root) => Ok((
                    root,
                    ExtentTreeWriteStats {
                        index_nodes_written: 0,
                        index_bytes_written: 0,
                        subtrees_reused: 1,
                        tree_height: 0,
                    },
                )),
                None => self.write_empty(),
            };
        }

        let Some(root_id) = base_root else {
            let entries: Vec<ExtentEntry> = normalized
                .into_iter()
                .filter_map(|u| {
                    u.backing
                        .map(|b| ExtentEntry::new(u.object_id, u.page_start, u.page_count, b))
                })
                .collect();
            return self.build_from_sorted(&entries);
        };

        let mut stats = ExtentTreeWriteStats::default();
        let mut level = self.update_node(&root_id, &normalized, &mut stats)?;

        if level.is_empty() {
            let (empty_root, bytes) = ExtentTreeNode::Leaf(Vec::new()).store_to(self.store)?;
            stats.index_nodes_written += 1;
            stats.index_bytes_written += bytes;
            stats.tree_height = 1;
            return Ok((empty_root, stats));
        }

        while level.len() > 1 {
            let mut next_level = Vec::new();
            for chunk in level.chunks(self.config.max_internal_children) {
                let first_key = chunk[0].first_key;
                let (id, bytes) = ExtentTreeNode::Internal(chunk.to_vec()).store_to(self.store)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += bytes;
                next_level.push(InternalChild {
                    first_key,
                    child: id,
                });
            }
            level = next_level;
            stats.tree_height += 1;
        }

        // Collapse single-child root internal nodes if deletions shrank height.
        let mut final_root = level[0].child;
        loop {
            let node = ExtentTreeNode::load_from(self.store, &final_root)?;
            match node {
                ExtentTreeNode::Internal(children) if children.len() == 1 => {
                    final_root = children[0].child;
                }
                _ => break,
            }
        }

        Ok((final_root, stats))
    }

    fn update_node(
        &self,
        node_id: &BlobId,
        updates: &[ExtentUpdate],
        stats: &mut ExtentTreeWriteStats,
    ) -> Result<Vec<InternalChild>, SnapshotError> {
        let node = ExtentTreeNode::load_from(self.store, node_id)?;
        match node {
            ExtentTreeNode::Leaf(entries) => {
                let merged = apply_updates_to_leaf(&entries, updates)?;
                if merged.is_empty() {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                let num_chunks = merged.len().div_ceil(self.config.max_leaf_entries);
                let balanced_chunk_len = merged.len().div_ceil(num_chunks);
                for chunk in merged.chunks(balanced_chunk_len) {
                    let first_key = chunk[0].key();
                    let (id, bytes) = ExtentTreeNode::Leaf(chunk.to_vec()).store_to(self.store)?;
                    stats.index_nodes_written += 1;
                    stats.index_bytes_written += bytes;
                    out.push(InternalChild {
                        first_key,
                        child: id,
                    });
                }
                stats.tree_height = stats.tree_height.max(1);
                Ok(out)
            }
            ExtentTreeNode::Internal(children) => {
                let mut new_children: Vec<InternalChild> = Vec::with_capacity(children.len());
                for (i, child) in children.iter().enumerate() {
                    let lo = if i == 0 {
                        ExtentKey::MIN
                    } else {
                        child.first_key
                    };
                    let hi = children.get(i + 1).map(|next| next.first_key);
                    let clipped = clip_updates_to_range(updates, lo, hi)?;
                    if clipped.is_empty() {
                        stats.subtrees_reused += 1;
                        new_children.push(*child);
                    } else {
                        let replaced = self.update_node(&child.child, &clipped, stats)?;
                        new_children.extend(replaced);
                    }
                }

                if new_children.is_empty() {
                    return Ok(Vec::new());
                }
                if new_children.len() == 1 {
                    return Ok(new_children);
                }

                let mut out = Vec::new();
                let num_chunks = new_children
                    .len()
                    .div_ceil(self.config.max_internal_children);
                let balanced_chunk_len = new_children.len().div_ceil(num_chunks);
                for chunk in new_children.chunks(balanced_chunk_len) {
                    let first_key = chunk[0].first_key;
                    let (id, bytes) =
                        ExtentTreeNode::Internal(chunk.to_vec()).store_to(self.store)?;
                    stats.index_nodes_written += 1;
                    stats.index_bytes_written += bytes;
                    out.push(InternalChild {
                        first_key,
                        child: id,
                    });
                }
                stats.tree_height = stats.tree_height.saturating_add(1);
                Ok(out)
            }
        }
    }
}

/// Cached, thread-safe reader for a single snapshot's persistent CoW extent tree.
///
/// Opens ONLY the snapshot's `root: BlobId` and caches immutable decoded
/// [`ExtentTreeNode`]s by content-addressed [`BlobId`].
pub struct ExtentTreeReader {
    store: Arc<dyn BlobStore>,
    root: BlobId,
    cache: RwLock<HashMap<BlobId, Arc<ExtentTreeNode>>>,
}

impl ExtentTreeReader {
    /// Construct a reader rooted at `root`.
    pub fn new(store: Arc<dyn BlobStore>, root: BlobId) -> Self {
        Self {
            store,
            root,
            cache: RwLock::new(HashMap::new()),
        }
    }

    #[inline]
    pub fn root(&self) -> BlobId {
        self.root
    }

    #[inline]
    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    /// Number of decoded tree nodes currently cached in memory.
    pub fn cached_node_count(&self) -> usize {
        self.cache
            .read()
            .expect("ExtentTreeReader cache lock")
            .len()
    }

    /// Load (and cache) an [`ExtentTreeNode`] by its content-addressed [`BlobId`].
    pub fn load_node(&self, id: &BlobId) -> Result<Arc<ExtentTreeNode>, SnapshotError> {
        if let Some(node) = self
            .cache
            .read()
            .expect("ExtentTreeReader cache lock")
            .get(id)
        {
            return Ok(Arc::clone(node));
        }
        let decoded = Arc::new(ExtentTreeNode::load_from(self.store.as_ref(), id)?);
        let mut w = self.cache.write().expect("ExtentTreeReader cache lock");
        Ok(Arc::clone(w.entry(*id).or_insert(decoded)))
    }

    /// Look up the [`ExtentEntry`] covering `(object_id, page)`, returning the
    /// full contiguous leaf entry containing `page` (or `None` if sparse/unmapped).
    pub fn lookup_page(
        &self,
        object_id: u64,
        page: u64,
    ) -> Result<Option<ExtentEntry>, SnapshotError> {
        let key = ExtentKey::new(object_id, page);
        let mut current = self.root;
        loop {
            let node = self.load_node(&current)?;
            match node.as_ref() {
                ExtentTreeNode::Leaf(entries) => {
                    let idx = entries.partition_point(|e| {
                        e.object_id < object_id
                            || (e.object_id == object_id
                                && e.end_page().unwrap_or(u64::MAX) <= page)
                    });
                    let Some(&entry) = entries.get(idx) else {
                        return Ok(None);
                    };
                    if entry.object_id == object_id
                        && page >= entry.page_start
                        && page < entry.end_page().unwrap_or(u64::MAX)
                    {
                        return Ok(Some(entry));
                    }
                    return Ok(None);
                }
                ExtentTreeNode::Internal(children) => {
                    // Find rightmost child whose `first_key <= key` (defaulting to child 0).
                    let pos = children.partition_point(|c| c.first_key <= key);
                    let child_idx = pos.saturating_sub(1);
                    current = children[child_idx].child;
                }
            }
        }
    }

    /// Look up all extent slices overlapping `(object_id, [start_page, start_page + page_count))`,
    /// clamped cleanly to the requested range.
    pub fn lookup_range(
        &self,
        object_id: u64,
        start_page: u64,
        page_count: u32,
    ) -> Result<Vec<ExtentEntry>, SnapshotError> {
        if page_count == 0 {
            return Ok(Vec::new());
        }
        let end_page = start_page
            .checked_add(page_count as u64)
            .ok_or_else(|| SnapshotError::InvalidExtentTree("lookup_range overflow".into()))?;
        let mut out = Vec::new();
        self.collect_range_inner(self.root, object_id, start_page, end_page, &mut out)?;
        Ok(out)
    }

    fn collect_range_inner(
        &self,
        node_id: BlobId,
        object_id: u64,
        start_page: u64,
        end_page: u64,
        out: &mut Vec<ExtentEntry>,
    ) -> Result<(), SnapshotError> {
        let node = self.load_node(&node_id)?;
        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => {
                let lo = entries.partition_point(|e| {
                    e.object_id < object_id
                        || (e.object_id == object_id
                            && e.end_page().unwrap_or(u64::MAX) <= start_page)
                });
                for &entry in &entries[lo..] {
                    if entry.object_id > object_id
                        || (entry.object_id == object_id && entry.page_start >= end_page)
                    {
                        break;
                    }
                    let e_end = entry.end_page().unwrap_or(u64::MAX);
                    let ov_start = entry.page_start.max(start_page);
                    let ov_end = e_end.min(end_page);
                    if ov_start < ov_end {
                        out.push(entry.slice_pages(ov_start, ov_end)?);
                    }
                }
            }
            ExtentTreeNode::Internal(children) => {
                let q_start = ExtentKey::new(object_id, start_page);
                let q_end = ExtentKey::new(object_id, end_page);
                let first_idx = children
                    .partition_point(|c| c.first_key <= q_start)
                    .saturating_sub(1);
                for child in &children[first_idx..] {
                    if child.first_key >= q_end {
                        break;
                    }
                    self.collect_range_inner(child.child, object_id, start_page, end_page, out)?;
                }
            }
        }
        Ok(())
    }

    /// Collect every live [`ExtentEntry`] in the tree in ascending `(object_id, page_start)` order.
    pub fn collect_all(&self) -> Result<Vec<ExtentEntry>, SnapshotError> {
        let mut out = Vec::new();
        self.collect_all_inner(self.root, &mut out)?;
        Ok(out)
    }

    fn collect_all_inner(
        &self,
        node_id: BlobId,
        out: &mut Vec<ExtentEntry>,
    ) -> Result<(), SnapshotError> {
        let node = self.load_node(&node_id)?;
        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => out.extend_from_slice(entries),
            ExtentTreeNode::Internal(children) => {
                for child in children {
                    self.collect_all_inner(child.child, out)?;
                }
            }
        }
        Ok(())
    }

    /// Measure tree height (`1` for leaf root).
    pub fn height(&self) -> Result<u32, SnapshotError> {
        let mut h = 1u32;
        let mut current = self.root;
        loop {
            let node = self.load_node(&current)?;
            match node.as_ref() {
                ExtentTreeNode::Leaf(_) => return Ok(h),
                ExtentTreeNode::Internal(children) => {
                    h += 1;
                    current = children[0].child;
                }
            }
        }
    }

    /// Read exact bytes for `(object_id, page)` from the tree + backing [`BlobStore`].
    ///
    /// Returns `Ok(None)` if the page is unmapped or explicitly zero-backed.
    pub fn read_page_bytes(
        &self,
        object_id: u64,
        page: u64,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        let Some(entry) = self.lookup_page(object_id, page)? else {
            return Ok(None);
        };
        let sliced = entry.slice_pages(page, page + 1)?;
        match sliced.backing {
            ExtentBacking::Zero { .. } => Ok(None),
            ExtentBacking::Blob {
                blob_id,
                blob_offset,
                len,
            } => {
                let mut bytes = self
                    .store
                    .get_range(&blob_id, blob_offset as u64, len as usize)?;
                if bytes.len() < PAGE_SIZE {
                    bytes.resize(PAGE_SIZE, 0);
                }
                Ok(Some(bytes))
            }
            ExtentBacking::Peer { .. } => Err(SnapshotError::InvalidExtentTree(
                "cannot read unhashed peer extent directly from BlobStore".into(),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal range-merging and update-clipping helpers
// ---------------------------------------------------------------------------

/// Normalize updates into strictly sorted, non-overlapping updates (if overlapping
/// updates appear in input, later updates overwrite earlier ones).
fn normalize_updates(updates: &[ExtentUpdate]) -> Result<Vec<ExtentUpdate>, SnapshotError> {
    let mut non_empty: Vec<(usize, ExtentUpdate)> = updates
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, u)| u.page_count > 0)
        .collect();
    if non_empty.is_empty() {
        return Ok(Vec::new());
    }
    for &(_, u) in &non_empty {
        if u.end_page().is_none() {
            return Err(SnapshotError::InvalidExtentTree(
                "ExtentUpdate end_page overflow".into(),
            ));
        }
    }
    non_empty.sort_by_key(|&(seq, u)| (u.object_id, u.page_start, seq));

    // Resolve any overlaps in input (later seq wins), then coalesce adjacent compatible updates.
    let mut resolved: Vec<ExtentUpdate> = Vec::with_capacity(non_empty.len());
    for (_, u) in non_empty {
        if let Some(prev) = resolved.last().copied()
            && prev.object_id == u.object_id
            && prev.end_page().unwrap() > u.page_start
        {
            // Rare overlapping update in batch: trim/replace previous overlapping tail.
            let prev_end = prev.end_page().unwrap();
            let u_end = u.end_page().unwrap();
            resolved.pop();
            if prev.page_start < u.page_start {
                resolved.push(prev.slice_pages(prev.page_start, u.page_start)?);
            }
            resolved.push(u);
            if prev_end > u_end {
                resolved.push(prev.slice_pages(u_end, prev_end)?);
            }
            continue;
        }
        resolved.push(u);
    }

    // Re-sort in case an enclosing earlier update split a tail past the next item.
    resolved.sort_by_key(|u| (u.object_id, u.page_start));
    Ok(resolved)
}

/// Clip sorted non-overlapping `updates` strictly to key range `[lo, hi)`.
fn clip_updates_to_range(
    updates: &[ExtentUpdate],
    lo: ExtentKey,
    hi: Option<ExtentKey>,
) -> Result<Vec<ExtentUpdate>, SnapshotError> {
    let mut out = Vec::new();
    for &u in updates {
        let u_end_page = u.end_page().unwrap();

        // Check lower bound `lo`.
        if u.object_id < lo.object_id {
            continue;
        }
        let start = if u.object_id == lo.object_id {
            u.page_start.max(lo.page_start)
        } else {
            u.page_start
        };

        // Check upper bound `hi`.
        let end = match hi {
            None => u_end_page,
            Some(hi_key) => {
                if u.object_id > hi_key.object_id {
                    break;
                }
                if u.object_id == hi_key.object_id {
                    u_end_page.min(hi_key.page_start)
                } else {
                    u_end_page
                }
            }
        };

        if start < end {
            if start == u.page_start && end == u_end_page {
                out.push(u);
            } else {
                out.push(u.slice_pages(start, end)?);
            }
        }
    }
    Ok(out)
}

/// Apply sorted, non-overlapping `updates` onto sorted, non-overlapping leaf `entries`,
/// splitting partially overwritten clean entries and coalescing adjacent compatible runs.
fn apply_updates_to_leaf(
    entries: &[ExtentEntry],
    updates: &[ExtentUpdate],
) -> Result<Vec<ExtentEntry>, SnapshotError> {
    let mut out: Vec<ExtentEntry> = Vec::with_capacity(entries.len() + updates.len());
    let mut ei = 0usize;
    let mut ui = 0usize;
    let mut cur_entry: Option<ExtentEntry> = entries.first().copied();

    let push_coalesced = |out: &mut Vec<ExtentEntry>, item: ExtentEntry| {
        if let Some(last) = out.last_mut()
            && let Some(merged) = last.try_coalesce(item)
        {
            *last = merged;
            return;
        }
        out.push(item);
    };

    while ui < updates.len() {
        let u = updates[ui];
        let u_end = u.end_page().unwrap();

        let Some(e) = cur_entry else {
            // No more existing entries; emit update if Some.
            if let Some(backing) = u.backing {
                push_coalesced(
                    &mut out,
                    ExtentEntry::new(u.object_id, u.page_start, u.page_count, backing),
                );
            }
            ui += 1;
            continue;
        };
        let e_end = e.end_page().unwrap();

        // Case 1: existing entry is strictly before update.
        if e.object_id < u.object_id || (e.object_id == u.object_id && e_end <= u.page_start) {
            push_coalesced(&mut out, e);
            ei += 1;
            cur_entry = entries.get(ei).copied();
            continue;
        }

        // Case 2: update is strictly before existing entry.
        if u.object_id < e.object_id || (u.object_id == e.object_id && u_end <= e.page_start) {
            if let Some(backing) = u.backing {
                push_coalesced(
                    &mut out,
                    ExtentEntry::new(u.object_id, u.page_start, u.page_count, backing),
                );
            }
            ui += 1;
            continue;
        }

        // Case 3: same `object_id` and overlapping `[e.page_start, e_end)` vs `[u.page_start, u_end)`.
        if e.page_start < u.page_start {
            // Preserve untouched clean prefix of `e`.
            let prefix = e.slice_pages(e.page_start, u.page_start)?;
            push_coalesced(&mut out, prefix);
        }

        if e_end <= u_end {
            // `u` completely covers the remainder of `e`; advance `e` and keep `u`
            // active in case it also covers subsequent entries.
            ei += 1;
            cur_entry = entries.get(ei).copied();
        } else {
            // `e` extends strictly beyond `u_end`: emit `u`, trim `e` to `[u_end, e_end)`, advance `u`.
            if let Some(backing) = u.backing {
                push_coalesced(
                    &mut out,
                    ExtentEntry::new(u.object_id, u.page_start, u.page_count, backing),
                );
            }
            cur_entry = Some(e.slice_pages(u_end, e_end)?);
            ui += 1;
        }
    }

    // Flush any remaining existing entries after all updates.
    if let Some(e) = cur_entry {
        push_coalesced(&mut out, e);
        ei += 1;
    }
    for &e in &entries[ei..] {
        push_coalesced(&mut out, e);
    }

    Ok(out)
}

fn read_u8(buf: &[u8], cur: &mut usize) -> Result<u8, SnapshotError> {
    if *cur >= buf.len() {
        return Err(SnapshotError::InvalidExtentTree("unexpected EOF".into()));
    }
    let v = buf[*cur];
    *cur += 1;
    Ok(v)
}

fn read_u32(buf: &[u8], cur: &mut usize) -> Result<u32, SnapshotError> {
    let end = cur
        .checked_add(4)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("cursor overflow".into()))?;
    if end > buf.len() {
        return Err(SnapshotError::InvalidExtentTree("unexpected EOF".into()));
    }
    let v = u32::from_le_bytes(buf[*cur..end].try_into().expect("4 bytes"));
    *cur = end;
    Ok(v)
}

fn read_u64(buf: &[u8], cur: &mut usize) -> Result<u64, SnapshotError> {
    let end = cur
        .checked_add(8)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("cursor overflow".into()))?;
    if end > buf.len() {
        return Err(SnapshotError::InvalidExtentTree("unexpected EOF".into()));
    }
    let v = u64::from_le_bytes(buf[*cur..end].try_into().expect("8 bytes"));
    *cur = end;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use rvisor_blob::{BlobStore, MemoryStore, hash_data};

    use super::*;

    fn dummy_blob(tag: u8) -> BlobId {
        hash_data(&[tag; 64])
    }

    #[test]
    fn cow_btree_splits_reuses_and_coalesces() {
        let store = Arc::new(MemoryStore::new());
        let cfg = ExtentTreeConfig {
            max_leaf_entries: 8,
            max_internal_children: 4,
        };
        let writer = ExtentTreeWriter::new(store.as_ref(), cfg).unwrap();

        let b0 = dummy_blob(1);
        let initial: Vec<ExtentEntry> = (0..64u64)
            .map(|i| {
                ExtentEntry::new(
                    address_space_object_id(1),
                    i * 4,
                    2,
                    ExtentBacking::Blob {
                        blob_id: b0,
                        blob_offset: (i as u32) * 8192,
                        len: 8192,
                    },
                )
            })
            .collect();
        let (root0, stats0) = writer.build_from_sorted(&initial).unwrap();
        assert!(stats0.tree_height >= 2);

        // Update 1 single page in the middle of entry #20 (page 80..81):
        // splits entry [80..82) into [80..81) new + [81..82) clean!
        let b1 = dummy_blob(2);
        let (root1, stats1) = writer
            .apply_updates(
                Some(root0),
                &[ExtentUpdate::set(
                    address_space_object_id(1),
                    80,
                    1,
                    ExtentBacking::Blob {
                        blob_id: b1,
                        blob_offset: 0,
                        len: 4096,
                    },
                )],
            )
            .unwrap();
        assert_ne!(root0, root1);
        assert!(
            stats1.subtrees_reused > 0,
            "untouched subtrees must be reused without rewriting"
        );
        assert!(
            stats1.index_nodes_written <= 5,
            "single-page delta on height-3 tree (with leaf+parent split) must only rewrite O(log N) path nodes, wrote {}",
            stats1.index_nodes_written
        );

        let reader = ExtentTreeReader::new(store, root1);
        let e80 = reader
            .lookup_page(address_space_object_id(1), 80)
            .unwrap()
            .unwrap();
        assert_eq!(
            e80.backing,
            ExtentBacking::Blob {
                blob_id: b1,
                blob_offset: 0,
                len: 4096
            }
        );
        let e81 = reader
            .lookup_page(address_space_object_id(1), 81)
            .unwrap()
            .unwrap();
        assert_eq!(
            e81.backing,
            ExtentBacking::Blob {
                blob_id: b0,
                blob_offset: 20 * 8192 + 4096,
                len: 4096
            }
        );

        // Verify envelope-only ref traversal on root1 discovers children.
        let raw_root = reader.store().get(&root1).unwrap();
        let (kind, refs) = IndexEnvelope::parse_refs(&raw_root).unwrap();
        assert_eq!(kind, IndexKind::ExtentTreeNode);
        assert!(!refs.is_empty());
    }
}
