//! Durable manifest registry, template schema-epoch upgrade mapping, and blob reservations.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_blob::split::{WardenBuildTrustStore, verify_warden_build_manifest};
use rvisor_blob::{BlobClass, BlobError, BlobId, BlobStore};
use rvisor_protocol::{ProjectId, ShapeClassId};

use crate::clock::{Clock, SystemClock};
use crate::error::RegistryError;
use crate::family::FamilyRegistry;
use crate::state::{
    BuildEntry, ManifestMetadata, NamedImageEntry, NamedSnapshotEntry, RegistryState,
    ReservationEntry, ReservationId, SnapshotEntry, TemplateEntry, UnifiedStateStore,
    validate_blob_id, validate_object_name,
};

const LOCK_STRIPES: usize = 64;
const MAX_NAMED_LABELS: usize = 64;
const MAX_NAMED_DESCRIPTION_LEN: usize = 1024;
const MAX_NAMED_LABEL_KEY_LEN: usize = 128;
const MAX_NAMED_LABEL_VALUE_LEN: usize = 1024;
const MAX_NAMED_SNAPSHOT_ID_LEN: usize = 256;

struct RegistryInner {
    state: RegistryState,
    current_mark_epoch: u64,
    active_marks: BTreeSet<u64>,
    /// Tracks blobs whose reservations were explicitly released while one or more GC marks
    /// were in flight, mapping `BlobId -> current_mark_epoch` at release time. Any sweep
    /// whose `mark_epoch <= released_epoch` skips deleting the blob so a manifest committed
    /// after that mark started can never lose a reused old blob on an unversioned store.
    released_protection: HashMap<BlobId, u64>,
}

impl RegistryInner {
    fn new(state: RegistryState) -> Self {
        Self {
            state,
            current_mark_epoch: 0,
            active_marks: BTreeSet::new(),
            released_protection: HashMap::new(),
        }
    }

    fn prune_released_protection(&mut self) {
        match self.active_marks.first().copied() {
            None => self.released_protection.clear(),
            Some(min_active) => {
                self.released_protection
                    .retain(|_, &mut rel_epoch| rel_epoch >= min_active);
            }
        }
    }
}

/// RAII lease representing an active GC mark cycle.
///
/// While alive, any blob reservation released during this mark remains protected from
/// deletion by this mark's sweep; on drop, expired protection entries are pruned.
pub struct MarkLease {
    inner: Arc<Mutex<RegistryInner>>,
    epoch: u64,
}

impl std::fmt::Debug for MarkLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarkLease")
            .field("epoch", &self.epoch)
            .finish()
    }
}

impl MarkLease {
    /// Return the monotonic mark epoch assigned to this GC cycle.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for MarkLease {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_marks.remove(&self.epoch);
        guard.prune_released_protection();
    }
}

#[derive(Clone)]
struct BuildVerifier {
    trust_store: Arc<WardenBuildTrustStore>,
    blob_store: Arc<dyn BlobStore>,
}

enum ManifestPersistence {
    Standalone(PathBuf),
    Unified(Arc<UnifiedStateStore>),
}

impl ManifestPersistence {
    fn state_dir(&self) -> &Path {
        match self {
            Self::Standalone(dir) => dir.as_path(),
            Self::Unified(store) => store.state_dir(),
        }
    }

    fn save(&self, state: &RegistryState) -> Result<(), RegistryError> {
        match self {
            Self::Standalone(dir) => state.save_to_dir(dir),
            Self::Unified(store) => store.save_manifest(state),
        }
    }
}

/// Thread-safe, durably persisted manifest registry.
///
/// Tracks all GC-rooted registry metadata:
/// - Templates with `(name, schema_epoch)` upgrade mappings and pinned older manifests
/// - Retained snapshots (with optional expiration deadlines)
/// - Active warden builds
/// - Non-rooted manifest metadata cache (`shape_class`, `min_build`, `schema_epoch`)
/// - Active blob reservations for unversioned stores
///
/// Lock ordering: whenever both per-blob stripe locks and `inner` are needed, stripe locks
/// are always acquired first in ascending stripe index order, then `inner`.
pub struct ManifestRegistry {
    persistence: Option<ManifestPersistence>,
    clock: Arc<dyn Clock>,
    stripes: Box<[Mutex<()>; LOCK_STRIPES]>,
    inner: Arc<Mutex<RegistryInner>>,
    build_verifier: RwLock<Option<BuildVerifier>>,
}

