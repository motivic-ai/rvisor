//! Admission-time spec validation hooks (`BlobSpecValidator`, `ReadOnlyLocalDirSpecValidator`).

use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rvisor_blob::{
    BlobError, BlobStore, ENVELOPE_HEADER_LEN, ENVELOPE_MAGIC, ENVELOPE_VERSION, IndexKind,
    LocalDirStore, MIN_ENVELOPE_VERSION, format_key,
};
use rvisor_protocol::{BlobId, RefusalReason, SpawnItem, SpawnSource};

/// 4-byte payload magic identifying an `ImageBuildSpec` inside an
/// [`rvisor_blob::IndexEnvelope`] of kind [`IndexKind::Spec`] (`"RVBS"`).
pub const IMAGE_BUILD_SPEC_MAGIC: [u8; 4] = *b"RVBS";

/// Upper bound on `ref_count` accepted during O(1) spec-envelope header inspection
/// so hostile or corrupt blobs claiming huge reference tables are rejected immediately.
pub const MAX_SPEC_ENVELOPE_REFS: u32 = 16_384;

/// Outcome of validating the fixed 16-byte [`rvisor_blob::IndexEnvelope`] header
/// for `ImageBuildSpec` (`RVBS`) detection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SpecHeaderCheck {
    /// Valid `IndexKind::Spec` envelope with at least 4 payload bytes beginning at `offset`.
    InspectMagicAt(u64),
    /// Valid envelope that cannot be an `ImageBuildSpec` (non-`Spec` kind or payload < 4 bytes).
    NotImageBuildSpec,
    /// Header is truncated, corrupt, unsupported version, non-zero flags, or exceeds bounds.
    Malformed,
}

