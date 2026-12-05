use rvisor_blob::MemoryStore;
use rvisor_image::{
    ImageOverlay, IngestOptions, OverlayNodeMeta, apply_overlay_to_image, build_root_lower,
};
use tempfile::TempDir;

use super::ErofsReader;

#[test]
fn reads_real_build_root_lower_files_dirs_symlinks_and_multi_block_dir() {
    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let mut ov = ImageOverlay::new();

    ov.mkdir("/etc", OverlayNodeMeta::default_dir()).unwrap();
    ov.write_file_with_meta(
        "/etc/hostname",
        OverlayNodeMeta {
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
        },
        b"vivid-guest\n",
    )
    .unwrap();

    // Larger multi-block file
    let mut payload = Vec::with_capacity(12_000);
    for i in 0..12_000usize {
        payload.push((i % 239) as u8);
    }
    ov.write_file("/etc/data.bin", payload.clone()).unwrap();

    // Symlink
    ov.symlink("/etc/link", b"/etc/hostname").unwrap();

    // Directory with enough entries to span > 1 directory block (> 4 KiB of dirents)
    ov.mkdir("/many", OverlayNodeMeta::default_dir()).unwrap();
    for i in 0..160usize {
        ov.write_file(
            format!("/many/entry_{i:04}_with_a_longer_filename.txt"),
            format!("val-{i}").into_bytes(),
        )
        .unwrap();
    }

    let commit = apply_overlay_to_image(&store, None, &ov, &IngestOptions::default())
        .expect("commit overlay");

    let lower_path = dir.path().join("lower.erofs");
    build_root_lower(&store, &commit.image_id, &lower_path).expect("build_root_lower");

    let reader = ErofsReader::open(&lower_path).expect("open erofs");
    assert_eq!(reader.block_size(), 4096);

    // Root lookup and scaffold mountpoints added by build_root_lower
    let root = reader.lookup_path("/").unwrap().expect("root exists");
    assert!(root.is_dir());
    assert!(reader.lookup_path("/dev").unwrap().is_some());
    assert!(reader.lookup_path("/proc").unwrap().is_some());
    assert!(reader.lookup_path("/does-not-exist").unwrap().is_none());

    // Regular file + range read
    let hostname = reader
        .lookup_path("/etc/hostname")
        .unwrap()
        .expect("hostname exists");
    assert!(hostname.is_regular());
    assert_eq!(reader.read_file_bytes(&hostname).unwrap(), b"vivid-guest\n");
    assert_eq!(reader.read_file_range(&hostname, 6, 5).unwrap(), b"guest");

    // Multi-block regular file
    let data = reader
        .lookup_path("/etc/data.bin")
        .unwrap()
        .expect("data.bin exists");
    assert_eq!(reader.read_file_bytes(&data).unwrap(), payload);

    // Symlink
    let link = reader
        .lookup_path("/etc/link")
        .unwrap()
        .expect("link exists");
    assert!(link.is_symlink());
    assert_eq!(reader.read_file_bytes(&link).unwrap(), b"/etc/hostname");

    // Multi-block directory listing + O(depth) lookup
    let many_dir = reader.lookup_path("/many").unwrap().expect("/many exists");
    let entries = reader.read_dir(&many_dir).unwrap();
    assert_eq!(entries.len(), 160);
    let target = reader
        .lookup_path("/many/entry_0159_with_a_longer_filename.txt")
        .unwrap()
        .expect("entry 159 exists");
    assert_eq!(reader.read_file_bytes(&target).unwrap(), b"val-159");
}
