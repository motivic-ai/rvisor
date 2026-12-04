use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_image::{
    ImageBase, ImageOverlay, ImageReader, ImageRecipe, IngestOptions, apply_overlay_to_image,
};
use rvisor_infra_registry::{ManifestRegistry, ManualClock, NamedImageEntry};
use rvisor_protocol::JobId;
use tempfile::TempDir;

use super::registry_resolver::NamedRegistryBaseResolver;
use super::runner::ImageBuildJobRunner;
use super::{ImageBuildConfig, ImageBuildError};

fn commit_image_with_file(store: &dyn BlobStore, path: &str, data: &[u8]) -> BlobId {
    let mut overlay = ImageOverlay::new();
    overlay
        .write_file(path, data.to_vec())
        .expect("write file to overlay");
    apply_overlay_to_image(store, None, &overlay, &IngestOptions::default())
        .expect("commit image")
        .image_id
}

#[test]
fn execute_recipe_runs_multistage_copy_from_and_named_base() {
    let tmp = TempDir::new().expect("tempdir");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::new(ManualClock::new(
        1_000,
    ))));

    let builder_base =
        commit_image_with_file(store.as_ref(), "/seed/hello.txt", b"from-named-base");
    let context_blob = commit_image_with_file(store.as_ref(), "/app.txt", b"from-context");

    registry
        .put_named_image(NamedImageEntry {
            tenant_id: 55,
            name: "builder-img".into(),
            image_blob: builder_base,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            description: None,
            labels: BTreeMap::new(),
        })
        .expect("register named image");

    let recipe = ImageRecipe::new()
        .stage("builder", ImageBase::NamedImage("builder-img".into()))
        .copy(["app.txt"], "/out/app.txt")
        .stage("runtime", ImageBase::Scratch)
        .copy_from("builder", ["/out/app.txt"], "/app/app.txt")
        .copy_from("builder", ["/seed/hello.txt"], "/app/hello.txt");

    let resolver = Arc::new(NamedRegistryBaseResolver::new(registry, 55));
    let runner = ImageBuildJobRunner::new(Arc::clone(&store), ImageBuildConfig::new())
        .with_base_resolver(resolver);

    let outcome = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 1,
            },
            55,
            &recipe,
            Some(context_blob),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("execute_recipe must succeed");

    let reader = ImageReader::load(store.as_ref(), &outcome.final_image_id).expect("load final");
    let app_ino = reader
        .resolve_path("/app/app.txt")
        .expect("resolve /app/app.txt")
        .expect("exists");
    assert_eq!(
        reader
            .read_file(store.as_ref(), app_ino)
            .expect("read app.txt"),
        b"from-context"
    );
    let hello_ino = reader
        .resolve_path("/app/hello.txt")
        .expect("resolve /app/hello.txt")
        .expect("exists");
    assert_eq!(
        reader
            .read_file(store.as_ref(), hello_ino)
            .expect("read hello.txt"),
        b"from-named-base"
    );
}

#[test]
fn execute_recipe_rejects_empty_recipe_as_invalid_spec() {
    let tmp = TempDir::new().expect("tempdir");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let runner = ImageBuildJobRunner::new(store, ImageBuildConfig::new());

    let err = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 2,
            },
            1,
            &ImageRecipe::new(),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect_err("empty recipe must fail");
    assert!(
        matches!(err, ImageBuildError::InvalidSpec(_)),
        "expected InvalidSpec, got {err:?}"
    );
    assert_eq!(runner.stats().failed, 1);
}

#[test]
fn execute_recipe_blob_base_uses_pinned_stage_base_without_calling_primary_resolver() {
    use rvisor_image::{BaseImageResolver, ImageError, ResolvedBaseImage, TargetPlatform};

    struct PanicOnResolve;

    impl BaseImageResolver for PanicOnResolve {
        fn resolve_base_image(
            &self,
            image_ref: &str,
            _platform: &TargetPlatform,
            _store: &dyn BlobStore,
        ) -> Result<ResolvedBaseImage, ImageError> {
            panic!("primary resolver should not be called for pre-pinned blob ref {image_ref:?}");
        }
    }

    let tmp = TempDir::new().expect("tempdir");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
    let base_blob = commit_image_with_file(store.as_ref(), "/pinned.txt", b"from-pinned-blob");

    let recipe = ImageRecipe::new()
        .stage("app", ImageBase::Blob(base_blob))
        .env("MODE", "pinned");

    let runner = ImageBuildJobRunner::new(Arc::clone(&store), ImageBuildConfig::new())
        .with_base_resolver(Arc::new(PanicOnResolve));

    let outcome = runner
        .execute_recipe(
            JobId {
                shard: 0,
                sequence: 3,
            },
            1,
            &recipe,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("pre-pinned ImageBase::Blob must resolve without invoking primary resolver");

    let reader = ImageReader::load(store.as_ref(), &outcome.final_image_id).expect("load final");
    let ino = reader
        .resolve_path("/pinned.txt")
        .expect("resolve /pinned.txt")
        .expect("exists");
    assert_eq!(
        reader.read_file(store.as_ref(), ino).expect("read"),
        b"from-pinned-blob"
    );
}
