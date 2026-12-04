#![forbid(unsafe_code)]

//! Comprehensive integration tests for `rvisor-image`:
//! - Multi-layer `docker save` (raw + gzip layers, config JSON, hardlinks, symlinks, devices,
//!   FIFOs, whiteouts, opaque whiteouts, file/dir replacement, >`blob_cap` files)
//! - OCI Image Layout (`oci-layout` + `index.json` + `blobs/sha256/...`) as tarball and directory
//! - Multi-image coexistence in one `LocalDirStore` with independent image-local inode IDs and
//!   cross-image data-blob deduplication
//! - `IndexEnvelope::parse_refs` GC invariant across all extents of every inode
//! - Small-file packing (`ExtentPacker` + intra-image content dedupe) vs unpacked `split_fixed`
//! - Corrupt / truncated `ImageIndex` payload rejection (zero panics)
//! - `ingest_dir` and `ingest_single_binary`

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use rvisor_blob::{
    BlobClass, BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore, hash_data, hex_encode,
};
use rvisor_image::{
    IMAGE_HEADER_LEN, IMAGE_MAGIC, IMAGE_VERSION, ImageConfig, ImageDirent, ImageError,
    ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageReader, IngestOptions, InodeKind,
    ROOT_INODE_ID, ingest_dir, ingest_docker_save, ingest_oci_dir, ingest_oci_tar,
    ingest_single_binary,
};
use tar::{Builder, EntryType, Header};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-image-test-{label}-{pid}-{seq}"));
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

fn append_dir<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: u64,
) {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    header.set_mode(mode);
    header.set_uid(uid);
    header.set_gid(gid);
    header.set_mtime(mtime);
    header.set_cksum();
    builder
        .append_data(&mut header, path, std::io::empty())
        .expect("append dir");
}

fn append_file<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    data: &[u8],
    mode: u32,
    uid: u64,
    gid: u64,
    mtime: u64,
) {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Regular);
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_uid(uid);
    header.set_gid(gid);
    header.set_mtime(mtime);
    header.set_cksum();
    builder
        .append_data(&mut header, path, data)
        .expect("append file");
}

fn append_symlink<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    target: &str,
    uid: u64,
    gid: u64,
    mtime: u64,
) {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_uid(uid);
    header.set_gid(gid);
    header.set_mtime(mtime);
    header.set_cksum();
    builder
        .append_link(&mut header, path, target)
        .expect("append symlink");
}

fn append_hardlink<W: Write>(builder: &mut Builder<W>, path: &str, target: &str) {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Link);
    header.set_size(0);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_link(&mut header, path, target)
        .expect("append hardlink");
}

fn append_device<W: Write>(
    builder: &mut Builder<W>,
    path: &str,
    entry_type: EntryType,
    major: u32,
    minor: u32,
    mode: u32,
) {
    let mut header = Header::new_ustar();
    header.set_entry_type(entry_type);
    header.set_size(0);
    header.set_mode(mode);
    header.set_device_major(major).expect("set major");
    header.set_device_minor(minor).expect("set minor");
    header.set_cksum();
    builder
        .append_data(&mut header, path, std::io::empty())
        .expect("append device");
}

fn append_fifo<W: Write>(builder: &mut Builder<W>, path: &str, mode: u32) {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Fifo);
    header.set_size(0);
    header.set_mode(mode);
    header.set_cksum();
    builder
        .append_data(&mut header, path, std::io::empty())
        .expect("append fifo");
}

fn build_tar(build: impl FnOnce(&mut Builder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = Builder::new(Vec::new());
    build(&mut builder);
    builder.into_inner().expect("finish tar")
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).expect("gzip write");
    enc.finish().expect("gzip finish")
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state = u64::from(seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A_1234_5678;
    for byte in &mut out {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xFF) as u8;
    }
    out
}

/// Assert the envelope-only GC invariant:
/// 1. Raw `ImageIndex` blob parses via `IndexEnvelope::parse_refs` as `IndexKind::ImageIndex`.
/// 2. Every `BlobId` in `file_extents` of every regular inode appears in `envelope_refs`.
/// 3. Every referenced `BlobId` is `BlobClass::Data`, exists in `store`, and passes `get_verified`.
fn assert_envelope_gc_invariant<S: BlobStore>(store: &S, image_id: &BlobId) {
    let raw_index = store
        .get_verified(image_id)
        .expect("verify image index blob");
    let (kind, env_refs) = IndexEnvelope::parse_refs(&raw_index).expect("parse_refs");
    assert_eq!(kind, IndexKind::ImageIndex);

    let env_ref_set: HashSet<BlobId> = env_refs.iter().copied().collect();
    for id in &env_refs {
        assert_eq!(id.tag.class(), BlobClass::Data);
        let _ = store
            .get_verified(id)
            .expect("referenced data blob must exist and verify");
    }

    let reader = ImageReader::load(store, image_id).expect("load reader");
    let mut used_refs = HashSet::new();
    for raw_id in 1..=(reader.inode_count() as u32) {
        let ino = ImageInodeId(raw_id);
        let meta = reader.getattr(ino).expect("getattr");
        if meta.kind.is_regular() {
            for ext in reader.file_extents(ino).expect("file_extents") {
                assert!(
                    env_ref_set.contains(&ext.blob_id),
                    "extent blob {:?} for inode {ino} missing from IndexEnvelope.refs",
                    ext.blob_id
                );
                used_refs.insert(ext.blob_id);
            }
        }
    }
    assert_eq!(
        used_refs, env_ref_set,
        "IndexEnvelope.refs should match the exact set of referenced extent blobs"
    );
}

