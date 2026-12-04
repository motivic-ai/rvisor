//! Copy-on-write volume tree stored as [`IndexKind::VolumeTreeNode`] index blobs.
//!
//! Every live data [`BlobId`] referenced by a volume inode is placed inside the enclosing
//! [`IndexEnvelope`]'s `refs` list, and every shard node [`BlobId`] is placed inside the root
//! [`IndexEnvelope`]'s `refs` list. Garbage collection and evacuation therefore discover 100%
//! of live volume blobs from envelope headers alone (`IndexEnvelope::parse_refs`) without
//! parsing opaque payloads.
//!
//! Inodes are partitioned into fixed-fanout shards (`inode_id / TREE_SHARD_FANOUT`). Flushing
//! dirty mutations re-encodes only modified shards and builds a new root node reusing all
//! unchanged shard [`BlobId`]s via copy-on-write.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rvisor_blob::{BlobSlice, BlobStore, IndexEnvelope, IndexKind};
use rvisor_protocol::{BlobId, WireError};

use crate::error::VolumeError;
use crate::proto::{
    BinReader, BinWriter, Extent, ExtentBacking, InodeAttr, InodeId, VolumeId, decode_external_ref,
    decode_inode_attr, encode_external_ref, encode_inode_attr,
};

/// Number of inode slots grouped into each copy-on-write shard `VolumeTreeNode`.
pub const TREE_SHARD_FANOUT: u64 = 64;

/// Binary payload format version for `VolumeTreeNode` payloads.
pub const VOLUME_TREE_PAYLOAD_VERSION: u16 = 2;

const NODE_KIND_ROOT: u8 = 1;
const NODE_KIND_SHARD: u8 = 2;

/// Return the CoW shard identifier owning `inode`.
#[inline]
pub const fn shard_for_inode(inode: InodeId) -> u64 {
    inode / TREE_SHARD_FANOUT
}

/// Complete committed state of a single inode stored inside the CoW volume tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeInode {
    pub attr: InodeAttr,
    /// Directory child entries (`name -> child_inode`), empty for non-directories.
    pub entries: BTreeMap<String, InodeId>,
    /// Non-overlapping 4 KiB-aligned file extents keyed by `file_offset`.
    pub extents: BTreeMap<u64, Extent>,
}

/// Materialized snapshot of an entire committed volume tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeTreeSnapshot {
    pub volume_id: VolumeId,
    pub next_inode: InodeId,
    pub log_index: u64,
    pub inodes: BTreeMap<InodeId, TreeInode>,
}

/// Incremental copy-on-write tree handle tracking persisted shard blobs and the committed root.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CowVolumeTree {
    /// Persisted `NODE_KIND_SHARD` [`IndexKind::VolumeTreeNode`] blobs keyed by `shard_id`.
    pub shard_blobs: BTreeMap<u64, BlobId>,
    /// Current committed `NODE_KIND_ROOT` [`IndexKind::VolumeTreeNode`] blob.
    pub committed_root: BlobId,
    /// Log index at which `committed_root` was written.
    pub committed_log_index: u64,
}

