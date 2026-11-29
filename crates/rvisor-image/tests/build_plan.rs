#![forbid(unsafe_code)]

//! Integration tests for `rvisor_image::build`:
//! - Build context ingestion (`ingest_build_context`) with `.dockerignore` pruning & negations
//! - Multi-stage `BuildPlan::compile` (global vs stage `ARG` scoping, `ENV` shadowing `ARG`,
//!   `--target` DAG pruning, `COPY --from` stage name/index/external image)
//! - Deterministic `StepCacheKey` invariance (comments/whitespace, mtime, unrelated context files
//!   even under `pack_small_files: true`) and sensitivity (content, mode, symlink target, env/arg,
//!   platform, parent snapshot)
//! - `BuildIndex` (`RVBI` in `IndexKind::BuildIndex`) round-trip, `IndexEnvelope::parse_refs` GC
//!   coverage, and corrupt-payload rejection

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore, hash_data, hash_index};
use rvisor_image::{
    BUILD_INDEX_HEADER_LEN, BUILD_INDEX_MAGIC, BUILD_INDEX_VERSION, BuildIndex, BuildOptions,
    BuildPlan, BuildStepKind, CopyFrom, CopySourceFs, Dockerfile, ImageConfig, ImageError,
    IngestOptions, StageBase, StepCacheKey, StepParent, TargetPlatform, compute_step_cache_key,
    ingest_build_context, ingest_single_binary,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-build-test-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, content).expect("write file");
}

#[test]
fn ingest_build_context_applies_dockerignore_and_dyn_blob_store() {
    let store_dir = TempDir::new("ctx-store");
    let ctx_dir = TempDir::new("ctx-src");
    let store = LocalDirStore::open(store_dir.path()).expect("open store");
    let dyn_store: &dyn BlobStore = &store;

    write_file(
        &ctx_dir.path().join(".dockerignore"),
        b"# ignore build outputs and secrets\n\
          target/\n\
          *.log\n\
          build/\n\
          !build/keep.txt\n\
          .env*\n\
          !.env.example\n",
    );
    write_file(&ctx_dir.path().join("Dockerfile"), b"FROM scratch\n");
    write_file(&ctx_dir.path().join("src/main.rs"), b"fn main() {}\n");
    write_file(&ctx_dir.path().join("debug.log"), b"ignored log\n");
    write_file(
        &ctx_dir.path().join("target/debug/bin"),
        b"huge ignored artifact\n",
    );
    write_file(&ctx_dir.path().join("build/junk.o"), b"ignored object\n");
    write_file(
        &ctx_dir.path().join("build/keep.txt"),
        b"kept by negation!\n",
    );
    write_file(&ctx_dir.path().join(".env"), b"SECRET=123\n");
    write_file(&ctx_dir.path().join(".env.example"), b"SECRET=\n");

    let ctx = ingest_build_context(dyn_store, ctx_dir.path(), &IngestOptions::default())
        .expect("ingest build context");
    assert!(ctx.ignored_entries >= 4);

    // Included files exist and read back identically.
    let main_ino = ctx.reader.resolve_path("/src/main.rs").unwrap().unwrap();
    assert_eq!(
        ctx.reader.read_file(dyn_store, main_ino).unwrap(),
        b"fn main() {}\n"
    );
    let kept_ino = ctx.reader.resolve_path("/build/keep.txt").unwrap().unwrap();
    assert_eq!(
        ctx.reader.read_file(dyn_store, kept_ino).unwrap(),
        b"kept by negation!\n"
    );
    assert!(ctx.reader.resolve_path("/.env.example").unwrap().is_some());

    // Ignored files/dirs were completely excluded!
    assert!(ctx.reader.resolve_path("/debug.log").unwrap().is_none());
    assert!(ctx.reader.resolve_path("/target").unwrap().is_none());
    assert!(ctx.reader.resolve_path("/build/junk.o").unwrap().is_none());
    assert!(ctx.reader.resolve_path("/.env").unwrap().is_none());
}