#[test]
fn docker_save_multilayer_full_semantics_and_large_file() {
    let tmp = TempDir::new("docker-save");
    let store = LocalDirStore::open(tmp.path()).expect("open store");

    let big_file_data = deterministic_bytes(200 * 1024, 7); // 200 KiB > 64 KiB cap => 4 blobs

    // Layer 1 (raw .tar): base rootfs with files, hardlinks, symlinks, special nodes, dirs to whiteout.
    let layer1_raw = build_tar(|b| {
        append_dir(b, "etc", 0o755, 0, 0, 1_700_000_000);
        append_file(b, "etc/keep.conf", b"keep=1\n", 0o644, 0, 0, 1_700_000_001);
        append_file(b, "etc/remove.conf", b"old=1\n", 0o644, 0, 0, 1_700_000_002);

        // Opaque directory target with lower-layer files and nested subdir.
        append_dir(b, "var/cache", 0o755, 0, 0, 1_700_000_003);
        append_file(b, "var/cache/stale1", b"stale1", 0o644, 0, 0, 1_700_000_003);
        append_file(
            b,
            "var/cache/sub/stale2",
            b"stale2",
            0o644,
            0,
            0,
            1_700_000_003,
        );

        // Second opaque dir tested with .wh..wh..opq AFTER new files in layer 2.
        append_dir(b, "var/reverse", 0o755, 0, 0, 1_700_000_003);
        append_file(
            b,
            "var/reverse/old_entry",
            b"gone",
            0o644,
            0,
            0,
            1_700_000_003,
        );

        // File-to-dir and dir-to-file replacement targets.
        append_file(
            b,
            "opt/file_to_dir",
            b"was a file",
            0o644,
            0,
            0,
            1_700_000_004,
        );
        append_dir(b, "opt/dir_to_file", 0o755, 0, 0, 1_700_000_004);
        append_file(
            b,
            "opt/dir_to_file/nested",
            b"shared-link-data",
            0o644,
            0,
            0,
            1_700_000_004,
        );
        // Hardlink from surviving path into the directory that will be overwritten by a file!
        append_hardlink(b, "opt/survivor_link", "opt/dir_to_file/nested");

        // Regular file with surviving hardlink (nlink == 2) + setuid binary + sticky dir.
        append_dir(b, "usr/bin", 0o755, 0, 0, 1_700_000_005);
        append_file(
            b,
            "usr/bin/busybox",
            b"ELF-busybox-binary",
            0o4755,
            0,
            0,
            1_700_000_006,
        );
        append_hardlink(b, "usr/bin/sh", "usr/bin/busybox");
        append_symlink(b, "bin", "usr/bin", 0, 0, 1_700_000_007);
        append_dir(b, "tmp", 0o1777, 0, 0, 1_700_000_008);

        // Special nodes: char device (/dev/null 1:3), block device (7:0), FIFO.
        append_dir(b, "dev", 0o755, 0, 0, 1_700_000_009);
        append_device(b, "dev/null", EntryType::Char, 1, 3, 0o666);
        append_device(b, "dev/loop0", EntryType::Block, 7, 0, 0o660);
        append_fifo(b, "run/control.fifo", 0o600);

        // Empty file.
        append_file(b, "etc/empty", b"", 0o644, 1000, 2000, 1_700_000_010);
    });

    // Layer 2 (gzip-compressed .tar.gz): whiteouts, opaque whiteouts, replacements, big file, usrmerge entry.
    let layer2_gz = gzip_bytes(&build_tar(|b| {
        // Single-entry whiteout removes /etc/remove.conf.
        append_file(b, "etc/.wh.remove.conf", b"", 0o644, 0, 0, 1_700_000_020);

        // Opaque whiteout BEFORE new child.
        append_file(b, "var/cache/.wh..wh..opq", b"", 0o644, 0, 0, 1_700_000_021);
        append_file(
            b,
            "var/cache/fresh",
            b"fresh-data",
            0o640,
            1000,
            1000,
            1_700_000_022,
        );

        // New child BEFORE opaque whiteout in the same layer (OCI spec: new child MUST survive!).
        append_file(
            b,
            "var/reverse/new_entry",
            b"must-survive",
            0o644,
            0,
            0,
            1_700_000_023,
        );
        append_file(
            b,
            "var/reverse/.wh..wh..opq",
            b"",
            0o644,
            0,
            0,
            1_700_000_023,
        );

        // Overwrite regular file with directory + child.
        append_dir(b, "opt/file_to_dir", 0o750, 1001, 1002, 1_700_000_024);
        append_file(
            b,
            "opt/file_to_dir/child.txt",
            b"now inside a dir",
            0o644,
            1001,
            1002,
            1_700_000_025,
        );

        // Overwrite directory (containing one link of opt/survivor_link) with a regular file!
        append_file(
            b,
            "opt/dir_to_file",
            b"now a regular file",
            0o600,
            0,
            0,
            1_700_000_026,
        );

        // Entry added via symlinked directory `bin -> usr/bin` (usrmerge compatibility).
        append_file(b, "bin/tool", b"usrmerge-tool", 0o755, 0, 0, 1_700_000_027);

        // Large file exceeding the 64 KiB test blob_cap (200 KiB => 4 deterministic blobs).
        append_file(
            b,
            "usr/share/big.bin",
            &big_file_data,
            0o644,
            42,
            84,
            1_700_000_028,
        );
    }));

    let config_json = br#"{
        "architecture": "arm64",
        "os": "linux",
        "config": {
            "Entrypoint": ["/usr/bin/busybox"],
            "Cmd": ["sh", "-i"],
            "Env": ["PATH=/usr/bin:/bin", "LANG=C.UTF-8"],
            "WorkingDir": "/opt",
            "User": "1000:1000"
        }
    }"#;

    let manifest_json = br#"[
        {
            "Config": "config.json",
            "RepoTags": ["rvisor/test:v1", "rvisor/test:latest"],
            "Layers": [
                "layer1/layer.tar",
                "layer2/layer.tar.gz"
            ]
        }
    ]"#;

    // Build outer `docker save` archive with manifest.json placed at the END (just like real docker save).
    let docker_save_tar = build_tar(|b| {
        append_file(b, "layer1/layer.tar", &layer1_raw, 0o644, 0, 0, 0);
        append_file(b, "layer2/layer.tar.gz", &layer2_gz, 0o644, 0, 0, 0);
        append_file(b, "config.json", config_json, 0o644, 0, 0, 0);
        append_file(b, "manifest.json", manifest_json, 0o644, 0, 0, 0);
    });

    let opts = IngestOptions::default()
        .with_blob_cap(64 * 1024)
        .with_repo_tag("rvisor/test:v1");
    let res =
        ingest_docker_save(&store, docker_save_tar.as_slice(), &opts).expect("ingest_docker_save");
    assert_eq!(res.stats.layers_applied, 2);

    // Determinism: ingesting the exact same tarball again yields the exact same ImageId.
    let res2 = ingest_docker_save(&store, docker_save_tar.as_slice(), &opts)
        .expect("second ingest_docker_save");
    assert_eq!(res.image_id, res2.image_id);

    // Missing repo tag returns TagNotFound.
    let missing_tag_err = ingest_docker_save(
        &store,
        docker_save_tar.as_slice(),
        &IngestOptions::default().with_repo_tag("nonexistent:tag"),
    );
    assert!(matches!(missing_tag_err, Err(ImageError::TagNotFound(_))));

    // Verify envelope GC invariant.
    assert_envelope_gc_invariant(&store, &res.image_id);

    // Load with ImageReader and verify every single inode & semantic property.
    let reader = ImageReader::load(&store, &res.image_id).expect("load ImageReader");
    assert_eq!(reader.image_id(), res.image_id);
    assert_eq!(reader.root_inode(), ROOT_INODE_ID);
    assert_eq!(reader.config().entrypoint, vec!["/usr/bin/busybox"]);
    assert_eq!(reader.config().cmd, vec!["sh", "-i"]);
    assert_eq!(
        reader.config().env,
        vec!["PATH=/usr/bin:/bin", "LANG=C.UTF-8"]
    );
    assert_eq!(reader.config().working_dir, "/opt");
    assert_eq!(reader.config().user, "1000:1000");

    // Whiteout check: /etc/keep.conf exists, /etc/remove.conf is gone.
    assert!(reader.resolve_path("/etc/remove.conf").unwrap().is_none());
    let keep_ino = reader.resolve_path("/etc/keep.conf").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, keep_ino).unwrap(), b"keep=1\n");

    // Opaque whiteout checks (both orderings).
    assert!(reader.resolve_path("/var/cache/stale1").unwrap().is_none());
    assert!(reader.resolve_path("/var/cache/sub").unwrap().is_none());
    let fresh_ino = reader.resolve_path("/var/cache/fresh").unwrap().unwrap();
    let fresh_meta = reader.getattr(fresh_ino).unwrap();
    assert_eq!(fresh_meta.mode, 0o640);
    assert_eq!(fresh_meta.uid, 1000);
    assert_eq!(fresh_meta.gid, 1000);
    assert_eq!(fresh_meta.mtime_sec, 1_700_000_022);
    assert_eq!(reader.read_file(&store, fresh_ino).unwrap(), b"fresh-data");

    assert!(
        reader
            .resolve_path("/var/reverse/old_entry")
            .unwrap()
            .is_none()
    );
    let rev_new = reader
        .resolve_path("/var/reverse/new_entry")
        .unwrap()
        .unwrap();
    assert_eq!(reader.read_file(&store, rev_new).unwrap(), b"must-survive");

    // Hardlink check: /usr/bin/busybox and /usr/bin/sh share the EXACT same inode with nlink == 2.
    let bb_ino = reader.resolve_path("/usr/bin/busybox").unwrap().unwrap();
    let sh_ino = reader.resolve_path("/usr/bin/sh").unwrap().unwrap();
    assert_eq!(bb_ino, sh_ino);
    let bb_meta = reader.getattr(bb_ino).unwrap();
    assert_eq!(bb_meta.nlink, 2);
    assert_eq!(bb_meta.mode, 0o4755); // setuid preserved!
    assert_eq!(
        reader.read_file(&store, sh_ino).unwrap(),
        b"ELF-busybox-binary"
    );

    // Sticky bit on /tmp.
    let tmp_ino = reader.resolve_path("/tmp").unwrap().unwrap();
    assert_eq!(reader.getattr(tmp_ino).unwrap().mode, 0o1777);

    // Symlink + usrmerge check: /bin -> usr/bin, /bin/tool resolves to /usr/bin/tool.
    let bin_link = reader.resolve_path("/bin").unwrap().unwrap();
    assert_eq!(reader.getattr(bin_link).unwrap().kind, InodeKind::Symlink);
    assert_eq!(reader.readlink(bin_link).unwrap(), b"usr/bin");
    let bin_dir = reader.resolve_path_follow("/bin", true).unwrap().unwrap();
    assert_eq!(bin_dir, reader.resolve_path("/usr/bin").unwrap().unwrap());
    let tool_via_link = reader.resolve_path("/bin/tool").unwrap().unwrap();
    let tool_direct = reader.resolve_path("/usr/bin/tool").unwrap().unwrap();
    assert_eq!(tool_via_link, tool_direct);
    assert_eq!(
        reader.read_file(&store, tool_direct).unwrap(),
        b"usrmerge-tool"
    );

    // File-to-dir replacement check.
    let f2d_dir = reader.resolve_path("/opt/file_to_dir").unwrap().unwrap();
    let f2d_meta = reader.getattr(f2d_dir).unwrap();
    assert_eq!(f2d_meta.kind, InodeKind::Directory);
    assert_eq!(f2d_meta.mode, 0o750);
    assert_eq!(f2d_meta.uid, 1001);
    assert_eq!(f2d_meta.gid, 1002);
    let f2d_child = reader
        .resolve_path("/opt/file_to_dir/child.txt")
        .unwrap()
        .unwrap();
    assert_eq!(
        reader.read_file(&store, f2d_child).unwrap(),
        b"now inside a dir"
    );

    // Dir-to-file replacement check + hardlink nlink decremented from 2 -> 1!
    let d2f = reader.resolve_path("/opt/dir_to_file").unwrap().unwrap();
    assert_eq!(reader.getattr(d2f).unwrap().kind, InodeKind::Regular);
    assert_eq!(
        reader.read_file(&store, d2f).unwrap(),
        b"now a regular file"
    );
    let survivor = reader.resolve_path("/opt/survivor_link").unwrap().unwrap();
    assert_eq!(reader.getattr(survivor).unwrap().nlink, 1);
    assert_eq!(
        reader.read_file(&store, survivor).unwrap(),
        b"shared-link-data"
    );

    // Special nodes: CharDevice, BlockDevice, Fifo.
    let dev_null = reader.resolve_path("/dev/null").unwrap().unwrap();
    let null_meta = reader.getattr(dev_null).unwrap();
    assert_eq!(null_meta.kind, InodeKind::CharDevice);
    assert_eq!((null_meta.rdev_major, null_meta.rdev_minor), (1, 3));
    assert_eq!(null_meta.mode, 0o666);

    let dev_loop = reader.resolve_path("/dev/loop0").unwrap().unwrap();
    let loop_meta = reader.getattr(dev_loop).unwrap();
    assert_eq!(loop_meta.kind, InodeKind::BlockDevice);
    assert_eq!((loop_meta.rdev_major, loop_meta.rdev_minor), (7, 0));

    let fifo = reader.resolve_path("/run/control.fifo").unwrap().unwrap();
    let fifo_meta = reader.getattr(fifo).unwrap();
    assert_eq!(fifo_meta.kind, InodeKind::Fifo);
    assert_eq!(fifo_meta.mode, 0o600);

    // Empty file check: 0 extents, 0 bytes.
    let empty_ino = reader.resolve_path("/etc/empty").unwrap().unwrap();
    let empty_meta = reader.getattr(empty_ino).unwrap();
    assert_eq!(empty_meta.size, 0);
    assert_eq!(empty_meta.uid, 1000);
    assert_eq!(empty_meta.gid, 2000);
    assert!(reader.file_extents(empty_ino).unwrap().is_empty());
    assert!(reader.read_file(&store, empty_ino).unwrap().is_empty());

    // Large file (> 64 KiB cap): 200 KiB must span exactly 4 blobs (64K, 64K, 64K, 8K).
    let big_ino = reader.resolve_path("/usr/share/big.bin").unwrap().unwrap();
    let big_meta = reader.getattr(big_ino).unwrap();
    assert_eq!(big_meta.size, 200 * 1024);
    assert_eq!((big_meta.uid, big_meta.gid), (42, 84));
    let extents = reader.file_extents(big_ino).unwrap();
    assert_eq!(extents.len(), 4);
    assert_eq!(extents[0].file_offset, 0);
    assert_eq!(extents[0].len, 64 * 1024);
    assert_eq!(extents[1].file_offset, 64 * 1024);
    assert_eq!(extents[1].len, 64 * 1024);
    assert_eq!(extents[2].file_offset, 128 * 1024);
    assert_eq!(extents[2].len, 64 * 1024);
    assert_eq!(extents[3].file_offset, 192 * 1024);
    assert_eq!(extents[3].len, 8 * 1024);

    // Full read and cross-extent slice read.
    assert_eq!(reader.read_file(&store, big_ino).unwrap(), big_file_data);
    let slice_start = 64 * 1024 - 100;
    let slice_len = 64 * 1024 + 500;
    assert_eq!(
        reader
            .read_file_range(&store, big_ino, slice_start as u64, slice_len)
            .unwrap(),
        &big_file_data[slice_start..slice_start + slice_len]
    );

    // Verify readdir is lexicographically sorted.
    let root_entries = reader.readdir(ROOT_INODE_ID).unwrap();
    let root_names: Vec<&[u8]> = root_entries.iter().map(|e| e.name).collect();
    let mut sorted_names = root_names.clone();
    sorted_names.sort();
    assert_eq!(root_names, sorted_names);
}

