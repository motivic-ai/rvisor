#![forbid(unsafe_code)]

//! Library tests for build context upload (`rvisor_image::context_upload`).

use std::fs::{self, File, FileTimes};
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use rvisor_blob::{BlobStore, LocalDirStore, hash_data, hex_decode_32, hex_encode};
use rvisor_image::context_upload::{
    CommitResult, ContextEntry, ContextEntryKind, ContextUploadError, ContextUploadOptions, commit,
    data_blob_id, ingest_tar, listing, missing, put_files,
};
use rvisor_image::format::{MAX_NAME_LEN, MAX_PATH_LEN};
use rvisor_image::{ImageReader, IngestOptions, ingest_build_context};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-ctx-upload-{label}-{}-{seq}",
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

fn frame_files(files: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for data in files {
        let len = u32::try_from(data.len()).expect("fits in u32");
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

enum TarSpec<'a> {
    File {
        path: &'a str,
        mode: u32,
        mtime: u64,
        pax_mtime: Option<&'a str>,
        data: &'a [u8],
    },
    Dir {
        path: &'a str,
        mode: u32,
        mtime: u64,
        pax_mtime: Option<&'a str>,
    },
    Symlink {
        path: &'a str,
        mode: u32,
        mtime: u64,
        pax_mtime: Option<&'a str>,
        target: &'a str,
    },
    Hardlink {
        path: &'a str,
        target: &'a str,
    },
    Special {
        path: &'a str,
        kind: tar::EntryType,
    },
}

fn build_tar(specs: &[TarSpec<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for spec in specs {
        match spec {
            TarSpec::File {
                path,
                mode,
                mtime,
                pax_mtime,
                data,
            } => {
                if let Some(pm) = pax_mtime {
                    builder
                        .append_pax_extensions([("mtime", pm.as_bytes())])
                        .unwrap();
                }
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(*mode);
                header.set_uid(1000);
                header.set_gid(1000);
                header.set_mtime(*mtime);
                header.set_size(data.len() as u64);
                builder.append_data(&mut header, *path, *data).unwrap();
            }
            TarSpec::Dir {
                path,
                mode,
                mtime,
                pax_mtime,
            } => {
                if let Some(pm) = pax_mtime {
                    builder
                        .append_pax_extensions([("mtime", pm.as_bytes())])
                        .unwrap();
                }
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(*mode);
                header.set_uid(1000);
                header.set_gid(1000);
                header.set_mtime(*mtime);
                header.set_size(0);
                builder
                    .append_data(&mut header, *path, std::io::empty())
                    .unwrap();
            }
            TarSpec::Symlink {
                path,
                mode,
                mtime,
                pax_mtime,
                target,
            } => {
                if let Some(pm) = pax_mtime {
                    builder
                        .append_pax_extensions([("mtime", pm.as_bytes())])
                        .unwrap();
                }
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(*mode);
                header.set_uid(1000);
                header.set_gid(1000);
                header.set_mtime(*mtime);
                header.set_size(0);
                builder.append_link(&mut header, *path, *target).unwrap();
            }
            TarSpec::Hardlink { path, target } => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Link);
                header.set_mode(0);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                header.set_size(0);
                builder.append_link(&mut header, *path, *target).unwrap();
            }
            TarSpec::Special { path, kind } => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_mode(0o660);
                header.set_uid(0);
                header.set_gid(0);
                header.set_mtime(0);
                header.set_size(0);
                if matches!(kind, tar::EntryType::Char | tar::EntryType::Block) {
                    header.set_device_major(1).unwrap();
                    header.set_device_minor(3).unwrap();
                }
                builder
                    .append_data(&mut header, *path, std::io::empty())
                    .unwrap();
            }
        }
    }
    builder.into_inner().unwrap()
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(seed).wrapping_mul(0x517c_c1b7_2722_0a95);
    if state == 0 {
        state = 1;
    }
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push((state >> 56) as u8);
    }
    out
}

#[test]
fn digest_vectors_match_rvisor_blob_hash_data_and_listing() {
    let empty: &[u8] = b"";
    let abc: &[u8] = b"abc";
    let two_leaves: Vec<u8> = (0u8..=255).cycle().take(256 * 400).collect();
    assert_eq!(two_leaves.len(), 102_400);

    let cases: &[(&[u8], &str)] = &[
        (
            empty,
            "d74199485cf4e3393edc09d7a25985801a5bc99758746032227aee2342880e11",
        ),
        (
            abc,
            "1def0187bbcf8f610ca726aefb12bb57180d73106f22f8916909d95c92dadf0f",
        ),
        (
            &two_leaves,
            "021e06d53bf75c9f935889de8a69677d2de4534e128808983e41fe018df0e7fe",
        ),
    ];

    for &(data, expected_hex) in cases {
        let id = hash_data(data);
        assert_eq!(hex_encode(&id.digest), expected_hex);
    }

    // Also verify streaming Sha256Leaf in `listing` matches `hash_data` for these vectors plus
    // a > 1 MiB multi-chunk file.
    let multi_chunk = deterministic_bytes(1_500_000, 7);
    let multi_hex = hex_encode(&hash_data(&multi_chunk).digest);

    let tmp = TempDir::new("vectors");
    let store = LocalDirStore::open(tmp.path()).unwrap();
    let opts = ContextUploadOptions::default();

    let stream = frame_files(&[empty, abc, &two_leaves, &multi_chunk]);
    let put = put_files(&store, Cursor::new(stream), &opts).unwrap();
    assert_eq!(put.stored, 4);
    assert_eq!(
        put.bytes,
        (empty.len() + abc.len() + two_leaves.len() + multi_chunk.len()) as u64
    );

    let entries = vec![
        ContextEntry {
            path: "a_empty".into(),
            mode: 0o644,
            mtime: 100,
            kind: ContextEntryKind::File {
                size: 0,
                digest: hash_data(empty).digest,
            },
        },
        ContextEntry {
            path: "b_abc".into(),
            mode: 0o644,
            mtime: 100,
            kind: ContextEntryKind::File {
                size: 3,
                digest: hash_data(abc).digest,
            },
        },
        ContextEntry {
            path: "c_two_leaves".into(),
            mode: 0o644,
            mtime: 100,
            kind: ContextEntryKind::File {
                size: two_leaves.len() as u64,
                digest: hash_data(&two_leaves).digest,
            },
        },
        ContextEntry {
            path: "d_multi_chunk".into(),
            mode: 0o644,
            mtime: 100,
            kind: ContextEntryKind::File {
                size: multi_chunk.len() as u64,
                digest: hash_data(&multi_chunk).digest,
            },
        },
    ];

    let CommitResult::Committed { context_id, .. } = commit(&store, &entries, &opts).unwrap()
    else {
        panic!("expected committed");
    };
    let listed = listing(&store, &context_id).unwrap();
    assert_eq!(listed, entries);
    if let ContextEntryKind::File { digest, .. } = &listed[3].kind {
        assert_eq!(hex_encode(digest), multi_hex);
    } else {
        panic!("expected file");
    }
}

