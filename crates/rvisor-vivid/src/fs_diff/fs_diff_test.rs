use std::sync::atomic::{AtomicUsize, Ordering};

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_image::{
    ImageOverlay, ImageReader, ImageXattr, IngestOptions, OverlayNodeMeta, RootDiskOptions,
    RootDiskWriter, apply_overlay_to_image, build_root_disk, build_root_lower,
};
use tempfile::TempDir;

use super::{
    FsDiffFileKind, FsDiffOptions, LowerEntryMeta, LowerImageLookup, RvimLower,
    compute_upper_disk_diff, compute_upper_disk_diff_against_erofs,
    compute_upper_disk_diff_against_rvim,
};

fn make_ext4_upper_image(
    dir: &TempDir,
    name: &str,
    ov: &ImageOverlay,
    extra_xattrs: &[(&str, Vec<ImageXattr>)],
) -> std::path::PathBuf {
    let store = MemoryStore::new();
    let commit =
        apply_overlay_to_image(&store, None, ov, &IngestOptions::default()).expect("commit upper");
    let image_id = if extra_xattrs.is_empty() {
        commit.image_id
    } else {
        let reader = ImageReader::load(&store, &commit.image_id).unwrap();
        let mut index = reader.index().clone();
        for (path, xattrs) in extra_xattrs {
            let ino = reader.resolve_path(path).unwrap().expect("path exists");
            let mut sorted = xattrs.clone();
            sorted.sort_by(|a, b| a.name.cmp(&b.name));
            index.xattrs.insert(ino, sorted);
        }
        let env = index.to_envelope().unwrap();
        store.put_index(&env).unwrap().0
    };
    let disk_path = dir.path().join(name);
    let mut opts = RootDiskOptions::new(8 * 1024 * 1024, dir.path().to_path_buf());
    opts.writer = RootDiskWriter::Native;
    build_root_disk(&store, &image_id, &opts, &disk_path).expect("build upper ext4");
    disk_path
}

fn build_base_rvim(store: &MemoryStore) -> BlobId {
    let mut base = ImageOverlay::new();
    let dmeta = OverlayNodeMeta::default_dir();
    base.mkdir("/etc", dmeta).unwrap();
    base.write_file("/etc/config.txt", b"line1\nline2\nline3\n")
        .unwrap();
    base.write_file("/etc/remove_me.txt", b"bye\n").unwrap();
    base.mkdir("/opt", dmeta).unwrap();
    base.mkdir("/opt/app", dmeta).unwrap();
    base.write_file("/opt/app/old_a.txt", b"old a").unwrap();
    base.write_file("/opt/app/old_b.txt", b"old b").unwrap();
    base.write_file("/opt/app/kept.txt", b"v1").unwrap();
    apply_overlay_to_image(store, None, &base, &IngestOptions::default())
        .expect("commit base")
        .image_id
}

