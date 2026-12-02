#![forbid(unsafe_code)]

//! Tests for `rvisor-image`'s overlay commit engine (`ImageOverlay` + `apply_overlay_to_image`)
//! and step-cached `JobKind::ImageBuild` execution driver
//! (`ImageBuildExecutor`, including `FamilyArenaStore` isolation, copy-out, and O(1) purge).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rvisor_blob::{
    BlobId, BlobStore, FamilyArenaStore, FamilyId, LocalDirStore, hash_data, hash_index,
};
use rvisor_image::{
    AddArchiveBudgets, BaseImageResolver, BuildIndex, BuildOptions, BuildPlan, CommandForm,
    CopySourceFs, Dockerfile, ImageBuildBase, ImageBuildExecutor, ImageBuildSpec, ImageConfig,
    ImageError, ImageInode, ImageOverlay, ImageReader, IngestOptions, InodeKind,
    OverlayExtentPatch, OverlayMetadataPatch, OverlayNodeMeta, OverlayPatchData, ResolvedBaseImage,
    RunStepContext, RunStepOutput, STEP_CACHE_KEY_DOMAIN, StepCacheKey, StepParent, StepRunner,
    TargetPlatform, apply_overlay_to_image, compute_step_cache_key, ingest_build_context,
    ingest_dir, ingest_single_binary,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-ovexec-{label}-{}-{n}",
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

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = u64::from(seed).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

#[test]
fn overlay_extent_splice_4k_in_multi_mib_file_reuses_untouched_extents() {
    let tmp = TempDir::new("splice-4k");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(src_dir.join("etc")).expect("mkdir");

    // 10 MiB multi-extent file split at 2 MiB blob_cap -> 5 distinct 2 MiB base data blobs.
    let file_len = 10 * 1024 * 1024usize;
    let orig_bytes = deterministic_bytes(file_len, 0x11);
    fs::write(src_dir.join("big.bin"), &orig_bytes).expect("write big.bin");
    fs::write(src_dir.join("etc/keep.txt"), b"untouched-config").expect("write keep.txt");

    let opts = IngestOptions::default().with_blob_cap(2 * 1024 * 1024);
    let base_res = ingest_dir(&store, &src_dir, ImageConfig::default(), &opts).expect("ingest");
    let base_reader = ImageReader::load(&store, &base_res.image_id).expect("load base");

    let big_ino_base = base_reader.resolve_path("/big.bin").unwrap().unwrap();
    let base_big_exts = base_reader.file_extents(big_ino_base).unwrap();
    assert_eq!(base_big_exts.len(), 5, "10 MiB / 2 MiB cap = 5 extents");
    let base_blob_ids: Vec<BlobId> = base_big_exts.iter().map(|e| e.blob_id).collect();

    // Patch ONLY 4 KiB inside extent #2 (at non-aligned offset 5 MiB + 1234).
    let patch_off = 5 * 1024 * 1024u64 + 1234;
    let patch_bytes = deterministic_bytes(4096, 0xAB);

    let mut overlay = ImageOverlay::new();
    overlay
        .patch_file_extents(
            "/big.bin",
            file_len as u64,
            vec![OverlayExtentPatch::bytes(patch_off, patch_bytes.clone())],
        )
        .unwrap();

    let committed = apply_overlay_to_image(&store, Some(&base_reader), &overlay, &opts)
        .expect("apply extent splice");

    // CRITICAL INVARIANT: ONLY the patched 4 KiB extent was written!
    assert_eq!(committed.data_blobs_written, 1);
    assert_eq!(committed.data_bytes_written, 4096);
    // Reused base extents: extents 0, 1, left-of-2, right-of-2, 3, 4 (6) + keep.txt (1) = 7.
    assert_eq!(committed.reused_base_extents, 7);

    let big_ino_new = committed.reader.resolve_path("/big.bin").unwrap().unwrap();
    let new_exts = committed.reader.file_extents(big_ino_new).unwrap();
    assert_eq!(
        new_exts.len(),
        7,
        "ext0, ext1, left2, patch, right2, ext3, ext4"
    );
    assert_eq!(new_exts[0].blob_id, base_blob_ids[0]);
    assert_eq!(new_exts[1].blob_id, base_blob_ids[1]);
    assert_eq!(new_exts[2].blob_id, base_blob_ids[2]); // left split of extent #2
    assert_ne!(new_exts[3].blob_id, base_blob_ids[2]); // newly written 4 KiB blob
    assert_eq!(new_exts[3].file_offset, patch_off);
    assert_eq!(new_exts[3].len, 4096);
    assert_eq!(new_exts[4].blob_id, base_blob_ids[2]); // right split of extent #2
    assert_eq!(new_exts[5].blob_id, base_blob_ids[3]);
    assert_eq!(new_exts[6].blob_id, base_blob_ids[4]);

    // Verify byte-for-byte fidelity across the entire 10 MiB file and after reloading from store!
    let mut expected = orig_bytes.clone();
    expected[patch_off as usize..patch_off as usize + 4096].copy_from_slice(&patch_bytes);

    let reloaded = ImageReader::load(&store, &committed.image_id).expect("reload");
    let actual = reloaded.read_file(&store, big_ino_new).expect("read big");
    assert_eq!(actual, expected);

    // Cross-boundary range read covering left2 + patch + right2.
    let cross = reloaded
        .read_file_range(&store, big_ino_new, patch_off - 500, 5096)
        .unwrap();
    assert_eq!(
        cross,
        &expected[(patch_off as usize - 500)..(patch_off as usize + 4596)]
    );

    // Chained second overlay commit: cross-extent patch, zero hole punch, external extent patch,
    // and truncation!
    let (ext_blob_id, _) = store.put_data(b"EXTERNAL_ZERO_COPY").unwrap();
    let cross_off = 2 * 1024 * 1024u64 - 1024; // spans extent #0 -> extent #1
    let cross_bytes = vec![0x5Au8; 2048];
    let hole_off = 100_000u64;
    let hole_len = 8192u64;
    let ext_off = 16u64;
    let trunc_size = 7 * 1024 * 1024u64;

    let mut ov2 = ImageOverlay::new();
    ov2.patch_file_extents(
        "/big.bin",
        trunc_size,
        vec![
            OverlayExtentPatch::bytes(cross_off, cross_bytes.clone()),
            OverlayExtentPatch::zero(hole_off, hole_len),
            OverlayExtentPatch {
                file_offset: ext_off,
                data: OverlayPatchData::Extent {
                    blob_id: ext_blob_id,
                    blob_offset: 0,
                    len: 18,
                },
            },
        ],
    )
    .unwrap();

    let c2 = apply_overlay_to_image(&store, Some(&reloaded), &ov2, &opts).expect("second splice");
    assert_eq!(c2.data_blobs_written, 1);
    assert_eq!(c2.data_bytes_written, 2048);

    // Extent #4 (8..10 MiB) was truncated away -> its base BlobId MUST be absent from refs!
    assert!(
        !c2.reader.refs().contains(&base_blob_ids[4]),
        "truncated extent blob must be dropped from IndexEnvelope::refs for GC"
    );

    let mut expected2 = expected[..trunc_size as usize].to_vec();
    expected2[cross_off as usize..cross_off as usize + 2048].copy_from_slice(&cross_bytes);
    expected2[hole_off as usize..hole_off as usize + hole_len as usize].fill(0);
    expected2[ext_off as usize..ext_off as usize + 18].copy_from_slice(b"EXTERNAL_ZERO_COPY");

    let big_ino_2 = c2.reader.resolve_path("/big.bin").unwrap().unwrap();
    assert_eq!(c2.reader.read_file(&store, big_ino_2).unwrap(), expected2);
}

#[test]
fn overlay_metadata_only_chmod_chown_writes_zero_data_bytes() {
    let tmp = TempDir::new("meta-only");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(src_dir.join("etc")).expect("mkdir");
    let payload = deterministic_bytes(3 * 1024 * 1024, 0x33);
    fs::write(src_dir.join("etc/secret.bin"), &payload).expect("write");

    let opts = IngestOptions::default().with_blob_cap(1024 * 1024);
    let base_res = ingest_dir(&store, &src_dir, ImageConfig::default(), &opts).expect("ingest");
    let base_reader = ImageReader::load(&store, &base_res.image_id).expect("load");
    let base_ino = base_reader
        .resolve_path("/etc/secret.bin")
        .unwrap()
        .unwrap();
    let base_exts = base_reader.file_extents(base_ino).unwrap();

    let mut overlay = ImageOverlay::new();
    overlay
        .chmod("/etc/secret.bin", 0o600)
        .unwrap()
        .chown("/etc/secret.bin", 1000, 2000)
        .unwrap()
        .patch_metadata(
            "/etc/secret.bin",
            OverlayMetadataPatch {
                mtime_sec: Some(1_725_000_000),
                mtime_nsec: Some(42),
                ..OverlayMetadataPatch::default()
            },
        )
        .unwrap();

    let committed =
        apply_overlay_to_image(&store, Some(&base_reader), &overlay, &opts).expect("commit");
    assert_eq!(committed.data_blobs_written, 0);
    assert_eq!(committed.data_bytes_written, 0);
    assert_eq!(committed.reused_base_extents, base_exts.len());

    let new_ino = committed
        .reader
        .resolve_path("/etc/secret.bin")
        .unwrap()
        .unwrap();
    let inode = committed.reader.getattr(new_ino).unwrap();
    assert_eq!(inode.mode, 0o600);
    assert_eq!(inode.uid, 1000);
    assert_eq!(inode.gid, 2000);
    assert_eq!(inode.mtime_sec, 1_725_000_000);
    assert_eq!(inode.mtime_nsec, 42);
    assert_eq!(committed.reader.file_extents(new_ino).unwrap(), base_exts);
    assert_eq!(
        committed.reader.read_file(&store, new_ino).unwrap(),
        payload
    );
}

#[test]
fn overlay_whiteouts_recreation_subtree_removal_symlinks_specials_hardlinks_and_scratch() {
    let tmp = TempDir::new("whiteouts-scratch");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let opts = IngestOptions::default();

    // 1. Empty `FROM scratch` commit.
    let empty =
        apply_overlay_to_image(&store, None, &ImageOverlay::new(), &opts).expect("empty scratch");
    assert_eq!(empty.reader.inode_count(), 1);
    assert_eq!(empty.data_blobs_written, 0);
    assert_eq!(empty.data_bytes_written, 0);
    assert_eq!(empty.reused_base_extents, 0);

    // 2. Populate rich base image from scratch: files, subdirs, symlinks, devices, FIFO, hardlinks.
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/etc/motd", b"old-motd")
        .unwrap()
        .write_file("/var/cache/a.dat", b"dead-cache-a")
        .unwrap()
        .write_file("/var/cache/sub/b.dat", b"dead-cache-b")
        .unwrap()
        .write_file("/opt/app/old.txt", b"old-opt")
        .unwrap()
        .write_file("/bin/tool", b"tool-binary")
        .unwrap()
        .link("/bin/tool-hard", "/bin/tool")
        .unwrap()
        .symlink("/bin/tool-sym", "tool")
        .unwrap()
        .mknod_char(
            "/dev/null",
            OverlayNodeMeta {
                mode: 0o666,
                ..OverlayNodeMeta::default_file()
            },
            1,
            3,
        )
        .unwrap()
        .mknod_block(
            "/dev/loop0",
            OverlayNodeMeta {
                mode: 0o660,
                ..OverlayNodeMeta::default_file()
            },
            7,
            0,
        )
        .unwrap()
        .mknod_fifo("/run/pipe", OverlayNodeMeta::default_file())
        .unwrap()
        .set_config(ImageConfig {
            entrypoint: vec!["/bin/tool".into()],
            ..ImageConfig::default()
        });

    let base = apply_overlay_to_image(&store, None, &base_ov, &opts).expect("commit base");
    let tool_ino = base.reader.resolve_path("/bin/tool").unwrap().unwrap();
    let hard_ino = base.reader.resolve_path("/bin/tool-hard").unwrap().unwrap();
    assert_eq!(tool_ino, hard_ino, "hardlink must share ImageInodeId");
    assert_eq!(base.reader.getattr(tool_ino).unwrap().nlink, 2);
    assert_eq!(
        base.reader
            .resolve_path_follow("/bin/tool-sym", true)
            .unwrap(),
        Some(tool_ino)
    );
    let dev_null = base.reader.resolve_path("/dev/null").unwrap().unwrap();
    assert_eq!(
        base.reader.getattr(dev_null).unwrap().kind,
        InodeKind::CharDevice
    );
    assert_eq!(base.reader.getattr(dev_null).unwrap().rdev_major, 1);
    assert_eq!(base.reader.getattr(dev_null).unwrap().rdev_minor, 3);
    let dev_loop = base.reader.resolve_path("/dev/loop0").unwrap().unwrap();
    assert_eq!(
        base.reader.getattr(dev_loop).unwrap().kind,
        InodeKind::BlockDevice
    );
    let run_pipe = base.reader.resolve_path("/run/pipe").unwrap().unwrap();
    assert_eq!(base.reader.getattr(run_pipe).unwrap().kind, InodeKind::Fifo);

    // 3. Apply whiteouts + re-creations:
    //    - Delete `/var/cache` entire subtree
    //    - Delete `/etc/motd`, then re-create `/etc/motd` (the whiteout stays underneath)
    //    - Delete `/opt/app`, then re-create `/opt/app/new.txt` (old sibling `old.txt` MUST be gone!)
    //    - Delete `/bin/tool-hard` (tool's nlink drops 2 -> 1!)
    //    - Replace `/bin/tool-sym` symlink target
    let mut ov = ImageOverlay::new();
    ov.whiteout("/var/cache")
        .unwrap()
        .whiteout("/etc/motd")
        .unwrap();
    assert!(ov.is_whiteout("/etc/motd"));
    ov.write_file("/etc/motd", b"reborn-motd").unwrap();
    assert!(
        ov.is_whiteout("/etc/motd"),
        "re-creation keeps the lower entry deleted"
    );

    ov.whiteout("/opt/app").unwrap();
    assert!(ov.is_whiteout("/opt/app"));
    ov.write_file("/opt/app/new.txt", b"fresh-opt").unwrap();
    assert!(ov.is_whiteout("/opt/app"));

    ov.whiteout("/bin/tool-hard")
        .unwrap()
        .symlink("/bin/tool-sym", "/etc/motd")
        .unwrap();

    let next = apply_overlay_to_image(&store, Some(&base.reader), &ov, &opts).expect("commit next");
    assert_eq!(next.reader.resolve_path("/var/cache").unwrap(), None);
    assert_eq!(next.reader.resolve_path("/var/cache/a.dat").unwrap(), None);
    assert_eq!(
        next.reader.resolve_path("/var/cache/sub/b.dat").unwrap(),
        None
    );

    let motd_ino = next.reader.resolve_path("/etc/motd").unwrap().unwrap();
    assert_eq!(
        next.reader.read_file(&store, motd_ino).unwrap(),
        b"reborn-motd"
    );
    assert_eq!(
        next.reader.resolve_path("/opt/app/old.txt").unwrap(),
        None,
        "base sibling inside whiteout-then-recreated dir must be gone"
    );
    let new_opt = next
        .reader
        .resolve_path("/opt/app/new.txt")
        .unwrap()
        .unwrap();
    assert_eq!(
        next.reader.read_file(&store, new_opt).unwrap(),
        b"fresh-opt"
    );

    assert_eq!(next.reader.resolve_path("/bin/tool-hard").unwrap(), None);
    let tool_after = next.reader.resolve_path("/bin/tool").unwrap().unwrap();
    assert_eq!(next.reader.getattr(tool_after).unwrap().nlink, 1);
    assert_eq!(
        next.reader
            .resolve_path_follow("/bin/tool-sym", true)
            .unwrap(),
        Some(motd_ino)
    );
    // Inherited ImageConfig preserved when overlay.config is None.
    assert_eq!(next.reader.config().entrypoint, vec!["/bin/tool"]);

    // Whiteout + re-creation from already-stored extents.
    let (direct_blob, _) = store.put_data(b"DIRECT_EXTENT_DATA").unwrap();
    let mut direct_ov = ImageOverlay::new();
    direct_ov
        .whiteout("/opt/app")
        .unwrap()
        .put_file_extents(
            "/opt/app/direct.bin",
            OverlayNodeMeta::default_file(),
            18,
            vec![rvisor_image::ResolvedExtent {
                file_offset: 0,
                blob_id: direct_blob,
                blob_offset: 0,
                len: 18,
            }],
        )
        .unwrap();
    let direct_res =
        apply_overlay_to_image(&store, Some(&base.reader), &direct_ov, &opts).expect("direct ov");
    assert_eq!(direct_res.data_blobs_written, 0);
    assert_eq!(direct_res.data_bytes_written, 0);
    assert_eq!(
        direct_res.reader.resolve_path("/opt/app/old.txt").unwrap(),
        None
    );
    let direct_ino = direct_res
        .reader
        .resolve_path("/opt/app/direct.bin")
        .unwrap()
        .unwrap();
    assert_eq!(
        direct_res.reader.read_file(&store, direct_ino).unwrap(),
        b"DIRECT_EXTENT_DATA"
    );

    // 4. Negative validation tests.
    let mut bad = ImageOverlay::new();
    assert!(bad.whiteout("/").is_err());
    assert!(bad.write_file("", b"x").is_err());
    assert!(bad.write_file("../escape", b"x").is_err());

    let mut bad_patch = ImageOverlay::new();
    bad_patch
        .patch_file_extents("/bin/tool", 4, vec![OverlayExtentPatch::bytes(2, b"1234")])
        .unwrap();
    assert!(apply_overlay_to_image(&store, Some(&next.reader), &bad_patch, &opts).is_err());

    let missing_blob = rvisor_blob::hash_data(b"does-not-exist-in-store");
    let mut bad_ext = ImageOverlay::new();
    bad_ext
        .put_file_extents(
            "/ghost",
            OverlayNodeMeta::default_file(),
            4,
            vec![rvisor_image::ResolvedExtent {
                file_offset: 0,
                blob_id: missing_blob,
                blob_offset: 0,
                len: 4,
            }],
        )
        .unwrap();
    assert!(matches!(
        apply_overlay_to_image(&store, None, &bad_ext, &opts),
        Err(ImageError::Blob(rvisor_blob::BlobError::NotFound(_)))
    ));
}

/// Deterministic mock `StepRunner` recording invocations and simulating realistic `RUN` commands.
struct MockBuildRunner {
    invocations: AtomicUsize,
}

impl MockBuildRunner {
    fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }
}

impl StepRunner for MockBuildRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);

        let cmd_text = match ctx.command {
            CommandForm::Shell(s) => s.clone(),
            CommandForm::Exec(v) => v.join(" "),
        };

        let mut ov = ImageOverlay::new();
        if cmd_text.contains("build-app") {
            // Verify RUN context saw WORKDIR, ENV, USER, and copied context files!
            assert_eq!(ctx.workdir, "/src");
            assert_eq!(
                ctx.env.get("BUILD_MODE").map(String::as_str),
                Some("release")
            );

            let main_ino = ctx
                .base_reader
                .resolve_path("/src/main.rs")?
                .expect("/src/main.rs must exist before RUN");
            let main_bytes = ctx.base_reader.read_file(ctx.store, main_ino)?;

            let mut compiled = b"ELF-BINARY:".to_vec();
            compiled.extend_from_slice(&main_bytes);
            ov.write_file_with_meta(
                "/out/app",
                OverlayNodeMeta {
                    mode: 0o755,
                    ..OverlayNodeMeta::default_file()
                },
                compiled,
            )?;
            // Also produce a dead build artifact that should stay behind in builder stage.
            ov.write_file("/src/build.o", vec![0xCCu8; 32 * 1024])?;
        } else if cmd_text.contains("heavy-build") {
            let src_ino = ctx
                .base_reader
                .resolve_path("/src/input.txt")?
                .expect("/src/input.txt must exist");
            let input = ctx.base_reader.read_file(ctx.store, src_ino)?;
            // Write a 4 MiB dead temporary object file AND a 64 KiB output binary!
            ov.write_file(
                "/tmp/dead_intermediate.o",
                deterministic_bytes(4 * 1024 * 1024, 0x77),
            )?;
            let mut bin = deterministic_bytes(64 * 1024, 0x88);
            bin[..input.len().min(64)].copy_from_slice(&input[..input.len().min(64)]);
            ov.write_file_with_meta(
                "/out/app",
                OverlayNodeMeta {
                    mode: 0o755,
                    ..OverlayNodeMeta::default_file()
                },
                bin,
            )?;
        } else {
            ov.write_file("/ran.txt", cmd_text.as_bytes())?;
        }

        Ok(RunStepOutput::Overlay(ov))
    }
}

