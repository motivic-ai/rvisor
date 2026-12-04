//! Inode-addressed changes to a base `RVIM` image ([`ImageDelta`]) and [`commit_image_delta`],
//! which keeps every base inode id, copies untouched index rows as they are and stores only the
//! bytes the delta brings.
//!
//! Unlike [`crate::ImageOverlay`] (path operations replayed in order), a delta names inodes, so a
//! file system that tracks its changes per inode (an `ExtentFs` overlay) maps onto it directly:
//! renames, hardlinks and a deleted-then-recreated path need no ordering.

use std::collections::{BTreeMap, HashMap};

use rvisor_blob::{BlobId, BlobStore, ExtentPacker};

use crate::error::ImageError;
use crate::format::{
    ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageXattr, InodeKind,
    XATTR_SECURITY_CAPABILITY,
};
use crate::ingest::{IngestOptions, StoreRef};
use crate::overlay::{
    OverlayCommitResult, OverlayExtentPatch, OverlayNodeMeta, OverlayPatchData, PendingSliceSource,
    TaggedExtent, record_written_slice, slices_to_tagged_extents, splice_extents, stage_new_bytes,
    validate_patches, verify_extent_bounds,
};
use crate::reader::{ImageReader, ResolvedExtent};

/// An inode of the base image, or the `n`th inode the delta creates.
#[derive(Copy, Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DeltaNode {
    Base(ImageInodeId),
    New(u32),
}

/// What an inode of an [`ImageDelta`] holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeltaContent {
    /// The base inode's data, entries or target as they are (base inodes only).
    Unchanged,
    /// A directory; its entries are set with [`ImageDelta::link`].
    Directory,
    /// A regular file of `size` bytes: `patches` (later ones win) over the base inode's extents,
    /// or over nothing for a new inode.
    File {
        size: u64,
        patches: Vec<OverlayExtentPatch>,
    },
    Symlink(Vec<u8>),
    Special {
        kind: InodeKind,
        major: u32,
        minor: u32,
    },
}

/// Metadata and content of one changed or new inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeltaInode {
    pub meta: OverlayNodeMeta,
    pub content: DeltaContent,
}

/// Per-inode changes to a base image. Inodes no directory entry reaches after the delta are
/// dropped, and link counts are recounted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageDelta {
    inodes: BTreeMap<DeltaNode, DeltaInode>,
    entries: BTreeMap<(DeltaNode, Vec<u8>), Option<DeltaNode>>,
}

impl ImageDelta {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.inodes.is_empty() && self.entries.is_empty()
    }

    /// Set the metadata and content of `node` (required for every `New` node a link names).
    pub fn set_inode(&mut self, node: DeltaNode, inode: DeltaInode) -> &mut Self {
        self.inodes.insert(node, inode);
        self
    }

    /// Point entry `name` of directory `dir` at `child`, replacing any entry of that name.
    pub fn link(&mut self, dir: DeltaNode, name: &[u8], child: DeltaNode) -> &mut Self {
        self.entries.insert((dir, name.to_vec()), Some(child));
        self
    }

    /// Remove entry `name` of directory `dir`.
    pub fn unlink(&mut self, dir: DeltaNode, name: &[u8]) -> &mut Self {
        self.entries.insert((dir, name.to_vec()), None);
        self
    }
}

fn invalid(msg: String) -> ImageError {
    ImageError::InvalidFormat(msg)
}

fn content_kind(content: &DeltaContent) -> Result<Option<InodeKind>, ImageError> {
    match content {
        DeltaContent::Unchanged => Ok(None),
        DeltaContent::Directory => Ok(Some(InodeKind::Directory)),
        DeltaContent::File { .. } => Ok(Some(InodeKind::Regular)),
        DeltaContent::Symlink(_) => Ok(Some(InodeKind::Symlink)),
        DeltaContent::Special { kind, .. } => match kind {
            InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo => Ok(Some(*kind)),
            _ => Err(invalid(format!(
                "DeltaContent::Special requires CharDevice, BlockDevice, or Fifo, got {kind:?}"
            ))),
        },
    }
}

