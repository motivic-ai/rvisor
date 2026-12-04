//! Family-scoped arena blob storage ([`FamilyArenaStore`]), overlay reads, and copy-out promotion.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use rvisor_protocol::{BlobClass, BlobId};

use crate::error::BlobError;
use crate::hash::LeafManifest;
use crate::split::ExtentPacker;
use crate::store::{BlobMeta, BlobStore, LocalDirStore};
use crate::{DEFAULT_BLOB_CAP, IndexEnvelope};

use super::{
    EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree, ExtentWriteStats, FamilyId,
    SnapshotKind, SnapshotManifest, SnapshotMode, is_all_zero, required_height,
    slice_extent_source, split_runs_into_buckets, validate_blob_cap,
};

/// Statistics returned by [`FamilyArenaStore::delete_family_prefix`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FamilyPurgeStats {
    pub family_id: FamilyId,
    pub blobs_removed: usize,
    pub bytes_removed: u64,
    pub metadata_bytes_read: u64,
}

/// Statistics returned by [`FamilyArenaStore::copy_out_to_full`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CopyOutStats {
    pub source_manifest: BlobId,
    pub full_manifest: BlobId,
    pub memory_size: u64,
    pub write_stats: ExtentWriteStats,
    pub blobs_read_from_family: usize,
}

/// Combined read view falling back from a family arena store to the global shared blob store.
pub struct FamilyOverlayStore {
    family_store: Arc<dyn BlobStore>,
    shared_store: Arc<dyn BlobStore>,
}

impl FamilyOverlayStore {
    pub fn new(family_store: Arc<dyn BlobStore>, shared_store: Arc<dyn BlobStore>) -> Self {
        Self {
            family_store,
            shared_store,
        }
    }
}

impl BlobStore for FamilyOverlayStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.family_store.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        match self.family_store.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.shared_store.get(id),
            Err(err) => Err(err),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        match self.family_store.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.shared_store.get_range(id, offset, len),
            Err(err) => Err(err),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if let Some(meta) = self.family_store.head(id)? {
            return Ok(Some(meta));
        }
        self.shared_store.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.family_store.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut merged: BTreeMap<BlobId, BlobMeta> = BTreeMap::new();
        for (id, meta) in self.shared_store.list(class)? {
            merged.insert(id, meta);
        }
        // Family arena shadows shared store if a blob exists in both.
        for (id, meta) in self.family_store.list(class)? {
            merged.insert(id, meta);
        }
        Ok(merged.into_iter().collect())
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.family_store.store_leaf_manifest(id, manifest)
    }
}

/// Local filesystem arena manager keeping a global shared blob pool (`<root>/shared`) separate
/// from isolated per-family delta arenas (`<root>/families/<family_hex>`).
///
/// Packed delta blobs written into a family arena can never be referenced by any snapshot outside
/// that family. When all members of a family expire or exit, [`Self::delete_family_prefix`]
/// deletes the entire family directory in one prefix purge with zero mark traversal.
pub struct FamilyArenaStore {
    root: PathBuf,
    shared: Arc<LocalDirStore>,
    families: RwLock<HashMap<FamilyId, Arc<LocalDirStore>>>,
}

impl fmt::Debug for FamilyArenaStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .families
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("FamilyArenaStore")
            .field("root", &self.root)
            .field("open_families", &count)
            .finish()
    }
}

