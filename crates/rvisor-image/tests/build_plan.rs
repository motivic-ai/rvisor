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
    BuildPlan, BuildStepKind, CopyFrom, CopySourceFs, Dockerfile, ImageBuildExecutor,
    ImageBuildSpec, ImageConfig, ImageError, IngestOptions, MAX_PLAN_RETAINED_BYTES,
    MAX_STAGE_ARG_BYTES, MAX_STAGE_ARGS, MAX_STAGE_ENV_BYTES, MAX_STAGE_ENV_VARS,
    MAX_STAGE_WORKDIR_BYTES, StageBase, StepCacheKey, StepParent, TargetPlatform,
    compute_step_cache_key, ingest_build_context, ingest_single_binary,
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

#[test]
fn regression_rejects_invalid_self_forward_and_empty_copy_from() {
    // Blocking #7 + Nit #2:
    let bad_cases = [
        // Empty `--from=`
        "FROM scratch AS a\nCOPY --from= foo /bar\n",
        // `--from=$UNSET` expands to empty
        "FROM scratch AS a\nCOPY --from=$UNSET foo /bar\n",
        // Self-reference by stage name
        "FROM scratch AS builder\nCOPY --from=builder /a /b\n",
        // Self-reference by numeric index
        "FROM scratch AS builder\nCOPY --from=0 /a /b\n",
        // Forward reference by stage name
        "FROM scratch AS first\nCOPY --from=second /a /b\nFROM scratch AS second\n",
        // Forward / out-of-range numeric index
        "FROM scratch AS first\nCOPY --from=1 /a /b\nFROM scratch AS second\n",
        "FROM scratch AS first\nCOPY --from=99 /a /b\n",
    ];

    for (idx, src) in bad_cases.iter().enumerate() {
        let df = Dockerfile::parse(src).unwrap_or_else(|e| panic!("case {idx} parse: {e}"));
        let err = BuildPlan::compile(&df, &BuildOptions::default()).unwrap_err();
        assert!(
            matches!(err, ImageError::BuildPlan(_)),
            "case {idx} ({src:?}) should fail with BuildPlan, got {err:?}"
        );
    }

    // Nit #2: manually constructed Dockerfile with mismatched stage.index fails cleanly (no panic).
    let mut df = Dockerfile::parse("FROM scratch AS a\nFROM a AS b\n").unwrap();
    df.stages[1].index = 99;
    assert!(matches!(
        BuildPlan::compile(&df, &BuildOptions::default()),
        Err(ImageError::BuildPlan(_))
    ));
}

