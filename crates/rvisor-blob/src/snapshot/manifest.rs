//! Binary codec and envelope helpers for [`SnapshotManifest`] (`RVMF`).

use rvisor_protocol::BlobId;

use crate::error::BlobError;
use crate::store::{BlobMeta, BlobStore};
use crate::{IndexEnvelope, IndexKind};

use super::{
    FamilyId, SNAPSHOT_MANIFEST_MAGIC, SNAPSHOT_MANIFEST_VERSION, SnapshotKind, SnapshotMode,
    SnapshotParts, decode_opt_u32, encode_opt_u32, validate_blob_id_tag, validate_page_aligned_len,
};

/// Unified snapshot / image manifest (`IndexKind::Manifest`, magic `"RVMF"`).
///
/// - `parts` declares which parts are present (`FILESYSTEM` always; `GPU` requires `MEMORY`).
/// - `parent_snapshot` is stored in the payload ONLY for provenance/lineage and is **not**
///   included in `IndexEnvelope::refs`, so dropping a parent never pins obsolete parent-only
///   blobs during GC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotManifest {
    pub parts: SnapshotParts,
    pub mode: SnapshotMode,
    pub kind: SnapshotKind,
    pub family_id: Option<FamilyId>,
    /// Lineage provenance only (never read on restore, never placed in `IndexEnvelope::refs`).
    pub parent_snapshot: Option<BlobId>,
    /// Optional shared base image pinned by one reference.
    pub base_image: Option<BlobId>,
    /// Filesystem root (`ImageIndex` or filesystem tree index blob; always present).
    pub fs_root: BlobId,
    /// Guest memory [`ExtentTree`] root blob (present iff `parts.contains(MEMORY)`).
    pub memory_tree_root: Option<BlobId>,
    /// Logical byte size of guest memory address space (`0` if no memory part).
    pub memory_size: u64,
    /// GPU memory/state [`ExtentTree`] root blob (present iff `parts.contains(GPU)`).
    pub gpu_tree_root: Option<BlobId>,
    /// Logical byte size of GPU memory (`0` if no GPU part).
    pub gpu_size: u64,
    pub schema_epoch: u32,
    pub arch: u16,
    pub created_unix_ms: u64,
}

