//! Build receipt index blob (`RVBR` inside [`IndexKind::BuildIndex`]).
//!
//! Pairs a build's final `RVIM` image and updated `RVBI` [`BuildIndex`](crate::BuildIndex) in
//! [`IndexEnvelope::refs`] (`[image, build_index]`) so a single [`BlobId`] reports the build
//! result and roots both blobs for envelope-only GC. Uses [`IndexKind::BuildIndex`] without
//! adding a new kind; the `b"RVBR"` payload magic distinguishes it from `b"RVBI"` (`BuildIndex`)
//! and `b"RVWB"` (`WardenBuildManifest`).

use rvisor_blob::{BlobClass, BlobId, BlobStore, IndexEnvelope, IndexKind};

use crate::error::ImageError;

/// 4-byte payload magic identifying an [`ImageBuildReceipt`] inside [`IndexKind::BuildIndex`] (`"RVBR"`).
pub const IMAGE_BUILD_RECEIPT_MAGIC: [u8; 4] = *b"RVBR";

/// Current [`ImageBuildReceipt`] binary payload format version.
pub const IMAGE_BUILD_RECEIPT_VERSION: u16 = 1;

/// Minimum supported [`ImageBuildReceipt`] binary payload format version.
pub const MIN_IMAGE_BUILD_RECEIPT_VERSION: u16 = 1;

/// Exact byte length of an [`ImageBuildReceipt`] v1 payload (`magic + version + 3 * u32`).
pub const IMAGE_BUILD_RECEIPT_PAYLOAD_LEN: usize = 18;

/// Content-addressed receipt naming a completed image build's final image and updated step cache.
///
/// Stored as an [`IndexEnvelope`] of kind [`IndexKind::BuildIndex`] with `refs == [image,
/// build_index]` and payload magic [`IMAGE_BUILD_RECEIPT_MAGIC`] (`b"RVBR"`), distinguishing it
/// from `b"RVBI"` ([`BuildIndex`](crate::BuildIndex)).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageBuildReceipt {
    /// Final target-stage `RVIM` image [`BlobId`].
    pub image: BlobId,
    /// Updated `RVBI` [`BuildIndex`](crate::BuildIndex) [`BlobId`].
    pub build_index: BlobId,
    /// Number of steps served from cache.
    pub cache_hits: u32,
    /// Number of steps executed (cache misses).
    pub cache_misses: u32,
    /// Number of step snapshots written during the build.
    pub step_snapshots_written: u32,
}

impl ImageBuildReceipt {
    /// Return `true` iff `env` is an [`IndexKind::BuildIndex`] envelope whose payload begins with
    /// [`IMAGE_BUILD_RECEIPT_MAGIC`] (`b"RVBR"`).
    pub fn is_image_build_receipt(env: &IndexEnvelope) -> bool {
        env.kind == IndexKind::BuildIndex
            && env.payload.len() >= IMAGE_BUILD_RECEIPT_MAGIC.len()
            && env.payload[0..4] == IMAGE_BUILD_RECEIPT_MAGIC
    }

    /// Validate fields and encode into an [`IndexEnvelope`] of kind [`IndexKind::BuildIndex`]
    /// with `refs == [self.image, self.build_index]`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, ImageError> {
        validate_index_ref(&self.image, "image")?;
        validate_index_ref(&self.build_index, "build_index")?;
        if self.image == self.build_index {
            return Err(ImageError::InvalidFormat(
                "ImageBuildReceipt image and build_index must be distinct".into(),
            ));
        }

        let mut payload = Vec::with_capacity(IMAGE_BUILD_RECEIPT_PAYLOAD_LEN);
        payload.extend_from_slice(&IMAGE_BUILD_RECEIPT_MAGIC);
        payload.extend_from_slice(&IMAGE_BUILD_RECEIPT_VERSION.to_le_bytes());
        payload.extend_from_slice(&self.cache_hits.to_le_bytes());
        payload.extend_from_slice(&self.cache_misses.to_le_bytes());
        payload.extend_from_slice(&self.step_snapshots_written.to_le_bytes());
        debug_assert_eq!(payload.len(), IMAGE_BUILD_RECEIPT_PAYLOAD_LEN);