impl CowVolumeTree {
    /// Flush only `dirty_shards` into new shard [`IndexKind::VolumeTreeNode`] blobs and emit
    /// a new root [`IndexKind::VolumeTreeNode`] reusing all unchanged shards copy-on-write.
    ///
    /// When `dirty_shards` is empty and `committed_root` is already at `log_index`, returns the
    /// existing `committed_root` in O(1) without writing any blobs.
    pub fn flush_dirty(
        &mut self,
        store: &dyn BlobStore,
        volume_id: VolumeId,
        next_inode: InodeId,
        log_index: u64,
        inodes: &BTreeMap<InodeId, TreeInode>,
        dirty_shards: &BTreeSet<u64>,
    ) -> Result<BlobId, VolumeError> {
        if dirty_shards.is_empty()
            && !self.committed_root.is_zero()
            && self.committed_log_index == log_index
        {
            return Ok(self.committed_root);
        }

        for &shard_id in dirty_shards {
            let start = shard_id.saturating_mul(TREE_SHARD_FANOUT);
            let end = start.saturating_add(TREE_SHARD_FANOUT);
            let shard_inodes: Vec<&TreeInode> =
                inodes.range(start..end).map(|(_, node)| node).collect();

            if shard_inodes.is_empty() {
                self.shard_blobs.remove(&shard_id);
            } else {
                let env = encode_shard_envelope(shard_id, &shard_inodes)?;
                let (shard_blob_id, _) = store.put_index(&env)?;
                self.shard_blobs.insert(shard_id, shard_blob_id);
            }
        }

        let root_env = encode_root_envelope(volume_id, next_inode, log_index, &self.shard_blobs)?;
        let (root_blob_id, _) = store.put_index(&root_env)?;
        self.committed_root = root_blob_id;
        self.committed_log_index = log_index;
        Ok(root_blob_id)
    }

    /// Persist an entire [`VolumeTreeSnapshot`] from scratch, returning its root blob ID and
    /// populated [`CowVolumeTree`] handle.
    pub fn store_full(
        store: &dyn BlobStore,
        snapshot: &VolumeTreeSnapshot,
    ) -> Result<(BlobId, Self), VolumeError> {
        let mut tree = Self::default();
        let dirty_shards: BTreeSet<u64> = snapshot
            .inodes
            .keys()
            .map(|&ino| shard_for_inode(ino))
            .collect();
        let root = tree.flush_dirty(
            store,
            snapshot.volume_id,
            snapshot.next_inode,
            snapshot.log_index,
            &snapshot.inodes,
            &dirty_shards,
        )?;
        Ok((root, tree))
    }
}

impl VolumeTreeSnapshot {
    /// Load and verify a complete volume tree from its `NODE_KIND_ROOT` [`IndexKind::VolumeTreeNode`]
    /// index blob in `store`, returning both the reconstructed snapshot and its [`CowVolumeTree`].
    pub fn load(
        store: &dyn BlobStore,
        root_blob: BlobId,
    ) -> Result<(Self, CowVolumeTree), VolumeError> {
        let root_env = store.get_index(&root_blob)?;
        if root_env.kind != IndexKind::VolumeTreeNode {
            return Err(VolumeError::InvalidArgument(format!(
                "expected IndexKind::VolumeTreeNode root, got {:?}",
                root_env.kind
            )));
        }

        let mut r = BinReader::new(&root_env.payload);
        let version = r.get_u16()?;
        if version != VOLUME_TREE_PAYLOAD_VERSION {
            return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
        }
        let node_kind = r.get_u8()?;
        if node_kind != NODE_KIND_ROOT {
            return Err(VolumeError::Wire(WireError::InvalidDiscriminant {
                field: "volume_tree.node_kind",
                value: u64::from(node_kind),
            }));
        }
        let volume_id = r.get_u64()?;
        let next_inode = r.get_u64()?;
        let log_index = r.get_u64()?;
        let shard_count = r.get_len(12)?;

        let mut shard_blobs = BTreeMap::new();
        let mut inodes = BTreeMap::new();
        for _ in 0..shard_count {
            let shard_id = r.get_u64()?;
            let ref_idx = r.get_u32()? as usize;
            let shard_blob = *root_env.refs.get(ref_idx).ok_or_else(|| {
                VolumeError::InvalidArgument(format!(
                    "root tree shard ref_index {ref_idx} out of bounds (refs.len() == {})",
                    root_env.refs.len()
                ))
            })?;
            shard_blobs.insert(shard_id, shard_blob);
            decode_shard_into(store, shard_blob, shard_id, &mut inodes)?;
        }
        r.finish()?;

        let snapshot = Self {
            volume_id,
            next_inode,
            log_index,
            inodes,
        };
        let cow = CowVolumeTree {
            shard_blobs,
            committed_root: root_blob,
            committed_log_index: log_index,
        };
        Ok((snapshot, cow))
    }

