//! Durable registry state types and crash-safe atomic binary persistence.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rvisor_blob::{BlobClass, BlobId, hash_data};
use rvisor_common::bin::BinReader;
use rvisor_common::fs::atomic_write_file;
use rvisor_protocol::{ProjectId, ShapeClassId};

use crate::error::RegistryError;

/// Magic header identifying a serialized registry state snapshot (`"RVRG"`).
pub const STATE_MAGIC: [u8; 4] = *b"RVRG";

/// Current binary format version for persisted registry state.
///
/// Format v3 embeds tenant-scoped named images and named snapshots together with the optional
/// serialized family-registry payload inside the same checksummed atomic `registry.state` file.
pub const STATE_VERSION: u16 = 3;

/// Filename stored inside `state_dir`.
pub const STATE_FILE_NAME: &str = "registry.state";

const STATE_HEADER_LEN: usize = 8; // magic(4) + version(2) + flags(2)
const STATE_CHECKSUM_LEN: usize = 32; // SHA-256 leaf digest over body

/// Monotonically allocated identifier for an active blob reservation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct ReservationId(pub u64);

/// Registered template entry with schema-epoch upgrade mapping.
///
/// When a new warden build becomes current, an upgraded template manifest is promoted
/// to `current_manifest` at the new `schema_epoch` while previous `(schema_epoch, BlobId)`
/// versions remain in `pinned_manifests` until explicitly retired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TemplateEntry {
    pub name: String,
    pub current_manifest: BlobId,
    pub schema_epoch: u32,
    pub pinned_manifests: Vec<(u32, BlobId)>,
}

impl TemplateEntry {
    /// Resolve the manifest for a specific `schema_epoch`, checking `current_manifest`
    /// first and then `pinned_manifests`.
    pub fn manifest_for_epoch(&self, schema_epoch: u32) -> Option<BlobId> {
        if self.schema_epoch == schema_epoch {
            return Some(self.current_manifest);
        }
        self.pinned_manifests
            .iter()
            .find(|(epoch, _)| *epoch == schema_epoch)
            .map(|(_, id)| *id)
    }

    /// Resolve the highest-epoch manifest compatible with `[min_epoch, max_epoch]`.
    pub fn best_manifest_for_epoch_range(
        &self,
        min_epoch: u32,
        max_epoch: u32,
    ) -> Option<(u32, BlobId)> {
        let mut best: Option<(u32, BlobId)> = None;
        if (min_epoch..=max_epoch).contains(&self.schema_epoch) {
            best = Some((self.schema_epoch, self.current_manifest));
        }
        for &(epoch, id) in &self.pinned_manifests {
            if (min_epoch..=max_epoch).contains(&epoch)
                && best.is_none_or(|(best_epoch, _)| epoch > best_epoch)
            {
                best = Some((epoch, id));
            }
        }
        best
    }

    /// Iterate over all GC-rooted manifest [`BlobId`]s belonging to this template
    /// (`current_manifest` plus all `pinned_manifests`).
    pub fn all_manifests(&self) -> impl Iterator<Item = BlobId> + '_ {
        std::iter::once(self.current_manifest)
            .chain(self.pinned_manifests.iter().map(|(_, id)| *id))
    }
}

/// Retained snapshot entry rooted in the registry until deleted or expired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotEntry {
    pub snapshot_id: String,
    pub tenant_id: ProjectId,
    pub manifest: BlobId,
    pub created_unix_ms: u64,
    pub expires_unix_ms: Option<u64>,
}

impl SnapshotEntry {
    /// Returns `true` if this snapshot has an expiration deadline at or before `now_unix_ms`.
    pub fn is_expired(&self, now_unix_ms: u64) -> bool {
        self.expires_unix_ms.is_some_and(|exp| now_unix_ms >= exp)
    }
}

/// Registered warden build entry; active builds remain GC roots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildEntry {
    pub build_version: String,
    pub build_index: BlobId,
    pub min_schema_epoch: u32,
    pub max_schema_epoch: u32,
    pub active: bool,
}

/// Cached manifest metadata allowing the API front to populate `JobCreateRequest.shape_class`
/// and compatibility checks without fetching and parsing manifests on every create.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestMetadata {
    pub manifest: BlobId,
    pub shape_class: ShapeClassId,
    pub min_build: String,
    pub schema_epoch: u32,
}

