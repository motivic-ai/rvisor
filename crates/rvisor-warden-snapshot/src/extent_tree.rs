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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_protocol::JobId;

use crate::error::SnapshotError;

/// Binary magic header for a multi-object warden [`ExtentTreeNode`] payload (`"RVWT"`),
/// distinct from `rvisor_blob::EXTENT_TREE_MAGIC` (`"RVET"`).
pub const EXTENT_TREE_MAGIC: [u8; 4] = *b"RVWT";

/// Wire version for the current extent-tree node layout.
pub const EXTENT_TREE_VERSION: u16 = 2;

/// Default maximum leaf entries per [`ExtentTreeNode::Leaf`] (~2–3 KiB/node).
pub const DEFAULT_MAX_LEAF_ENTRIES: usize = 64;

/// Default maximum children per [`ExtentTreeNode::Internal`] (~3.4 KiB/node).
pub const DEFAULT_MAX_INTERNAL_CHILDREN: usize = 64;

/// Strict upper bound on persistent CoW extent-tree depth enforced on read/write
/// traversals to prevent stack overflow or infinite loops on corrupt/malicious blobs.
///
/// Even at the minimum branching factor of 4, depth 16 spans `4^16 > 4 billion` leaves.
pub const MAX_TREE_DEPTH: u32 = 16;

const NODE_KIND_LEAF: u8 = 0;
const NODE_KIND_INTERNAL: u8 = 1;

const BACKING_ZERO: u8 = 0;
const BACKING_BLOB: u8 = 1;
const BACKING_PEER: u8 = 2;

const NODE_HEADER_LEN: usize = 12;
const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Object-space namespaces packed into `object_id: u64` top 4 bits so address
/// spaces, file contents, GPU memory, and shared anonymous regions share one
/// unified extent tree cleanly.
pub const OBJECT_NS_ADDRESS_SPACE: u64 = 0u64 << 60;
pub const OBJECT_NS_FILE_CONTENT: u64 = 1u64 << 60;
pub const OBJECT_NS_GPU_MEMORY: u64 = 2u64 << 60;
pub const OBJECT_NS_SHARED_ANON: u64 = 3u64 << 60;
/// Image-root inode restored directly from the manifest's content-addressed filesystem.
pub const OBJECT_NS_IMAGE_FILE: u64 = 4u64 << 60;
pub(crate) fn is_image_file(oid: u64) -> bool {
    oid & OBJECT_NS_MASK == OBJECT_NS_IMAGE_FILE
}
pub(crate) fn image_file_inode(oid: u64) -> Option<u32> {
    if is_image_file(oid) {
        u32::try_from(oid & OBJECT_ID_MASK)
            .ok()
            .filter(|&ino| ino != 0)
    } else {
        None
    }
}
const OBJECT_NS_MASK: u64 = 0xFu64 << 60;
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

/// Build a canonical extent-tree `object_id` for a shared anonymous `MAP_SHARED` region.
#[inline]
pub const fn shared_anon_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_SHARED_ANON | (raw_id & OBJECT_ID_MASK)
}

/// Returns `true` if `oid` belongs to the [`OBJECT_NS_SHARED_ANON`] namespace.
#[inline]
pub const fn is_shared_anon_object_id(oid: u64) -> bool {
    (oid & OBJECT_NS_MASK) == OBJECT_NS_SHARED_ANON
}