impl std::fmt::Debug for ManifestRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManifestRegistry")
            .field("state_dir", &self.state_dir())
            .field("has_build_trust_store", &self.has_build_trust_store())
            .finish()
    }
}

/// Open or initialize a coupled `(`[`ManifestRegistry`]`, `[`FamilyRegistry`]`)` pair backed
/// by a single atomic, checksummed `<state_dir>/registry.state` file.
///
/// Mutations to either registry are serialized through the shared persistence coordinator and
/// persisted together via temp-file + `fsync` + atomic `rename(2)`.
pub fn open_unified_registries(
    state_dir: impl AsRef<Path>,
    clock: Arc<dyn Clock>,
) -> Result<(ManifestRegistry, FamilyRegistry), RegistryError> {
    let dir = state_dir.as_ref().to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let (manifest_state, family_bytes) = RegistryState::load_from_dir_with_family_bytes(&dir)?;
    let family_state = FamilyRegistry::decode_state_bytes(&family_bytes)?;
    let unified = Arc::new(UnifiedStateStore::new(
        dir,
        manifest_state.clone(),
        family_bytes,
    ));
    let manifest_reg =
        ManifestRegistry::from_unified(manifest_state, Arc::clone(&unified), Arc::clone(&clock));
    let family_reg = FamilyRegistry::from_unified(family_state, unified, clock);
    Ok((manifest_reg, family_reg))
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
            persistence: Some(ManifestPersistence::Standalone(dir)),
            clock,
            stripes: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            inner: Arc::new(Mutex::new(RegistryInner::new(loaded))),
            build_verifier: RwLock::new(None),
        })
    }

    pub(crate) fn from_unified(
        loaded: RegistryState,
        store: Arc<UnifiedStateStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            persistence: Some(ManifestPersistence::Unified(store)),
            clock,
            stripes: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            inner: Arc::new(Mutex::new(RegistryInner::new(loaded))),
            build_verifier: RwLock::new(None),
        }
    }

    /// Create a purely in-memory registry (no disk persistence), useful for unit tests.
    pub fn in_memory(clock: Arc<dyn Clock>) -> Self {
        Self {
            persistence: None,
            clock,
            stripes: Box::new(std::array::from_fn(|_| Mutex::new(()))),
            inner: Arc::new(Mutex::new(RegistryInner::new(RegistryState::default()))),
            build_verifier: RwLock::new(None),
        }
    }

    /// Configure a [`WardenBuildTrustStore`] and [`BlobStore`] so every [`Self::register_build`]
    /// call cryptographically verifies the `RVWB` build manifest, canonical chunk refs, metadata,
    /// and monotonic build ordering before mutating registry state.
    pub fn with_build_trust_store(
        self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        self.set_build_trust_store(trust_store, blob_store);
        self
    }

    /// Install or replace the active [`WardenBuildTrustStore`] and [`BlobStore`] used to verify
    /// signed warden builds (supports live key rotation on a running registry).
    pub fn set_build_trust_store(
        &self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) {
        let mut guard = self
            .build_verifier
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(BuildVerifier {
            trust_store,
            blob_store,
        });
    }

    /// Clear any configured [`WardenBuildTrustStore`], returning to unverified build registration.
    pub fn clear_build_trust_store(&self) {
        let mut guard = self
            .build_verifier
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    /// Return `true` if signed warden build verification is currently enabled.
    pub fn has_build_trust_store(&self) -> bool {
        self.build_verifier
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Return the configured persistence directory, if any.
    pub fn state_dir(&self) -> Option<&Path> {
        self.persistence
            .as_ref()
            .map(ManifestPersistence::state_dir)
    }

    /// Return the clock used by this registry.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    // -------------------------------------------------------------------------
    // Templates & schema-epoch upgrade mapping
    // -------------------------------------------------------------------------

    /// Register a new template or update an existing template to `(manifest, schema_epoch)`.
    ///
    /// If the template already exists at a different `schema_epoch`, the previous
    /// `(old_epoch, old_manifest)` is preserved in `pinned_manifests` until explicitly
    /// retired.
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

    /// Record an upgraded schema-epoch manifest for an existing template, promoting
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
        let inner = self.lock_inner();
        let state = &inner.state;
        state.templates.get(name).cloned()
    }

    /// Resolve a template's manifest for a specific `schema_epoch`.
    pub fn resolve_template_for_epoch(&self, name: &str, schema_epoch: u32) -> Option<BlobId> {
        let inner = self.lock_inner();
        let state = &inner.state;
        state
            .templates
            .get(name)
            .and_then(|entry| entry.manifest_for_epoch(schema_epoch))
    }

    /// Resolve the best template manifest compatible with a registered warden build's
    /// `[min_schema_epoch, max_schema_epoch]` window.
    pub fn resolve_template_for_build(
        &self,
        template_name: &str,
        build_version: &str,
    ) -> Option<(u32, BlobId)> {
        let inner = self.lock_inner();
        let state = &inner.state;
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
        let inner = self.lock_inner();
        let state = &inner.state;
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
        let inner = self.lock_inner();
        let state = &inner.state;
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
        let inner = self.lock_inner();
        let state = &inner.state;
        state.snapshots.get(snapshot_id).cloned()
    }

    /// Delete a retained snapshot entry. Returns `true` if the snapshot existed.
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<bool, RegistryError> {
        self.mutate_and_persist(|state| Ok(state.snapshots.remove(snapshot_id).is_some()))
    }

    /// List all stored snapshot entries in deterministic ID order.
    pub fn list_snapshots(&self) -> Vec<SnapshotEntry> {
        let inner = self.lock_inner();
        let state = &inner.state;
        state.snapshots.values().cloned().collect()
    }

    /// Remove expired snapshot entries (both retained snapshots and tenant-scoped named
    /// snapshots) from persisted registry metadata and return how many were removed.
    /// Note that GC excludes expired snapshots automatically even without pruning.
    pub fn prune_expired_snapshots(&self) -> Result<usize, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|state| {
            let before = state.snapshots.len() + state.named_snapshots.len();
            state.snapshots.retain(|_, snap| !snap.is_expired(now));
            state
                .named_snapshots
                .retain(|_, snap| !snap.is_expired(now));
            let after = state.snapshots.len() + state.named_snapshots.len();
            Ok(before - after)
        })
    }

    // -------------------------------------------------------------------------
    // Tenant-Scoped Named Images & Snapshots
    // -------------------------------------------------------------------------

    /// Create or update a tenant-scoped named image entry.
    ///
    /// Preserves the existing entry's `created_unix_ms` when updating an existing
    /// `(tenant_id, name)` if `entry.created_unix_ms == 0`, and populates `updated_unix_ms`
    /// from the registry clock if `0`.
    pub fn put_named_image(
        &self,
        mut entry: NamedImageEntry,
    ) -> Result<NamedImageEntry, RegistryError> {
        validate_object_name(&entry.name, "image name")?;
        validate_blob_id(&entry.image_blob)?;
        if entry.image_blob.tag.class() != BlobClass::Index {
            return Err(RegistryError::InvalidInput(
                "named image image_blob must be an index blob".into(),
            ));
        }
        if let Some(ref desc) = entry.description
            && desc.len() > MAX_NAMED_DESCRIPTION_LEN
        {
            return Err(RegistryError::InvalidInput(format!(
                "description exceeds maximum length of {MAX_NAMED_DESCRIPTION_LEN} bytes"
            )));
        }
        validate_labels(&entry.labels)?;

        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|state| {
            let key = (entry.tenant_id, entry.name.clone());
            if let Some(existing) = state.named_images.get(&key) {
                if entry.created_unix_ms == 0 {
                    entry.created_unix_ms = existing.created_unix_ms;
                }
            } else if entry.created_unix_ms == 0 {
                entry.created_unix_ms = now;
            }
            if entry.updated_unix_ms == 0 {
                entry.updated_unix_ms = now;
            }
            state.named_images.insert(key, entry.clone());
            Ok(entry)
        })
    }

    /// Fetch a tenant-scoped named image entry by `(tenant_id, name)`.
    pub fn get_named_image(&self, tenant_id: ProjectId, name: &str) -> Option<NamedImageEntry> {
        let inner = self.lock_inner();
        inner
            .state
            .named_images
            .get(&(tenant_id, name.to_owned()))
            .cloned()
    }

    /// Returns `true` if any tenant other than `tenant_id` owns a named image with `name`.
    pub fn has_named_image_for_other_tenant(&self, tenant_id: ProjectId, name: &str) -> bool {
        let inner = self.lock_inner();
        inner
            .state
            .named_images
            .keys()
            .any(|(tid, img_name)| *tid != tenant_id && img_name == name)
    }

    /// Delete a tenant-scoped named image entry. Returns `true` if it existed.
    pub fn delete_named_image(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<bool, RegistryError> {
        let key = (tenant_id, name.to_owned());
        self.mutate_and_persist(|state| Ok(state.named_images.remove(&key).is_some()))
    }

    /// List all named images belonging to `tenant_id` in deterministic name order.
    pub fn list_named_images(&self, tenant_id: ProjectId) -> Vec<NamedImageEntry> {
        let inner = self.lock_inner();
        inner
            .state
            .named_images
            .range(tenant_name_range(tenant_id))
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    /// Create or update a tenant-scoped named snapshot entry.
    ///
    /// Preserves the existing entry's `created_unix_ms` when updating an existing
    /// `(tenant_id, name)` if `entry.created_unix_ms == 0`, and populates `updated_unix_ms`
    /// from the registry clock if `0`.
    pub fn put_named_snapshot(
        &self,
        mut entry: NamedSnapshotEntry,
    ) -> Result<NamedSnapshotEntry, RegistryError> {
        validate_object_name(&entry.name, "snapshot name")?;
        validate_blob_id(&entry.manifest)?;
        if entry.manifest.tag.class() != BlobClass::Index {
            return Err(RegistryError::InvalidInput(
                "named snapshot manifest must be an index blob".into(),
            ));
        }
        if let Some(ref sid) = entry.snapshot_id {
            if sid.is_empty() {
                return Err(RegistryError::InvalidInput(
                    "snapshot_id must not be empty".into(),
                ));
            }
            if sid.len() > MAX_NAMED_SNAPSHOT_ID_LEN {
                return Err(RegistryError::InvalidInput(format!(
                    "snapshot_id exceeds maximum length of {MAX_NAMED_SNAPSHOT_ID_LEN} bytes"
                )));
            }
        }
        validate_labels(&entry.labels)?;

        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|state| {
            let key = (entry.tenant_id, entry.name.clone());
            if let Some(existing) = state.named_snapshots.get(&key) {
                if entry.created_unix_ms == 0 {
                    entry.created_unix_ms = existing.created_unix_ms;
                }
            } else if entry.created_unix_ms == 0 {
                entry.created_unix_ms = now;
            }
            if entry.updated_unix_ms == 0 {
                entry.updated_unix_ms = now;
            }
            state.named_snapshots.insert(key, entry.clone());
            Ok(entry)
        })
    }

    /// Fetch a tenant-scoped named snapshot entry by `(tenant_id, name)` (including if expired,
    /// until pruned or deleted).
    pub fn get_named_snapshot(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Option<NamedSnapshotEntry> {
        let inner = self.lock_inner();
        inner
            .state
            .named_snapshots
            .get(&(tenant_id, name.to_owned()))
            .cloned()
    }

    /// Delete a tenant-scoped named snapshot entry. Returns `true` if it existed.
    pub fn delete_named_snapshot(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<bool, RegistryError> {
        let key = (tenant_id, name.to_owned());
        self.mutate_and_persist(|state| Ok(state.named_snapshots.remove(&key).is_some()))
    }

    /// List all named snapshots belonging to `tenant_id` in deterministic name order.
    pub fn list_named_snapshots(&self, tenant_id: ProjectId) -> Vec<NamedSnapshotEntry> {
        let inner = self.lock_inner();
        inner
            .state
            .named_snapshots
            .range(tenant_name_range(tenant_id))
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    // -------------------------------------------------------------------------
    // Warden Builds
    // -------------------------------------------------------------------------

    /// Register or update a warden build entry.
    ///
    /// When a [`WardenBuildTrustStore`] is configured via [`Self::with_build_trust_store`] or
    /// [`Self::set_build_trust_store`], fetches and verifies the signed `RVWB` manifest blob
    /// (Ed25519 signature, canonical `IndexEnvelope::refs`, matching `build_version` and schema
    /// epoch window, immutable `build_index` for an already-registered version, and monotonic
    /// active version ordering) before mutating state.
    pub fn register_build(&self, entry: BuildEntry) -> Result<(), RegistryError> {
        validate_non_empty(&entry.build_version, "build_version")?;
        validate_blob_id(&entry.build_index)?;
        if entry.min_schema_epoch > entry.max_schema_epoch {
            return Err(RegistryError::InvalidInput(format!(
                "min_schema_epoch ({}) exceeds max_schema_epoch ({})",
                entry.min_schema_epoch, entry.max_schema_epoch
            )));
        }

        let verifier = self
            .build_verifier
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if let Some(ref v) = verifier {
            let manifest = verify_warden_build_manifest(
                v.blob_store.as_ref(),
                &entry.build_index,
                &v.trust_store,
            )
            .map_err(|err| match err {
                BlobError::Unauthorized(msg) => RegistryError::UnauthorizedBuild(msg),
                other => RegistryError::BuildVerificationFailed(other.to_string()),
            })?;

            if manifest.build_version != entry.build_version {
                return Err(RegistryError::BuildVerificationFailed(format!(
                    "manifest build_version '{}' does not match requested version '{}'",
                    manifest.build_version, entry.build_version
                )));
            }
            if manifest.min_schema_epoch != entry.min_schema_epoch
                || manifest.max_schema_epoch != entry.max_schema_epoch
            {
                return Err(RegistryError::BuildVerificationFailed(format!(
                    "manifest schema epoch range [{}..={}] does not match requested [{}..={}]",
                    manifest.min_schema_epoch,
                    manifest.max_schema_epoch,
                    entry.min_schema_epoch,
                    entry.max_schema_epoch
                )));
            }
        }

        let enforce_signed_policy = verifier.is_some();

        self.mutate_and_persist(|state| {
            if enforce_signed_policy {
                let candidate_ver = parse_build_version(&entry.build_version).ok_or_else(|| {
                    RegistryError::BuildVerificationFailed(format!(
                        "signed build_version '{}' is not a valid canonical version (expected v<major>[.<minor>[.<patch>]])",
                        entry.build_version
                    ))
                })?;

                if let Some(existing) = state.builds.get(&entry.build_version) {
                    if existing.build_index != entry.build_index {
                        return Err(RegistryError::BuildVerificationFailed(format!(
                            "signed build '{}' is already registered with a different build_index",
                            entry.build_version
                        )));
                    }
                } else if let Some(conflict) = state.builds.values().find(|other| {
                    parse_build_version(&other.build_version) == Some(candidate_ver)
                }) {
                    return Err(RegistryError::BuildVerificationFailed(format!(
                        "signed build '{}' conflicts with already-registered version alias '{}'",
                        entry.build_version, conflict.build_version
                    )));
                }

                if entry.active {
                    check_monotonic_activation(state, &entry.build_version, candidate_ver)?;
                }
            }
            state.builds.insert(entry.build_version.clone(), entry);
            Ok(())
        })
    }

    /// Fetch a warden build entry by version string.
    pub fn get_build(&self, build_version: &str) -> Option<BuildEntry> {
        let inner = self.lock_inner();
        let state = &inner.state;
        state.builds.get(build_version).cloned()
    }

    /// Mark a registered warden build as active or inactive (inactive builds drop out of GC roots).
    ///
    /// When a [`WardenBuildTrustStore`] is configured, activating a build (`active == true`)
    /// enforces canonical version parsing and monotonic anti-downgrade ordering against all
    /// currently active builds.
    pub fn set_build_active(&self, build_version: &str, active: bool) -> Result<(), RegistryError> {
        let enforce_signed_policy = self.has_build_trust_store();
        self.mutate_and_persist(|state| {
            if !state.builds.contains_key(build_version) {
                return Err(RegistryError::NotFound(format!("build '{build_version}'")));
            }
            if active && enforce_signed_policy {
                let candidate_ver = parse_build_version(build_version).ok_or_else(|| {
                    RegistryError::BuildVerificationFailed(format!(
                        "signed build_version '{build_version}' is not a valid canonical version (expected v<major>[.<minor>[.<patch>]])"
                    ))
                })?;
                check_monotonic_activation(state, build_version, candidate_ver)?;
            }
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
        let inner = self.lock_inner();
        let state = &inner.state;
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
        let inner = self.lock_inner();
        let state = &inner.state;
        state.manifest_metadata.get(manifest).cloned()
    }

    /// Look up cached `shape_class` for `manifest`.
    pub fn shape_class_for_manifest(&self, manifest: &BlobId) -> Option<ShapeClassId> {
        let inner = self.lock_inner();
        let state = &inner.state;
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
    /// # Reservation Invariant
    /// - **Coverage:** Pins each `BlobId` in `ids` against deletion during GC sweep (via both
    ///   `MarkResult::marked` and [`Self::delete_if_unreserved_for_mark`]). A reservation is a
    ///   pre-upload / pre-commit deletion pin rather than a committed root, so callers may
    ///   (and on unversioned stores must) reserve *before* calling `store.head` / `store.put`.
    /// - **Lifetime:** Acquires per-blob stripe locks in ascending index order so reservation
    ///   creation is mutually exclusive with [`Self::delete_if_unreserved`] and
    ///   [`Self::delete_if_unreserved_for_mark`] for the same `BlobId`. Protection holds from
    ///   before this method returns until either [`Self::release_reservation`] is called (which
    ///   extends protection through any already-active [`MarkLease`] epochs) or
    ///   `clock.now_unix_ms() >= expires_unix_ms`. Callers must complete root publication before
    ///   `expires_unix_ms - clock_slack_ms`, or re-reserve and re-check `store.head` first.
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
    ///
    /// If any GC mark cycle is currently in flight, atomically records release-epoch protection
    /// for all blobs in the reservation so that in-flight sweep(s) whose mark predated the
    /// manifest commit will not delete those blobs.
    pub fn release_reservation(&self, res_id: ReservationId) -> Result<bool, RegistryError> {
        let mut guard = self.lock_inner();
        let Some(removed_blobs) = guard
            .state
            .reservations
            .get(&res_id)
            .map(|r| r.blob_ids.clone())
        else {
            return Ok(false);
        };

        if let Some(persistence) = &self.persistence {
            let mut next = guard.state.clone();
            next.reservations.remove(&res_id);
            persistence.save(&next)?;
            guard.state = next;
        } else {
            guard.state.reservations.remove(&res_id);
        }

        if !guard.active_marks.is_empty() {
            let epoch = guard.current_mark_epoch;
            for id in removed_blobs {
                guard
                    .released_protection
                    .entry(id)
                    .and_modify(|e| {
                        if epoch > *e {
                            *e = epoch;
                        }
                    })
                    .or_insert(epoch);
            }
        }

        Ok(true)
    }

    /// Register the start of a GC mark cycle and return an RAII [`MarkLease`].
    ///
    /// Must be called BEFORE enumerating roots so any reservation released after mark starts
    /// remains protected until this sweep completes.
    pub fn begin_mark(&self) -> MarkLease {
        let mut guard = self.lock_inner();
        guard.current_mark_epoch = guard.current_mark_epoch.saturating_add(1);
        let epoch = guard.current_mark_epoch;
        guard.active_marks.insert(epoch);
        MarkLease {
            inner: Arc::clone(&self.inner),
            epoch,
        }
    }

    /// Returns `true` if `id` is currently pinned by any non-expired reservation.
    pub fn is_blob_reserved(&self, id: &BlobId) -> bool {
        let now = self.clock.now_unix_ms();
        let guard = self.lock_inner();
        is_blob_reserved_locked(&guard.state, id, now)
    }

    /// Returns `true` if `id` is pinned by an active reservation OR had a reservation
    /// released during/after `mark_epoch`.
    pub fn is_blob_protected_for_mark(&self, id: &BlobId, mark_epoch: u64) -> bool {
        let now = self.clock.now_unix_ms();
        let guard = self.lock_inner();
        is_blob_protected_locked(&guard, id, now, mark_epoch)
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
            let guard = self.lock_inner();
            is_blob_reserved_locked(&guard.state, id, now)
        };

        if reserved {
            return Ok(None);
        }

        delete_fn().map(Some)
    }

    /// Like [`Self::delete_if_unreserved`], but additionally protects blobs whose reservation
    /// was released at or after `mark_epoch` (preventing an already-started sweep from deleting
    /// a blob reused by a manifest committed after that mark began).
    pub fn delete_if_unreserved_for_mark<F, T>(
        &self,
        id: &BlobId,
        mark_epoch: u64,
        delete_fn: F,
    ) -> Result<Option<T>, RegistryError>
    where
        F: FnOnce() -> Result<T, RegistryError>,
    {
        let _stripe_guard = self.stripes[stripe_index(id)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let protected = {
            let now = self.clock.now_unix_ms();
            let guard = self.lock_inner();
            is_blob_protected_locked(&guard, id, now, mark_epoch)
        };

        if protected {
            return Ok(None);
        }

        delete_fn().map(Some)
    }

    // -------------------------------------------------------------------------
    // GC Root Enumeration
    // -------------------------------------------------------------------------

    /// Atomically collect both committed GC roots and non-expired pre-upload reservation pins
    /// under a single registry lock acquisition at `at_unix_ms`.
    ///
    /// Reading both sets atomically prevents a race where a registry-owned commit
    /// (`register_template`, `register_snapshot`, `register_build`) and its subsequent
    /// `release_reservation` interleave between reading committed roots and reading reservations.
    pub fn collect_committed_and_reserved(&self, at_unix_ms: u64) -> (Vec<BlobId>, Vec<BlobId>) {
        let inner = self.lock_inner();
        let state = &inner.state;
        let committed = collect_committed_roots_locked(state, at_unix_ms);
        let reserved = collect_reserved_blobs_locked(state, at_unix_ms);
        (committed, reserved)
    }

    /// Collect committed GC root [`BlobId`]s owned by this registry at `at_unix_ms`:
    /// - Every template's `current_manifest` and `pinned_manifests`
    /// - Every non-expired retained snapshot's `manifest`
    /// - Every active warden build's `build_index`
    ///
    /// Excludes pre-upload blob reservations (see [`Self::collect_reserved_blobs`]), because
    /// a reserved blob ID may not yet be uploaded to the store until the uploader finishes its
    /// `head`/`put` check.
    pub fn collect_committed_roots(&self, at_unix_ms: u64) -> Vec<BlobId> {
        let inner = self.lock_inner();
        collect_committed_roots_locked(&inner.state, at_unix_ms)
    }

    /// Collect all [`BlobId`]s currently pinned by non-expired blob reservations at `at_unix_ms`.
    pub fn collect_reserved_blobs(&self, at_unix_ms: u64) -> Vec<BlobId> {
        let inner = self.lock_inner();
        collect_reserved_blobs_locked(&inner.state, at_unix_ms)
    }

    /// Collect all GC root [`BlobId`]s owned by this registry at `at_unix_ms`:
    /// - Every template's `current_manifest` and `pinned_manifests`
    /// - Every non-expired retained snapshot's `manifest`
    /// - Every active warden build's `build_index`
    /// - Every blob pinned by a non-expired reservation
    pub fn collect_roots(&self, at_unix_ms: u64) -> Vec<BlobId> {
        let (mut roots, reserved) = self.collect_committed_and_reserved(at_unix_ms);
        let mut seen: HashSet<BlobId> = roots.iter().copied().collect();
        for id in reserved {
            if seen.insert(id) {
                roots.push(id);
            }
        }
        roots
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Apply `mutate` to a staged state update and persist atomically to disk BEFORE
    /// committing the mutated state into memory, so an I/O failure never leaves memory
    /// ahead of disk.
    fn mutate_and_persist<F, T>(&self, mutate: F) -> Result<T, RegistryError>
    where
        F: FnOnce(&mut RegistryState) -> Result<T, RegistryError>,
    {
        let mut guard = self.lock_inner();
        if let Some(persistence) = &self.persistence {
            let mut next = guard.state.clone();
            let result = mutate(&mut next)?;
            persistence.save(&next)?;
            guard.state = next;
            Ok(result)
        } else {
            mutate(&mut guard.state)
        }
    }
}

fn collect_committed_roots_locked(state: &RegistryState, at_unix_ms: u64) -> Vec<BlobId> {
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

    for img in state.named_images.values() {
        if seen.insert(img.image_blob) {
            roots.push(img.image_blob);
        }
    }

    for snap in state.named_snapshots.values() {
        if !snap.is_expired(at_unix_ms) && seen.insert(snap.manifest) {
            roots.push(snap.manifest);
        }
    }

    roots
}

fn collect_reserved_blobs_locked(state: &RegistryState, at_unix_ms: u64) -> Vec<BlobId> {
    let mut seen = HashSet::new();
    let mut reserved = Vec::new();

    for res in state.reservations.values() {
        if !res.is_expired(at_unix_ms) {
            for &id in &res.blob_ids {
                if seen.insert(id) {
                    reserved.push(id);
                }
            }
        }
    }

    reserved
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

fn validate_labels(labels: &BTreeMap<String, String>) -> Result<(), RegistryError> {
    if labels.len() > MAX_NAMED_LABELS {
        return Err(RegistryError::InvalidInput(format!(
            "labels exceeds maximum count of {MAX_NAMED_LABELS}"
        )));
    }
    for (k, v) in labels {
        if k.is_empty() {
            return Err(RegistryError::InvalidInput(
                "label key must not be empty".into(),
            ));
        }
        if k.len() > MAX_NAMED_LABEL_KEY_LEN {
            return Err(RegistryError::InvalidInput(format!(
                "label key exceeds maximum length of {MAX_NAMED_LABEL_KEY_LEN} bytes"
            )));
        }
        if v.len() > MAX_NAMED_LABEL_VALUE_LEN {
            return Err(RegistryError::InvalidInput(format!(
                "label value exceeds maximum length of {MAX_NAMED_LABEL_VALUE_LEN} bytes"
            )));
        }
    }
    Ok(())
}

type TenantNameRange = (Bound<(ProjectId, String)>, Bound<(ProjectId, String)>);

fn tenant_name_range(tenant_id: ProjectId) -> TenantNameRange {
    let start = Bound::Included((tenant_id, String::new()));
    let end = match tenant_id.checked_add(1) {
        Some(next) => Bound::Excluded((next, String::new())),
        None => Bound::Unbounded,
    };
    (start, end)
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

fn is_blob_protected_locked(
    inner: &RegistryInner,
    id: &BlobId,
    now_unix_ms: u64,
    mark_epoch: u64,
) -> bool {
    is_blob_reserved_locked(&inner.state, id, now_unix_ms)
        || inner
            .released_protection
            .get(id)
            .is_some_and(|&rel_epoch| rel_epoch >= mark_epoch)
}

fn check_monotonic_activation(
    state: &RegistryState,
    build_version: &str,
    candidate_ver: (u64, u64, u64),
) -> Result<(), RegistryError> {
    if let Some((highest_ver, highest_name)) = state
        .builds
        .values()
        .filter(|b| b.active)
        .filter_map(|b| {
            parse_build_version(&b.build_version).map(|parsed| (parsed, b.build_version.as_str()))
        })
        .max_by_key(|(parsed, _)| *parsed)
        && candidate_ver < highest_ver
    {
        return Err(RegistryError::BuildVerificationFailed(format!(
            "build version '{build_version}' regresses below active build '{highest_name}'"
        )));
    }
    Ok(())
}

fn parse_build_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.strip_prefix('v')?;
    let mut parts = trimmed.split('.');
    let major = parse_u64_digits(parts.next()?)?;
    let minor = match parts.next() {
        Some(p) => parse_u64_digits(p)?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(p) => parse_u64_digits(p)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_u64_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}
