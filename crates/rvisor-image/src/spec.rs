//! Canonical `ImageBuildSpec` (`RVBS` inside [`IndexKind::Spec`]) codec for
//! `JobKind::RESERVED_IMAGE_BUILD` jobs (Issue #161).
//!
//! Every blob referenced by a build job — the ingested build context (`RVIM`),
//! any pre-ingested base images (`RVIM`), and any warm step-cache [`BuildIndex`]
//! (`RVBI`) — is placed into the enclosing [`IndexEnvelope`]'s `refs` table and
//! addressed by `u32` `ref_index` inside the binary payload. As a result,
//! `rvisor-infra-registry` garbage collection automatically pins every build input
//! from `JobCreateRequest::spec_digest` via envelope-only graph traversal without
//! parsing build-spec payloads.

use std::collections::{BTreeMap, HashMap, HashSet};

use rvisor_blob::{BlobId, BlobMeta, BlobStore, IndexEnvelope, IndexKind};

use crate::build::BuildOptions;
use crate::error::ImageError;
use crate::registry::TargetPlatform;

/// 4-byte payload magic identifying an [`ImageBuildSpec`] inside [`IndexKind::Spec`] (`"RVBS"`).
///
/// Unambiguously distinguished from `rvisor_blob::ColdBootSpec` (which begins with
/// `COLD_BOOT_SPEC_VERSION = 1u16` -> `[0x01, 0x00, ...]`).
pub const IMAGE_BUILD_SPEC_MAGIC: [u8; 4] = *b"RVBS";

/// Current [`ImageBuildSpec`] binary payload format version.
pub const IMAGE_BUILD_SPEC_VERSION: u16 = 1;

/// Minimum supported [`ImageBuildSpec`] binary payload format version.
pub const MIN_IMAGE_BUILD_SPEC_VERSION: u16 = 1;

/// Fixed byte length of the [`ImageBuildSpec`] binary header (`magic + version + flags +
/// context_ref_idx + cache_index_ref_idx + base_kind + reserved[3]`).
pub const IMAGE_BUILD_SPEC_HEADER_LEN: usize = 20;

/// Bit 0 of `flags`: bypass step-cache lookups while still producing an output `BuildIndex`.
pub const IMAGE_BUILD_FLAG_NO_CACHE: u16 = 1 << 0;

const SUPPORTED_FLAGS_MASK: u16 = IMAGE_BUILD_FLAG_NO_CACHE;
const NO_REF_INDEX: u32 = u32::MAX;

const BASE_KIND_NONE: u8 = 0;
const BASE_KIND_BLOB: u8 = 1;
const BASE_KIND_OCI_REF: u8 = 2;

const MAX_STRING_BYTES: usize = 64 * 1024;
const MAX_MAP_ENTRIES: usize = 4_096;

/// Optional primary base image override for an [`ImageBuildSpec`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageBuildBase {
    /// Pre-ingested content-addressed `RVIM` [`ImageIndex`](crate::ImageIndex) blob
    /// (pinned directly in `IndexEnvelope::refs`).
    ImageBlob(BlobId),
    /// Remote OCI image reference string to pull (e.g. `docker.io/library/alpine:3.20`).
    OciRef(String),
}

/// Canonical job specification payload for image-build jobs (`JobKind::RESERVED_IMAGE_BUILD`),
/// stored as an [`IndexEnvelope`] of kind [`IndexKind::Spec`] with magic [`IMAGE_BUILD_SPEC_MAGIC`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageBuildSpec {
    /// Content-addressed `RVIM` [`BlobId`] of the ingested build context directory.
    pub context_blob: BlobId,
    /// Optional primary base image override (pre-ingested `RVIM` blob or OCI reference).
    /// When `None`, base images are resolved from `stage_base_blobs` and Dockerfile `FROM` lines.
    pub base_image: Option<ImageBuildBase>,
    /// Relative path to the Dockerfile inside `context_blob` (e.g. `"Dockerfile"`).
    pub dockerfile_path: String,
    /// Sorted `--build-arg KEY=VALUE` overrides.
    pub build_args: BTreeMap<String, String>,
    /// Optional `--target <stage>` stage name.
    pub target_stage: Option<String>,
    /// Target OS/architecture/variant for `TARGETPLATFORM` / OCI pulls.
    pub target_platform: TargetPlatform,
    /// Optional prior [`BuildIndex`](crate::BuildIndex) (`RVBI`) blob providing warm step cache hits.
    pub cache_index_blob: Option<BlobId>,
    /// Optional map of Dockerfile `FROM` reference strings to pre-ingested `RVIM` [`BlobId`]s
    /// (all pinned in `IndexEnvelope::refs` for offline/hermetic multi-stage builds).
    pub stage_base_blobs: BTreeMap<String, BlobId>,
    /// When `true`, bypasses step-cache lookups while still emitting an updated `BuildIndex`.
    pub no_cache: bool,
}