/// Extract the raw shared-anonymous identifier from `oid`, or `None` if `oid` is
/// in another namespace.
#[inline]
pub const fn shared_anon_raw_id(oid: u64) -> Option<u64> {
    if is_shared_anon_object_id(oid) {
        Some(oid & OBJECT_ID_MASK)
    } else {
        None
    }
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
        job_id: JobId,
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
                    validate_backing_for_pages(entry.page_count, entry.backing)?;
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
                let mut seen_children: HashSet<BlobId> = HashSet::with_capacity(children.len());
                for child in children {
                    if let Some(pk) = prev_key
                        && child.first_key <= pk
                    {
                        return Err(SnapshotError::InvalidExtentTree(
                            "internal child keys are not strictly ascending".into(),
                        ));
                    }
                    if !seen_children.insert(child.child) {
                        return Err(SnapshotError::InvalidExtentTree(
                            "internal node contains duplicate child BlobId".into(),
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
                            let job_bytes = read_fixed::<{ JobId::WIRE_LEN }>(p, &mut cur)?;
                            let job_id = JobId::from_le_bytes(job_bytes);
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
                    validate_backing_for_pages(page_count, backing)?;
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
                let mut seen_children: HashSet<BlobId> = HashSet::with_capacity(count);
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
                    if !seen_children.insert(child) {
                        return Err(SnapshotError::InvalidExtentTree(
                            "internal node contains duplicate child BlobId".into(),
                        ));
                    }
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

        // Validate strict global sorting + non-overlap (including across leaf boundaries)
        // and coalesce adjacent compatible entries.
        let mut coalesced: Vec<ExtentEntry> = Vec::with_capacity(entries.len());
        let mut prev_bound: Option<(u64, u64)> = None;
        for &e in entries {
            if e.page_count == 0 {
                continue;
            }
            let end_page = e.end_page().ok_or_else(|| {
                SnapshotError::InvalidExtentTree("extent entry end_page overflow".into())
            })?;
            validate_backing_for_pages(e.page_count, e.backing)?;
            if let Some((prev_obj, prev_end)) = prev_bound
                && (e.object_id < prev_obj || (e.object_id == prev_obj && e.page_start < prev_end))
            {
                return Err(SnapshotError::InvalidExtentTree(
                    "build_from_sorted entries are not strictly sorted and non-overlapping".into(),
                ));
            }
            prev_bound = Some((e.object_id, end_page));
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
            let next_height = stats.tree_height.checked_add(1).ok_or_else(|| {
                SnapshotError::InvalidExtentTree("extent tree height overflow".into())
            })?;
            if next_height > MAX_TREE_DEPTH {
                return Err(SnapshotError::InvalidExtentTree(format!(
                    "extent tree height {next_height} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                )));
            }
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
            stats.tree_height = next_height;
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
        let mut ancestors = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        let (mut level, mut height_opt) = self.update_node(
            &root_id,
            &normalized,
            1,
            None,
            None,
            &mut ancestors,
            &mut stats,
        )?;

        if level.is_empty() {
            let (empty_root, bytes) = ExtentTreeNode::Leaf(Vec::new()).store_to(self.store)?;
            stats.index_nodes_written += 1;
            stats.index_bytes_written += bytes;
            stats.tree_height = 1;
            return Ok((empty_root, stats));
        }

        while level.len() > 1 {
            if let Some(h) = height_opt {
                let next_h = h.checked_add(1).ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("extent tree height overflow".into())
                })?;
                if next_h > MAX_TREE_DEPTH {
                    return Err(SnapshotError::InvalidExtentTree(format!(
                        "extent tree height {next_h} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                    )));
                }
                height_opt = Some(next_h);
            }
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
        }

        // Collapse single-child root internal nodes if deletions shrank height,
        // bounded by MAX_TREE_DEPTH and cycle checks.
        let mut final_root = level[0].child;
        let mut seen = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        loop {
            if seen.contains(&final_root) {
                return Err(SnapshotError::InvalidExtentTree(
                    "cycle detected while collapsing root".into(),
                ));
            }
            if seen.len() >= MAX_TREE_DEPTH as usize {
                return Err(SnapshotError::InvalidExtentTree(format!(
                    "root collapse exceeded MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                )));
            }
            seen.push(final_root);
            let node = ExtentTreeNode::load_from(self.store, &final_root)?;
            match node {
                ExtentTreeNode::Internal(children) if children.len() == 1 => {
                    final_root = children[0].child;
                    if let Some(h) = height_opt {
                        height_opt = Some(h.saturating_sub(1).max(1));
                    }
                }
                _ => break,
            }
        }
        stats.tree_height = match height_opt {
            Some(h) => h,
            None => measure_tree_height(self.store, final_root)?,
        };

        Ok((final_root, stats))
    }

    #[allow(clippy::too_many_arguments)]
    fn update_node(
        &self,
        node_id: &BlobId,
        updates: &[ExtentUpdate],
        depth: u32,
        lo: Option<ExtentKey>,
        hi: Option<ExtentKey>,
        ancestors: &mut Vec<BlobId>,
        stats: &mut ExtentTreeWriteStats,
    ) -> Result<(Vec<InternalChild>, Option<u32>), SnapshotError> {
        if ancestors.contains(node_id) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected in extent tree during update".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }

        let node = ExtentTreeNode::load_from(self.store, node_id)?;
        validate_node_bounds(&node, depth, lo, hi)?;

        match node {
            ExtentTreeNode::Leaf(entries) => {
                let merged = apply_updates_to_leaf(&entries, updates)?;
                if merged.is_empty() {
                    return Ok((Vec::new(), None));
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
                Ok((out, Some(1)))
            }
            ExtentTreeNode::Internal(children) => {
                if depth >= MAX_TREE_DEPTH {
                    return Err(SnapshotError::InvalidExtentTree(format!(
                        "internal node at depth {depth} would exceed MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                    )));
                }
                ancestors.push(*node_id);
                let mut new_children: Vec<InternalChild> = Vec::with_capacity(children.len());
                let mut observed_child_height: Option<u32> = None;

                for (i, child) in children.iter().enumerate() {
                    let clip_lo = if i == 0 {
                        ExtentKey::MIN
                    } else {
                        child.first_key
                    };
                    let clip_hi = children.get(i + 1).map(|next| next.first_key);
                    let child_lo = Some(child.first_key);
                    let child_hi = clip_hi;
                    let clipped = clip_updates_to_range(updates, clip_lo, clip_hi)?;
                    if clipped.is_empty() {
                        stats.subtrees_reused += 1;
                        new_children.push(*child);
                    } else {
                        let (replaced, ch_height) = self.update_node(
                            &child.child,
                            &clipped,
                            depth + 1,
                            child_lo,
                            child_hi,
                            ancestors,
                            stats,
                        )?;
                        observed_child_height = observed_child_height.max(ch_height);
                        new_children.extend(replaced);
                    }
                }
                ancestors.pop();

                if new_children.is_empty() {
                    return Ok((Vec::new(), None));
                }

                // Always wrap in Internal node(s) (even when `new_children.len() == 1`) so
                // sibling subtrees maintain strictly uniform B-tree height; single-child
                // root collapse is handled exclusively at the root in `apply_updates`.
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
                Ok((out, observed_child_height.map(|h| h.saturating_add(1))))
            }
        }
    }
}

fn measure_tree_height(store: &dyn BlobStore, root: BlobId) -> Result<u32, SnapshotError> {
    let mut depth = 1u32;
    let mut current = root;
    let mut ancestors = Vec::with_capacity(MAX_TREE_DEPTH as usize);
    loop {
        if ancestors.contains(&current) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected measuring extent tree height".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree height exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let node = ExtentTreeNode::load_from(store, &current)?;
        match node {
            ExtentTreeNode::Leaf(_) => return Ok(depth),
            ExtentTreeNode::Internal(children) => {
                ancestors.push(current);
                current = children[0].child;
                depth += 1;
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

    fn check_internal_depth(&self, depth: u32) -> Result<(), SnapshotError> {
        if depth >= MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree internal node at depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        Ok(())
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
        let mut depth = 1u32;
        let mut lo: Option<ExtentKey> = None;
        let mut hi: Option<ExtentKey> = None;
        let mut ancestors: Vec<BlobId> = Vec::with_capacity(MAX_TREE_DEPTH as usize);

        loop {
            if ancestors.contains(&current) {
                return Err(SnapshotError::InvalidExtentTree(
                    "cycle detected in extent tree".into(),
                ));
            }
            if depth > MAX_TREE_DEPTH {
                return Err(SnapshotError::InvalidExtentTree(format!(
                    "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                )));
            }
            let node = self.load_node(&current)?;
            validate_node_bounds(&node, depth, lo, hi)?;

            match node.as_ref() {
                ExtentTreeNode::Leaf(entries) => {
                    let idx = entries.partition_point(|e| {
                        e.object_id < object_id
                            || (e.object_id == object_id
                                && e.end_page().is_some_and(|end| end <= page))
                    });
                    let Some(&entry) = entries.get(idx) else {
                        return Ok(None);
                    };
                    let e_end = entry.end_page().ok_or_else(|| {
                        SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                    })?;
                    if entry.object_id == object_id && page >= entry.page_start && page < e_end {
                        return Ok(Some(entry));
                    }
                    return Ok(None);
                }
                ExtentTreeNode::Internal(children) => {
                    self.check_internal_depth(depth)?;
                    ancestors.push(current);
                    // Find rightmost child whose `first_key <= key` (defaulting to child 0).
                    let pos = children.partition_point(|c| c.first_key <= key);
                    let child_idx = pos.saturating_sub(1);
                    lo = Some(children[child_idx].first_key);
                    hi = children.get(child_idx + 1).map(|c| c.first_key);
                    current = children[child_idx].child;
                    depth += 1;
                }
            }
        }
    }

    /// Look up the first [`ExtentEntry`] in `object_id` whose range extends past `page`
    /// (`entry.end_page() > page`), returning either the entry covering `page` or the
    /// earliest entry strictly after `page` in O(log N) hops.
    pub fn next_entry_at_or_after(
        &self,
        object_id: u64,
        page: u64,
    ) -> Result<Option<ExtentEntry>, SnapshotError> {
        let mut ancestors: Vec<BlobId> = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        self.next_entry_at_or_after_inner(self.root, object_id, page, 1, None, None, &mut ancestors)
    }

    #[allow(clippy::too_many_arguments)]
    fn next_entry_at_or_after_inner(
        &self,
        node_id: BlobId,
        object_id: u64,
        page: u64,
        depth: u32,
        lo: Option<ExtentKey>,
        hi: Option<ExtentKey>,
        ancestors: &mut Vec<BlobId>,
    ) -> Result<Option<ExtentEntry>, SnapshotError> {
        if ancestors.contains(&node_id) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected in extent tree".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let node = self.load_node(&node_id)?;
        validate_node_bounds(&node, depth, lo, hi)?;

        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => {
                let idx = entries.partition_point(|e| {
                    e.object_id < object_id
                        || (e.object_id == object_id && e.end_page().is_some_and(|end| end <= page))
                });
                let Some(&entry) = entries.get(idx) else {
                    return Ok(None);
                };
                let _ = entry.end_page().ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                })?;
                if entry.object_id == object_id {
                    Ok(Some(entry))
                } else {
                    Ok(None)
                }
            }
            ExtentTreeNode::Internal(children) => {
                self.check_internal_depth(depth)?;
                ancestors.push(node_id);
                let key = ExtentKey::new(object_id, page);
                let pos = children.partition_point(|c| c.first_key <= key);
                let child_idx = pos.saturating_sub(1);
                let lo_c = Some(children[child_idx].first_key);
                let hi_c = children.get(child_idx + 1).map(|c| c.first_key);
                let res = self.next_entry_at_or_after_inner(
                    children[child_idx].child,
                    object_id,
                    page,
                    depth + 1,
                    lo_c,
                    hi_c,
                    ancestors,
                )?;
                if res.is_some() {
                    ancestors.pop();
                    return Ok(res);
                }
                let next_res = if let Some(next_child) = children.get(child_idx + 1)
                    && next_child.first_key.object_id == object_id
                {
                    let next_lo = Some(next_child.first_key);
                    let next_hi = children.get(child_idx + 2).map(|c| c.first_key);
                    self.next_entry_at_or_after_inner(
                        next_child.child,
                        object_id,
                        page,
                        depth + 1,
                        next_lo,
                        next_hi,
                        ancestors,
                    )?
                } else {
                    None
                };
                ancestors.pop();
                Ok(next_res)
            }
        }
    }

    /// Look up the rightmost [`ExtentEntry`] in `object_id` with `entry.page_start < page`
    /// in O(log N) hops.
    pub fn prev_entry_before(
        &self,
        object_id: u64,
        page: u64,
    ) -> Result<Option<ExtentEntry>, SnapshotError> {
        if page == 0 {
            return Ok(None);
        }
        let mut ancestors: Vec<BlobId> = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        self.prev_entry_before_inner(self.root, object_id, page, 1, None, None, &mut ancestors)
    }

    #[allow(clippy::too_many_arguments)]
    fn prev_entry_before_inner(
        &self,
        node_id: BlobId,
        object_id: u64,
        page: u64,
        depth: u32,
        lo: Option<ExtentKey>,
        hi: Option<ExtentKey>,
        ancestors: &mut Vec<BlobId>,
    ) -> Result<Option<ExtentEntry>, SnapshotError> {
        if ancestors.contains(&node_id) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected in extent tree".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let node = self.load_node(&node_id)?;
        validate_node_bounds(&node, depth, lo, hi)?;

        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => {
                let idx = entries.partition_point(|e| {
                    e.object_id < object_id || (e.object_id == object_id && e.page_start < page)
                });
                let Some(prev_idx) = idx.checked_sub(1) else {
                    return Ok(None);
                };
                let entry = entries[prev_idx];
                let _ = entry.end_page().ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                })?;
                if entry.object_id == object_id {
                    Ok(Some(entry))
                } else {
                    Ok(None)
                }
            }
            ExtentTreeNode::Internal(children) => {
                self.check_internal_depth(depth)?;
                ancestors.push(node_id);
                let key = ExtentKey::new(object_id, page);
                let pos = children.partition_point(|c| c.first_key < key);
                let Some(child_idx) = pos.checked_sub(1) else {
                    ancestors.pop();
                    return Ok(None);
                };
                let lo_c = Some(children[child_idx].first_key);
                let hi_c = children.get(child_idx + 1).map(|c| c.first_key);
                let res = self.prev_entry_before_inner(
                    children[child_idx].child,
                    object_id,
                    page,
                    depth + 1,
                    lo_c,
                    hi_c,
                    ancestors,
                )?;
                if res.is_some() {
                    ancestors.pop();
                    return Ok(res);
                }
                let prev_res = if let Some(prev_idx) = child_idx.checked_sub(1)
                    && children[child_idx].first_key.object_id == object_id
                {
                    let prev_lo = Some(children[prev_idx].first_key);
                    let prev_hi = Some(children[child_idx].first_key);
                    self.prev_entry_before_inner(
                        children[prev_idx].child,
                        object_id,
                        page,
                        depth + 1,
                        prev_lo,
                        prev_hi,
                        ancestors,
                    )?
                } else {
                    None
                };
                ancestors.pop();
                Ok(prev_res)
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
        let mut ancestors = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        self.collect_range_inner(
            self.root,
            object_id,
            start_page,
            end_page,
            1,
            None,
            None,
            &mut ancestors,
            &mut out,
        )?;
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_range_inner(
        &self,
        node_id: BlobId,
        object_id: u64,
        start_page: u64,
        end_page: u64,
        depth: u32,
        lo: Option<ExtentKey>,
        hi: Option<ExtentKey>,
        ancestors: &mut Vec<BlobId>,
        out: &mut Vec<ExtentEntry>,
    ) -> Result<(), SnapshotError> {
        if ancestors.contains(&node_id) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected in extent tree".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let node = self.load_node(&node_id)?;
        validate_node_bounds(&node, depth, lo, hi)?;

        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => {
                let lo_idx = entries.partition_point(|e| {
                    e.object_id < object_id
                        || (e.object_id == object_id
                            && e.end_page().is_some_and(|end| end <= start_page))
                });
                for &entry in &entries[lo_idx..] {
                    if entry.object_id > object_id
                        || (entry.object_id == object_id && entry.page_start >= end_page)
                    {
                        break;
                    }
                    let e_end = entry.end_page().ok_or_else(|| {
                        SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                    })?;
                    let ov_start = entry.page_start.max(start_page);
                    let ov_end = e_end.min(end_page);
                    if ov_start < ov_end {
                        out.push(entry.slice_pages(ov_start, ov_end)?);
                    }
                }
            }
            ExtentTreeNode::Internal(children) => {
                self.check_internal_depth(depth)?;
                ancestors.push(node_id);
                let q_start = ExtentKey::new(object_id, start_page);
                let q_end = ExtentKey::new(object_id, end_page);
                let first_idx = children
                    .partition_point(|c| c.first_key <= q_start)
                    .saturating_sub(1);
                for (offset, child) in children[first_idx..].iter().enumerate() {
                    if child.first_key >= q_end {
                        break;
                    }
                    let c_lo = Some(child.first_key);
                    let c_hi = children.get(first_idx + offset + 1).map(|c| c.first_key);
                    self.collect_range_inner(
                        child.child,
                        object_id,
                        start_page,
                        end_page,
                        depth + 1,
                        c_lo,
                        c_hi,
                        ancestors,
                        out,
                    )?;
                }
                ancestors.pop();
            }
        }
        Ok(())
    }

    /// Collect every live [`ExtentEntry`] in the tree in ascending `(object_id, page_start)` order.
    pub fn collect_all(&self) -> Result<Vec<ExtentEntry>, SnapshotError> {
        let mut out = Vec::new();
        let mut ancestors = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        self.collect_all_inner(self.root, 1, None, None, &mut ancestors, &mut out)?;
        Ok(out)
    }

    fn collect_all_inner(
        &self,
        node_id: BlobId,
        depth: u32,
        lo: Option<ExtentKey>,
        hi: Option<ExtentKey>,
        ancestors: &mut Vec<BlobId>,
        out: &mut Vec<ExtentEntry>,
    ) -> Result<(), SnapshotError> {
        if ancestors.contains(&node_id) {
            return Err(SnapshotError::InvalidExtentTree(
                "cycle detected in extent tree".into(),
            ));
        }
        if depth > MAX_TREE_DEPTH {
            return Err(SnapshotError::InvalidExtentTree(format!(
                "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let node = self.load_node(&node_id)?;
        validate_node_bounds(&node, depth, lo, hi)?;

        match node.as_ref() {
            ExtentTreeNode::Leaf(entries) => {
                out.extend_from_slice(entries);
            }
            ExtentTreeNode::Internal(children) => {
                self.check_internal_depth(depth)?;
                ancestors.push(node_id);
                for (i, child) in children.iter().enumerate() {
                    let c_lo = Some(child.first_key);
                    let c_hi = children.get(i + 1).map(|c| c.first_key);
                    self.collect_all_inner(child.child, depth + 1, c_lo, c_hi, ancestors, out)?;
                }
                ancestors.pop();
            }
        }
        Ok(())
    }

    /// Measure tree height (`1` for leaf root).
    pub fn height(&self) -> Result<u32, SnapshotError> {
        let mut depth = 1u32;
        let mut current = self.root;
        let mut lo: Option<ExtentKey> = None;
        let mut hi: Option<ExtentKey> = None;
        let mut ancestors: Vec<BlobId> = Vec::with_capacity(MAX_TREE_DEPTH as usize);
        loop {
            if ancestors.contains(&current) {
                return Err(SnapshotError::InvalidExtentTree(
                    "cycle detected in extent tree".into(),
                ));
            }
            if depth > MAX_TREE_DEPTH {
                return Err(SnapshotError::InvalidExtentTree(format!(
                    "extent tree depth {depth} exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                )));
            }
            let node = self.load_node(&current)?;
            validate_node_bounds(&node, depth, lo, hi)?;
            match node.as_ref() {
                ExtentTreeNode::Leaf(_) => {
                    return Ok(depth);
                }
                ExtentTreeNode::Internal(children) => {
                    self.check_internal_depth(depth)?;
                    ancestors.push(current);
                    lo = Some(children[0].first_key);
                    hi = children.get(1).map(|c| c.first_key);
                    current = children[0].child;
                    depth += 1;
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
        let next_page = page.checked_add(1).ok_or_else(|| {
            SnapshotError::InvalidExtentTree("read_page_bytes page index u64::MAX overflow".into())
        })?;
        let sliced = entry.slice_pages(page, next_page)?;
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
// Internal validation, chronological interval-map normalization, and clipping
// ---------------------------------------------------------------------------

fn validate_backing_for_pages(
    page_count: u32,
    backing: ExtentBacking,
) -> Result<(), SnapshotError> {
    let max_bytes = (page_count as u64)
        .checked_mul(PAGE_SIZE_U64)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("entry page_count byte overflow".into()))?;
    if (backing.byte_len() as u64) > max_bytes {
        return Err(SnapshotError::InvalidExtentTree(
            "extent backing byte length exceeds page_count * PAGE_SIZE".into(),
        ));
    }
    match backing {
        ExtentBacking::Zero { .. } => Ok(()),
        ExtentBacking::Blob {
            blob_offset, len, ..
        } => {
            if blob_offset.checked_add(len).is_none() {
                return Err(SnapshotError::InvalidExtentTree(
                    "extent blob_offset + len overflows u32".into(),
                ));
            }
            Ok(())
        }
        ExtentBacking::Peer { start_page, .. } => {
            if start_page.checked_add(page_count).is_none() {
                return Err(SnapshotError::InvalidExtentTree(
                    "extent peer start_page + page_count overflows u32".into(),
                ));
            }
            Ok(())
        }
    }
}

fn validate_node_bounds(
    node: &ExtentTreeNode,
    depth: u32,
    lo: Option<ExtentKey>,
    hi: Option<ExtentKey>,
) -> Result<(), SnapshotError> {
    match node {
        ExtentTreeNode::Leaf(entries) => {
            if entries.is_empty() {
                if depth > 1 {
                    return Err(SnapshotError::InvalidExtentTree(
                        "non-root extent tree leaf node is empty".into(),
                    ));
                }
                return Ok(());
            }
            let first = entries.first().unwrap();
            let last = entries.last().unwrap();
            if let Some(lo_k) = lo
                && first.key() < lo_k
            {
                return Err(SnapshotError::InvalidExtentTree(
                    "leaf first entry key is below parent separator".into(),
                ));
            }
            if let Some(hi_k) = hi {
                let last_end = last.end_page().ok_or_else(|| {
                    SnapshotError::InvalidExtentTree("leaf entry end_page overflow".into())
                })?;
                if last.object_id > hi_k.object_id
                    || (last.object_id == hi_k.object_id && last_end > hi_k.page_start)
                {
                    return Err(SnapshotError::InvalidExtentTree(
                        "leaf last entry extends past next sibling separator".into(),
                    ));
                }
            }
            Ok(())
        }
        ExtentTreeNode::Internal(children) => {
            let first_k = children.first().unwrap().first_key;
            let last_k = children.last().unwrap().first_key;
            if let Some(lo_k) = lo
                && first_k < lo_k
            {
                return Err(SnapshotError::InvalidExtentTree(
                    "internal first child key is below parent separator".into(),
                ));
            }
            if let Some(hi_k) = hi
                && last_k >= hi_k
            {
                return Err(SnapshotError::InvalidExtentTree(
                    "internal last child key is at or above next sibling separator".into(),
                ));
            }
            Ok(())
        }
    }
}

/// Attempt to coalesce two immediately adjacent [`ExtentUpdate`]s.
fn try_coalesce_update(prev: ExtentUpdate, next: ExtentUpdate) -> Option<ExtentUpdate> {
    if prev.object_id != next.object_id || prev.end_page()? != next.page_start {
        return None;
    }
    match (prev.backing, next.backing) {
        (None, None) => {
            let page_count = prev.page_count.checked_add(next.page_count)?;
            Some(ExtentUpdate::remove(
                prev.object_id,
                prev.page_start,
                page_count,
            ))
        }
        (Some(b1), Some(b2)) => {
            let e1 = ExtentEntry::new(prev.object_id, prev.page_start, prev.page_count, b1);
            let e2 = ExtentEntry::new(next.object_id, next.page_start, next.page_count, b2);
            let merged = e1.try_coalesce(e2)?;
            Some(ExtentUpdate::set(
                merged.object_id,
                merged.page_start,
                merged.page_count,
                merged.backing,
            ))
        }
        _ => None,
    }
}

/// Normalize updates into strictly sorted, non-overlapping updates via a
/// chronological per-object interval map: updates are applied in exact input
/// order so any later update cleanly overwrites earlier overlapping sub-ranges
/// while preserving adjacent non-overlapping remnants intact.
fn normalize_updates(updates: &[ExtentUpdate]) -> Result<Vec<ExtentUpdate>, SnapshotError> {
    let mut per_obj: BTreeMap<u64, BTreeMap<u64, ExtentUpdate>> = BTreeMap::new();

    for &u in updates {
        if u.page_count == 0 {
            continue;
        }
        let u_end = u.end_page().ok_or_else(|| {
            SnapshotError::InvalidExtentTree("ExtentUpdate end_page overflow".into())
        })?;
        if let Some(backing) = u.backing {
            validate_backing_for_pages(u.page_count, backing)?;
        }

        let obj_map = per_obj.entry(u.object_id).or_default();

        // Collect all existing intervals overlapping `[u.page_start, u_end)`.
        let mut overlapping_keys: Vec<u64> = Vec::new();
        if let Some((&prev_start, &prev_u)) = obj_map.range(..u.page_start).next_back()
            && prev_u.end_page().is_some_and(|end| end > u.page_start)
        {
            overlapping_keys.push(prev_start);
        }
        for (&k, _) in obj_map.range(u.page_start..u_end) {
            overlapping_keys.push(k);
        }

        // Remove overlapping intervals and re-insert any non-overlapping prefix/suffix remnants.
        for key in overlapping_keys {
            let old = obj_map.remove(&key).expect("collected key must exist");
            let old_end = old.end_page().expect("validated on insert");
            if old.page_start < u.page_start {
                let left = old.slice_pages(old.page_start, u.page_start)?;
                obj_map.insert(left.page_start, left);
            }
            if old_end > u_end {
                let right = old.slice_pages(u_end, old_end)?;
                obj_map.insert(right.page_start, right);
            }
        }

        obj_map.insert(u.page_start, u);
    }

    // Emit in strictly sorted `(object_id, page_start)` order, coalescing adjacent compatible runs.
    let mut resolved: Vec<ExtentUpdate> = Vec::new();
    for (_, obj_map) in per_obj {
        for (_, u) in obj_map {
            if let Some(last) = resolved.last_mut()
                && let Some(merged) = try_coalesce_update(*last, u)
            {
                *last = merged;
                continue;
            }
            resolved.push(u);
        }
    }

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
        let u_end_page = u.end_page().ok_or_else(|| {
            SnapshotError::InvalidExtentTree("ExtentUpdate end_page overflow".into())
        })?;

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
        let u_end = u.end_page().ok_or_else(|| {
            SnapshotError::InvalidExtentTree("ExtentUpdate end_page overflow".into())
        })?;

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
        let e_end = e.end_page().ok_or_else(|| {
            SnapshotError::InvalidExtentTree("ExtentEntry end_page overflow".into())
        })?;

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

fn read_fixed<const N: usize>(buf: &[u8], cur: &mut usize) -> Result<[u8; N], SnapshotError> {
    let end = cur
        .checked_add(N)
        .ok_or_else(|| SnapshotError::InvalidExtentTree("cursor overflow".into()))?;
    if end > buf.len() {
        return Err(SnapshotError::InvalidExtentTree("unexpected EOF".into()));
    }
    let arr: [u8; N] = buf[*cur..end].try_into().expect("N bytes");
    *cur = end;
    Ok(arr)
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

    #[test]
    fn next_entry_at_or_after_and_prev_entry_before_across_multilevel_tree() {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let (blob, _) = store.put_data(&vec![0x77u8; 4096]).unwrap();
        let writer = ExtentTreeWriter::new(
            store.as_ref(),
            ExtentTreeConfig {
                max_leaf_entries: 4,
                max_internal_children: 4,
            },
        )
        .unwrap();

        let mut entries = Vec::new();
        for obj in 1..=3u64 {
            let oid = address_space_object_id(obj);
            for i in 0..25u64 {
                let page_start = i * 5 + 2;
                let backing = if i % 3 == 0 {
                    ExtentBacking::Zero { len: 8192 }
                } else {
                    ExtentBacking::Blob {
                        blob_id: blob,
                        blob_offset: 0,
                        len: 4096,
                    }
                };
                let page_count = if i % 3 == 0 { 2 } else { 1 };
                entries.push(ExtentEntry::new(oid, page_start, page_count, backing));
            }
        }
        let (root, stats) = writer.build_from_sorted(&entries).unwrap();
        assert!(
            stats.tree_height >= 3,
            "expected height >= 3 tree, got {}",
            stats.tree_height
        );

        let reader = ExtentTreeReader::new(store, root);
        for obj in 0..=4u64 {
            let oid = address_space_object_id(obj);
            for page in 0..135u64 {
                let expected_next = entries
                    .iter()
                    .copied()
                    .find(|e| e.object_id == oid && e.end_page().unwrap() > page);
                let actual_next = reader.next_entry_at_or_after(oid, page).unwrap();
                assert_eq!(
                    actual_next, expected_next,
                    "next_entry_at_or_after mismatch at obj={obj}, page={page}"
                );

                let expected_prev = entries
                    .iter()
                    .rev()
                    .copied()
                    .find(|e| e.object_id == oid && e.page_start < page);
                let actual_prev = reader.prev_entry_before(oid, page).unwrap();
                assert_eq!(
                    actual_prev, expected_prev,
                    "prev_entry_before mismatch at obj={obj}, page={page}"
                );
            }
        }
    }
}