/// Active blob reservation pinning old blobs across concurrent GC sweeps on unversioned stores.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReservationEntry {
    pub id: ReservationId,
    pub blob_ids: Vec<BlobId>,
    pub expires_unix_ms: u64,
}

impl ReservationEntry {
    /// Returns `true` if the reservation has expired at `now_unix_ms`.
    pub fn is_expired(&self, now_unix_ms: u64) -> bool {
        now_unix_ms >= self.expires_unix_ms
    }
}

/// Tenant-scoped named image entry rooted in the registry until deleted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedImageEntry {
    pub tenant_id: ProjectId,
    pub name: String,
    pub image_blob: BlobId,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub description: Option<String>,
    pub labels: BTreeMap<String, String>,
}

/// Tenant-scoped named snapshot entry rooted in the registry until deleted or expired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedSnapshotEntry {
    pub tenant_id: ProjectId,
    pub name: String,
    pub manifest: BlobId,
    pub snapshot_id: Option<String>,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub expires_unix_ms: Option<u64>,
    pub labels: BTreeMap<String, String>,
}

impl NamedSnapshotEntry {
    /// Returns `true` if this named snapshot has an expiration deadline at or before `now_unix_ms`.
    pub fn is_expired(&self, now_unix_ms: u64) -> bool {
        self.expires_unix_ms.is_some_and(|exp| now_unix_ms >= exp)
    }
}

/// Complete durable state persisted by [`crate::ManifestRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryState {
    pub next_reservation_id: u64,
    pub templates: BTreeMap<String, TemplateEntry>,
    pub snapshots: BTreeMap<String, SnapshotEntry>,
    pub builds: BTreeMap<String, BuildEntry>,
    pub manifest_metadata: BTreeMap<BlobId, ManifestMetadata>,
    pub reservations: BTreeMap<ReservationId, ReservationEntry>,
    pub named_images: BTreeMap<(ProjectId, String), NamedImageEntry>,
    pub named_snapshots: BTreeMap<(ProjectId, String), NamedSnapshotEntry>,
}

impl Default for RegistryState {
    fn default() -> Self {
        Self {
            next_reservation_id: 1,
            templates: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            builds: BTreeMap::new(),
            manifest_metadata: BTreeMap::new(),
            reservations: BTreeMap::new(),
            named_images: BTreeMap::new(),
            named_snapshots: BTreeMap::new(),
        }
    }
}

const MAX_OBJECT_NAME_LEN: usize = 128;