#[test]
fn build_plan_scoping_shadowing_and_target_pruning() {
    let df = Dockerfile::parse(
        r#"
ARG BASE=alpine:3.20
ARG SHARED=from-global

FROM $BASE AS builder
# Global SHARED is NOT in scope until re-declared!
ENV BEFORE_DECL=${SHARED:-unset}
ARG SHARED
ENV AFTER_DECL=$SHARED
# ENV shadows ARG!
ARG SHADOW=arg-val
ENV SHADOW=env-val
ENV CHECK_SHADOW=$SHADOW
# Docker pre-instruction ENV evaluation:
ENV X=one
ENV X=two Y=$X
WORKDIR /app
WORKDIR sub/dir
RUN echo building

FROM alpine:3.20 AS unused-stage
RUN echo never-needed

FROM scratch AS final
COPY --from=builder /app/sub/dir/out /bin/app
COPY --from=0 /etc/hosts /etc/hosts
COPY --from=busybox:1.36 /bin/busybox /bin/busybox
"#,
    )
    .expect("parse dockerfile");

    // 1. Default build targets `final` and prunes `unused-stage`!
    let opts = BuildOptions::default()
        .with_build_arg("BASE", "ubuntu:24.04")
        .with_build_arg("SHARED", "from-cli")
        .with_target_platform(TargetPlatform::parse("linux/arm64").unwrap());
    let plan = BuildPlan::compile(&df, &opts).expect("compile plan");

    assert_eq!(plan.target_stage_index, 2);
    assert_eq!(plan.stages.len(), 2); // builder (0) + final (2); unused-stage (1) pruned!
    assert_eq!(plan.stages[0].stage_index, 0);
    assert_eq!(plan.stages[0].base, StageBase::Image("ubuntu:24.04".into()));
    assert_eq!(plan.stages[1].stage_index, 2);
    assert_eq!(plan.stages[1].base, StageBase::Scratch);

    // Check strict ARG scoping + ENV shadowing + pre-instruction ENV evaluation in builder:
    let builder_steps = &plan.stages[0].steps;
    assert_eq!(
        builder_steps[0].kind,
        BuildStepKind::Env(vec![("BEFORE_DECL".into(), "unset".into())])
    );
    assert_eq!(
        builder_steps[2].kind,
        BuildStepKind::Env(vec![("AFTER_DECL".into(), "from-cli".into())])
    );
    assert_eq!(
        builder_steps[5].kind,
        BuildStepKind::Env(vec![("CHECK_SHADOW".into(), "env-val".into())])
    );
    assert_eq!(
        builder_steps[7].kind,
        BuildStepKind::Env(vec![("X".into(), "two".into()), ("Y".into(), "one".into()),])
    );
    // Relative WORKDIR resolution: `/app` + `sub/dir` -> `/app/sub/dir`.
    assert_eq!(
        builder_steps[9].kind,
        BuildStepKind::Workdir("/app/sub/dir".into())
    );
    assert_eq!(builder_steps[10].workdir, "/app/sub/dir");

    // Check COPY --from resolution in `final`:
    let final_steps = &plan.stages[1].steps;
    assert!(matches!(
        &final_steps[0].kind,
        BuildStepKind::Copy {
            from: CopyFrom::Stage(0),
            ..
        }
    ));
    assert!(matches!(
        &final_steps[1].kind,
        BuildStepKind::Copy {
            from: CopyFrom::Stage(0),
            ..
        }
    ));
    assert!(matches!(
        &final_steps[2].kind,
        BuildStepKind::Copy {
            from: CopyFrom::ExternalImage(img),
            ..
        } if img == "busybox:1.36"
    ));

    // 2. Explicit `--target builder` builds ONLY stage 0.
    let plan_builder =
        BuildPlan::compile(&df, &BuildOptions::default().with_target_stage("BUILDER"))
            .expect("compile target builder");
    assert_eq!(plan_builder.stages.len(), 1);
    assert_eq!(plan_builder.stages[0].stage_index, 0);

    // 3. Unknown `--target` returns error.
    assert!(BuildPlan::compile(&df, &BuildOptions::default().with_target_stage("nope")).is_err());
}

#[test]
fn derived_stage_inherits_env_workdir_user_shell_and_resets_stage_args() {
    let df = Dockerfile::parse(
        r#"
FROM alpine:3.20 AS base
ARG ONLY_BASE=secret
ENV APP_ENV=base-val
WORKDIR /srv/app
USER 1000:1000
SHELL ["/bin/bash", "-c"]

FROM base AS child
ENV DERIVED="${APP_ENV}:${ONLY_BASE:-gone}"
RUN echo "$DERIVED"
"#,
    )
    .unwrap();

    let plan = BuildPlan::compile(&df, &BuildOptions::default()).unwrap();
    assert_eq!(plan.stages.len(), 2);
    let child = plan.target_stage();
    assert_eq!(child.base, StageBase::Stage(0));
    assert_eq!(child.steps[0].workdir, "/srv/app");
    assert_eq!(child.steps[0].user, "1000:1000");
    assert_eq!(child.steps[0].shell, vec!["/bin/bash", "-c"]);
    assert_eq!(
        child.steps[0].kind,
        BuildStepKind::Env(vec![("DERIVED".into(), "base-val:gone".into())])
    );
    assert!(child.steps[1].args.is_empty());
}