impl FamilyArenaStore {
    /// Open or create a [`FamilyArenaStore`] rooted at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("families"))?;
        let shared = Arc::new(LocalDirStore::open(root.join("shared"))?);
        Ok(Self {
            root,
            shared,
            families: RwLock::new(HashMap::new()),
        })
    }

    /// Return the global shared [`LocalDirStore`] (used for base images & full snapshots).
    pub fn shared_store(&self) -> Arc<LocalDirStore> {
        Arc::clone(&self.shared)
    }

    /// Return the isolated directory path for `family_id`.
    pub fn family_dir(&self, family_id: FamilyId) -> PathBuf {
        self.root.join("families").join(family_id.hex_dir_name())
    }

    /// Open or return the isolated [`LocalDirStore`] for `family_id`.
    pub fn family_store(&self, family_id: FamilyId) -> Result<Arc<LocalDirStore>, BlobError> {
        if let Some(existing) = self
            .families
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&family_id)
        {
            return Ok(Arc::clone(existing));
        }
        let mut guard = self.families.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&family_id) {
            return Ok(Arc::clone(existing));
        }
        let dir = self.family_dir(family_id);
        let store = Arc::new(LocalDirStore::open(dir)?);
        guard.insert(family_id, Arc::clone(&store));
        Ok(store)
    }

    /// Return an overlay [`BlobStore`] writing new blobs into `family_id` while reading from
    /// `family_id` first and falling back to the global shared store.
    pub fn overlay_store(&self, family_id: FamilyId) -> Result<Arc<FamilyOverlayStore>, BlobError> {
        let fam = self.family_store(family_id)?;
        Ok(Arc::new(FamilyOverlayStore::new(
            fam,
            Arc::clone(&self.shared) as Arc<dyn BlobStore>,
        )))
    }

    /// Return `(blob_count, total_bytes)` currently stored inside `family_id`'s arena.
    pub fn family_usage(&self, family_id: FamilyId) -> Result<(usize, u64), BlobError> {
        let dir = self.family_dir(family_id);
        if !dir.try_exists()? {
            return Ok((0, 0));
        }
        let fam = self.family_store(family_id)?;
        let items = fam.list(None)?;
        let bytes: u64 = items.iter().map(|(_, m)| m.size).sum();
        Ok((items.len(), bytes))
    }

    /// Delete an entire dead family arena by prefix with zero mark traversal and zero global
    /// root enumeration.
    pub fn delete_family_prefix(&self, family_id: FamilyId) -> Result<FamilyPurgeStats, BlobError> {
        // Hold the write lock across directory removal so concurrent `family_store(family_id)`
        // cannot reopen the directory while it is being unlinked.
        let mut guard = self.families.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&family_id);
        let dir = self.family_dir(family_id);
        if !dir.try_exists()? {
            return Ok(FamilyPurgeStats {
                family_id,
                blobs_removed: 0,
                bytes_removed: 0,
                metadata_bytes_read: 0,
            });
        }
        let (blobs_removed, bytes_removed) = count_dir_files(&dir)?;
        fs::remove_dir_all(&dir)?;
        Ok(FamilyPurgeStats {
            family_id,
            blobs_removed,
            bytes_removed,
            metadata_bytes_read: 0,
        })
    }

    /// Copy one snapshot out of `family_id` into a standalone [`SnapshotMode::Full`] snapshot
    /// in the global shared store (depending on ZERO family blobs so the family arena may then
    /// be dropped).
    pub fn copy_out_to_full(
        &self,
        family_id: FamilyId,
        snapshot_manifest_id: &BlobId,
        blob_cap: usize,
        preferred_hot_ranges: &[(u64, u64)],
    ) -> Result<CopyOutStats, BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        let fam = self.family_store(family_id)?;
        let overlay = FamilyOverlayStore::new(
            Arc::clone(&fam) as Arc<dyn BlobStore>,
            Arc::clone(&self.shared) as Arc<dyn BlobStore>,
        );
        let manifest = SnapshotManifest::load_from(&overlay, snapshot_manifest_id)?;

        // Ensure fs_root (and optional base_image) closures exist in shared store — fail closed!
        let mut family_blobs_read = std::collections::HashSet::<BlobId>::new();
        copy_closure_to_shared(
            &fam,
            &self.shared,
            &manifest.fs_root,
            &mut family_blobs_read,
        )?;
        if let Some(base_img) = manifest.base_image {
            copy_closure_to_shared(&fam, &self.shared, &base_img, &mut family_blobs_read)?;
        }

        let (full_mem_root, write_stats) = if let Some(mem_root) = manifest.memory_tree_root {
            let tree = ExtentTree::load(&overlay, mem_root, manifest.memory_size)?;
            let (full_tree, wstats) = rewrite_extent_tree_sparse(
                &tree,
                &fam,
                &overlay,
                self.shared.as_ref(),
                cap,
                preferred_hot_ranges,
                &mut family_blobs_read,
            )?;
            (Some(full_tree.root_blob()), wstats)
        } else {
            (None, ExtentWriteStats::default())
        };

        let full_gpu_root = if let Some(gpu_root) = manifest.gpu_tree_root {
            let gtree = ExtentTree::load(&overlay, gpu_root, manifest.gpu_size)?;
            let (full_gtree, _) = rewrite_extent_tree_sparse(
                &gtree,
                &fam,
                &overlay,
                self.shared.as_ref(),
                cap,
                &[],
                &mut family_blobs_read,
            )?;
            Some(full_gtree.root_blob())
        } else {
            None
        };

        let full_manifest = SnapshotManifest {
            parts: manifest.parts,
            mode: SnapshotMode::Full,
            kind: SnapshotKind::Durable,
            family_id: None,
            parent_snapshot: Some(*snapshot_manifest_id),
            base_image: manifest.base_image,
            fs_root: manifest.fs_root,
            memory_tree_root: full_mem_root,
            memory_size: manifest.memory_size,
            gpu_tree_root: full_gpu_root,
            gpu_size: manifest.gpu_size,
            schema_epoch: manifest.schema_epoch,
            arch: manifest.arch,
            created_unix_ms: manifest.created_unix_ms,
        };
        let (full_manifest_id, _) = full_manifest.store_to(self.shared.as_ref())?;

        Ok(CopyOutStats {
            source_manifest: *snapshot_manifest_id,
            full_manifest: full_manifest_id,
            memory_size: manifest.memory_size,
            write_stats,
            blobs_read_from_family: family_blobs_read.len(),
        })
    }
}

