use std::borrow::Cow;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::HashSet;
use std::fs::File;
#[cfg(unix)]
use std::io;
use std::io::{BufWriter, Read, Write};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::sync::Arc;

use rvisor_blob::{BlobSlice, BlobStore, split_fixed};
use tar::{Archive, EntryType};

use crate::error::ImageError;
use crate::format::{ImageXattr, InodeKind};
use crate::reader::MAX_SYMLINK_DEPTH;

use super::budget::{IngestBudget, LimitedReader, MaybeGzipReader, count_entry};
#[cfg(not(unix))]
use super::dedup::anonymous_spool;
#[cfg(unix)]
use super::dedup::anonymous_spool_in_fd;
use super::dedup::{DirSlot, FileContent, Node, NodeBody, ROOT_NODE_IDX};
#[cfg(unix)]
use super::host_dir::{dir_fd_is_within, open_host_root_dir, stat_dev_ino};
use super::profile::{IngestMemoryBreakdown, estimate_btree_bytes};
use super::tar::{
    check_image_path, check_symlink_target, extract_tar_meta, normalize_path_components,
};
use super::{IngestOptions, STREAM_SPILL_THRESHOLD};

pub(crate) struct TreeState {
    pub(super) nodes: Vec<Node>,
    pub(super) max_inodes: u32,
    pub(super) dirent_allocs: u64,
    pub(super) retained_bytes: usize,
    #[cfg(unix)]
    pub(super) source_root_id: Option<(u64, u64)>,
    #[cfg(unix)]
    pub(super) excluded_dir_ids: HashSet<(u64, u64)>,
    #[cfg(not(unix))]
    pub(super) source_root: Option<PathBuf>,
    pub(super) spool: Option<BufWriter<File>>,
    pub(super) spool_len: u64,
}

impl TreeState {
    pub(crate) fn new(max_inodes: u32) -> Self {
        let root = Node {
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body: NodeBody::Directory(BTreeMap::new()),
            xattrs: Vec::new(),
        };
        Self {
            nodes: vec![root],
            max_inodes,
            dirent_allocs: 0,
            retained_bytes: 0,
            #[cfg(unix)]
            source_root_id: None,
            #[cfg(unix)]
            excluded_dir_ids: HashSet::new(),
            #[cfg(not(unix))]
            source_root: None,
            spool: None,
            spool_len: 0,
        }
    }