    /// Persist this snapshot to `store` as CoW `VolumeTreeNode` index blobs.
    pub fn store(&self, store: &dyn BlobStore) -> Result<(BlobId, CowVolumeTree), VolumeError> {
        CowVolumeTree::store_full(store, self)
    }
}

fn encode_root_envelope(
    volume_id: VolumeId,
    next_inode: InodeId,
    log_index: u64,
    shard_blobs: &BTreeMap<u64, BlobId>,
) -> Result<IndexEnvelope, VolumeError> {
    let mut refs = Vec::with_capacity(shard_blobs.len());
    let mut w = BinWriter::new();
    w.put_u16(VOLUME_TREE_PAYLOAD_VERSION);
    w.put_u8(NODE_KIND_ROOT);
    w.put_u64(volume_id);
    w.put_u64(next_inode);
    w.put_u64(log_index);
    w.put_len(shard_blobs.len())?;
    for (&shard_id, &blob_id) in shard_blobs {
        let ref_idx = u32::try_from(refs.len()).map_err(|_| {
            VolumeError::InvalidArgument("volume tree shard count exceeds u32".into())
        })?;
        refs.push(blob_id);
        w.put_u64(shard_id);
        w.put_u32(ref_idx);
    }
    Ok(IndexEnvelope::new(
        IndexKind::VolumeTreeNode,
        refs,
        w.into_vec(),
    ))
}

fn encode_shard_envelope(
    shard_id: u64,
    inodes: &[&TreeInode],
) -> Result<IndexEnvelope, VolumeError> {
    let mut refs: Vec<BlobId> = Vec::new();
    let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
    let mut w = BinWriter::new();

    w.put_u16(VOLUME_TREE_PAYLOAD_VERSION);
    w.put_u8(NODE_KIND_SHARD);
    w.put_u64(shard_id);
    w.put_len(inodes.len())?;

    for inode in inodes {
        encode_inode_attr(&mut w, &inode.attr)?;

        w.put_len(inode.entries.len())?;
        for (name, &child_ino) in &inode.entries {
            w.put_str(name)?;
            w.put_u64(child_ino);
        }

        w.put_len(inode.extents.len())?;
        for extent in inode.extents.values() {
            w.put_u64(extent.file_offset);
            w.put_u64(extent.len);
            w.put_u64(extent.version);
            match &extent.backing {
                ExtentBacking::Blob(slice) => {
                    let ref_idx = if let Some(&idx) = ref_map.get(&slice.blob_id) {
                        idx
                    } else {
                        let idx = u32::try_from(refs.len()).map_err(|_| {
                            VolumeError::InvalidArgument(
                                "volume tree shard blob ref count exceeds u32".into(),
                            )
                        })?;
                        refs.push(slice.blob_id);
                        ref_map.insert(slice.blob_id, idx);
                        idx
                    };
                    w.put_u8(1);
                    w.put_u32(ref_idx);
                    w.put_u32(slice.offset);
                    w.put_u32(slice.len);
                }
                ExtentBacking::External(ext) => {
                    w.put_u8(2);
                    encode_external_ref(&mut w, ext)?;
                }
            }
        }
    }

    Ok(IndexEnvelope::new(
        IndexKind::VolumeTreeNode,
        refs,
        w.into_vec(),
    ))
}