impl ImageBuildSpec {
    /// Create a minimal [`ImageBuildSpec`] targeting `"Dockerfile"` in `context_blob`
    /// for [`TargetPlatform::host_linux()`].
    pub fn new(context_blob: BlobId) -> Self {
        Self {
            context_blob,
            base_image: None,
            dockerfile_path: "Dockerfile".into(),
            build_args: BTreeMap::new(),
            target_stage: None,
            target_platform: TargetPlatform::host_linux(),
            cache_index_blob: None,
            stage_base_blobs: BTreeMap::new(),
            no_cache: false,
        }
    }

    /// Override the relative Dockerfile path inside `context_blob`.
    pub fn with_dockerfile_path(mut self, path: impl Into<String>) -> Self {
        self.dockerfile_path = path.into();
        self
    }

    /// Set a primary base image override (`ImageBlob` or `OciRef`).
    pub fn with_base_image(mut self, base: ImageBuildBase) -> Self {
        self.base_image = Some(base);
        self
    }

    /// Add a `--build-arg KEY=VALUE` override.
    pub fn with_build_arg(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.build_args.insert(key.into(), value.into());
        self
    }

    /// Set the optional `--target <stage>` name.
    pub fn with_target_stage(mut self, stage: impl Into<String>) -> Self {
        self.target_stage = Some(stage.into());
        self
    }

    /// Set the target platform (`os`/`arch`/`variant`), canonicalizing via [`TargetPlatform::new`].
    pub fn with_target_platform(mut self, platform: TargetPlatform) -> Self {
        self.target_platform = TargetPlatform::new(platform.os, platform.arch, platform.variant);
        self
    }

    /// Attach a warm prior [`BuildIndex`](crate::BuildIndex) cache blob.
    pub fn with_cache_index(mut self, cache_index_blob: BlobId) -> Self {
        self.cache_index_blob = Some(cache_index_blob);
        self
    }

    /// Pin a pre-ingested `RVIM` base image blob for a named Dockerfile `FROM` reference.
    pub fn with_stage_base_blob(mut self, image_ref: impl Into<String>, blob_id: BlobId) -> Self {
        self.stage_base_blobs.insert(image_ref.into(), blob_id);
        self
    }

    /// Disable step-cache hits (`--no-cache`).
    pub fn with_no_cache(mut self, no_cache: bool) -> Self {
        self.no_cache = no_cache;
        self
    }

    /// Convert this spec's build arguments, target stage, and platform directly into
    /// [`BuildOptions`] for [`crate::BuildPlan::compile`].
    pub fn to_build_options(&self) -> BuildOptions {
        BuildOptions {
            target_stage: self.target_stage.clone(),
            build_args: self.build_args.clone(),
            target_platform: self.target_platform.clone(),
        }
    }

    /// Return `true` iff `env` is an [`IndexKind::Spec`] envelope carrying the
    /// [`IMAGE_BUILD_SPEC_MAGIC`] (`"RVBS"`) prefix.
    pub fn is_image_build_spec(env: &IndexEnvelope) -> bool {
        env.kind == IndexKind::Spec
            && env.payload.len() >= 4
            && env.payload[0..4] == IMAGE_BUILD_SPEC_MAGIC
    }

