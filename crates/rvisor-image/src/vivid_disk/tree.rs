use std::collections::{BTreeMap, HashMap};

use crate::error::ImageError;
use crate::format::{
    ImageIndex, ImageInodeId, ImageXattr, InodeKind, MAX_NAME_LEN, MODE_PERM_MASK,
};
use crate::reader::MAX_SYMLINK_DEPTH;

use super::stage::{ss_quoted_len, validate_debugfs_token};
use super::{
    DEBUGFS_MAX_LINE_LEN, MAX_DEV_MAJOR, MAX_DEV_MINOR, MIN_EXT4_DISK_BYTES, ROOT_DISK_BLOCK_SIZE,
    RootDiskOverlayEntry, RootDiskOverlayKind,
};

// ---------------------------------------------------------------------------
// Merged virtual tree (ImageIndex + overlay)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) enum NodePayload {
    Directory(BTreeMap<Vec<u8>, usize>),
    ImageRegular {
        image_inode: ImageInodeId,
        size: u64,
    },
    OverlayRegular(Vec<u8>),
    Symlink(Vec<u8>),
    CharDevice {
        major: u32,
        minor: u32,
    },
    BlockDevice {
        major: u32,
        minor: u32,
    },
    Fifo,
}

#[derive(Clone, Debug)]
pub(crate) struct DiskNode {
    pub(crate) kind: InodeKind,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: u32,
    pub(crate) payload: NodePayload,
    pub(crate) xattrs: Vec<ImageXattr>,
}

impl DiskNode {
    pub(crate) const fn full_mode(&self) -> u32 {
        self.kind.mode_type_bits() | (self.mode & MODE_PERM_MASK)
    }

    pub(crate) const fn is_special(&self) -> bool {
        matches!(
            self.kind,
            InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo
        )
    }
}

pub(crate) struct MergedTree {
    /// Arena of nodes; index `0` is always the root directory (`/`).
    pub(crate) nodes: Vec<DiskNode>,
}

pub(super) struct TreeSummary {
    pub(super) inode_count: u64,
    pub(super) logical_bytes: u64,
    pub(super) data_blocks: u64,
    pub(super) dir_blocks: u64,
    pub(super) symlink_blocks: u64,
    pub(super) xattr_blocks: u64,
    pub(super) extent_count: u64,
    /// Longest absolute path in the tree, in bytes.
    pub(super) max_path_len: usize,
}

impl MergedTree {
    pub(super) fn build(
        image: &ImageIndex,
        overlay: &[RootDiskOverlayEntry],
    ) -> Result<Self, ImageError> {
        let mut nodes = Vec::with_capacity(image.inodes.len() + overlay.len());

        for inode in &image.inodes {
            let xattrs = image.xattrs.get(&inode.id).cloned().unwrap_or_default();
            let payload = match inode.kind {
                InodeKind::Directory => {
                    let start = inode.data_start as usize;
                    let end = start + inode.data_len as usize;
                    let mut entries = BTreeMap::new();
                    for d in &image.dirents[start..end] {
                        let ns = d.name_offset as usize;
                        let name = image.string_pool[ns..ns + d.name_len as usize].to_vec();
                        entries.insert(name, (d.child.0 - 1) as usize);
                    }
                    NodePayload::Directory(entries)
                }
                InodeKind::Regular => NodePayload::ImageRegular {
                    image_inode: inode.id,
                    size: inode.size,
                },
                InodeKind::Symlink => {
                    let start = inode.data_start as usize;
                    let target = image.string_pool[start..start + inode.data_len as usize].to_vec();
                    NodePayload::Symlink(target)
                }
                InodeKind::CharDevice => NodePayload::CharDevice {
                    major: inode.rdev_major,
                    minor: inode.rdev_minor,
                },
                InodeKind::BlockDevice => NodePayload::BlockDevice {
                    major: inode.rdev_major,
                    minor: inode.rdev_minor,
                },
                InodeKind::Fifo => NodePayload::Fifo,
            };

            nodes.push(DiskNode {
                kind: inode.kind,
                mode: inode.mode & MODE_PERM_MASK,
                uid: inode.uid,
                gid: inode.gid,
                mtime_sec: inode.mtime_sec,
                mtime_nsec: inode.mtime_nsec,
                payload,
                xattrs,
            });
        }

        let mut tree = Self { nodes };
        for entry in overlay {
            tree.apply_overlay_entry(entry)?;
        }
        Ok(tree)
    }