fn parse_spec_envelope_header(
    header: &[u8; ENVELOPE_HEADER_LEN],
    total_len: u64,
) -> SpecHeaderCheck {
    if header[0..4] != ENVELOPE_MAGIC {
        return SpecHeaderCheck::Malformed;
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if !(MIN_ENVELOPE_VERSION..=ENVELOPE_VERSION).contains(&version) {
        return SpecHeaderCheck::Malformed;
    }
    let Ok(kind) = IndexKind::from_u16(u16::from_le_bytes([header[6], header[7]])) else {
        return SpecHeaderCheck::Malformed;
    };
    let ref_count = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let flags = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    if flags != 0 || ref_count > MAX_SPEC_ENVELOPE_REFS {
        return SpecHeaderCheck::Malformed;
    }
    let Some(refs_bytes) = u64::from(ref_count).checked_mul(BlobId::WIRE_LEN as u64) else {
        return SpecHeaderCheck::Malformed;
    };
    let Some(payload_offset) = (ENVELOPE_HEADER_LEN as u64).checked_add(refs_bytes) else {
        return SpecHeaderCheck::Malformed;
    };
    if payload_offset > total_len {
        return SpecHeaderCheck::Malformed;
    }
    if kind != IndexKind::Spec {
        return SpecHeaderCheck::NotImageBuildSpec;
    }
    if total_len - payload_offset < IMAGE_BUILD_SPEC_MAGIC.len() as u64 {
        return SpecHeaderCheck::NotImageBuildSpec;
    }
    SpecHeaderCheck::InspectMagicAt(payload_offset)
}

/// Return `true` iff `raw_blob` is a valid [`rvisor_blob::IndexEnvelope`] with
/// [`IndexKind::Spec`] whose payload starts with [`IMAGE_BUILD_SPEC_MAGIC`] (`"RVBS"`).
///
/// Inspects the fixed header, reference entries, and leading 4 payload bytes
/// without allocating or copying the payload.
pub fn is_image_build_spec_envelope(raw_blob: &[u8]) -> bool {
    if raw_blob.len() < ENVELOPE_HEADER_LEN {
        return false;
    }
    let header: [u8; ENVELOPE_HEADER_LEN] = raw_blob[..ENVELOPE_HEADER_LEN]
        .try_into()
        .expect("fixed 16-byte header");
    let SpecHeaderCheck::InspectMagicAt(payload_offset_u64) =
        parse_spec_envelope_header(&header, raw_blob.len() as u64)
    else {
        return false;
    };
    let Ok(payload_offset) = usize::try_from(payload_offset_u64) else {
        return false;
    };
    // Validate every referenced BlobId in-place (zero allocation), matching `IndexEnvelope::decode`.
    let (ref_chunks, _) =
        raw_blob[ENVELOPE_HEADER_LEN..payload_offset].as_chunks::<{ BlobId::WIRE_LEN }>();
    for &arr in ref_chunks {
        let id = BlobId::from_bytes(arr);
        if id.is_zero() || id.tag.algorithm().is_err() {
            return false;
        }
    }
    raw_blob[payload_offset..].starts_with(&IMAGE_BUILD_SPEC_MAGIC)
}

fn extract_validated_spec_id(item: &SpawnItem) -> Result<Option<BlobId>, RefusalReason> {
    let spec_id = match item.source {
        SpawnSource::ColdBoot { spec } | SpawnSource::Bare { spec } => spec,
        SpawnSource::Manifest { spec, .. } => spec,
        SpawnSource::ImageBuild { .. } => return Ok(None),
    };
    if spec_id.is_zero() {
        return Ok(None);
    }
    if spec_id.tag.algorithm().is_err() || !spec_id.tag.is_index() {
        return Err(RefusalReason::InvalidSpec);
    }
    Ok(Some(spec_id))
}

/// Optional admission-time spec validator invoked before spawning a warden for a [`SpawnItem`].
///
/// Returning `Err(RefusalReason)` refuses the item immediately in `SpawnAdmitReply`
/// without allocating capacity, advancing placement watermarks, acquiring a pooled
/// warden, or spawning a warden process.
///
/// **Performance contract:** `validate_spawn` executes synchronously on the worker's
/// control-plane read loop (outside `WorkerShared::state` so background threads are not
/// blocked, though slow calls delay subsequent frames such as `LeaseRenewResponse`).
/// Implementations MUST perform only fast, bounded, O(1) local checks and MUST NOT
/// perform unbounded blob reads or remote network RPCs.
pub trait SpecValidatorHook: Send + Sync {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason>;
}

/// Ready-to-use [`SpecValidatorHook`] backed by any [`BlobStore`].
///
/// Performs O(1) bounded inspection (`head` + at most 20 bytes via `get_range`:
/// the 16-byte envelope header plus 4 payload magic bytes) on the spec [`BlobId`]
/// carried by [`SpawnSource::ColdBoot`] or non-zero `spec` in [`SpawnSource::Manifest`].
///
/// **Local-cache miss vs error semantics:**
/// - `Ok(None)` / `Err(BlobError::NotFound(_))`: spec is not cached locally yet -> `Ok(())`.
/// - `ImageBuildSpec` (`RVBS`), malformed/oversized envelope header, invalid blob tag, or
///   ANY non-`NotFound` [`BlobError`] (`Io`, `DigestMismatch`, `BlobIdMismatch`, etc.) ->
///   fails closed with `Err(RefusalReason::InvalidSpec)`.
#[derive(Clone)]
pub struct BlobSpecValidator {
    store: Arc<dyn BlobStore>,
}

impl fmt::Debug for BlobSpecValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobSpecValidator")
            .field("store", &"<BlobStore>")
            .finish()
    }
}

impl BlobSpecValidator {
    /// Wrap a shared [`BlobStore`] handle.
    pub fn new(store: Arc<dyn BlobStore>) -> Self {
        Self { store }
    }

    /// Wrap any concrete [`BlobStore`] implementation (such as
    /// [`rvisor_blob::MemoryStore`] or [`LocalDirStore`]).
    pub fn from_store<S: BlobStore + 'static>(store: S) -> Self {
        Self {
            store: Arc::new(store),
        }
    }

    /// Open a [`LocalDirStore`] at `blob_dir` as a spec validator.
    pub fn from_local_dir(blob_dir: impl AsRef<Path>) -> Result<Self, BlobError> {
        let store = LocalDirStore::open(blob_dir)?;
        Ok(Self::from_store(store))
    }
}

