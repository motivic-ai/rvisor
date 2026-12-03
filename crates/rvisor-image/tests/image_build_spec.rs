#![forbid(unsafe_code)]

//! Unit and GC-pinning integration tests for canonical [`ImageBuildSpec`]
//! (`RVBS` inside `IndexKind::Spec`, Issue #161).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_image::{
    BuildIndex, BuildPlan, Dockerfile, IMAGE_BUILD_SPEC_MAGIC, ImageBuildBase, ImageBuildSpec,
    ImageConfig, ImageError, IngestOptions, TargetPlatform, ingest_build_context,
    ingest_single_binary,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-build-spec-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn round_trip_full_image_build_spec_pins_every_blob_in_envelope_refs() {
    let tmp = TempDir::new("rt-full");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(&ctx_dir).expect("mkdir ctx");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "ARG VERSION=1.0\nFROM alpine:3.20 AS builder\nCOPY app.bin /app\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("app.bin"), b"hello-build-spec").expect("write app");

    let ctx = ingest_build_context(&store, &ctx_dir, &IngestOptions::default()).expect("context");
    let base_img = ingest_single_binary(
        &store,
        "/bin/sh",
        b"base-bin",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("base image");
    let stage_img = ingest_single_binary(
        &store,
        "/bin/app",
        b"stage-bin",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("stage image");

    let cache_idx = BuildIndex {
        context_blob_id: Some(ctx.image_id),
        base_image_blob_ids: vec![base_img.image_id],
        step_snapshots: BTreeMap::new(),
    };
    let cache_id = cache_idx.store(&store).expect("store BuildIndex");

    let spec = ImageBuildSpec::new(ctx.image_id)
        .with_dockerfile_path("docker/Dockerfile.prod")
        .with_base_image(ImageBuildBase::ImageBlob(base_img.image_id))
        .with_build_arg("VERSION", "2.4")
        .with_build_arg("PROFILE", "release")
        .with_target_stage("builder")
        .with_target_platform(TargetPlatform::new("linux", "arm64", Some("v8".into())))
        .with_cache_index(cache_id)
        .with_stage_base_blob("alpine:3.20", stage_img.image_id)
        .with_stage_base_blob("shared-base", base_img.image_id) // intentionally duplicates base_img
        .with_no_cache(true);

    let (spec_id, _) = spec.store(&store).expect("store ImageBuildSpec");
    let env = store.get_index(&spec_id).expect("get_index");
    assert_eq!(env.kind, IndexKind::Spec);
    assert!(ImageBuildSpec::is_image_build_spec(&env));
    assert_eq!(&env.payload[0..4], &IMAGE_BUILD_SPEC_MAGIC);

    // Every referenced blob MUST appear in `env.refs` (deduplicated!) for envelope-only GC.
    let expected_refs: HashSet<BlobId> = HashSet::from([
        ctx.image_id,
        base_img.image_id,
        stage_img.image_id,
        cache_id,
    ]);
    let actual_refs: HashSet<BlobId> = env.refs.iter().copied().collect();
    assert_eq!(actual_refs, expected_refs);
    assert_eq!(
        env.refs.len(),
        expected_refs.len(),
        "refs must be deduplicated"
    );

    // Reload and verify 100% equality + direct BuildPlan::compile integration!
    let decoded = ImageBuildSpec::load(&store, &spec_id).expect("load ImageBuildSpec");
    assert_eq!(decoded, spec);

    let df = Dockerfile::parse("ARG VERSION=1.0\nFROM alpine:3.20 AS builder\nCOPY app.bin /app\n")
        .expect("parse Dockerfile");
    let plan = BuildPlan::compile(&df, &decoded.to_build_options())
        .expect("compile BuildPlan from ImageBuildSpec::to_build_options");
    assert_eq!(plan.target_stage().name.as_deref(), Some("builder"));
    assert_eq!(plan.stages.len(), 1);
}

#[test]
fn oci_ref_base_and_cold_boot_spec_disambiguation() {
    let tmp = TempDir::new("oci-vs-cold");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let ctx = ingest_single_binary(
        &store,
        "/Dockerfile",
        b"FROM scratch\n",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ctx");

    // ColdBootSpec (also IndexKind::Spec) MUST NOT be misidentified as ImageBuildSpec!
    let cold = ColdBootSpec {
        image: ctx.image_id,
        argv: vec!["/bin/app".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let cold_env = cold.to_envelope().expect("cold envelope");
    assert!(!ImageBuildSpec::is_image_build_spec(&cold_env));
    assert!(matches!(
        ImageBuildSpec::from_envelope(&cold_env),
        Err(ImageError::InvalidMagic { .. } | ImageError::BufferTooShort { .. })
    ));

    // ImageBuildSpec with OciRef base round-trips cleanly.
    let spec = ImageBuildSpec::new(ctx.image_id).with_base_image(ImageBuildBase::OciRef(
        "docker.io/library/alpine:3.20".into(),
    ));
    let (id, _) = spec.store(&store).expect("store");
    let loaded = ImageBuildSpec::load(&store, &id).expect("load");
    assert_eq!(loaded, spec);
    assert!(!loaded.no_cache);
    assert!(loaded.cache_index_blob.is_none());
}

#[test]
fn rejects_corrupt_reserved_unsorted_traversal_and_trailing_bytes() {
    let tmp = TempDir::new("validation");
    let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open store");
    let ctx = ingest_single_binary(
        &store,
        "/Dockerfile",
        b"FROM scratch\n",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ctx");

    // Path traversal, backslashes, non-canonical segments, & absolute Dockerfile paths rejected.
    for bad_path in [
        "../secret",
        "dir/../Dockerfile",
        "/etc/Dockerfile",
        "\\etc\\Dockerfile",
        "..\\secret",
        ".",
        "dir/.",
        "./Dockerfile",
        "Dockerfile/",
        "dir//Dockerfile",
    ] {
        assert!(
            ImageBuildSpec::new(ctx.image_id)
                .with_dockerfile_path(bad_path)
                .to_envelope()
                .is_err(),
            "expected bad dockerfile_path {bad_path:?} to be rejected"
        );
    }
    assert!(ImageBuildSpec::new(BlobId::ZERO).to_envelope().is_err());

    // Non-canonical TargetPlatform rejected when constructed directly, canonicalized via builder.
    let mut non_canon = ImageBuildSpec::new(ctx.image_id);
    non_canon.target_platform = TargetPlatform {
        os: "Linux".into(),
        arch: "x86_64".into(),
        variant: None,
    };
    assert!(non_canon.to_envelope().is_err());
    let canon = ImageBuildSpec::new(ctx.image_id).with_target_platform(TargetPlatform {
        os: "Linux".into(),
        arch: "x86_64".into(),
        variant: Some("".into()),
    });
    assert_eq!(
        canon.target_platform,
        TargetPlatform::new("linux", "amd64", None)
    );
    assert!(canon.to_envelope().is_ok());

    let valid_env = ImageBuildSpec::new(ctx.image_id)
        .with_build_arg("A", "1")
        .with_build_arg("B", "2")
        .to_envelope()
        .expect("valid envelope");

    // Orphaned unreferenced BlobId in envelope.refs rejected.
    let extra = ingest_single_binary(
        &store,
        "/extra",
        b"extra-blob",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("extra");
    let mut orphan_refs = valid_env.clone();
    orphan_refs.refs.push(extra.image_id);
    assert!(ImageBuildSpec::from_envelope(&orphan_refs).is_err());

    // Duplicate BlobId in envelope.refs rejected.
    let mut dup_refs = valid_env.clone();
    dup_refs.refs.push(ctx.image_id);
    assert!(ImageBuildSpec::from_envelope(&dup_refs).is_err());

    // Unsorted build_args keys ("Z" before "B") rejected.
    let mut unsorted = valid_env.clone();
    let pos_a = unsorted
        .payload
        .windows(10)
        .position(|w| w == [1, 0, 0, 0, b'A', 1, 0, 0, 0, b'1'])
        .expect("find arg A");
    unsorted.payload[pos_a + 4] = b'Z';
    assert!(ImageBuildSpec::from_envelope(&unsorted).is_err());

    // Wrong IndexKind rejected.
    let mut bad_kind = valid_env.clone();
    bad_kind.kind = IndexKind::BuildIndex;
    assert!(matches!(
        ImageBuildSpec::from_envelope(&bad_kind),
        Err(ImageError::UnexpectedIndexKind(IndexKind::BuildIndex))
    ));

    // Non-zero reserved flag bit rejected.
    let mut bad_flags = valid_env.clone();
    bad_flags.payload[6] = 0x02;
    assert!(matches!(
        ImageBuildSpec::from_envelope(&bad_flags),
        Err(ImageError::NonZeroReserved { .. })
    ));

    // Non-zero header reserved byte rejected.
    let mut bad_res = valid_env.clone();
    bad_res.payload[17] = 1;
    assert!(matches!(
        ImageBuildSpec::from_envelope(&bad_res),
        Err(ImageError::NonZeroReserved { .. })
    ));

    // Trailing bytes rejected.
    let mut trailing = valid_env.clone();
    trailing.payload.push(0);
    assert!(ImageBuildSpec::from_envelope(&trailing).is_err());

    // Out-of-bounds ref_index rejected.
    let mut bad_ref = valid_env.clone();
    bad_ref.payload[8..12].copy_from_slice(&99u32.to_le_bytes());
    assert!(ImageBuildSpec::from_envelope(&bad_ref).is_err());

    // Zero ref in envelope.refs rejected.
    let bad_zero_ref = IndexEnvelope::new(IndexKind::Spec, vec![BlobId::ZERO], valid_env.payload);
    assert!(ImageBuildSpec::from_envelope(&bad_zero_ref).is_err());
}