    /// Validate fields and encode into a canonical [`IndexEnvelope`] of kind
    /// [`IndexKind::Spec`] with every referenced [`BlobId`] deduplicated in `refs`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, ImageError> {
        validate_blob_ref(&self.context_blob, "context_blob")?;
        validate_dockerfile_path(&self.dockerfile_path)?;
        if let Some(ref stage) = self.target_stage {
            validate_non_empty_str(stage, "target_stage")?;
        }
        validate_non_empty_str(&self.target_platform.os, "target_platform.os")?;
        validate_non_empty_str(&self.target_platform.arch, "target_platform.arch")?;
        if let Some(ref v) = self.target_platform.variant {
            validate_non_empty_str(v, "target_platform.variant")?;
        }
        validate_canonical_platform(&self.target_platform)?;
        if self.build_args.len() > MAX_MAP_ENTRIES {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec build_args count {} exceeds limit {MAX_MAP_ENTRIES}",
                self.build_args.len()
            )));
        }
        if self.stage_base_blobs.len() > MAX_MAP_ENTRIES {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec stage_base_blobs count {} exceeds limit {MAX_MAP_ENTRIES}",
                self.stage_base_blobs.len()
            )));
        }

        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_index_by_id: HashMap<BlobId, u32> = HashMap::new();
        let mut intern_ref = |id: BlobId, label: &str| -> Result<u32, ImageError> {
            validate_blob_ref(&id, label)?;
            if let Some(&idx) = ref_index_by_id.get(&id) {
                return Ok(idx);
            }
            let idx = u32::try_from(refs.len()).map_err(|_| {
                ImageError::InvalidFormat("ImageBuildSpec ref count overflow".into())
            })?;
            if idx == NO_REF_INDEX {
                return Err(ImageError::InvalidFormat(
                    "ImageBuildSpec ref count hit sentinel".into(),
                ));
            }
            refs.push(id);
            ref_index_by_id.insert(id, idx);
            Ok(idx)
        };

        let context_ref_idx = intern_ref(self.context_blob, "context_blob")?;
        let cache_index_ref_idx = match self.cache_index_blob {
            Some(id) => intern_ref(id, "cache_index_blob")?,
            None => NO_REF_INDEX,
        };
        let (base_kind, base_ref_idx, base_oci_ref) = match &self.base_image {
            None => (BASE_KIND_NONE, None, None),
            Some(ImageBuildBase::ImageBlob(id)) => {
                (BASE_KIND_BLOB, Some(intern_ref(*id, "base_image")?), None)
            }
            Some(ImageBuildBase::OciRef(s)) => {
                validate_non_empty_str(s, "base_image.oci_ref")?;
                (BASE_KIND_OCI_REF, None, Some(s.as_str()))
            }
        };

        let mut stage_base_indices: Vec<(&str, u32)> =
            Vec::with_capacity(self.stage_base_blobs.len());
        for (name, &blob_id) in &self.stage_base_blobs {
            validate_non_empty_str(name, "stage_base_blobs.key")?;
            let idx = intern_ref(blob_id, "stage_base_blobs.value")?;
            stage_base_indices.push((name.as_str(), idx));
        }

        let flags: u16 = if self.no_cache {
            IMAGE_BUILD_FLAG_NO_CACHE
        } else {
            0
        };

        let mut payload = Vec::with_capacity(IMAGE_BUILD_SPEC_HEADER_LEN + 128);
        payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
        payload.extend_from_slice(&IMAGE_BUILD_SPEC_VERSION.to_le_bytes());
        payload.extend_from_slice(&flags.to_le_bytes());
        payload.extend_from_slice(&context_ref_idx.to_le_bytes());
        payload.extend_from_slice(&cache_index_ref_idx.to_le_bytes());
        payload.push(base_kind);
        payload.extend_from_slice(&[0u8; 3]); // reserved

        match base_kind {
            BASE_KIND_NONE => {}
            BASE_KIND_BLOB => {
                payload.extend_from_slice(&base_ref_idx.expect("checked").to_le_bytes());
            }
            BASE_KIND_OCI_REF => {
                encode_str(&mut payload, base_oci_ref.expect("checked"))?;
            }
            _ => unreachable!(),
        }

        encode_str(&mut payload, &self.dockerfile_path)?;
        encode_opt_str(&mut payload, self.target_stage.as_deref())?;
        encode_str(&mut payload, &self.target_platform.os)?;
        encode_str(&mut payload, &self.target_platform.arch)?;
        encode_opt_str(&mut payload, self.target_platform.variant.as_deref())?;

        payload.extend_from_slice(&(self.build_args.len() as u32).to_le_bytes());
        for (k, v) in &self.build_args {
            validate_non_empty_str(k, "build_args.key")?;
            encode_str(&mut payload, k)?;
            encode_str(&mut payload, v)?;
        }

        payload.extend_from_slice(&(stage_base_indices.len() as u32).to_le_bytes());
        for (name, idx) in stage_base_indices {
            encode_str(&mut payload, name)?;
            payload.extend_from_slice(&idx.to_le_bytes());
        }

        Ok(IndexEnvelope::new(IndexKind::Spec, refs, payload))
    }

    /// Decode and strictly validate an [`ImageBuildSpec`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, ImageError> {
        if env.kind != IndexKind::Spec {
            return Err(ImageError::UnexpectedIndexKind(env.kind));
        }
        let mut seen_refs = HashSet::with_capacity(env.refs.len());
        for id in &env.refs {
            validate_blob_ref(id, "envelope.refs")?;
            if !seen_refs.insert(*id) {
                return Err(ImageError::InvalidFormat(
                    "ImageBuildSpec envelope.refs contains duplicate BlobId".into(),
                ));
            }
        }

        let payload = &env.payload;
        if payload.len() < IMAGE_BUILD_SPEC_HEADER_LEN {
            return Err(ImageError::BufferTooShort {
                expected: IMAGE_BUILD_SPEC_HEADER_LEN,
                actual: payload.len(),
            });
        }

        let magic: [u8; 4] = payload[0..4].try_into().expect("4 bytes");
        if magic != IMAGE_BUILD_SPEC_MAGIC {
            return Err(ImageError::InvalidMagic {
                expected: IMAGE_BUILD_SPEC_MAGIC,
                actual: magic,
            });
        }

        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if !(MIN_IMAGE_BUILD_SPEC_VERSION..=IMAGE_BUILD_SPEC_VERSION).contains(&version) {
            return Err(ImageError::UnsupportedVersion(version));
        }

        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags & !SUPPORTED_FLAGS_MASK != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "image_build_spec.flags",
                value: u32::from(flags & !SUPPORTED_FLAGS_MASK),
            });
        }
        let no_cache = (flags & IMAGE_BUILD_FLAG_NO_CACHE) != 0;

        let context_ref_idx = u32::from_le_bytes(payload[8..12].try_into().expect("4 bytes"));
        let cache_index_ref_idx = u32::from_le_bytes(payload[12..16].try_into().expect("4 bytes"));
        let base_kind = payload[16];
        let reserved = [payload[17], payload[18], payload[19]];
        if reserved != [0, 0, 0] {
            return Err(ImageError::NonZeroReserved {
                field: "image_build_spec.reserved",
                value: u32::from_le_bytes([reserved[0], reserved[1], reserved[2], 0]),
            });
        }

        let mut used_refs = vec![false; env.refs.len()];
        let mut resolve_ref = |idx: u32, label: &str| -> Result<BlobId, ImageError> {
            let slot = idx as usize;
            let id = env.refs.get(slot).copied().ok_or_else(|| {
                ImageError::InvalidFormat(format!(
                    "ImageBuildSpec {label} ref_index {idx} out of bounds (refs.len() = {})",
                    env.refs.len()
                ))
            })?;
            used_refs[slot] = true;
            Ok(id)
        };

        let context_blob = resolve_ref(context_ref_idx, "context_blob")?;
        let cache_index_blob = if cache_index_ref_idx == NO_REF_INDEX {
            None
        } else {
            Some(resolve_ref(cache_index_ref_idx, "cache_index_blob")?)
        };

        let mut cursor = IMAGE_BUILD_SPEC_HEADER_LEN;
        let base_image = match base_kind {
            BASE_KIND_NONE => None,
            BASE_KIND_BLOB => {
                let idx = read_u32(payload, &mut cursor)?;
                Some(ImageBuildBase::ImageBlob(resolve_ref(idx, "base_image")?))
            }
            BASE_KIND_OCI_REF => {
                let oci_ref = decode_str(payload, &mut cursor)?;
                validate_non_empty_str(&oci_ref, "base_image.oci_ref")?;
                Some(ImageBuildBase::OciRef(oci_ref))
            }
            other => {
                return Err(ImageError::InvalidFormat(format!(
                    "ImageBuildSpec unknown base_kind discriminant {other}"
                )));
            }
        };

        let dockerfile_path = decode_str(payload, &mut cursor)?;
        validate_dockerfile_path(&dockerfile_path)?;

        let target_stage = decode_opt_str(payload, &mut cursor)?;
        if let Some(ref s) = target_stage {
            validate_non_empty_str(s, "target_stage")?;
        }

        let plat_os = decode_str(payload, &mut cursor)?;
        let plat_arch = decode_str(payload, &mut cursor)?;
        let plat_variant = decode_opt_str(payload, &mut cursor)?;
        validate_non_empty_str(&plat_os, "target_platform.os")?;
        validate_non_empty_str(&plat_arch, "target_platform.arch")?;
        if let Some(ref v) = plat_variant {
            validate_non_empty_str(v, "target_platform.variant")?;
        }
        let target_platform = TargetPlatform {
            os: plat_os,
            arch: plat_arch,
            variant: plat_variant,
        };
        validate_canonical_platform(&target_platform)?;

        let arg_count = read_u32(payload, &mut cursor)? as usize;
        if arg_count > MAX_MAP_ENTRIES {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec build_args count {arg_count} exceeds limit {MAX_MAP_ENTRIES}"
            )));
        }
        let mut build_args = BTreeMap::new();
        let mut prev_arg_key: Option<String> = None;
        for _ in 0..arg_count {
            let k = decode_str(payload, &mut cursor)?;
            validate_non_empty_str(&k, "build_args.key")?;
            if let Some(ref prev) = prev_arg_key
                && prev.as_str() >= k.as_str()
            {
                return Err(ImageError::InvalidFormat(
                    "ImageBuildSpec build_args keys are not strictly sorted".into(),
                ));
            }
            let v = decode_str(payload, &mut cursor)?;
            prev_arg_key = Some(k.clone());
            build_args.insert(k, v);
        }

        let stage_base_count = read_u32(payload, &mut cursor)? as usize;
        if stage_base_count > MAX_MAP_ENTRIES {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec stage_base_blobs count {stage_base_count} exceeds limit {MAX_MAP_ENTRIES}"
            )));
        }
        let mut stage_base_blobs = BTreeMap::new();
        let mut prev_base_key: Option<String> = None;
        for _ in 0..stage_base_count {
            let name = decode_str(payload, &mut cursor)?;
            validate_non_empty_str(&name, "stage_base_blobs.key")?;
            if let Some(ref prev) = prev_base_key
                && prev.as_str() >= name.as_str()
            {
                return Err(ImageError::InvalidFormat(
                    "ImageBuildSpec stage_base_blobs keys are not strictly sorted".into(),
                ));
            }
            let ref_idx = read_u32(payload, &mut cursor)?;
            let blob_id = resolve_ref(ref_idx, "stage_base_blobs.value")?;
            prev_base_key = Some(name.clone());
            stage_base_blobs.insert(name, blob_id);
        }

        if cursor != payload.len() {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec payload has {} trailing bytes",
                payload.len() - cursor
            )));
        }
        if let Some(unused_idx) = used_refs.iter().position(|&used| !used) {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec envelope.refs[{unused_idx}] is unreferenced by payload"
            )));
        }

        Ok(Self {
            context_blob,
            base_image,
            dockerfile_path,
            build_args,
            target_stage,
            target_platform,
            cache_index_blob,
            stage_base_blobs,
            no_cache,
        })
    }

    /// Encode and persist this [`ImageBuildSpec`] into `store`, returning its content-addressed
    /// [`BlobId`] and [`BlobMeta`].
    pub fn store<S: BlobStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<(BlobId, BlobMeta), ImageError> {
        let env = self.to_envelope()?;
        Ok(store.put_index(&env)?)
    }

    /// Fetch, hash-verify, decode, and validate an [`ImageBuildSpec`] from `store`.
    pub fn load<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, ImageError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

