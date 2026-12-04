use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_frames::PAGE_SIZE;

use super::node::validate_node_bounds;
use super::{ExtentBacking, ExtentEntry, ExtentKey, ExtentTreeNode, MAX_TREE_DEPTH};
use crate::error::SnapshotError;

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