#[test]
fn generated_tree_matches_across_tar_digest_and_listing() {
    // Use cheap small_file_threshold (4 KiB) and blob_cap (16 KiB) so the tree exercises:
    // - empty file
    // - small packed files (<= 4 KiB)
    // - medium standalone file (> 4 KiB, <= 16 KiB)
    // - large split file (> 16 KiB, 3 chunks)
    let opts = ContextUploadOptions {
        ingest: IngestOptions::default()
            .with_small_file_threshold(4 * 1024)
            .with_blob_cap(16 * 1024),
        ..ContextUploadOptions::default()
    };

    let small_a = deterministic_bytes(512, 1);
    let small_b = deterministic_bytes(3000, 2);
    let medium = deterministic_bytes(10_000, 3);
    let large = deterministic_bytes(40_000, 4);
    let non_ascii_data = b"hello utf8 world\n".as_slice();

    let mut manifest = vec![
        ContextEntry {
            path: "empty.txt".into(),
            mode: 0o640,
            mtime: 1_700_000_001,
            kind: ContextEntryKind::File {
                size: 0,
                digest: hash_data(b"").digest,
            },
        },
        ContextEntry {
            path: "empty_dir".into(),
            mode: 0o751,
            mtime: 1_700_000_002,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "nested".into(),
            mode: 0o750,
            mtime: 1_700_000_003,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "nested/deep".into(),
            mode: 0o1755,
            mtime: 1_700_000_004,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "nested/deep/small_a.bin".into(),
            mode: 0o755,
            mtime: 1_700_000_005,
            kind: ContextEntryKind::File {
                size: small_a.len() as u64,
                digest: hash_data(&small_a).digest,
            },
        },
        ContextEntry {
            path: "nested/deep/medium.bin".into(),
            mode: 0o644,
            mtime: 1_700_000_006,
            kind: ContextEntryKind::File {
                size: medium.len() as u64,
                digest: hash_data(&medium).digest,
            },
        },
        ContextEntry {
            path: "nested/deep/large.bin".into(),
            mode: 0o4755,
            mtime: 1_700_000_007,
            kind: ContextEntryKind::File {
                size: large.len() as u64,
                digest: hash_data(&large).digest,
            },
        },
        ContextEntry {
            path: "nested/small_b.txt".into(),
            mode: 0o600,
            mtime: 1_700_000_008,
            kind: ContextEntryKind::File {
                size: small_b.len() as u64,
                digest: hash_data(&small_b).digest,
            },
        },
        ContextEntry {
            path: "link".into(),
            mode: 0o777,
            mtime: 1_700_000_009,
            kind: ContextEntryKind::Symlink {
                target: "nested/deep/small_a.bin".into(),
            },
        },
        ContextEntry {
            path: "café".into(),
            mode: 0o755,
            mtime: 1_700_000_010,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "café/日本語.txt".into(),
            mode: 0o644,
            mtime: 1_700_000_011,
            kind: ContextEntryKind::File {
                size: non_ascii_data.len() as u64,
                digest: hash_data(non_ascii_data).digest,
            },
        },
    ];
    manifest.sort_by(|a, b| a.path.cmp(&b.path));

    let tar_bytes = build_tar(&[
        TarSpec::File {
            path: "empty.txt",
            mode: 0o640,
            mtime: 1_700_000_001,
            pax_mtime: None,
            data: b"",
        },
        TarSpec::Dir {
            path: "empty_dir",
            mode: 0o751,
            mtime: 1_700_000_002,
            pax_mtime: None,
        },
        TarSpec::Dir {
            path: "nested",
            mode: 0o750,
            mtime: 1_700_000_003,
            pax_mtime: None,
        },
        TarSpec::Dir {
            path: "nested/deep",
            mode: 0o1755,
            mtime: 1_700_000_004,
            pax_mtime: None,
        },
        TarSpec::File {
            path: "nested/deep/small_a.bin",
            mode: 0o755,
            mtime: 1_700_000_005,
            pax_mtime: None,
            data: &small_a,
        },
        TarSpec::File {
            path: "nested/deep/medium.bin",
            mode: 0o644,
            mtime: 1_700_000_006,
            pax_mtime: None,
            data: &medium,
        },
        TarSpec::File {
            path: "nested/deep/large.bin",
            mode: 0o4755,
            mtime: 1_700_000_007,
            pax_mtime: None,
            data: &large,
        },
        TarSpec::File {
            path: "nested/small_b.txt",
            mode: 0o600,
            mtime: 1_700_000_008,
            pax_mtime: None,
            data: &small_b,
        },
        TarSpec::Symlink {
            path: "link",
            mode: 0o777,
            mtime: 1_700_000_009,
            pax_mtime: None,
            target: "nested/deep/small_a.bin",
        },
        TarSpec::Dir {
            path: "café",
            mode: 0o755,
            mtime: 1_700_000_010,
            pax_mtime: None,
        },
        TarSpec::File {
            path: "café/日本語.txt",
            mode: 0o644,
            mtime: 1_700_000_011,
            pax_mtime: None,
            data: non_ascii_data,
        },
    ]);

    // Store 1: digest upload (`put_files` + `commit`).
    let tmp_digest = TempDir::new("tree-digest");
    let store_digest = LocalDirStore::open(tmp_digest.path()).unwrap();
    let stream = frame_files(&[b"", &small_a, &small_b, &medium, &large, non_ascii_data]);
    let put_res = put_files(&store_digest, Cursor::new(stream), &opts).unwrap();
    let CommitResult::Committed {
        context_id: digest_id,
        store_put_bytes: commit_put_bytes,
        ..
    } = commit(&store_digest, &manifest, &opts).unwrap()
    else {
        panic!("expected commit to succeed");
    };

    // Store 2: tar upload (`ingest_tar`).
    let tmp_tar = TempDir::new("tree-tar");
    let store_tar = LocalDirStore::open(tmp_tar.path()).unwrap();
    let tar_res = ingest_tar(&store_tar, Cursor::new(&tar_bytes), &opts).unwrap();

    assert_eq!(digest_id, tar_res.context_id);
    assert_eq!(listing(&store_digest, &digest_id).unwrap(), manifest);
    assert_eq!(listing(&store_tar, &tar_res.context_id).unwrap(), manifest);

    // Per-file blobs stay in store after commit:
    // - `put_files` writes all file bytes (512 + 3000 + 10000 + 40000 + 17 = 53529 bytes)
    // - `commit` writes packed small files (512 + 3000 + 17 = 3529), split chunks of `large`
    //   (40000), and the RVIM index envelope, while reusing `medium` (10000) directly.
    // - `ingest_tar` writes packed small files (3529), `medium` (10000), split chunks of `large`
    //   (40000), and the RVIM index envelope.
    let expected_total_files =
        (small_a.len() + small_b.len() + medium.len() + large.len() + non_ascii_data.len()) as u64;
    assert_eq!(put_res.store_put_bytes, expected_total_files);
    assert_eq!(
        commit_put_bytes + medium.len() as u64,
        tar_res.store_put_bytes
    );
    // Print measured values (visible with --nocapture if inspected).
    eprintln!(
        "MEASURED_TREE_BYTES: put_files={} commit={} ingest_tar={} medium_reused={}",
        put_res.store_put_bytes,
        commit_put_bytes,
        tar_res.store_put_bytes,
        medium.len(),
    );
}