impl SpecValidatorHook for BlobSpecValidator {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason> {
        let Some(spec_id) = extract_validated_spec_id(item)? else {
            return Ok(());
        };
        let total_len = match self.store.head(&spec_id) {
            Ok(Some(meta)) => meta.size,
            Ok(None) | Err(BlobError::NotFound(_)) => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        if total_len < ENVELOPE_HEADER_LEN as u64 {
            return Err(RefusalReason::InvalidSpec);
        }
        let header_bytes = match self.store.get_range(&spec_id, 0, ENVELOPE_HEADER_LEN) {
            Ok(bytes) => bytes,
            Err(BlobError::NotFound(_)) => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        let Ok(header): Result<[u8; ENVELOPE_HEADER_LEN], _> = header_bytes.try_into() else {
            return Err(RefusalReason::InvalidSpec);
        };
        match parse_spec_envelope_header(&header, total_len) {
            SpecHeaderCheck::Malformed => Err(RefusalReason::InvalidSpec),
            SpecHeaderCheck::NotImageBuildSpec => Ok(()),
            SpecHeaderCheck::InspectMagicAt(payload_offset) => {
                match self
                    .store
                    .get_range(&spec_id, payload_offset, IMAGE_BUILD_SPEC_MAGIC.len())
                {
                    Ok(magic) if magic.as_slice() == IMAGE_BUILD_SPEC_MAGIC => {
                        Err(RefusalReason::InvalidSpec)
                    }
                    Ok(magic) if magic.len() == IMAGE_BUILD_SPEC_MAGIC.len() => Ok(()),
                    Ok(_) => Err(RefusalReason::InvalidSpec),
                    Err(BlobError::NotFound(_)) => Ok(()),
                    Err(_) => Err(RefusalReason::InvalidSpec),
                }
            }
        }
    }
}

/// Lightweight, strictly read-only [`SpecValidatorHook`] inspecting
/// `<blob_dir>/i/<64-hex>` directly via `File::open` + bounded `seek`/`read_exact`
/// (at most 20 bytes total, zero directory creation, safe on read-only mounts).
///
/// Installed automatically by `worker::run` when `WorkerConfig::spec_validator` is `None`.
///
/// **Local-cache miss vs error semantics:**
/// - `ErrorKind::NotFound`: spec blob is not cached locally yet -> `Ok(())`.
/// - `ImageBuildSpec` (`RVBS`), malformed/oversized header, invalid blob tag, or any
///   non-`NotFound` I/O error -> fails closed with `Err(RefusalReason::InvalidSpec)`.
#[derive(Clone, Debug)]
pub struct ReadOnlyLocalDirSpecValidator {
    blob_dir: PathBuf,
}

impl ReadOnlyLocalDirSpecValidator {
    /// Create a read-only local spec validator rooted at `blob_dir`.
    pub fn new(blob_dir: impl Into<PathBuf>) -> Self {
        Self {
            blob_dir: blob_dir.into(),
        }
    }

    fn inspect_file(mut file: File) -> io::Result<Result<(), RefusalReason>> {
        let total_len = file.metadata()?.len();
        if total_len < ENVELOPE_HEADER_LEN as u64 {
            return Ok(Err(RefusalReason::InvalidSpec));
        }
        let mut header = [0u8; ENVELOPE_HEADER_LEN];
        file.read_exact(&mut header)?;
        match parse_spec_envelope_header(&header, total_len) {
            SpecHeaderCheck::Malformed => Ok(Err(RefusalReason::InvalidSpec)),
            SpecHeaderCheck::NotImageBuildSpec => Ok(Ok(())),
            SpecHeaderCheck::InspectMagicAt(payload_offset) => {
                file.seek(SeekFrom::Start(payload_offset))?;
                let mut magic = [0u8; 4];
                file.read_exact(&mut magic)?;
                if magic == IMAGE_BUILD_SPEC_MAGIC {
                    Ok(Err(RefusalReason::InvalidSpec))
                } else {
                    Ok(Ok(()))
                }
            }
        }
    }
}

impl SpecValidatorHook for ReadOnlyLocalDirSpecValidator {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason> {
        let Some(spec_id) = extract_validated_spec_id(item)? else {
            return Ok(());
        };
        let key = format_key(&spec_id).map_err(|_| RefusalReason::InvalidSpec)?;
        let path = self.blob_dir.join(key);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        match Self::inspect_file(file) {
            Ok(res) => res,
            Err(_) => Err(RefusalReason::InvalidSpec),
        }
    }
}