#[test]
fn executor_multistage_build_caching_invalidation_and_copy_features() {
    let tmp = TempDir::new("exec-multistage");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let opts = IngestOptions::default();

    // Pre-ingest a base image and an external helper image.
    let base_img = ingest_single_binary(
        &store,
        "/bin/sh",
        b"sh-bin",
        ImageConfig {
            env: vec!["PATH=/bin:/usr/bin".into()],
            ..ImageConfig::default()
        },
        &opts,
    )
    .expect("base img");

    let tools_img = ingest_single_binary(
        &store,
        "/usr/bin/helper",
        b"external-helper-payload",
        ImageConfig::default(),
        &opts,
    )
    .expect("tools img");

    // Prepare build context directory.
    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("src")).unwrap();
    fs::create_dir_all(ctx_dir.join("meta")).unwrap();
    fs::create_dir_all(ctx_dir.join("scripts")).unwrap();

    let dockerfile = r#"
FROM base:1 AS builder
ENV BUILD_MODE=release
WORKDIR /src
COPY --exclude=src/*.tmp src/ .
COPY --parents meta/info.txt /copied/
COPY --chmod=0755 --chown=1000:2000 scripts/*.sh /opt/bin/
COPY <<EOF /src/gen.txt
generated-inline
EOF
RUN build-app

FROM scratch
COPY --from=builder /out/app /bin/app
COPY --from=tools:1 /usr/bin/helper /bin/helper
ADD local.cfg /etc/app.cfg
ENV APP_ENV=prod
USER 1000:1000
WORKDIR /data
ENTRYPOINT ["/bin/app"]
CMD ["--serve"]
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).unwrap();
    fs::write(ctx_dir.join("src/main.rs"), b"fn main() { v1 }").unwrap();
    fs::write(ctx_dir.join("src/scratch.tmp"), b"should-be-excluded").unwrap();
    fs::write(ctx_dir.join("meta/info.txt"), b"meta-info").unwrap();
    fs::write(
        ctx_dir.join("scripts/start.sh"),
        b"#!/bin/sh\nexec /bin/app\n",
    )
    .unwrap();
    fs::write(ctx_dir.join("local.cfg"), b"port=8080\n").unwrap();

    let ctx1 = ingest_build_context(&store, &ctx_dir, &opts).expect("ingest ctx1");
    let spec1 = ImageBuildSpec::new(ctx1.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_stage_base_blob("tools:1", tools_img.image_id);
    let (spec1_id, _) = spec1.store(&store).expect("store spec1");

    // 1. Cold build.
    let runner1 = MockBuildRunner::new();
    let res1 = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner1)
        .execute(&spec1_id)
        .expect("cold build");

    assert_eq!(runner1.count(), 1, "RUN must execute once on cold build");
    assert_eq!(res1.cache_hits, 0);
    assert_eq!(res1.cache_misses, 15);
    assert_eq!(res1.step_snapshots_written, 15);
    assert_eq!(res1.step_records.len(), 15);
    assert_eq!(res1.copied_out_blobs, 0);
    assert_eq!(res1.copied_out_bytes, 0);

    // Verify COPY / ADD / metadata steps wrote 0 data bytes (except heredoc which stores inline text).
    // Step 2 (COPY src/), Step 3 (COPY --parents), Step 4 (COPY --chmod/--chown),
    // Step 7 (COPY --from=builder), Step 8 (COPY --from=tools:1), Step 9 (ADD local.cfg):
    for idx in [0usize, 1, 2, 3, 4, 7, 8, 9, 10, 11, 12, 13, 14] {
        assert_eq!(
            res1.step_records[idx].data_bytes_written, 0,
            "step record {idx} should reuse extents or update metadata with 0 data bytes written"
        );
    }

    // Verify builder stage outputs (excluding *.tmp, honoring --parents, --chmod, --chown, heredoc).
    let builder_final_id = res1.step_records[6].image_id;
    let builder_reader = ImageReader::load(&store, &builder_final_id).unwrap();
    assert!(
        builder_reader
            .resolve_path("/src/scratch.tmp")
            .unwrap()
            .is_none()
    );
    let info_ino = builder_reader
        .resolve_path("/copied/meta/info.txt")
        .unwrap()
        .expect("--parents must preserve relative path");
    assert_eq!(
        builder_reader.read_file(&store, info_ino).unwrap(),
        b"meta-info"
    );
    let script_ino = builder_reader
        .resolve_path("/opt/bin/start.sh")
        .unwrap()
        .expect("glob COPY scripts/*.sh");
    let script_meta = builder_reader.getattr(script_ino).unwrap();
    assert_eq!(script_meta.mode, 0o755);
    assert_eq!(script_meta.uid, 1000);
    assert_eq!(script_meta.gid, 2000);
    let gen_ino = builder_reader
        .resolve_path("/src/gen.txt")
        .unwrap()
        .unwrap();
    assert_eq!(
        builder_reader.read_file(&store, gen_ino).unwrap(),
        b"generated-inline\n"
    );

    // Verify final stage image contents, zero-copy extent sharing, and ImageConfig!
    let final_reader = ImageReader::load(&store, &res1.final_image_id).unwrap();
    let app_ino = final_reader.resolve_path("/bin/app").unwrap().unwrap();
    assert_eq!(
        final_reader.read_file(&store, app_ino).unwrap(),
        b"ELF-BINARY:fn main() { v1 }"
    );
    let helper_ino = final_reader.resolve_path("/bin/helper").unwrap().unwrap();
    assert_eq!(
        final_reader.read_file(&store, helper_ino).unwrap(),
        b"external-helper-payload"
    );
    // Verify `/bin/helper` reuses the exact same data BlobId as `tools_img`!
    let tools_reader = ImageReader::load(&store, &tools_img.image_id).unwrap();
    let src_helper_ino = tools_reader
        .resolve_path("/usr/bin/helper")
        .unwrap()
        .unwrap();
    assert_eq!(
        final_reader.file_extents(helper_ino).unwrap(),
        tools_reader.file_extents(src_helper_ino).unwrap(),
        "COPY --from must share BlobId extents verbatim with zero copying"
    );
    let cfg_ino = final_reader.resolve_path("/etc/app.cfg").unwrap().unwrap();
    assert_eq!(
        final_reader.read_file(&store, cfg_ino).unwrap(),
        b"port=8080\n"
    );
    assert!(
        final_reader
            .resolve_path("/data")
            .unwrap()
            .is_some_and(|ino| final_reader.getattr(ino).unwrap().kind.is_dir()),
        "WORKDIR /data must create /data directory"
    );
    assert_eq!(final_reader.config().env, vec!["APP_ENV=prod"]);
    assert_eq!(final_reader.config().user, "1000:1000");
    assert_eq!(final_reader.config().working_dir, "/data");
    assert_eq!(final_reader.config().entrypoint, vec!["/bin/app"]);
    assert_eq!(final_reader.config().cmd, vec!["--serve"]);

    // Verify output BuildIndex (`RVBI`) persisted cleanly with all 15 step entries.
    let build_index = BuildIndex::load(&store, &res1.build_index_id).expect("load BuildIndex");
    assert_eq!(build_index.len(), 15);
    assert_eq!(build_index.context_blob_id, Some(ctx1.image_id));

    // 2. Warm rebuild AFTER adding an unrelated file to context -> 100% cache hit, 0 RUNs!
    fs::write(ctx_dir.join("UNRELATED_README.md"), b"does not bust cache").unwrap();
    let ctx2 = ingest_build_context(&store, &ctx_dir, &opts).expect("ingest ctx2");
    assert_ne!(ctx2.image_id, ctx1.image_id);

    let spec2 = ImageBuildSpec::new(ctx2.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_stage_base_blob("tools:1", tools_img.image_id)
        .with_cache_index(res1.build_index_id);
    let (spec2_id, _) = spec2.store(&store).unwrap();

    let runner2 = MockBuildRunner::new();
    let res2 = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner2)
        .execute(&spec2_id)
        .expect("warm build");
    assert_eq!(
        runner2.count(),
        0,
        "warm build must invoke StepRunner 0 times"
    );
    assert_eq!(res2.cache_hits, 15);
    assert_eq!(res2.cache_misses, 0);
    assert_eq!(res2.step_snapshots_written, 0);
    assert_eq!(res2.final_image_id, res1.final_image_id);

    // 3. `--no-cache` bypasses warm BuildIndex and re-executes all steps deterministically.
    let spec_nocache = spec1
        .clone()
        .with_cache_index(res1.build_index_id)
        .with_no_cache(true);
    let runner_nc = MockBuildRunner::new();
    let res_nc = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner_nc)
        .execute_spec(&spec_nocache)
        .expect("no-cache build");
    assert_eq!(runner_nc.count(), 1);
    assert_eq!(res_nc.cache_hits, 0);
    assert_eq!(res_nc.cache_misses, 15);
    assert_eq!(
        res_nc.final_image_id, res1.final_image_id,
        "deterministic --no-cache rebuild on same context must produce identical final_image_id"
    );

    // 4. Partial invalidation: modify ONLY `local.cfg` (Step 9 in Stage 1) ->
    //    all 7 steps in Stage 0 (including RUN!) + first 2 steps in Stage 1 HIT cache!
    fs::write(ctx_dir.join("local.cfg"), b"port=9090\n").unwrap();
    let ctx3 = ingest_build_context(&store, &ctx_dir, &opts).expect("ingest ctx3");
    let spec3 = ImageBuildSpec::new(ctx3.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_stage_base_blob("tools:1", tools_img.image_id)
        .with_cache_index(res1.build_index_id);

    let runner3 = MockBuildRunner::new();
    let res3 = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner3)
        .execute_spec(&spec3)
        .expect("partial invalidation build");
    assert_eq!(
        runner3.count(),
        0,
        "modifying downstream Stage 1 file must NOT re-run Stage 0 RUN step!"
    );
    assert_eq!(
        res3.cache_hits, 9,
        "7 builder steps + 2 stage-1 COPY steps hit"
    );
    assert_eq!(
        res3.cache_misses, 6,
        "ADD local.cfg + 5 downstream metadata steps miss"
    );
    assert_ne!(res3.final_image_id, res1.final_image_id);

    let r3 = ImageReader::load(&store, &res3.final_image_id).unwrap();
    let cfg3_ino = r3.resolve_path("/etc/app.cfg").unwrap().unwrap();
    assert_eq!(r3.read_file(&store, cfg3_ino).unwrap(), b"port=9090\n");

    // 5. Upstream invalidation: modify `src/main.rs` -> WORKDIR/ENV hit, COPY src/ + RUN + Stage 1 miss.
    fs::write(ctx_dir.join("src/main.rs"), b"fn main() { v2 }").unwrap();
    let ctx4 = ingest_build_context(&store, &ctx_dir, &opts).expect("ingest ctx4");
    let spec4 = ImageBuildSpec::new(ctx4.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_stage_base_blob("tools:1", tools_img.image_id)
        .with_cache_index(res3.build_index_id);

    let runner4 = MockBuildRunner::new();
    let res4 = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner4)
        .execute_spec(&spec4)
        .expect("upstream invalidation build");
    assert_eq!(runner4.count(), 1);
    assert_eq!(
        res4.cache_hits, 2,
        "only ENV + WORKDIR before COPY src/ hit"
    );
    assert_eq!(res4.cache_misses, 13);

    let r4 = ImageReader::load(&store, &res4.final_image_id).unwrap();
    let app4_ino = r4.resolve_path("/bin/app").unwrap().unwrap();
    assert_eq!(
        r4.read_file(&store, app4_ino).unwrap(),
        b"ELF-BINARY:fn main() { v2 }"
    );
}

#[test]
fn executor_family_arena_isolation_copy_out_and_o1_purge() {
    let tmp = TempDir::new("family-copyout");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena");
    let shared: Arc<LocalDirStore> = arena.shared_store();
    let family_id = FamilyId(0xB01D_0001);
    let step_overlay = arena.overlay_store(family_id).expect("overlay store");

    let opts = IngestOptions::default().with_blob_cap(2 * 1024 * 1024);

    let base_img = ingest_single_binary(
        shared.as_ref(),
        "/bin/sh",
        b"sh",
        ImageConfig::default(),
        &opts,
    )
    .expect("base img");

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("src")).unwrap();
    let dockerfile = r#"
FROM base:1 AS builder
WORKDIR /src
COPY src/input.txt /src/input.txt
RUN heavy-build

FROM scratch
COPY --from=builder /out/app /bin/app
ENTRYPOINT ["/bin/app"]
"#;
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).unwrap();
    fs::write(ctx_dir.join("src/input.txt"), b"seed-input-v1").unwrap();

    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:1", base_img.image_id);
    let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

    let shared_blobs_before: HashSet<BlobId> = shared
        .list(None)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();

    let runner = MockBuildRunner::new();
    let result = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay.as_ref())
        .with_step_runner(&runner)
        .with_ingest_options(opts.clone())
        .execute(&spec_id)
        .expect("isolated family build");

    assert_eq!(runner.count(), 1);
    assert_eq!(result.step_snapshots_written, 5);

    // 1. Verify intermediate blobs (including 4 MiB dead artifact) landed in family arena!
    let (fam_blobs, fam_bytes) = arena.family_usage(family_id).expect("family usage");
    assert!(
        fam_blobs >= 6,
        "expected step indexes + dead 4 MiB blobs + 64 KiB binary"
    );
    assert!(
        fam_bytes > 4 * 1024 * 1024,
        "family arena should hold the 4 MiB dead intermediate artifact (got {fam_bytes})"
    );

    // 2. Verify copy-out moved ONLY the final image's 64 KiB binary blob + final ImageIndex blob
    //    (NOT the 4 MiB dead intermediate artifact and NOT intermediate builder ImageIndexes!).
    assert_eq!(
        result.copied_out_blobs, 2,
        "only final /bin/app data blob + final ImageIndex should be copied out"
    );
    assert!(
        result.copied_out_bytes >= 64 * 1024 && result.copied_out_bytes < 128 * 1024,
        "copied_out_bytes ({}) must exclude the 4 MiB dead builder artifact",
        result.copied_out_bytes
    );

    // Confirm shared store gained ONLY: final binary data blob + final ImageIndex + BuildIndex.
    let shared_blobs_after: HashSet<BlobId> = shared
        .list(None)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let new_in_shared: Vec<BlobId> = shared_blobs_after
        .difference(&shared_blobs_before)
        .copied()
        .collect();
    assert_eq!(
        new_in_shared.len(),
        3,
        "shared store should gain only final data blob + final ImageIndex + BuildIndex"
    );

    // 3. Drop the entire build family in O(1) with ZERO mark traversal!
    let purge = arena
        .delete_family_prefix(family_id)
        .expect("O(1) family purge");
    assert_eq!(purge.metadata_bytes_read, 0);
    assert!(purge.bytes_removed > 4 * 1024 * 1024);
    assert_eq!(arena.family_usage(family_id).unwrap(), (0, 0));

    // 4. Final image MUST read 100% cleanly from `shared` ALONE after family deletion!
    let final_reader = ImageReader::load(shared.as_ref(), &result.final_image_id)
        .expect("final image must be self-contained in shared store");
    let app_ino = final_reader.resolve_path("/bin/app").unwrap().unwrap();
    let app_bytes = final_reader.read_file(shared.as_ref(), app_ino).unwrap();
    assert_eq!(app_bytes.len(), 64 * 1024);
    assert_eq!(&app_bytes[..13], b"seed-input-v1");
    assert_eq!(final_reader.config().entrypoint, vec!["/bin/app"]);

    // 5. Subsequent build referencing the old BuildIndex after family purge gracefully misses
    //    purged intermediate step entries and succeeds cleanly!
    let spec_after_purge = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_cache_index(result.build_index_id);
    let runner_after = MockBuildRunner::new();
    let res_after = ImageBuildExecutor::new(shared.as_ref())
        .with_step_runner(&runner_after)
        .with_ingest_options(opts)
        .execute_spec(&spec_after_purge)
        .expect("rebuild after family purge must recover cleanly");
    assert_eq!(runner_after.count(), 1);
    assert_eq!(res_after.final_image_id, result.final_image_id);
}

struct CommittedImageStepRunner {
    fake_manifest: BlobId,
}

impl StepRunner for CommittedImageStepRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let mut ov = ImageOverlay::new();
        ov.write_file("/from-committed.txt", b"pre-committed-step")?;
        let res = apply_overlay_to_image(
            ctx.store,
            Some(ctx.base_reader),
            &ov,
            &IngestOptions::default(),
        )?;
        Ok(RunStepOutput::CommittedImage {
            image_id: res.image_id,
            snapshot_manifest: Some(self.fake_manifest),
        })
    }
}

struct StaticResolver(BlobId);

impl BaseImageResolver for StaticResolver {
    fn resolve_base_image(
        &self,
        _image_ref: &str,
        _platform: &TargetPlatform,
        _store: &dyn BlobStore,
    ) -> Result<ResolvedBaseImage, ImageError> {
        Ok(ResolvedBaseImage {
            image_id: self.0,
            manifest_digest: Some(
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
        })
    }
}

#[test]
fn executor_committed_image_runner_custom_resolver_and_default_guards() {
    let tmp = TempDir::new("committed-runner");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let opts = IngestOptions::default();

    let base_img =
        ingest_single_binary(&store, "/bin/sh", b"base-sh", ImageConfig::default(), &opts).unwrap();

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(&ctx_dir).unwrap();
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM alpine:3.20\nRUN echo committed\n",
    )
    .unwrap();
    let ctx = ingest_build_context(&store, &ctx_dir, &opts).unwrap();

    // 1. Default runner rejects uncached RUN cleanly.
    let spec_base_override = ImageBuildSpec::new(ctx.image_id)
        .with_base_image(ImageBuildBase::ImageBlob(base_img.image_id));
    assert!(matches!(
        ImageBuildExecutor::new(&store).execute_spec(&spec_base_override),
        Err(ImageError::BuildPlan(_))
    ));

    // 2. Canonical OCI ref matching in DefaultBaseImageResolver (`docker.io/library/alpine:3.20`
    //    matches `FROM alpine:3.20`) + `RunStepOutput::CommittedImage` preserving `snapshot_manifest`.
    let spec_canon = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("docker.io/library/alpine:3.20", base_img.image_id);
    let fake_manifest = hash_index(b"fake-snapshot-manifest");
    let runner = CommittedImageStepRunner { fake_manifest };

    let res = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner)
        .execute_spec(&spec_canon)
        .expect("committed image runner");
    assert_eq!(res.step_records.len(), 1);
    assert_eq!(res.step_records[0].snapshot_manifest, Some(fake_manifest));

    let reader = ImageReader::load(&store, &res.final_image_id).unwrap();
    let ino = reader.resolve_path("/from-committed.txt").unwrap().unwrap();
    assert_eq!(
        reader.read_file(&store, ino).unwrap(),
        b"pre-committed-step"
    );

    // 3. Custom BaseImageResolver with manifest_digest produces a distinct StepCacheKey from
    //    manifest-digest-less base resolution.
    let resolver = StaticResolver(base_img.image_id);
    let spec_custom = ImageBuildSpec::new(ctx.image_id);
    let res_custom = ImageBuildExecutor::new(&store)
        .with_base_resolver(&resolver)
        .with_step_runner(&runner)
        .execute_spec(&spec_custom)
        .expect("custom resolver");
    assert_ne!(
        res_custom.step_records[0].cache_key, res.step_records[0].cache_key,
        "manifest_digest from BaseImageResolver must bind into StepCacheKey"
    );
    assert_eq!(res_custom.final_image_id, res.final_image_id);
}

#[test]
fn overlay_100mib_file_4k_patch_and_executor_stage_inheritance_chown_passwd_scratch_run() {
    // 1. Exact 100 MiB multi-extent file in MemoryStore: patching 4 KiB writes ONLY 4096 bytes!
    let mem = rvisor_blob::MemoryStore::new();
    let opts = IngestOptions::default(); // 8 MiB blob_cap
    let chunk_8m = deterministic_bytes(8 * 1024 * 1024, 0x42);
    let chunk_4m = deterministic_bytes(4 * 1024 * 1024, 0x43);
    let (blob_8m, _) = mem.put_data(&chunk_8m).unwrap();
    let (blob_4m, _) = mem.put_data(&chunk_4m).unwrap();

    let mut exts = Vec::with_capacity(13);
    for i in 0..12u64 {
        exts.push(rvisor_image::ResolvedExtent {
            file_offset: i * 8 * 1024 * 1024,
            blob_id: blob_8m,
            blob_offset: 0,
            len: 8 * 1024 * 1024,
        });
    }
    exts.push(rvisor_image::ResolvedExtent {
        file_offset: 12 * 8 * 1024 * 1024,
        blob_id: blob_4m,
        blob_offset: 0,
        len: 4 * 1024 * 1024,
    });
    let size_100m = 100 * 1024 * 1024u64;

    let mut base_ov = ImageOverlay::new();
    base_ov
        .put_file_extents(
            "/disk.img",
            OverlayNodeMeta::default_file(),
            size_100m,
            exts,
        )
        .unwrap();
    let base = apply_overlay_to_image(&mem, None, &base_ov, &opts).unwrap();
    assert_eq!(base.data_blobs_written, 0);

    let patch_off = 50 * 1024 * 1024u64;
    let patch_4k = deterministic_bytes(4096, 0xFE);
    let mut patch_ov = ImageOverlay::new();
    patch_ov
        .patch_file_extents(
            "/disk.img",
            size_100m,
            vec![OverlayExtentPatch::bytes(patch_off, patch_4k.clone())],
        )
        .unwrap();
    let patched = apply_overlay_to_image(&mem, Some(&base.reader), &patch_ov, &opts).unwrap();
    assert_eq!(patched.data_blobs_written, 1);
    assert_eq!(patched.data_bytes_written, 4096);
    assert_eq!(
        patched.reused_base_extents, 14,
        "12 untouched extents + 2 split halves of extent #6 = 14 reused base extents"
    );

    let disk_ino = patched.reader.resolve_path("/disk.img").unwrap().unwrap();
    assert_eq!(
        patched
            .reader
            .read_file_range(&mem, disk_ino, patch_off, 4096)
            .unwrap(),
        patch_4k
    );
    assert_eq!(
        patched
            .reader
            .read_file_range(&mem, disk_ino, patch_off - 64, 64)
            .unwrap(),
        &chunk_8m[(2 * 1024 * 1024 - 64)..(2 * 1024 * 1024)]
    );
    assert_eq!(
        patched
            .reader
            .read_file_range(&mem, disk_ino, patch_off + 4096, 64)
            .unwrap(),
        &chunk_8m[(2 * 1024 * 1024 + 4096)..(2 * 1024 * 1024 + 4096 + 64)]
    );

    // 2. Stage inheritance (`FROM stage0`), `--chown=app:staff` via `/etc/passwd` + `/etc/group`,
    //    `COPY` into existing directory without trailing `/`, and `RUN` directly on `FROM scratch`.
    let mut passwd_ov = ImageOverlay::new();
    passwd_ov
        .write_file(
            "/etc/passwd",
            b"root:x:0:0:root:/root:/bin/sh\napp:x:1001:1002::/home/app:/bin/sh\n",
        )
        .unwrap()
        .write_file("/etc/group", b"root:x:0:\nstaff:x:2002:\n")
        .unwrap()
        .mkdir("/etc/conf.d", OverlayNodeMeta::default_dir())
        .unwrap();
    let base_with_passwd = apply_overlay_to_image(&mem, None, &passwd_ov, &opts).unwrap();

    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file(
            "/Dockerfile",
            r#"
FROM scratch AS scratch_stage
RUN touch-scratch

FROM base:pw AS stage0
ENV BASE_VAR=inherited
WORKDIR /srv
COPY --chown=app:staff --chmod=+x app.conf /etc/conf.d

FROM stage0 AS final
COPY --from=scratch_stage /ran.txt /srv/ran.txt
"#,
        )
        .unwrap()
        .write_file("/app.conf", b"enabled=true\n")
        .unwrap();
    let ctx_img = apply_overlay_to_image(&mem, None, &ctx_ov, &opts).unwrap();

    let spec = ImageBuildSpec::new(ctx_img.image_id)
        .with_stage_base_blob("base:pw", base_with_passwd.image_id);
    let runner = MockBuildRunner::new();
    let res = ImageBuildExecutor::new(&mem)
        .with_step_runner(&runner)
        .execute_spec(&spec)
        .expect("stage inheritance + passwd chown + scratch run");
    assert_eq!(runner.count(), 1);

    let reader = ImageReader::load(&mem, &res.final_image_id).unwrap();
    // `COPY app.conf /etc/conf.d` (no trailing slash) placed inside existing `/etc/conf.d` dir!
    let conf_ino = reader
        .resolve_path("/etc/conf.d/app.conf")
        .unwrap()
        .expect("COPY into existing dir without trailing slash");
    let conf_meta = reader.getattr(conf_ino).unwrap();
    assert_eq!(conf_meta.uid, 1001);
    assert_eq!(conf_meta.gid, 2002);
    assert_eq!(
        conf_meta.mode & 0o111,
        0o111,
        "--chmod=+x must add execute bits"
    );
    assert_eq!(reader.read_file(&mem, conf_ino).unwrap(), b"enabled=true\n");

    // Inherited config from stage0 (`FROM stage0`) + artifact copied from `FROM scratch` RUN stage!
    assert_eq!(reader.config().working_dir, "/srv");
    assert!(
        reader
            .config()
            .env
            .contains(&"BASE_VAR=inherited".to_owned())
    );
    let ran_ino = reader.resolve_path("/srv/ran.txt").unwrap().unwrap();
    assert_eq!(reader.read_file(&mem, ran_ino).unwrap(), b"touch-scratch");
}

// ---------------------------------------------------------------------------
// Review regressions (PR #232)
// ---------------------------------------------------------------------------

use rvisor_blob::{BlobClass, MemoryStore};
use rvisor_image::ResolvedExtent;
use std::collections::BTreeMap;
use std::sync::Mutex;

fn commit(store: &MemoryStore, base: Option<&ImageReader>, ov: &ImageOverlay) -> ImageReader {
    apply_overlay_to_image(store, base, ov, &IngestOptions::default())
        .expect("commit")
        .reader
}

fn read_path(reader: &ImageReader, store: &MemoryStore, path: &str) -> Vec<u8> {
    let ino = reader.resolve_path(path).unwrap().expect(path);
    reader.read_file(store, ino).unwrap()
}

fn attr<'a>(reader: &'a ImageReader, path: &str) -> &'a ImageInode {
    let ino = reader.resolve_path(path).unwrap().expect(path);
    reader.getattr(ino).unwrap()
}

fn base_with(store: &MemoryStore, files: &[(&str, &[u8])]) -> ImageReader {
    let mut ov = ImageOverlay::new();
    for (path, bytes) in files {
        ov.write_file(path, *bytes).unwrap();
    }
    commit(store, None, &ov)
}

#[derive(Default)]
struct RecordingRunner {
    seen: Mutex<Vec<(String, BTreeMap<String, String>)>>,
}

impl StepRunner for RecordingRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        self.seen
            .lock()
            .unwrap()
            .push((ctx.workdir.to_owned(), ctx.env.clone()));
        Ok(RunStepOutput::Overlay(ImageOverlay::new()))
    }
}

fn build_spec_in(
    store: &MemoryStore,
    dockerfile: &str,
    ctx_ov: ImageOverlay,
    bases: &[(&str, BlobId)],
    base_override: Option<BlobId>,
    runner: &dyn StepRunner,
) -> Result<ImageReader, ImageError> {
    let mut ctx_ov = ctx_ov;
    ctx_ov.write_file("/Dockerfile", dockerfile)?;
    let ctx = apply_overlay_to_image(store, None, &ctx_ov, &IngestOptions::default())?;
    let mut spec = ImageBuildSpec::new(ctx.image_id);
    for (r, id) in bases {
        spec = spec.with_stage_base_blob(*r, *id);
    }
    if let Some(id) = base_override {
        spec = spec.with_base_image(ImageBuildBase::ImageBlob(id));
    }
    let res = ImageBuildExecutor::new(store)
        .with_step_runner(runner)
        .execute_spec(&spec)?;
    ImageReader::load(store, &res.final_image_id)
}

fn build_in(
    store: &MemoryStore,
    dockerfile: &str,
    files: &[(&str, &[u8])],
    bases: &[(&str, BlobId)],
) -> Result<ImageReader, ImageError> {
    let mut ctx_ov = ImageOverlay::new();
    for (path, bytes) in files {
        ctx_ov.write_file(path, *bytes)?;
    }
    build_spec_in(
        store,
        dockerfile,
        ctx_ov,
        bases,
        None,
        &RecordingRunner::default(),
    )
}

fn assert_closure_resident(store: &dyn BlobStore, root: &BlobId) {
    let mut stack = vec![*root];
    let mut seen = HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        assert!(
            store.head(&id).unwrap().is_some(),
            "ref {id:?} reachable from {root:?} is not resident"
        );
        if id.tag.class() == BlobClass::Index {
            stack.extend(store.get_index(&id).unwrap().refs);
        }
    }
}

#[test]
fn p0_build_index_refs_resident_in_shared_store_after_family_purge() {
    let tmp = TempDir::new("p0-gc");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena");
    let shared: Arc<LocalDirStore> = arena.shared_store();
    let family_id = FamilyId(0xB01D_0002);
    let step_overlay = arena.overlay_store(family_id).expect("overlay store");
    let opts = IngestOptions::default();

    let base_img = ingest_single_binary(
        shared.as_ref(),
        "/bin/sh",
        b"sh",
        ImageConfig::default(),
        &opts,
    )
    .expect("base img");
    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("src")).unwrap();
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:1 AS builder\nCOPY src/input.txt /src/input.txt\nRUN heavy-build\n\nFROM scratch\nCOPY --from=builder /out/app /bin/app\n",
    )
    .unwrap();
    fs::write(ctx_dir.join("src/input.txt"), b"seed").unwrap();
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:1", base_img.image_id);

    let runner = MockBuildRunner::new();
    let result = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay.as_ref())
        .with_step_runner(&runner)
        .execute_spec(&spec)
        .expect("isolated build");
    arena.delete_family_prefix(family_id).expect("purge");

    assert_closure_resident(shared.as_ref(), &result.build_index_id);
    let index = BuildIndex::load(shared.as_ref(), &result.build_index_id).unwrap();
    assert!(
        index
            .step_snapshots
            .values()
            .any(|id| *id == result.final_image_id),
        "the final step stays cached"
    );
}

#[test]
fn p1_whiteout_then_patch_does_not_resurrect_base_extents_or_meta() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file_with_meta(
            "/f",
            OverlayNodeMeta {
                mode: 0o600,
                uid: 7,
                ..OverlayNodeMeta::default_file()
            },
            b"ABCDEFGH".to_vec(),
        )
        .unwrap();
    let base = commit(&mem, None, &base_ov);

    let mut ov = ImageOverlay::new();
    ov.whiteout("/f")
        .unwrap()
        .patch_file_extents("/f", 8, vec![OverlayExtentPatch::bytes(0, b"ab".to_vec())])
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&next, &mem, "/f"), b"ab\0\0\0\0\0\0");
    assert_eq!(attr(&next, "/f").mode, 0o644);
    assert_eq!(attr(&next, "/f").uid, 0);
}

#[test]
fn p1_repeated_patch_file_extents_accumulates() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/f", b"0123456789")]);
    let mut ov = ImageOverlay::new();
    ov.patch_file_extents("/f", 10, vec![OverlayExtentPatch::bytes(0, b"A".to_vec())])
        .unwrap()
        .patch_file_extents("/f", 10, vec![OverlayExtentPatch::bytes(5, b"B".to_vec())])
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&next, &mem, "/f"), b"A1234B6789");
}

#[test]
fn p1_write_file_then_patch_file_extents_patches_written_bytes() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/f", b"0123456789")]);
    let mut ov = ImageOverlay::new();
    ov.write_file("/f", b"hello")
        .unwrap()
        .patch_file_extents("/f", 8, vec![OverlayExtentPatch::bytes(6, b"Z".to_vec())])
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&next, &mem, "/f"), b"hello\0Z\0");
}

#[test]
fn p1_create_after_chmod_uses_the_new_metadata() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/f", b"x")]);
    let mut ov = ImageOverlay::new();
    ov.chmod("/f", 0o700)
        .unwrap()
        .write_file_with_meta(
            "/f",
            OverlayNodeMeta {
                mode: 0o640,
                ..OverlayNodeMeta::default_file()
            },
            b"y".to_vec(),
        )
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(attr(&next, "/f").mode, 0o640);
}

#[test]
fn p1_mkdir_opaque_discards_earlier_children() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/d/old", b"old"), ("/f", b"f")]);
    let mut ov = ImageOverlay::new();
    ov.write_file("/d/x", b"x")
        .unwrap()
        .link("/d/h", "/f")
        .unwrap()
        .chmod("/d/old", 0o600)
        .unwrap()
        .mkdir_opaque("/d", OverlayNodeMeta::default_dir())
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    let d = next.resolve_path("/d").unwrap().unwrap();
    assert!(next.readdir(d).unwrap().is_empty());
}

#[test]
fn p1_external_extent_bounds_checked_against_blob_size() {
    let mem = MemoryStore::new();
    let (blob, _) = mem.put_data(&[1u8; 100]).unwrap();
    let ext = ResolvedExtent {
        file_offset: 0,
        blob_id: blob,
        blob_offset: 50,
        len: 100,
    };
    let mut ov = ImageOverlay::new();
    ov.put_file_extents("/f", OverlayNodeMeta::default_file(), 100, vec![ext])
        .unwrap();
    assert!(apply_overlay_to_image(&mem, None, &ov, &IngestOptions::default()).is_err());

    let base = base_with(&mem, &[("/g", &[0u8; 200])]);
    let mut ov = ImageOverlay::new();
    ov.patch_file_extents(
        "/g",
        200,
        vec![OverlayExtentPatch {
            file_offset: 0,
            data: OverlayPatchData::Extent {
                blob_id: blob,
                blob_offset: 90,
                len: 20,
            },
        }],
    )
    .unwrap();
    assert!(apply_overlay_to_image(&mem, Some(&base), &ov, &IngestOptions::default()).is_err());
}

struct DanglingCommittedRunner;

impl StepRunner for DanglingCommittedRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let private = MemoryStore::new();
        let mut ov = ImageOverlay::new();
        ov.write_file("/big", vec![7u8; 64 * 1024])?;
        let img = apply_overlay_to_image(&private, None, &ov, &IngestOptions::default())?;
        ctx.store.put(&img.image_id, &private.get(&img.image_id)?)?;
        Ok(RunStepOutput::CommittedImage {
            image_id: img.image_id,
            snapshot_manifest: None,
        })
    }
}

#[test]
fn p1_committed_image_refs_verified() {
    let mem = MemoryStore::new();
    let res = build_spec_in(
        &mem,
        "FROM scratch\nRUN commit\n",
        ImageOverlay::new(),
        &[],
        None,
        &DanglingCommittedRunner,
    );
    assert!(res.is_err(), "dangling data ref must be rejected");
}

#[test]
fn p2_patch_merge_clips_by_prev_new_size() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/f", b"0123456789")]);
    let mut ov = ImageOverlay::new();
    ov.patch_file_extents("/f", 10, vec![OverlayExtentPatch::bytes(8, b"XY".to_vec())])
        .unwrap()
        .patch_file_extents("/f", 4, Vec::new())
        .unwrap()
        .patch_file_extents("/f", 10, Vec::new())
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&next, &mem, "/f"), b"0123\0\0\0\0\0\0");
}

#[test]
fn p2_equivalent_path_spellings_replay_in_order() {
    let mem = MemoryStore::new();
    let mut ov = ImageOverlay::new();
    ov.write_file("/f", b"a")
        .unwrap()
        .write_file("f/", b"b")
        .unwrap();
    let r = commit(&mem, None, &ov);
    assert_eq!(read_path(&r, &mem, "/f"), b"b");
}

#[test]
fn p2_ensure_parent_dir_does_not_clobber_files_or_symlinks() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/f", b"f")
        .unwrap()
        .symlink("/s", "/nowhere")
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    for path in ["/f/x", "/s/x"] {
        let mut ov = ImageOverlay::new();
        ov.write_file(path, b"x").unwrap();
        assert!(
            apply_overlay_to_image(&mem, Some(&base), &ov, &IngestOptions::default()).is_err(),
            "{path} must not replace a non-directory parent"
        );
    }
}

#[test]
fn p2_empty_symlink_target_rejected() {
    assert!(ImageOverlay::new().symlink("/s", "").is_err());
}

#[test]
fn p2_hardlink_to_a_hardlink_shares_the_inode() {
    let mem = MemoryStore::new();
    let mut ov = ImageOverlay::new();
    ov.write_file("/z", b"z")
        .unwrap()
        .link("/m", "/z")
        .unwrap()
        .link("/a", "/m")
        .unwrap();
    let r = commit(&mem, None, &ov);
    let z = r.resolve_path("/z").unwrap();
    assert_eq!(r.resolve_path("/a").unwrap(), z);
    assert_eq!(r.resolve_path("/m").unwrap(), z);
    assert_eq!(attr(&r, "/z").nlink, 3);
}

#[test]
fn p2_patching_hardlinked_file_updates_all_links() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/a", b"0123")
        .unwrap()
        .link("/b", "/a")
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    let mut ov = ImageOverlay::new();
    ov.patch_file_extents("/a", 4, vec![OverlayExtentPatch::bytes(0, b"X".to_vec())])
        .unwrap();
    let next = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&next, &mem, "/b"), b"X123");
    assert_eq!(
        next.resolve_path("/a").unwrap(),
        next.resolve_path("/b").unwrap()
    );
    assert_eq!(attr(&next, "/a").nlink, 2);
}

#[test]
fn p2_overlapping_byte_patches_store_only_visible_bytes() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/f", &[0u8; 8192])]);
    let mut ov = ImageOverlay::new();
    ov.patch_file_extents(
        "/f",
        8192,
        vec![
            OverlayExtentPatch::bytes(0, vec![1u8; 4096]),
            OverlayExtentPatch::bytes(0, vec![2u8; 4096]),
        ],
    )
    .unwrap();
    let res = apply_overlay_to_image(&mem, Some(&base), &ov, &IngestOptions::default()).unwrap();
    assert_eq!(res.data_bytes_written, 4096);
    let bytes = read_path(&res.reader, &mem, "/f");
    assert!(bytes[..4096].iter().all(|&b| b == 2));
}

#[test]
fn p3_deep_directory_tree_commits_without_recursion() {
    let mem = MemoryStore::new();
    let depth = 50_000;
    let path = format!("{}/f", "/d".repeat(depth));
    let mut ov = ImageOverlay::new();
    ov.write_file(&path, b"deep").unwrap();
    let r = commit(&mem, None, &ov);
    assert_eq!(r.inode_count(), depth + 2);
}

#[test]
fn p1_copy_cache_key_matches_existing_dir_dest() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .mkdir("/etc/conf.d", OverlayNodeMeta::default_dir())
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    let r = build_in(
        &mem,
        "FROM base:1\nCOPY *.txt /etc/conf.d\n",
        &[("/a.txt", b"a"), ("/b.txt", b"b")],
        &[("base:1", base.image_id())],
    )
    .expect("glob into existing dir without trailing slash");
    assert_eq!(read_path(&r, &mem, "/etc/conf.d/a.txt"), b"a");
    assert_eq!(read_path(&r, &mem, "/etc/conf.d/b.txt"), b"b");
}

#[test]
fn p1_heredoc_name_cannot_traverse() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/etc/passwd", b"root:x:0:0::/:/bin/sh\n")]);
    let err = build_in(
        &mem,
        "FROM base:1\nCOPY <<.. /etc/x/\nhello\n..\n",
        &[],
        &[("base:1", base.image_id())],
    )
    .expect_err("`<<..` is not a heredoc, so `hello` is an unknown instruction");
    assert!(
        matches!(
            err,
            ImageError::DockerfileParse { .. } | ImageError::BuildPlan(_)
        ),
        "{err:?}"
    );
}

#[test]
fn p1_dest_is_dir_for_root_dot_variants() {
    let mem = MemoryStore::new();
    let r = build_in(
        &mem,
        "FROM scratch\nCOPY a.txt /.\nCOPY b.txt /..\n",
        &[("/a.txt", b"a"), ("/b.txt", b"b")],
        &[],
    )
    .expect("COPY into /. and /..");
    assert_eq!(read_path(&r, &mem, "/a.txt"), b"a");
    assert_eq!(read_path(&r, &mem, "/b.txt"), b"b");
}

#[test]
fn p1_copy_empty_dir_without_trailing_slash_creates_dest() {
    let mem = MemoryStore::new();
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .mkdir("/empty", OverlayNodeMeta::default_dir())
        .unwrap();
    let r = build_spec_in(
        &mem,
        "FROM scratch\nCOPY empty /newdir\n",
        ctx_ov,
        &[],
        None,
        &RecordingRunner::default(),
    )
    .expect("copy empty dir");
    assert!(attr(&r, "/newdir").kind.is_dir());
}

#[test]
fn p1_inherited_base_workdir_consistent_between_copy_and_run() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .mkdir("/srv", OverlayNodeMeta::default_dir())
        .unwrap()
        .set_config(ImageConfig {
            working_dir: "/srv".into(),
            ..ImageConfig::default()
        });
    let base = commit(&mem, None, &base_ov);
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov.write_file("/a.txt", b"a").unwrap();
    let runner = RecordingRunner::default();
    let r = build_spec_in(
        &mem,
        "FROM base:1\nCOPY a.txt rel.txt\nWORKDIR sub\nCOPY a.txt rel2.txt\nRUN probe\n",
        ctx_ov,
        &[("base:1", base.image_id())],
        None,
        &runner,
    )
    .expect("build");
    assert_eq!(read_path(&r, &mem, "/srv/rel.txt"), b"a");
    assert_eq!(read_path(&r, &mem, "/srv/sub/rel2.txt"), b"a");
    assert_eq!(runner.seen.lock().unwrap()[0].0, "/srv/sub");
    assert_eq!(r.config().working_dir, "/srv/sub");
}

#[test]
fn p1_run_env_precedence_arg_below_base_env() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov.set_config(ImageConfig {
        env: vec!["A=base".into()],
        ..ImageConfig::default()
    });
    let base = commit(&mem, None, &base_ov);
    let runner = RecordingRunner::default();
    build_spec_in(
        &mem,
        "FROM base:1\nARG A=arg\nARG B=argb\nRUN probe1\nENV A=step\nRUN probe2\n",
        ImageOverlay::new(),
        &[("base:1", base.image_id())],
        None,
        &runner,
    )
    .expect("build");
    let seen = runner.seen.lock().unwrap();
    assert_eq!(seen[0].1["A"], "base");
    assert_eq!(seen[0].1["B"], "argb");
    assert_eq!(seen[1].1["A"], "step");
}

#[test]
fn p1_set_env_var_updates_all_duplicates() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov.set_config(ImageConfig {
        env: vec!["A=1".into(), "B=x".into(), "A=2".into()],
        ..ImageConfig::default()
    });
    let base = commit(&mem, None, &base_ov);
    let r = build_in(
        &mem,
        "FROM base:1\nENV A=3\n",
        &[],
        &[("base:1", base.image_id())],
    )
    .expect("build");
    assert_eq!(r.config().env, vec!["A=3".to_owned(), "B=x".to_owned()]);
}

#[test]
fn p1_workdir_onto_existing_file_errors() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/etc/passwd", b"root:x:0:0::/:/bin/sh\n")]);
    assert!(
        build_in(
            &mem,
            "FROM base:1\nWORKDIR /etc/passwd\n",
            &[],
            &[("base:1", base.image_id())],
        )
        .is_err()
    );
}

#[test]
fn p2_chown_user_uses_passwd_primary_gid_and_rejects_bare_colon() {
    let mem = MemoryStore::new();
    let base = base_with(
        &mem,
        &[("/etc/passwd", b"app:x:1001:1002::/home/app:/bin/sh\n")],
    );
    let bases = [("base:1", base.image_id())];
    let r = build_in(
        &mem,
        "FROM base:1\nCOPY --chown=app a.txt /a.txt\nCOPY --chown=1005 a.txt /n.txt\n",
        &[("/a.txt", b"a")],
        &bases,
    )
    .expect("build");
    assert_eq!(
        (attr(&r, "/a.txt").uid, attr(&r, "/a.txt").gid),
        (1001, 1002)
    );
    assert_eq!(
        (attr(&r, "/n.txt").uid, attr(&r, "/n.txt").gid),
        (1005, 1005)
    );
    assert!(
        build_in(
            &mem,
            "FROM base:1\nCOPY --chown=: a.txt /a.txt\n",
            &[("/a.txt", b"a")],
            &bases,
        )
        .is_err()
    );
}

#[test]
fn p2_chmod_symbolic_comma_equals_and_special_bits() {
    let mem = MemoryStore::new();
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file("/a.txt", b"a")
        .unwrap()
        .mkdir(
            "/d/sub",
            OverlayNodeMeta {
                mode: 0o644,
                ..OverlayNodeMeta::default_dir()
            },
        )
        .unwrap()
        .write_file("/d/x", b"x")
        .unwrap();
    let r = build_spec_in(
        &mem,
        "FROM scratch\nCOPY --chmod=u=rwx,g=rx,o= a.txt /a.txt\nCOPY --chmod=a+X a.txt /b.txt\nCOPY --chmod=u+s,o+t a.txt /c.txt\nCOPY --chmod=a+X d /d\n",
        ctx_ov,
        &[],
        None,
        &RecordingRunner::default(),
    )
    .expect("build");
    assert_eq!(
        attr(&r, "/d/sub").mode,
        0o755,
        "X adds x to a 0o644 directory"
    );
    assert_eq!(attr(&r, "/a.txt").mode, 0o750);
    assert_eq!(attr(&r, "/b.txt").mode, 0o644);
    assert_eq!(attr(&r, "/c.txt").mode, 0o5644);
    assert_eq!(attr(&r, "/d/x").mode, 0o644);
}

#[test]
fn p2_base_image_override_scoped_to_primary_stage() {
    let mem = MemoryStore::new();
    let over = base_with(&mem, &[("/x", b"override")]);
    let helper = base_with(&mem, &[("/h", b"helper")]);
    let r = build_spec_in(
        &mem,
        "FROM helper:1 AS h\nFROM app:1\nCOPY --from=h /h /h\n",
        ImageOverlay::new(),
        &[("helper:1", helper.image_id())],
        Some(over.image_id()),
        &RecordingRunner::default(),
    )
    .expect("build");
    assert_eq!(read_path(&r, &mem, "/x"), b"override");
    assert_eq!(read_path(&r, &mem, "/h"), b"helper");

    let res = build_spec_in(
        &mem,
        "FROM tools:1 AS t\nFROM app:1\nCOPY --from=t /x /y\n",
        ImageOverlay::new(),
        &[],
        Some(over.image_id()),
        &RecordingRunner::default(),
    );
    assert!(
        res.is_err(),
        "the override must not stand in for an unpinned non-primary stage"
    );
}

#[test]
fn p2_oversized_dockerfile_and_passwd_reads_capped() {
    let mem = MemoryStore::new();
    let mut huge = "FROM scratch\n".to_owned();
    huge.push_str(&"#".repeat(4 * 1024 * 1024));
    huge.push('\n');
    assert!(build_in(&mem, &huge, &[], &[]).is_err());

    let mut passwd = "x:x:9:9::/:/bin/sh\n".repeat(4 * 1024 * 1024 / 19 + 1);
    passwd.push_str("app:x:1001:1002::/:/bin/sh\n");
    let base = base_with(&mem, &[("/etc/passwd", passwd.as_bytes())]);
    assert!(
        build_in(
            &mem,
            "FROM base:1\nCOPY --chown=app a.txt /a.txt\n",
            &[("/a.txt", b"a")],
            &[("base:1", base.image_id())],
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Review regressions, round 2 (PR #232)
// ---------------------------------------------------------------------------

fn build_cached(
    store: &MemoryStore,
    dockerfile: &str,
    ctx_ov: ImageOverlay,
    cache: Option<BlobId>,
) -> Result<(ImageReader, BlobId), ImageError> {
    let mut ctx_ov = ctx_ov;
    ctx_ov.write_file("/Dockerfile", dockerfile)?;
    let ctx = apply_overlay_to_image(store, None, &ctx_ov, &IngestOptions::default())?;
    let mut spec = ImageBuildSpec::new(ctx.image_id);
    if let Some(id) = cache {
        spec = spec.with_cache_index(id);
    }
    let res = ImageBuildExecutor::new(store)
        .with_step_runner(&RecordingRunner::default())
        .execute_spec(&spec)?;
    Ok((
        ImageReader::load(store, &res.final_image_id)?,
        res.build_index_id,
    ))
}

fn tar_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *bytes).unwrap();
    }
    builder.into_inner().unwrap()
}

#[test]
fn r2_p1_copy_dir_keeps_base_symlink_to_dir() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/usr/lib/libc.so", b"libc")
        .unwrap()
        .symlink("/lib", "usr/lib")
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    let r = build_in(
        &mem,
        "FROM base:1\nCOPY rootfs/ /\n",
        &[("/rootfs/lib/libfoo.so", b"foo")],
        &[("base:1", base.image_id())],
    )
    .expect("build");
    assert_eq!(attr(&r, "/lib").kind, InodeKind::Symlink);
    assert_eq!(read_path(&r, &mem, "/usr/lib/libc.so"), b"libc");
    assert_eq!(read_path(&r, &mem, "/usr/lib/libfoo.so"), b"foo");
}

#[test]
fn r2_p1_link_then_unlink_keeps_inode() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/old", b"data")]);
    let mut ov = ImageOverlay::new();
    ov.link("/new", "/old").unwrap().whiteout("/old").unwrap();
    let r = commit(&mem, Some(&base), &ov);
    assert_eq!(read_path(&r, &mem, "/new"), b"data");
    assert_eq!(r.resolve_path("/old").unwrap(), None);
}

#[test]
fn r2_p1_edits_survive_unlink_through_hardlink_peer() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/a", b"0123")
        .unwrap()
        .link("/b", "/a")
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    let mut ov = ImageOverlay::new();
    ov.chmod("/a", 0o700)
        .unwrap()
        .patch_file_extents("/a", 4, vec![OverlayExtentPatch::bytes(0, b"X".to_vec())])
        .unwrap()
        .whiteout("/a")
        .unwrap();
    let r = commit(&mem, Some(&base), &ov);
    assert_eq!(attr(&r, "/b").mode, 0o700);
    assert_eq!(read_path(&r, &mem, "/b"), b"X123");
}

#[test]
fn r2_p1_copy_symlink_source_copies_target() {
    let mem = MemoryStore::new();
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file("/real.txt", b"real")
        .unwrap()
        .symlink("/link", "real.txt")
        .unwrap();
    let r = build_spec_in(
        &mem,
        "FROM scratch\nCOPY link /out\nCOPY lin* /g/\n",
        ctx_ov,
        &[],
        None,
        &RecordingRunner::default(),
    )
    .expect("build");
    assert_eq!(attr(&r, "/out").kind, InodeKind::Regular);
    assert_eq!(read_path(&r, &mem, "/out"), b"real");
    assert_eq!(read_path(&r, &mem, "/g/link"), b"real");
}

#[test]
fn r3_p1_add_local_archive_rejected_unless_unpack_false() {
    use std::io::Write as _;
    let gzip = |bytes: &[u8]| {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    };
    let mem = MemoryStore::new();
    let tar = tar_bytes(&[("inner/hello.txt", b"hello")]);
    let tgz = gzip(&tar);
    let xz = [0xfd, b'7', b'z', b'X', b'Z', 0, 1, 2, 3];
    let bzip2 = [b'B', b'Z', b'h', b'9', 1, 2, 3, 4];
    let zstd = [0x28, 0xb5, 0x2f, 0xfd, 1, 2, 3, 4];
    let files: [(&str, &[u8]); 6] = [
        ("/a.tar", &tar),
        ("/a.tgz", &tgz),
        ("/a.xz", &xz),
        ("/a.bz2", &bzip2),
        ("/a.zst", &zstd),
        ("/dir/a.tar", &tar),
    ];
    // Raw tar and gzip-compressed tar unpack directly into `/out/`.
    for add in ["ADD a.tar /out/", "ADD a.tgz /out/"] {
        let r = build_in(&mem, &format!("FROM scratch\n{add}\n"), &files, &[])
            .unwrap_or_else(|e| panic!("{add} should unpack cleanly: {e:?}"));
        assert_eq!(read_path(&r, &mem, "/out/inner/hello.txt"), b"hello");
        assert!(
            r.resolve_path("/out/a.tar").unwrap().is_none()
                && r.resolve_path("/out/a.tgz").unwrap().is_none(),
            "{add} must unpack rather than copy the archive file itself"
        );
    }
    // Unsupported compression formats remain rejected unless `--unpack=false`.
    for add in ["ADD a.xz /out/", "ADD a.bz2 /out/", "ADD a.zst /out/"] {
        let err = build_in(&mem, &format!("FROM scratch\n{add}\n"), &files, &[])
            .expect_err("unsupported local archive format must be rejected");
        assert!(matches!(err, ImageError::BuildPlan(_)), "{add}: {err:?}");
    }

    let plain_gz = gzip(b"not a tar");
    let r = build_in(
        &mem,
        "FROM scratch\nADD --unpack=false a.tar /raw/\nADD --unpack=false a.xz /raw/\nADD dir/ /d/\nADD p.gz /p.gz\n",
        &[
            ("/a.tar", &tar),
            ("/a.xz", &xz),
            ("/dir/a.tar", &tar),
            ("/p.gz", &plain_gz),
        ],
        &[],
    )
    .expect("build");
    assert_eq!(read_path(&r, &mem, "/raw/a.tar"), tar);
    assert_eq!(read_path(&r, &mem, "/raw/a.xz"), xz);
    assert_eq!(
        read_path(&r, &mem, "/d/a.tar"),
        tar,
        "only named sources unpack"
    );
    assert_eq!(read_path(&r, &mem, "/p.gz"), plain_gz);
}

#[test]
fn r2_p1_entrypoint_keeps_cmd_set_in_same_stage() {
    let mem = MemoryStore::new();
    let (same_stage, index) = build_cached(
        &mem,
        "FROM scratch\nCMD [\"--serve\"]\nENTRYPOINT [\"/bin/app\"]\n",
        ImageOverlay::new(),
        None,
    )
    .expect("build");
    assert_eq!(same_stage.config().cmd, vec!["--serve"]);
    assert_eq!(same_stage.config().entrypoint, vec!["/bin/app"]);

    // Same parent snapshot and instruction, but the CMD is inherited: it must be cleared, and
    // the warm cache from the first build must not hand back the first result.
    let (inherited, _) = build_cached(
        &mem,
        "FROM scratch AS a\nCMD [\"--serve\"]\nFROM a\nENTRYPOINT [\"/bin/app\"]\n",
        ImageOverlay::new(),
        Some(index),
    )
    .expect("build");
    assert!(inherited.config().cmd.is_empty());
}

#[cfg(unix)]
#[test]
fn r2_p2_non_utf8_copy_source_names_rejected() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::new("non-utf8");
    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("d")).unwrap();
    for name in [b"\xff", b"\xfe"] {
        fs::write(
            ctx_dir.join("d").join(std::ffi::OsStr::from_bytes(name)),
            b"x",
        )
        .unwrap();
    }
    fs::write(ctx_dir.join("Dockerfile"), "FROM scratch\nCOPY d /dst/\n").unwrap();
    let mem = MemoryStore::new();
    let ctx = ingest_build_context(&mem, &ctx_dir, &IngestOptions::default()).expect("ctx");
    let res = ImageBuildExecutor::new(&mem).execute_spec(&ImageBuildSpec::new(ctx.image_id));
    assert!(
        matches!(res, Err(ImageError::BuildPlan(_))),
        "lossy names would merge two files: {res:?}"
    );
}

#[test]
fn r2_p2_deep_context_copy_runs_on_a_small_stack() {
    let worker = std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let mem = MemoryStore::new();
            let path = format!("/src{}/f", "/d".repeat(3_000));
            let r = build_in(
                &mem,
                "FROM scratch\nCOPY src /dst/\n",
                &[(&path, b"deep")],
                &[],
            )
            .expect("deep COPY");
            assert_eq!(r.inode_count(), 3_000 + 3);
        })
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn r2_p3_copy_cache_key_ignores_source_mtime() {
    let mem = MemoryStore::new();
    let run = |mtime_sec, cache| {
        let mut ov = ImageOverlay::new();
        let meta = OverlayNodeMeta {
            mtime_sec,
            ..OverlayNodeMeta::default_file()
        };
        ov.write_file_with_meta("/f", meta, b"same".to_vec())
            .unwrap();
        ov.write_file("/Dockerfile", "FROM scratch\nCOPY f /f\n")
            .unwrap();
        let ctx = apply_overlay_to_image(&mem, None, &ov, &IngestOptions::default()).unwrap();
        let mut spec = ImageBuildSpec::new(ctx.image_id);
        if let Some(id) = cache {
            spec = spec.with_cache_index(id);
        }
        let res = ImageBuildExecutor::new(&mem)
            .with_step_runner(&RecordingRunner::default())
            .execute_spec(&spec)
            .unwrap();
        let reader = ImageReader::load(&mem, &res.final_image_id).unwrap();
        (res, reader)
    };
    let (res1, r1) = run(1, None);
    assert_eq!(res1.cache_hits, 0);
    assert_eq!(res1.cache_misses, 1);
    assert_eq!(attr(&r1, "/f").mtime_sec, 1);

    // Same content, different mtime: SAME cache key, cache hit reusing cached timestamp.
    let (res2, r2) = run(2, Some(res1.build_index_id));
    assert_eq!(
        res2.step_records[0].cache_key,
        res1.step_records[0].cache_key
    );
    assert_eq!(res2.cache_hits, 1);
    assert_eq!(res2.cache_misses, 0);
    assert_eq!(res2.final_image_id, res1.final_image_id);
    assert_eq!(attr(&r2, "/f").mtime_sec, 1);

    // On a cold miss, incoming file mtime is preserved in the new layer.
    let (res3, r3) = run(2, None);
    assert_eq!(res3.cache_hits, 0);
    assert_eq!(res3.cache_misses, 1);
    assert_eq!(attr(&r3, "/f").mtime_sec, 2);
}

struct OutOfBoundsCommittedRunner;

impl StepRunner for OutOfBoundsCommittedRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let mut ov = ImageOverlay::new();
        ov.write_file("/big", vec![7u8; 64 * 1024])?;
        let img = apply_overlay_to_image(ctx.store, None, &ov, &IngestOptions::default())?;
        let mut index = img.reader.index().clone();
        index.extents[0].blob_offset += 1;
        let (image_id, _) = ctx.store.put_index(&index.to_envelope()?)?;
        Ok(RunStepOutput::CommittedImage {
            image_id,
            snapshot_manifest: None,
        })
    }
}

#[test]
fn r2_committed_image_extent_beyond_resident_blob_rejected() {
    let mem = MemoryStore::new();
    let res = build_spec_in(
        &mem,
        "FROM scratch\nRUN commit\n",
        ImageOverlay::new(),
        &[],
        None,
        &OutOfBoundsCommittedRunner,
    );
    assert!(
        matches!(res, Err(ImageError::InvalidFormat(_))),
        "extent past the end of a present blob: {res:?}"
    );
}

// ---------------------------------------------------------------------------
// Review regressions, round 3 (PR #232)
// ---------------------------------------------------------------------------

/// How the commit time grows with the number of calls is timed by
/// `bench_many_patch_calls_scale_linearly` in `overlay_executor_bench.rs`.
#[test]
fn r3_p1_many_patch_calls_commit_exactly_the_patched_bytes() {
    let n = 16_000u64;
    let mem = MemoryStore::new();
    let mut ov = ImageOverlay::new();
    for i in 0..n {
        let patch = OverlayExtentPatch::bytes(i * 8192, i.to_le_bytes().repeat(512));
        ov.patch_file_extents("/f", n * 8192, vec![patch]).unwrap();
    }
    let committed = apply_overlay_to_image(&mem, None, &ov, &IngestOptions::default()).unwrap();
    assert_eq!(committed.data_bytes_written, n * 4096);
    let r = committed.reader;
    let ino = r.resolve_path("/f").unwrap().unwrap();
    assert_eq!(r.getattr(ino).unwrap().size, n * 8192);
    for i in [0, 1, 250, 251, n / 2, n - 1] {
        let mut want = i.to_le_bytes().repeat(512);
        want.resize(8192, 0);
        assert_eq!(
            r.read_file_range(&mem, ino, i * 8192, 8192).unwrap(),
            want,
            "call {i}"
        );
    }
}

#[test]
fn r3_p2_patch_onto_non_regular_errors() {
    let mem = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/d/x", b"x")
        .unwrap()
        .write_file("/real", b"hello")
        .unwrap()
        .symlink("/l", "real")
        .unwrap()
        .mknod_fifo("/fifo", OverlayNodeMeta::default_file())
        .unwrap();
    let base = commit(&mem, None, &base_ov);
    for path in ["/d", "/l", "/fifo"] {
        let mut ov = ImageOverlay::new();
        ov.patch_file_extents(path, 5, vec![OverlayExtentPatch::bytes(0, b"J".to_vec())])
            .unwrap();
        assert!(
            apply_overlay_to_image(&mem, Some(&base), &ov, &IngestOptions::default()).is_err(),
            "patching {path} must not replace it"
        );
    }
}

#[test]
fn r3_p2_link_onto_directory_errors() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/d/x", b"x"), ("/f", b"f")]);
    let mut ov = ImageOverlay::new();
    ov.link("/d", "/f").unwrap();
    assert!(apply_overlay_to_image(&mem, Some(&base), &ov, &IngestOptions::default()).is_err());
}

#[test]
fn r3_p3_pinned_base_missing_data_blob_rejected() {
    let mem = MemoryStore::new();
    let base = base_with(&mem, &[("/big", &[3u8; 64 * 1024])]);
    let data = base.refs()[0];
    assert!(mem.delete(&data, None).unwrap());
    let err = build_in(
        &mem,
        "FROM base:1\nENV A=1\n",
        &[],
        &[("base:1", base.image_id())],
    )
    .expect_err("a base without its data blobs");
    assert!(matches!(err, ImageError::BuildPlan(_)), "{err:?}");
}

#[test]
fn r3_p3_copy_preserves_hardlinks() {
    let mem = MemoryStore::new();
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file("/d/a", b"same")
        .unwrap()
        .link("/d/b", "/d/a")
        .unwrap();
    let r = build_spec_in(
        &mem,
        "FROM scratch\nCOPY d /x/\n",
        ctx_ov,
        &[],
        None,
        &RecordingRunner::default(),
    )
    .expect("build");
    assert_eq!(
        r.resolve_path("/x/a").unwrap(),
        r.resolve_path("/x/b").unwrap()
    );
    assert_eq!(attr(&r, "/x/a").nlink, 2);
}

// ---------------------------------------------------------------------------
// Review regressions, round 4 (PR #232)
// ---------------------------------------------------------------------------

fn build_warm(
    store: &MemoryStore,
    dockerfile: &str,
    mut ctx_ov: ImageOverlay,
    cache: Option<BlobId>,
    runner: &dyn StepRunner,
) -> Result<(ImageReader, BlobId, usize), ImageError> {
    ctx_ov.write_file("/Dockerfile", dockerfile)?;
    let ctx = apply_overlay_to_image(store, None, &ctx_ov, &IngestOptions::default())?;
    let mut spec = ImageBuildSpec::new(ctx.image_id);
    if let Some(id) = cache {
        spec = spec.with_cache_index(id);
    }
    let res = ImageBuildExecutor::new(store)
        .with_step_runner(runner)
        .execute_spec(&spec)?;
    Ok((
        ImageReader::load(store, &res.final_image_id)?,
        res.build_index_id,
        res.cache_hits,
    ))
}

#[test]
fn r4_b1_add_archive_not_served_from_a_directory_copy_cache() {
    let mem = MemoryStore::new();
    let runner = RecordingRunner::default();
    let tar = tar_bytes(&[("inner/hello.txt", b"hello")]);
    let mut in_dir = ImageOverlay::new();
    in_dir.write_file("/dir/a.tar", tar.clone()).unwrap();
    let (r, index, _) = build_warm(
        &mem,
        "FROM scratch\nADD dir/ /out/\n",
        in_dir,
        None,
        &runner,
    )
    .unwrap();
    assert_eq!(attr(&r, "/out/a.tar").kind, InodeKind::Regular);
    assert!(r.resolve_path("/out/inner/hello.txt").unwrap().is_none());

    let named = || {
        let mut ov = ImageOverlay::new();
        ov.write_file("/a.tar", tar.clone()).unwrap();
        ov
    };
    let df = "FROM scratch\nADD a.tar /out/\n";
    let (cold, _, _) = build_warm(&mem, df, named(), None, &runner).unwrap();
    let (warm, _, warm_hits) = build_warm(&mem, df, named(), Some(index), &runner).unwrap();
    assert_eq!(
        warm_hits, 0,
        "named ADD archive must not hit the directory-copy cache"
    );
    assert_eq!(read_path(&cold, &mem, "/out/inner/hello.txt"), b"hello");
    assert_eq!(read_path(&warm, &mem, "/out/inner/hello.txt"), b"hello");
    assert!(warm.resolve_path("/out/a.tar").unwrap().is_none());
}

/// Patches `/x/a` in place, as `sed -i` would.
struct PatchXA;

impl StepRunner for PatchXA {
    fn run_step(&self, _ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let mut ov = ImageOverlay::new();
        ov.patch_file_extents("/x/a", 4, vec![OverlayExtentPatch::bytes(0, b"J".to_vec())])?;
        Ok(RunStepOutput::Overlay(ov))
    }
}

#[test]
fn r4_b2_copy_cache_key_distinguishes_hardlinked_sources() {
    let mem = MemoryStore::new();
    let ctx = |linked: bool| {
        let mut ov = ImageOverlay::new();
        ov.write_file("/d/a", b"same").unwrap();
        if linked {
            ov.link("/d/b", "/d/a").unwrap();
        } else {
            ov.write_file("/d/b", b"same").unwrap();
        }
        ov
    };
    let df = "FROM scratch\nCOPY d /x/\nRUN sed -i s/s/J/ /x/a\n";
    let (_, linked_index, _) = build_warm(&mem, df, ctx(true), None, &PatchXA).unwrap();
    let (_, separate_index, _) = build_warm(&mem, df, ctx(false), None, &PatchXA).unwrap();

    let (s, _, _) = build_warm(&mem, df, ctx(false), Some(linked_index), &PatchXA).unwrap();
    assert_ne!(
        s.resolve_path("/x/a").unwrap(),
        s.resolve_path("/x/b").unwrap()
    );
    assert_eq!(attr(&s, "/x/a").nlink, 1);
    assert_eq!(attr(&s, "/x/b").nlink, 1);
    assert_eq!(read_path(&s, &mem, "/x/a"), b"Jame");
    assert_eq!(read_path(&s, &mem, "/x/b"), b"same");

    let (l, _, _) = build_warm(&mem, df, ctx(true), Some(separate_index), &PatchXA).unwrap();
    assert_eq!(
        l.resolve_path("/x/a").unwrap(),
        l.resolve_path("/x/b").unwrap()
    );
    assert_eq!(attr(&l, "/x/a").nlink, 2);
    assert_eq!(read_path(&l, &mem, "/x/b"), b"Jame");
}

/// Everything a guest could observe in `reader`: config, and per path the kind, metadata,
/// content and which earlier path shares its inode.
fn logical_dump(reader: &ImageReader, store: &MemoryStore) -> String {
    use std::fmt::Write as _;
    let mut out = format!("{:?}\n", reader.config());
    let mut first_path = BTreeMap::new();
    let mut stack = vec![(reader.root_inode(), "/".to_owned())];
    while let Some((ino, path)) = stack.pop() {
        let i = reader.getattr(ino).unwrap();
        let body = match i.kind {
            InodeKind::Regular => {
                let bytes = reader.read_file(store, ino).unwrap();
                format!("{} bytes {:?}", bytes.len(), rvisor_blob::hash_data(&bytes))
            }
            InodeKind::Symlink => format!("-> {:?}", reader.readlink(ino).unwrap()),
            _ => String::new(),
        };
        let inode_of = first_path.entry(ino).or_insert_with(|| path.clone());
        // COPY/ADD cache keys intentionally exclude source mtimes (issue #1661), so two steps
        // sharing a key may differ only in file timestamps; every other inode property must match.
        writeln!(
            out,
            "{path} {:?} {:o} {}:{} nlink={} rdev={}:{} inode={inode_of} {body}",
            i.kind, i.mode, i.uid, i.gid, i.nlink, i.rdev_major, i.rdev_minor
        )
        .unwrap();
        if i.kind.is_dir() {
            let mut children: Vec<_> = reader
                .readdir(ino)
                .unwrap()
                .iter()
                .map(|e| (String::from_utf8_lossy(e.name).into_owned(), e.inode))
                .collect();
            children.sort();
            for (name, child) in children.into_iter().rev() {
                stack.push((child, format!("{}/{name}", path.trim_end_matches('/'))));
            }
        }
    }
    out
}

/// Writes everything a `RUN` step is told into `/run.log`, so each input shows in the image.
struct EchoRunner;

impl StepRunner for EchoRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        let log = format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            ctx.command,
            ctx.workdir,
            ctx.user,
            ctx.shell,
            ctx.env,
            ctx.heredocs,
            ctx.mounts,
            ctx.network,
            ctx.security
        );
        let mut ov = ImageOverlay::new();
        ov.write_file("/run.log", log.into_bytes())?;
        Ok(RunStepOutput::Overlay(ov))
    }
}

struct CacheCase {
    name: String,
    dockerfile: String,
    ctx: ImageOverlay,
    build_arg: Option<(&'static str, &'static str)>,
    base: Option<BlobId>,
}

type ContextEdit = Box<dyn Fn(&mut ImageOverlay)>;

/// Contexts that differ from each other in one property of `/d/b` (or of a third name `/d/c`).
fn cache_case_contexts() -> Vec<(&'static str, ImageOverlay)> {
    let file = OverlayNodeMeta::default_file();
    let dir = OverlayNodeMeta::default_dir();
    let with_meta = |meta: OverlayNodeMeta| {
        move |ov: &mut ImageOverlay| {
            ov.write_file_with_meta("/d/b", meta, b"same".to_vec())
                .unwrap();
        }
    };
    let builders: Vec<(&'static str, ContextEdit)> = vec![
        ("separate", Box::new(with_meta(file))),
        (
            "linked",
            Box::new(|ov| {
                ov.link("/d/b", "/d/a").unwrap();
            }),
        ),
        (
            "content",
            Box::new(|ov| {
                ov.write_file("/d/b", b"diff").unwrap();
            }),
        ),
        (
            "longer",
            Box::new(|ov| {
                ov.write_file("/d/b", b"same-but-longer").unwrap();
            }),
        ),
        (
            "mode",
            Box::new(with_meta(OverlayNodeMeta {
                mode: 0o755,
                ..file
            })),
        ),
        (
            "uid",
            Box::new(with_meta(OverlayNodeMeta { uid: 7, ..file })),
        ),
        (
            "gid",
            Box::new(with_meta(OverlayNodeMeta { gid: 7, ..file })),
        ),
        (
            "mtime-sec",
            Box::new(with_meta(OverlayNodeMeta {
                mtime_sec: 7,
                ..file
            })),
        ),
        (
            "mtime-nsec",
            Box::new(with_meta(OverlayNodeMeta {
                mtime_nsec: 7,
                ..file
            })),
        ),
        (
            "symlink",
            Box::new(|ov| {
                ov.symlink("/d/b", "a").unwrap();
            }),
        ),
        (
            "symlink-elsewhere",
            Box::new(|ov| {
                ov.symlink("/d/b", "zzzz").unwrap();
            }),
        ),
        (
            "dir",
            Box::new(move |ov| {
                ov.mkdir("/d/b", dir).unwrap();
            }),
        ),
        (
            "dir-mode",
            Box::new(move |ov| {
                ov.mkdir("/d/b", OverlayNodeMeta { mode: 0o700, ..dir })
                    .unwrap();
            }),
        ),
        (
            "fifo",
            Box::new(move |ov| {
                ov.mknod_fifo("/d/b", file).unwrap();
            }),
        ),
        (
            "char-1-3",
            Box::new(move |ov| {
                ov.mknod_char("/d/b", file, 1, 3).unwrap();
            }),
        ),
        (
            "char-1-5",
            Box::new(move |ov| {
                ov.mknod_char("/d/b", file, 1, 5).unwrap();
            }),
        ),
        (
            "block-1-3",
            Box::new(move |ov| {
                ov.mknod_block("/d/b", file, 1, 3).unwrap();
            }),
        ),
        (
            "three-separate",
            Box::new(|ov| {
                ov.write_file("/d/b", b"same").unwrap();
                ov.write_file("/d/c", b"same").unwrap();
            }),
        ),
        (
            "three-linked",
            Box::new(|ov| {
                ov.link("/d/b", "/d/a").unwrap();
                ov.link("/d/c", "/d/a").unwrap();
            }),
        ),
        (
            "first-two-linked",
            Box::new(|ov| {
                ov.link("/d/b", "/d/a").unwrap();
                ov.write_file("/d/c", b"same").unwrap();
            }),
        ),
        (
            "last-two-linked",
            Box::new(|ov| {
                ov.write_file("/d/b", b"same").unwrap();
                ov.link("/d/c", "/d/b").unwrap();
            }),
        ),
        (
            "outer-two-linked",
            Box::new(|ov| {
                ov.write_file("/d/b", b"same").unwrap();
                ov.link("/d/c", "/d/a").unwrap();
            }),
        ),
    ];
    builders
        .into_iter()
        .map(|(name, build)| {
            let mut ov = ImageOverlay::new();
            ov.write_file("/d/a", b"same").unwrap();
            build(&mut ov);
            (name, ov)
        })
        .collect()
}

fn cache_cases(store: &MemoryStore) -> Vec<CacheCase> {
    let mut cases = Vec::new();

    // One instruction over contexts that differ in one source property.
    let per_context = [
        "COPY d /x/",
        "COPY d/a d/b /x/",
        "COPY d/* /x/",
        "COPY d d/b /x/",
        "COPY --parents d/a d/b /x/",
        "COPY --parents d /x/",
        "COPY --chown=5:6 --chmod=600 d /x/",
        "ADD d /x/",
        "ADD d/a d/b /x/",
        "COPY d /s/\nFROM scratch\nCOPY --from=0 /s /x/",
        "COPY d /s/\nFROM scratch\nCOPY --from=0 /s/a /s/b /x/",
    ];
    for (ctx_name, ctx) in cache_case_contexts() {
        for line in per_context {
            cases.push(CacheCase {
                name: format!("{ctx_name}: {line}"),
                dockerfile: format!("FROM scratch\n{line}\n"),
                ctx: ctx.clone(),
                build_arg: None,
                base: None,
            });
        }
    }

    // One context under instructions that differ in one flag or spelling.
    let tar = tar_bytes(&[("inner/hello.txt", b"hello")]);
    let mut rich = ImageOverlay::new();
    rich.write_file("/d/a", b"same").unwrap();
    rich.write_file("/d/b", b"same").unwrap();
    rich.write_file("/a", b"same").unwrap();
    rich.write_file("/a.tar", tar.clone()).unwrap();
    rich.write_file("/t/a.tar", tar).unwrap();
    rich.symlink("/link", "a").unwrap();
    rich.symlink("/dlink", "d").unwrap();
    rich.mkdir("/e", OverlayNodeMeta::default_dir()).unwrap();
    let per_instruction = [
        "COPY d /x/",
        "COPY d /x",
        "COPY d/ /x/",
        "COPY d/. /x",
        "COPY dlink /x/",
        "COPY d/a /x/",
        "COPY d/a /x",
        "COPY d/a /x/a",
        "COPY d/b /x/a",
        "COPY a /x/",
        "COPY link /x/a",
        "COPY d/a d/b /x",
        "COPY d/* /x",
        "COPY --chown=1:2 d /x/",
        "COPY --chown=1 d /x/",
        "COPY --chown=1:1 d /x/",
        "COPY --chown=:2 d /x/",
        "COPY --chmod=700 d /x/",
        "COPY --chmod=u+x d /x/",
        "COPY --chmod=a+X d /x/",
        "COPY --link d /x/",
        "COPY --exclude=a d /x/",
        "COPY --exclude=d/a d /x/",
        "COPY --exclude=d/b d /x/",
        "COPY --exclude=*/b d /x/",
        "COPY --parents d/a /x/",
        "COPY --parents d /x/",
        "COPY e /x",
        "COPY e /x/",
        "COPY <<a /x/\nsame\na",
        "COPY <<a /x\nsame\na",
        "COPY <<a /x/\nother\na",
        "COPY <<-a /x/\n\tsame\na",
        "ADD d /x/",
        "ADD --link d /x/",
        "ADD --exclude=d/a d /x/",
        "ADD d/a /x/",
        "ADD t/ /out/",
        "ADD t /out",
        "ADD a.tar /out/",
        "ADD t/a.tar /out/",
        "ADD *.tar /out/",
        "ADD --unpack=true a.tar /out/",
        "ADD --unpack=false a.tar /out/",
        "ADD --unpack=false t/ /out/",
        "COPY a.tar /out/",
        "COPY t/ /out/",
        "WORKDIR /w",
        "WORKDIR w",
        "WORKDIR /w/",
        "WORKDIR /v",
        "WORKDIR /w\nCOPY d x/",
        "WORKDIR /v\nCOPY d x/",
        "WORKDIR /x\nCOPY d/a /x",
        "WORKDIR /y\nCOPY d/a /x",
        "USER 1",
        "USER 2",
        "USER 1\nCOPY d /x/",
        "USER 1\nRUN id",
        "ENV A=1",
        "ENV A=2",
        "ENV A=1\nRUN env",
        "ENV A=2\nRUN env",
        "ARG V=1",
        "ARG V=1\nRUN echo $V",
        "ARG V=1\nCOPY d /$V/",
        "ARG V=1\nENV W=$V",
        "ARG V=1\nWORKDIR /$V",
        "RUN id",
        "RUN [\"id\"]",
        "RUN --network=none id",
        "RUN --security=insecure id",
        "RUN --mount=type=cache,target=/c id",
        "RUN <<EOF\nid\nEOF",
        "RUN <<EOF\nwho\nEOF",
        "SHELL [\"/bin/bash\", \"-c\"]\nRUN id",
        "SHELL [\"/bin/bash\", \"-c\"]\nCMD id",
        "SHELL [\"/bin/bash\", \"-c\"]\nENTRYPOINT id",
        "CMD id",
        "CMD [\"id\"]",
        "ENTRYPOINT id",
        "ENTRYPOINT [\"id\"]",
        "CMD [\"a\"]\nENTRYPOINT [\"id\"]",
        "LABEL a=b",
        "EXPOSE 80",
        "VOLUME /v",
        "STOPSIGNAL 9",
    ];
    for line in per_instruction {
        for build_arg in [None, Some(("V", "2"))] {
            if build_arg.is_some() && !line.starts_with("ARG") {
                continue;
            }
            cases.push(CacheCase {
                name: format!("rich {build_arg:?}: {line}"),
                dockerfile: format!("FROM scratch\n{line}\n"),
                ctx: rich.clone(),
                build_arg,
                base: None,
            });
        }
    }

    // Instructions whose result depends on the base: three bases under one reference.
    let base = |workdir: &str, passwd: &str, x_is_dir: bool| {
        let mut ov = ImageOverlay::new();
        ov.write_file("/etc/passwd", passwd).unwrap();
        ov.write_file("/etc/group", "staff:x:300:\n").unwrap();
        ov.write_file(if x_is_dir { "/x/keep" } else { "/x" }, b"keep")
            .unwrap();
        ov.set_config(ImageConfig {
            working_dir: workdir.to_owned(),
            ..ImageConfig::default()
        });
        commit(store, None, &ov).image_id()
    };
    let bases = [
        ("dir /x", base("/x", "app:x:100:200::/:/bin/sh\n", true)),
        ("other ids", base("/x", "app:x:101:201::/:/bin/sh\n", true)),
        (
            "other workdir",
            base("/srv", "app:x:100:200::/:/bin/sh\n", true),
        ),
        ("file /x", base("/", "app:x:100:200::/:/bin/sh\n", false)),
    ];
    let per_base = [
        "COPY d/a /x",
        "COPY d/a x",
        "COPY d/a .",
        "COPY d/a keep",
        "COPY d /x",
        "COPY e /x",
        "COPY d/a /etc/passwd",
        "COPY --chown=app d /y/",
        "COPY --chown=app:staff d /y/",
        "COPY --chown=100:200 d /y/",
        "ADD d/a /x",
        "WORKDIR sub",
        "RUN id",
    ];
    for (base_name, base_id) in bases {
        for line in per_base {
            cases.push(CacheCase {
                name: format!("base {base_name}: {line}"),
                dockerfile: format!("FROM base:1\n{line}\n"),
                ctx: rich.clone(),
                build_arg: None,
                base: Some(base_id),
            });
        }
    }
    cases
}