fn validate_blob_ref(id: &BlobId, label: &str) -> Result<(), ImageError> {
    if id.is_zero() {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec {label} contains zero BlobId reference"
        )));
    }
    let _alg = id.tag.algorithm().map_err(|e| {
        ImageError::InvalidFormat(format!("ImageBuildSpec {label} has invalid tag: {e}"))
    })?;
    Ok(())
}

fn validate_non_empty_str(s: &str, label: &str) -> Result<(), ImageError> {
    if s.is_empty() {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec {label} must not be empty"
        )));
    }
    if s.len() > MAX_STRING_BYTES {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec {label} length {} exceeds limit {MAX_STRING_BYTES}",
            s.len()
        )));
    }
    if s.as_bytes().contains(&0) {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec {label} must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn validate_canonical_platform(platform: &TargetPlatform) -> Result<(), ImageError> {
    let canonical = TargetPlatform::new(
        platform.os.as_str(),
        platform.arch.as_str(),
        platform.variant.clone(),
    );
    if canonical != *platform {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec target_platform {:?} is not canonical (expected {:?})",
            platform, canonical
        )));
    }
    Ok(())
}

fn validate_dockerfile_path(path: &str) -> Result<(), ImageError> {
    validate_non_empty_str(path, "dockerfile_path")?;
    if path.contains('\\') {
        return Err(ImageError::InvalidFormat(
            "ImageBuildSpec dockerfile_path must use `/` separators (no backslashes)".into(),
        ));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(ImageError::InvalidFormat(
            "ImageBuildSpec dockerfile_path must be a relative file path (no leading or trailing `/`)"
                .into(),
        ));
    }
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(ImageError::InvalidFormat(format!(
                "ImageBuildSpec dockerfile_path contains invalid segment `{comp}`"
            )));
        }
    }
    Ok(())
}