#[test]
fn ingest_build_context_equality_and_root_mtime_difference() {
    let opts = ContextUploadOptions {
        ingest: IngestOptions::default()
            .with_small_file_threshold(4 * 1024)
            .with_blob_cap(16 * 1024),
        ..ContextUploadOptions::default()
    };

    let tmp = TempDir::new("build-ctx-eq");
    let tree_dir = tmp.path().join("tree");
    fs::create_dir_all(tree_dir.join("sub")).unwrap();

    let small = deterministic_bytes(600, 11);
    let large = deterministic_bytes(20_000, 12);
    let file_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_123);
    let dir_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_200);

    let p_small = tree_dir.join("sub/small.txt");
    let p_large = tree_dir.join("large.bin");
    fs::write(&p_small, &small).unwrap();
    fs::write(&p_large, &large).unwrap();
    fs::set_permissions(&p_small, fs::Permissions::from_mode(0o640)).unwrap();
    fs::set_permissions(&p_large, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(tree_dir.join("sub"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&tree_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let ft_file = FileTimes::new().set_modified(file_mtime);
    File::options()
        .write(true)
        .open(&p_small)
        .unwrap()
        .set_times(ft_file)
        .unwrap();
    File::options()
        .write(true)
        .open(&p_large)
        .unwrap()
        .set_times(ft_file)
        .unwrap();
    // Set directory mtimes (works on Linux via futimens on an O_RDONLY dir fd).
    let ft_dir = FileTimes::new().set_modified(dir_mtime);
    File::open(tree_dir.join("sub"))
        .unwrap()
        .set_times(ft_dir)
        .unwrap();

    let manifest = vec![
        ContextEntry {
            path: "large.bin".into(),
            mode: 0o755,
            mtime: 1_700_000_123,
            kind: ContextEntryKind::File {
                size: large.len() as u64,
                digest: hash_data(&large).digest,
            },
        },
        ContextEntry {
            path: "sub".into(),
            mode: 0o750,
            mtime: 1_700_000_200,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "sub/small.txt".into(),
            mode: 0o640,
            mtime: 1_700_000_123,
            kind: ContextEntryKind::File {
                size: small.len() as u64,
                digest: hash_data(&small).digest,
            },
        },
    ];

    let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
    put_files(&store, Cursor::new(frame_files(&[&small, &large])), &opts).unwrap();
    let CommitResult::Committed {
        context_id: commit_id,
        ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };

    // 1. With a non-zero root mtime (default on a newly created directory), `ingest_build_context`
    //    differs ONLY in root inode `inodes[0].mtime_sec` (and `mtime_nsec` if non-zero).
    let ft_root_nonzero = FileTimes::new().set_modified(dir_mtime);
    File::open(&tree_dir)
        .unwrap()
        .set_times(ft_root_nonzero)
        .unwrap();
    let ctx_nonzero = ingest_build_context(&store, &tree_dir, &opts.ingest).unwrap();
    assert_ne!(ctx_nonzero.image_id, commit_id);

    let commit_reader = ImageReader::load(&store, &commit_id).unwrap();
    let mut normalized_index = ctx_nonzero.reader.index().clone();
    assert_eq!(normalized_index.inodes[0].mtime_sec, 1_700_000_200);
    assert_eq!(commit_reader.index().inodes[0].mtime_sec, 0);
    normalized_index.inodes[0].mtime_sec = 0;
    normalized_index.inodes[0].mtime_nsec = 0;
    assert_eq!(&normalized_index, commit_reader.index());

    // 2. When the host root directory itself has mode 0o755 and mtime 0 (Unix epoch),
    //    `ingest_build_context` produces the EXACT same BlobId as `commit` and `ingest_tar`.
    let ft_root_zero = FileTimes::new().set_modified(UNIX_EPOCH);
    File::open(&tree_dir)
        .unwrap()
        .set_times(ft_root_zero)
        .unwrap();
    let ctx_zero = ingest_build_context(&store, &tree_dir, &opts.ingest).unwrap();
    assert_eq!(ctx_zero.image_id, commit_id);
}

#[test]
fn tar_omitted_dirs_reordered_entries_pax_fractional_mtimes_and_hardlinks() {
    let tmp = TempDir::new("tar-canon");
    let store = LocalDirStore::open(tmp.path()).unwrap();
    let opts = ContextUploadOptions::default();

    let data_a = b"alpha content";
    let data_b = b"beta content";

    // Canonical manifest: omits parent dir `a/b` (so implicit 0o755, mtime 0), includes explicit
    // dir `c` with non-default mode/mtime, and includes a second file with identical content to
    // test hardlink equivalence.
    let manifest = vec![
        ContextEntry {
            path: "a/b/file1.txt".into(),
            mode: 0o644,
            mtime: 1_700_000_042,
            kind: ContextEntryKind::File {
                size: data_a.len() as u64,
                digest: hash_data(data_a).digest,
            },
        },
        ContextEntry {
            path: "c".into(),
            mode: 0o700,
            mtime: 1_700_000_099,
            kind: ContextEntryKind::Directory,
        },
        ContextEntry {
            path: "c/file2.txt".into(),
            mode: 0o755,
            mtime: 1_700_000_050,
            kind: ContextEntryKind::File {
                size: data_b.len() as u64,
                digest: hash_data(data_b).digest,
            },
        },
        ContextEntry {
            path: "c/hardcopy.txt".into(),
            mode: 0o644,
            mtime: 1_700_000_042,
            kind: ContextEntryKind::File {
                size: data_a.len() as u64,
                digest: hash_data(data_a).digest,
            },
        },
    ];

    put_files(&store, Cursor::new(frame_files(&[data_a, data_b])), &opts).unwrap();
    let CommitResult::Committed {
        context_id: expected_id,
        ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };

    // Tar with:
    // - root `.` entry (different mode/mtime, must be ignored)
    // - leading `./` prefixes
    // - omitted `a` and `a/b` directory entries
    // - `c/file2.txt` BEFORE explicit directory `c/`
    // - fractional PAX mtimes (`1700000042.987654321`, `1700000050.5`, `1700000099.123`)
    // - hardlink `c/hardcopy.txt` -> `./a/b/file1.txt`
    let tar_bytes = build_tar(&[
        TarSpec::Dir {
            path: ".",
            mode: 0o700,
            mtime: 999_999,
            pax_mtime: None,
        },
        TarSpec::File {
            path: "./c/file2.txt",
            mode: 0o755,
            mtime: 1_700_000_050,
            pax_mtime: Some("1700000050.5"),
            data: data_b,
        },
        TarSpec::File {
            path: "./a/b/file1.txt",
            mode: 0o644,
            mtime: 1_700_000_042,
            pax_mtime: Some("1700000042.987654321"),
            data: data_a,
        },
        TarSpec::Dir {
            path: "./c/",
            mode: 0o700,
            mtime: 1_700_000_099,
            pax_mtime: Some("1700000099.123"),
        },
        TarSpec::Hardlink {
            path: "c/hardcopy.txt",
            target: "./a/b/file1.txt",
        },
    ]);

    let tar_res = ingest_tar(&store, Cursor::new(&tar_bytes), &opts).unwrap();
    assert_eq!(tar_res.context_id, expected_id);

    // Listing includes the synthesized implicit parent directories `a` and `a/b` with 0o755, mtime 0.
    let listed = listing(&store, &tar_res.context_id).unwrap();
    assert_eq!(listed.len(), 6);
    assert_eq!(
        listed[0],
        ContextEntry {
            path: "a".into(),
            mode: 0o755,
            mtime: 0,
            kind: ContextEntryKind::Directory,
        }
    );
    assert_eq!(
        listed[1],
        ContextEntry {
            path: "a/b".into(),
            mode: 0o755,
            mtime: 0,
            kind: ContextEntryKind::Directory,
        }
    );
}

#[test]
fn missing_commit_writes_nothing_and_repeat_uploads_write_zero_bytes() {
    let tmp = TempDir::new("missing-repeat");
    let store = LocalDirStore::open(tmp.path()).unwrap();
    let opts = ContextUploadOptions::default();

    let d1 = b"first file bytes";
    let d2 = b"second file bytes";
    let h1 = hash_data(d1).digest;
    let h2 = hash_data(d2).digest;

    let manifest = vec![
        ContextEntry {
            path: "one.txt".into(),
            mode: 0o644,
            mtime: 10,
            kind: ContextEntryKind::File {
                size: d1.len() as u64,
                digest: h1,
            },
        },
        ContextEntry {
            path: "two.txt".into(),
            mode: 0o644,
            mtime: 20,
            kind: ContextEntryKind::File {
                size: d2.len() as u64,
                digest: h2,
            },
        },
        // Duplicate digest in manifest: should only be reported once in `Missing`.
        ContextEntry {
            path: "two_copy.txt".into(),
            mode: 0o644,
            mtime: 20,
            kind: ContextEntryKind::File {
                size: d2.len() as u64,
                digest: h2,
            },
        },
    ];

    assert_eq!(missing(&store, &[h1, h2, h1], &opts).unwrap(), vec![h1, h2]);

    // Store only `d1`; `commit` must report `[h2]` and write nothing to the store.
    let put1 = put_files(&store, Cursor::new(frame_files(&[d1])), &opts).unwrap();
    assert_eq!(put1.stored, 1);
    assert_eq!(put1.bytes, d1.len() as u64);
    assert_eq!(put1.store_put_bytes, d1.len() as u64);

    let before = store.list(None).unwrap();
    assert_eq!(
        commit(&store, &manifest, &opts).unwrap(),
        CommitResult::Missing(vec![h2])
    );
    assert_eq!(store.list(None).unwrap(), before, "store must be unchanged");

    // Upload `d2` (along with already-stored `d1`): only `d2` counts as newly written bytes.
    let put2 = put_files(&store, Cursor::new(frame_files(&[d1, d2])), &opts).unwrap();
    assert_eq!(put2.stored, 2);
    assert_eq!(put2.bytes, (d1.len() + d2.len()) as u64);
    assert_eq!(put2.store_put_bytes, d2.len() as u64);

    // Repeat `put_files` of already-stored files reports zero new bytes.
    let put3 = put_files(&store, Cursor::new(frame_files(&[d1, d2])), &opts).unwrap();
    assert_eq!(put3.stored, 2);
    assert_eq!(put3.bytes, (d1.len() + d2.len()) as u64);
    assert_eq!(put3.store_put_bytes, 0);

    assert!(missing(&store, &[h1, h2], &opts).unwrap().is_empty());

    // First commit succeeds and writes packed data + index.
    let CommitResult::Committed {
        context_id: id1,
        store_put_bytes: first_commit_bytes,
        ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };
    assert!(first_commit_bytes > 0);

    // Second commit of the same manifest returns the same id and writes nothing new.
    let CommitResult::Committed {
        context_id: id2,
        store_put_bytes: second_commit_bytes,
        ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };
    assert_eq!(id1, id2);
    assert_eq!(second_commit_bytes, 0);
}

#[test]
fn one_changed_file_writes_only_changed_file_and_index() {
    let tmp = TempDir::new("one-changed");
    let store = LocalDirStore::open(tmp.path()).unwrap();
    let opts = ContextUploadOptions::default();

    // 5 files of 100 KiB each (> 64 KiB small_file_threshold, <= 8 MiB blob_cap) = 500 KiB total.
    let file_size = 100 * 1024;
    let files: Vec<Vec<u8>> = (0..5u8)
        .map(|i| deterministic_bytes(file_size, i))
        .collect();
    let mut manifest: Vec<ContextEntry> = files
        .iter()
        .enumerate()
        .map(|(i, data)| ContextEntry {
            path: format!("f{i}.bin"),
            mode: 0o644,
            mtime: 1_700_000_000,
            kind: ContextEntryKind::File {
                size: data.len() as u64,
                digest: hash_data(data).digest,
            },
        })
        .collect();

    let slices: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
    put_files(&store, Cursor::new(frame_files(&slices)), &opts).unwrap();
    let CommitResult::Committed {
        context_id: id1, ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };

    // Change only file 2.
    let modified = deterministic_bytes(file_size, 99);
    manifest[2] = ContextEntry {
        path: "f2.bin".into(),
        mode: 0o644,
        mtime: 1_700_000_001,
        kind: ContextEntryKind::File {
            size: modified.len() as u64,
            digest: hash_data(&modified).digest,
        },
    };

    let put_mod = put_files(&store, Cursor::new(frame_files(&[&modified])), &opts).unwrap();
    assert_eq!(put_mod.store_put_bytes, file_size as u64);

    let CommitResult::Committed {
        context_id: id2,
        store_put_bytes: commit_mod_bytes,
        ..
    } = commit(&store, &manifest, &opts).unwrap()
    else {
        panic!("expected committed");
    };
    assert_ne!(id1, id2);
    // `commit` reuses the 100 KiB blob already stored by `put_files`, so `commit` only writes the
    // small RVIM index blob (~a few hundred bytes).
    let index_bytes = store.head(&id2).unwrap().unwrap().size;
    assert_eq!(commit_mod_bytes, index_bytes);
    let total_digest_new = put_mod.store_put_bytes + commit_mod_bytes;
    assert_eq!(total_digest_new, file_size as u64 + index_bytes);

    // Same check via `ingest_tar` into a fresh store with v1 already ingested:
    let tmp_tar = TempDir::new("one-changed-tar");
    let store_tar = LocalDirStore::open(tmp_tar.path()).unwrap();
    let tar1 = build_tar(
        &files
            .iter()
            .enumerate()
            .map(|(i, data)| TarSpec::File {
                path: Box::leak(format!("f{i}.bin").into_boxed_str()),
                mode: 0o644,
                mtime: 1_700_000_000,
                pax_mtime: None,
                data,
            })
            .collect::<Vec<_>>(),
    );
    let r1 = ingest_tar(&store_tar, Cursor::new(&tar1), &opts).unwrap();
    assert_eq!(r1.context_id, id1);

    let mut files2 = files;
    files2[2] = modified;
    let tar2 = build_tar(
        &files2
            .iter()
            .enumerate()
            .map(|(i, data)| TarSpec::File {
                path: Box::leak(format!("f{i}.bin").into_boxed_str()),
                mode: 0o644,
                mtime: if i == 2 { 1_700_000_001 } else { 1_700_000_000 },
                pax_mtime: None,
                data,
            })
            .collect::<Vec<_>>(),
    );
    let r2 = ingest_tar(&store_tar, Cursor::new(&tar2), &opts).unwrap();
    assert_eq!(r2.context_id, id2);
    assert_eq!(r2.store_put_bytes, file_size as u64 + index_bytes);
}

#[test]
fn refusals_for_invalid_paths_duplicates_size_mismatch_hex_devices_and_truncation() {
    let tmp = TempDir::new("refusals");
    let store = LocalDirStore::open(tmp.path()).unwrap();
    let opts = ContextUploadOptions::default();

    let payload = b"hello";
    let digest = hash_data(payload).digest;
    put_files(&store, Cursor::new(frame_files(&[payload])), &opts).unwrap();

    let mk_file = |path: &str| ContextEntry {
        path: path.into(),
        mode: 0o644,
        mtime: 0,
        kind: ContextEntryKind::File {
            size: payload.len() as u64,
            digest,
        },
    };

    // Invalid paths in `commit`.
    for bad_path in [
        "",
        ".",
        "..",
        "../escape",
        "a/../b",
        "/abs/path",
        "a/",
        "a//b",
        "./a",
        "a/./b",
        "a\0b",
    ] {
        let err = commit(&store, &[mk_file(bad_path)], &opts).unwrap_err();
        assert!(
            matches!(err, ContextUploadError::InvalidInput(_)),
            "expected InvalidInput for {bad_path:?}, got {err:?}"
        );
    }

    // Duplicate path in `commit`.
    let err = commit(&store, &[mk_file("dup"), mk_file("dup")], &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));

    // Entry beneath a file (both orderings) and beneath a symlink in `commit`.
    let err = commit(&store, &[mk_file("f"), mk_file("f/child")], &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));
    let err = commit(&store, &[mk_file("f/child"), mk_file("f")], &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));
    let sym = ContextEntry {
        path: "s".into(),
        mode: 0o777,
        mtime: 0,
        kind: ContextEntryKind::Symlink {
            target: "target".into(),
        },
    };
    let err = commit(&store, &[sym, mk_file("s/child")], &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));

    // Size mismatch in `commit`.
    let wrong_size = ContextEntry {
        path: "mismatch".into(),
        mode: 0o644,
        mtime: 0,
        kind: ContextEntryKind::File {
            size: (payload.len() + 1) as u64,
            digest,
        },
    };
    let err = commit(&store, &[wrong_size], &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));

    // Bad hex digests rejected strictly by `hex_decode_32`.
    assert!(hex_decode_32("not-hex").is_err());
    assert!(hex_decode_32(&"A".repeat(64)).is_err()); // uppercase rejected
    assert!(hex_decode_32(&"a".repeat(63)).is_err());
    assert!(hex_decode_32(&"a".repeat(65)).is_err());

    // Tar refusals: `..`, absolute path, duplicate, entry beneath file, devices, FIFO.
    // Note: build raw headers manually for `..` and `/abs` since `tar::Builder` refuses them.
    for raw_name in ["../escape", "a/../b", "/etc/passwd"] {
        let mut raw_tar = Vec::new();
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Regular);
        hdr.set_mode(0o644);
        hdr.set_size(0);
        hdr.as_mut_bytes()[0..raw_name.len()].copy_from_slice(raw_name.as_bytes());
        hdr.set_cksum();
        raw_tar.extend_from_slice(hdr.as_bytes());
        raw_tar.extend_from_slice(&[0u8; 1024]);
        let err = ingest_tar(&store, Cursor::new(&raw_tar), &opts).unwrap_err();
        assert!(
            matches!(err, ContextUploadError::InvalidInput(_)),
            "expected InvalidInput for tar path {raw_name:?}, got {err:?}"
        );
    }

    let dup_tar = build_tar(&[
        TarSpec::File {
            path: "dup.txt",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"1",
        },
        TarSpec::File {
            path: "dup.txt",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"2",
        },
    ]);
    assert!(matches!(
        ingest_tar(&store, Cursor::new(&dup_tar), &opts),
        Err(ContextUploadError::InvalidInput(_))
    ));

    let under_file_tar = build_tar(&[
        TarSpec::File {
            path: "a",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"x",
        },
        TarSpec::File {
            path: "a/b",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"y",
        },
    ]);
    assert!(matches!(
        ingest_tar(&store, Cursor::new(&under_file_tar), &opts),
        Err(ContextUploadError::InvalidInput(_))
    ));

    for (kind, needle) in [
        (tar::EntryType::Char, "character device"),
        (tar::EntryType::Block, "block device"),
        (tar::EntryType::Fifo, "fifo"),
    ] {
        let dev_tar = build_tar(&[TarSpec::Special {
            path: "devnode",
            kind,
        }]);
        let err = ingest_tar(&store, Cursor::new(&dev_tar), &opts).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, ContextUploadError::InvalidInput(_)) && msg.contains(needle),
            "expected {needle:?} in {msg:?}"
        );
    }

    // Truncated `put_files` frames:
    // (a) 2-byte truncated length prefix.
    let err = put_files(&store, Cursor::new(vec![1u8, 2]), &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));

    // (b) 1 complete file + 1 truncated file payload -> first stored, second not stored.
    let tmp_trunc = TempDir::new("trunc-put");
    let store_trunc = LocalDirStore::open(tmp_trunc.path()).unwrap();
    let f1 = b"complete-file";
    let f2_full = b"truncated-file-data";
    let mut trunc_stream = frame_files(&[f1]);
    trunc_stream.extend_from_slice(&(f2_full.len() as u32).to_le_bytes());
    trunc_stream.extend_from_slice(&f2_full[..5]); // short!
    let err = put_files(&store_trunc, Cursor::new(trunc_stream), &opts).unwrap_err();
    assert!(matches!(err, ContextUploadError::InvalidInput(_)));
    assert!(
        store_trunc
            .head(&data_blob_id(hash_data(f1).digest))
            .unwrap()
            .is_some()
    );
    assert!(
        store_trunc
            .head(&data_blob_id(hash_data(&f2_full[..5]).digest))
            .unwrap()
            .is_none()
    );
    assert!(
        store_trunc
            .head(&data_blob_id(hash_data(f2_full).digest))
            .unwrap()
            .is_none()
    );
}