fn run_cache_case(
    store: &MemoryStore,
    case: &CacheCase,
    cache: Option<BlobId>,
) -> Result<rvisor_image::ImageBuildResult, String> {
    let mut ctx_ov = case.ctx.clone();
    ctx_ov.write_file("/Dockerfile", &*case.dockerfile).unwrap();
    let ctx = apply_overlay_to_image(store, None, &ctx_ov, &IngestOptions::default()).unwrap();
    let mut spec = ImageBuildSpec::new(ctx.image_id);
    if let Some((k, v)) = case.build_arg {
        spec = spec.with_build_arg(k, v);
    }
    if let Some(id) = case.base {
        spec = spec.with_stage_base_blob("base:1", id);
    }
    if let Some(id) = cache {
        spec = spec.with_cache_index(id);
    }
    ImageBuildExecutor::new(store)
        .with_step_runner(&EchoRunner)
        .execute_spec(&spec)
        .map_err(|e| e.to_string())
}

/// The property behind the step cache: a key names one result. Every case is built cold; no two
/// steps anywhere may share a key and differ in what they produced, and every case built warm
/// from the union of all the cold builds must end as its cold build did, error included.
#[test]
fn r4_step_cache_key_covers_every_input_that_changes_a_step() {
    let mem = MemoryStore::new();
    let cases = cache_cases(&mem);
    let dump = |id: &BlobId| logical_dump(&ImageReader::load(&mem, id).unwrap(), &mem);

    let mut by_key: BTreeMap<_, (String, String)> = BTreeMap::new();
    let mut union = BuildIndex::new();
    let mut cold = Vec::new();
    let mut collisions = Vec::new();
    for case in &cases {
        let res = run_cache_case(&mem, case, None);
        if let Ok(res) = &res {
            for rec in &res.step_records {
                let produced = dump(&rec.image_id);
                match by_key.get(&rec.cache_key) {
                    Some((_, first)) if *first == produced => {}
                    Some((first_case, _)) => collisions.push(format!(
                        "step {}.{} of {:?} shares a key with a different result in {first_case:?}",
                        rec.stage_index, rec.step_index, case.name
                    )),
                    None => {
                        by_key.insert(rec.cache_key, (case.name.clone(), produced));
                        union.insert_step(rec.cache_key, rec.image_id);
                    }
                }
            }
        }
        cold.push(res.map(|r| dump(&r.final_image_id)));
    }
    assert!(collisions.is_empty(), "{}", collisions.join("\n"));
    assert!(
        cold.iter().filter(|r| r.is_err()).count() < cases.len() / 4,
        "most cases are meant to build: {:?}",
        cases
            .iter()
            .zip(&cold)
            .filter_map(|(c, r)| r.as_ref().err().map(|e| (&c.name, e)))
            .collect::<Vec<_>>()
    );

    let union_id = union.store(&mem).unwrap();
    let mut hits = 0;
    let mut differing = Vec::new();
    for (case, cold) in cases.iter().zip(&cold) {
        let warm = run_cache_case(&mem, case, Some(union_id)).map(|r| {
            hits += r.cache_hits;
            dump(&r.final_image_id)
        });
        if warm != *cold {
            differing.push(format!(
                "{:?}\n  cold: {cold:?}\n  warm: {warm:?}",
                case.name
            ));
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n"));
    assert!(
        hits >= cases.len(),
        "the warm builds used the cache: {hits}"
    );
}

#[test]
fn workdir_owner_honors_user_numeric_passwd_and_keeps_existing_dirs() {
    let mem = MemoryStore::new();
    let opts = IngestOptions::default();

    // Base image with `/etc/passwd`, `/etc/group`, and a pre-existing root-owned `/existing`.
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file(
            "/etc/passwd",
            b"root:x:0:0:root:/root:/bin/sh\nalice:x:2000:2001::/home/alice:/bin/sh\n".to_vec(),
        )
        .unwrap();
    base_ov
        .write_file("/etc/group", b"root:x:0:\nstaff:x:3000:\n".to_vec())
        .unwrap();
    base_ov
        .mkdir("/existing", OverlayNodeMeta::default_dir())
        .unwrap();
    let base_id = apply_overlay_to_image(&mem, None, &base_ov, &opts)
        .unwrap()
        .image_id;

    // 1. Default (no USER) -> 0:0; numeric USER 1000:1001 -> nested dirs owned by 1000:1001;
    //    pre-existing `/existing` keeps 0:0 while newly created `/existing/sub` gets 1000:1001;
    //    named USER `alice` -> 2000:2001 via `/etc/passwd`;
    //    named USER `alice:staff` -> 2000:3000 via `/etc/passwd` + `/etc/group`.
    let df = "\
FROM base:1
WORKDIR /root_owned/nested
USER 1000:1001
WORKDIR /opt/app/data
WORKDIR /existing/sub
USER alice
WORKDIR /home/alice/work
USER alice:staff
WORKDIR /srv/run
";
    let mut ctx_ov = ImageOverlay::new();
    ctx_ov.write_file("/Dockerfile", df.as_bytes()).unwrap();
    let ctx_id = apply_overlay_to_image(&mem, None, &ctx_ov, &opts)
        .unwrap()
        .image_id;
    let spec = ImageBuildSpec::new(ctx_id).with_stage_base_blob("base:1", base_id);
    let res = ImageBuildExecutor::new(&mem)
        .execute_spec(&spec)
        .expect("build with WORKDIR under USER");
    let r = ImageReader::load(&mem, &res.final_image_id).unwrap();

    for p in ["/root_owned", "/root_owned/nested"] {
        let a = attr(&r, p);
        assert_eq!((a.uid, a.gid), (0, 0), "{p} should default to 0:0");
    }
    for p in ["/opt", "/opt/app", "/opt/app/data", "/existing/sub"] {
        let a = attr(&r, p);
        assert_eq!(
            (a.uid, a.gid),
            (1000, 1001),
            "{p} should inherit numeric USER 1000:1001"
        );
    }
    let existing = attr(&r, "/existing");
    assert_eq!(
        (existing.uid, existing.gid),
        (0, 0),
        "pre-existing /existing must keep its original owner"
    );
    for p in ["/home", "/home/alice", "/home/alice/work"] {
        let a = attr(&r, p);
        assert_eq!(
            (a.uid, a.gid),
            (2000, 2001),
            "{p} should inherit named USER alice from /etc/passwd"
        );
    }
    for p in ["/srv", "/srv/run"] {
        let a = attr(&r, p);
        assert_eq!(
            (a.uid, a.gid),
            (2000, 3000),
            "{p} should inherit USER alice:staff from /etc/passwd + /etc/group"
        );
    }

    // 2. Oversized `/etc/passwd` (> 4 MiB) is rejected when WORKDIR resolves a named USER.
    let mut huge_ov = ImageOverlay::new();
    huge_ov
        .write_file("/etc/passwd", vec![b'a'; 4 * 1024 * 1024 + 1])
        .unwrap();
    let huge_base = apply_overlay_to_image(&mem, None, &huge_ov, &opts)
        .unwrap()
        .image_id;
    let mut ctx2_ov = ImageOverlay::new();
    ctx2_ov
        .write_file("/Dockerfile", b"FROM base:1\nUSER alice\nWORKDIR /work\n")
        .unwrap();
    let ctx2_id = apply_overlay_to_image(&mem, None, &ctx2_ov, &opts)
        .unwrap()
        .image_id;
    let err = ImageBuildExecutor::new(&mem)
        .execute_spec(&ImageBuildSpec::new(ctx2_id).with_stage_base_blob("base:1", huge_base))
        .expect_err("oversized /etc/passwd must be rejected");
    assert!(matches!(err, ImageError::BuildPlan(_)), "{err:?}");
}

#[test]
fn builder_stage_run_cached_with_step_store_and_gc_closure_safe() {
    let tmp = TempDir::new("builder-step-cache");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena");
    let shared: Arc<LocalDirStore> = arena.shared_store();
    let family_id = FamilyId(0xB01D_0042);
    let step_overlay = arena.overlay_store(family_id).expect("overlay store");
    let opts = IngestOptions::default().with_blob_cap(2 * 1024 * 1024);

    let base_img = ingest_single_binary(
        shared.as_ref(),
        "/bin/sh",
        b"sh",
        ImageConfig::default(),
        &opts,
    )
    .expect("base img");

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("src")).unwrap();
    let df_v1 = "\
FROM base:1 AS builder
WORKDIR /src
COPY src/input.txt /src/input.txt
RUN heavy-build

FROM scratch
COPY --from=builder /out/app /bin/app
ENTRYPOINT [\"/bin/app\"]
";
    fs::write(ctx_dir.join("Dockerfile"), df_v1).unwrap();
    fs::write(ctx_dir.join("src/input.txt"), b"seed-input-v1").unwrap();
    let ctx1 = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx1");
    let spec1 =
        ImageBuildSpec::new(ctx1.image_id).with_stage_base_blob("base:1", base_img.image_id);

    // Build 1: builder-stage RUN executes once.
    let runner1 = MockBuildRunner::new();
    let res1 = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay.as_ref())
        .with_step_runner(&runner1)
        .with_ingest_options(opts.clone())
        .execute_spec(&spec1)
        .expect("build 1");
    assert_eq!(runner1.count(), 1, "build 1 must run builder RUN once");
    let step_idx1 = res1
        .step_build_index_id
        .expect("step_store build must emit step_build_index_id");
    assert!(
        shared.head(&step_idx1).unwrap().is_none(),
        "step_build_index_id must live only in step_store, never in shared_store"
    );

    // Rebuild 2 (identical Dockerfile, same step_store, warm step_build_index_id):
    // builder-stage RUN hits the step cache and runs 0 times!
    let runner2 = MockBuildRunner::new();
    let spec2 = ImageBuildSpec::new(ctx1.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_cache_index(step_idx1);
    let res2 = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay.as_ref())
        .with_step_runner(&runner2)
        .with_ingest_options(opts.clone())
        .execute_spec(&spec2)
        .expect("rebuild 2");
    assert_eq!(
        runner2.count(),
        0,
        "rebuild 2 must hit builder-stage RUN cache (0 StepRunner invocations)"
    );
    assert_eq!(res2.cache_hits, 5);
    assert_eq!(res2.cache_misses, 0);
    assert_eq!(res2.final_image_id, res1.final_image_id);

    // Rebuild 3 (target stage ENTRYPOINT changed, builder stage unchanged):
    // builder-stage RUN STILL hits cache (0 invocations), only target ENTRYPOINT re-runs!
    let df_v2 = df_v1.replace("[\"/bin/app\"]", "[\"/bin/app\", \"--fast\"]");
    fs::write(ctx_dir.join("Dockerfile"), df_v2).unwrap();
    let ctx2 = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx2");
    let runner3 = MockBuildRunner::new();
    let spec3 = ImageBuildSpec::new(ctx2.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_cache_index(res2.step_build_index_id.unwrap());
    let res3 = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay.as_ref())
        .with_step_runner(&runner3)
        .with_ingest_options(opts)
        .execute_spec(&spec3)
        .expect("rebuild 3");
    assert_eq!(
        runner3.count(),
        0,
        "rebuild 3 must still hit builder-stage RUN cache"
    );
    assert_eq!(res3.cache_hits, 4);
    assert_eq!(res3.cache_misses, 1);

    // Purge the family arena in O(1) and verify global GC closure safety for every shared
    // BuildIndex and the final image.
    arena.delete_family_prefix(family_id).expect("purge family");
    assert_closure_resident(shared.as_ref(), &res1.build_index_id);
    assert_closure_resident(shared.as_ref(), &res2.build_index_id);
    assert_closure_resident(shared.as_ref(), &res3.build_index_id);
    let final_reader = ImageReader::load(shared.as_ref(), &res3.final_image_id)
        .expect("final image self-contained in shared store");
    assert_eq!(final_reader.config().entrypoint, vec!["/bin/app", "--fast"]);
}

#[test]
fn add_streaming_archive_extraction_budgets_and_collisions() {
    use std::io::Write as _;

    let gzip = |bytes: &[u8]| {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    };

    let build_with_budgets =
        |mem: &MemoryStore, df: &str, files: &[(&str, &[u8])], budgets: AddArchiveBudgets| {
            let mut ctx_ov = ImageOverlay::new();
            ctx_ov.write_file("/Dockerfile", df.as_bytes()).unwrap();
            for (p, data) in files {
                ctx_ov.write_file(p, data.to_vec()).unwrap();
            }
            let ctx_id = apply_overlay_to_image(mem, None, &ctx_ov, &IngestOptions::default())
                .unwrap()
                .image_id;
            ImageBuildExecutor::new(mem)
                .with_add_archive_budgets(budgets)
                .execute_spec(&ImageBuildSpec::new(ctx_id))
                .map(|res| ImageReader::load(mem, &res.final_image_id).unwrap())
        };

    let mem = MemoryStore::new();

    // 1. Streaming extraction of tar + tar.gz including large (>64 KiB) file, symlink, hardlink,
    //    `--chown`, `--chmod`, and destination without trailing slash.
    let big_payload = vec![0x5Au8; 96 * 1024];
    let rich_tar = {
        let mut b = tar::Builder::new(Vec::new());
        let mut h_file = tar::Header::new_gnu();
        h_file.set_size(big_payload.len() as u64);
        h_file.set_mode(0o644);
        h_file.set_uid(0);
        h_file.set_gid(0);
        h_file.set_mtime(1_700_000_000);
        h_file.set_cksum();
        b.append_data(&mut h_file, "./sub/big.bin", big_payload.as_slice())
            .unwrap();

        let mut h_link = tar::Header::new_gnu();
        h_link.set_entry_type(tar::EntryType::Link);
        h_link.set_size(0);
        h_link.set_cksum();
        b.append_link(&mut h_link, "./sub/hard.bin", "./sub/big.bin")
            .unwrap();

        let mut h_sym = tar::Header::new_gnu();
        h_sym.set_entry_type(tar::EntryType::Symlink);
        h_sym.set_size(0);
        h_sym.set_cksum();
        b.append_link(&mut h_sym, "./sub/sym.bin", "big.bin")
            .unwrap();

        b.into_inner().unwrap()
    };
    let rich_tgz = gzip(&rich_tar);

    let r = build_with_budgets(
        &mem,
        "FROM scratch\nADD --chown=1000:1001 --chmod=0640 pkg.tar.gz /dest\n",
        &[("/pkg.tar.gz", &rich_tgz)],
        AddArchiveBudgets::default(),
    )
    .expect("streaming tar.gz unpack");
    assert_eq!(read_path(&r, &mem, "/dest/sub/big.bin"), big_payload);
    assert_eq!(read_path(&r, &mem, "/dest/sub/hard.bin"), big_payload);
    assert_eq!(
        r.resolve_path("/dest/sub/big.bin").unwrap(),
        r.resolve_path("/dest/sub/hard.bin").unwrap(),
        "hardlink inside unpacked tar must share inode"
    );
    let sym_ino = r
        .resolve_path_follow("/dest/sub/sym.bin", false)
        .unwrap()
        .unwrap();
    assert_eq!(r.readlink(sym_ino).unwrap(), b"big.bin");
    let big_attr = attr(&r, "/dest/sub/big.bin");
    assert_eq!((big_attr.uid, big_attr.gid), (1000, 1001));
    assert_eq!(big_attr.mode, 0o640);

    // 2. Budget enforcement: max_entries, max_decompressed_bytes (gzip bomb),
    //    max_extracted_bytes, max_path_bytes, max_name_bytes, and `..` traversal.
    let multi_tar = tar_bytes(&[("a.txt", b"a"), ("b.txt", b"b"), ("c.txt", b"c")]);
    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar /out/\n",
        &[("/a.tar", &multi_tar)],
        AddArchiveBudgets {
            max_entries: 2,
            ..AddArchiveBudgets::default()
        },
    )
    .expect_err("max_entries must reject");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // Gzip bomb: 256 KiB of zeroes compresses tiny, exceeds 32 KiB decompressed limit.
    let bomb_tar = tar_bytes(&[("zeros.bin", &vec![0u8; 256 * 1024])]);
    let bomb_tgz = gzip(&bomb_tar);
    assert!(bomb_tgz.len() < 4096);
    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD bomb.tgz /out/\n",
        &[("/bomb.tgz", &bomb_tgz)],
        AddArchiveBudgets {
            max_decompressed_bytes: 32 * 1024,
            ..AddArchiveBudgets::default()
        },
    )
    .expect_err("gzip bomb must be rejected by max_decompressed_bytes");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar /out/\n",
        &[("/a.tar", &tar_bytes(&[("big.txt", &[b'x'; 2048])]))],
        AddArchiveBudgets {
            max_extracted_bytes: 1024,
            ..AddArchiveBudgets::default()
        },
    )
    .expect_err("max_extracted_bytes must reject");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar /out/\n",
        &[("/a.tar", &tar_bytes(&[("long_component_name.txt", b"x")]))],
        AddArchiveBudgets {
            max_name_bytes: 8,
            ..AddArchiveBudgets::default()
        },
    )
    .expect_err("max_name_bytes must reject");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar /out/\n",
        &[("/a.tar", &tar_bytes(&[("a/b/c/d.txt", b"x")]))],
        AddArchiveBudgets {
            max_path_bytes: 10,
            ..AddArchiveBudgets::default()
        },
    )
    .expect_err("max_path_bytes must reject");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // Path traversal `..` in entry path (crafted raw tar header since tar::Builder blocks `..`).
    let mut raw_escape_tar = tar_bytes(&[("aa/escape.txt", b"pwn")]);
    raw_escape_tar[0..2].copy_from_slice(b"..");
    // Recompute tar header checksum at bytes 148..156.
    raw_escape_tar[148..156].fill(b' ');
    let cksum: u32 = raw_escape_tar[..512].iter().map(|&b| u32::from(b)).sum();
    let cksum_str = format!("{cksum:06o}\0 ");
    raw_escape_tar[148..156].copy_from_slice(cksum_str.as_bytes());
    let err = build_with_budgets(
        &mem,
        "FROM scratch\nADD esc.tar /out/\n",
        &[("/esc.tar", &raw_escape_tar)],
        AddArchiveBudgets::default(),
    )
    .expect_err("path traversal '..' must be rejected");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // 3. Named ADD archive collision & deterministic source ordering:
    //    `a.tar` unpacks `from_tar.txt` and `shared.txt` ("tar"); `dir/` contains `dir/a.tar`
    //    ("plain-dir-file") and `dir/shared.txt` ("dir").
    let archive_a = tar_bytes(&[("from_tar.txt", b"from-tar"), ("shared.txt", b"tar")]);
    let collision_files: [(&str, &[u8]); 4] = [
        ("/a.tar", &archive_a),
        ("/dir/a.tar", b"plain-dir-file"),
        ("/dir/shared.txt", b"dir"),
        ("/other/a.tar", b"plain-other-file"),
    ];

    // `ADD a.tar dir/ /out/`: `a.tar` unpacks first (NOT silently replaced by `dir/a.tar`),
    // then `dir/` writes `/out/a.tar` and overwrites `/out/shared.txt`.
    let r_first = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar dir/ /out/\n",
        &collision_files,
        AddArchiveBudgets::default(),
    )
    .expect("ADD a.tar dir/ /out/");
    assert_eq!(read_path(&r_first, &mem, "/out/from_tar.txt"), b"from-tar");
    assert_eq!(read_path(&r_first, &mem, "/out/a.tar"), b"plain-dir-file");
    assert_eq!(read_path(&r_first, &mem, "/out/shared.txt"), b"dir");

    // `ADD dir/ a.tar /out/`: `dir/` copies first, then `a.tar` unpacks and overwrites
    // `/out/shared.txt` while `/out/a.tar` remains.
    let r_second = build_with_budgets(
        &mem,
        "FROM scratch\nADD dir/ a.tar /out/\n",
        &collision_files,
        AddArchiveBudgets::default(),
    )
    .expect("ADD dir/ a.tar /out/");
    assert_eq!(read_path(&r_second, &mem, "/out/from_tar.txt"), b"from-tar");
    assert_eq!(read_path(&r_second, &mem, "/out/a.tar"), b"plain-dir-file");
    assert_eq!(read_path(&r_second, &mem, "/out/shared.txt"), b"tar");

    // `ADD a.tar other/a.tar /out/`: named archive `a.tar` unpacks AND plain `other/a.tar` is
    // copied to `/out/a.tar`.
    let r_named_pair = build_with_budgets(
        &mem,
        "FROM scratch\nADD a.tar other/a.tar /out/\n",
        &collision_files,
        AddArchiveBudgets::default(),
    )
    .expect("ADD a.tar other/a.tar /out/");
    assert_eq!(
        read_path(&r_named_pair, &mem, "/out/from_tar.txt"),
        b"from-tar"
    );
    assert_eq!(
        read_path(&r_named_pair, &mem, "/out/a.tar"),
        b"plain-other-file"
    );
}

