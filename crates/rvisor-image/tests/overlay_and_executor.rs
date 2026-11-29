#![forbid(unsafe_code)]

//! Comprehensive tests for `rvisor-image`'s zero-copy overlay commit engine
//! (`ImageOverlay` + `apply_overlay_to_image`), format helpers (`InodeKind::d_type`,
//! `ImageInode::mtime_ns`), and step-cached `JobKind::ImageBuild` execution driver
//! (`ImageBuildExecutor`, including `FamilyArenaStore` isolation, copy-out, and O(1) purge).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rvisor_blob::{BlobId, BlobStore, FamilyArenaStore, FamilyId, LocalDirStore, hash_index};
use rvisor_image::{
    BaseImageResolver, BuildIndex, CommandForm, ImageBuildBase, ImageBuildExecutor, ImageBuildSpec,
    ImageConfig, ImageError, ImageInode, ImageInodeId, ImageOverlay, ImageReader, IngestOptions,
    InodeKind, OverlayExtentPatch, OverlayFileData, OverlayMetadataPatch, OverlayNodeMeta,
    OverlayPatchData, ResolvedBaseImage, RunStepContext, RunStepOutput, StepRunner, TargetPlatform,
    apply_overlay_to_image, ingest_build_context, ingest_dir, ingest_single_binary,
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
fn format_helpers_d_type_and_mtime_ns() {
    assert_eq!(InodeKind::Fifo.d_type(), 1);
    assert_eq!(InodeKind::CharDevice.d_type(), 2);
    assert_eq!(InodeKind::Directory.d_type(), 4);
    assert_eq!(InodeKind::BlockDevice.d_type(), 6);
    assert_eq!(InodeKind::Regular.d_type(), 8);
    assert_eq!(InodeKind::Symlink.d_type(), 10);

    let make_inode = |mtime_sec: i64, mtime_nsec: u32| ImageInode {
        id: ImageInodeId(1),
        kind: InodeKind::Regular,
        mode: 0o644,
        uid: 0,
        gid: 0,
        size: 0,
        mtime_sec,
        mtime_nsec,
        nlink: 1,
        rdev_major: 0,
        rdev_minor: 0,
        data_start: 0,
        data_len: 0,
    };

    assert_eq!(make_inode(-1, 500).mtime_ns(), 0);
    assert_eq!(make_inode(i64::MIN, 999_999_999).mtime_ns(), 0);
    assert_eq!(make_inode(0, 0).mtime_ns(), 0);
    assert_eq!(make_inode(0, 123_456).mtime_ns(), 123_456);
    assert_eq!(
        make_inode(1_700_000_000, 987_654_321).mtime_ns(),
        1_700_000_000_987_654_321u64
    );
    assert_eq!(make_inode(i64::MAX, 999_999_999).mtime_ns(), u64::MAX);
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
    assert_eq!(inode.mtime_ns(), 1_725_000_000_000_000_042);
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
    //    - Delete `/etc/motd`, then re-create `/etc/motd` (whiteout cleanly cleared!)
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
        !ov.is_whiteout("/etc/motd"),
        "re-creation at same path must clear whiteout"
    );

    ov.whiteout("/opt/app").unwrap();
    assert!(ov.is_whiteout("/opt/app"));
    ov.write_file("/opt/app/new.txt", b"fresh-opt").unwrap();
    assert!(
        !ov.is_whiteout("/opt/app"),
        "creating child under whiteout dir converts ancestor to opaque dir"
    );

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

    // Also verify direct struct construction with `OverlayEntry::Regular` + `OverlayFileData::Extents`
    // and direct `whiteouts` + `entries` (bypassing builder methods).
    let (direct_blob, _) = store.put_data(b"DIRECT_EXTENT_DATA").unwrap();
    let mut direct_ov = ImageOverlay::new();
    direct_ov.whiteouts.insert("/opt/app".into());
    direct_ov.entries.insert(
        "/opt/app/direct.bin".into(),
        rvisor_image::OverlayEntry::Regular {
            meta: Some(OverlayNodeMeta::default_file()),
            data: OverlayFileData::Extents {
                size: 18,
                extents: vec![rvisor_image::ResolvedExtent {
                    file_offset: 0,
                    blob_id: direct_blob,
                    blob_offset: 0,
                    len: 18,
                }],
            },
        },
    );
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