/// Rewrite a sparse [`ExtentTree`] from `overlay` into fresh cap-sized blobs in `dst` without
/// ever allocating a dense buffer sized to `tree.total_size()`.
///
/// Tracks every unique data blob read from `family` in `family_blobs_read`, and fails closed if
/// any [`ExtentSource::Peer`] run is encountered.
fn rewrite_extent_tree_sparse<S: BlobStore + ?Sized>(
    tree: &ExtentTree,
    family: &LocalDirStore,
    overlay: &FamilyOverlayStore,
    dst: &S,
    cap: usize,
    preferred_hot_ranges: &[(u64, u64)],
    family_blobs_read: &mut std::collections::HashSet<BlobId>,
) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
    let total_size = tree.total_size();
    let mut stats = ExtentWriteStats {
        dirty_bytes_submitted: total_size,
        ..ExtentWriteStats::default()
    };
    let mut raw_runs: Vec<ExtentRun> = Vec::new();
    let mut seen_blobs: HashMap<BlobId, u64> = HashMap::new();
    let mut written_pages: std::collections::HashSet<u64> = std::collections::HashSet::new();

    // Helper to read a sub-slice from an ExtentTree run while tracking family blob reads.
    let mut read_run_bytes = |run: &ExtentRun| -> Result<Vec<u8>, BlobError> {
        match run.source {
            ExtentSource::Zero => Ok(vec![0u8; run.len as usize]),
            ExtentSource::Blob {
                blob_id,
                blob_offset,
            } => {
                if !family_blobs_read.contains(&blob_id) && family.head(&blob_id)?.is_some() {
                    family_blobs_read.insert(blob_id);
                }
                overlay.get_range(&blob_id, u64::from(blob_offset), run.len as usize)
            }
            ExtentSource::Peer {
                worker_id,
                job_id,
                placement_epoch,
                ..
            } => Err(BlobError::InvalidFormat(format!(
                "cannot copy_out_to_full across ExtentSource::Peer run (worker={worker_id}, job={job_id:?}, epoch={})",
                placement_epoch.0
            ))),
        }
    };

    // 1. Pack non-zero hot ranges contiguously first if requested.
    if !preferred_hot_ranges.is_empty() {
        let mut hot_segments: Vec<(u64, Vec<u8>)> = Vec::new();
        for &(off, len) in preferred_hot_ranges {
            if len == 0 || off >= total_size {
                continue;
            }
            let start = (off / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
            let end = off
                .saturating_add(len)
                .div_ceil(EXTENT_PAGE_SIZE)
                .saturating_mul(EXTENT_PAGE_SIZE)
                .min(total_size);
            if end <= start {
                continue;
            }
            for run in tree.resolve_range(start, end - start)? {
                if run.source == ExtentSource::Zero {
                    continue;
                }
                let bytes = read_run_bytes(&run)?;
                let mut rel = 0usize;
                while rel < bytes.len() {
                    let page_off = run.guest_offset + rel as u64;
                    let page = &bytes[rel..rel + EXTENT_PAGE_SIZE as usize];
                    if !is_all_zero(page) && written_pages.insert(page_off) {
                        if let Some(last) = hot_segments.last_mut()
                            && last.0 + last.1.len() as u64 == page_off
                            && last.1.len() + EXTENT_PAGE_SIZE as usize <= cap
                        {
                            last.1.extend_from_slice(page);
                        } else {
                            hot_segments.push((page_off, page.to_vec()));
                        }
                    }
                    rel += EXTENT_PAGE_SIZE as usize;
                }
            }
        }
        if !hot_segments.is_empty() {
            let mut packer = ExtentPacker::new(dst, cap)?;
            for (_, data) in &hot_segments {
                packer.push(data)?;
            }
            let packed = packer.finish()?;
            for ((off, _), slices) in hot_segments.into_iter().zip(packed) {
                let mut cur = off;
                for s in slices {
                    let blob_end = u64::from(s.offset) + u64::from(s.len);
                    seen_blobs
                        .entry(s.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    raw_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(s.len),
                        source: ExtentSource::Blob {
                            blob_id: s.blob_id,
                            blob_offset: s.offset,
                        },
                    });
                    cur += u64::from(s.len);
                }
            }
        }
    }

    // 2. Stream remaining non-zero runs in cap-sized chunks so even huge sparse trees use O(cap) RAM.
    let mut packer = ExtentPacker::new(dst, cap)?;
    let mut pending_offsets: Vec<(u64, u64)> = Vec::new();
    for run in tree.all_runs() {
        if run.source == ExtentSource::Zero {
            continue;
        }
        // Process each run in at most `cap`-sized pieces.
        let mut r_off = 0u64;
        while r_off < run.len {
            let piece_len = (run.len - r_off).min(cap as u64);
            let sub_src = slice_extent_source(run.source, r_off)?;
            let sub_run = ExtentRun {
                guest_offset: run.guest_offset + r_off,
                len: piece_len,
                source: sub_src,
            };
            let bytes = read_run_bytes(&sub_run)?;
            let mut rel = 0usize;
            while rel < bytes.len() {
                let page_off = sub_run.guest_offset + rel as u64;
                let page = &bytes[rel..rel + EXTENT_PAGE_SIZE as usize];
                if !is_all_zero(page) && written_pages.insert(page_off) {
                    packer.push(page)?;
                    pending_offsets.push((page_off, EXTENT_PAGE_SIZE));
                }
                rel += EXTENT_PAGE_SIZE as usize;
            }
            r_off += piece_len;
        }
    }
    if !pending_offsets.is_empty() {
        let packed = packer.finish()?;
        for ((off, _), slices) in pending_offsets.into_iter().zip(packed) {
            let mut cur = off;
            for s in slices {
                let blob_end = u64::from(s.offset) + u64::from(s.len);
                seen_blobs
                    .entry(s.blob_id)
                    .and_modify(|m| *m = (*m).max(blob_end))
                    .or_insert(blob_end);
                raw_runs.push(ExtentRun {
                    guest_offset: cur,
                    len: u64::from(s.len),
                    source: ExtentSource::Blob {
                        blob_id: s.blob_id,
                        blob_offset: s.offset,
                    },
                });
                cur += u64::from(s.len);
            }
        }
    }

    stats.data_blobs_written = seen_blobs.len();
    stats.data_bytes_written = seen_blobs.values().sum();
    raw_runs.sort_by_key(|r| r.guest_offset);
    let bucketed = split_runs_into_buckets(&raw_runs);
    let height = required_height(total_size);
    let new_tree = ExtentTree::persist_from_buckets(
        dst,
        total_size,
        height,
        BTreeMap::new(),
        BTreeMap::new(),
        bucketed,
        &mut stats,
    )?;
    Ok((new_tree, stats))
}

fn copy_closure_to_shared(
    family: &LocalDirStore,
    shared: &LocalDirStore,
    root: &BlobId,
    family_blobs_read: &mut std::collections::HashSet<BlobId>,
) -> Result<(), BlobError> {
    let mut stack = vec![*root];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if shared.head(&id)?.is_some() {
            continue;
        }
        // Fail closed: if the blob is not in `shared`, it MUST be readable and valid in `family`.
        let bytes = family.get(&id)?;
        family_blobs_read.insert(id);
        if id.tag.class() == BlobClass::Index {
            let (_, refs) = IndexEnvelope::parse_refs(&bytes)?;
            for child in refs {
                stack.push(child);
            }
        }
        shared.put(&id, &bytes)?;
    }
    Ok(())
}

pub(super) fn count_dir_files(dir: &Path) -> Result<(usize, u64), BlobError> {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for sub in ["d", "i"] {
        let p = dir.join(sub);
        if !p.try_exists()? {
            continue;
        }
        for entry in fs::read_dir(&p)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_file() {
                let name = entry.file_name();
                if let Some(s) = name.to_str()
                    && !s.starts_with('.')
                    && !s.ends_with(".lm")
                {
                    count += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    Ok((count, bytes))
}