#[test]
fn add_archive_rejects_symlink_traversal_and_hardlink_escape() {
    let mem = MemoryStore::new();
    let opts = IngestOptions::default();

    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/etc/passwd", b"root:x:0:0::/root:/bin/sh\n".to_vec())
        .unwrap();
    base_ov.symlink("/out/pre_escape", "/etc").unwrap();
    let base_id = apply_overlay_to_image(&mem, None, &base_ov, &opts)
        .unwrap()
        .image_id;

    let run_add = |tar_data: &[u8]| {
        let mut ctx_ov = ImageOverlay::new();
        ctx_ov
            .write_file("/Dockerfile", b"FROM base:1\nADD evil.tar /out/\n")
            .unwrap();
        ctx_ov.write_file("/evil.tar", tar_data.to_vec()).unwrap();
        let ctx_id = apply_overlay_to_image(&mem, None, &ctx_ov, &opts)
            .unwrap()
            .image_id;
        let spec = ImageBuildSpec::new(ctx_id).with_stage_base_blob("base:1", base_id);
        ImageBuildExecutor::new(&mem).execute_spec(&spec)
    };

    // (a) Archive symlink `escape -> /etc` followed by regular file `escape/pwned`.
    let sym_then_file = {
        let mut b = tar::Builder::new(Vec::new());
        let mut h_sym = tar::Header::new_gnu();
        h_sym.set_entry_type(tar::EntryType::Symlink);
        h_sym.set_size(0);
        h_sym.set_cksum();
        b.append_link(&mut h_sym, "escape", "/etc").unwrap();

        let mut h_file = tar::Header::new_gnu();
        h_file.set_size(3);
        h_file.set_mode(0o644);
        h_file.set_cksum();
        b.append_data(&mut h_file, "escape/pwned", &b"pwn"[..])
            .unwrap();
        b.into_inner().unwrap()
    };
    let err = run_add(&sym_then_file)
        .expect_err("tar writing through archive-created symlink must be rejected");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // (b) Archive symlink `escape -> /etc` followed by hardlink targeting `escape/passwd`.
    let sym_then_hardlink = {
        let mut b = tar::Builder::new(Vec::new());
        let mut h_sym = tar::Header::new_gnu();
        h_sym.set_entry_type(tar::EntryType::Symlink);
        h_sym.set_size(0);
        h_sym.set_cksum();
        b.append_link(&mut h_sym, "escape", "/etc").unwrap();

        let mut h_link = tar::Header::new_gnu();
        h_link.set_entry_type(tar::EntryType::Link);
        h_link.set_size(0);
        h_link.set_cksum();
        b.append_link(&mut h_link, "stolen", "escape/passwd")
            .unwrap();
        b.into_inner().unwrap()
    };
    let err = run_add(&sym_then_hardlink)
        .expect_err("tar hardlinking through archive-created symlink must be rejected");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // (c) Hardlink-to-symlink chain: `escape -> /etc`, hardlink `alias -> escape`, then `alias/pwned`.
    let hardlink_symlink_chain = {
        let mut b = tar::Builder::new(Vec::new());
        let mut h_sym = tar::Header::new_gnu();
        h_sym.set_entry_type(tar::EntryType::Symlink);
        h_sym.set_size(0);
        h_sym.set_cksum();
        b.append_link(&mut h_sym, "escape", "/etc").unwrap();

        let mut h_link = tar::Header::new_gnu();
        h_link.set_entry_type(tar::EntryType::Link);
        h_link.set_size(0);
        h_link.set_cksum();
        b.append_link(&mut h_link, "alias", "escape").unwrap();

        let mut h_file = tar::Header::new_gnu();
        h_file.set_size(3);
        h_file.set_mode(0o644);
        h_file.set_cksum();
        b.append_data(&mut h_file, "alias/pwned", &b"pwn"[..])
            .unwrap();
        b.into_inner().unwrap()
    };
    let err = run_add(&hardlink_symlink_chain)
        .expect_err("tar traversing hardlinked symlink alias must be rejected");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");

    // (d) Traversing a pre-existing symlink under `dest_root` in the base image.
    let pre_existing_escape = tar_bytes(&[("pre_escape/pwned", b"pwn")]);
    let err = run_add(&pre_existing_escape)
        .expect_err("tar writing through pre-existing symlink below dest_root must be rejected");
    assert!(matches!(err, ImageError::InvalidArchive(_)), "{err:?}");
}