#[test]
fn diff_against_rvim_and_erofs_covers_add_mod_delete_opaque_symlink_special_and_patch() {
    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let base_id = build_base_rvim(&store);

    let lower_erofs = dir.path().join("lower.erofs");
    build_root_lower(&store, &base_id, &lower_erofs).expect("build_root_lower");

    let mut upper = ImageOverlay::new();
    let dmeta = OverlayNodeMeta::default_dir();
    upper.mkdir("/upper", dmeta).unwrap();
    upper.mkdir("/work", dmeta).unwrap();
    // Unchanged copied-up parent dir `/etc` (must NOT be spuriously reported as modified)
    upper.mkdir("/upper/etc", dmeta).unwrap();
    upper
        .write_file("/upper/etc/config.txt", b"line1\nline2-edited\nline3\n")
        .unwrap();
    upper
        .write_file("/upper/etc/new.txt", b"brand new\n")
        .unwrap();
    // Whiteout of `/etc/remove_me.txt`
    upper
        .mknod_char(
            "/upper/etc/remove_me.txt",
            OverlayNodeMeta::default_file(),
            0,
            0,
        )
        .unwrap();
    // Symlink and special file
    upper.symlink("/upper/etc/link", b"/etc/new.txt").unwrap();
    upper
        .mknod_fifo("/upper/etc/pipe", OverlayNodeMeta::default_file())
        .unwrap();
    // Binary added file
    upper
        .write_file("/upper/etc/bin.dat", vec![0x00, 0x01, 0xFF, 0x00])
        .unwrap();
    // Empty scaffold dir `/proc` (excluded when exclude_scaffold_dirs = true)
    upper.mkdir("/upper/proc", dmeta).unwrap();
    // Opaque directory replacing `/opt/app`
    upper.mkdir("/upper/opt", dmeta).unwrap();
    upper.mkdir("/upper/opt/app", dmeta).unwrap();
    upper.write_file("/upper/opt/app/kept.txt", b"v2").unwrap();
    upper
        .write_file("/upper/opt/app/fresh.txt", b"fresh")
        .unwrap();

    let upper_disk = make_ext4_upper_image(
        &dir,
        "upper.ext4",
        &upper,
        &[(
            "/upper/opt/app",
            vec![ImageXattr {
                name: b"trusted.overlay.opaque".to_vec(),
                value: b"y".to_vec(),
            }],
        )],
    );

    let opts = FsDiffOptions {
        include_patch: true,
        ..FsDiffOptions::default()
    };
    let diff_rvim = compute_upper_disk_diff_against_rvim(&store, &base_id, &upper_disk, &opts)
        .expect("diff rvim");
    let diff_erofs = compute_upper_disk_diff_against_erofs(&lower_erofs, &upper_disk, &opts)
        .expect("diff erofs");

    assert_eq!(diff_rvim, diff_erofs);

    let added_paths: Vec<&str> = diff_rvim.added.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        added_paths,
        vec![
            "/etc/bin.dat",
            "/etc/link",
            "/etc/new.txt",
            "/etc/pipe",
            "/opt/app/fresh.txt",
        ]
    );
    assert!(
        !added_paths.contains(&"/proc"),
        "empty scaffold dir /proc must be excluded"
    );

    let mod_paths: Vec<&str> = diff_rvim.modified.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(mod_paths, vec!["/etc/config.txt", "/opt/app/kept.txt"]);
    assert!(
        !mod_paths.contains(&"/etc") && !mod_paths.contains(&"/opt"),
        "unchanged copied-up ancestor dirs must not be reported"
    );

    let del_paths: Vec<&str> = diff_rvim.deleted.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        del_paths,
        vec![
            "/etc/remove_me.txt",
            "/opt/app/old_a.txt",
            "/opt/app/old_b.txt"
        ]
    );

    let patch = diff_rvim.patch.as_deref().expect("patch present");
    assert!(!diff_rvim.patch_truncated);
    assert!(patch.contains("--- a/etc/config.txt\n+++ b/etc/config.txt\n"));
    assert!(patch.contains("-line2\n+line2-edited\n"));
    assert!(patch.contains("--- /dev/null\n+++ b/etc/new.txt\n"));
    assert!(patch.contains("--- a/etc/remove_me.txt\n+++ /dev/null\n"));
    assert!(patch.contains("Binary files a/etc/bin.dat and b/etc/bin.dat differ"));
}

#[test]
fn patch_truncation_enforces_max_file_bytes_and_max_patch_bytes() {
    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let base_id = build_base_rvim(&store);

    let mut upper = ImageOverlay::new();
    let dmeta = OverlayNodeMeta::default_dir();
    upper.mkdir("/upper", dmeta).unwrap();
    upper
        .write_file("/upper/big.txt", "abcdefghij\n".repeat(50).into_bytes())
        .unwrap();
    upper
        .write_file("/upper/utf8.txt", "héllo-🌍\n".repeat(20).into_bytes())
        .unwrap();
    let upper_disk = make_ext4_upper_image(&dir, "upper_trunc.ext4", &upper, &[]);

    // 1) max_file_bytes skips big.txt and sets patch_truncated
    let opts_file = FsDiffOptions {
        include_patch: true,
        max_file_bytes: 200,
        max_patch_bytes: 10_000,
        exclude_scaffold_dirs: true,
    };
    let d1 = compute_upper_disk_diff_against_rvim(&store, &base_id, &upper_disk, &opts_file)
        .expect("diff file limit");
    assert!(d1.patch_truncated);
    assert!(d1.patch.as_deref().unwrap().contains("skipped /big.txt"));

    // 2) max_patch_bytes truncates cleanly on UTF-8 boundary
    let opts_patch = FsDiffOptions {
        include_patch: true,
        max_file_bytes: 10_000,
        max_patch_bytes: 60,
        exclude_scaffold_dirs: true,
    };
    let d2 = compute_upper_disk_diff_against_rvim(&store, &base_id, &upper_disk, &opts_patch)
        .expect("diff patch limit");
    assert!(d2.patch_truncated);
    let p = d2.patch.as_deref().unwrap();
    assert!(p.len() <= 60);
}

