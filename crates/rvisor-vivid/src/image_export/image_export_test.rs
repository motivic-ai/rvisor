use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_image::{
    ImageOverlay, ImageReader, ImageXattr, IngestOptions, InodeKind, OverlayNodeMeta,
    RootDiskOptions, RootDiskWriter, apply_overlay_to_image, build_root_disk,
};
use tempfile::TempDir;

use super::export_upper_disk_image;

#[test]
fn round_trip_export_preserves_changes_strips_overlay_xattrs_and_reuses_base_extents() {
    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();

    // Build a base RVIM image with untouched files, a file to modify, a file to delete, and a dir to replace.
    let mut base = ImageOverlay::new();
    let dmeta = OverlayNodeMeta::default_dir();
    base.mkdir("/usr", dmeta).unwrap();
    base.write_file("/usr/untouched_1.bin", vec![0x11; 8192])
        .unwrap();
    base.write_file("/usr/untouched_2.bin", vec![0x22; 8192])
        .unwrap();
    base.mkdir("/etc", dmeta).unwrap();
    base.write_file("/etc/app.conf", b"version=1\n").unwrap();
    base.write_file("/etc/obsolete.conf", b"old\n").unwrap();
    base.mkdir("/var", dmeta).unwrap();
    base.mkdir("/var/cache", dmeta).unwrap();
    base.write_file("/var/cache/stale.dat", b"stale").unwrap();

    let base_commit = apply_overlay_to_image(&store, None, &base, &IngestOptions::default())
        .expect("commit base");
    let base_id = base_commit.image_id;

    // Build a realistic ext4 upper disk with added, modified, whiteout, opaque dir, symlink,
    // hardlink, special node, xattr, and a > 256 KiB large file (streamed via ExtentPacker).
    let mut upper = ImageOverlay::new();
    upper.mkdir("/upper", dmeta).unwrap();
    upper.mkdir("/work", dmeta).unwrap();
    upper.mkdir("/upper/etc", dmeta).unwrap();
    upper
        .write_file("/upper/etc/app.conf", b"version=2\n")
        .unwrap();
    upper
        .mknod_char(
            "/upper/etc/obsolete.conf",
            OverlayNodeMeta::default_file(),
            0,
            0,
        )
        .unwrap();
    upper
        .write_file("/upper/etc/new.conf", b"created\n")
        .unwrap();
    // Hardlink in upper
    upper
        .link("/upper/etc/new_hardlink.conf", "/upper/etc/new.conf")
        .unwrap();
    // Symlink in upper
    upper
        .symlink("/upper/etc/app.link", b"/etc/app.conf")
        .unwrap();
    // Special fifo node
    upper
        .mknod_fifo("/upper/etc/ctrl.fifo", OverlayNodeMeta::default_file())
        .unwrap();
    // Large file > 256 KiB (300 KiB)
    let mut large = Vec::with_capacity(300 * 1024);
    for i in 0..(300 * 1024usize) {
        large.push((i % 251) as u8);
    }
    upper.write_file("/upper/large.bin", large.clone()).unwrap();
    // Opaque directory replacing /var/cache
    upper.mkdir("/upper/var", dmeta).unwrap();
    upper.mkdir("/upper/var/cache", dmeta).unwrap();
    upper
        .write_file("/upper/var/cache/fresh.dat", b"fresh")
        .unwrap();

    let upper_store = MemoryStore::new();
    let upper_commit =
        apply_overlay_to_image(&upper_store, None, &upper, &IngestOptions::default())
            .expect("commit upper");
    let upper_reader = ImageReader::load(&upper_store, &upper_commit.image_id).unwrap();
    let mut upper_index = upper_reader.index().clone();
    let cache_ino = upper_reader
        .resolve_path("/upper/var/cache")
        .unwrap()
        .unwrap();
    upper_index.xattrs.insert(
        cache_ino,
        vec![
            ImageXattr {
                name: b"trusted.overlay.opaque".to_vec(),
                value: b"y".to_vec(),
            },
            ImageXattr {
                name: b"user.kept".to_vec(),
                value: b"yes".to_vec(),
            },
        ],
    );
    let upper_env = upper_index.to_envelope().unwrap();
    let (upper_img_id, _) = upper_store.put_index(&upper_env).unwrap();

    let upper_disk = dir.path().join("upper.ext4");
    let mut opts = RootDiskOptions::new(16 * 1024 * 1024, dir.path().to_path_buf());
    opts.writer = RootDiskWriter::Native;
    build_root_disk(&upper_store, &upper_img_id, &opts, &upper_disk).expect("build upper ext4");

    // Export upper disk onto base RVIM image!
    let exported = export_upper_disk_image(&store, &base_id, &upper_disk).expect("export image");
    assert!(
        exported.stats.reused_base_extents >= 2,
        "untouched base extents must be reused (got {})",
        exported.stats.reused_base_extents
    );
    assert_eq!(exported.stats.whiteouts, 1);
    assert_eq!(exported.stats.opaque_dirs, 1);
    assert!(exported.stats.bytes_written >= large.len() as u64);

    // Verify exported RVIM image via ImageReader!
    let reader = ImageReader::load(&store, &exported.image_id).expect("load exported RVIM");

    // Untouched base files still intact
    let u1 = reader
        .resolve_path("/usr/untouched_1.bin")
        .unwrap()
        .unwrap();
    assert_eq!(reader.read_file(&store, u1).unwrap(), vec![0x11; 8192]);

    // Modified file
    let app = reader.resolve_path("/etc/app.conf").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, app).unwrap(), b"version=2\n");

    // Whited-out file is gone
    assert!(reader.resolve_path("/etc/obsolete.conf").unwrap().is_none());

    // Hardlink shares the exact same inode ID in exported RVIM
    let new_ino = reader.resolve_path("/etc/new.conf").unwrap().unwrap();
    let link_ino = reader
        .resolve_path("/etc/new_hardlink.conf")
        .unwrap()
        .unwrap();
    assert_eq!(new_ino, link_ino);
    assert_eq!(reader.read_file(&store, new_ino).unwrap(), b"created\n");

    // Symlink and FIFO
    let sym = reader.resolve_path("/etc/app.link").unwrap().unwrap();
    assert_eq!(reader.readlink(sym).unwrap(), b"/etc/app.conf");
    let fifo = reader.resolve_path("/etc/ctrl.fifo").unwrap().unwrap();
    assert_eq!(reader.getattr(fifo).unwrap().kind, InodeKind::Fifo);

    // Large streamed file round-trips identically
    let large_ino = reader.resolve_path("/large.bin").unwrap().unwrap();
    assert_eq!(reader.read_file(&store, large_ino).unwrap(), large);

    // Opaque dir removed stale.dat, kept fresh.dat, stripped trusted.overlay.*, preserved user.kept
    assert!(
        reader
            .resolve_path("/var/cache/stale.dat")
            .unwrap()
            .is_none()
    );
    let fresh_ino = reader
        .resolve_path("/var/cache/fresh.dat")
        .unwrap()
        .unwrap();
    assert_eq!(reader.read_file(&store, fresh_ino).unwrap(), b"fresh");

    let exported_cache_ino = reader.resolve_path("/var/cache").unwrap().unwrap();
    assert!(
        reader
            .get_xattr(exported_cache_ino, b"trusted.overlay.opaque")
            .unwrap()
            .is_none(),
        "trusted.overlay.* internal xattrs must be stripped"
    );
    assert_eq!(
        reader.get_xattr(exported_cache_ino, b"user.kept").unwrap(),
        Some(b"yes".as_slice())
    );
}