#[test]
fn step_cache_key_determinism_and_copy_file_isolation() {
    let store_dir = TempDir::new("ck-store");
    let ctx_dir = TempDir::new("ck-ctx");
    let store = LocalDirStore::open(store_dir.path()).expect("open store");

    // Populate context with TWO small files (will be packed together by ExtentPacker!).
    write_file(
        &ctx_dir.path().join("a_unrelated.txt"),
        b"initial-unrelated-v1",
    );
    write_file(&ctx_dir.path().join("target.txt"), b"hello-target");
    write_file(&ctx_dir.path().join("dir/sub.txt"), b"sub-file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            ctx_dir.path().join("target.txt"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::os::unix::fs::symlink("sub.txt", ctx_dir.path().join("dir/link.txt")).unwrap();
    }

    let df_v1 = Dockerfile::parse(
        r#"
FROM scratch
WORKDIR /app
ENV MODE=prod
COPY target.txt /app/
COPY dir/ /app/dir/
RUN echo "hello"
"#,
    )
    .unwrap();

    // Same Dockerfile semantically, with extra comments, blank lines, and line continuations!
    let df_reformatted = Dockerfile::parse(
        r#"
# leading comment

FROM scratch

# comment before workdir
WORKDIR /app

# comment before env
ENV \
    # inline comment
    MODE=prod

COPY \
    target.txt \
    /app/
COPY dir/ /app/dir/

RUN echo "hello"
"#,
    )
    .unwrap();

    let opts =
        BuildOptions::default().with_target_platform(TargetPlatform::parse("linux/amd64").unwrap());
    let plan1 = BuildPlan::compile(&df_v1, &opts).unwrap();
    let plan2 = BuildPlan::compile(&df_reformatted, &opts).unwrap();

    let ctx1 = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let parent = StepParent::Scratch;
    let plat = &opts.target_platform;

    // 1. Whitespace/comment invariance across ALL steps!
    for (s1, s2) in plan1.stages[0].steps.iter().zip(&plan2.stages[0].steps) {
        let k1 = compute_step_cache_key(
            &parent,
            plat,
            s1,
            Some(CopySourceFs {
                reader: &ctx1.reader,
                store: &store,
            }),
        )
        .unwrap();
        let k2 = compute_step_cache_key(
            &parent,
            plat,
            s2,
            Some(CopySourceFs {
                reader: &ctx1.reader,
                store: &store,
            }),
        )
        .unwrap();
        assert_eq!(
            k1, k2,
            "step {} key must be independent of formatting",
            s1.step_index
        );
    }

    let copy_target_step = &plan1.stages[0].steps[2]; // `COPY target.txt /app/`
    let copy_dir_step = &plan1.stages[0].steps[3]; // `COPY dir/ /app/dir/`
    let run_step = &plan1.stages[0].steps[4]; // `RUN echo "hello"`

    let key_copy_v1 = compute_step_cache_key(
        &parent,
        plat,
        copy_target_step,
        Some(CopySourceFs {
            reader: &ctx1.reader,
            store: &store,
        }),
    )
    .unwrap();

    // 2. Edit an UNRELATED file (`a_unrelated.txt`, changing its size so ExtentPacker shifts
    //    `target.txt`'s offset in the packed blob!). `COPY target.txt /app/` MUST keep the EXACT
    //    SAME cache key!
    write_file(
        &ctx_dir.path().join("a_unrelated.txt"),
        b"completely-different-much-longer-unrelated-file-content-v2",
    );
    let ctx2 = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    assert_ne!(ctx1.image_id, ctx2.image_id);
    let key_copy_after_unrelated = compute_step_cache_key(
        &parent,
        plat,
        copy_target_step,
        Some(CopySourceFs {
            reader: &ctx2.reader,
            store: &store,
        }),
    )
    .unwrap();
    assert_eq!(
        key_copy_v1, key_copy_after_unrelated,
        "editing an unrelated context file MUST NOT bust COPY target.txt cache key"
    );

    // 3. Edit `target.txt` content -> MUST bust `COPY target.txt /app/`!
    write_file(&ctx_dir.path().join("target.txt"), b"hello-target-MODIFIED");
    let ctx3 = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let key_copy_modified = compute_step_cache_key(
        &parent,
        plat,
        copy_target_step,
        Some(CopySourceFs {
            reader: &ctx3.reader,
            store: &store,
        }),
    )
    .unwrap();
    assert_ne!(key_copy_v1, key_copy_modified);

    // 4. Restore content, change POSIX permission mode -> MUST bust `COPY target.txt /app/`!
    write_file(&ctx_dir.path().join("target.txt"), b"hello-target");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            ctx_dir.path().join("target.txt"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let ctx4 = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
        let key_copy_chmod = compute_step_cache_key(
            &parent,
            plat,
            copy_target_step,
            Some(CopySourceFs {
                reader: &ctx4.reader,
                store: &store,
            }),
        )
        .unwrap();
        assert_ne!(key_copy_v1, key_copy_chmod);
    }

    // 5. Symlink target change inside `dir/` -> MUST bust `COPY dir/ /app/dir/`!
    #[cfg(unix)]
    {
        let key_dir_v1 = compute_step_cache_key(
            &parent,
            plat,
            copy_dir_step,
            Some(CopySourceFs {
                reader: &ctx1.reader,
                store: &store,
            }),
        )
        .unwrap();
        fs::remove_file(ctx_dir.path().join("dir/link.txt")).unwrap();
        std::os::unix::fs::symlink("other.txt", ctx_dir.path().join("dir/link.txt")).unwrap();
        let ctx5 = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
        let key_dir_v2 = compute_step_cache_key(
            &parent,
            plat,
            copy_dir_step,
            Some(CopySourceFs {
                reader: &ctx5.reader,
                store: &store,
            }),
        )
        .unwrap();
        assert_ne!(key_dir_v1, key_dir_v2);
    }

    // 6. Platform change & parent snapshot change -> MUST bust `RUN` cache key!
    let k_run_amd64 =
        compute_step_cache_key::<LocalDirStore>(&parent, plat, run_step, None).unwrap();
    let arm64 = TargetPlatform::parse("linux/arm64").unwrap();
    let k_run_arm64 =
        compute_step_cache_key::<LocalDirStore>(&parent, &arm64, run_step, None).unwrap();
    assert_ne!(k_run_amd64, k_run_arm64);

    let fake_snap = hash_index(b"parent-snap-1");
    let k_run_snap = compute_step_cache_key::<LocalDirStore>(
        &StepParent::Snapshot(fake_snap),
        plat,
        run_step,
        None,
    )
    .unwrap();
    assert_ne!(k_run_amd64, k_run_snap);
}