#[test]
fn regression_multimatch_glob_empty_dest_owner_norm_dockerignore_symlink_and_escape() {
    // Blocking #8 + Minors #1, #7, #8, #12:
    let store_dir = TempDir::new("reg-b8-store");
    let ctx_dir = TempDir::new("reg-b8-ctx");
    let store = LocalDirStore::open(store_dir.path()).expect("open store");

    write_file(&ctx_dir.path().join("a.txt"), b"alpha");
    write_file(&ctx_dir.path().join("b.txt"), b"beta");
    write_file(&ctx_dir.path().join("src/keep.rs"), b"fn keep() {}");
    write_file(&ctx_dir.path().join("src/skip.tmp"), b"temporary");
    fs::create_dir_all(ctx_dir.path().join("empty_dir")).unwrap();

    let ctx = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();

    // Minor #1: build context normalizes host uid/gid to 0:0 across all inodes!
    for ino in 1..=(ctx.reader.inode_count() as u32) {
        let attrs = ctx.reader.getattr(rvisor_image::ImageInodeId(ino)).unwrap();
        assert_eq!(attrs.uid, 0, "inode {ino} uid must be normalized to 0");
        assert_eq!(attrs.gid, 0, "inode {ino} gid must be normalized to 0");
    }

    let plat = TargetPlatform::parse("linux/amd64").unwrap();
    let parent = StepParent::Scratch;
    let src_fs = CopySourceFs {
        reader: &ctx.reader,
        store: &store,
    };

    // Blocking #8 (part 1): multi-match single glob WITHOUT trailing `/` must fail instead of
    // silently dropping earlier matched files!
    let df_bad_glob = Dockerfile::parse("FROM scratch\nCOPY *.txt /app\n").unwrap();
    let plan_bad_glob = BuildPlan::compile(&df_bad_glob, &BuildOptions::default()).unwrap();
    let err_glob = compute_step_cache_key(
        &parent,
        &plat,
        &plan_bad_glob.stages[0].steps[0],
        Some(CopySourceFs {
            reader: &ctx.reader,
            store: &store,
        }),
    )
    .unwrap_err();
    assert!(matches!(err_glob, ImageError::BuildPlan(_)));

    // With trailing `/`, BOTH `a.txt` and `b.txt` contribute to the cache key!
    let df_good_glob = Dockerfile::parse("FROM scratch\nCOPY *.txt /app/\n").unwrap();
    let plan_good_glob = BuildPlan::compile(&df_good_glob, &BuildOptions::default()).unwrap();
    let k_glob_1 = compute_step_cache_key(
        &parent,
        &plat,
        &plan_good_glob.stages[0].steps[0],
        Some(CopySourceFs {
            reader: &ctx.reader,
            store: &store,
        }),
    )
    .unwrap();
    write_file(&ctx_dir.path().join("a.txt"), b"alpha-MODIFIED");
    let ctx_mod = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let k_glob_2 = compute_step_cache_key(
        &parent,
        &plat,
        &plan_good_glob.stages[0].steps[0],
        Some(CopySourceFs {
            reader: &ctx_mod.reader,
            store: &store,
        }),
    )
    .unwrap();
    assert_ne!(
        k_glob_1, k_glob_2,
        "changing first glob match a.txt must bust key"
    );

    // Blocking #8 (part 2): empty directory copies to different destinations MUST NOT collide!
    let df_empty_a = Dockerfile::parse("FROM scratch\nCOPY empty_dir/ /dir_a/\n").unwrap();
    let df_empty_b = Dockerfile::parse("FROM scratch\nCOPY empty_dir/ /dir_b/\n").unwrap();
    let plan_ea = BuildPlan::compile(&df_empty_a, &BuildOptions::default()).unwrap();
    let plan_eb = BuildPlan::compile(&df_empty_b, &BuildOptions::default()).unwrap();
    let k_ea = compute_step_cache_key(
        &parent,
        &plat,
        &plan_ea.stages[0].steps[0],
        Some(CopySourceFs {
            reader: &ctx.reader,
            store: &store,
        }),
    )
    .unwrap();
    let k_eb = compute_step_cache_key(
        &parent,
        &plat,
        &plan_eb.stages[0].steps[0],
        Some(CopySourceFs {
            reader: &ctx.reader,
            store: &store,
        }),
    )
    .unwrap();
    assert_ne!(
        k_ea, k_eb,
        "empty COPY to distinct destinations must not collide"
    );

    // Minor #8: root-escaping `..` in COPY source rejected cleanly!
    let df_escape = Dockerfile::parse("FROM scratch\nCOPY ../secret /app/\n").unwrap();
    let plan_escape = BuildPlan::compile(&df_escape, &BuildOptions::default()).unwrap();
    assert!(matches!(
        compute_step_cache_key(
            &parent,
            &plat,
            &plan_escape.stages[0].steps[0],
            Some(src_fs)
        ),
        Err(ImageError::BuildPlan(_))
    ));

    // Minor #12: COPY `--exclude=$PAT` expands variables AND ONBUILD uses canonical hashing!
    let df_excl = Dockerfile::parse(
        "FROM scratch\n\
         ENV EXCL=**/*.tmp\n\
         COPY --exclude=$EXCL src/ /app/\n\
         ONBUILD RUN echo one\n\
         ONBUILD RUN echo two\n",
    )
    .unwrap();
    let plan_excl = BuildPlan::compile(&df_excl, &BuildOptions::default()).unwrap();
    let excl_step = &plan_excl.stages[0].steps[1];
    assert!(matches!(
        &excl_step.kind,
        BuildStepKind::Copy { exclude, .. } if exclude == &["**/*.tmp"]
    ));
    let k_excl_1 = compute_step_cache_key(
        &parent,
        &plat,
        excl_step,
        Some(CopySourceFs {
            reader: &ctx.reader,
            store: &store,
        }),
    )
    .unwrap();
    // Editing excluded `src/skip.tmp` MUST NOT bust `COPY --exclude=$EXCL src/ /app/`!
    write_file(
        &ctx_dir.path().join("src/skip.tmp"),
        b"changed-temp-ignored",
    );
    let ctx_excl2 =
        ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let k_excl_2 = compute_step_cache_key(
        &parent,
        &plat,
        excl_step,
        Some(CopySourceFs {
            reader: &ctx_excl2.reader,
            store: &store,
        }),
    )
    .unwrap();
    assert_eq!(k_excl_1, k_excl_2);

    // Distinct ONBUILD steps produce distinct canonical keys!
    let k_ob1 = compute_step_cache_key::<LocalDirStore>(
        &parent,
        &plat,
        &plan_excl.stages[0].steps[2],
        None,
    )
    .unwrap();
    let k_ob2 = compute_step_cache_key::<LocalDirStore>(
        &parent,
        &plat,
        &plan_excl.stages[0].steps[3],
        None,
    )
    .unwrap();
    assert_ne!(k_ob1, k_ob2);

    // Minor #7: `.dockerignore` symlink rejected!
    #[cfg(unix)]
    {
        let sym_ctx = TempDir::new("dockerignore-symlink");
        write_file(&sym_ctx.path().join("real.ignore"), b"*.log\n");
        std::os::unix::fs::symlink(
            sym_ctx.path().join("real.ignore"),
            sym_ctx.path().join(".dockerignore"),
        )
        .unwrap();
        let err =
            ingest_build_context(&store, sym_ctx.path(), &IngestOptions::default()).unwrap_err();
        assert!(matches!(err, ImageError::DockerIgnore(_)));
    }
}

fn assert_build_plan_err(err: ImageError, expected_substrings: &[&str]) {
    let ImageError::BuildPlan(msg) = err else {
        panic!("expected ImageError::BuildPlan, got {err:?}");
    };
    for sub in expected_substrings {
        assert!(
            msg.contains(sub),
            "expected BuildPlan error to mention {sub:?}, got: {msg:?}"
        );
    }
}