#[test]
fn purged_step_build_index_falls_back_to_cold_cache_miss() {
    let tmp = TempDir::new("purged-step-cache-index");
    let arena = FamilyArenaStore::open(tmp.path().join("arena")).expect("open arena");
    let shared: Arc<LocalDirStore> = arena.shared_store();
    let family_id = FamilyId(0xB01D_0099);
    let step_overlay1 = arena.overlay_store(family_id).expect("overlay store 1");
    let opts = IngestOptions::default().with_blob_cap(2 * 1024 * 1024);

    let base_img = ingest_single_binary(
        shared.as_ref(),
        "/bin/sh",
        b"sh",
        ImageConfig::default(),
        &opts,
    )
    .expect("base img");

    let ctx_dir = tmp.path().join("ctx");
    fs::create_dir_all(ctx_dir.join("src")).unwrap();
    let df = "\
FROM base:1 AS builder
WORKDIR /src
COPY src/input.txt /src/input.txt
RUN heavy-build

FROM scratch
COPY --from=builder /out/app /bin/app
";
    fs::write(ctx_dir.join("Dockerfile"), df).unwrap();
    fs::write(ctx_dir.join("src/input.txt"), b"seed-input").unwrap();
    let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx");

    // Build 1: populates `step_build_index_id` in the ephemeral family store.
    let runner1 = MockBuildRunner::new();
    let spec1 = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:1", base_img.image_id);
    let res1 = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay1.as_ref())
        .with_step_runner(&runner1)
        .with_ingest_options(opts.clone())
        .execute_spec(&spec1)
        .expect("build 1");
    assert_eq!(runner1.count(), 1);
    let step_idx1 = res1
        .step_build_index_id
        .expect("step_store build must emit step_build_index_id");

    // Purge the family prefix, removing `step_idx1` and all family-only step snapshots.
    arena.delete_family_prefix(family_id).expect("purge family");
    assert!(shared.head(&step_idx1).unwrap().is_none());

    // Build 2 with the now-purged `step_idx1`: must degrade cleanly to a cold cache miss rather
    // than failing with `BlobError::NotFound`.
    let step_overlay2 = arena.overlay_store(family_id).expect("overlay store 2");
    let runner2 = MockBuildRunner::new();
    let spec2 = ImageBuildSpec::new(ctx.image_id)
        .with_stage_base_blob("base:1", base_img.image_id)
        .with_cache_index(step_idx1);
    let res2 = ImageBuildExecutor::new(shared.as_ref())
        .with_step_store(step_overlay2.as_ref())
        .with_step_runner(&runner2)
        .with_ingest_options(opts)
        .execute_spec(&spec2)
        .expect("rebuild after family purge must succeed via cache miss");
    assert_eq!(runner2.count(), 1, "purged cache must re-execute RUN step");
    assert_eq!(res2.cache_hits, 0);
    assert_eq!(res2.final_image_id, res1.final_image_id);
}