#[test]
fn oci_layout_tar_and_dir_produce_identical_image_id() {
    let tmp = TempDir::new("oci-layout");
    let store_tar = LocalDirStore::open(tmp.path().join("store-tar")).expect("open store_tar");
    let store_dir = LocalDirStore::open(tmp.path().join("store-dir")).expect("open store_dir");
    let oci_dir = tmp.path().join("oci-unpacked");
    fs::create_dir_all(oci_dir.join("blobs/sha256")).expect("mkdir blobs");

    let layer1 = build_tar(|b| {
        append_file(b, "app/hello.txt", b"hello-v1", 0o644, 0, 0, 1_700_000_100);
        append_file(b, "app/obsolete.txt", b"bye", 0o644, 0, 0, 1_700_000_100);
    });
    let layer2 = gzip_bytes(&build_tar(|b| {
        append_file(b, "app/.wh.obsolete.txt", b"", 0o644, 0, 0, 1_700_000_200);
        append_file(b, "app/hello.txt", b"hello-v2", 0o644, 0, 0, 1_700_000_200);
        append_symlink(b, "app/latest", "hello.txt", 0, 0, 1_700_000_200);
    }));
    let config = br#"{
        "config": {
            "Entrypoint": ["/app/run"],
            "Cmd": ["--serve"],
            "Env": ["MODE=oci"],
            "WorkingDir": "/app",
            "User": "appuser"
        }
    }"#
    .to_vec();

    // Use deterministic 64-hex digests (derived from rvisor_blob::hash_data digests).
    let l1_hex = hex_encode(&hash_data(&layer1).digest);
    let l2_hex = hex_encode(&hash_data(&layer2).digest);
    let cfg_hex = hex_encode(&hash_data(&config).digest);

    let image_manifest = format!(
        r#"{{
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {{
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": "sha256:{cfg_hex}",
                "size": {}
            }},
            "layers": [
                {{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "digest": "sha256:{l1_hex}",
                    "size": {}
                }},
                {{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": "sha256:{l2_hex}",
                    "size": {}
                }}
            ]
        }}"#,
        config.len(),
        layer1.len(),
        layer2.len()
    )
    .into_bytes();
    let manifest_hex = hex_encode(&hash_data(&image_manifest).digest);

    // Wrap image manifest inside a nested OCI index to also verify multi-arch index traversal.
    let nested_index = format!(
        r#"{{
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {{
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": "sha256:{manifest_hex}",
                    "size": {}
                }}
            ]
        }}"#,
        image_manifest.len()
    )
    .into_bytes();
    let nested_hex = hex_encode(&hash_data(&nested_index).digest);

    let oci_layout = br#"{"imageLayoutVersion":"1.0.0"}"#;
    let index_json = format!(
        r#"{{
            "schemaVersion": 2,
            "manifests": [
                {{
                    "mediaType": "application/vnd.oci.image.index.v1+json",
                    "digest": "sha256:{nested_hex}",
                    "size": {},
                    "annotations": {{
                        "org.opencontainers.image.ref.name": "demo:1.0"
                    }}
                }}
            ]
        }}"#,
        nested_index.len()
    )
    .into_bytes();

    // Populate unpacked OCI directory.
    fs::write(oci_dir.join("oci-layout"), oci_layout).unwrap();
    fs::write(oci_dir.join("index.json"), &index_json).unwrap();
    fs::write(oci_dir.join(format!("blobs/sha256/{l1_hex}")), &layer1).unwrap();
    fs::write(oci_dir.join(format!("blobs/sha256/{l2_hex}")), &layer2).unwrap();
    fs::write(oci_dir.join(format!("blobs/sha256/{cfg_hex}")), &config).unwrap();
    fs::write(
        oci_dir.join(format!("blobs/sha256/{manifest_hex}")),
        &image_manifest,
    )
    .unwrap();
    fs::write(
        oci_dir.join(format!("blobs/sha256/{nested_hex}")),
        &nested_index,
    )
    .unwrap();

    // Build identical OCI tarball.
    let oci_tar = build_tar(|b| {
        append_file(b, "oci-layout", oci_layout, 0o644, 0, 0, 0);
        append_file(b, "index.json", &index_json, 0o644, 0, 0, 0);
        append_file(
            b,
            &format!("blobs/sha256/{l1_hex}"),
            &layer1,
            0o644,
            0,
            0,
            0,
        );
        append_file(
            b,
            &format!("blobs/sha256/{l2_hex}"),
            &layer2,
            0o644,
            0,
            0,
            0,
        );
        append_file(
            b,
            &format!("blobs/sha256/{cfg_hex}"),
            &config,
            0o644,
            0,
            0,
            0,
        );
        append_file(
            b,
            &format!("blobs/sha256/{manifest_hex}"),
            &image_manifest,
            0o644,
            0,
            0,
            0,
        );
        append_file(
            b,
            &format!("blobs/sha256/{nested_hex}"),
            &nested_index,
            0o644,
            0,
            0,
            0,
        );
    });

    let opts = IngestOptions::default().with_repo_tag("demo:1.0");
    let res_tar = ingest_oci_tar(&store_tar, oci_tar.as_slice(), &opts).expect("ingest_oci_tar");
    let res_dir = ingest_oci_dir(&store_dir, &oci_dir, &opts).expect("ingest_oci_dir");

    assert_eq!(res_tar.image_id, res_dir.image_id);
    assert_eq!(res_tar.stats, res_dir.stats);
    assert_eq!(res_tar.stats.layers_applied, 2);

    assert_envelope_gc_invariant(&store_tar, &res_tar.image_id);
    assert_envelope_gc_invariant(&store_dir, &res_dir.image_id);

    let reader = ImageReader::load(&store_dir, &res_dir.image_id).expect("load reader");
    assert_eq!(reader.config().entrypoint, vec!["/app/run"]);
    assert_eq!(reader.config().cmd, vec!["--serve"]);
    assert_eq!(reader.config().env, vec!["MODE=oci"]);
    assert_eq!(reader.config().working_dir, "/app");
    assert_eq!(reader.config().user, "appuser");
    assert!(reader.resolve_path("/app/obsolete.txt").unwrap().is_none());
    let latest_target = reader
        .resolve_path_follow("/app/latest", true)
        .unwrap()
        .unwrap();
    assert_eq!(
        reader.read_file(&store_dir, latest_target).unwrap(),
        b"hello-v2"
    );
}