#[test]
fn copy_from_stage_reader_and_globs_affect_step_cache_key() {
    let store_dir = TempDir::new("stage-copy");
    let store = LocalDirStore::open(store_dir.path()).expect("open store");

    let stage0_a = ingest_single_binary(
        &store,
        "/out/app",
        b"compiled-binary-v1",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    let stage0_b = ingest_single_binary(
        &store,
        "/out/app",
        b"compiled-binary-v2",
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    let reader_a = rvisor_image::ImageReader::load(&store, &stage0_a.image_id).unwrap();
    let reader_b = rvisor_image::ImageReader::load(&store, &stage0_b.image_id).unwrap();

    let df = Dockerfile::parse(
        r#"
FROM scratch AS builder
FROM scratch AS runtime
COPY --from=builder /out/a* /usr/local/bin/
"#,
    )
    .unwrap();
    let plan = BuildPlan::compile(&df, &BuildOptions::default()).unwrap();
    let copy_step = &plan.target_stage().steps[0];
    let plat = TargetPlatform::host_linux();

    let k_a = compute_step_cache_key(
        &StepParent::Scratch,
        &plat,
        copy_step,
        Some(CopySourceFs {
            reader: &reader_a,
            store: &store,
        }),
    )
    .unwrap();
    let k_b = compute_step_cache_key(
        &StepParent::Scratch,
        &plat,
        copy_step,
        Some(CopySourceFs {
            reader: &reader_b,
            store: &store,
        }),
    )
    .unwrap();
    assert_ne!(k_a, k_b);
}

#[test]
fn build_index_round_trip_gc_envelope_refs_and_corruption_rejection() {
    let store_dir = TempDir::new("bi-store");
    let store = LocalDirStore::open(store_dir.path()).expect("open store");
    let dyn_store: &dyn BlobStore = &store;

    let ctx_id = hash_index(b"build-context-index");
    let base1_id = hash_index(b"base-image-ubuntu");
    let base2_id = hash_index(b"base-image-alpine");
    let snap1_id = hash_index(b"step-1-snapshot");
    let snap2_id = hash_index(b"step-2-snapshot");
    let snap3_id = snap1_id; // shared snapshot across two cache keys!

    let k1 = StepCacheKey([0x11; 32]);
    let k2 = StepCacheKey([0x22; 32]);
    let k3 = StepCacheKey([0x05; 32]);

    let mut bi = BuildIndex::new().with_context(ctx_id);
    bi.add_base_image(base1_id);
    bi.add_base_image(base2_id);
    bi.add_base_image(base1_id); // duplicate ignored
    bi.insert_step(k1, snap1_id);
    bi.insert_step(k2, snap2_id);
    bi.insert_step(k3, snap3_id);

    assert_eq!(bi.len(), 3);
    assert_eq!(bi.lookup(&k1), Some(snap1_id));
    assert_eq!(bi.lookup(&StepCacheKey([0xFF; 32])), None);

    let stored_id = bi.store(dyn_store).expect("store BuildIndex");
    let loaded = BuildIndex::load(dyn_store, &stored_id).expect("load BuildIndex");
    assert_eq!(loaded, bi);

    // CRITICAL GC INVARIANT: 100% of referenced BlobIds appear in `IndexEnvelope::parse_refs`!
    let raw_bytes = store.get(&stored_id).expect("get raw BuildIndex");
    let (kind, env_refs) = IndexEnvelope::parse_refs(&raw_bytes).expect("parse_refs");
    assert_eq!(kind, IndexKind::BuildIndex);
    let ref_set: HashSet<_> = env_refs.into_iter().collect();
    for expected in [ctx_id, base1_id, base2_id, snap1_id, snap2_id] {
        assert!(
            ref_set.contains(&expected),
            "GC envelope refs missing {expected:?}"
        );
    }
    assert_eq!(ref_set.len(), 5); // deduplicated in envelope.refs!

    // Corrupt / malicious payload rejection:
    let wrong_kind = IndexEnvelope::new(IndexKind::ImageIndex, vec![], vec![]);
    assert!(matches!(
        BuildIndex::from_envelope(&wrong_kind),
        Err(ImageError::UnexpectedIndexKind(IndexKind::ImageIndex))
    ));

    let short = IndexEnvelope::new(IndexKind::BuildIndex, vec![], vec![0u8; 4]);
    assert!(matches!(
        BuildIndex::from_envelope(&short),
        Err(ImageError::BufferTooShort { .. })
    ));

    let mut bad_magic = vec![0u8; BUILD_INDEX_HEADER_LEN];
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        BuildIndex::from_envelope(&IndexEnvelope::new(
            IndexKind::BuildIndex,
            vec![],
            bad_magic
        )),
        Err(ImageError::InvalidMagic { .. })
    ));

    let mut bad_ver = vec![0u8; BUILD_INDEX_HEADER_LEN];
    bad_ver[0..4].copy_from_slice(&BUILD_INDEX_MAGIC);
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        BuildIndex::from_envelope(&IndexEnvelope::new(IndexKind::BuildIndex, vec![], bad_ver)),
        Err(ImageError::UnsupportedVersion(99))
    ));

    // Massive step_count DoS rejected cleanly without OOM!
    let mut huge = vec![0u8; BUILD_INDEX_HEADER_LEN];
    huge[0..4].copy_from_slice(&BUILD_INDEX_MAGIC);
    huge[4..6].copy_from_slice(&BUILD_INDEX_VERSION.to_le_bytes());
    huge[8..12].copy_from_slice(&u32::MAX.to_le_bytes()); // no context
    huge[16..20].copy_from_slice(&u32::MAX.to_le_bytes()); // huge step_count
    assert!(
        BuildIndex::from_envelope(&IndexEnvelope::new(IndexKind::BuildIndex, vec![], huge))
            .is_err()
    );

    // Unsorted / duplicate step keys rejected!
    let mut unsorted = vec![0u8; BUILD_INDEX_HEADER_LEN + 2 * 36];
    unsorted[0..4].copy_from_slice(&BUILD_INDEX_MAGIC);
    unsorted[4..6].copy_from_slice(&BUILD_INDEX_VERSION.to_le_bytes());
    unsorted[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    unsorted[16..20].copy_from_slice(&2u32.to_le_bytes());
    unsorted[BUILD_INDEX_HEADER_LEN..BUILD_INDEX_HEADER_LEN + 32].fill(0x20);
    unsorted[BUILD_INDEX_HEADER_LEN + 36..BUILD_INDEX_HEADER_LEN + 68].fill(0x10);
    let dummy_ref = hash_data(b"dummy");
    assert!(
        BuildIndex::from_envelope(&IndexEnvelope::new(
            IndexKind::BuildIndex,
            vec![dummy_ref],
            unsorted
        ))
        .is_err()
    );
}