fn encode_str(out: &mut Vec<u8>, s: &str) -> Result<(), ImageError> {
    if s.len() > MAX_STRING_BYTES {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec string length {} exceeds limit {MAX_STRING_BYTES}",
            s.len()
        )));
    }
    let len = u32::try_from(s.len())
        .map_err(|_| ImageError::InvalidFormat("ImageBuildSpec string length overflow".into()))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn encode_opt_str(out: &mut Vec<u8>, s: Option<&str>) -> Result<(), ImageError> {
    match s {
        None => out.push(0),
        Some(v) => {
            out.push(1);
            encode_str(out, v)?;
        }
    }
    Ok(())
}

fn read_u32(buf: &[u8], cursor: &mut usize) -> Result<u32, ImageError> {
    let end = cursor.checked_add(4).ok_or(ImageError::BufferTooShort {
        expected: usize::MAX,
        actual: buf.len(),
    })?;
    if end > buf.len() {
        return Err(ImageError::BufferTooShort {
            expected: end,
            actual: buf.len(),
        });
    }
    let val = u32::from_le_bytes(buf[*cursor..end].try_into().expect("4 bytes"));
    *cursor = end;
    Ok(val)
}

fn decode_str(buf: &[u8], cursor: &mut usize) -> Result<String, ImageError> {
    let len = read_u32(buf, cursor)? as usize;
    if len > MAX_STRING_BYTES {
        return Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec string length {len} exceeds limit {MAX_STRING_BYTES}"
        )));
    }
    let end = cursor.checked_add(len).ok_or(ImageError::BufferTooShort {
        expected: usize::MAX,
        actual: buf.len(),
    })?;
    if end > buf.len() {
        return Err(ImageError::BufferTooShort {
            expected: end,
            actual: buf.len(),
        });
    }
    let s = std::str::from_utf8(&buf[*cursor..end])
        .map_err(|e| ImageError::InvalidFormat(format!("ImageBuildSpec invalid UTF-8: {e}")))?;
    *cursor = end;
    Ok(s.to_owned())
}

fn decode_opt_str(buf: &[u8], cursor: &mut usize) -> Result<Option<String>, ImageError> {
    if *cursor >= buf.len() {
        return Err(ImageError::BufferTooShort {
            expected: *cursor + 1,
            actual: buf.len(),
        });
    }
    let tag = buf[*cursor];
    *cursor += 1;
    match tag {
        0 => Ok(None),
        1 => Ok(Some(decode_str(buf, cursor)?)),
        other => Err(ImageError::InvalidFormat(format!(
            "ImageBuildSpec invalid optional string tag {other}"
        ))),
    }
}