/// Validate a tenant-scoped named object identifier (image name or snapshot name).
///
/// Must be non-empty, at most 128 ASCII bytes, start with an ASCII alphanumeric character,
/// contain only `[a-zA-Z0-9._-]`, and never contain `".."`.
pub(crate) fn validate_object_name(name: &str, field: &str) -> Result<(), RegistryError> {
    if name.is_empty() {
        return Err(RegistryError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }
    if name.len() > MAX_OBJECT_NAME_LEN {
        return Err(RegistryError::InvalidInput(format!(
            "{field} exceeds maximum length of {MAX_OBJECT_NAME_LEN} bytes"
        )));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(RegistryError::InvalidInput(format!(
            "{field} must start with an ASCII letter or digit"
        )));
    }
    if name.contains("..") {
        return Err(RegistryError::InvalidInput(format!(
            "{field} must not contain '..'"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(RegistryError::InvalidInput(format!(
            "{field} may contain only ASCII letters, digits, '.', '_', and '-'"
        )));
    }
    Ok(())
}

/// Validate that `id` is non-zero (non-zero digest) and carries a recognized hash algorithm tag.
pub(crate) fn validate_blob_id(id: &BlobId) -> Result<(), RegistryError> {
    if id.is_zero() || id.digest == [0u8; 32] {
        return Err(RegistryError::InvalidInput(
            "BlobId must not have a zero digest".into(),
        ));
    }
    id.tag
        .algorithm()
        .map_err(|err| RegistryError::InvalidInput(format!("invalid BlobId tag: {err}")))?;
    Ok(())
}

impl RegistryState {
    /// Load persisted state from `<state_dir>/registry.state`, or return an empty default
    /// state if no state file exists yet.
    pub fn load_from_dir(state_dir: &Path) -> Result<Self, RegistryError> {
        Self::load_from_dir_with_family_bytes(state_dir).map(|(state, _)| state)
    }

    /// Load persisted state and any embedded family-registry bytes from
    /// `<state_dir>/registry.state`.
    pub(crate) fn load_from_dir_with_family_bytes(
        state_dir: &Path,
    ) -> Result<(Self, Vec<u8>), RegistryError> {
        let path = state_dir.join(STATE_FILE_NAME);
        match fs::read(&path) {
            Ok(bytes) => Self::decode_with_family_bytes(&bytes),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok((Self::default(), Vec::new())),
            Err(err) => Err(RegistryError::Io(err)),
        }
    }

    /// Persist state atomically to `<state_dir>/registry.state` via temp-file + sync + rename.
    pub fn save_to_dir(&self, state_dir: &Path) -> Result<(), RegistryError> {
        self.save_to_dir_with_family_bytes(state_dir, &[])
    }

    /// Persist manifest state together with serialized family-registry bytes atomically to
    /// `<state_dir>/registry.state`.
    pub(crate) fn save_to_dir_with_family_bytes(
        &self,
        state_dir: &Path,
        family_bytes: &[u8],
    ) -> Result<(), RegistryError> {
        fs::create_dir_all(state_dir)?;
        let encoded = self.encode_with_family_bytes(family_bytes)?;
        let final_path = state_dir.join(STATE_FILE_NAME);
        write_atomic_synced(state_dir, &final_path, &encoded)
    }

    /// Encode this state deterministically into its checksummed binary wire representation.
    pub fn encode(&self) -> Result<Vec<u8>, RegistryError> {
        self.encode_with_family_bytes(&[])
    }

    /// Encode this state together with an optional serialized family-registry section.
    pub(crate) fn encode_with_family_bytes(
        &self,
        family_bytes: &[u8],
    ) -> Result<Vec<u8>, RegistryError> {
        let mut out = Vec::new();
        out.extend_from_slice(&STATE_MAGIC);
        out.extend_from_slice(&STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        out.extend_from_slice(&self.next_reservation_id.to_le_bytes());

        // Templates
        write_len(&mut out, self.templates.len(), "templates")?;
        for entry in self.templates.values() {
            write_str(&mut out, &entry.name, "template.name")?;
            out.extend_from_slice(&entry.current_manifest.to_bytes());
            out.extend_from_slice(&entry.schema_epoch.to_le_bytes());
            write_len(&mut out, entry.pinned_manifests.len(), "pinned_manifests")?;
            for &(epoch, id) in &entry.pinned_manifests {
                out.extend_from_slice(&epoch.to_le_bytes());
                out.extend_from_slice(&id.to_bytes());
            }
        }

        // Snapshots
        write_len(&mut out, self.snapshots.len(), "snapshots")?;
        for entry in self.snapshots.values() {
            write_str(&mut out, &entry.snapshot_id, "snapshot.id")?;
            out.extend_from_slice(&entry.tenant_id.to_le_bytes());
            out.extend_from_slice(&entry.manifest.to_bytes());
            out.extend_from_slice(&entry.created_unix_ms.to_le_bytes());
            match entry.expires_unix_ms {
                None => out.push(0),
                Some(ts) => {
                    out.push(1);
                    out.extend_from_slice(&ts.to_le_bytes());
                }
            }
        }

        // Builds
        write_len(&mut out, self.builds.len(), "builds")?;
        for entry in self.builds.values() {
            write_str(&mut out, &entry.build_version, "build.version")?;
            out.extend_from_slice(&entry.build_index.to_bytes());
            out.extend_from_slice(&entry.min_schema_epoch.to_le_bytes());
            out.extend_from_slice(&entry.max_schema_epoch.to_le_bytes());
            out.push(u8::from(entry.active));
        }

        // Manifest metadata cache
        write_len(&mut out, self.manifest_metadata.len(), "manifest_metadata")?;
        for meta in self.manifest_metadata.values() {
            out.extend_from_slice(&meta.manifest.to_bytes());
            out.extend_from_slice(&meta.shape_class.to_le_bytes());
            write_str(&mut out, &meta.min_build, "manifest_metadata.min_build")?;
            out.extend_from_slice(&meta.schema_epoch.to_le_bytes());
        }

        // Reservations
        write_len(&mut out, self.reservations.len(), "reservations")?;
        for res in self.reservations.values() {
            out.extend_from_slice(&res.id.0.to_le_bytes());
            out.extend_from_slice(&res.expires_unix_ms.to_le_bytes());
            write_len(&mut out, res.blob_ids.len(), "reservation.blob_ids")?;
            for id in &res.blob_ids {
                out.extend_from_slice(&id.to_bytes());
            }
        }

        // Tenant-scoped named images
        write_len(&mut out, self.named_images.len(), "named_images")?;
        for entry in self.named_images.values() {
            out.extend_from_slice(&entry.tenant_id.to_le_bytes());
            write_str(&mut out, &entry.name, "named_image.name")?;
            out.extend_from_slice(&entry.image_blob.to_bytes());
            out.extend_from_slice(&entry.created_unix_ms.to_le_bytes());
            out.extend_from_slice(&entry.updated_unix_ms.to_le_bytes());
            write_opt_str(
                &mut out,
                entry.description.as_deref(),
                "named_image.description",
            )?;
            write_labels(&mut out, &entry.labels, "named_image.labels")?;
        }

        // Tenant-scoped named snapshots
        write_len(&mut out, self.named_snapshots.len(), "named_snapshots")?;
        for entry in self.named_snapshots.values() {
            out.extend_from_slice(&entry.tenant_id.to_le_bytes());
            write_str(&mut out, &entry.name, "named_snapshot.name")?;
            out.extend_from_slice(&entry.manifest.to_bytes());
            write_opt_str(
                &mut out,
                entry.snapshot_id.as_deref(),
                "named_snapshot.snapshot_id",
            )?;
            out.extend_from_slice(&entry.created_unix_ms.to_le_bytes());
            out.extend_from_slice(&entry.updated_unix_ms.to_le_bytes());
            write_opt_u64(&mut out, entry.expires_unix_ms);
            write_labels(&mut out, &entry.labels, "named_snapshot.labels")?;
        }

        // Embedded serialized family-registry payload (empty when standalone).
        write_len(&mut out, family_bytes.len(), "family_state")?;
        out.extend_from_slice(family_bytes);

        // Trailing 32-byte checksum over the entire encoded body.
        let checksum = hash_data(&out).digest;
        out.extend_from_slice(&checksum);
        Ok(out)
    }

    /// Decode and verify checksummed binary state bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, RegistryError> {
        Self::decode_with_family_bytes(bytes).map(|(state, _)| state)
    }

    /// Decode checksummed binary state bytes along with any embedded family-registry payload.
    pub(crate) fn decode_with_family_bytes(bytes: &[u8]) -> Result<(Self, Vec<u8>), RegistryError> {
        let min_len = STATE_HEADER_LEN + 8 + STATE_CHECKSUM_LEN;
        if bytes.len() < min_len {
            return Err(RegistryError::StateFormat(format!(
                "state file truncated: {} bytes (minimum {min_len})",
                bytes.len()
            )));
        }

        let body_len = bytes.len() - STATE_CHECKSUM_LEN;
        let body = &bytes[..body_len];
        let stored_checksum = &bytes[body_len..];
        let computed_checksum = hash_data(body).digest;
        if stored_checksum != computed_checksum {
            return Err(RegistryError::StateFormat(
                "state file checksum mismatch".into(),
            ));
        }

        if body[0..4] != STATE_MAGIC {
            return Err(RegistryError::StateFormat(format!(
                "unexpected state magic {:?}",
                &body[0..4]
            )));
        }
        let version = u16::from_le_bytes([body[4], body[5]]);
        if version != STATE_VERSION {
            return Err(RegistryError::StateFormat(format!(
                "unsupported state format version {version}"
            )));
        }
        let flags = u16::from_le_bytes([body[6], body[7]]);
        if flags != 0 {
            return Err(RegistryError::StateFormat(format!(
                "non-zero reserved state flags {flags:#x}"
            )));
        }

        let mut cur = StateDecoder::new(&body[STATE_HEADER_LEN..]);
        let next_reservation_id = cur.read_u64()?.max(1);

        // Templates
        let template_count = cur.read_count(4 + BlobId::WIRE_LEN + 4 + 4)?;
        let mut templates = BTreeMap::new();
        for _ in 0..template_count {
            let name = cur.read_str()?;
            let current_manifest = cur.read_blob_id()?;
            let schema_epoch = cur.read_u32()?;
            let pinned_count = cur.read_count(4 + BlobId::WIRE_LEN)?;
            let mut pinned_manifests = Vec::with_capacity(pinned_count);
            for _ in 0..pinned_count {
                let epoch = cur.read_u32()?;
                let id = cur.read_blob_id()?;
                pinned_manifests.push((epoch, id));
            }
            pinned_manifests.sort_by_key(|(epoch, _)| *epoch);
            templates.insert(
                name.clone(),
                TemplateEntry {
                    name,
                    current_manifest,
                    schema_epoch,
                    pinned_manifests,
                },
            );
        }

        // Snapshots
        let snapshot_count = cur.read_count(4 + 8 + BlobId::WIRE_LEN + 8 + 1)?;
        let mut snapshots = BTreeMap::new();
        for _ in 0..snapshot_count {
            let snapshot_id = cur.read_str()?;
            let tenant_id = cur.read_u64()?;
            let manifest = cur.read_blob_id()?;
            let created_unix_ms = cur.read_u64()?;
            let expires_unix_ms = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_u64()?),
                other => {
                    return Err(RegistryError::StateFormat(format!(
                        "invalid snapshot expires_unix_ms tag {other}"
                    )));
                }
            };
            snapshots.insert(
                snapshot_id.clone(),
                SnapshotEntry {
                    snapshot_id,
                    tenant_id,
                    manifest,
                    created_unix_ms,
                    expires_unix_ms,
                },
            );
        }

        // Builds
        let build_count = cur.read_count(4 + BlobId::WIRE_LEN + 4 + 4 + 1)?;
        let mut builds = BTreeMap::new();
        for _ in 0..build_count {
            let build_version = cur.read_str()?;
            let build_index = cur.read_blob_id()?;
            let min_schema_epoch = cur.read_u32()?;
            let max_schema_epoch = cur.read_u32()?;
            let active = match cur.read_u8()? {
                0 => false,
                1 => true,
                other => {
                    return Err(RegistryError::StateFormat(format!(
                        "invalid build active boolean {other}"
                    )));
                }
            };
            builds.insert(
                build_version.clone(),
                BuildEntry {
                    build_version,
                    build_index,
                    min_schema_epoch,
                    max_schema_epoch,
                    active,
                },
            );
        }

        // Manifest metadata
        let meta_count = cur.read_count(BlobId::WIRE_LEN + 4 + 4 + 4)?;
        let mut manifest_metadata = BTreeMap::new();
        for _ in 0..meta_count {
            let manifest = cur.read_blob_id()?;
            let shape_class = cur.read_u32()?;
            let min_build = cur.read_str()?;
            let schema_epoch = cur.read_u32()?;
            manifest_metadata.insert(
                manifest,
                ManifestMetadata {
                    manifest,
                    shape_class,
                    min_build,
                    schema_epoch,
                },
            );
        }

        // Reservations
        let res_count = cur.read_count(8 + 8 + 4)?;
        let mut reservations = BTreeMap::new();
        for _ in 0..res_count {
            let id = ReservationId(cur.read_u64()?);
            let expires_unix_ms = cur.read_u64()?;
            let blob_count = cur.read_count(BlobId::WIRE_LEN)?;
            let mut blob_ids = Vec::with_capacity(blob_count);
            for _ in 0..blob_count {
                blob_ids.push(cur.read_blob_id()?);
            }
            blob_ids.sort_unstable();
            blob_ids.dedup();
            reservations.insert(
                id,
                ReservationEntry {
                    id,
                    blob_ids,
                    expires_unix_ms,
                },
            );
        }

        // Tenant-scoped named images
        let named_image_count = cur.read_count(8 + 4 + BlobId::WIRE_LEN + 8 + 8 + 1 + 4)?;
        let mut named_images = BTreeMap::new();
        for _ in 0..named_image_count {
            let tenant_id = cur.read_u64()?;
            let name = cur.read_str()?;
            validate_object_name(&name, "named_image.name")
                .map_err(|e| RegistryError::StateFormat(e.to_string()))?;
            let image_blob = cur.read_blob_id()?;
            if image_blob.tag.class() != BlobClass::Index {
                return Err(RegistryError::StateFormat(
                    "named_image.image_blob must be an index blob".into(),
                ));
            }
            let created_unix_ms = cur.read_u64()?;
            let updated_unix_ms = cur.read_u64()?;
            let description = cur.read_opt_str("named_image.description")?;
            let labels = cur.read_labels()?;
            named_images.insert(
                (tenant_id, name.clone()),
                NamedImageEntry {
                    tenant_id,
                    name,
                    image_blob,
                    created_unix_ms,
                    updated_unix_ms,
                    description,
                    labels,
                },
            );
        }

        // Tenant-scoped named snapshots
        let named_snapshot_count = cur.read_count(8 + 4 + BlobId::WIRE_LEN + 1 + 8 + 8 + 1 + 4)?;
        let mut named_snapshots = BTreeMap::new();
        for _ in 0..named_snapshot_count {
            let tenant_id = cur.read_u64()?;
            let name = cur.read_str()?;
            validate_object_name(&name, "named_snapshot.name")
                .map_err(|e| RegistryError::StateFormat(e.to_string()))?;
            let manifest = cur.read_blob_id()?;
            if manifest.tag.class() != BlobClass::Index {
                return Err(RegistryError::StateFormat(
                    "named_snapshot.manifest must be an index blob".into(),
                ));
            }
            let snapshot_id = cur.read_opt_str("named_snapshot.snapshot_id")?;
            let created_unix_ms = cur.read_u64()?;
            let updated_unix_ms = cur.read_u64()?;
            let expires_unix_ms = cur.read_opt_u64("named_snapshot.expires_unix_ms")?;
            let labels = cur.read_labels()?;
            named_snapshots.insert(
                (tenant_id, name.clone()),
                NamedSnapshotEntry {
                    tenant_id,
                    name,
                    manifest,
                    snapshot_id,
                    created_unix_ms,
                    updated_unix_ms,
                    expires_unix_ms,
                    labels,
                },
            );
        }

        let family_len = cur.read_u32()? as usize;
        let family_bytes = cur.read_bytes(family_len)?.to_vec();

        if !cur.is_empty() {
            return Err(RegistryError::StateFormat(format!(
                "state file has {} trailing bytes before checksum",
                cur.remaining()
            )));
        }

        Ok((
            Self {
                next_reservation_id,
                templates,
                snapshots,
                builds,
                manifest_metadata,
                reservations,
                named_images,
                named_snapshots,
            },
            family_bytes,
        ))
    }
}

struct UnifiedSnapshot {
    manifest: RegistryState,
    family_bytes: Vec<u8>,
}

/// Shared atomic persistence coordinator backing both [`crate::ManifestRegistry`] and
/// [`crate::FamilyRegistry`] in a single checksummed `<state_dir>/registry.state` file.
pub(crate) struct UnifiedStateStore {
    state_dir: PathBuf,
    snapshot: Mutex<UnifiedSnapshot>,
}

impl UnifiedStateStore {
    pub(crate) fn new(state_dir: PathBuf, manifest: RegistryState, family_bytes: Vec<u8>) -> Self {
        Self {
            state_dir,
            snapshot: Mutex::new(UnifiedSnapshot {
                manifest,
                family_bytes,
            }),
        }
    }

    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn save_manifest(&self, manifest: &RegistryState) -> Result<(), RegistryError> {
        let mut snap = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        manifest.save_to_dir_with_family_bytes(&self.state_dir, &snap.family_bytes)?;
        snap.manifest = manifest.clone();
        Ok(())
    }

    pub(crate) fn save_family_bytes(&self, family_bytes: Vec<u8>) -> Result<(), RegistryError> {
        let mut snap = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.manifest
            .save_to_dir_with_family_bytes(&self.state_dir, &family_bytes)?;
        snap.family_bytes = family_bytes;
        Ok(())
    }
}

fn write_len(out: &mut Vec<u8>, len: usize, field: &'static str) -> Result<(), RegistryError> {
    let n = u32::try_from(len)
        .map_err(|_| RegistryError::StateFormat(format!("{field} count exceeds u32")))?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn write_str(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), RegistryError> {
    write_len(out, s.len(), field)?;
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_opt_u64(out: &mut Vec<u8>, val: Option<u64>) {
    match val {
        None => out.push(0),
        Some(ts) => {
            out.push(1);
            out.extend_from_slice(&ts.to_le_bytes());
        }
    }
}

fn write_opt_str(
    out: &mut Vec<u8>,
    val: Option<&str>,
    field: &'static str,
) -> Result<(), RegistryError> {
    match val {
        None => out.push(0),
        Some(s) => {
            out.push(1);
            write_str(out, s, field)?;
        }
    }
    Ok(())
}

fn write_labels(
    out: &mut Vec<u8>,
    labels: &BTreeMap<String, String>,
    field: &'static str,
) -> Result<(), RegistryError> {
    write_len(out, labels.len(), field)?;
    for (k, v) in labels {
        write_str(out, k, field)?;
        write_str(out, v, field)?;
    }
    Ok(())
}

pub(crate) struct StateDecoder<'a>(BinReader<'a>);

impl<'a> StateDecoder<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self(BinReader::new(buf))
    }

    pub(crate) fn remaining(&self) -> usize {
        self.0.remaining()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.remaining() == 0
    }

    pub(crate) fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], RegistryError> {
        self.0
            .get_slice(len)
            .map_err(|err| RegistryError::StateFormat(err.to_string()))
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, RegistryError> {
        self.0
            .get_u8()
            .map_err(|err| RegistryError::StateFormat(err.to_string()))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, RegistryError> {
        self.0
            .get_u32()
            .map_err(|err| RegistryError::StateFormat(err.to_string()))
    }

    pub(crate) fn read_u64(&mut self) -> Result<u64, RegistryError> {
        self.0
            .get_u64()
            .map_err(|err| RegistryError::StateFormat(err.to_string()))
    }

    pub(crate) fn read_opt_u64(
        &mut self,
        field: &'static str,
    ) -> Result<Option<u64>, RegistryError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            other => Err(RegistryError::StateFormat(format!(
                "invalid optional u64 tag {other} for {field}"
            ))),
        }
    }

    pub(crate) fn read_count(&mut self, min_item_bytes: usize) -> Result<usize, RegistryError> {
        let count = self.read_u32()? as usize;
        if min_item_bytes > 0 && count > self.remaining() / min_item_bytes {
            return Err(RegistryError::StateFormat(format!(
                "count {count} exceeds remaining state payload ({} bytes)",
                self.remaining()
            )));
        }
        Ok(count)
    }

    pub(crate) fn read_str(&mut self) -> Result<String, RegistryError> {
        self.0
            .get_str_u32(usize::MAX)
            .map(str::to_owned)
            .map_err(|err| RegistryError::StateFormat(err.to_string()))
    }

    pub(crate) fn read_opt_str(
        &mut self,
        field: &'static str,
    ) -> Result<Option<String>, RegistryError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str()?)),
            other => Err(RegistryError::StateFormat(format!(
                "invalid optional string tag {other} for {field}"
            ))),
        }
    }

    pub(crate) fn read_labels(&mut self) -> Result<BTreeMap<String, String>, RegistryError> {
        let count = self.read_count(4 + 4)?;
        let mut labels = BTreeMap::new();
        for _ in 0..count {
            let key = self.read_str()?;
            let val = self.read_str()?;
            labels.insert(key, val);
        }
        Ok(labels)
    }

    pub(crate) fn read_blob_id(&mut self) -> Result<BlobId, RegistryError> {
        let arr = self
            .0
            .get_exact::<{ BlobId::WIRE_LEN }>()
            .map_err(|err| RegistryError::StateFormat(err.to_string()))?;
        let id = BlobId::from_bytes(arr);
        validate_blob_id(&id).map_err(|e| RegistryError::StateFormat(e.to_string()))?;
        Ok(id)
    }
}

/// Atomically write `data` to `final_path` via [`rvisor_common::fs::atomic_write_file`] and
/// best-effort sync the parent directory afterwards.
pub(crate) fn write_atomic_synced(
    dir: &Path,
    final_path: &Path,
    data: &[u8],
) -> Result<(), RegistryError> {
    atomic_write_file(final_path, data)?;
    if let Ok(dir_file) = File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}
