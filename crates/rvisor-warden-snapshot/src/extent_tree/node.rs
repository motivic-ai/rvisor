use std::collections::{HashMap, HashSet};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind};
use rvisor_protocol::JobId;

use super::{EXTENT_TREE_MAGIC, EXTENT_TREE_VERSION, ExtentKey, PAGE_SIZE_U64};
use crate::error::SnapshotError;

const NODE_KIND_LEAF: u8 = 0;
const NODE_KIND_INTERNAL: u8 = 1;

const BACKING_ZERO: u8 = 0;
const BACKING_BLOB: u8 = 1;
const BACKING_PEER: u8 = 2;

const NODE_HEADER_LEN: usize = 12;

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

    pub(super) fn slice_pages(self, sub_start: u64, sub_end: u64) -> Result<Self, SnapshotError> {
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

pub(super) fn validate_backing_for_pages(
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

pub(super) fn validate_node_bounds(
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
