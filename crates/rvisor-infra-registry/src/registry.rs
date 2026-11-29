//! Durable manifest registry, U8 template schema-upgrade mapping, and blob reservations.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rvisor_blob::BlobId;
use rvisor_protocol::ShapeClassId;

use crate::clock::{Clock, SystemClock};
use crate::error::RegistryError;
use crate::state::{
    BuildEntry, ManifestMetadata, RegistryState, ReservationEntry, ReservationId, SnapshotEntry,
    TemplateEntry, validate_blob_id,
};

const LOCK_STRIPES: usize = 64;

/// Thread-safe, durably persisted manifest registry.
///
/// Tracks all GC-rooted registry metadata:
/// - Templates with U8 `(name, schema_epoch)` upgrade mappings and pinned older manifests
/// - Retained snapshots (with optional expiration deadlines)
/// - Active warden builds
/// - Non-rooted manifest metadata cache (`shape_class`, `min_build`, `schema_epoch`)
/// - Active blob reservations for unversioned stores (`A:F12`)
///
/// Lock ordering: whenever both per-blob stripe locks and `state` are needed, stripe locks
/// are always acquired first in ascending stripe index order, then `state`.
pub struct ManifestRegistry {
    state_dir: Option<PathBuf>,
    clock: Arc<dyn Clock>,
    stripes: Box<[Mutex<()>; LOCK_STRIPES]>,
    state: Mutex<RegistryState>,
}

impl std::fmt::Debug for ManifestRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManifestRegistry")
            .field("state_dir", &self.state_dir)
            .finish()
    }
}

impl ManifestRegistry {
    /// Open or initialize a durable manifest registry persisted in `state_dir` using [`SystemClock`].
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, RegistryError> {
        Self::open_with_clock(state_dir, Arc::new(SystemClock))
    }