    fn apply_overlay_entry(&mut self, entry: &RootDiskOverlayEntry) -> Result<(), ImageError> {
        if entry.mode & !MODE_PERM_MASK != 0 {
            return Err(ImageError::InvalidFormat(format!(
                "overlay path {:?} has invalid mode {:#o} (must fit in 0o7777)",
                entry.path, entry.mode
            )));
        }
        if let RootDiskOverlayKind::Symlink(target) = &entry.kind
            && (target.is_empty() || target.contains(&0))
        {
            return Err(ImageError::InvalidPath(format!(
                "overlay symlink {:?} has empty target or embedded NUL byte",
                entry.path
            )));
        }

        let components = parse_overlay_path(&entry.path)?;

        // Overlay on root "/" itself.
        if components.is_empty() {
            match entry.kind {
                RootDiskOverlayKind::Dir => {
                    let root = &mut self.nodes[0];
                    root.mode = entry.mode & MODE_PERM_MASK;
                    root.uid = entry.uid;
                    root.gid = entry.gid;
                    root.mtime_sec = 0;
                    root.mtime_nsec = 0;
                    return Ok(());
                }
                RootDiskOverlayKind::File(_) | RootDiskOverlayKind::Symlink(_) => {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace root directory",
                        entry.path
                    )));
                }
            }
        }

        let (leaf, parents) = components.split_last().expect("non-empty components");
        let parent_dir = self.ensure_parent_dirs(parents, &entry.path)?;

        let existing = match &self.nodes[parent_dir].payload {
            NodePayload::Directory(map) => map.get(leaf).copied(),
            _ => unreachable!("ensure_parent_dirs always returns a directory"),
        };

        match &entry.kind {
            RootDiskOverlayKind::Dir => {
                if let Some(existing_idx) = existing
                    && self.nodes[existing_idx].kind == InodeKind::Directory
                {
                    let node = &mut self.nodes[existing_idx];
                    node.mode = entry.mode & MODE_PERM_MASK;
                    node.uid = entry.uid;
                    node.gid = entry.gid;
                    node.mtime_sec = 0;
                    node.mtime_nsec = 0;
                    return Ok(());
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Directory,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::Directory(BTreeMap::new()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
            RootDiskOverlayKind::File(bytes) => {
                if let Some(existing_idx) = existing
                    && let NodePayload::Directory(children) = &self.nodes[existing_idx].payload
                    && !children.is_empty()
                {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace non-empty directory",
                        entry.path
                    )));
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Regular,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::OverlayRegular(bytes.clone()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
            RootDiskOverlayKind::Symlink(target) => {
                if let Some(existing_idx) = existing
                    && let NodePayload::Directory(children) = &self.nodes[existing_idx].payload
                    && !children.is_empty()
                {
                    return Err(ImageError::InvalidPath(format!(
                        "overlay path {:?} cannot replace non-empty directory",
                        entry.path
                    )));
                }
                let new_idx = self.nodes.len();
                self.nodes.push(DiskNode {
                    kind: InodeKind::Symlink,
                    mode: entry.mode & MODE_PERM_MASK,
                    uid: entry.uid,
                    gid: entry.gid,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    payload: NodePayload::Symlink(target.clone()),
                    xattrs: Vec::new(),
                });
                self.insert_dirent(parent_dir, leaf.clone(), new_idx);
            }
        }

        Ok(())
    }

    /// Add each of `names` the root lacks as an empty directory (`0755 root:root`). A name the
    /// image has is left as it is, whatever it is.
    pub(super) fn add_missing_root_dirs(&mut self, names: &[&[u8]]) {
        let NodePayload::Directory(root) = &self.nodes[0].payload else {
            return;
        };
        let missing: Vec<&[u8]> = names
            .iter()
            .copied()
            .filter(|&name| !root.contains_key(name))
            .collect();
        // The vector has no spare room: take what is added and not amortized growth.
        self.nodes.reserve_exact(missing.len());
        for name in missing {
            let new_dir = self.nodes.len();
            self.nodes.push(DiskNode {
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                payload: NodePayload::Directory(BTreeMap::new()),
                xattrs: Vec::new(),
            });
            self.insert_dirent(0, name.to_vec(), new_dir);
        }
    }

    fn insert_dirent(&mut self, dir_idx: usize, name: Vec<u8>, child_idx: usize) {
        if let NodePayload::Directory(map) = &mut self.nodes[dir_idx].payload {
            map.insert(name, child_idx);
        } else {
            unreachable!("dir_idx must be a directory");
        }
    }

    /// Resolve and create missing parent directories (`0755 root:root`), following intermediate
    /// symlinks (such as usr-merged `/sbin -> usr/sbin`) without escaping the root.
    fn ensure_parent_dirs(
        &mut self,
        parents: &[Vec<u8>],
        full_path: &str,
    ) -> Result<usize, ImageError> {
        let mut pending: Vec<Vec<u8>> = parents.iter().rev().cloned().collect();
        let mut dir_stack: Vec<usize> = vec![0];
        let mut symlinks_followed = 0usize;

        while let Some(comp) = pending.pop() {
            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if dir_stack.len() > 1 {
                    dir_stack.pop();
                }
                continue;
            }

            let cur = *dir_stack.last().expect("dir_stack always has root");
            let child_opt = match &self.nodes[cur].payload {
                NodePayload::Directory(map) => map.get(&comp).copied(),
                _ => unreachable!("dir_stack contains only directories"),
            };

            match child_opt {
                Some(child_idx) => match &self.nodes[child_idx].payload {
                    NodePayload::Directory(_) => {
                        dir_stack.push(child_idx);
                    }
                    NodePayload::Symlink(target) => {
                        symlinks_followed += 1;
                        if symlinks_followed > MAX_SYMLINK_DEPTH {
                            return Err(ImageError::SymlinkLoop);
                        }
                        let target = target.clone();
                        if target.is_empty() {
                            return Err(ImageError::InvalidPath(format!(
                                "overlay path {full_path:?} traverses empty symlink"
                            )));
                        }
                        if target.starts_with(b"/") {
                            dir_stack.truncate(1);
                        }
                        for seg in target.split(|&b| b == b'/').filter(|s| !s.is_empty()).rev() {
                            pending.push(seg.to_vec());
                        }
                    }
                    _ => {
                        return Err(ImageError::InvalidPath(format!(
                            "overlay path {full_path:?} has non-directory parent component {:?}",
                            String::from_utf8_lossy(&comp)
                        )));
                    }
                },
                None => {
                    let new_dir = self.nodes.len();
                    self.nodes.push(DiskNode {
                        kind: InodeKind::Directory,
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        payload: NodePayload::Directory(BTreeMap::new()),
                        xattrs: Vec::new(),
                    });
                    self.insert_dirent(cur, comp, new_dir);
                    dir_stack.push(new_dir);
                }
            }
        }

        Ok(*dir_stack.last().expect("dir_stack always has root"))
    }

    /// Walk the reachable merged tree in deterministic DFS order, validate every name and xattr
    /// against `debugfs` expressibility limits, and compute space/inode metrics.
    pub(super) fn summarize_and_validate(
        &self,
        image: &ImageIndex,
    ) -> Result<TreeSummary, ImageError> {
        let mut seen = vec![false; self.nodes.len()];
        let mut special_first_path: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut special_link_counts: HashMap<usize, u32> = HashMap::new();

        let mut summary = TreeSummary {
            inode_count: 0,
            logical_bytes: 0,
            data_blocks: 0,
            dir_blocks: 4, // /lost+found
            symlink_blocks: 0,
            xattr_blocks: 0,
            extent_count: 0,
            max_path_len: 0,
        };

        // Explicit DFS stack of (node_idx, absolute_path_bytes).
        let mut stack: Vec<(usize, Vec<u8>)> = vec![(0, b"/".to_vec())];

        while let Some((node_idx, abs_path)) = stack.pop() {
            let node = &self.nodes[node_idx];
            summary.max_path_len = summary.max_path_len.max(abs_path.len());

            if node.is_special() || node.kind == InodeKind::Symlink {
                if let Some(first_path) = special_first_path.get(&node_idx) {
                    // A second name of a special inode or symlink is one `ln <first> <this>` line.
                    let ln_len = 3 + ss_quoted_len(first_path) + 1 + ss_quoted_len(&abs_path) + 1;
                    if ln_len > DEBUGFS_MAX_LINE_LEN {
                        return Err(ImageError::InvalidPath(format!(
                            "hard-linked special node or symlink path {:?} exceeds debugfs command line limit ({DEBUGFS_MAX_LINE_LEN} bytes)",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                    // Only whether there is a second name is used; an image can name one
                    // inode more often than the counter holds.
                    let count = special_link_counts.entry(node_idx).or_insert(1);
                    *count = count.saturating_add(1);
                } else {
                    special_first_path.insert(node_idx, abs_path.clone());
                    special_link_counts.insert(node_idx, 1);
                }
            }

            if seen[node_idx] {
                continue;
            }
            seen[node_idx] = true;
            summary.inode_count += 1;

            // Validate xattr names for debugfs script compatibility.
            let mut xattr_bytes = 0usize;
            for x in &node.xattrs {
                validate_debugfs_token(&x.name, "xattr name", &abs_path)?;
                xattr_bytes = xattr_bytes.saturating_add(x.name.len() + x.value.len());
            }
            if !node.xattrs.is_empty() {
                summary.xattr_blocks +=
                    ((xattr_bytes as u64).div_ceil(ROOT_DISK_BLOCK_SIZE)).max(1);
            }

            match &node.payload {
                NodePayload::Directory(children) => {
                    // "." (12 bytes) + ".." (12 bytes) + each dirent aligned to 8 bytes.
                    let mut dir_bytes = 24u64;
                    let mut child_items: Vec<(usize, Vec<u8>)> = Vec::with_capacity(children.len());
                    for (name, &child_idx) in children {
                        if name.len() > MAX_NAME_LEN {
                            return Err(ImageError::InvalidPath(format!(
                                "entry name {:?} under {:?} exceeds {MAX_NAME_LEN} bytes",
                                String::from_utf8_lossy(name),
                                String::from_utf8_lossy(&abs_path)
                            )));
                        }
                        let mut child_abs = abs_path.clone();
                        if child_abs.len() > 1 {
                            child_abs.push(b'/');
                        }
                        child_abs.extend_from_slice(name);
                        validate_debugfs_token(name, "path component", &child_abs)?;

                        let rec_len = ((8 + name.len() as u64) + 7) & !7;
                        dir_bytes = dir_bytes.saturating_add(rec_len);
                        child_items.push((child_idx, child_abs));
                    }
                    // Each 4 KiB directory block has 4084 usable bytes (12-byte metadata_csum tail).
                    // Multi-block directories use htree indexing (~50-75% fill + interior blocks).
                    let raw_blocks = dir_bytes.div_ceil(4084).max(1);
                    let est_blocks = if raw_blocks > 1 {
                        raw_blocks.saturating_mul(2)
                    } else {
                        1
                    };
                    summary.dir_blocks = summary.dir_blocks.saturating_add(est_blocks);

                    for item in child_items.into_iter().rev() {
                        stack.push(item);
                    }
                }
                NodePayload::ImageRegular { image_inode, size } => {
                    summary.logical_bytes = summary.logical_bytes.saturating_add(*size);
                    let img_ino = &image.inodes[(image_inode.0 - 1) as usize];
                    let start = img_ino.data_start as usize;
                    let end = start + img_ino.data_len as usize;
                    let extents = &image.extents[start..end];
                    summary.extent_count =
                        summary.extent_count.saturating_add(extents.len() as u64);
                    summary.data_blocks = summary
                        .data_blocks
                        .saturating_add(count_extent_blocks(extents));
                }
                NodePayload::OverlayRegular(bytes) => {
                    let len = bytes.len() as u64;
                    summary.logical_bytes = summary.logical_bytes.saturating_add(len);
                    summary.data_blocks = summary
                        .data_blocks
                        .saturating_add(len.div_ceil(ROOT_DISK_BLOCK_SIZE));
                }
                NodePayload::Symlink(target) => {
                    // No guest reads such a target back; one an overlay entry replaced is gone.
                    if target.is_empty() || target.contains(&0) {
                        return Err(ImageError::InvalidFormat(format!(
                            "symlink {:?} has an empty target or a NUL byte in it",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                    if target.len() > 60 {
                        summary.symlink_blocks += 1;
                    }
                }
                NodePayload::CharDevice { major, minor }
                | NodePayload::BlockDevice { major, minor } => {
                    if *major > MAX_DEV_MAJOR || *minor > MAX_DEV_MINOR {
                        return Err(ImageError::InvalidFormat(format!(
                            "device node {:?} has number {major}:{minor}; a root disk takes a major up to {MAX_DEV_MAJOR} and a minor up to {MAX_DEV_MINOR}",
                            String::from_utf8_lossy(&abs_path)
                        )));
                    }
                }
                NodePayload::Fifo => {}
            }
        }

        // Also check `sif <first_path> links_count <n>` line length for hard-linked special nodes.
        for (&node_idx, &count) in &special_link_counts {
            if count > 1 {
                let first_path = &special_first_path[&node_idx];
                let line_len = 4 + ss_quoted_len(first_path) + 25;
                if line_len > DEBUGFS_MAX_LINE_LEN {
                    return Err(ImageError::InvalidPath(format!(
                        "hard-linked special node or symlink path {:?} exceeds debugfs command line limit ({DEBUGFS_MAX_LINE_LEN} bytes)",
                        String::from_utf8_lossy(first_path)
                    )));
                }
            }
        }

        Ok(summary)
    }
}

// ---------------------------------------------------------------------------
// Path parsing & size estimation
// ---------------------------------------------------------------------------

/// Parse an overlay entry path into validated raw path components (empty for `"/"`).
/// Refuses relative paths, NUL bytes, `.` / `..` segments, newlines/CR, and over-long names.
pub(super) fn parse_overlay_path(raw: &str) -> Result<Vec<Vec<u8>>, ImageError> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(ImageError::InvalidPath(
            "overlay path must not be empty".into(),
        ));
    }
    if bytes.contains(&0) {
        return Err(ImageError::InvalidPath(format!(
            "overlay path {raw:?} contains NUL byte"
        )));
    }
    if !bytes.starts_with(b"/") {
        return Err(ImageError::InvalidPath(format!(
            "overlay path {raw:?} must be an absolute path starting with '/'"
        )));
    }

    let mut parts = Vec::new();
    for seg in bytes.split(|&b| b == b'/') {
        if seg.is_empty() {
            continue;
        }
        if seg == b"." || seg == b".." {
            return Err(ImageError::InvalidPath(format!(
                "overlay path {raw:?} escapes root or contains '.' / '..' segment"
            )));
        }
        if seg.len() > MAX_NAME_LEN {
            return Err(ImageError::InvalidPath(format!(
                "overlay path {raw:?} has component exceeding {MAX_NAME_LEN} bytes"
            )));
        }
        validate_debugfs_token(seg, "overlay path component", bytes)?;
        parts.push(seg.to_vec());
    }
    Ok(parts)
}

/// Count distinct 4 KiB blocks covered by a sorted, non-overlapping list of `ImageExtent`s.
fn count_extent_blocks(extents: &[crate::format::ImageExtent]) -> u64 {
    let mut blocks = 0u64;
    let mut last_end_block: Option<u64> = None;
    for ext in extents {
        if ext.len == 0 {
            continue;
        }
        let start_blk = ext.file_offset / ROOT_DISK_BLOCK_SIZE;
        let end_blk = (ext.file_offset + u64::from(ext.len) - 1) / ROOT_DISK_BLOCK_SIZE;
        let effective_start = match last_end_block {
            Some(prev) if start_blk <= prev => prev + 1,
            _ => start_blk,
        };
        if effective_start <= end_blk {
            blocks = blocks.saturating_add(end_blk - effective_start + 1);
            last_end_block = Some(end_blk);
        }
    }
    blocks
}

pub(super) fn target_inode_count(reachable_inodes: u64) -> u64 {
    // 11 ext4 reserved inodes + /lost+found + headroom for guest writes.
    let headroom = (reachable_inodes / 10).max(64);
    reachable_inodes.saturating_add(16).saturating_add(headroom)
}

pub(super) fn estimate_min_disk_bytes(summary: &TreeSummary) -> u64 {
    let extent_tree_blocks = summary.extent_count / 340;
    let content_blocks = summary
        .data_blocks
        .saturating_add(summary.dir_blocks)
        .saturating_add(summary.symlink_blocks)
        .saturating_add(summary.xattr_blocks)
        .saturating_add(extent_tree_blocks);
    let content_bytes = content_blocks.saturating_mul(ROOT_DISK_BLOCK_SIZE);

    let inodes_needed = target_inode_count(summary.inode_count);
    let inode_table_bytes = round_up_block(inodes_needed.saturating_mul(256));

    let base = content_bytes.saturating_add(inode_table_bytes);
    // 10% margin + 2 MiB for superblocks, group descriptors, bitmaps, and resize_inode.
    let tentative = base
        .saturating_add(base / 10)
        .saturating_add(2 * 1024 * 1024);

    // Account for mke2fs default ext4 journal size cliffs (measured on e2fsprogs 1.47.0):
    //   < 8 MiB: no journal
    //   8..128 MiB: 4 MiB journal
    //   128..512 MiB: 16 MiB journal
    //   512 MiB..2 GiB: 32 MiB journal
    //   >= 2 GiB: 128 MiB journal
    const MIB: u64 = 1024 * 1024;
    let journal_bytes = if tentative <= 4 * MIB {
        0
    } else if tentative + 4 * MIB < 128 * MIB {
        4 * MIB
    } else if tentative + 16 * MIB < 512 * MIB {
        16 * MIB
    } else if tentative + 32 * MIB < 2048 * MIB {
        32 * MIB
    } else {
        128 * MIB
    };

    // Extra 2% for default inode table if default bytes-per-inode exceeds `inodes_needed`.
    let total = tentative
        .saturating_add(journal_bytes)
        .saturating_add(tentative / 50);

    round_up_block(total.max(MIN_EXT4_DISK_BYTES))
}

pub(super) const fn round_up_block(bytes: u64) -> u64 {
    let rem = bytes % ROOT_DISK_BLOCK_SIZE;
    if rem == 0 {
        bytes
    } else {
        bytes.saturating_add(ROOT_DISK_BLOCK_SIZE - rem)
    }
}