fn decode_shard_into(
    store: &dyn BlobStore,
    shard_blob: BlobId,
    expected_shard_id: u64,
    out: &mut BTreeMap<InodeId, TreeInode>,
) -> Result<(), VolumeError> {
    let env = store.get_index(&shard_blob)?;
    if env.kind != IndexKind::VolumeTreeNode {
        return Err(VolumeError::InvalidArgument(format!(
            "expected IndexKind::VolumeTreeNode shard, got {:?}",
            env.kind
        )));
    }

    let mut r = BinReader::new(&env.payload);
    let version = r.get_u16()?;
    if version != VOLUME_TREE_PAYLOAD_VERSION {
        return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
    }
    let node_kind = r.get_u8()?;
    if node_kind != NODE_KIND_SHARD {
        return Err(VolumeError::Wire(WireError::InvalidDiscriminant {
            field: "volume_tree.node_kind",
            value: u64::from(node_kind),
        }));
    }
    let shard_id = r.get_u64()?;
    if shard_id != expected_shard_id {
        return Err(VolumeError::InvalidArgument(format!(
            "volume tree shard mismatch: expected {expected_shard_id}, got {shard_id}"
        )));
    }

    let inode_count = r.get_len(40)?;
    for _ in 0..inode_count {
        let attr = decode_inode_attr(&mut r)?;
        if shard_for_inode(attr.inode) != shard_id {
            return Err(VolumeError::InvalidArgument(format!(
                "inode {} does not belong to shard {shard_id}",
                attr.inode
            )));
        }

        let entry_count = r.get_len(12)?;
        let mut entries = BTreeMap::new();
        for _ in 0..entry_count {
            let name = r.get_string()?;
            let child_ino = r.get_u64()?;
            entries.insert(name, child_ino);
        }

        let extent_count = r.get_len(25)?;
        let mut extents = BTreeMap::new();
        for _ in 0..extent_count {
            let file_offset = r.get_u64()?;
            let len = r.get_u64()?;
            let version = r.get_u64()?;
            let backing = match r.get_u8()? {
                1 => {
                    let ref_idx = r.get_u32()? as usize;
                    let blob_id = *env.refs.get(ref_idx).ok_or_else(|| {
                        VolumeError::InvalidArgument(format!(
                            "shard extent ref_index {ref_idx} out of bounds (refs.len() == {})",
                            env.refs.len()
                        ))
                    })?;
                    let offset = r.get_u32()?;
                    let slice_len = r.get_u32()?;
                    ExtentBacking::Blob(BlobSlice {
                        blob_id,
                        offset,
                        len: slice_len,
                    })
                }
                2 => ExtentBacking::External(decode_external_ref(&mut r)?),
                v => {
                    return Err(VolumeError::Wire(WireError::InvalidDiscriminant {
                        field: "volume_tree.extent_backing",
                        value: u64::from(v),
                    }));
                }
            };
            extents.insert(
                file_offset,
                Extent {
                    file_offset,
                    len,
                    backing,
                    version,
                },
            );
        }

        let ino = attr.inode;
        out.insert(
            ino,
            TreeInode {
                attr,
                entries,
                extents,
            },
        );
    }

    r.finish()?;
    Ok(())
}

/// Walk all blobs reachable from `root_index_blobs` + `unflushed_tail_blobs` using ONLY
/// [`IndexEnvelope::parse_refs`] headers (never parsing opaque payloads), matching registry GC.
pub fn walk_reachable_blobs(
    store: &dyn BlobStore,
    root_index_blobs: &[BlobId],
    unflushed_tail_blobs: &[BlobId],
) -> Result<BTreeSet<BlobId>, VolumeError> {
    let mut visited = BTreeSet::new();
    let mut stack: Vec<BlobId> =
        Vec::with_capacity(root_index_blobs.len() + unflushed_tail_blobs.len());

    for &id in root_index_blobs.iter().chain(unflushed_tail_blobs.iter()) {
        if !id.is_zero() && visited.insert(id) {
            stack.push(id);
        }
    }

    while let Some(id) = stack.pop() {
        if !id.tag.is_index() {
            continue;
        }
        let raw = store.get_verified(&id)?;
        let (_kind, refs) = IndexEnvelope::parse_refs(&raw)?;
        for child in refs {
            if !child.is_zero() && visited.insert(child) {
                stack.push(child);
            }
        }
    }

    Ok(visited)
}

#[cfg(test)]
#[path = "tree_test.rs"]
mod tests;