    /// Open or initialize a durable manifest registry persisted in `state_dir` with an injected [`Clock`].
    pub fn open_with_clock(
        state_dir: impl AsRef<Path>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, RegistryError> {
        let dir = state_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let loaded = RegistryState::load_from_dir(&dir)?;
        Ok(Self {
            state_dir: Some(dir),
            clock,
            stripes: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            state: Mutex::new(loaded),
        })
    }

    /// Create a purely in-memory registry (no disk persistence), useful for unit tests.
    pub fn in_memory(clock: Arc<dyn Clock>) -> Self {
        Self {
            state_dir: None,
            clock,
            stripes: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            state: Mutex::new(RegistryState::default()),
        }
    }

    /// Return the configured persistence directory, if any.
    pub fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    /// Return the clock used by this registry.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    // -------------------------------------------------------------------------
    // Templates & U8 schema-epoch upgrade mapping
    // -------------------------------------------------------------------------

    /// Register a new template or update an existing template to `(manifest, schema_epoch)`.
    ///
    /// If the template already exists at a different `schema_epoch`, the previous
    /// `(old_epoch, old_manifest)` is preserved in `pinned_manifests` until explicitly
    /// retired (U8).
    pub fn register_template(
        &self,
        name: impl Into<String>,
        manifest: BlobId,
        schema_epoch: u32,
    ) -> Result<TemplateEntry, RegistryError> {
        let name = name.into();
        validate_non_empty(&name, "template name")?;
        validate_blob_id(&manifest)?;

        self.mutate_and_persist(|state| {
            let entry = match state.templates.get_mut(&name) {
                Some(existing) => {
                    if existing.schema_epoch != schema_epoch {
                        upsert_pinned(
                            &mut existing.pinned_manifests,
                            existing.schema_epoch,
                            existing.current_manifest,
                        );
                        existing
                            .pinned_manifests
                            .retain(|(epoch, _)| *epoch != schema_epoch);
                        existing.schema_epoch = schema_epoch;
                    }
                    existing.current_manifest = manifest;
                    existing.clone()
                }
                None => {
                    let entry = TemplateEntry {
                        name: name.clone(),
                        current_manifest: manifest,
                        schema_epoch,
                        pinned_manifests: Vec::new(),
                    };
                    state.templates.insert(name, entry.clone());
                    entry
                }
            };
            Ok(entry)
        })
    }

    /// Record an upgraded schema-epoch manifest for an existing template (U8), promoting
    /// `(new_schema_epoch, new_manifest)` to `current_manifest` while keeping the prior
    /// `(old_epoch, old_manifest)` pinned until retired.
    pub fn upgrade_template(
        &self,
        name: &str,
        new_manifest: BlobId,
        new_schema_epoch: u32,
    ) -> Result<TemplateEntry, RegistryError> {
        validate_non_empty(name, "template name")?;
        validate_blob_id(&new_manifest)?;

        self.mutate_and_persist(|state| {
            let existing = state
                .templates
                .get_mut(name)
                .ok_or_else(|| RegistryError::NotFound(format!("template '{name}'")))?;

            if existing.schema_epoch != new_schema_epoch {
                upsert_pinned(
                    &mut existing.pinned_manifests,
                    existing.schema_epoch,
                    existing.current_manifest,
                );
                existing
                    .pinned_manifests
                    .retain(|(epoch, _)| *epoch != new_schema_epoch);
                existing.schema_epoch = new_schema_epoch;
            }
            existing.current_manifest = new_manifest;
            Ok(existing.clone())
        })
    }

    /// Pin a manifest for a specific `schema_epoch` on an existing template without
    /// changing its `current_manifest` (unless `schema_epoch == entry.schema_epoch`).
    pub fn pin_template_manifest(
        &self,
        name: &str,
        schema_epoch: u32,
        manifest: BlobId,
    ) -> Result<TemplateEntry, RegistryError> {
        validate_non_empty(name, "template name")?;
        validate_blob_id(&manifest)?;

        self.mutate_and_persist(|state| {
            let existing = state
                .templates
                .get_mut(name)
                .ok_or_else(|| RegistryError::NotFound(format!("template '{name}'")))?;

            if existing.schema_epoch == schema_epoch {
                existing.current_manifest = manifest;
            } else {
                upsert_pinned(&mut existing.pinned_manifests, schema_epoch, manifest);
            }
            Ok(existing.clone())
        })
    }

    /// Retire an older pinned `schema_epoch` from a template so its manifest drops out of GC roots.
    ///
    /// Returns `Ok(true)` if the pinned epoch existed and was removed, `Ok(false)` if not pinned,
    /// or `Err(InvalidInput)` if attempting to retire the template's active `current_manifest` epoch.
    pub fn retire_template_epoch(
        &self,
        name: &str,
        schema_epoch: u32,
    ) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| {
            let existing = state
                .templates
                .get_mut(name)
                .ok_or_else(|| RegistryError::NotFound(format!("template '{name}'")))?;

            if existing.schema_epoch == schema_epoch {
                return Err(RegistryError::InvalidInput(format!(
                    "cannot retire active current schema_epoch {schema_epoch} of template '{name}'"
                )));
            }

            let before = existing.pinned_manifests.len();
            existing
                .pinned_manifests
                .retain(|(epoch, _)| *epoch != schema_epoch);
            Ok(existing.pinned_manifests.len() < before)
        })
    }

    /// Delete a template (including all of its pinned epoch manifests) from the registry.
    pub fn delete_template(&self, name: &str) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.templates.remove(name).is_some()))
    }

    /// Fetch a template entry by name.
    pub fn get_template(&self, name: &str) -> Option<TemplateEntry> {
        let state = self.lock_state();
        state.templates.get(name).cloned()
    }

    /// Resolve a template's manifest for a specific `schema_epoch` (U8 mapping).
    pub fn resolve_template_for_epoch(&self, name: &str, schema_epoch: u32) -> Option<BlobId> {
        let state = self.lock_state();
        state
            .templates
            .get(name)
            .and_then(|entry| entry.manifest_for_epoch(schema_epoch))
    }

    /// Resolve the best template manifest compatible with a registered warden build's
    /// `[min_schema_epoch, max_schema_epoch]` window (U8).
    pub fn resolve_template_for_build(
        &self,
        template_name: &str,
        build_version: &str,
    ) -> Option<(u32, BlobId)> {
        let state = self.lock_state();
        let build = state.builds.get(build_version)?;
        let template = state.templates.get(template_name)?;
        template.best_manifest_for_epoch_range(build.min_schema_epoch, build.max_schema_epoch)
    }

    /// Resolve a template's manifest (current or specified `schema_epoch`) together with
    /// its cached [`ManifestMetadata`] in one lock acquisition.
    pub fn resolve_template_with_metadata(
        &self,
        name: &str,
        schema_epoch: Option<u32>,
    ) -> Option<(BlobId, Option<ManifestMetadata>)> {
        let state = self.lock_state();
        let entry = state.templates.get(name)?;
        let manifest = match schema_epoch {
            Some(epoch) => entry.manifest_for_epoch(epoch)?,
            None => entry.current_manifest,
        };
        let meta = state.manifest_metadata.get(&manifest).cloned();
        Some((manifest, meta))
    }

    /// List all templates in deterministic name order.
    pub fn list_templates(&self) -> Vec<TemplateEntry> {
        let state = self.lock_state();
        state.templates.values().cloned().collect()
    }

    // -------------------------------------------------------------------------
    // Retained Snapshots
    // -------------------------------------------------------------------------

    /// Register or replace a retained snapshot entry.
    pub fn register_snapshot(&self, entry: SnapshotEntry) -> Result<(), RegistryError> {
        validate_non_empty(&entry.snapshot_id, "snapshot_id")?;
        validate_blob_id(&entry.manifest)?;

        self.mutate_and_persist(|state| {
            state.snapshots.insert(entry.snapshot_id.clone(), entry);
            Ok(())
        })
    }

    /// Fetch a snapshot entry by ID (including if expired, until pruned or deleted).
    pub fn get_snapshot(&self, snapshot_id: &str) -> Option<SnapshotEntry> {
        let state = self.lock_state();
        state.snapshots.get(snapshot_id).cloned()
    }

    /// Delete a retained snapshot entry. Returns `true` if the snapshot existed.
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.snapshots.remove(snapshot_id).is_some()))
    }

    /// List all stored snapshot entries in deterministic ID order.
    pub fn list_snapshots(&self) -> Vec<SnapshotEntry> {
        let state = self.lock_state();
        state.snapshots.values().cloned().collect()
    }

    /// Remove expired snapshot entries from persisted registry metadata and return how many
    /// were removed. Note that GC excludes expired snapshots automatically even without pruning.
    pub fn prune_expired_snapshots(&self) -> Result<usize, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|state| {
            let before = state.snapshots.len();
            state.snapshots.retain(|_, snap| !snap.is_expired(now));
            Ok(before - state.snapshots.len())
        })
    }

    // -------------------------------------------------------------------------
    // Warden Builds
    // -------------------------------------------------------------------------

    /// Register or update a warden build entry.
    pub fn register_build(&self, entry: BuildEntry) -> Result<(), RegistryError> {
        validate_non_empty(&entry.build_version, "build_version")?;
        validate_blob_id(&entry.build_index)?;
        if entry.min_schema_epoch > entry.max_schema_epoch {
            return Err(RegistryError::InvalidInput(format!(
                "min_schema_epoch ({}) exceeds max_schema_epoch ({})",
                entry.min_schema_epoch, entry.max_schema_epoch
            )));
        }

        self.mutate_and_persist(|state| {
            state.builds.insert(entry.build_version.clone(), entry);
            Ok(())
        })
    }

    /// Fetch a warden build entry by version string.
    pub fn get_build(&self, build_version: &str) -> Option<BuildEntry> {
        let state = self.lock_state();
        state.builds.get(build_version).cloned()
    }

    /// Mark a registered warden build as active or inactive (inactive builds drop out of GC roots).
    pub fn set_build_active(&self, build_version: &str, active: bool) -> Result<(), RegistryError> {
        self.mutate_and_persist(|state| {
            let build = state
                .builds
                .get_mut(build_version)
                .ok_or_else(|| RegistryError::NotFound(format!("build '{build_version}'")))?;
            build.active = active;
            Ok(())
        })
    }

    /// Delete a warden build entry. Returns `true` if it existed.
    pub fn delete_build(&self, build_version: &str) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.builds.remove(build_version).is_some()))
    }

    /// List all warden builds in deterministic version order.
    pub fn list_builds(&self) -> Vec<BuildEntry> {
        let state = self.lock_state();
        state.builds.values().cloned().collect()
    }

    // -------------------------------------------------------------------------
    // Manifest Metadata Cache (non-GC-rooted)
    // -------------------------------------------------------------------------

    /// Cache metadata for a manifest so callers (such as `rvisor-infra-api`) can populate
    /// `JobCreateRequest.shape_class` and compatibility fields without parsing the manifest blob.
    ///
    /// Metadata cache entries are **not** GC roots.
    pub fn put_manifest_metadata(&self, meta: ManifestMetadata) -> Result<(), RegistryError> {
        validate_blob_id(&meta.manifest)?;
        validate_non_empty(&meta.min_build, "min_build")?;

        self.mutate_and_persist(|state| {
            state.manifest_metadata.insert(meta.manifest, meta);
            Ok(())
        })
    }

    /// Look up cached metadata for `manifest`.
    pub fn get_manifest_metadata(&self, manifest: &BlobId) -> Option<ManifestMetadata> {
        let state = self.lock_state();
        state.manifest_metadata.get(manifest).cloned()
    }

    /// Look up cached `shape_class` for `manifest`.
    pub fn shape_class_for_manifest(&self, manifest: &BlobId) -> Option<ShapeClassId> {
        let state = self.lock_state();
        state.manifest_metadata.get(manifest).map(|m| m.shape_class)
    }

    /// Remove cached metadata for `manifest`.
    pub fn delete_manifest_metadata(&self, manifest: &BlobId) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.manifest_metadata.remove(manifest).is_some()))
    }

    // -------------------------------------------------------------------------
    // Blob Reservations (unversioned-store GC serialisation, A:F12)
    // -------------------------------------------------------------------------

    /// Reserve `ids` for `ttl_ms` milliseconds so concurrent GC sweeps will not delete them
    /// before a manifest referencing them commits.
    ///
    /// Acquires per-blob stripe locks in ascending index order so reservation creation is
    /// strictly serialized against [`Self::delete_if_unreserved`] for the same `BlobId`.
    pub fn reserve_blobs(
        &self,
        ids: &[BlobId],
        ttl_ms: u64,
    ) -> Result<ReservationId, RegistryError> {
        for id in ids {
            validate_blob_id(id)?;
        }

        let mut stripe_indices: Vec<usize> = ids.iter().map(stripe_index).collect();
        stripe_indices.sort_unstable();
        stripe_indices.dedup();

        let _stripe_guards: Vec<_> = stripe_indices
            .into_iter()
            .map(|idx| self.stripes[idx].lock().unwrap_or_else(|e| e.into_inner()))
            .collect();

        let now = self.clock.now_unix_ms();
        let expires_unix_ms = now.saturating_add(ttl_ms);

        self.mutate_and_persist(|state| {
            // Opportunistically purge expired reservations on write.
            state.reservations.retain(|_, res| !res.is_expired(now));

            let id = ReservationId(state.next_reservation_id);
            state.next_reservation_id = state.next_reservation_id.saturating_add(1).max(1);

            let mut deduped = ids.to_vec();
            deduped.sort_unstable();
            deduped.dedup();

            state.reservations.insert(
                id,
                ReservationEntry {
                    id,
                    blob_ids: deduped,
                    expires_unix_ms,
                },
            );
            Ok(id)
        })
    }

    /// Release a previously created reservation. Returns `true` if the reservation existed.
    pub fn release_reservation(&self, res_id: ReservationId) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.reservations.remove(&res_id).is_some()))
    }

    /// Returns `true` if `id` is currently pinned by any non-expired reservation.
    pub fn is_blob_reserved(&self, id: &BlobId) -> bool {
        let now = self.clock.now_unix_ms();
        let state = self.lock_state();
        is_blob_reserved_locked(&state, id, now)
    }

    /// Serialize an unversioned (or versioned) blob deletion against concurrent
    /// [`Self::reserve_blobs`] calls for the same `BlobId`.
    ///
    /// Acquires the stripe lock for `id`, checks whether `id` is currently reserved,
    /// releases the registry state lock, and only invokes `delete_fn` while holding
    /// the per-blob stripe lock if `id` is NOT reserved.
    ///
    /// Returns `Ok(None)` if `id` is reserved (skipping `delete_fn`), or `Ok(Some(v))`
    /// with the result of `delete_fn`.
    pub fn delete_if_unreserved<F, T>(
        &self,
        id: &BlobId,
        delete_fn: F,
    ) -> Result<Option<T>, RegistryError>
    where
        F: FnOnce() -> Result<T, RegistryError>,
    {
        let _stripe_guard = self.stripes[stripe_index(id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let reserved = {
            let now = self.clock.now_unix_ms();
            let state = self.lock_state();
            is_blob_reserved_locked(&state, id, now)
        };

        if reserved {
            return Ok(None);
        }

        delete_fn().map(Some)
    }

    // -------------------------------------------------------------------------
    // GC Root Enumeration
    // -------------------------------------------------------------------------

    /// Collect all GC root [`BlobId`]s owned by this registry at `at_unix_ms`:
    /// - Every template's `current_manifest` and `pinned_manifests`
    /// - Every non-expired retained snapshot's `manifest`
    /// - Every active warden build's `build_index`
    /// - Every blob pinned by a non-expired reservation
    pub fn collect_roots(&self, at_unix_ms: u64) -> Vec<BlobId> {
        let state = self.lock_state();
        let mut seen = HashSet::new();
        let mut roots = Vec::new();

        for tpl in state.templates.values() {
            for id in tpl.all_manifests() {
                if seen.insert(id) {
                    roots.push(id);
                }
            }
        }

        for snap in state.snapshots.values() {
            if !snap.is_expired(at_unix_ms) && seen.insert(snap.manifest) {
                roots.push(snap.manifest);
            }
        }

        for build in state.builds.values() {
            if build.active && seen.insert(build.build_index) {
                roots.push(build.build_index);
            }
        }

        for res in state.reservations.values() {
            if !res.is_expired(at_unix_ms) {
                for &id in &res.blob_ids {
                    if seen.insert(id) {
                        roots.push(id);
                    }
                }
            }
        }

        roots
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Apply `mutate` to a staged state update and persist atomically to disk BEFORE
    /// committing the mutated state into memory, so an I/O failure never leaves memory
    /// ahead of disk.
    fn mutate_and_persist<F, T>(&self, mutate: F) -> Result<T, RegistryError>
    where
        F: FnOnce(&mut RegistryState) -> Result<T, RegistryError>,
    {
        let mut guard = self.lock_state();
        if let Some(dir) = &self.state_dir {
            let mut next = guard.clone();
            let result = mutate(&mut next)?;
            next.save_to_dir(dir)?;
            *guard = next;
            Ok(result)
        } else {
            mutate(&mut guard)
        }
    }
}

fn stripe_index(id: &BlobId) -> usize {
    (id.digest[0] as usize) & (LOCK_STRIPES - 1)
}

fn validate_non_empty(val: &str, field: &'static str) -> Result<(), RegistryError> {
    if val.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

fn upsert_pinned(pinned: &mut Vec<(u32, BlobId)>, schema_epoch: u32, manifest: BlobId) {
    if let Some((_, existing_id)) = pinned.iter_mut().find(|(e, _)| *e == schema_epoch) {
        *existing_id = manifest;
    } else {
        pinned.push((schema_epoch, manifest));
        pinned.sort_by_key(|(epoch, _)| *epoch);
    }
}

fn is_blob_reserved_locked(state: &RegistryState, id: &BlobId, now_unix_ms: u64) -> bool {
    state
        .reservations
        .values()
        .any(|res| !res.is_expired(now_unix_ms) && res.blob_ids.binary_search(id).is_ok())
}