#[test]
fn workdir_rejects_dangling_symlink_without_clobbering() {
    let mem = MemoryStore::new();
    let opts = IngestOptions::default();

    let mut base_ov = ImageOverlay::new();
    base_ov.symlink("/app", "/nonexistent").unwrap();
    base_ov
        .mkdir("/real_dir", OverlayNodeMeta::default_dir())
        .unwrap();
    base_ov.symlink("/good", "/real_dir").unwrap();
    let base_id = apply_overlay_to_image(&mem, None, &base_ov, &opts)
        .unwrap()
        .image_id;

    // 1. `WORKDIR /app/sub` and `WORKDIR /app` must error instead of clobbering `/app -> /nonexistent`.
    for df in [
        "FROM base:1\nWORKDIR /app/sub\n",
        "FROM base:1\nWORKDIR /app\n",
    ] {
        let mut ctx_ov = ImageOverlay::new();
        ctx_ov.write_file("/Dockerfile", df.as_bytes()).unwrap();
        let ctx_id = apply_overlay_to_image(&mem, None, &ctx_ov, &opts)
            .unwrap()
            .image_id;
        let spec = ImageBuildSpec::new(ctx_id).with_stage_base_blob("base:1", base_id);
        let err = ImageBuildExecutor::new(&mem)
            .execute_spec(&spec)
            .expect_err("WORKDIR through dangling symlink must fail");
        assert!(matches!(err, ImageError::BuildPlan(_)), "{err:?}");
    }

    // 2. `WORKDIR /good/sub` through a symlink pointing to an existing directory succeeds and
    //    preserves the symlink `/good -> /real_dir`.
    let mut ctx_ok = ImageOverlay::new();
    ctx_ok
        .write_file(
            "/Dockerfile",
            b"FROM base:1\nUSER 1000:1001\nWORKDIR /good/sub\n",
        )
        .unwrap();
    let ctx_ok_id = apply_overlay_to_image(&mem, None, &ctx_ok, &opts)
        .unwrap()
        .image_id;
    let res = ImageBuildExecutor::new(&mem)
        .execute_spec(&ImageBuildSpec::new(ctx_ok_id).with_stage_base_blob("base:1", base_id))
        .expect("WORKDIR through valid dir symlink should succeed");
    let r = ImageReader::load(&mem, &res.final_image_id).unwrap();
    let good_ino = r.resolve_path_follow("/good", false).unwrap().unwrap();
    assert_eq!(r.getattr(good_ino).unwrap().kind, InodeKind::Symlink);
    assert_eq!(r.readlink(good_ino).unwrap(), b"/real_dir");
    let sub_attr = attr(&r, "/real_dir/sub");
    assert_eq!((sub_attr.uid, sub_attr.gid), (1000, 1001));
}

