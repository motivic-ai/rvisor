use std::collections::BTreeMap;

use rvisor_blob::{BlobId, BlobStore};

use super::node::{validate_backing_for_pages, validate_node_bounds};
use super::{
    ExtentEntry, ExtentKey, ExtentTreeConfig, ExtentTreeNode, ExtentUpdate, InternalChild,
    MAX_TREE_DEPTH,
};
use crate::error::SnapshotError;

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