fn validate_name(name: &[u8]) -> Result<(), ImageError> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(ImageError::InvalidPath(format!(
            "invalid delta entry name {:?}",
            String::from_utf8_lossy(name)
        )));
    }
    Ok(())
}

/// Apply `delta` to `base` and store the result in `store`. An empty delta returns `base` itself.
///
/// New inodes follow the base rows. Unlinks compact the reachable rows and
/// renumber surviving inodes. Only `Bytes` patches write file data.
pub fn commit_image_delta<S: BlobStore + ?Sized>(
    store: &S,
    base: &ImageReader,
    delta: &ImageDelta,
    opts: &IngestOptions,
) -> Result<OverlayCommitResult, ImageError> {
    Ok(commit_delta_with_inode_map(store, base, delta, opts)?.0)
}

/// Inode identities after applying a delta, including compaction following unlinks.
pub struct DeltaInodeMap {
    base_count: usize,
    new_slots: HashMap<u32, usize>,
    compacted: Vec<u32>,
}

impl DeltaInodeMap {
    pub fn lookup(&self, node: DeltaNode) -> Option<ImageInodeId> {
        let slot = match node {
            DeltaNode::Base(i) if i.0 as usize <= self.base_count => {
                usize::try_from(i.0.checked_sub(1)?).ok()?
            }
            DeltaNode::Base(_) => return None,
            DeltaNode::New(k) => *self.new_slots.get(&k)?,
        };
        let id = if self.compacted.is_empty() {
            u32::try_from(slot + 1).ok()?
        } else {
            *self.compacted.get(slot)?
        };
        (id != 0).then_some(ImageInodeId(id))
    }
}