        Ok(IndexEnvelope::new(
            IndexKind::BuildIndex,
            vec![self.image, self.build_index],
            payload,
        ))
    }

    /// Decode and strictly validate an [`ImageBuildReceipt`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, ImageError> {
        if env.kind != IndexKind::BuildIndex {
            return Err(ImageError::UnexpectedIndexKind(env.kind));
        }

        let payload = &env.payload;
        if payload.len() < IMAGE_BUILD_RECEIPT_MAGIC.len() {
            return Err(ImageError::BufferTooShort {
                expected: IMAGE_BUILD_RECEIPT_PAYLOAD_LEN,
                actual: payload.len(),
            });
        }

        let magic: [u8; 4] = payload[0..4].try_into().expect("4 bytes");
        if magic != IMAGE_BUILD_RECEIPT_MAGIC {
            return Err(ImageError::InvalidMagic {
                expected: IMAGE_BUILD_RECEIPT_MAGIC,
                actual: magic,
            });
        }

        if payload.len() < 6 {
            return Err(ImageError::BufferTooShort {
                expected: IMAGE_BUILD_RECEIPT_PAYLOAD_LEN,
                actual: payload.len(),
            });
        }

        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if !(MIN_IMAGE_BUILD_RECEIPT_VERSION..=IMAGE_BUILD_RECEIPT_VERSION).contains(&version) {
            return Err(ImageError::UnsupportedVersion(version));
        }

        if payload.len() < IMAGE_BUILD_RECEIPT_PAYLOAD_LEN {
            return Err(ImageError::BufferTooShort {
                expected: IMAGE_BUILD_RECEIPT_PAYLOAD_LEN,
                actual: payload.len(),
            });
        }
        if payload.len() > IMAGE_BUILD_RECEIPT_PAYLOAD_LEN {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildReceipt payload has {} trailing bytes",
                payload.len() - IMAGE_BUILD_RECEIPT_PAYLOAD_LEN
            )));
        }

        if env.refs.len() != 2 {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildReceipt requires exactly 2 refs, got {}",
                env.refs.len()
            )));
        }
        let image = env.refs[0];
        let build_index = env.refs[1];
        validate_index_ref(&image, "image")?;
        validate_index_ref(&build_index, "build_index")?;
        if image == build_index {
            return Err(ImageError::InvalidFormat(
                "ImageBuildReceipt image and build_index must be distinct".into(),
            ));
        }

        let cache_hits = u32::from_le_bytes(payload[6..10].try_into().expect("4 bytes"));
        let cache_misses = u32::from_le_bytes(payload[10..14].try_into().expect("4 bytes"));
        let step_snapshots_written =
            u32::from_le_bytes(payload[14..18].try_into().expect("4 bytes"));

        Ok(Self {
            image,
            build_index,
            cache_hits,
            cache_misses,
            step_snapshots_written,
        })
    }

    /// Encode and persist this [`ImageBuildReceipt`] into `store`, returning its content-addressed
    /// [`BlobId`].
    pub fn store<S: BlobStore + ?Sized>(&self, store: &S) -> Result<BlobId, ImageError> {
        let env = self.to_envelope()?;
        let (id, _) = store.put_index(&env)?;
        Ok(id)
    }

    /// Fetch, hash-verify, decode, and validate an [`ImageBuildReceipt`] from `store`.
    pub fn load<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, ImageError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

/// Return `true` iff `env` is an [`IndexKind::BuildIndex`] envelope whose payload begins with
/// [`IMAGE_BUILD_RECEIPT_MAGIC`] (`b"RVBR"`).
pub fn is_image_build_receipt(env: &IndexEnvelope) -> bool {
    ImageBuildReceipt::is_image_build_receipt(env)
}

fn validate_index_ref(id: &BlobId, label: &str) -> Result<(), ImageError> {
    if id.is_zero() {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildReceipt {label} contains zero BlobId reference"
        )));
    }
    let _alg = id.tag.algorithm().map_err(|e| {
        ImageError::InvalidFormat(format!("ImageBuildReceipt {label} has invalid tag: {e}"))
    })?;
    if id.tag.class() != BlobClass::Index {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildReceipt {label} has class {:?}, expected {:?}",
            id.tag.class(),
            BlobClass::Index
        )));
    }
    Ok(())
}
