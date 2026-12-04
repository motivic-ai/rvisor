use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_blob::{BlobError, BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    BaseImageResolver, ImageError, ImageOverlay, IngestOptions, ResolvedBaseImage, TargetPlatform,
    apply_overlay_to_image,
};
use rvisor_infra_registry::{
    Clock, ManifestRegistry, ManualClock, NamedImageEntry, NamedSnapshotEntry,
};
use tempfile::TempDir;

use super::registry_resolver::NamedRegistryBaseResolver;

struct StaticFallbackResolver {
    image_id: BlobId,
}

impl BaseImageResolver for StaticFallbackResolver {
    fn resolve_base_image(
        &self,
        _image_ref: &str,
        _platform: &TargetPlatform,
        _store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        Ok(ResolvedBaseImage {
            image_id: self.image_id,
            manifest_digest: Some("sha256:fallback".into()),
        })
    }
}

fn commit_tagged_image(store: &dyn BlobStore, marker: &str) -> BlobId {
    let mut overlay = ImageOverlay::new();
    overlay
        .write_file("/marker.txt", marker.as_bytes().to_vec())
        .expect("write marker");
    apply_overlay_to_image(store, None, &overlay, &IngestOptions::default())
        .expect("commit image")
        .image_id
}

#[test]
fn resolves_named_images_and_snapshots_with_strict_tenant_isolation() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let clock = Arc::new(ManualClock::new(10_000));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(
            tmp.path().join("registry"),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("open registry"),
    );

    let img_a = commit_tagged_image(&store, "tenant-a-image");
    let snap_a = commit_tagged_image(&store, "tenant-a-snap");
    let img_b = commit_tagged_image(&store, "tenant-b-image");

    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 100,
            name: "ubuntu-base".into(),
            image_blob: img_a,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put named image A");
    registry
        .put_named_snapshot(NamedSnapshotEntry {
            tenant_id: 100,
            name: "warm-snap".into(),
            manifest: snap_a,
            snapshot_id: None,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            expires_unix_ms: Some(20_000),
            labels: BTreeMap::new(),
        })
        .expect("put named snapshot A");
    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 200,
            name: "other-base".into(),
            image_blob: img_b,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put named image B");

    let platform = TargetPlatform::host_linux();
    let resolver_a = NamedRegistryBaseResolver::new(Arc::clone(&registry), 100);
    let resolver_b = NamedRegistryBaseResolver::new(Arc::clone(&registry), 200);

    // Tenant A resolves its own named image via all supported spellings.
    for ref_str in [
        "ubuntu-base",
        "image:ubuntu-base",
        "rvisor-image://ubuntu-base",
    ] {
        let resolved = resolver_a
            .resolve_base_image(ref_str, &platform, &store)
            .expect("resolve tenant A image");
        assert_eq!(resolved.image_id, img_a, "ref={ref_str}");
    }

    // Tenant A resolves its own named snapshot via all supported spellings.
    for ref_str in [
        "snapshot:warm-snap",
        "snapshot-name:warm-snap",
        "rvisor-snap-name://warm-snap",
    ] {
        let resolved = resolver_a
            .resolve_base_image(ref_str, &platform, &store)
            .expect("resolve tenant A snapshot");
        assert_eq!(resolved.image_id, snap_a, "ref={ref_str}");
    }

    // Tenant B MUST NOT resolve Tenant A's named image or named snapshot.
    for forbidden in [
        "ubuntu-base",
        "image:ubuntu-base",
        "rvisor-image://ubuntu-base",
        "snapshot:warm-snap",
        "snapshot-name:warm-snap",
        "rvisor-snap-name://warm-snap",
    ] {
        assert!(
            resolver_b
                .resolve_base_image(forbidden, &platform, &store)
                .is_err(),
            "tenant B must not resolve tenant A ref {forbidden:?}"
        );
    }

    // Expired named snapshot is rejected cleanly.
    clock.set(25_000);
    let err = resolver_a
        .resolve_base_image("snapshot:warm-snap", &platform, &store)
        .expect_err("expired snapshot must fail");
    assert!(
        err.to_string().contains("expired"),
        "expected expired error, got {err}"
    );
}

#[test]
fn rejects_invalid_names_traversal_and_missing_blobs() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let other_store =
        LocalDirStore::open(tmp.path().join("other-blobs")).expect("open other store");
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::new(ManualClock::new(
        1_000,
    ))));

    // Register a named image whose blob exists only in `other_store`, not in `store`.
    let missing_blob = commit_tagged_image(&other_store, "missing");
    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 1,
            name: "dangling".into(),
            image_blob: missing_blob,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("put dangling named image");

    let resolver = NamedRegistryBaseResolver::new(Arc::clone(&registry), 1);
    let platform = TargetPlatform::host_linux();

    match resolver.resolve_base_image("image:dangling", &platform, &store) {
        Err(ImageError::Blob(BlobError::NotFound(id))) => assert_eq!(id, missing_blob),
        other => panic!("expected BlobError::NotFound, got {other:?}"),
    }

    for bad in [
        "",
        "image:",
        "snapshot:",
        "snapshot-name:",
        "rvisor-image://",
        "rvisor-snap-name://",
        "image:../escape",
        "snapshot:foo/bar",
        "../secret",
        "a/b/../c",
        "bad\0name",
    ] {
        assert!(
            resolver.resolve_base_image(bad, &platform, &store).is_err(),
            "expected rejection for {bad:?}"
        );
    }
}

#[test]
fn delegates_unmatched_non_prefixed_refs_to_fallback() {
    let tmp = TempDir::new().expect("tempdir");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store");
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::new(ManualClock::new(
        1_000,
    ))));
    let fallback_id = commit_tagged_image(&store, "fallback-oci");

    let resolver = NamedRegistryBaseResolver::new(registry, 42).with_fallback(Arc::new(
        StaticFallbackResolver {
            image_id: fallback_id,
        },
    ));
    let platform = TargetPlatform::host_linux();

    let resolved = resolver
        .resolve_base_image("docker.io/library/alpine:3.20", &platform, &store)
        .expect("fallback must resolve OCI ref");
    assert_eq!(resolved.image_id, fallback_id);
    assert_eq!(resolved.manifest_digest.as_deref(), Some("sha256:fallback"));

    // Explicit `image:` or `snapshot:` misses still fail closed without falling back.
    assert!(
        resolver
            .resolve_base_image("image:does-not-exist", &platform, &store)
            .is_err()
    );
    assert!(
        resolver
            .resolve_base_image("snapshot:does-not-exist", &platform, &store)
            .is_err()
    );
}