#[test]
fn diff_is_strictly_o_dirty_inodes_on_large_lower_image() {
    struct CountingLower<'a, L: LowerImageLookup> {
        inner: &'a L,
        lookups: AtomicUsize,
        subtree_scans: AtomicUsize,
    }
    impl<L: LowerImageLookup> LowerImageLookup for CountingLower<'_, L> {
        fn lookup(&self, path: &str) -> Result<Option<LowerEntryMeta>, String> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            self.inner.lookup(path)
        }
        fn read_file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
            self.inner.read_file_bytes(path)
        }
        fn list_subtree(&self, dir_path: &str) -> Result<Vec<(String, LowerEntryMeta)>, String> {
            self.subtree_scans.fetch_add(1, Ordering::Relaxed);
            self.inner.list_subtree(dir_path)
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let mut base = ImageOverlay::new();
    let dmeta = OverlayNodeMeta::default_dir();
    base.mkdir("/usr", dmeta).unwrap();
    base.mkdir("/usr/share", dmeta).unwrap();
    for i in 0..300usize {
        base.write_file(format!("/usr/share/f_{i:04}.txt"), b"untouched")
            .unwrap();
    }
    let base_id = apply_overlay_to_image(&store, None, &base, &IngestOptions::default())
        .unwrap()
        .image_id;

    let mut upper = ImageOverlay::new();
    upper.mkdir("/upper", dmeta).unwrap();
    upper.mkdir("/upper/usr", dmeta).unwrap();
    upper.mkdir("/upper/usr/share", dmeta).unwrap();
    upper
        .write_file("/upper/usr/share/f_0001.txt", b"dirty")
        .unwrap();
    upper.write_file("/upper/added.txt", b"new").unwrap();
    let upper_disk = make_ext4_upper_image(&dir, "upper_small.ext4", &upper, &[]);

    let rvim = RvimLower::load(&store, &base_id).unwrap();
    let counting = CountingLower {
        inner: &rvim,
        lookups: AtomicUsize::new(0),
        subtree_scans: AtomicUsize::new(0),
    };
    let diff = compute_upper_disk_diff(&counting, &upper_disk, &FsDiffOptions::default()).unwrap();

    assert_eq!(diff.added.len(), 1);
    assert_eq!(diff.modified.len(), 1);
    assert_eq!(diff.deleted.len(), 0);
    assert_eq!(diff.added[0].kind, FsDiffFileKind::Regular);
    assert_eq!(counting.subtree_scans.load(Ordering::Relaxed), 0);
    // Only 4 upper entries (/usr, /usr/share, /usr/share/f_0001.txt, /added.txt), never 300!
    assert_eq!(counting.lookups.load(Ordering::Relaxed), 4);
}

#[test]
fn oversized_files_are_skipped_before_reading_bytes() {
    struct PanicOnOversizedRead<'a, L: LowerImageLookup> {
        inner: &'a L,
        forbid_path: &'static str,
    }
    impl<L: LowerImageLookup> LowerImageLookup for PanicOnOversizedRead<'_, L> {
        fn lookup(&self, path: &str) -> Result<Option<LowerEntryMeta>, String> {
            self.inner.lookup(path)
        }
        fn read_file_bytes(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
            assert_ne!(
                path, self.forbid_path,
                "read_file_bytes must not be called for oversized file {path}"
            );
            self.inner.read_file_bytes(path)
        }
        fn list_subtree(&self, dir_path: &str) -> Result<Vec<(String, LowerEntryMeta)>, String> {
            self.inner.list_subtree(dir_path)
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let mut base = ImageOverlay::new();
    base.write_file("/big.txt", vec![b'A'; 4096]).unwrap();
    base.write_file("/small.txt", b"old\n".to_vec()).unwrap();
    let base_id = apply_overlay_to_image(&store, None, &base, &IngestOptions::default())
        .unwrap()
        .image_id;

    let dmeta = OverlayNodeMeta::default_dir();
    let mut upper = ImageOverlay::new();
    upper.mkdir("/upper", dmeta).unwrap();
    upper
        .write_file("/upper/big.txt", vec![b'B'; 4096])
        .unwrap();
    upper
        .write_file("/upper/small.txt", b"new\n".to_vec())
        .unwrap();
    let upper_disk = make_ext4_upper_image(&dir, "upper_oversized.ext4", &upper, &[]);

    let rvim = RvimLower::load(&store, &base_id).unwrap();
    let guarded = PanicOnOversizedRead {
        inner: &rvim,
        forbid_path: "/big.txt",
    };
    let opts = FsDiffOptions {
        include_patch: true,
        max_file_bytes: 512,
        ..FsDiffOptions::default()
    };
    let diff = compute_upper_disk_diff(&guarded, &upper_disk, &opts).unwrap();
    assert!(diff.patch_truncated);
    let patch = diff.patch.as_deref().unwrap();
    assert!(patch.contains("# skipped /big.txt: size exceeds max_file_bytes (512)"));
    assert!(patch.contains("-old"));
    assert!(patch.contains("+new"));
}