#[test]
fn limits_accepted_at_exact_boundary_and_refused_at_limit_plus_one() {
    let tmp = TempDir::new("limits");
    let store = LocalDirStore::open(tmp.path()).unwrap();

    // 1. max_missing_digests
    let opts_missing = ContextUploadOptions {
        max_missing_digests: 3,
        ..ContextUploadOptions::default()
    };
    let d3: Vec<[u8; 32]> = (0..3u8).map(|i| hash_data(&[i]).digest).collect();
    let d4: Vec<[u8; 32]> = (0..4u8).map(|i| hash_data(&[i]).digest).collect();
    assert_eq!(missing(&store, &d3, &opts_missing).unwrap().len(), 3);
    assert!(matches!(
        missing(&store, &d4, &opts_missing),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 2. max_file_bytes
    let opts_file = ContextUploadOptions {
        max_file_bytes: 10,
        ..ContextUploadOptions::default()
    };
    assert!(put_files(&store, Cursor::new(frame_files(&[&[1u8; 10]])), &opts_file).is_ok());
    assert!(matches!(
        put_files(&store, Cursor::new(frame_files(&[&[1u8; 11]])), &opts_file),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 3. max_put_files_total_bytes
    let opts_total = ContextUploadOptions {
        max_put_files_total_bytes: 15,
        ..ContextUploadOptions::default()
    };
    assert!(
        put_files(
            &store,
            Cursor::new(frame_files(&[&[2u8; 10], &[3u8; 5]])),
            &opts_total,
        )
        .is_ok()
    );
    assert!(matches!(
        put_files(
            &store,
            Cursor::new(frame_files(&[&[2u8; 10], &[3u8; 6]])),
            &opts_total,
        ),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 4. max_put_files_count
    let opts_count = ContextUploadOptions {
        max_put_files_count: 2,
        ..ContextUploadOptions::default()
    };
    assert!(put_files(&store, Cursor::new(frame_files(&[b"a", b"b"])), &opts_count).is_ok());
    assert!(matches!(
        put_files(
            &store,
            Cursor::new(frame_files(&[b"a", b"b", b"c"])),
            &opts_count
        ),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 5. max_entries (commit and ingest_tar)
    let opts_entries = ContextUploadOptions {
        max_entries: 2,
        ..ContextUploadOptions::default()
    };
    let d_empty = hash_data(b"").digest;
    put_files(
        &store,
        Cursor::new(frame_files(&[b""])),
        &ContextUploadOptions::default(),
    )
    .unwrap();
    let e2 = vec![
        ContextEntry {
            path: "f1".into(),
            mode: 0o644,
            mtime: 0,
            kind: ContextEntryKind::File {
                size: 0,
                digest: d_empty,
            },
        },
        ContextEntry {
            path: "f2".into(),
            mode: 0o644,
            mtime: 0,
            kind: ContextEntryKind::File {
                size: 0,
                digest: d_empty,
            },
        },
    ];
    let mut e3 = e2.clone();
    e3.push(ContextEntry {
        path: "f3".into(),
        mode: 0o644,
        mtime: 0,
        kind: ContextEntryKind::File {
            size: 0,
            digest: d_empty,
        },
    });
    assert!(matches!(
        commit(&store, &e2, &opts_entries),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(&store, &e3, &opts_entries),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    let tar2 = build_tar(&[
        TarSpec::File {
            path: "f1",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"",
        },
        TarSpec::File {
            path: "f2",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"",
        },
    ]);
    let tar3 = build_tar(&[
        TarSpec::File {
            path: "f1",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"",
        },
        TarSpec::File {
            path: "f2",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"",
        },
        TarSpec::File {
            path: "f3",
            mode: 0o644,
            mtime: 0,
            pax_mtime: None,
            data: b"",
        },
    ]);
    assert!(ingest_tar(&store, Cursor::new(&tar2), &opts_entries).is_ok());
    assert!(matches!(
        ingest_tar(&store, Cursor::new(&tar3), &opts_entries),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 6. max_total_inodes (root + implicit parent + leaf = 3 inodes)
    let opts_inodes = ContextUploadOptions {
        ingest: IngestOptions::default().with_max_total_inodes(3),
        ..ContextUploadOptions::default()
    };
    let ok_inodes = vec![ContextEntry {
        path: "d/f".into(),
        mode: 0o644,
        mtime: 0,
        kind: ContextEntryKind::File {
            size: 0,
            digest: d_empty,
        },
    }];
    let bad_inodes = vec![ContextEntry {
        path: "d/e/f".into(),
        mode: 0o644,
        mtime: 0,
        kind: ContextEntryKind::File {
            size: 0,
            digest: d_empty,
        },
    }];
    assert!(matches!(
        commit(&store, &ok_inodes, &opts_inodes),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(&store, &bad_inodes, &opts_inodes),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 7. max_layer_uncompressed_bytes (commit file bytes and ingest_tar stream bytes)
    let ten = b"0123456789";
    let eleven = b"0123456789a";
    put_files(
        &store,
        Cursor::new(frame_files(&[ten, eleven])),
        &ContextUploadOptions::default(),
    )
    .unwrap();
    let opts_bytes = ContextUploadOptions {
        ingest: IngestOptions::default().with_max_layer_uncompressed_bytes(10),
        ..ContextUploadOptions::default()
    };
    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: "ten".into(),
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 10,
                    digest: hash_data(ten).digest,
                },
            }],
            &opts_bytes,
        ),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: "eleven".into(),
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 11,
                    digest: hash_data(eleven).digest,
                },
            }],
            &opts_bytes,
        ),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    let tar_exact = build_tar(&[TarSpec::File {
        path: "a",
        mode: 0o644,
        mtime: 0,
        pax_mtime: None,
        data: b"x",
    }]);
    let tar_len = tar_exact.len() as u64;
    let opts_tar_ok = ContextUploadOptions {
        ingest: IngestOptions::default().with_max_layer_uncompressed_bytes(tar_len),
        ..ContextUploadOptions::default()
    };
    let opts_tar_short = ContextUploadOptions {
        ingest: IngestOptions::default().with_max_layer_uncompressed_bytes(tar_len - 1),
        ..ContextUploadOptions::default()
    };
    assert!(ingest_tar(&store, Cursor::new(&tar_exact), &opts_tar_ok).is_ok());
    assert!(matches!(
        ingest_tar(&store, Cursor::new(&tar_exact), &opts_tar_short),
        Err(ContextUploadError::LimitExceeded(_))
    ));

    // 8. Path and symlink target length boundaries (MAX_NAME_LEN and MAX_PATH_LEN).
    let default_opts = ContextUploadOptions::default();
    let name_ok = "a".repeat(MAX_NAME_LEN);
    let name_bad = "a".repeat(MAX_NAME_LEN + 1);
    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: name_ok,
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 0,
                    digest: d_empty,
                },
            }],
            &default_opts,
        ),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: name_bad,
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 0,
                    digest: d_empty,
                },
            }],
            &default_opts,
        ),
        Err(ContextUploadError::InvalidInput(_))
    ));

    // Build a relative path whose absolute `/<path>` length is exactly MAX_PATH_LEN (4095)
    // and one that is MAX_PATH_LEN + 1 (4096).
    let seg = "x".repeat(200);
    // 20 segments of 200 bytes + 19 slashes = 4019 bytes; need 4094 - 4019 - 1 = 74 bytes last seg.
    let mut parts: Vec<String> = (0..20).map(|_| seg.clone()).collect();
    parts.push("y".repeat(74));
    let path_ok = parts.join("/");
    assert_eq!(1 + path_ok.len(), MAX_PATH_LEN);
    parts.pop();
    parts.push("y".repeat(75));
    let path_bad = parts.join("/");
    assert_eq!(1 + path_bad.len(), MAX_PATH_LEN + 1);

    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: path_ok,
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 0,
                    digest: d_empty,
                },
            }],
            &default_opts,
        ),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(
            &store,
            &[ContextEntry {
                path: path_bad,
                mode: 0o644,
                mtime: 0,
                kind: ContextEntryKind::File {
                    size: 0,
                    digest: d_empty,
                },
            }],
            &default_opts,
        ),
        Err(ContextUploadError::InvalidInput(_))
    ));

    let sym_ok = ContextEntry {
        path: "sym_ok".into(),
        mode: 0o777,
        mtime: 0,
        kind: ContextEntryKind::Symlink {
            target: "z".repeat(MAX_PATH_LEN),
        },
    };
    let sym_bad = ContextEntry {
        path: "sym_bad".into(),
        mode: 0o777,
        mtime: 0,
        kind: ContextEntryKind::Symlink {
            target: "z".repeat(MAX_PATH_LEN + 1),
        },
    };
    assert!(matches!(
        commit(&store, &[sym_ok], &default_opts),
        Ok(CommitResult::Committed { .. })
    ));
    assert!(matches!(
        commit(&store, &[sym_bad], &default_opts),
        Err(ContextUploadError::InvalidInput(_))
    ));
}