    pub(crate) fn for_directory(max_inodes: u32, root: &Path) -> Result<Self, ImageError> {
        #[cfg(unix)]
        {
            let (_root_fd, stat) = open_host_root_dir(root)?;
            Ok(Self::for_directory_id(
                max_inodes,
                stat_dev_ino(&stat),
                std::iter::empty(),
            ))
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                source_root: Some(root.canonicalize()?),
                ..Self::new(max_inodes)
            })
        }
    }

    #[cfg(unix)]
    pub(super) fn for_directory_id(
        max_inodes: u32,
        root_dev_ino: (u64, u64),
        excluded_dir_ids: impl IntoIterator<Item = (u64, u64)>,
    ) -> Self {
        Self {
            source_root_id: Some(root_dev_ino),
            excluded_dir_ids: excluded_dir_ids.into_iter().collect(),
            ..Self::new(max_inodes)
        }
    }

    pub(crate) fn file_from_bytes<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        bytes: &[u8],
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        if bytes.len() <= opts.pack_limit() {
            self.keep_small(bytes.into(), opts)
        } else {
            Ok(FileContent::Stored {
                size: bytes.len() as u64,
                slices: split_fixed(store, bytes, opts.blob_cap)?,
            })
        }
    }

    pub(crate) fn keep_small(
        &mut self,
        bytes: Cow<'_, [u8]>,
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        let len = bytes.len();
        if len
            <= opts
                .small_file_memory_budget
                .saturating_sub(self.retained_bytes)
        {
            self.retained_bytes += len;
            // read_to_end may have reserved more than the file uses.
            let bytes = bytes.into_owned().into_boxed_slice().into_vec();
            return Ok(FileContent::InMemory(Arc::new(bytes)));
        }
        if self.spool.is_none() {
            #[cfg(unix)]
            let file = {
                use rustix::fs::{CWD, Mode, OFlags, fstat, openat};
                let spool_fd = openat(
                    CWD,
                    &opts.spool_dir,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|err| {
                    let io_err = io::Error::from(err);
                    ImageError::Io(io::Error::new(
                        io_err.kind(),
                        format!(
                            "create ingest spool in {}: {io_err}",
                            opts.spool_dir.display()
                        ),
                    ))
                })?;
                if let Some(source_id) = self.source_root_id {
                    if dir_fd_is_within(spool_fd.as_fd(), source_id)? {
                        return Err(ImageError::InvalidPath(
                            "spool directory must be outside the source directory".into(),
                        ));
                    }
                    let spool_id = stat_dev_ino(&fstat(&spool_fd).map_err(io::Error::from)?);
                    self.excluded_dir_ids.insert(spool_id);
                }
                anonymous_spool_in_fd(spool_fd.as_fd(), &opts.spool_dir)?
            };
            #[cfg(not(unix))]
            let file = {
                let resolved;
                let dir = if let Some(root) = &self.source_root {
                    resolved = opts.spool_dir.canonicalize()?;
                    if resolved.starts_with(root) {
                        return Err(ImageError::InvalidPath(
                            "spool directory must be outside the source directory".into(),
                        ));
                    }
                    &resolved
                } else {
                    &opts.spool_dir
                };
                anonymous_spool(dir)?
            };
            self.spool = Some(BufWriter::with_capacity(256 * 1024, file));
        }
        let offset = self.spool_len;
        self.spool.as_mut().unwrap().write_all(&bytes)?;
        self.spool_len += len as u64;
        Ok(FileContent::Spooled { offset, len })
    }

    pub(super) fn read_file<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        reader: &mut impl Read,
        size_hint: u64,
        opts: &IngestOptions,
    ) -> Result<FileContent, ImageError> {
        // Historically tar and host files advertised above 64 MiB always used fixed splitting,
        // even if a caller configured a larger packing threshold. For other files use the
        // actual length: a host file can change between stat and read.
        let pack_limit = if size_hint > STREAM_SPILL_THRESHOLD {
            0
        } else {
            opts.pack_limit()
        };
        let mut buf =
            Vec::with_capacity(size_hint.min(64 * 1024).min(opts.blob_cap as u64) as usize);
        let mut slices = Vec::new();
        let mut size = 0;
        loop {
            buf.clear();
            reader.take(opts.blob_cap as u64).read_to_end(&mut buf)?;
            if size == 0 && buf.len() <= pack_limit {
                return self.keep_small(buf.into(), opts);
            }
            if !buf.is_empty() {
                let (blob_id, _) = store.put_data(&buf)?;
                slices.push(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: buf.len() as u32,
                });
                size += buf.len() as u64;
            }
            if buf.len() < opts.blob_cap {
                break;
            }
        }
        Ok(FileContent::Stored { size, slices })
    }

    pub(crate) fn alloc_node(&mut self, node: Node) -> Result<usize, ImageError> {
        if self.nodes.len() >= self.max_inodes as usize {
            return Err(ImageError::InvalidArchive(format!(
                "image exceeds max_total_inodes budget of {}",
                self.max_inodes
            )));
        }
        let idx = self.nodes.len();
        self.nodes.push(node);
        Ok(idx)
    }

    pub(super) fn alloc_default_dir(&mut self) -> Result<usize, ImageError> {
        self.alloc_node(Node {
            kind: InodeKind::Directory,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            rdev_major: 0,
            rdev_minor: 0,
            body: NodeBody::Directory(BTreeMap::new()),
            xattrs: Vec::new(),
        })
    }

    pub(crate) fn insert_entry(
        &mut self,
        dir_idx: usize,
        name: Vec<u8>,
        node: usize,
        layer: u32,
    ) -> Result<(), ImageError> {
        let NodeBody::Directory(children) = &mut self.nodes[dir_idx].body else {
            unreachable!("insert_entry target must be a directory");
        };
        if !children.contains_key(&name) {
            if self.dirent_allocs >= u64::from(self.max_inodes) {
                return Err(ImageError::InvalidArchive(format!(
                    "image directory entries exceed max_total_inodes budget of {}",
                    self.max_inodes
                )));
            }
            self.dirent_allocs += 1;
        }
        children.insert(
            name,
            DirSlot {
                node,
                created_layer: layer,
                touched_layer: layer,
            },
        );
        Ok(())
    }

    /// Resolve or create intermediate parent directories for a tar entry.
    ///
    /// Follows symlinks when an intermediate component is an existing symlink pointing to a
    /// directory (supporting usrmerge images where `/lib -> usr/lib`), and replaces non-directory
    /// intermediate nodes (e.g. a file overwritten by a directory subtree in a later layer) with
    /// fresh directories.
    pub(crate) fn ensure_parent_dir(
        &mut self,
        components: &[Vec<u8>],
        layer: u32,
    ) -> Result<usize, ImageError> {
        let mut stack: Vec<usize> = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            let existing = match &self.nodes[cur].body {
                NodeBody::Directory(children) => children.get(comp).copied(),
                _ => unreachable!("parent stack always holds directories"),
            };

            match existing {
                Some(slot) => {
                    let target_kind = self.nodes[slot.node].kind;
                    match target_kind {
                        InodeKind::Directory => {
                            if let NodeBody::Directory(children) = &mut self.nodes[cur].body
                                && let Some(entry) = children.get_mut(comp)
                            {
                                entry.touched_layer = layer;
                            }
                            stack.push(slot.node);
                        }
                        InodeKind::Symlink => {
                            if let Some(resolved_stack) =
                                self.resolve_symlink_dir(&stack, slot.node)?
                            {
                                // Mark all directories along the resolved target as touched
                                // so opaque whiteouts in the same layer preserve them.
                                self.mark_stack_touched(&resolved_stack, layer);
                                stack = resolved_stack;
                            } else {
                                let new_dir = self.alloc_default_dir()?;
                                self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                                stack.push(new_dir);
                            }
                        }
                        _ => {
                            // Overwriting a non-directory with a directory subtree.
                            let new_dir = self.alloc_default_dir()?;
                            self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                            stack.push(new_dir);
                        }
                    }
                }
                None => {
                    let new_dir = self.alloc_default_dir()?;
                    self.insert_entry(cur, comp.clone(), new_dir, layer)?;
                    stack.push(new_dir);
                }
            }
        }
        Ok(*stack.last().expect("stack non-empty"))
    }

    pub(super) fn mark_stack_touched(&mut self, stack: &[usize], layer: u32) {
        for pair in stack.windows(2) {
            let parent = pair[0];
            let child = pair[1];
            if let NodeBody::Directory(children) = &mut self.nodes[parent].body {
                for slot in children.values_mut() {
                    if slot.node == child {
                        slot.touched_layer = layer;
                    }
                }
            }
        }
    }

    /// Resolve a symlink node relative to `parent_stack`; returns `Some(new_stack)` if it
    /// resolves to an existing directory, or `None` if dangling / non-directory.
    pub(super) fn resolve_symlink_dir(
        &self,
        parent_stack: &[usize],
        symlink_node: usize,
    ) -> Result<Option<Vec<usize>>, ImageError> {
        let NodeBody::Symlink(initial_target) = &self.nodes[symlink_node].body else {
            return Ok(None);
        };
        let mut stack = parent_stack.to_vec();
        let mut pending: Vec<Vec<u8>> = Vec::new();
        if initial_target.starts_with(b"/") {
            stack.truncate(1);
        }
        for c in initial_target
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .rev()
        {
            pending.push(c.to_vec());
        }

        let mut followed = 1usize;
        while let Some(comp) = pending.pop() {
            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            let cur = *stack.last().expect("stack non-empty");
            let NodeBody::Directory(children) = &self.nodes[cur].body else {
                return Ok(None);
            };
            let Some(&slot) = children.get(&comp) else {
                return Ok(None);
            };
            match &self.nodes[slot.node].body {
                NodeBody::Directory(_) => stack.push(slot.node),
                NodeBody::Symlink(next_target) => {
                    followed += 1;
                    if followed > MAX_SYMLINK_DEPTH {
                        return Err(ImageError::SymlinkLoop);
                    }
                    if next_target.starts_with(b"/") {
                        stack.truncate(1);
                    }
                    for c in next_target
                        .split(|&b| b == b'/')
                        .filter(|c| !c.is_empty())
                        .rev()
                    {
                        pending.push(c.to_vec());
                    }
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(stack))
    }

    /// Look up an existing directory along `components` without creating anything (following
    /// intermediate directory symlinks).
    pub(super) fn lookup_existing_dir(
        &self,
        components: &[Vec<u8>],
    ) -> Result<Option<usize>, ImageError> {
        let mut stack = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            let NodeBody::Directory(children) = &self.nodes[cur].body else {
                return Ok(None);
            };
            let Some(&slot) = children.get(comp) else {
                return Ok(None);
            };
            match self.nodes[slot.node].kind {
                InodeKind::Directory => stack.push(slot.node),
                InodeKind::Symlink => {
                    let Some(resolved) = self.resolve_symlink_dir(&stack, slot.node)? else {
                        return Ok(None);
                    };
                    stack = resolved;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(*stack.last().expect("stack non-empty")))
    }

    /// Look up a path without following the final symlink (for tar hardlinks).
    pub(super) fn lookup_node_nofollow(
        &self,
        components: &[Vec<u8>],
    ) -> Result<Option<usize>, ImageError> {
        let Some((last, parents)) = components.split_last() else {
            return Ok(Some(ROOT_NODE_IDX));
        };
        let Some(parent_dir) = self.lookup_existing_dir(parents)? else {
            return Ok(None);
        };
        let NodeBody::Directory(children) = &self.nodes[parent_dir].body else {
            return Ok(None);
        };
        Ok(children.get(last).map(|s| s.node))
    }

    /// Apply OCI opaque whiteout (`.wh..wh..opq`) to `dir_idx` for `layer`: removes all lower-
    /// layer entries while preserving any entries added or touched in `layer` itself.
    pub(super) fn apply_opaque_whiteout(&mut self, dir_idx: usize, layer: u32) {
        let mut dirs_to_prune = vec![dir_idx];
        while let Some(dir) = dirs_to_prune.pop() {
            if let NodeBody::Directory(children) = &mut self.nodes[dir].body {
                children.retain(|_, slot| {
                    if slot.created_layer >= layer {
                        true
                    } else if slot.touched_layer >= layer {
                        dirs_to_prune.push(slot.node);
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }

    /// Apply OCI single-entry whiteout (`.wh.<name>`) inside `dir_idx` for `layer`.
    pub(super) fn apply_single_whiteout(&mut self, dir_idx: usize, target_name: &[u8], layer: u32) {
        let mut prune_child_dir = None;
        if let NodeBody::Directory(children) = &mut self.nodes[dir_idx].body
            && let Some(&slot) = children.get(target_name)
            && slot.created_layer < layer
        {
            if slot.touched_layer < layer {
                children.remove(target_name);
            } else {
                prune_child_dir = Some(slot.node);
            }
        }
        if let Some(child_dir) = prune_child_dir
            && self.nodes[child_dir].kind.is_dir()
        {
            self.apply_opaque_whiteout(child_dir, layer);
        }
    }

    /// Stream and apply a single tar layer (raw or gzip-compressed) at 1-based `layer_idx`.
    pub(super) fn apply_tar_layer<S: BlobStore + ?Sized>(
        &mut self,
        store: &S,
        layer_reader: impl Read,
        layer_idx: u32,
        opts: &IngestOptions,
        budget: &IngestBudget,
    ) -> Result<(), ImageError> {
        let stream = MaybeGzipReader::new(layer_reader).map_err(|e| budget.map_err(e))?;
        if stream.is_empty() {
            return Ok(());
        }

        let bounded = LimitedReader::layer(stream, opts.max_layer_uncompressed_bytes, budget);
        let mut archive = Archive::new(bounded);
        let mut entry_count = 0u64;
        for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
            let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
            count_entry(&mut entry_count, opts.max_layer_entries, "tar layer")?;
            let entry_type = entry.header().entry_type();

            if matches!(
                entry_type,
                EntryType::XHeader
                    | EntryType::XGlobalHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }

            let raw_path = entry.path_bytes().into_owned();
            let components = normalize_path_components(&raw_path)?;

            // Extract metadata (incorporating PAX extensions if present) before reading payload.
            let meta = extract_tar_meta(&mut entry).map_err(|e| budget.map_err(e))?;

            let Some((name, parents)) = components.split_last() else {
                // Entry refers to root directory itself.
                if entry_type == EntryType::Directory {
                    let root = &mut self.nodes[ROOT_NODE_IDX];
                    root.mode = meta.mode;
                    root.uid = meta.uid;
                    root.gid = meta.gid;
                    root.mtime_sec = meta.mtime_sec;
                    root.mtime_nsec = meta.mtime_nsec;
                    root.xattrs = meta.xattrs;
                    continue;
                }
                return Err(ImageError::InvalidArchive(
                    "tar layer has non-directory entry at root path".into(),
                ));
            };

            // Handle OCI whiteouts.
            let parent_parts = parents.iter().map(Vec::as_slice);
            if name == b".wh..wh..opq" {
                check_image_path(parent_parts)?;
                let parent_dir = self.ensure_parent_dir(parents, layer_idx)?;
                self.apply_opaque_whiteout(parent_dir, layer_idx);
                continue;
            }
            if let Some(target_name) = name.strip_prefix(b".wh.") {
                // Ignore reserved AUFS metadata entries (`.wh..wh.*`).
                if target_name.is_empty() || target_name.starts_with(b".wh.") {
                    continue;
                }
                check_image_path(parent_parts.chain([target_name]))?;
                if let Some(parent_dir) = self.lookup_existing_dir(parents)? {
                    self.apply_single_whiteout(parent_dir, target_name, layer_idx);
                }
                continue;
            }
            check_image_path(parent_parts.chain([name.as_slice()]))?;

            let parent_dir = self.ensure_parent_dir(parents, layer_idx)?;

            match entry_type {
                EntryType::Directory => {
                    let existing_dir = match &self.nodes[parent_dir].body {
                        NodeBody::Directory(children) => children
                            .get(name)
                            .filter(|s| self.nodes[s.node].kind.is_dir())
                            .map(|s| s.node),
                        _ => None,
                    };

                    if let Some(dir_node) = existing_dir {
                        let node = &mut self.nodes[dir_node];
                        node.mode = meta.mode;
                        node.uid = meta.uid;
                        node.gid = meta.gid;
                        node.mtime_sec = meta.mtime_sec;
                        node.mtime_nsec = meta.mtime_nsec;
                        node.xattrs = meta.xattrs;
                        if let NodeBody::Directory(children) = &mut self.nodes[parent_dir].body
                            && let Some(slot) = children.get_mut(name)
                        {
                            slot.touched_layer = layer_idx;
                        }
                    } else {
                        let dir_node = self.alloc_node(Node {
                            kind: InodeKind::Directory,
                            mode: meta.mode,
                            uid: meta.uid,
                            gid: meta.gid,
                            mtime_sec: meta.mtime_sec,
                            mtime_nsec: meta.mtime_nsec,
                            rdev_major: 0,
                            rdev_minor: 0,
                            body: NodeBody::Directory(BTreeMap::new()),
                            xattrs: meta.xattrs,
                        })?;
                        self.insert_entry(parent_dir, name.clone(), dir_node, layer_idx)?;
                    }
                }
                EntryType::Regular | EntryType::Continuous => {
                    let size = entry.size();
                    let content = self
                        .read_file(store, &mut entry, size, opts)
                        .map_err(|e| budget.map_err(e))?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Regular,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Regular(content),
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Symlink => {
                    let target = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("symlink tar entry missing target".into())
                        })?
                        .into_owned();
                    check_symlink_target(&target)?;
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Symlink,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Symlink(target),
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Link => {
                    let link_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("hardlink tar entry missing target".into())
                        })?
                        .into_owned();
                    let target_components = normalize_path_components(&link_raw)?;
                    let Some(target_node) = self.lookup_node_nofollow(&target_components)? else {
                        return Err(ImageError::InvalidArchive(format!(
                            "hardlink target {:?} does not exist",
                            String::from_utf8_lossy(&link_raw)
                        )));
                    };
                    if self.nodes[target_node].kind.is_dir() {
                        return Err(ImageError::InvalidArchive(
                            "hardlink target cannot be a directory".into(),
                        ));
                    }
                    self.insert_entry(parent_dir, name.clone(), target_node, layer_idx)?;
                }
                EntryType::Char | EntryType::Block => {
                    let kind = if entry_type == EntryType::Char {
                        InodeKind::CharDevice
                    } else {
                        InodeKind::BlockDevice
                    };
                    let major = entry.header().device_major()?.unwrap_or(0);
                    let minor = entry.header().device_minor()?.unwrap_or(0);
                    let node_id = self.alloc_node(Node {
                        kind,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: major,
                        rdev_minor: minor,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                EntryType::Fifo => {
                    let node_id = self.alloc_node(Node {
                        kind: InodeKind::Fifo,
                        mode: meta.mode,
                        uid: meta.uid,
                        gid: meta.gid,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        rdev_major: 0,
                        rdev_minor: 0,
                        body: NodeBody::Special,
                        xattrs: meta.xattrs,
                    })?;
                    self.insert_entry(parent_dir, name.clone(), node_id, layer_idx)?;
                }
                other => {
                    return Err(ImageError::InvalidArchive(format!(
                        "unsupported tar entry type {other:?}"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Walk live `TreeState` structures to compute exact heap capacities and conservative
    /// container-node estimates.
    pub(super) fn memory_breakdown(&self) -> IngestMemoryBreakdown {
        let mut b = IngestMemoryBreakdown {
            nodes_vec_bytes: (self.nodes.capacity() * std::mem::size_of::<Node>()) as u64,
            nodes_len: self.nodes.len() as u64,
            nodes_cap: self.nodes.capacity() as u64,
            spool_buf_bytes: self.spool.as_ref().map_or(0, |w| w.capacity() as u64),
            ..IngestMemoryBreakdown::default()
        };

        let arc_overhead = (16 + std::mem::size_of::<Vec<u8>>()) as u64;
        for node in &self.nodes {
            b.xattr_bytes += (node.xattrs.capacity() * std::mem::size_of::<ImageXattr>()) as u64;
            for x in &node.xattrs {
                b.xattr_bytes += (x.name.capacity() + x.value.capacity()) as u64;
            }
            match &node.body {
                NodeBody::Directory(children) => {
                    b.dir_count += 1;
                    b.dirent_count += children.len() as u64;
                    b.dir_name_heap_bytes +=
                        children.keys().map(|k| k.capacity() as u64).sum::<u64>();
                    b.dir_btree_est_bytes +=
                        estimate_btree_bytes::<Vec<u8>, DirSlot>(children.len());
                }
                NodeBody::Regular(content) => match content {
                    FileContent::InMemory(arc) => {
                        b.in_memory_files += 1;
                        b.in_memory_payload_bytes += arc.capacity() as u64;
                        b.in_memory_arc_overhead_bytes += arc_overhead;
                    }
                    FileContent::Spooled { len, .. } => {
                        b.spooled_files += 1;
                        b.spooled_logical_bytes += *len as u64;
                    }
                    FileContent::Stored { slices, .. } => {
                        b.stored_files += 1;
                        b.stored_slices_bytes +=
                            (slices.capacity() * std::mem::size_of::<BlobSlice>()) as u64;
                    }
                    FileContent::DataBlob { .. } | FileContent::Packed { .. } => {}
                },
                NodeBody::Symlink(target) => {
                    b.symlink_bytes += target.capacity() as u64;
                }
                NodeBody::Special => {}
            }
        }

        b
    }
}