#[test]
fn overlay_many_small_patches_scaling_buffered_and_base_extents() {
    use std::time::{Duration, Instant};

    const FILE_LEN: usize = 16 * 1024 * 1024;
    const BLOB_CAP: usize = 2 * 1024 * 1024;
    const PATCH_COUNT: usize = 1_000;
    const PATCH_LEN: usize = 4096;
    const STRIDE: usize = 8192; // covers [0, 8 MiB), leaving [8 MiB, 16 MiB) untouched

    let opts = IngestOptions::default().with_blob_cap(BLOB_CAP);
    let base_bytes = deterministic_bytes(FILE_LEN, 0x42);

    let mut expected = base_bytes.clone();
    let mut patch_payloads: Vec<(u64, Vec<u8>)> = Vec::with_capacity(PATCH_COUNT);
    for i in 0..PATCH_COUNT {
        let off = i * STRIDE;
        let payload = deterministic_bytes(PATCH_LEN, (i & 0xFF) as u8 ^ 0xA5);
        expected[off..off + PATCH_LEN].copy_from_slice(&payload);
        patch_payloads.push((off as u64, payload));
    }

    // (a) 1,000 small patches into a large buffered `NewBytes` write (16 MiB).
    let mem_a = MemoryStore::new();
    let mut ov_a = ImageOverlay::new();
    ov_a.write_file("/buffered.bin", base_bytes.clone())
        .unwrap();
    for (off, payload) in &patch_payloads {
        ov_a.patch_file_extents(
            "/buffered.bin",
            FILE_LEN as u64,
            vec![OverlayExtentPatch::bytes(*off, payload.clone())],
        )
        .unwrap();
    }

    let t0 = Instant::now();
    let res_a =
        apply_overlay_to_image(&mem_a, None, &ov_a, &opts).expect("commit buffered overlay");
    let elapsed_a = t0.elapsed();
    assert!(
        elapsed_a < Duration::from_secs(15),
        "1,000 small patches into 16 MiB buffered write took {elapsed_a:?} (regression to O(N*size) copying?)"
    );
    let ino_a = res_a.reader.resolve_path("/buffered.bin").unwrap().unwrap();
    assert_eq!(res_a.reader.read_file(&mem_a, ino_a).unwrap(), expected);

    // (b) 1,000 small patches into a large base-extent file (16 MiB = 8 x 2 MiB extents).
    let mem_b = MemoryStore::new();
    let mut base_ov = ImageOverlay::new();
    base_ov.write_file("/base.bin", base_bytes).unwrap();
    let base_commit =
        apply_overlay_to_image(&mem_b, None, &base_ov, &opts).expect("commit base image");
    let base_ino = base_commit
        .reader
        .resolve_path("/base.bin")
        .unwrap()
        .unwrap();
    let base_exts = base_commit.reader.file_extents(base_ino).unwrap();
    assert_eq!(base_exts.len(), FILE_LEN / BLOB_CAP);

    let mut ov_b = ImageOverlay::new();
    for (off, payload) in &patch_payloads {
        ov_b.patch_file_extents(
            "/base.bin",
            FILE_LEN as u64,
            vec![OverlayExtentPatch::bytes(*off, payload.clone())],
        )
        .unwrap();
    }

    let t1 = Instant::now();
    let res_b = apply_overlay_to_image(&mem_b, Some(&base_commit.reader), &ov_b, &opts)
        .expect("commit base-extent overlay");
    let elapsed_b = t1.elapsed();
    assert!(
        elapsed_b < Duration::from_secs(15),
        "1,000 small patches into 16 MiB base-extent file took {elapsed_b:?}"
    );

    // Only the 1,000 patched 4 KiB slices (4 MiB) are written; untouched base extents are reused.
    assert!(
        res_b.data_bytes_written <= (PATCH_COUNT * PATCH_LEN) as u64,
        "expected <= {} newly written bytes, got {}",
        PATCH_COUNT * PATCH_LEN,
        res_b.data_bytes_written
    );
    assert!(
        res_b.reused_base_extents >= PATCH_COUNT + 4,
        "expected >= {} reused base extents (interleaved slices + 4 untouched tail extents), got {}",
        PATCH_COUNT + 4,
        res_b.reused_base_extents
    );

    let ino_b = res_b.reader.resolve_path("/base.bin").unwrap().unwrap();
    let new_exts = res_b.reader.file_extents(ino_b).unwrap();
    // The 4 untouched trailing 2 MiB extents (8..16 MiB) must reuse their exact base BlobIds.
    let tail_exts = &new_exts[new_exts.len() - 4..];
    for (got, want) in tail_exts.iter().zip(&base_exts[4..]) {
        assert_eq!(got, want, "untouched tail extent must be reused verbatim");
    }
    assert_eq!(res_b.reader.read_file(&mem_b, ino_b).unwrap(), expected);
}