impl SnapshotManifest {
    /// Validate part flags and structural references.
    pub fn validate(&self) -> Result<(), BlobError> {
        self.parts.validate()?;
        if self.fs_root.is_zero() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest fs_root cannot be zero".into(),
            ));
        }
        validate_blob_id_tag(&self.fs_root, "snapshot_manifest.fs_root")?;
        if let Some(base) = self.base_image {
            if base.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest base_image cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&base, "snapshot_manifest.base_image")?;
        }
        if let Some(parent) = self.parent_snapshot {
            if parent.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest parent_snapshot cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&parent, "snapshot_manifest.parent_snapshot")?;
        }
        if self.parts.contains(SnapshotParts::MEMORY) != self.memory_tree_root.is_some() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest MEMORY flag must match memory_tree_root presence".into(),
            ));
        }
        if let Some(mem) = self.memory_tree_root {
            if mem.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest memory_tree_root cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&mem, "snapshot_manifest.memory_tree_root")?;
            validate_page_aligned_len(self.memory_size)?;
        } else if self.memory_size != 0 {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest memory_size must be 0 when MEMORY part is absent".into(),
            ));
        }
        if self.parts.contains(SnapshotParts::GPU) != self.gpu_tree_root.is_some() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest GPU flag must match gpu_tree_root presence".into(),
            ));
        }
        if let Some(gpu) = self.gpu_tree_root {
            if gpu.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest gpu_tree_root cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&gpu, "snapshot_manifest.gpu_tree_root")?;
            validate_page_aligned_len(self.gpu_size)?;
        } else if self.gpu_size != 0 {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest gpu_size must be 0 when GPU part is absent".into(),
            ));
        }
        if self.mode == SnapshotMode::Full && self.family_id.is_some() {
            return Err(BlobError::InvalidFormat(
                "Full SnapshotManifest must not belong to a delta family arena".into(),
            ));
        }
        Ok(())
    }

    /// Encode this manifest into an [`IndexEnvelope`] of kind [`IndexKind::Manifest`].
    ///
    /// `refs` contains ONLY `fs_root`, optional `base_image`, optional `memory_tree_root`, and
    /// optional `gpu_tree_root`. `parent_snapshot` stays strictly in payload provenance.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        self.validate()?;

        let mut refs: Vec<BlobId> = Vec::with_capacity(4);
        let mut push_ref = |id: BlobId| -> u32 {
            if let Some(pos) = refs.iter().position(|x| *x == id) {
                pos as u32
            } else {
                let idx = refs.len() as u32;
                refs.push(id);
                idx
            }
        };

        let fs_idx = push_ref(self.fs_root);
        let base_idx = self.base_image.map(&mut push_ref);
        let mem_idx = self.memory_tree_root.map(&mut push_ref);
        let gpu_idx = self.gpu_tree_root.map(&mut push_ref);

        let mut p = Vec::with_capacity(128);
        p.extend_from_slice(&SNAPSHOT_MANIFEST_MAGIC);
        p.extend_from_slice(&SNAPSHOT_MANIFEST_VERSION.to_le_bytes());
        p.push(self.mode as u8);
        p.push(self.kind as u8);
        p.extend_from_slice(&self.parts.0.to_le_bytes());
        p.extend_from_slice(&self.schema_epoch.to_le_bytes());
        p.extend_from_slice(&self.arch.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes()); // reserved
        p.extend_from_slice(&self.created_unix_ms.to_le_bytes());

        // Family ID (1 byte presence + 8 bytes value)
        match self.family_id {
            Some(fid) => {
                p.push(1);
                p.extend_from_slice(&fid.0.to_le_bytes());
            }
            None => {
                p.push(0);
                p.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        // Parent provenance (1 byte presence + 33 bytes BlobId, NOT in envelope.refs)
        match self.parent_snapshot {
            Some(pid) => {
                p.push(1);
                p.extend_from_slice(&pid.to_bytes());
            }
            None => {
                p.push(0);
                p.extend_from_slice(&[0u8; BlobId::WIRE_LEN]);
            }
        }
        p.extend_from_slice(&fs_idx.to_le_bytes());
        encode_opt_u32(&mut p, base_idx);
        encode_opt_u32(&mut p, mem_idx);
        p.extend_from_slice(&self.memory_size.to_le_bytes());
        encode_opt_u32(&mut p, gpu_idx);
        p.extend_from_slice(&self.gpu_size.to_le_bytes());

        Ok(IndexEnvelope::new(IndexKind::Manifest, refs, p))
    }

    /// Decode and validate a [`SnapshotManifest`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::Manifest {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::Manifest, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        const EXPECTED_LEN: usize =
            4 + 2 + 1 + 1 + 4 + 4 + 2 + 2 + 8 + 9 + 34 + 4 + 5 + 5 + 8 + 5 + 8;
        if p.len() != EXPECTED_LEN {
            return Err(BlobError::InvalidFormat(format!(
                "SnapshotManifest payload length {} != expected {EXPECTED_LEN}",
                p.len()
            )));
        }
        let magic: [u8; 4] = p[0..4].try_into().expect("4 bytes");
        if magic != SNAPSHOT_MANIFEST_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: SNAPSHOT_MANIFEST_MAGIC,
                actual: magic,
            });
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != SNAPSHOT_MANIFEST_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "snapshot_manifest",
                version,
            });
        }
        let mode = SnapshotMode::from_u8(p[6])?;
        let kind = SnapshotKind::from_u8(p[7])?;
        let parts = SnapshotParts(u32::from_le_bytes(p[8..12].try_into().expect("4 bytes")));
        let schema_epoch = u32::from_le_bytes(p[12..16].try_into().expect("4 bytes"));
        let arch = u16::from_le_bytes([p[16], p[17]]);
        if p[18..20] != [0, 0] {
            return Err(BlobError::NonZeroFlags {
                kind: "snapshot_manifest",
                flags: u32::from(u16::from_le_bytes([p[18], p[19]])),
            });
        }
        let created_unix_ms = u64::from_le_bytes(p[20..28].try_into().expect("8 bytes"));

        let family_id = match p[28] {
            0 => {
                if p[29..37] != [0u8; 8] {
                    return Err(BlobError::InvalidFormat(
                        "SnapshotManifest non-zero padding for absent family_id".into(),
                    ));
                }
                None
            }
            1 => Some(FamilyId(u64::from_le_bytes(
                p[29..37].try_into().expect("8 bytes"),
            ))),
            other => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "snapshot_manifest.has_family",
                    value: other as u64,
                });
            }
        };
        let parent_snapshot = match p[37] {
            0 => {
                if p[38..71] != [0u8; BlobId::WIRE_LEN] {
                    return Err(BlobError::InvalidFormat(
                        "SnapshotManifest non-zero padding for absent parent_snapshot".into(),
                    ));
                }
                None
            }
            1 => {
                let raw: [u8; BlobId::WIRE_LEN] = p[38..71].try_into().expect("33 bytes");
                let pid = BlobId::from_bytes(raw);
                validate_blob_id_tag(&pid, "snapshot_manifest.parent_snapshot")?;
                Some(pid)
            }
            other => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "snapshot_manifest.has_parent",
                    value: other as u64,
                });
            }
        };

        let mut c = 71usize;
        let mut used_refs = vec![false; env.refs.len()];
        let mut get_ref = |idx: u32| -> Result<BlobId, BlobError> {
            let id = *env.refs.get(idx as usize).ok_or_else(|| {
                BlobError::InvalidFormat(format!("SnapshotManifest ref index {idx} out of bounds"))
            })?;
            used_refs[idx as usize] = true;
            Ok(id)
        };

        let fs_idx = u32::from_le_bytes(p[c..c + 4].try_into().expect("4 bytes"));
        c += 4;
        let fs_root = get_ref(fs_idx)?;

        let base_image = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let memory_tree_root = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let memory_size = u64::from_le_bytes(p[c..c + 8].try_into().expect("8 bytes"));
        c += 8;
        let gpu_tree_root = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let gpu_size = u64::from_le_bytes(p[c..c + 8].try_into().expect("8 bytes"));

        if used_refs.iter().any(|&u| !u) {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest has unused entries in IndexEnvelope.refs".into(),
            ));
        }

        let manifest = Self {
            parts,
            mode,
            kind,
            family_id,
            parent_snapshot,
            base_image,
            fs_root,
            memory_tree_root,
            memory_size,
            gpu_tree_root,
            gpu_size,
            schema_epoch,
            arch,
            created_unix_ms,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Encode and persist this manifest into `store`.
    pub fn store_to<S: BlobStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<(BlobId, BlobMeta), BlobError> {
        let env = self.to_envelope()?;
        store.put_index(&env)
    }

    /// Fetch, verify, and decode a [`SnapshotManifest`] from `store`.
    pub fn load_from<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, BlobError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}