#[test]
fn doubling_env_amplification_refused_by_stage_env_bytes_cap() {
    // Small (~1.5 KiB) Dockerfile: double a 16-byte ENV up to 512 KiB (15 doublings), then copy
    // it into 100 separate variables. Without aggregate bounds this would retain 50+ MiB in the
    // final env and gigabytes across cloned step environments.
    let mut src = String::from("FROM scratch\nENV A=0123456789abcdef\n");
    for _ in 0..15 {
        src.push_str("ENV A=$A$A\n");
    }
    for i in 0..100 {
        src.push_str(&format!("ENV V{i}=$A\n"));
    }
    assert!(
        src.len() < 2048,
        "test Dockerfile should stay under 2 KiB, got {} bytes",
        src.len()
    );

    let df = Dockerfile::parse(&src).expect("parse doubling ENV Dockerfile");
    let err = BuildPlan::compile(&df, &BuildOptions::default()).unwrap_err();
    // Instruction 16 (`ENV V0=$A`) crosses 1 MiB (A=512 KiB + V0=512 KiB + keys > 1 MiB).
    assert_build_plan_err(err, &["stage 0", "instruction 16", "MAX_STAGE_ENV_BYTES"]);

    // Single-line multi-pair `ENV` amplification must also be refused before expanding the rest.
    let mut oneline = String::from("FROM scratch\nENV A=0123456789abcdef\n");
    for _ in 0..14 {
        oneline.push_str("ENV A=$A$A\n");
    }
    oneline.push_str("ENV");
    for i in 0..100 {
        oneline.push_str(&format!(" V{i}=$A"));
    }
    oneline.push('\n');
    assert!(oneline.len() < 2048);
    let df_oneline = Dockerfile::parse(&oneline).expect("parse single-line ENV amplification");
    let err_oneline = BuildPlan::compile(&df_oneline, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(
        err_oneline,
        &["stage 0", "instruction 15", "MAX_STAGE_ENV_BYTES"],
    );
}

#[test]
fn doubling_arg_and_oversized_override_refused_by_stage_arg_bytes_cap() {
    // Stage-local ARG doubling + fan-out across 100 ARGs (< 2 KiB Dockerfile).
    let mut src = String::from("FROM scratch\nARG A=0123456789abcdef\n");
    for _ in 0..15 {
        src.push_str("ARG A=$A$A\n");
    }
    for i in 0..100 {
        src.push_str(&format!("ARG V{i}=$A\n"));
    }
    assert!(src.len() < 2048);

    let df = Dockerfile::parse(&src).expect("parse doubling ARG Dockerfile");
    let err = BuildPlan::compile(&df, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(err, &["stage 0", "instruction 16", "MAX_STAGE_ARG_BYTES"]);

    // Oversized `--build-arg` override on a stage ARG (bypasses `expand_word`).
    let df_stage = Dockerfile::parse("FROM scratch\nARG BIG\n").unwrap();
    let opts_over =
        BuildOptions::default().with_build_arg("BIG", "x".repeat(MAX_STAGE_ARG_BYTES - 2));
    let err_stage = BuildPlan::compile(&df_stage, &opts_over).unwrap_err();
    assert_build_plan_err(
        err_stage,
        &["stage 0", "instruction 0", "MAX_STAGE_ARG_BYTES"],
    );

    // Oversized `--build-arg` override on a global ARG before FROM.
    let df_global = Dockerfile::parse("ARG BIG\nFROM scratch\n").unwrap();
    let err_global = BuildPlan::compile(&df_global, &opts_over).unwrap_err();
    assert_build_plan_err(err_global, &["global ARG 0", "MAX_STAGE_ARG_BYTES"]);

    // Global ARG doubling bomb before FROM is refused during `Dockerfile::parse` before OOM.
    let mut global_bomb = String::from("ARG A=0123456789abcdef\n");
    for _ in 0..15 {
        global_bomb.push_str("ARG A=$A$A\n");
    }
    for i in 0..100 {
        global_bomb.push_str(&format!("ARG V{i}=$A\n"));
    }
    global_bomb.push_str("FROM scratch\n");
    assert!(global_bomb.len() < 2048);
    let err_parse = Dockerfile::parse(&global_bomb).unwrap_err();
    assert!(
        matches!(err_parse, ImageError::DockerfileParse { ref message, .. } if message.contains("MAX_STAGE_ARG_BYTES")),
        "expected DockerfileParse mentioning MAX_STAGE_ARG_BYTES, got {err_parse:?}"
    );
}

#[test]
fn env_exact_bounds_and_one_over_stage_env_bytes_and_vars_caps() {
    // 1. Exact byte bound: "A" (1) + val_a + "B" (1) + val_b == MAX_STAGE_ENV_BYTES.
    let val_a_len = MAX_STAGE_ENV_BYTES / 2 - 1;
    let val_b_len = MAX_STAGE_ENV_BYTES - (1 + val_a_len) - 1;
    let exact_bytes_src = format!(
        "FROM scratch\nENV A={}\nENV B={}\nENV B={}\n",
        "a".repeat(val_a_len),
        "b".repeat(val_b_len),
        "c".repeat(val_b_len), // overwriting an existing key at exact bound stays allowed
    );
    let df_exact = Dockerfile::parse(&exact_bytes_src).unwrap();
    let plan = BuildPlan::compile(&df_exact, &BuildOptions::default()).unwrap();
    assert_eq!(plan.stages[0].steps.len(), 3);

    // One byte over MAX_STAGE_ENV_BYTES is refused.
    let over_bytes_src = format!(
        "FROM scratch\nENV A={}\nENV B={}\n",
        "a".repeat(val_a_len),
        "b".repeat(val_b_len + 1),
    );
    let df_over = Dockerfile::parse(&over_bytes_src).unwrap();
    let err = BuildPlan::compile(&df_over, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(err, &["stage 0", "instruction 1", "MAX_STAGE_ENV_BYTES"]);

    // 2. Exact variable count: MAX_STAGE_ENV_VARS distinct keys + an overwrite is accepted.
    let mut exact_count_src = String::from("FROM scratch\n");
    for i in 0..MAX_STAGE_ENV_VARS {
        exact_count_src.push_str(&format!("ENV K{i}=v\n"));
    }
    exact_count_src.push_str("ENV K0=updated\n");
    let df_count_ok = Dockerfile::parse(&exact_count_src).unwrap();
    BuildPlan::compile(&df_count_ok, &BuildOptions::default()).unwrap();

    // One variable over MAX_STAGE_ENV_VARS is refused.
    let mut over_count_src = String::from("FROM scratch\n");
    for i in 0..=MAX_STAGE_ENV_VARS {
        over_count_src.push_str(&format!("ENV K{i}=v\n"));
    }
    let df_count_over = Dockerfile::parse(&over_count_src).unwrap();
    let err = BuildPlan::compile(&df_count_over, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(
        err,
        &[
            "stage 0",
            &format!("instruction {MAX_STAGE_ENV_VARS}"),
            "MAX_STAGE_ENV_VARS",
        ],
    );
}

#[test]
fn arg_exact_bounds_and_one_over_stage_arg_bytes_and_count_caps() {
    // 1. Exact byte bound via `--build-arg` overrides.
    let df = Dockerfile::parse("FROM scratch\nARG A\nARG B\nARG B\n").unwrap();
    let val_a_len = MAX_STAGE_ARG_BYTES / 2 - 1;
    let val_b_len = MAX_STAGE_ARG_BYTES - (1 + val_a_len) - 1;
    let opts_exact = BuildOptions::default()
        .with_build_arg("A", "a".repeat(val_a_len))
        .with_build_arg("B", "b".repeat(val_b_len));
    BuildPlan::compile(&df, &opts_exact).unwrap();

    // One byte over MAX_STAGE_ARG_BYTES is refused.
    let opts_over = BuildOptions::default()
        .with_build_arg("A", "a".repeat(val_a_len))
        .with_build_arg("B", "b".repeat(val_b_len + 1));
    let err = BuildPlan::compile(&df, &opts_over).unwrap_err();
    assert_build_plan_err(err, &["stage 0", "instruction 1", "MAX_STAGE_ARG_BYTES"]);

    // 2. Exact ARG count: MAX_STAGE_ARGS distinct bindings + re-declaration is accepted.
    let mut exact_count_src = String::from("FROM scratch\n");
    for i in 0..MAX_STAGE_ARGS {
        exact_count_src.push_str(&format!("ARG A{i}=v\n"));
    }
    exact_count_src.push_str("ARG A0=updated\n");
    let df_count_ok = Dockerfile::parse(&exact_count_src).unwrap();
    BuildPlan::compile(&df_count_ok, &BuildOptions::default()).unwrap();

    // One ARG over MAX_STAGE_ARGS is refused.
    let mut over_count_src = String::from("FROM scratch\n");
    for i in 0..=MAX_STAGE_ARGS {
        over_count_src.push_str(&format!("ARG A{i}=v\n"));
    }
    let df_count_over = Dockerfile::parse(&over_count_src).unwrap();
    let err = BuildPlan::compile(&df_count_over, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(
        err,
        &[
            "stage 0",
            &format!("instruction {MAX_STAGE_ARGS}"),
            "MAX_STAGE_ARGS",
        ],
    );
}

#[test]
fn inherited_env_counts_toward_stage_env_bytes_and_vars_caps() {
    // 1. Inherited from an earlier stage (`FROM base`): bytes bound.
    let parent_val_len = 600 * 1024;
    let remaining_val_len = MAX_STAGE_ENV_BYTES - (1 + parent_val_len) - 1;
    let exact_inherited_bytes = format!(
        "FROM scratch AS base\nENV A={}\nFROM base AS child\nENV B={}\n",
        "a".repeat(parent_val_len),
        "b".repeat(remaining_val_len),
    );
    BuildPlan::compile(
        &Dockerfile::parse(&exact_inherited_bytes).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap();

    let over_inherited_bytes = format!(
        "FROM scratch AS base\nENV A={}\nFROM base AS child\nENV B={}\n",
        "a".repeat(parent_val_len),
        "b".repeat(remaining_val_len + 1),
    );
    let err = BuildPlan::compile(
        &Dockerfile::parse(&over_inherited_bytes).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(err, &["stage 1", "instruction 0", "MAX_STAGE_ENV_BYTES"]);

    // 2. Inherited from an earlier stage (`FROM base`): count bound.
    let mut inherited_count = String::from("FROM scratch AS base\n");
    for i in 0..600 {
        inherited_count.push_str(&format!("ENV P{i}=1\n"));
    }
    inherited_count.push_str("FROM base AS child\n");
    for i in 0..(MAX_STAGE_ENV_VARS - 600) {
        inherited_count.push_str(&format!("ENV C{i}=1\n"));
    }
    BuildPlan::compile(
        &Dockerfile::parse(&inherited_count).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap();

    inherited_count.push_str("ENV OVERFLOW=1\n");
    let err = BuildPlan::compile(
        &Dockerfile::parse(&inherited_count).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &[
            "stage 1",
            &format!("instruction {}", MAX_STAGE_ENV_VARS - 600),
            "MAX_STAGE_ENV_VARS",
        ],
    );

    // 3. Inherited from an OCI / RVIM base image (`FROM base:1`) during `ImageBuildExecutor`.
    let store_dir = TempDir::new("inherited-base-env-store");
    let ctx_dir = TempDir::new("inherited-base-env-ctx");
    let store = LocalDirStore::open(store_dir.path()).unwrap();

    let base_bytes_img = ingest_single_binary(
        &store,
        "/bin/app",
        b"x",
        ImageConfig {
            env: vec![format!("A={}", "a".repeat(parent_val_len))],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .unwrap();

    // Exact combined bytes across base image + Dockerfile ENV succeeds.
    write_file(
        &ctx_dir.path().join("Dockerfile"),
        format!("FROM base:1\nENV B={}\n", "b".repeat(remaining_val_len)).as_bytes(),
    );
    let ctx_ok = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let spec_ok = ImageBuildSpec::new(ctx_ok.image_id)
        .with_stage_base_blob("base:1", base_bytes_img.image_id);
    ImageBuildExecutor::new(&store)
        .execute_spec(&spec_ok)
        .expect("exact combined base + stage ENV bytes should succeed");

    // One byte over combined bytes is refused.
    write_file(
        &ctx_dir.path().join("Dockerfile"),
        format!("FROM base:1\nENV B={}\n", "b".repeat(remaining_val_len + 1)).as_bytes(),
    );
    let ctx_over = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let spec_over = ImageBuildSpec::new(ctx_over.image_id)
        .with_stage_base_blob("base:1", base_bytes_img.image_id);
    let err = ImageBuildExecutor::new(&store)
        .execute_spec(&spec_over)
        .unwrap_err();
    assert_build_plan_err(err, &["stage 0", "instruction 0", "MAX_STAGE_ENV_BYTES"]);

    // Inherited base image ENV count: 1000 vars in base + 24 in stage succeeds, + 25 fails.
    let base_count_img = ingest_single_binary(
        &store,
        "/bin/app",
        b"x",
        ImageConfig {
            env: (0..1000).map(|i| format!("B{i}=1")).collect(),
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .unwrap();
    let mut stage_df = String::from("FROM base:count\n");
    for i in 0..(MAX_STAGE_ENV_VARS - 1000) {
        stage_df.push_str(&format!("ENV S{i}=1\n"));
    }
    write_file(&ctx_dir.path().join("Dockerfile"), stage_df.as_bytes());
    let ctx_cnt_ok =
        ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let spec_cnt_ok = ImageBuildSpec::new(ctx_cnt_ok.image_id)
        .with_stage_base_blob("base:count", base_count_img.image_id);
    ImageBuildExecutor::new(&store)
        .execute_spec(&spec_cnt_ok)
        .expect("exact combined base + stage ENV count should succeed");

    stage_df.push_str("ENV ONE_TOO_MANY=1\n");
    write_file(&ctx_dir.path().join("Dockerfile"), stage_df.as_bytes());
    let ctx_cnt_over =
        ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let spec_cnt_over = ImageBuildSpec::new(ctx_cnt_over.image_id)
        .with_stage_base_blob("base:count", base_count_img.image_id);
    let err = ImageBuildExecutor::new(&store)
        .execute_spec(&spec_cnt_over)
        .unwrap_err();
    assert_build_plan_err(
        err,
        &[
            "stage 0",
            &format!("instruction {}", MAX_STAGE_ENV_VARS - 1000),
            "MAX_STAGE_ENV_VARS",
        ],
    );
}

#[test]
fn workdir_exact_bound_and_one_over_stage_workdir_bytes_cap() {
    let exact_wd = format!(
        "FROM scratch\nWORKDIR /{}\n",
        "a".repeat(MAX_STAGE_WORKDIR_BYTES - 1)
    );
    BuildPlan::compile(
        &Dockerfile::parse(&exact_wd).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap();

    let mut wd_bomb = String::from("FROM scratch\nENV A=0123456789abcdef\n");
    for _ in 0..7 {
        wd_bomb.push_str("ENV A=$A$A\n"); // 2048 bytes
    }
    wd_bomb.push_str("WORKDIR /$A\nWORKDIR $A\n"); // 1 + 2048 + 1 + 2048 = 4098 > 4095
    let err = BuildPlan::compile(
        &Dockerfile::parse(&wd_bomb).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &["stage 0", "instruction 9", "MAX_STAGE_WORKDIR_BYTES"],
    );
}

#[test]
fn steps_times_env_bounded_by_plan_retained_bytes_cap() {
    // One ENV just under 1 MiB followed by cheap one-line steps.
    let val_len = MAX_STAGE_ENV_BYTES - 16;
    let overhead = 64;
    let shell_charge = "/bin/sh".len() + "-c".len() + 2 * overhead;
    let step0_charge = "scratch".len() + shell_charge + val_len;
    let per_step_charge = (1 + val_len + overhead) + shell_charge;
    let max_extra_steps = (MAX_PLAN_RETAINED_BYTES - step0_charge) / per_step_charge;

    let mut under = format!("FROM scratch\nENV A={}\n", "a".repeat(val_len));
    for _ in 0..max_extra_steps {
        under.push_str("RUN true\n");
    }
    let plan = BuildPlan::compile(
        &Dockerfile::parse(&under).unwrap(),
        &BuildOptions::default(),
    )
    .expect("steps under MAX_PLAN_RETAINED_BYTES should compile");
    assert_eq!(plan.stages[0].steps.len(), 1 + max_extra_steps);

    // Adding more steps crosses the budget on instruction `max_extra_steps + 1` before cloning it.
    let mut over = under;
    for _ in 0..2000 {
        over.push_str("RUN true\n");
    }
    let err = BuildPlan::compile(&Dockerfile::parse(&over).unwrap(), &BuildOptions::default())
        .unwrap_err();
    assert_build_plan_err(
        err,
        &[
            "stage 0",
            &format!("instruction {}", max_extra_steps + 1),
            "MAX_PLAN_RETAINED_BYTES",
        ],
    );
}

#[test]
fn env_overwrites_of_single_key_refused_by_plan_retained_bytes_cap() {
    // Repeated `ENV K=<large>` lines overwriting the same key stay under MAX_STAGE_ENV_BYTES
    // (1 MiB) and MAX_STAGE_ENV_VARS (1024), but retained step snapshots + operands cross 64 MiB.
    let mut src = String::from("FROM scratch\nARG BIG\n");
    for _ in 0..100 {
        src.push_str("ENV K=$BIG\n");
    }
    let opts = BuildOptions::default().with_build_arg("BIG", "x".repeat(512 * 1024));
    let err = BuildPlan::compile(&Dockerfile::parse(&src).unwrap(), &opts).unwrap_err();
    assert_build_plan_err(err, &["stage 0", "MAX_PLAN_RETAINED_BYTES"]);

    // Single-line repeated overwrites of one key (`ENV A=$A A=$A ...`) also hit the plan budget.
    let mut oneline = String::from("FROM scratch\nENV A=0123456789abcdef\n");
    for _ in 0..15 {
        oneline.push_str("ENV A=$A$A\n"); // 512 KiB
    }
    let repeats = (MAX_PLAN_RETAINED_BYTES / (512 * 1024)) + 4;
    oneline.push_str("ENV");
    for _ in 0..repeats {
        oneline.push_str(" A=$A");
    }
    oneline.push('\n');
    let err = BuildPlan::compile(
        &Dockerfile::parse(&oneline).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &["stage 0", "instruction 16", "MAX_PLAN_RETAINED_BYTES"],
    );
}

#[test]
fn expanded_operands_label_expose_copy_refused_by_plan_retained_bytes_cap() {
    // Double a 16-byte ENV to 512 KiB, then expand it repeatedly into non-ENV/ARG operands.
    let mut prefix = String::from("FROM scratch\nENV A=0123456789abcdef\n");
    for _ in 0..15 {
        prefix.push_str("ENV A=$A$A\n");
    }
    let repeats = (MAX_PLAN_RETAINED_BYTES / (512 * 1024)) + 4;

    let mut label_src = prefix.clone();
    label_src.push_str("LABEL");
    for i in 0..repeats {
        label_src.push_str(&format!(" L{i}=$A"));
    }
    label_src.push('\n');
    let err = BuildPlan::compile(
        &Dockerfile::parse(&label_src).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &["stage 0", "instruction 16", "MAX_PLAN_RETAINED_BYTES"],
    );

    let mut expose_src = prefix.clone();
    expose_src.push_str("EXPOSE");
    for _ in 0..repeats {
        expose_src.push_str(" $A");
    }
    expose_src.push('\n');
    let err = BuildPlan::compile(
        &Dockerfile::parse(&expose_src).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &["stage 0", "instruction 16", "MAX_PLAN_RETAINED_BYTES"],
    );

    let mut copy_src = prefix;
    copy_src.push_str("COPY");
    for _ in 0..repeats {
        copy_src.push_str(" $A");
    }
    copy_src.push_str(" /dest/\n");
    let err = BuildPlan::compile(
        &Dockerfile::parse(&copy_src).unwrap(),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert_build_plan_err(
        err,
        &["stage 0", "instruction 16", "MAX_PLAN_RETAINED_BYTES"],
    );
}

#[test]
fn normal_corpus_dockerfile_compiles_within_all_plan_bounds() {
    let df = Dockerfile::parse(
        r#"# syntax=docker/dockerfile:1.7
ARG RUST_VERSION=1.82
ARG TARGET_PLATFORM=linux/amd64

FROM --platform=$TARGET_PLATFORM rust:${RUST_VERSION}-alpine AS builder
ARG RUST_VERSION
ARG PROFILE=release
LABEL org.opencontainers.image.title="demo-service" \
      org.opencontainers.image.version="1.0.0"
ENV CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
SHELL ["/bin/sh", "-c"]
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --${PROFILE} && cp target/${PROFILE}/app /out/app

FROM scratch AS runtime
COPY --from=builder --chown=65532:65532 --chmod=0555 --link /out/app /app
USER 65532:65532
EXPOSE 8080/tcp
ENTRYPOINT ["/app"]
CMD ["--serve"]
"#,
    )
    .expect("parse corpus Dockerfile");

    let plan =
        BuildPlan::compile(&df, &BuildOptions::default()).expect("compile corpus Dockerfile");
    assert_eq!(plan.stages.len(), 2);
    assert_eq!(plan.target_stage().name.as_deref(), Some("runtime"));
    assert_eq!(plan.target_stage().steps.len(), 5);
}

#[test]
fn stage_inheritance_clone_refused_by_plan_retained_bytes_cap() {
    let make_df = |children: usize| {
        let mut src = String::from("FROM scratch AS b\nENV A=0123456789abcde\n");
        for _ in 0..16 {
            src.push_str("ENV A=$A$A\n");
        }
        for _ in 0..children {
            src.push_str("FROM b\n");
        }
        src
    };

    let df_ok = Dockerfile::parse(&make_df(10)).expect("parse small stage inheritance");
    BuildPlan::compile(&df_ok, &BuildOptions::default())
        .expect("small count of inherited stages should compile");

    let df_over = Dockerfile::parse(&make_df(70)).expect("parse large stage inheritance");
    let err = BuildPlan::compile(&df_over, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(err, &["FROM", "MAX_PLAN_RETAINED_BYTES"]);
}

#[test]
fn parse_from_expansion_refused_by_plan_retained_bytes_cap() {
    let make_df = |stages: usize| {
        let mut src = String::from("ARG A=0123456789abcde\n");
        for _ in 0..16 {
            src.push_str("ARG A=$A$A\n");
        }
        for _ in 0..stages {
            src.push_str("FROM --platform=linux/$A $A\n");
        }
        src
    };

    let df_ok = Dockerfile::parse(&make_df(5)).expect("parse small FROM expansion");
    BuildPlan::compile(&df_ok, &BuildOptions::default())
        .expect("small count of expanded FROM stages should compile");

    let err = Dockerfile::parse(&make_df(40)).unwrap_err();
    assert!(
        matches!(
            err,
            ImageError::DockerfileParse { line, ref message }
                if line > 17 && message.contains("MAX_PLAN_RETAINED_BYTES")
        ),
        "expected DockerfileParse naming FROM line and MAX_PLAN_RETAINED_BYTES, got {err:?}"
    );
}

#[test]
fn shell_empty_elements_structural_overhead_refused_by_plan_retained_bytes_cap() {
    let make_df = |elems: usize, runs: usize| {
        let mut src = String::from("FROM scratch\nSHELL [");
        for i in 0..elems {
            if i > 0 {
                src.push(',');
            }
            src.push_str("\"\"");
        }
        src.push_str("]\n");
        for _ in 0..runs {
            src.push_str("RUN a\n");
        }
        src
    };

    let df_ok = Dockerfile::parse(&make_df(4096, 10)).expect("parse small empty SHELL");
    BuildPlan::compile(&df_ok, &BuildOptions::default())
        .expect("small RUN count with empty SHELL elements should compile");

    let df_over = Dockerfile::parse(&make_df(4096, 260)).expect("parse large empty SHELL");
    let err = BuildPlan::compile(&df_over, &BuildOptions::default()).unwrap_err();
    assert_build_plan_err(err, &["stage 0", "MAX_PLAN_RETAINED_BYTES"]);
}

#[test]
fn global_arg_overwrite_loop_refused_by_parse_and_plan_budgets() {
    // 1. Parse-time global `ARG A=$A` overwrite loop.
    let make_loop_df = |overwrites: usize| {
        let mut src = String::from("ARG A=0123456789abcde\n");
        for _ in 0..16 {
            src.push_str("ARG A=$A$A\n");
        }
        for _ in 0..overwrites {
            src.push_str("ARG A=$A\n");
        }
        src.push_str("FROM scratch\n");
        src
    };

    let df_ok = Dockerfile::parse(&make_loop_df(10)).expect("parse small global ARG loop");
    BuildPlan::compile(&df_ok, &BuildOptions::default())
        .expect("small global ARG overwrite count should compile");

    let err_parse = Dockerfile::parse(&make_loop_df(70)).unwrap_err();
    assert!(
        matches!(
            err_parse,
            ImageError::DockerfileParse { line, ref message }
                if line > 17 && message.contains("MAX_PLAN_RETAINED_BYTES")
        ),
        "expected DockerfileParse naming ARG line and MAX_PLAN_RETAINED_BYTES, got {err_parse:?}"
    );

    // 2. Compile-time global `ARG A` overwrite loop via `--build-arg`.
    let make_override_df = |overwrites: usize| {
        let mut src = String::new();
        for _ in 0..overwrites {
            src.push_str("ARG A\n");
        }
        src.push_str("FROM scratch\n");
        src
    };
    let opts = BuildOptions::default().with_build_arg("A", "a".repeat(983_040));

    let df_ov_ok =
        Dockerfile::parse(&make_override_df(10)).expect("parse small global ARG override loop");
    BuildPlan::compile(&df_ov_ok, &opts).expect("small global ARG override count should compile");

    let df_ov_over =
        Dockerfile::parse(&make_override_df(70)).expect("parse large global ARG override loop");
    let err_compile = BuildPlan::compile(&df_ov_over, &opts).unwrap_err();
    assert_build_plan_err(err_compile, &["global ARG", "MAX_PLAN_RETAINED_BYTES"]);

    // 3. Compile-time global `ARG B=$A` expansion loop fed by `--build-arg A` (expands to ""
    // at parse time so `Dockerfile::parse` succeeds and `BuildPlan::compile` enforces the cap).
    let make_compile_exp_df = |overwrites: usize| {
        let mut src = String::from("ARG A\n");
        for _ in 0..overwrites {
            src.push_str("ARG B=$A\n");
        }
        src.push_str("FROM scratch\n");
        src
    };
    let opts_half = BuildOptions::default().with_build_arg("A", "a".repeat(500 * 1024));
    let df_exp_ok =
        Dockerfile::parse(&make_compile_exp_df(10)).expect("parse small compile ARG expansion");
    BuildPlan::compile(&df_exp_ok, &opts_half)
        .expect("small compile global ARG expansion count should compile");

    let df_exp_over =
        Dockerfile::parse(&make_compile_exp_df(135)).expect("parse large compile ARG expansion");
    let err_exp = BuildPlan::compile(&df_exp_over, &opts_half).unwrap_err();
    assert_build_plan_err(err_exp, &["global ARG", "MAX_PLAN_RETAINED_BYTES"]);
}

#[test]
fn executor_base_env_workdir_and_stage_arg_edge_cases() {
    // 1. Bare stage `ARG X` preserves earlier stage default over global `ARG X`.
    let df = Dockerfile::parse("ARG X=global\nFROM scratch\nARG X=stage\nARG X\nENV OUT=$X\n")
        .expect("parse stage ARG shadowing Dockerfile");
    let plan = BuildPlan::compile(&df, &BuildOptions::default()).expect("compile stage ARG test");
    assert_eq!(
        plan.stages[0].steps[2].kind,
        BuildStepKind::Env(vec![("OUT".into(), "stage".into())])
    );

    // 2. Executor rejects base image already over MAX_STAGE_ENV_BYTES with 0 ENV steps,
    // allows overwriting an existing base key at exact cap, and rejects base + relative WORKDIR
    // exceeding MAX_STAGE_WORKDIR_BYTES.
    let tmp = TempDir::new("exec-edge");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let ctx_dir = TempDir::new("exec-edge-ctx");

    let over_base = ingest_single_binary(
        &store,
        "/bin/app",
        b"x",
        ImageConfig {
            env: vec![format!("BIG={}", "a".repeat(MAX_STAGE_ENV_BYTES))],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .unwrap();
    write_file(&ctx_dir.path().join("Dockerfile"), b"FROM base:over\n");
    let ctx_over = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let err_base_env = ImageBuildExecutor::new(&store)
        .execute_spec(
            &ImageBuildSpec::new(ctx_over.image_id)
                .with_stage_base_blob("base:over", over_base.image_id),
        )
        .unwrap_err();
    assert_build_plan_err(err_base_env, &["stage 0", "MAX_STAGE_ENV_BYTES"]);

    let exact_base = ingest_single_binary(
        &store,
        "/bin/app",
        b"x",
        ImageConfig {
            env: vec![format!("K={}", "a".repeat(MAX_STAGE_ENV_BYTES - 1))],
            working_dir: format!("/{}", "d".repeat(MAX_STAGE_WORKDIR_BYTES - 10)),
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .unwrap();
    write_file(
        &ctx_dir.path().join("Dockerfile"),
        b"FROM base:exact\nENV K=short\n",
    );
    let ctx_ow = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    ImageBuildExecutor::new(&store)
        .execute_spec(
            &ImageBuildSpec::new(ctx_ow.image_id)
                .with_stage_base_blob("base:exact", exact_base.image_id),
        )
        .expect("overwriting existing base ENV key at exact cap should succeed");

    write_file(
        &ctx_dir.path().join("Dockerfile"),
        b"FROM base:exact\nWORKDIR sub/toolongpath\n",
    );
    let ctx_wd = ingest_build_context(&store, ctx_dir.path(), &IngestOptions::default()).unwrap();
    let err_wd = ImageBuildExecutor::new(&store)
        .execute_spec(
            &ImageBuildSpec::new(ctx_wd.image_id)
                .with_stage_base_blob("base:exact", exact_base.image_id),
        )
        .unwrap_err();
    assert_build_plan_err(
        err_wd,
        &["stage 0", "instruction 0", "MAX_STAGE_WORKDIR_BYTES"],
    );
}