#[test]
fn copy_and_add_cache_key_sensitivity_and_mtime_invariance() {
    let mem = MemoryStore::new();
    let opts = IngestOptions::default();
    let plat = TargetPlatform::host_linux();

    let base_dir_meta = OverlayNodeMeta {
        mode: 0o755,
        uid: 0,
        gid: 0,
        mtime_sec: 1_700_000_000,
        mtime_nsec: 111_000,
    };
    let sub_dir_meta = OverlayNodeMeta {
        mode: 0o755,
        uid: 0,
        gid: 0,
        mtime_sec: 1_700_000_001,
        mtime_nsec: 222_000,
    };
    let file_meta = OverlayNodeMeta {
        mode: 0o644,
        uid: 100,
        gid: 200,
        mtime_sec: 1_700_000_002,
        mtime_nsec: 333_000,
    };
    let link_meta = OverlayNodeMeta {
        mode: 0o777,
        uid: 0,
        gid: 0,
        mtime_sec: 1_700_000_003,
        mtime_nsec: 444_000,
    };

    let make_base = || {
        let mut ov = ImageOverlay::new();
        ov.mkdir("/src", base_dir_meta).unwrap();
        ov.mkdir("/src/sub", sub_dir_meta).unwrap();
        ov.write_file_with_meta("/src/file.txt", file_meta, b"hello".to_vec())
            .unwrap();
        ov.symlink_with_meta("/src/link", link_meta, b"file.txt".to_vec())
            .unwrap();
        ov
    };

    type Mutation = (&'static str, bool, Box<dyn Fn(&mut ImageOverlay)>);
    let cases: Vec<Mutation> = vec![
        // Cases that MUST produce a DIFFERENT cache key (`expect_same = false`).
        (
            "content-1-byte",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta("/src/file.txt", file_meta, b"hellO".to_vec())
                    .unwrap();
            }),
        ),
        (
            "file-size",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta("/src/file.txt", file_meta, b"hello!".to_vec())
                    .unwrap();
            }),
        ),
        (
            "mode",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta(
                    "/src/file.txt",
                    OverlayNodeMeta {
                        mode: 0o755,
                        ..file_meta
                    },
                    b"hello".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "dir-mode",
            false,
            Box::new(move |ov| {
                ov.patch_metadata(
                    "/src/sub",
                    OverlayMetadataPatch {
                        mode: Some(0o700),
                        ..OverlayMetadataPatch::default()
                    },
                )
                .unwrap();
            }),
        ),
        (
            "uid",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta(
                    "/src/file.txt",
                    OverlayNodeMeta {
                        uid: 101,
                        ..file_meta
                    },
                    b"hello".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "gid",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta(
                    "/src/file.txt",
                    OverlayNodeMeta {
                        gid: 201,
                        ..file_meta
                    },
                    b"hello".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "symlink-target",
            false,
            Box::new(move |ov| {
                ov.symlink_with_meta("/src/link", link_meta, b"other.txt".to_vec())
                    .unwrap();
            }),
        ),
        (
            "file-added",
            false,
            Box::new(move |ov| {
                ov.write_file_with_meta("/src/extra.txt", file_meta, b"extra".to_vec())
                    .unwrap();
            }),
        ),
        (
            "file-removed",
            false,
            Box::new(|ov| {
                ov.whiteout("/src/file.txt").unwrap();
            }),
        ),
        (
            "file-renamed",
            false,
            Box::new(move |ov| {
                ov.whiteout("/src/file.txt").unwrap();
                ov.write_file_with_meta("/src/renamed.txt", file_meta, b"hello".to_vec())
                    .unwrap();
            }),
        ),
        // Mtime-only mutations MUST produce the EXACT SAME cache key (`expect_same = true`).
        (
            "file-mtime-sec",
            true,
            Box::new(move |ov| {
                ov.write_file_with_meta(
                    "/src/file.txt",
                    OverlayNodeMeta {
                        mtime_sec: 1_800_000_000,
                        ..file_meta
                    },
                    b"hello".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "file-mtime-nsec",
            true,
            Box::new(move |ov| {
                ov.write_file_with_meta(
                    "/src/file.txt",
                    OverlayNodeMeta {
                        mtime_nsec: 999_999_999,
                        ..file_meta
                    },
                    b"hello".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "dir-mtime-sec",
            true,
            Box::new(move |ov| {
                ov.patch_metadata(
                    "/src/sub",
                    OverlayMetadataPatch {
                        mtime_sec: Some(1_800_000_000),
                        ..OverlayMetadataPatch::default()
                    },
                )
                .unwrap();
            }),
        ),
        (
            "dir-mtime-nsec",
            true,
            Box::new(move |ov| {
                ov.patch_metadata(
                    "/src/sub",
                    OverlayMetadataPatch {
                        mtime_nsec: Some(888_888_888),
                        ..OverlayMetadataPatch::default()
                    },
                )
                .unwrap();
            }),
        ),
        (
            "symlink-mtime-sec",
            true,
            Box::new(move |ov| {
                ov.symlink_with_meta(
                    "/src/link",
                    OverlayNodeMeta {
                        mtime_sec: 1_800_000_000,
                        ..link_meta
                    },
                    b"file.txt".to_vec(),
                )
                .unwrap();
            }),
        ),
        (
            "symlink-mtime-nsec",
            true,
            Box::new(move |ov| {
                ov.symlink_with_meta(
                    "/src/link",
                    OverlayNodeMeta {
                        mtime_nsec: 777_777_777,
                        ..link_meta
                    },
                    b"file.txt".to_vec(),
                )
                .unwrap();
            }),
        ),
    ];

    let base_img = apply_overlay_to_image(&mem, None, &make_base(), &opts).unwrap();
    let df = Dockerfile::parse("FROM scratch\nCOPY src /app/\nADD src /app/\n").unwrap();
    let plan = BuildPlan::compile(&df, &BuildOptions::default()).unwrap();

    for (label, step) in [
        ("COPY", &plan.stages[0].steps[0]),
        ("ADD", &plan.stages[0].steps[1]),
    ] {
        let base_key = compute_step_cache_key(
            &StepParent::Scratch,
            &plat,
            step,
            Some(CopySourceFs {
                reader: &base_img.reader,
                store: &mem,
            }),
        )
        .unwrap();

        for (name, expect_same, mutate) in &cases {
            let mut ov = ImageOverlay::new();
            mutate(&mut ov);
            let mutated = apply_overlay_to_image(&mem, Some(&base_img.reader), &ov, &opts).unwrap();
            let key = compute_step_cache_key(
                &StepParent::Scratch,
                &plat,
                step,
                Some(CopySourceFs {
                    reader: &mutated.reader,
                    store: &mem,
                }),
            )
            .unwrap();
            if *expect_same {
                assert_eq!(
                    key, base_key,
                    "{label} case {name:?} (mtime-only) must keep the SAME cache key"
                );
            } else {
                assert_ne!(
                    key, base_key,
                    "{label} case {name:?} must produce a DIFFERENT cache key"
                );
            }
        }
    }
}

#[test]
fn fresh_checkout_different_mtimes_hits_cache_end_to_end() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new("fresh-checkout");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");
    let dir_a = tmp.path().join("checkout-a");
    let dir_b = tmp.path().join("checkout-b");

    let dockerfile = "FROM scratch\nCOPY . /app\nRUN build-step\n";
    let mtime_a_sec = 1_700_000_100i64;
    let mtime_b_sec = 1_750_000_200i64;
    let mtime_b_mod_sec = 1_760_000_300i64;

    let set_file_mtime = |path: &Path, sec: i64| {
        let ts = UNIX_EPOCH + Duration::from_secs(sec as u64);
        File::options()
            .write(true)
            .open(path)
            .expect("open file for set_times")
            .set_times(FileTimes::new().set_modified(ts))
            .expect("set file mtime");
    };
    let set_dir_mtime = |path: &Path, sec: i64| {
        let ts = UNIX_EPOCH + Duration::from_secs(sec as u64);
        File::open(path)
            .expect("open dir for set_times")
            .set_times(FileTimes::new().set_modified(ts))
            .expect("set dir mtime");
    };

    let populate = |root: &Path, sec: i64| {
        fs::create_dir_all(root.join("sub")).expect("mkdir sub");
        let df_path = root.join("Dockerfile");
        let hello_path = root.join("hello.txt");
        let data_path = root.join("sub/data.txt");
        fs::write(&df_path, dockerfile).expect("write Dockerfile");
        fs::write(&hello_path, b"hello world\n").expect("write hello.txt");
        fs::write(&data_path, b"nested content\n").expect("write sub/data.txt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&df_path, &hello_path, &data_path] {
                fs::set_permissions(f, fs::Permissions::from_mode(0o644)).unwrap();
            }
            for d in [root.join("sub"), root.to_path_buf()] {
                fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        set_file_mtime(&df_path, sec);
        set_file_mtime(&hello_path, sec);
        set_file_mtime(&data_path, sec);
        // Set directory mtimes after writing children so child creation does not overwrite them.
        set_dir_mtime(&root.join("sub"), sec);
        set_dir_mtime(root, sec);
    };

    populate(&dir_a, mtime_a_sec);
    populate(&dir_b, mtime_b_sec);

    struct CountingBuildRunner {
        runs: AtomicUsize,
    }
    impl StepRunner for CountingBuildRunner {
        fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let ino = ctx
                .base_reader
                .resolve_path("/app/hello.txt")?
                .expect("/app/hello.txt present before RUN");
            let hello = ctx.base_reader.read_file(ctx.store, ino)?;
            let mut ov = ImageOverlay::new();
            ov.write_file("/app/built.txt", hello)?;
            Ok(RunStepOutput::Overlay(ov))
        }
    }

    let opts = IngestOptions::default();
    let ctx_a = ingest_build_context(&store, &dir_a, &opts).expect("ingest checkout A");
    let ctx_b = ingest_build_context(&store, &dir_b, &opts).expect("ingest checkout B");
    assert_ne!(
        ctx_a.image_id, ctx_b.image_id,
        "context images preserve host mtimes and must have distinct BlobIds"
    );

    // 1. Cold build from checkout A.
    let runner_a = CountingBuildRunner {
        runs: AtomicUsize::new(0),
    };
    let res_a = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner_a)
        .execute_spec(&ImageBuildSpec::new(ctx_a.image_id))
        .expect("build A");
    assert_eq!(runner_a.runs.load(Ordering::SeqCst), 1);
    assert_eq!(res_a.cache_hits, 0);
    assert_eq!(res_a.cache_misses, 2);
    let img_a = ImageReader::load(&store, &res_a.final_image_id).unwrap();
    assert_eq!(attr(&img_a, "/app/hello.txt").mtime_sec, mtime_a_sec);
    assert_eq!(attr(&img_a, "/app/sub/data.txt").mtime_sec, mtime_a_sec);
    assert_eq!(attr(&img_a, "/app/sub").mtime_sec, mtime_a_sec);

    // 2. Warm build from fresh checkout B (same files, different mtimes on every file & dir).
    let runner_b = CountingBuildRunner {
        runs: AtomicUsize::new(0),
    };
    let spec_b = ImageBuildSpec::new(ctx_b.image_id).with_cache_index(res_a.build_index_id);
    let res_b = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner_b)
        .execute_spec(&spec_b)
        .expect("build B");
    assert_eq!(
        runner_b.runs.load(Ordering::SeqCst),
        0,
        "fresh checkout with different mtimes must not execute RUN"
    );
    assert_eq!(res_b.cache_hits, 2);
    assert_eq!(res_b.cache_misses, 0);
    assert_eq!(res_b.step_snapshots_written, 0);
    assert_eq!(res_b.final_image_id, res_a.final_image_id);
    let img_b = ImageReader::load(&store, &res_b.final_image_id).unwrap();
    assert_eq!(attr(&img_b, "/app/hello.txt").mtime_sec, mtime_a_sec);
    assert_eq!(attr(&img_b, "/app/sub/data.txt").mtime_sec, mtime_a_sec);
    assert_eq!(attr(&img_b, "/app/sub").mtime_sec, mtime_a_sec);

    // 3. Change one file's content in B -> COPY and RUN miss, and new layer carries B's mtimes.
    let hello_b = dir_b.join("hello.txt");
    fs::write(&hello_b, b"hello modified\n").expect("modify hello.txt in B");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hello_b, fs::Permissions::from_mode(0o644)).unwrap();
    }
    set_file_mtime(&hello_b, mtime_b_mod_sec);
    set_dir_mtime(&dir_b, mtime_b_sec);

    let ctx_b2 = ingest_build_context(&store, &dir_b, &opts).expect("re-ingest checkout B");
    let runner_b2 = CountingBuildRunner {
        runs: AtomicUsize::new(0),
    };
    let spec_b2 = ImageBuildSpec::new(ctx_b2.image_id).with_cache_index(res_b.build_index_id);
    let res_b2 = ImageBuildExecutor::new(&store)
        .with_step_runner(&runner_b2)
        .execute_spec(&spec_b2)
        .expect("build B after content change");
    assert_eq!(runner_b2.runs.load(Ordering::SeqCst), 1);
    assert_eq!(res_b2.cache_hits, 0);
    assert_eq!(res_b2.cache_misses, 2);
    assert_ne!(res_b2.final_image_id, res_a.final_image_id);
    let img_b2 = ImageReader::load(&store, &res_b2.final_image_id).unwrap();
    let hello_ino = img_b2.resolve_path("/app/hello.txt").unwrap().unwrap();
    assert_eq!(
        img_b2.read_file(&store, hello_ino).unwrap(),
        b"hello modified\n"
    );
    assert_eq!(attr(&img_b2, "/app/hello.txt").mtime_sec, mtime_b_mod_sec);
    assert_eq!(attr(&img_b2, "/app/sub/data.txt").mtime_sec, mtime_b_sec);
    let built_ino = img_b2.resolve_path("/app/built.txt").unwrap().unwrap();
    assert_eq!(
        img_b2.read_file(&store, built_ino).unwrap(),
        b"hello modified\n"
    );
}

#[test]
fn old_v1_domain_cache_entries_are_not_consulted() {
    use sha2::{Digest as _, Sha256};

    let mem = MemoryStore::new();
    let opts = IngestOptions::default();
    let payload = b"payload";
    let mtime_sec = 1_700_000_000i64;
    let mtime_nsec = 123u32;

    let mut ctx_ov = ImageOverlay::new();
    ctx_ov
        .write_file("/Dockerfile", "FROM scratch\nCOPY f /f\n")
        .unwrap();
    ctx_ov
        .write_file_with_meta(
            "/f",
            OverlayNodeMeta {
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime_sec,
                mtime_nsec,
            },
            payload.to_vec(),
        )
        .unwrap();
    let ctx = apply_overlay_to_image(&mem, None, &ctx_ov, &opts).unwrap();

    // Hand-construct the exact v1 StepCacheKey for `FROM scratch\nCOPY f /f\n` on host_linux().
    let plat = TargetPlatform::host_linux();
    let hash_str = |h: &mut Sha256, s: &str| {
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    let hash_opt_str = |h: &mut Sha256, s: Option<&str>| match s {
        None => h.update([0u8]),
        Some(v) => {
            h.update([1u8]);
            hash_str(h, v);
        }
    };
    let mut h = Sha256::new();
    h.update(b"rvisor-build-step-v1\0");
    h.update([0u8]); // StepParent::Scratch
    hash_str(&mut h, &plat.os);
    hash_str(&mut h, &plat.arch);
    hash_opt_str(&mut h, plat.variant.as_deref());
    hash_str(&mut h, "/"); // effective workdir
    hash_str(&mut h, ""); // user
    h.update(2u32.to_le_bytes()); // shell = ["/bin/sh", "-c"]
    hash_str(&mut h, "/bin/sh");
    hash_str(&mut h, "-c");
    h.update(0u32.to_le_bytes()); // env
    h.update(0u32.to_le_bytes()); // args
    h.update([2u8]); // BuildStepKind::Copy
    h.update([0u8]); // CopyFrom::Context
    h.update([0u8]); // chown = None
    h.update([0u8]); // chmod = None
    h.update([0u8, 0u8]); // link = false, parents = false
    h.update(0u32.to_le_bytes()); // exclude = []
    hash_str(&mut h, "/f"); // plan.abs_dest
    h.update([0u8]); // plan.dest_is_dir = false
    h.update(1u32.to_le_bytes()); // entries.len() = 1
    hash_str(&mut h, "/f"); // dest_path
    h.update([2u8, 0u8, InodeKind::Regular as u8]); // Source, is_add && named = false, Regular
    h.update([0u8]); // link_to = None
    h.update(0o644u32.to_le_bytes()); // mode
    h.update(0u32.to_le_bytes()); // uid
    h.update(0u32.to_le_bytes()); // gid
    h.update((payload.len() as u64).to_le_bytes()); // size
    h.update(0u32.to_le_bytes()); // rdev_major
    h.update(0u32.to_le_bytes()); // rdev_minor
    h.update(mtime_sec.to_le_bytes()); // v1 hashed mtime_sec
    h.update(mtime_nsec.to_le_bytes()); // v1 hashed mtime_nsec
    h.update(1u32.to_le_bytes()); // extents.len() = 1
    h.update(0u64.to_le_bytes()); // file_offset = 0
    h.update((payload.len() as u32).to_le_bytes()); // extent len
    h.update(hash_data(payload).to_bytes()); // canonical extent BlobId
    let v1_key = StepCacheKey(h.finalize().into());

    // Populate a warm BuildIndex with a sentinel image under the old v1 key.
    let mut sentinel_ov = ImageOverlay::new();
    sentinel_ov
        .write_file("/sentinel", b"stale-v1-cache")
        .unwrap();
    let sentinel = apply_overlay_to_image(&mem, None, &sentinel_ov, &opts).unwrap();
    let mut v1_index = BuildIndex::new();
    v1_index.insert_step(v1_key, sentinel.image_id);
    // Also populate a v1 key for a non-COPY step (`WORKDIR /app`), whose preimage differs from v2
    // ONLY in `STEP_CACHE_KEY_DOMAIN`.
    let mut h_wd = Sha256::new();
    h_wd.update(b"rvisor-build-step-v1\0");
    h_wd.update([0u8]); // StepParent::Scratch
    hash_str(&mut h_wd, &plat.os);
    hash_str(&mut h_wd, &plat.arch);
    hash_opt_str(&mut h_wd, plat.variant.as_deref());
    hash_str(&mut h_wd, "/"); // effective workdir
    hash_str(&mut h_wd, ""); // user
    h_wd.update(2u32.to_le_bytes()); // shell
    hash_str(&mut h_wd, "/bin/sh");
    hash_str(&mut h_wd, "-c");
    h_wd.update(0u32.to_le_bytes()); // env
    h_wd.update(0u32.to_le_bytes()); // args
    h_wd.update([6u8]); // BuildStepKind::Workdir
    hash_str(&mut h_wd, "/app");
    let v1_workdir_key = StepCacheKey(h_wd.finalize().into());
    v1_index.insert_step(v1_workdir_key, sentinel.image_id);
    let v1_index_id = v1_index.store(&mem).unwrap();

    let spec = ImageBuildSpec::new(ctx.image_id).with_cache_index(v1_index_id);
    let res = ImageBuildExecutor::new(&mem)
        .execute_spec(&spec)
        .expect("build against v1 cache");
    assert_eq!(res.cache_hits, 0, "v1 cache entry must not be consulted");
    assert_eq!(res.cache_misses, 1);
    assert_ne!(res.step_records[0].cache_key, v1_key);
    assert_ne!(res.final_image_id, sentinel.image_id);
    assert_eq!(STEP_CACHE_KEY_DOMAIN, b"rvisor-build-step-v2\0");
    let out = ImageReader::load(&mem, &res.final_image_id).unwrap();
    assert!(out.resolve_path("/sentinel").unwrap().is_none());
    assert_eq!(read_path(&out, &mem, "/f"), payload);
    assert_eq!(attr(&out, "/f").mtime_sec, mtime_sec);
    assert_eq!(attr(&out, "/f").mtime_nsec, mtime_nsec);

    // Non-COPY step against the same v1-populated BuildIndex also misses due to domain bump.
    let mut wd_ctx_ov = ImageOverlay::new();
    wd_ctx_ov
        .write_file("/Dockerfile", "FROM scratch\nWORKDIR /app\n")
        .unwrap();
    let wd_ctx = apply_overlay_to_image(&mem, None, &wd_ctx_ov, &opts).unwrap();
    let wd_res = ImageBuildExecutor::new(&mem)
        .execute_spec(&ImageBuildSpec::new(wd_ctx.image_id).with_cache_index(v1_index_id))
        .expect("WORKDIR build against v1 cache");
    assert_eq!(wd_res.cache_hits, 0);
    assert_eq!(wd_res.cache_misses, 1);
    assert_ne!(wd_res.step_records[0].cache_key, v1_workdir_key);
    assert_ne!(wd_res.final_image_id, sentinel.image_id);
}
