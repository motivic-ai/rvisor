//! Tenant-scoped [`BaseImageResolver`] backed by `rvisor-infra-registry`'s
//! named images and named snapshots (`#3078`).

use std::sync::Arc;

use rvisor_blob::{BlobError, BlobId, BlobStore};
use rvisor_image::{
    BaseImageResolver, ImageError, RVISOR_IMAGE_BASE_PREFIX, RVISOR_SNAP_NAME_BASE_PREFIX,
    ResolvedBaseImage, TargetPlatform,
};
use rvisor_infra_registry::ManifestRegistry;
use rvisor_protocol::ProjectId;

const MAX_OBJECT_NAME_LEN: usize = 128;

const SNAPSHOT_PREFIX: &str = "snapshot:";
const SNAPSHOT_NAME_PREFIX: &str = "snapshot-name:";
const IMAGE_PREFIX: &str = "image:";

/// [`BaseImageResolver`] that resolves tenant-scoped named images and named snapshots
/// from a [`ManifestRegistry`] before optionally delegating to a fallback resolver.
///
/// Supported reference forms:
/// - `snapshot:<name>`, `snapshot-name:<name>`, `rvisor-snap-name://<name>` ->
///   [`ManifestRegistry::get_named_snapshot`] scoped strictly to `tenant_id`.
/// - `image:<name>`, `rvisor-image://<name>` ->
///   [`ManifestRegistry::get_named_image`] scoped strictly to `tenant_id`.
/// - Plain `<name>` (matching valid registry object names) ->
///   [`ManifestRegistry::get_named_image`] scoped strictly to `tenant_id`, falling back
///   to `fallback` when absent.
/// - Any other valid non-traversal reference (e.g. an OCI image ref) -> delegated to
///   `fallback` when configured, otherwise rejected.
pub struct NamedRegistryBaseResolver {
    registry: Arc<ManifestRegistry>,
    tenant_id: ProjectId,
    fallback: Option<Arc<dyn BaseImageResolver + Send + Sync>>,
}

impl std::fmt::Debug for NamedRegistryBaseResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NamedRegistryBaseResolver")
            .field("tenant_id", &self.tenant_id)
            .field("has_fallback", &self.fallback.is_some())
            .finish()
    }
}

impl NamedRegistryBaseResolver {
    /// Construct a resolver scoped strictly to `tenant_id` over `registry`.
    pub fn new(registry: Arc<ManifestRegistry>, tenant_id: ProjectId) -> Self {
        Self {
            registry,
            tenant_id,
            fallback: None,
        }
    }

    /// Attach an optional fallback [`BaseImageResolver`] invoked when a non-prefixed
    /// reference is not found in the tenant's named registry.
    pub fn with_fallback(mut self, fallback: Arc<dyn BaseImageResolver + Send + Sync>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Return the [`ProjectId`] enforced by this resolver.
    pub fn tenant_id(&self) -> ProjectId {
        self.tenant_id
    }

    fn resolve_named_snapshot(
        &self,
        raw_name: &str,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        validate_named_ref(raw_name, "named snapshot")?;
        let entry = self
            .registry
            .get_named_snapshot(self.tenant_id, raw_name)
            .ok_or_else(|| {
                ImageError::BuildPlan(format!(
                    "named snapshot {raw_name:?} not found for tenant {}",
                    self.tenant_id
                ))
            })?;
        let now_ms = self.registry.clock().now_unix_ms();
        if entry.is_expired(now_ms) {
            return Err(ImageError::BuildPlan(format!(
                "named snapshot {raw_name:?} for tenant {} has expired",
                self.tenant_id
            )));
        }
        verify_blob_exists(store, entry.manifest)?;
        Ok(ResolvedBaseImage {
            image_id: entry.manifest,
            manifest_digest: None,
        })
    }

    fn resolve_named_image(
        &self,
        raw_name: &str,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        validate_named_ref(raw_name, "named image")?;
        let entry = self
            .registry
            .get_named_image(self.tenant_id, raw_name)
            .ok_or_else(|| {
                ImageError::BuildPlan(format!(
                    "named image {raw_name:?} not found for tenant {}",
                    self.tenant_id
                ))
            })?;
        verify_blob_exists(store, entry.image_blob)?;
        Ok(ResolvedBaseImage {
            image_id: entry.image_blob,
            manifest_digest: None,
        })
    }
}

impl BaseImageResolver for NamedRegistryBaseResolver {
    fn resolve_base_image(
        &self,
        image_ref: &str,
        platform: &TargetPlatform,
        store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        if image_ref.is_empty() {
            return Err(ImageError::BuildPlan(
                "base image reference cannot be empty".into(),
            ));
        }
        if image_ref
            .bytes()
            .any(|b| b == 0 || b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ImageError::BuildPlan(format!(
                "base image reference {image_ref:?} contains NUL, whitespace, or control bytes"
            )));
        }
        if image_ref.contains("..") || image_ref.contains('\\') {
            return Err(ImageError::BuildPlan(format!(
                "base image reference {image_ref:?} contains forbidden path traversal"
            )));
        }

        if let Some(name) = image_ref
            .strip_prefix(RVISOR_SNAP_NAME_BASE_PREFIX)
            .or_else(|| image_ref.strip_prefix(SNAPSHOT_NAME_PREFIX))
            .or_else(|| image_ref.strip_prefix(SNAPSHOT_PREFIX))
        {
            return self.resolve_named_snapshot(name, store);
        }

        if let Some(name) = image_ref
            .strip_prefix(RVISOR_IMAGE_BASE_PREFIX)
            .or_else(|| image_ref.strip_prefix(IMAGE_PREFIX))
        {
            return self.resolve_named_image(name, store);
        }

        if is_valid_object_name(image_ref)
            && let Some(entry) = self.registry.get_named_image(self.tenant_id, image_ref)
        {
            verify_blob_exists(store, entry.image_blob)?;
            return Ok(ResolvedBaseImage {
                image_id: entry.image_blob,
                manifest_digest: None,
            });
        }

        if let Some(ref fallback) = self.fallback {
            return fallback.resolve_base_image(image_ref, platform, store);
        }

        if image_ref.contains('/') {
            return Err(ImageError::BuildPlan(format!(
                "unresolved or invalid base image reference {image_ref:?} (no fallback resolver configured)"
            )));
        }

        Err(ImageError::BuildPlan(format!(
            "named image {image_ref:?} not found for tenant {}",
            self.tenant_id
        )))
    }
}

fn verify_blob_exists(store: &dyn BlobStore, blob_id: BlobId) -> Result<(), ImageError> {
    if store.head(&blob_id)?.is_none() {
        return Err(ImageError::Blob(BlobError::NotFound(blob_id)));
    }
    Ok(())
}

fn validate_named_ref(name: &str, kind: &str) -> Result<(), ImageError> {
    if name.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "{kind} reference name cannot be empty"
        )));
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err(ImageError::BuildPlan(format!(
            "{kind} reference {name:?} must not contain path separators or `..`"
        )));
    }
    if !is_valid_object_name(name) {
        return Err(ImageError::BuildPlan(format!(
            "invalid {kind} reference {name:?}: must be 1..={MAX_OBJECT_NAME_LEN} ASCII chars starting with alphanumeric and containing only [a-zA-Z0-9._-]"
        )));
    }
    Ok(())
}

fn is_valid_object_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_OBJECT_NAME_LEN || name.contains("..") {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}
