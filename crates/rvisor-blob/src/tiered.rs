//! In-memory [`MemoryStore`] and multi-tier [`TieredStore`] caching abstraction.
//!
//! [`TieredStore`] layers an ordered sequence of [`BlobStore`] backends (for example:
//! RAM cache -> local disk -> regional S3 -> cross-region fallback S3) behind a single
//! [`BlobStore`] interface.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{BlobClass, BlobId};

use crate::DEFAULT_LEAF_SIZE;
use crate::error::BlobError;
use crate::frame::{FRAMED_MAGIC, decode_framed_header};
use crate::hash::LeafManifest;
use crate::store::{BlobMeta, BlobStore};

/// Current wall-clock time in milliseconds since Unix epoch, shifted by `offset_ms`.
pub(crate) fn now_unix_ms_with_offset(offset_ms: i64) -> u64 {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let base_i128 = i128::try_from(base).unwrap_or(i128::MAX);
    let adjusted = base_i128.saturating_add(i128::from(offset_ms));
    if adjusted <= 0 {
        0
    } else {
        u64::try_from(adjusted).unwrap_or(u64::MAX)
    }
}

#[derive(Clone, Debug)]
struct StoredBlob {
    data: Vec<u8>,
    last_written_unix_ms: u64,
    version_id: String,
}

/// Thread-safe in-memory [`BlobStore`] backed by a [`RwLock`]-guarded map with a
/// monotonically increasing version counter and millisecond write timestamps.
///
/// Suitable for RAM cache tiers in [`TieredStore`] and fast unit/integration tests.
pub struct MemoryStore {
    blobs: RwLock<HashMap<BlobId, StoredBlob>>,
    manifests: RwLock<HashMap<BlobId, LeafManifest>>,
    next_version: AtomicU64,
    clock_offset_ms: AtomicI64,
}

impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryStore")
            .field("len", &self.len())
            .field("next_version", &self.next_version.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryStore {
    /// Create an empty in-memory blob store.
    pub fn new() -> Self {
        Self {
            blobs: RwLock::new(HashMap::new()),
            manifests: RwLock::new(HashMap::new()),
            next_version: AtomicU64::new(1),
            clock_offset_ms: AtomicI64::new(0),
        }
    }

    /// Shift the store's reported `last_written_unix_ms` clock by `offset_ms` (useful in tests).
    pub fn set_clock_offset_ms(&self, offset_ms: i64) {
        self.clock_offset_ms.store(offset_ms, Ordering::Relaxed);
    }

    /// Number of blobs currently stored in memory.
    pub fn len(&self) -> usize {
        self.blobs.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` if no blobs are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total payload bytes currently stored across all blobs.
    pub fn total_bytes(&self) -> u64 {
        self.blobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|b| b.data.len() as u64)
            .sum()
    }

    /// Remove all blobs and leaf manifests from memory.
    pub fn clear(&self) {
        self.blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.manifests
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Store a verified [`LeafManifest`] sidecar for `id` in memory.
    pub fn put_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        manifest.verify_id(id)?;
        self.manifests
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*id, manifest.clone());
        Ok(())
    }

    /// Retrieve and verify the [`LeafManifest`] for `id`, falling back to computing it
    /// from the stored blob bytes if no sidecar was explicitly stored.
    pub fn get_leaf_manifest(&self, id: &BlobId) -> Result<LeafManifest, BlobError> {
        let _alg = id.tag.algorithm()?;
        if let Some(manifest) = self
            .manifests
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
        {
            manifest.verify_id(id)?;
            return Ok(manifest);
        }

        let raw = self.get(id)?;
        let (computed_id, manifest) =
            LeafManifest::compute(id.tag.class(), &raw, DEFAULT_LEAF_SIZE)?;
        if computed_id == *id {
            return Ok(manifest);
        }
        if raw.starts_with(&FRAMED_MAGIC)
            && let Ok(header) = decode_framed_header(&raw)
            && header.manifest.verify_id(id).is_ok()
        {
            return Ok(header.manifest);
        }
        Err(BlobError::BlobIdMismatch {
            expected: *id,
            actual: computed_id,
        })
    }
}

impl BlobStore for MemoryStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let _alg = id.tag.algorithm()?;
        let version_num = self.next_version.fetch_add(1, Ordering::Relaxed);
        let version_id = format!("mem-{version_num}");
        let last_written_unix_ms =
            now_unix_ms_with_offset(self.clock_offset_ms.load(Ordering::Relaxed));

        let meta = BlobMeta {
            size: data.len() as u64,
            last_written_unix_ms,
            version_id: Some(version_id.clone()),
        };

        let entry = StoredBlob {
            data: data.to_vec(),
            last_written_unix_ms,
            version_id,
        };
        self.blobs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(*id, entry);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let guard = self.blobs.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(id)
            .map(|b| b.data.clone())
            .ok_or(BlobError::NotFound(*id))
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let guard = self.blobs.read().unwrap_or_else(|e| e.into_inner());
        let blob = guard.get(id).ok_or(BlobError::NotFound(*id))?;
        let total = blob.data.len() as u64;
        let len_u64 = len as u64;
        let end = offset.checked_add(len_u64).ok_or(BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        if end > total {
            return Err(BlobError::OutOfBounds {
                offset,
                len: len_u64,
                total,
            });
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let start = usize::try_from(offset).map_err(|_| BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        let end_usize = usize::try_from(end).map_err(|_| BlobError::OutOfBounds {
            offset,
            len: len_u64,
            total,
        })?;
        Ok(blob.data[start..end_usize].to_vec())
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let guard = self.blobs.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(id).map(|b| BlobMeta {
            size: b.data.len() as u64,
            last_written_unix_ms: b.last_written_unix_ms,
            version_id: Some(b.version_id.clone()),
        }))
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut guard = self.blobs.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = guard.get(id) else {
            return Ok(false);
        };
        if let Some(expected) = expected_version
            && existing.version_id != expected
        {
            return Err(BlobError::VersionMismatch {
                id: *id,
                expected: expected.to_owned(),
                actual: Some(existing.version_id.clone()),
            });
        }
        guard.remove(id);
        drop(guard);
        self.manifests
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(true)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let guard = self.blobs.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(BlobId, BlobMeta)> = guard
            .iter()
            .filter(|(id, _)| class.is_none_or(|c| id.tag.class() == c))
            .map(|(id, b)| {
                (
                    *id,
                    BlobMeta {
                        size: b.data.len() as u64,
                        last_written_unix_ms: b.last_written_unix_ms,
                        version_id: Some(b.version_id.clone()),
                    },
                )
            })
            .collect();
        out.sort_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.put_leaf_manifest(id, manifest)
    }
}

/// Configuration for a single tier inside a [`TieredStore`].
#[derive(Clone)]
pub struct Tier {
    /// Human-readable tier name (e.g. `"ram"`, `"local-disk"`, `"regional-s3"`, `"remote-s3"`).
    pub name: String,
    /// Underlying [`BlobStore`] implementation.
    pub store: Arc<dyn BlobStore>,
    /// Whether `put` writes through to this tier.
    pub write_through: bool,
    /// Whether a full-blob read hit in a lower tier promotes the blob into this tier.
    pub populate_on_read: bool,
    /// Whether this tier counts toward write durability guarantees.
    pub durable: bool,
}

impl fmt::Debug for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tier")
            .field("name", &self.name)
            .field("write_through", &self.write_through)
            .field("populate_on_read", &self.populate_on_read)
            .field("durable", &self.durable)
            .finish()
    }
}

impl Tier {
    /// Create a tier with explicit store and default flags (`write_through: false`,
    /// `populate_on_read: false`, `durable: false`).
    pub fn new(name: impl Into<String>, store: Arc<dyn BlobStore>) -> Self {
        Self {
            name: name.into(),
            store,
            write_through: false,
            populate_on_read: false,
            durable: false,
        }
    }

    /// Create a non-durable cache tier (`write_through: true`, `populate_on_read: true`,
    /// `durable: false`).
    pub fn cache(name: impl Into<String>, store: Arc<dyn BlobStore>) -> Self {
        Self {
            name: name.into(),
            store,
            write_through: true,
            populate_on_read: true,
            durable: false,
        }
    }

    /// Create a durable primary tier (`write_through: true`, `populate_on_read: false`,
    /// `durable: true`).
    pub fn durable(name: impl Into<String>, store: Arc<dyn BlobStore>) -> Self {
        Self {
            name: name.into(),
            store,
            write_through: true,
            populate_on_read: false,
            durable: true,
        }
    }

    /// Create a read-only fallback tier (for example, a cross-region bucket read on local miss).
    pub fn fallback(name: impl Into<String>, store: Arc<dyn BlobStore>) -> Self {
        Self {
            name: name.into(),
            store,
            write_through: false,
            populate_on_read: false,
            durable: false,
        }
    }

    /// Set whether `put` writes through to this tier.
    pub fn with_write_through(mut self, write_through: bool) -> Self {
        self.write_through = write_through;
        self
    }

    /// Set whether full-blob reads from lower tiers promote into this tier.
    pub fn with_populate_on_read(mut self, populate_on_read: bool) -> Self {
        self.populate_on_read = populate_on_read;
        self
    }

    /// Set whether this tier counts as durable storage.
    pub fn with_durable(mut self, durable: bool) -> Self {
        self.durable = durable;
        self
    }
}

/// Ordered multi-tier [`BlobStore`] supporting read-through promotion, durable write-through,
/// cross-region fallback reads, targeted or full-stack deletes, and merged listings.
#[derive(Clone, Debug)]
pub struct TieredStore {
    tiers: Vec<Tier>,
    min_durable_writes: usize,
}

impl TieredStore {
    /// Construct a [`TieredStore`] from an ordered list of tiers (fastest/closest first).
    ///
    /// By default, if at least one tier is marked `durable: true`, `put` requires at least
    /// `1` durable tier write to succeed before returning `Ok` (and writes durable tiers
    /// before populating upper non-durable caches).
    pub fn new(tiers: Vec<Tier>) -> Result<Self, BlobError> {
        if tiers.is_empty() {
            return Err(BlobError::InvalidConfig(
                "TieredStore requires at least one tier".into(),
            ));
        }
        let has_durable = tiers.iter().any(|t| t.durable);
        let min_durable_writes = usize::from(has_durable);
        Ok(Self {
            tiers,
            min_durable_writes,
        })
    }

    /// Override the minimum number of `durable` tiers that must succeed on `put`.
    pub fn with_min_durable_writes(mut self, min_durable_writes: usize) -> Result<Self, BlobError> {
        let durable_count = self.tiers.iter().filter(|t| t.durable).count();
        if min_durable_writes > durable_count {
            return Err(BlobError::InvalidConfig(format!(
                "min_durable_writes ({min_durable_writes}) exceeds durable tier count ({durable_count})"
            )));
        }
        self.min_durable_writes = min_durable_writes;
        Ok(self)
    }

    /// Return the configured tiers in lookup order.
    pub fn tiers(&self) -> &[Tier] {
        &self.tiers
    }

    /// Return the required minimum number of durable tier writes per `put`.
    pub fn min_durable_writes(&self) -> usize {
        self.min_durable_writes
    }

    /// Fetch the full blob for `id`, returning `(bytes, hit_tier_name)` and promoting into
    /// upper tiers with `populate_on_read == true`.
    pub fn get_with_source(&self, id: &BlobId) -> Result<(Vec<u8>, String), BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut first_error: Option<BlobError> = None;

        for (idx, tier) in self.tiers.iter().enumerate() {
            match tier.store.get(id) {
                Ok(bytes) => {
                    // Promote full blob bottom-up into upper `populate_on_read` tiers.
                    for upper in self.tiers[..idx].iter().rev() {
                        if upper.populate_on_read {
                            let _ = upper.store.put(id, &bytes);
                        }
                    }
                    return Ok((bytes, tier.name.clone()));
                }
                Err(BlobError::NotFound(_)) => continue,
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        Err(first_error.unwrap_or(BlobError::NotFound(*id)))
    }

    /// Query metadata strictly from `durable` tiers in order (authoritative for GC freshness
    /// and version checks).
    pub fn head_durable(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut first_error: Option<BlobError> = None;

        for tier in self.tiers.iter().filter(|t| t.durable) {
            match tier.store.head(id) {
                Ok(Some(meta)) => return Ok(Some(meta)),
                Ok(None) => continue,
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(None)
        }
    }

    /// Delete `id` from a single named tier.
    pub fn delete_from_tier(
        &self,
        tier_name: &str,
        id: &BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, BlobError> {
        let _alg = id.tag.algorithm()?;
        let tier = self
            .tiers
            .iter()
            .find(|t| t.name == tier_name)
            .ok_or_else(|| BlobError::InvalidConfig(format!("unknown tier {tier_name:?}")))?;
        tier.store.delete(id, expected_version)
    }

    /// Delete `id` from the specified subset of named tiers.
    pub fn delete_from_tiers(
        &self,
        tier_names: &[&str],
        id: &BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, BlobError> {
        let _alg = id.tag.algorithm()?;
        // Validate all requested tier names up front before mutating any tier.
        let mut indices = Vec::with_capacity(tier_names.len());
        for &name in tier_names {
            let idx = self
                .tiers
                .iter()
                .position(|t| t.name == name)
                .ok_or_else(|| BlobError::InvalidConfig(format!("unknown tier {name:?}")))?;
            indices.push(idx);
        }

        let mut any_deleted = false;
        for idx in indices {
            if self.tiers[idx].store.delete(id, expected_version)? {
                any_deleted = true;
            }
        }
        Ok(any_deleted)
    }

    /// List blobs stored in a single named tier.
    pub fn list_tier(
        &self,
        tier_name: &str,
        class: Option<BlobClass>,
    ) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let tier = self
            .tiers
            .iter()
            .find(|t| t.name == tier_name)
            .ok_or_else(|| BlobError::InvalidConfig(format!("unknown tier {tier_name:?}")))?;
        tier.store.list(class)
    }
}

impl BlobStore for TieredStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let _alg = id.tag.algorithm()?;

        // Phase 1: Write durable tiers first so upper caches never observe an uncommitted blob
        // when a durable write fails.
        let mut durable_successes = 0usize;
        let mut durable_meta: Option<BlobMeta> = None;
        let mut durable_errors: Vec<String> = Vec::new();

        for tier in self.tiers.iter().filter(|t| t.durable) {
            match tier.store.put(id, data) {
                Ok(meta) => {
                    durable_successes += 1;
                    if durable_meta.is_none() {
                        durable_meta = Some(meta);
                    }
                }
                Err(err) => {
                    durable_errors.push(format!("{}: {err}", tier.name));
                }
            }
        }

        if durable_successes < self.min_durable_writes {
            return Err(BlobError::DurabilityNotMet(format!(
                "succeeded on {durable_successes}/{} required durable tiers; errors: [{}]",
                self.min_durable_writes,
                durable_errors.join("; ")
            )));
        }

        // Phase 2: Write non-durable `write_through` tiers bottom-up (e.g. disk before RAM).
        let mut cache_meta: Option<BlobMeta> = None;
        let mut last_cache_err: Option<BlobError> = None;
        let mut had_cache_target = false;

        for tier in self
            .tiers
            .iter()
            .rev()
            .filter(|t| !t.durable && t.write_through)
        {
            had_cache_target = true;
            match tier.store.put(id, data) {
                Ok(meta) => {
                    if cache_meta.is_none() {
                        cache_meta = Some(meta);
                    }
                }
                Err(err) => {
                    last_cache_err = Some(err);
                }
            }
        }

        if let Some(meta) = durable_meta {
            return Ok(meta);
        }
        if let Some(meta) = cache_meta {
            return Ok(meta);
        }
        if let Some(err) = last_cache_err {
            return Err(err);
        }
        if !had_cache_target {
            return Err(BlobError::InvalidConfig(
                "TieredStore has no writable tiers (no durable or write_through tier configured)"
                    .into(),
            ));
        }
        Err(BlobError::DurabilityNotMet(
            "no tier accepted the write".into(),
        ))
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_with_source(id).map(|(bytes, _)| bytes)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut first_error: Option<BlobError> = None;

        for tier in &self.tiers {
            match tier.store.get_range(id, offset, len) {
                Ok(bytes) => return Ok(bytes),
                Err(BlobError::NotFound(_)) => continue,
                Err(err @ BlobError::OutOfBounds { .. }) => return Err(err),
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        Err(first_error.unwrap_or(BlobError::NotFound(*id)))
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        let _alg = id.tag.algorithm()?;
        let mut first_error: Option<BlobError> = None;

        for tier in &self.tiers {
            match tier.store.head(id) {
                Ok(Some(meta)) => return Ok(Some(meta)),
                Ok(None) => continue,
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(None)
        }
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        let _alg = id.tag.algorithm()?;
        let has_durable = self.tiers.iter().any(|t| t.durable);

        if has_durable {
            // Conditional version tokens belong to durable tiers; execute durable deletes first.
            let mut any_deleted = false;
            for tier in self.tiers.iter().filter(|t| t.durable) {
                if tier.store.delete(id, expected_version)? {
                    any_deleted = true;
                }
            }
            // Invalidate non-durable cache tiers unconditionally once durable delete
            // passes version checks; never delete from read-only fallback tiers
            // (`!durable && !write_through && !populate_on_read`).
            for tier in self
                .tiers
                .iter()
                .filter(|t| !t.durable && (t.write_through || t.populate_on_read))
            {
                if tier.store.delete(id, None)? {
                    any_deleted = true;
                }
            }
            return Ok(any_deleted);
        }

        // No durable tiers configured: delete bottom-up across all tiers.
        let mut any_deleted = false;
        for tier in self.tiers.iter().rev() {
            if tier.store.delete(id, expected_version)? {
                any_deleted = true;
            }
        }
        Ok(any_deleted)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut merged: BTreeMap<BlobId, (bool, BlobMeta)> = BTreeMap::new();

        for tier in &self.tiers {
            for (id, meta) in tier.store.list(class)? {
                match merged.get(&id) {
                    None => {
                        merged.insert(id, (tier.durable, meta));
                    }
                    Some((existing_durable, existing_meta)) => {
                        let replace = (!*existing_durable && tier.durable)
                            || (*existing_durable == tier.durable
                                && meta.last_written_unix_ms > existing_meta.last_written_unix_ms);
                        if replace {
                            merged.insert(id, (tier.durable, meta));
                        }
                    }
                }
            }
        }

        Ok(merged
            .into_iter()
            .map(|(id, (_, meta))| (id, meta))
            .collect())
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        manifest.verify_id(id)?;

        let mut durable_successes = 0usize;
        let mut durable_errors: Vec<String> = Vec::new();
        for tier in self.tiers.iter().filter(|t| t.durable) {
            match tier.store.store_leaf_manifest(id, manifest) {
                Ok(()) => durable_successes += 1,
                Err(err) => durable_errors.push(format!("{}: {err}", tier.name)),
            }
        }
        if durable_successes < self.min_durable_writes {
            return Err(BlobError::DurabilityNotMet(format!(
                "store_leaf_manifest succeeded on {durable_successes}/{} required durable tiers; errors: [{}]",
                self.min_durable_writes,
                durable_errors.join("; ")
            )));
        }

        let mut cache_succeeded = false;
        let mut last_cache_err: Option<BlobError> = None;
        for tier in self
            .tiers
            .iter()
            .rev()
            .filter(|t| !t.durable && t.write_through)
        {
            match tier.store.store_leaf_manifest(id, manifest) {
                Ok(()) => cache_succeeded = true,
                Err(err) => last_cache_err = Some(err),
            }
        }

        if durable_successes > 0 || cache_succeeded {
            return Ok(());
        }
        if let Some(err) = last_cache_err {
            return Err(err);
        }
        Ok(())
    }
}