/// Like [`commit_image_delta`], also returning the exported identity of each reachable inode.
pub fn commit_delta_with_inode_map<S: BlobStore + ?Sized>(
    store: &S,
    base: &ImageReader,
    delta: &ImageDelta,
    opts: &IngestOptions,
) -> Result<(OverlayCommitResult, DeltaInodeMap), ImageError> {
    let index = base.index();
    if delta.is_empty() {
        return Ok((
            OverlayCommitResult {
                image_id: base.image_id(),
                reader: base.clone(),
                data_blobs_written: 0,
                data_bytes_written: 0,
                reused_base_extents: index.extents.len(),
            },
            DeltaInodeMap {
                base_count: index.inodes.len(),
                new_slots: HashMap::new(),
                compacted: Vec::new(),
            },
        ));
    }
    opts.validate()?;

    // 1. Inode rows: base rows as they are, then one row per new inode.
    let n_base = index.inodes.len();
    let mut new_slot: HashMap<u32, usize> = HashMap::new();
    for node in delta.inodes.keys() {
        if let DeltaNode::New(k) = *node {
            new_slot.insert(k, n_base + new_slot.len());
        }
    }
    let slot = |node: DeltaNode| -> Result<usize, ImageError> {
        match node {
            DeltaNode::Base(id) if id.0 >= 1 && (id.0 as usize) <= n_base => Ok(id.0 as usize - 1),
            DeltaNode::Base(id) => Err(invalid(format!("delta names missing base inode {id}"))),
            DeltaNode::New(k) => new_slot
                .get(&k)
                .copied()
                .ok_or_else(|| invalid(format!("delta new inode {k} has no definition"))),
        }
    };
    let total = n_base + new_slot.len();
    u32::try_from(total).map_err(|_| invalid("inode count exceeds u32".into()))?;

    let mut inodes: Vec<ImageInode> = index.inodes.clone();
    inodes.resize(total, index.inodes[0]);
    let mut defs: Vec<Option<&DeltaInode>> = vec![None; total];
    for (&node, def) in &delta.inodes {
        def.meta_valid()?;
        let i = slot(node)?;
        let kind = match (node, content_kind(&def.content)?) {
            (DeltaNode::Base(_), None) => inodes[i].kind,
            (DeltaNode::Base(id), Some(k)) if k != inodes[i].kind => {
                return Err(invalid(format!(
                    "delta changes base inode {id} from {:?} to {k:?}",
                    inodes[i].kind
                )));
            }
            (_, Some(k)) => k,
            (DeltaNode::New(k), None) => {
                return Err(invalid(format!("new inode {k} cannot be `Unchanged`")));
            }
        };
        let (major, minor) = match def.content {
            DeltaContent::Special { major, minor, .. }
                if matches!(kind, InodeKind::CharDevice | InodeKind::BlockDevice) =>
            {
                (major, minor)
            }
            DeltaContent::Unchanged => (inodes[i].rdev_major, inodes[i].rdev_minor),
            _ => (0, 0),
        };
        let row = &mut inodes[i];
        *row = ImageInode {
            id: ImageInodeId(i as u32 + 1),
            kind,
            mode: def.meta.mode & crate::format::MODE_PERM_MASK,
            uid: def.meta.uid,
            gid: def.meta.gid,
            size: row.size,
            mtime_sec: def.meta.mtime_sec,
            mtime_nsec: def.meta.mtime_nsec,
            nlink: row.nlink,
            rdev_major: major,
            rdev_minor: minor,
            data_start: row.data_start,
            data_len: row.data_len,
        };
        defs[i] = Some(def);
    }

    // 2. Final entries of every directory the delta edits.
    let pool = &index.string_pool;
    let base_entries = |i: usize| -> &[ImageDirent] {
        let ino = &index.inodes[i];
        let s = ino.data_start as usize;
        &index.dirents[s..s + ino.data_len as usize]
    };
    let mut edited: HashMap<usize, BTreeMap<Vec<u8>, usize>> = HashMap::new();
    for ((dir, name), child) in &delta.entries {
        validate_name(name)?;
        let d = slot(*dir)?;
        if inodes[d].kind != InodeKind::Directory {
            return Err(invalid(format!(
                "delta edits entries of non-directory {dir:?}"
            )));
        }
        let list = edited.entry(d).or_insert_with(|| {
            if d >= n_base {
                BTreeMap::new()
            } else {
                base_entries(d)
                    .iter()
                    .map(|e| {
                        let s = e.name_offset as usize;
                        (
                            pool[s..s + e.name_len as usize].to_vec(),
                            e.child.0 as usize - 1,
                        )
                    })
                    .collect()
            }
        });
        match child {
            Some(c) => list.insert(name.clone(), slot(*c)?),
            None => list.remove(name),
        };
    }

    // 3. Reachability from the root and exact link counts.
    let mut reached = vec![false; total];
    let mut nlink = vec![0u32; total];
    reached[0] = true;
    nlink[0] = 2;
    let mut stack = vec![0usize];
    let mut children: Vec<usize> = Vec::new();
    while let Some(d) = stack.pop() {
        children.clear();
        match edited.get(&d) {
            Some(list) => children.extend(list.values().copied()),
            None if d < n_base => {
                children.extend(base_entries(d).iter().map(|e| e.child.0 as usize - 1));
            }
            None => {}
        }
        for &c in &children {
            let overflow = || invalid("nlink overflow".into());
            if inodes[c].kind == InodeKind::Directory {
                if reached[c] {
                    return Err(invalid(format!(
                        "directory inode {} is linked more than once or is the root",
                        c + 1
                    )));
                }
                nlink[d] = nlink[d].checked_add(1).ok_or_else(overflow)?;
                nlink[c] = 2;
                stack.push(c);
            } else {
                nlink[c] = nlink[c].checked_add(1).ok_or_else(overflow)?;
            }
            reached[c] = true;
        }
    }

    // 4. Store the new bytes of reachable files.
    let store_ref = StoreRef(store);
    let mut packer = ExtentPacker::new(&store_ref, opts.blob_cap)?;
    let pack_limit = opts
        .small_file_threshold
        .min(opts.blob_cap.saturating_sub(1));
    let mut small_dedupe = HashMap::new();
    let mut split_dedupe = HashMap::new();
    let mut written: HashMap<BlobId, u64> = HashMap::new();
    let mut external: HashMap<BlobId, u64> = HashMap::new();
    let mut staged: HashMap<(usize, usize), PendingSliceSource> = HashMap::new();
    for i in 0..total {
        let Some(DeltaInode {
            content: DeltaContent::File { size, patches },
            ..
        }) = defs[i]
        else {
            continue;
        };
        if !reached[i] {
            continue;
        }
        validate_patches(*size, patches, &mut external)?;
        for (p, patch) in patches.iter().enumerate() {
            if let OverlayPatchData::Bytes(bytes) = &patch.data
                && !bytes.is_empty()
            {
                let src = stage_new_bytes(
                    &store_ref,
                    bytes,
                    opts,
                    pack_limit,
                    &mut packer,
                    &mut small_dedupe,
                    &mut split_dedupe,
                    &mut written,
                )?;
                staged.insert((i, p), src);
            }
        }
    }
    let packed = packer.finish()?;
    for s in packed.iter().flatten() {
        record_written_slice(&mut written, *s);
    }
    verify_extent_bounds(store, &external)?;

    // 5. Emit the tables. Base refs keep their order; refs nothing uses any more are dropped.
    let n_refs = index.refs.len();
    let mut new_refs: Vec<BlobId> = Vec::new();
    let mut blob_to_ref_ix: HashMap<BlobId, u32> = HashMap::with_capacity(n_refs);
    for (i, &id) in index.refs.iter().enumerate() {
        blob_to_ref_ix.entry(id).or_insert(i as u32);
    }
    let mut ref_of = |id: BlobId| -> u32 {
        *blob_to_ref_ix.entry(id).or_insert_with(|| {
            new_refs.push(id);
            (n_refs + new_refs.len() - 1) as u32
        })
    };
    let mut string_pool = pool.clone();
    let mut dirents: Vec<ImageDirent> = Vec::with_capacity(index.dirents.len());
    let mut extents: Vec<ImageExtent> = Vec::with_capacity(index.extents.len());
    let mut reused_base_extents = 0usize;
    let kinds: Vec<InodeKind> = inodes.iter().map(|r| r.kind).collect();

    for i in 0..total {
        if !reached[i] {
            let row = &mut inodes[i];
            row.size = 0;
            row.nlink = 0;
            row.data_start = 0;
            row.data_len = 0;
            continue;
        }
        inodes[i].nlink = nlink[i];
        let def = defs[i];
        match kinds[i] {
            InodeKind::Directory => {
                let start = count(dirents.len(), "dirent_count")?;
                match edited.get(&i) {
                    Some(list) => {
                        let base_names: HashMap<&[u8], u32> = if i < n_base {
                            base_entries(i)
                                .iter()
                                .map(|e| {
                                    let s = e.name_offset as usize;
                                    (&pool[s..s + e.name_len as usize], e.name_offset)
                                })
                                .collect()
                        } else {
                            HashMap::new()
                        };
                        for (name, &c) in list {
                            let name_offset = match base_names.get(name.as_slice()) {
                                Some(&off) => off,
                                None => push_bytes(&mut string_pool, name)?.0,
                            };
                            dirents.push(ImageDirent {
                                name_offset,
                                name_len: name.len() as u32,
                                child: ImageInodeId(c as u32 + 1),
                                kind: kinds[c],
                            });
                        }
                    }
                    None if i < n_base => dirents.extend_from_slice(base_entries(i)),
                    None => {}
                }
                let row = &mut inodes[i];
                row.size = 0;
                row.data_start = start;
                row.data_len = count(dirents.len(), "dirent_count")? - start;
            }
            InodeKind::Regular => {
                let start = count(extents.len(), "extent_count")?;
                let base_exts: Vec<TaggedExtent> = if i < n_base {
                    let b = &index.inodes[i];
                    let s = b.data_start as usize;
                    index.extents[s..s + b.data_len as usize]
                        .iter()
                        .map(|e| TaggedExtent {
                            ext: ResolvedExtent {
                                file_offset: e.file_offset,
                                blob_id: index.refs[e.ref_index as usize],
                                blob_offset: e.blob_offset,
                                len: e.len,
                            },
                            from_base: true,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let (size, exts) = match def.map(|d| &d.content) {
                    Some(DeltaContent::File { size, patches }) => {
                        let mut ranges = Vec::with_capacity(patches.len());
                        for (p, patch) in patches.iter().enumerate() {
                            let (s, e) = (patch.file_offset, patch.file_offset + patch.len());
                            if s >= e {
                                continue;
                            }
                            let repl = match &patch.data {
                                OverlayPatchData::Bytes(_) => {
                                    let slices = match &staged[&(i, p)] {
                                        PendingSliceSource::PackedRun(r) => &packed[*r],
                                        PendingSliceSource::Split(v) => v,
                                    };
                                    slices_to_tagged_extents(s, slices)
                                }
                                OverlayPatchData::Extent {
                                    blob_id,
                                    blob_offset,
                                    len,
                                } => vec![TaggedExtent {
                                    ext: ResolvedExtent {
                                        file_offset: s,
                                        blob_id: *blob_id,
                                        blob_offset: *blob_offset,
                                        len: *len,
                                    },
                                    from_base: false,
                                }],
                                OverlayPatchData::Zero(_) => Vec::new(),
                            };
                            ranges.push((s, e, repl));
                        }
                        let spliced = if ranges.windows(2).all(|w| w[0].1 <= w[1].0) {
                            splice_extents(&base_exts, *size, &ranges)
                        } else {
                            let mut cur = base_exts;
                            for r in ranges {
                                cur = splice_extents(&cur, *size, &[r]);
                            }
                            cur
                        };
                        (*size, spliced)
                    }
                    _ => (index.inodes[i].size, base_exts),
                };
                for te in exts {
                    if te.from_base {
                        reused_base_extents += 1;
                    }
                    extents.push(ImageExtent {
                        file_offset: te.ext.file_offset,
                        ref_index: ref_of(te.ext.blob_id),
                        blob_offset: te.ext.blob_offset,
                        len: te.ext.len,
                    });
                }
                let row = &mut inodes[i];
                row.size = size;
                row.data_start = start;
                row.data_len = count(extents.len(), "extent_count")? - start;
            }
            InodeKind::Symlink => {
                if let Some(DeltaContent::Symlink(target)) = def.map(|d| &d.content) {
                    if target.is_empty() || target.contains(&0) {
                        return Err(ImageError::InvalidPath(
                            "symlink target must be non-empty and NUL-free".into(),
                        ));
                    }
                    let (off, len) = push_bytes(&mut string_pool, target)?;
                    let row = &mut inodes[i];
                    row.size = u64::from(len);
                    row.data_start = off;
                    row.data_len = len;
                }
            }
            InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo => {
                let row = &mut inodes[i];
                row.size = 0;
                row.data_start = 0;
                row.data_len = 0;
            }
        }
    }

    // 6. Compact refs: drop base refs no extent uses, keep the order of the rest.
    let mut used = vec![false; n_refs + new_refs.len()];
    for e in &extents {
        used[e.ref_index as usize] = true;
    }
    let mut remap = vec![0u32; used.len()];
    let mut refs: Vec<BlobId> = Vec::with_capacity(used.len());
    for (r, id) in index.refs.iter().chain(&new_refs).enumerate() {
        if used[r] {
            remap[r] = refs.len() as u32;
            refs.push(*id);
        }
    }
    for e in &mut extents {
        e.ref_index = remap[e.ref_index as usize];
    }

    // 7. Compact unreachable inodes so ImageIndex::validate()'s reachability invariant holds.
    // Fast path: when every inode is reachable (no unlinks), base inode IDs stay untouched.
    let mut xattrs = BTreeMap::new();
    let mut inode_remap = Vec::new();
    if reached.iter().any(|&r| !r) {
        inode_remap.resize(total, 0);
        let mut compacted: Vec<ImageInode> = Vec::with_capacity(total);
        for (old_idx, mut row) in inodes.into_iter().enumerate() {
            if reached[old_idx] {
                let new_id = (compacted.len() + 1) as u32;
                inode_remap[old_idx] = new_id;
                row.id = ImageInodeId(new_id);
                compacted.push(row);
            }
        }
        for d in &mut dirents {
            let new_id = inode_remap[d.child.0 as usize - 1];
            debug_assert!(new_id != 0, "dirent references unreachable inode");
            d.child = ImageInodeId(new_id);
        }
        for (&old_id, attrs) in &index.xattrs {
            let old_idx = old_id.0 as usize - 1;
            if old_idx < n_base && reached[old_idx] && !attrs.is_empty() {
                let carried = carry_base_xattrs(&index.inodes[old_idx], defs[old_idx], attrs);
                if !carried.is_empty() {
                    let new_id = inode_remap[old_idx];
                    debug_assert!(new_id != 0, "xattr references unreachable inode");
                    xattrs.insert(ImageInodeId(new_id), carried);
                }
            }
        }
        inodes = compacted;
    } else {
        for (&old_id, attrs) in &index.xattrs {
            let old_idx = old_id.0 as usize - 1;
            if old_idx < n_base && !attrs.is_empty() {
                let carried = carry_base_xattrs(&index.inodes[old_idx], defs[old_idx], attrs);
                if !carried.is_empty() {
                    xattrs.insert(old_id, carried);
                }
            }
        }
    }

    let index = ImageIndex {
        config: index.config.clone(),
        refs,
        inodes,
        dirents,
        extents,
        string_pool,
        xattrs,
    };
    let (image_id, _) = store.put_index(&index.to_envelope()?)?;
    let reader = ImageReader::from_index(image_id, index)?;
    Ok((
        OverlayCommitResult {
            image_id,
            reader,
            data_blobs_written: written.len(),
            data_bytes_written: written.values().sum(),
            reused_base_extents,
        },
        DeltaInodeMap {
            base_count: n_base,
            new_slots: new_slot,
            compacted: inode_remap,
        },
    ))
}

/// Carry forward a surviving base inode's xattrs, stripping `security.capability` when the delta
/// modified the file's contents or changed its ownership (`uid` / `gid`), matching Linux
/// `file_remove_privs` / `security_inode_need_killpriv` semantics.
fn carry_base_xattrs(
    base_inode: &ImageInode,
    def: Option<&DeltaInode>,
    attrs: &[ImageXattr],
) -> Vec<ImageXattr> {
    let strip_caps = def.is_some_and(|d| {
        matches!(d.content, DeltaContent::File { .. })
            || d.meta.uid != base_inode.uid
            || d.meta.gid != base_inode.gid
    });
    if strip_caps {
        attrs
            .iter()
            .filter(|x| x.name.as_slice() != XATTR_SECURITY_CAPABILITY)
            .cloned()
            .collect()
    } else {
        attrs.to_vec()
    }
}

fn push_bytes(pool: &mut Vec<u8>, b: &[u8]) -> Result<(u32, u32), ImageError> {
    let off = count(pool.len(), "string_pool")?;
    let len = count(b.len(), "string")?;
    pool.extend_from_slice(b);
    Ok((off, len))
}

fn count(n: usize, what: &str) -> Result<u32, ImageError> {
    u32::try_from(n).map_err(|_| invalid(format!("{what} exceeds u32")))
}

impl DeltaInode {
    fn meta_valid(&self) -> Result<(), ImageError> {
        if self.meta.mtime_nsec > 999_999_999 {
            return Err(invalid(format!(
                "delta mtime_nsec {} exceeds 999999999",
                self.meta.mtime_nsec
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "delta_test.rs"]
mod tests;