#[test]
fn multi_image_coexistence_independent_inodes_and_shared_blob_dedupe() {
    let tmp = TempDir::new("coexist");
    let store = LocalDirStore::open(tmp.path()).expect("open store");

    // Shared >64 KiB runtime library deduplicates across distinct images even with
    // default `pack_small_files = true`.
    let shared_lib = deterministic_bytes(96 * 1024, 99);
    let shared_small = b"shared-config-payload-identical-across-images";

    let dir_a = tmp.path().join("img-a");
    let dir_b = tmp.path().join("img-b");
    fs::create_dir_all(dir_a.join("lib")).unwrap();
    fs::create_dir_all(dir_a.join("etc")).unwrap();
    fs::create_dir_all(dir_b.join("drivers")).unwrap();
    fs::create_dir_all(dir_b.join("lib")).unwrap();

    fs::write(dir_a.join("alpha.txt"), b"only in image A").unwrap();
    fs::write(dir_a.join("lib/libcommon.so"), &shared_lib).unwrap();
    fs::write(dir_a.join("etc/shared.conf"), shared_small).unwrap();

    fs::write(dir_b.join("drivers/gpu.ko"), b"gpu driver image B").unwrap();
    fs::write(dir_b.join("lib/libcommon.so"), &shared_lib).unwrap();
    fs::write(dir_b.join("shared.conf"), shared_small).unwrap();

    // 1. Default options (`pack_small_files = true`): shared >64 KiB library shares exact BlobId.
    let res_a = ingest_dir(
        &store,
        &dir_a,
        ImageConfig {
            working_dir: "/img-a".into(),
            ..Default::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest A");
    let res_b = ingest_dir(
        &store,
        &dir_b,
        ImageConfig {
            working_dir: "/img-b".into(),
            ..Default::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest B");
    assert_ne!(res_a.image_id, res_b.image_id);

    // Load both images simultaneously and verify independent image-local inode IDs (`root == 1`).
    let reader_a = ImageReader::load(&store, &res_a.image_id).expect("load A");
    let reader_b = ImageReader::load(&store, &res_b.image_id).expect("load B");

    assert_eq!(reader_a.root_inode(), ImageInodeId(1));
    assert_eq!(reader_b.root_inode(), ImageInodeId(1));

    // Inode 2 exists in BOTH images and refers to completely different filesystem objects!
    let ino2_a = reader_a.getattr(ImageInodeId(2)).unwrap();
    let ino2_b = reader_b.getattr(ImageInodeId(2)).unwrap();
    assert_eq!(ino2_a.kind, InodeKind::Regular); // `/alpha.txt`
    assert_eq!(ino2_b.kind, InodeKind::Directory); // `/drivers`

    // Shared library resolves to the exact same Data BlobId in both images.
    let lib_a = reader_a.resolve_path("/lib/libcommon.so").unwrap().unwrap();
    let lib_b = reader_b.resolve_path("/lib/libcommon.so").unwrap().unwrap();
    let ext_a = reader_a.file_extents(lib_a).unwrap();
    let ext_b = reader_b.file_extents(lib_b).unwrap();
    assert_eq!(ext_a.len(), 1);
    assert_eq!(ext_a[0].blob_id, ext_b[0].blob_id);

    assert_eq!(reader_a.read_file(&store, lib_a).unwrap(), shared_lib);
    assert_eq!(reader_b.read_file(&store, lib_b).unwrap(), shared_lib);

    assert_envelope_gc_invariant(&store, &res_a.image_id);
    assert_envelope_gc_invariant(&store, &res_b.image_id);

    // 2. Unpacked mode (`pack_small_files = false`): even tiny shared files share exact BlobIds!
    let unpacked_opts = IngestOptions::default().with_pack_small_files(false);
    let res_a2 = ingest_dir(&store, &dir_a, ImageConfig::default(), &unpacked_opts).unwrap();
    let res_b2 = ingest_dir(&store, &dir_b, ImageConfig::default(), &unpacked_opts).unwrap();
    let reader_a2 = ImageReader::load(&store, &res_a2.image_id).unwrap();
    let reader_b2 = ImageReader::load(&store, &res_b2.image_id).unwrap();
    let sc_a = reader_a2.resolve_path("/etc/shared.conf").unwrap().unwrap();
    let sc_b = reader_b2.resolve_path("/shared.conf").unwrap().unwrap();
    assert_eq!(
        reader_a2.file_extents(sc_a).unwrap()[0].blob_id,
        reader_b2.file_extents(sc_b).unwrap()[0].blob_id
    );
}

#[test]
fn small_file_packing_vs_unpacked_deduplication_and_blob_counts() {
    let tmp = TempDir::new("pack-vs-unpack");
    let store_packed = LocalDirStore::open(tmp.path().join("packed")).expect("open packed");
    let store_unpacked = LocalDirStore::open(tmp.path().join("unpacked")).expect("open unpacked");

    // Create 1,200 tiny files: 600 unique payloads, each duplicated once in another directory.
    let layer = build_tar(|b| {
        for i in 0..600u32 {
            let payload = format!("config-entry-{i:04}-payload-{:0>96}\n", i);
            append_file(
                b,
                &format!("etc/conf.d/f{i:04}.conf"),
                payload.as_bytes(),
                0o644,
                0,
                0,
                1_700_000_000,
            );
            // Identical content under a second path (distinct inode, NOT a hardlink).
            append_file(
                b,
                &format!("usr/share/defaults/f{i:04}.conf"),
                payload.as_bytes(),
                0o644,
                0,
                0,
                1_700_000_000,
            );
        }
    });

    let manifest = br#"[{"Config":"","Layers":["layer.tar"]}]"#;
    let docker_tar = build_tar(|b| {
        append_file(b, "layer.tar", &layer, 0o644, 0, 0, 0);
        append_file(b, "manifest.json", manifest, 0o644, 0, 0, 0);
    });

    // Packed mode (cap = 64 KiB so 600 * ~120 B = ~72 KiB => 2 packed blobs instead of 600!).
    let packed_opts = IngestOptions::default()
        .with_blob_cap(64 * 1024)
        .with_pack_small_files(true);
    let packed = ingest_docker_save(&store_packed, docker_tar.as_slice(), &packed_opts)
        .expect("packed ingest");

    let unpacked_opts = IngestOptions::default()
        .with_blob_cap(64 * 1024)
        .with_pack_small_files(false);
    let unpacked = ingest_docker_save(&store_unpacked, docker_tar.as_slice(), &unpacked_opts)
        .expect("unpacked ingest");

    assert_eq!(packed.stats.file_count, 1_200);
    assert_eq!(unpacked.stats.file_count, 1_200);
    assert_eq!(packed.stats.logical_bytes, unpacked.stats.logical_bytes);

    // Intra-image dedupe cuts stored bytes in half in BOTH modes!
    assert_eq!(
        packed.stats.unique_blob_bytes * 2,
        packed.stats.logical_bytes
    );
    assert_eq!(
        unpacked.stats.unique_blob_bytes * 2,
        unpacked.stats.logical_bytes
    );

    // Packing collapses 600 unique tiny files into 2 data blobs instead of 600!
    assert_eq!(unpacked.stats.blob_count, 600);
    assert!(
        packed.stats.blob_count <= 2,
        "expected <= 2 packed blobs, got {}",
        packed.stats.blob_count
    );

    assert_envelope_gc_invariant(&store_packed, &packed.image_id);
    assert_envelope_gc_invariant(&store_unpacked, &unpacked.image_id);

    // Spot-check file reads match identically in both stores and duplicates share the exact extent.
    let rp = ImageReader::load(&store_packed, &packed.image_id).unwrap();
    let ru = ImageReader::load(&store_unpacked, &unpacked.image_id).unwrap();
    for i in [0u32, 17, 299, 599] {
        let p1 = format!("/etc/conf.d/f{i:04}.conf");
        let p2 = format!("/usr/share/defaults/f{i:04}.conf");
        let ino1_p = rp.resolve_path(&p1).unwrap().unwrap();
        let ino2_p = rp.resolve_path(&p2).unwrap().unwrap();
        assert_ne!(ino1_p, ino2_p, "distinct paths are separate inodes");
        assert_eq!(
            rp.file_extents(ino1_p).unwrap(),
            rp.file_extents(ino2_p).unwrap(),
            "duplicate small files must point to the exact same packed extent"
        );
        let ino1_u = ru.resolve_path(&p1).unwrap().unwrap();
        assert_eq!(
            rp.read_file(&store_packed, ino1_p).unwrap(),
            ru.read_file(&store_unpacked, ino1_u).unwrap()
        );
    }
}

#[test]
fn ingest_dir_and_ingest_single_binary() {
    let tmp = TempDir::new("dir-and-bin");
    let store = LocalDirStore::open(tmp.path().join("store")).expect("open store");

    // 1. `ingest_dir` with files, subdirs, symlink, hardlink (Unix), and permissions.
    let rootfs = tmp.path().join("rootfs");
    fs::create_dir_all(rootfs.join("etc")).unwrap();
    fs::create_dir_all(rootfs.join("usr/bin")).unwrap();
    fs::write(rootfs.join("etc/hostname"), b"rvisor-sandbox\n").unwrap();
    fs::write(rootfs.join("usr/bin/app"), b"#!/bin/sh\necho ok\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(
            rootfs.join("usr/bin/app"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::hard_link(rootfs.join("usr/bin/app"), rootfs.join("usr/bin/app-link")).unwrap();
        symlink("usr/bin/app", rootfs.join("init")).unwrap();
    }

    let dir_cfg = ImageConfig {
        entrypoint: vec!["/init".into()],
        working_dir: "/".into(),
        ..Default::default()
    };
    let dir_res = ingest_dir(&store, &rootfs, dir_cfg.clone(), &IngestOptions::default())
        .expect("ingest_dir");
    assert_eq!(dir_res.stats.layers_applied, 1);
    assert_envelope_gc_invariant(&store, &dir_res.image_id);

    let reader = ImageReader::load(&store, &dir_res.image_id).unwrap();
    assert_eq!(reader.config(), &dir_cfg);
    let host_ino = reader.resolve_path("/etc/hostname").unwrap().unwrap();
    assert_eq!(
        reader.read_file(&store, host_ino).unwrap(),
        b"rvisor-sandbox\n"
    );

    #[cfg(unix)]
    {
        let app = reader.resolve_path("/usr/bin/app").unwrap().unwrap();
        let app_link = reader.resolve_path("/usr/bin/app-link").unwrap().unwrap();
        assert_eq!(app, app_link, "host hardlinks must share one ImageInodeId");
        assert_eq!(reader.getattr(app).unwrap().nlink, 2);
        assert_eq!(reader.getattr(app).unwrap().mode, 0o755);

        let init_link = reader.resolve_path("/init").unwrap().unwrap();
        assert_eq!(reader.readlink(init_link).unwrap(), b"usr/bin/app");
        assert_eq!(
            reader.resolve_path_follow("/init", true).unwrap(),
            Some(app)
        );
    }

    // 2. `ingest_single_binary`.
    let bin_bytes = deterministic_bytes(130 * 1024, 55);
    let bin_cfg = ImageConfig {
        entrypoint: vec!["/usr/local/bin/busybox".into()],
        cmd: vec!["sh".into()],
        env: vec!["PATH=/usr/local/bin".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let bin_res = ingest_single_binary(
        &store,
        "/usr/local/bin/busybox",
        &bin_bytes,
        bin_cfg.clone(),
        &IngestOptions::default().with_blob_cap(64 * 1024),
    )
    .expect("ingest_single_binary");
    assert_eq!(bin_res.stats.file_count, 1);
    assert_eq!(bin_res.stats.layers_applied, 1);
    assert_eq!(bin_res.stats.blob_count, 3); // 64K + 64K + 2K
    assert_envelope_gc_invariant(&store, &bin_res.image_id);

    let bin_reader = ImageReader::load(&store, &bin_res.image_id).unwrap();
    assert_eq!(bin_reader.config(), &bin_cfg);
    let bb = bin_reader
        .resolve_path("/usr/local/bin/busybox")
        .unwrap()
        .unwrap();
    let bb_meta = bin_reader.getattr(bb).unwrap();
    assert_eq!(bb_meta.kind, InodeKind::Regular);
    assert_eq!(bb_meta.mode, 0o755);
    assert_eq!(bin_reader.read_file(&store, bb).unwrap(), bin_bytes);

    // Invalid single-binary paths must fail cleanly.
    assert!(
        ingest_single_binary(
            &store,
            "/",
            b"x",
            ImageConfig::default(),
            &IngestOptions::default()
        )
        .is_err()
    );
    assert!(
        ingest_single_binary(
            &store,
            "../escape",
            b"x",
            ImageConfig::default(),
            &IngestOptions::default()
        )
        .is_err()
    );
}

#[test]
fn corrupt_and_truncated_image_index_payloads_rejected_without_panic() {
    let tmp = TempDir::new("corrupt");
    let store = LocalDirStore::open(tmp.path()).expect("open store");

    let res = ingest_single_binary(
        &store,
        "/bin/hello",
        b"hello world",
        ImageConfig {
            entrypoint: vec!["/bin/hello".into()],
            ..Default::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest valid image");

    let env = store.get_index(&res.image_id).expect("get_index");
    let valid_payload = env.payload.clone();
    let valid_refs = env.refs.clone();

    // 1. Every strict prefix truncation 0..valid_payload.len() must return Err, never panic.
    for len in 0..valid_payload.len() {
        assert!(
            ImageIndex::decode_payload(valid_refs.clone(), &valid_payload[..len]).is_err(),
            "truncated payload of len {len} should have failed"
        );
    }

    // 2. Trailing byte must be rejected.
    let mut trailing = valid_payload.clone();
    trailing.push(0);
    assert!(ImageIndex::decode_payload(valid_refs.clone(), &trailing).is_err());

    // 3. Missing refs causes out-of-bounds ref_index rejection.
    assert!(ImageIndex::decode_payload(vec![], &valid_payload).is_err());

    // 4. Non-zero reserved flags in header rejected.
    let mut bad_flags = valid_payload.clone();
    bad_flags[6] = 1;
    assert!(matches!(
        ImageIndex::decode_payload(valid_refs.clone(), &bad_flags),
        Err(ImageError::NonZeroReserved {
            field: "header.flags",
            ..
        })
    ));

    // 5. Wrong magic & version rejected.
    let mut bad_magic = valid_payload.clone();
    bad_magic[0..4].copy_from_slice(b"XXXX");
    assert!(matches!(
        ImageIndex::decode_payload(valid_refs.clone(), &bad_magic),
        Err(ImageError::InvalidMagic { .. })
    ));

    let mut bad_ver = valid_payload.clone();
    bad_ver[4..6].copy_from_slice(&(IMAGE_VERSION + 1).to_le_bytes());
    assert!(matches!(
        ImageIndex::decode_payload(valid_refs.clone(), &bad_ver),
        Err(ImageError::UnsupportedVersion(_))
    ));

    let mut v1_ver = valid_payload.clone();
    v1_ver[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        ImageIndex::decode_payload(valid_refs.clone(), &v1_ver),
        Err(ImageError::UnsupportedVersion(1))
    ));

    // 6. Structural invariant violations in `ImageIndex::validate`:
    let valid_blob = valid_refs[0];

    // 6a. Root inode not a directory.
    let bad_root = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![],
        inodes: vec![ImageInode {
            id: ImageInodeId(1),
            kind: InodeKind::Regular,
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            nlink: 1,
            rdev_major: 0,
            rdev_minor: 0,
            data_start: 0,
            data_len: 0,
        }],
        dirents: vec![],
        extents: vec![],
        string_pool: vec![],
        xattrs: Default::default(),
    };
    assert!(bad_root.validate().is_err());

    // 6b. Unsorted directory entries.
    let unsorted_dirs = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![],
        inodes: vec![
            ImageInode {
                id: ImageInodeId(1),
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 2,
            },
            ImageInode {
                id: ImageInodeId(2),
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 0,
            },
        ],
        dirents: vec![
            ImageDirent {
                name_offset: 0,
                name_len: 1,
                child: ImageInodeId(2),
                kind: InodeKind::Regular,
            },
            ImageDirent {
                name_offset: 1,
                name_len: 1,
                child: ImageInodeId(2),
                kind: InodeKind::Regular,
            },
        ],
        extents: vec![],
        string_pool: b"ba".to_vec(),
        xattrs: Default::default(),
    };
    assert!(unsorted_dirs.validate().is_err());

    // 6c. Overlapping extents / extent past EOF.
    let overlapping_extents = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![valid_blob],
        inodes: vec![
            ImageInode {
                id: ImageInodeId(1),
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 1,
            },
            ImageInode {
                id: ImageInodeId(2),
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 10,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 2,
            },
        ],
        dirents: vec![ImageDirent {
            name_offset: 0,
            name_len: 1,
            child: ImageInodeId(2),
            kind: InodeKind::Regular,
        }],
        extents: vec![
            ImageExtent {
                file_offset: 0,
                ref_index: 0,
                blob_offset: 0,
                len: 6,
            },
            ImageExtent {
                file_offset: 4,
                ref_index: 0,
                blob_offset: 0,
                len: 4,
            },
        ],
        string_pool: b"f".to_vec(),
        xattrs: Default::default(),
    };
    assert!(overlapping_extents.validate().is_err());

    // 6d. Header claiming absurd table sizes fails without panic/OOM.
    let mut overflow_hdr = vec![0u8; IMAGE_HEADER_LEN];
    overflow_hdr[0..4].copy_from_slice(&IMAGE_MAGIC);
    overflow_hdr[4..6].copy_from_slice(&IMAGE_VERSION.to_le_bytes());
    overflow_hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
    overflow_hdr[12..16].copy_from_slice(&1u32.to_le_bytes());
    overflow_hdr[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(ImageIndex::decode_payload(vec![], &overflow_hdr).is_err());

    // 7. ImageReader typed error paths (InodeNotFound, NotADirectory, NotARegularFile, NotASymlink, NUL path).
    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    assert!(matches!(
        reader.getattr(ImageInodeId(0)),
        Err(ImageError::InodeNotFound(ImageInodeId(0)))
    ));
    assert!(matches!(
        reader.getattr(ImageInodeId(999)),
        Err(ImageError::InodeNotFound(ImageInodeId(999)))
    ));
    let hello_ino = reader.resolve_path("/bin/hello").unwrap().unwrap();
    assert!(matches!(
        reader.lookup(hello_ino, b"x"),
        Err(ImageError::NotADirectory(_))
    ));
    assert!(matches!(
        reader.readdir(hello_ino),
        Err(ImageError::NotADirectory(_))
    ));
    assert!(matches!(
        reader.readlink(hello_ino),
        Err(ImageError::NotASymlink(_))
    ));
    assert!(matches!(
        reader.file_extents(ROOT_INODE_ID),
        Err(ImageError::NotARegularFile(ROOT_INODE_ID))
    ));
    assert!(matches!(
        reader.resolve_path("/bin/\0bad"),
        Err(ImageError::InvalidPath(_))
    ));
    assert!(matches!(
        reader.resolve_path("/bin/hello/"),
        Err(ImageError::NotADirectory(_))
    ));
}

#[test]
fn edge_cases_cross_layer_hardlink_dir_whiteout_multi_manifest_and_traversal() {
    let tmp = TempDir::new("edge-cases");
    let store = LocalDirStore::open(tmp.path()).expect("open store");

    let layer1 = build_tar(|b| {
        append_file(b, "data/orig.txt", b"original", 0o644, 0, 0, 100);
        append_dir(b, "obsolete_dir/nested", 0o755, 0, 0, 100);
        append_file(b, "obsolete_dir/nested/f", b"bye", 0o644, 0, 0, 100);
        append_file(b, "same_layer.txt", b"v1", 0o644, 0, 0, 100);
    });
    let layer2 = build_tar(|b| {
        // Cross-layer hardlink targeting a file from layer 1.
        append_hardlink(b, "data/alias.txt", "data/orig.txt");
        // Single-entry whiteout removes entire directory subtree `obsolete_dir`.
        append_file(b, ".wh.obsolete_dir", b"", 0o644, 0, 0, 200);
        // Same-layer file followed by `.wh.` for that name: OCI spec preserves same-layer file.
        append_file(b, "same_layer.txt", b"v2-same-layer", 0o644, 0, 0, 200);
        append_file(b, ".wh.same_layer.txt", b"", 0o644, 0, 0, 200);
    });

    // Multi-entry manifest.json + outer archive symlink alias for a layer + gzip-wrapped outer tar!
    let manifest = br#"[
        { "Config": "", "RepoTags": ["img:one"], "Layers": ["l1/layer.tar"] },
        { "Config": "", "RepoTags": ["img:two"], "Layers": ["l1_alias/layer.tar", "l2/layer.tar"] }
    ]"#;
    let docker_tar_gz = gzip_bytes(&build_tar(|b| {
        append_file(b, "l1/layer.tar", &layer1, 0o644, 0, 0, 0);
        append_symlink(b, "l1_alias/layer.tar", "../l1/layer.tar", 0, 0, 0);
        append_file(b, "l2/layer.tar", &layer2, 0o644, 0, 0, 0);
        append_file(b, "manifest.json", manifest, 0o644, 0, 0, 0);
    }));

    let res = ingest_docker_save(
        &store,
        docker_tar_gz.as_slice(),
        &IngestOptions::default().with_repo_tag("img:two"),
    )
    .expect("ingest second manifest entry");
    assert_eq!(res.stats.layers_applied, 2);
    assert_envelope_gc_invariant(&store, &res.image_id);

    let reader = ImageReader::load(&store, &res.image_id).unwrap();
    let orig = reader.resolve_path("/data/orig.txt").unwrap().unwrap();
    let alias = reader.resolve_path("/data/alias.txt").unwrap().unwrap();
    assert_eq!(orig, alias);
    assert_eq!(reader.getattr(orig).unwrap().nlink, 2);
    assert!(reader.resolve_path("/obsolete_dir").unwrap().is_none());
    let same = reader.resolve_path("/same_layer.txt").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, same).unwrap(), b"v2-same-layer");

    // Root-escaping path traversal in a layer MUST be rejected cleanly.
    let evil_layer = build_tar(|b| {
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(4);
        hdr.set_mode(0o644);
        // Write raw path bytes directly to bypass tar::Builder's path check.
        let path_bytes = b"../../etc/evil";
        hdr.as_gnu_mut().unwrap().name[..path_bytes.len()].copy_from_slice(path_bytes);
        hdr.set_cksum();
        b.append(&hdr, &b"evil"[..]).unwrap();
    });
    let evil_save = build_tar(|b| {
        append_file(b, "layer.tar", &evil_layer, 0o644, 0, 0, 0);
        append_file(
            b,
            "manifest.json",
            br#"[{"Config":"","Layers":["layer.tar"]}]"#,
            0o644,
            0,
            0,
            0,
        );
    });
    assert!(matches!(
        ingest_docker_save(&store, evil_save.as_slice(), &IngestOptions::default()),
        Err(ImageError::InvalidPath(_))
    ));
}

#[test]
fn ten_thousand_small_files_packing_measurement() {
    use std::time::Instant;

    let tmp = TempDir::new("10k-small");
    let store_packed = LocalDirStore::open(tmp.path().join("packed")).expect("open packed");
    let store_unpacked = LocalDirStore::open(tmp.path().join("unpacked")).expect("open unpacked");

    // 10,000 tiny `/etc` and `/usr` files (1.5 KiB each = ~15 MiB logical, 20% duplicate content).
    let mut layer = Vec::new();
    {
        let mut b = Builder::new(&mut layer);
        for i in 0..10_000u32 {
            // 8,000 unique files + 2,000 duplicates sharing content with 0..2000.
            let content_id = if i < 8_000 { i } else { i - 8_000 };
            let mut payload = vec![0u8; 1536];
            let tag = format!("file-content-{content_id:05}-");
            for chunk in payload.chunks_mut(tag.len()) {
                chunk.copy_from_slice(&tag.as_bytes()[..chunk.len()]);
            }
            let dir = if i < 5_000 { "etc/d" } else { "usr/share/d" };
            let bucket = i / 200;
            append_file(
                &mut b,
                &format!("{dir}{bucket:02}/item_{i:05}.cfg"),
                &payload,
                0o644,
                0,
                0,
                1_700_000_000,
            );
        }
        b.finish().unwrap();
    }
    let docker_tar = build_tar(|b| {
        append_file(b, "layer.tar", &layer, 0o644, 0, 0, 0);
        append_file(
            b,
            "manifest.json",
            br#"[{"Config":"","Layers":["layer.tar"]}]"#,
            0o644,
            0,
            0,
            0,
        );
    });

    let t0 = Instant::now();
    let packed = ingest_docker_save(
        &store_packed,
        docker_tar.as_slice(),
        &IngestOptions::default().with_pack_small_files(true),
    )
    .expect("packed 10k ingest");
    let packed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    let t1 = Instant::now();
    let unpacked = ingest_docker_save(
        &store_unpacked,
        docker_tar.as_slice(),
        &IngestOptions::default().with_pack_small_files(false),
    )
    .expect("unpacked 10k ingest");
    let unpacked_ms = t1.elapsed().as_secs_f64() * 1_000.0;

    eprintln!(
        "10k small files (1.5 KiB each, 8k unique + 2k dup): \
         packed={{blobs={}, unique_bytes={}, logical_bytes={}, inodes={}, time_ms={:.1}}} \
         unpacked={{blobs={}, unique_bytes={}, logical_bytes={}, inodes={}, time_ms={:.1}}}",
        packed.stats.blob_count,
        packed.stats.unique_blob_bytes,
        packed.stats.logical_bytes,
        packed.stats.inode_count,
        packed_ms,
        unpacked.stats.blob_count,
        unpacked.stats.unique_blob_bytes,
        unpacked.stats.logical_bytes,
        unpacked.stats.inode_count,
        unpacked_ms,
    );

    assert_eq!(packed.stats.file_count, 10_000);
    assert_eq!(unpacked.stats.file_count, 10_000);
    assert_eq!(packed.stats.logical_bytes, 10_000 * 1536);
    assert_eq!(packed.stats.unique_blob_bytes, 8_000 * 1536);
    assert_eq!(unpacked.stats.unique_blob_bytes, 8_000 * 1536);
    // 8,000 * 1,536 B = 12,288,000 B (~11.7 MiB) => exactly 2 blobs at 8 MiB cap vs 8,000 blobs!
    assert_eq!(packed.stats.blob_count, 2);
    assert_eq!(unpacked.stats.blob_count, 8_000);

    // Verify envelope GC invariant and random spot-read in packed image.
    assert_envelope_gc_invariant(&store_packed, &packed.image_id);
    let rp = ImageReader::load(&store_packed, &packed.image_id).unwrap();
    let orig_ino = rp.resolve_path("/etc/d00/item_00042.cfg").unwrap().unwrap();
    let dup_ino = rp
        .resolve_path("/usr/share/d40/item_08042.cfg")
        .unwrap()
        .unwrap();
    assert_eq!(
        rp.file_extents(orig_ino).unwrap(),
        rp.file_extents(dup_ino).unwrap()
    );
    assert_eq!(
        rp.read_file(&store_packed, orig_ino).unwrap(),
        rp.read_file(&store_packed, dup_ino).unwrap()
    );
}
