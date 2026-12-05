use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_image::{
    ImageOverlay, ImageReader, ImageXattr, IngestOptions, OverlayNodeMeta, RootDiskOptions,
    RootDiskWriter, apply_overlay_to_image, build_root_disk, build_root_upper,
};
use tempfile::TempDir;

use super::journal::{
    JBD2_COMMIT_BLOCK, JBD2_DESCRIPTOR_BLOCK, JBD2_FEATURE_INCOMPAT_64BIT,
    JBD2_FEATURE_INCOMPAT_CSUM_V3, JBD2_FLAG_ESCAPE, JBD2_FLAG_LAST_TAG, JBD2_FLAG_SAME_UUID,
    JBD2_MAGIC, JBD2_REVOKE_BLOCK, JBD2_SUPERBLOCK_V2, load_journal_overlay,
};
use super::{Ext4Reader, is_overlay_internal_xattr, is_overlay_opaque, is_overlay_whiteout};

fn build_image_with_xattrs(
    store: &MemoryStore,
    overlay: &ImageOverlay,
    extra_xattrs: &[(&str, Vec<ImageXattr>)],
) -> BlobId {
    let commit = apply_overlay_to_image(store, None, overlay, &IngestOptions::default())
        .expect("commit overlay");
    if extra_xattrs.is_empty() {
        return commit.image_id;
    }
    let reader = ImageReader::load(store, &commit.image_id).expect("load image");
    let mut index = reader.index().clone();
    for (path, xattrs) in extra_xattrs {
        let ino = reader
            .resolve_path(path)
            .expect("resolve path")
            .expect("inode exists");
        let mut sorted = xattrs.clone();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        index.xattrs.insert(ino, sorted);
    }
    let env = index.to_envelope().expect("encode envelope");
    let (id, _) = store.put_index(&env).expect("put index");
    id
}

#[test]
fn reads_empty_build_root_upper() {
    let dir = TempDir::new().expect("tempdir");
    let upper_path = dir.path().join("upper.ext4");
    build_root_upper(4 * 1024 * 1024, &upper_path).expect("build_root_upper");

    let reader = Ext4Reader::open(&upper_path).expect("open ext4");
    assert_eq!(reader.block_size(), 4096);
    assert_eq!(reader.journal_overlay_len(), 0);
    assert!(
        reader
            .lookup_path("/upper")
            .expect("lookup upper")
            .is_some()
    );
    assert!(reader.lookup_path("/work").expect("lookup work").is_some());
    assert!(reader.walk_upper().expect("walk_upper").is_empty());
}

#[test]
fn reads_files_dirs_symlinks_specials_xattrs_and_whiteouts() {
    let dir = TempDir::new().expect("tempdir");
    let store = MemoryStore::new();
    let mut ov = ImageOverlay::new();

    let file_meta = OverlayNodeMeta {
        mode: 0o640,
        uid: 1000,
        gid: 2000,
        mtime_sec: 1_700_000_123,
        mtime_nsec: 456_789_000,
    };
    let dir_meta = OverlayNodeMeta::default_dir();

    ov.mkdir("/upper", dir_meta).unwrap();
    ov.mkdir("/work", dir_meta).unwrap();
    ov.write_file("/work/ignored.txt", b"should not be walked")
        .unwrap();

    // Small regular file
    ov.write_file_with_meta("/upper/hello.txt", file_meta, b"hello vivid\n")
        .unwrap();

    // Multi-block file (20 KiB = 5 blocks, spanning multiple blocks/extents)
    let mut big = Vec::with_capacity(20 * 1024);
    for i in 0..(20 * 1024) {
        big.push((i % 251) as u8);
    }
    ov.write_file("/upper/big.bin", big.clone()).unwrap();

    // Short inline symlink (< 60 bytes) and long block-backed symlink (>= 60 bytes)
    ov.symlink("/upper/short_link", b"/bin/busybox").unwrap();
    let long_target = format!("/very/long/{}/target", "segment/".repeat(12));
    assert!(long_target.len() >= 60);
    ov.symlink("/upper/long_link", long_target.as_bytes())
        .unwrap();

    // Whiteout (char 0:0), old-encoding char (1:3 = /dev/null), new-encoding block (259:300), fifo
    ov.mknod_char("/upper/deleted_file", OverlayNodeMeta::default_file(), 0, 0)
        .unwrap();
    ov.mknod_char("/upper/dev_null", OverlayNodeMeta::default_file(), 1, 3)
        .unwrap();
    ov.mknod_block("/upper/nvme_blk", OverlayNodeMeta::default_file(), 259, 300)
        .unwrap();
    ov.mknod_fifo("/upper/pipe", OverlayNodeMeta::default_file())
        .unwrap();

    // Opaque directory with xattrs (including large xattr forcing external xattr block)
    ov.mkdir("/upper/opaque_dir", dir_meta).unwrap();
    ov.write_file("/upper/opaque_dir/inner.txt", b"inside opaque")
        .unwrap();

    let big_xattr_val = vec![b'X'; 300];
    let image_id = build_image_with_xattrs(
        &store,
        &ov,
        &[
            (
                "/upper/opaque_dir",
                vec![
                    ImageXattr {
                        name: b"trusted.overlay.opaque".to_vec(),
                        value: b"y".to_vec(),
                    },
                    ImageXattr {
                        name: b"user.big".to_vec(),
                        value: big_xattr_val.clone(),
                    },
                ],
            ),
            (
                "/upper/hello.txt",
                vec![
                    ImageXattr {
                        name: b"user.tag".to_vec(),
                        value: b"v1".to_vec(),
                    },
                    ImageXattr {
                        name: b"security.capability".to_vec(),
                        value: vec![1, 2, 3, 4],
                    },
                ],
            ),
        ],
    );

    let disk_path = dir.path().join("upper_full.ext4");
    let mut opts = RootDiskOptions::new(8 * 1024 * 1024, dir.path().to_path_buf());
    opts.writer = RootDiskWriter::Native;
    build_root_disk(&store, &image_id, &opts, &disk_path).expect("build_root_disk");

    let reader = Ext4Reader::open(&disk_path).expect("open ext4");
    let entries = reader.walk_upper().expect("walk_upper");
    let by_path: HashMap<&str, _> = entries.iter().map(|e| (e.path.as_str(), e)).collect();

    // /work and /lost+found must not appear
    assert!(!by_path.contains_key("/work"));
    assert!(!by_path.contains_key("/work/ignored.txt"));
    assert!(!by_path.contains_key("/lost+found"));

    // Regular file + metadata + xattrs
    let hello = by_path["/hello.txt"];
    assert!(hello.inode.is_regular());
    assert_eq!(hello.inode.perm_mode(), 0o640);
    assert_eq!(hello.inode.uid, 1000);
    assert_eq!(hello.inode.gid, 2000);
    assert_eq!(hello.inode.mtime_sec, 1_700_000_123);
    assert_eq!(hello.inode.mtime_nsec, 456_789_000);
    assert_eq!(
        reader.read_file_bytes(&hello.inode).unwrap(),
        b"hello vivid\n"
    );
    assert_eq!(
        reader.read_file_range(&hello.inode, 6, 5).unwrap(),
        b"vivid"
    );
    assert!(
        hello
            .xattrs
            .iter()
            .any(|(k, v)| k == b"user.tag" && v == b"v1")
    );
    assert!(
        hello
            .xattrs
            .iter()
            .any(|(k, v)| k == b"security.capability" && v == &[1, 2, 3, 4])
    );

    // Multi-block file
    let big_entry = by_path["/big.bin"];
    assert_eq!(reader.read_file_bytes(&big_entry.inode).unwrap(), big);

    // Symlinks
    let short_link = by_path["/short_link"];
    assert!(short_link.inode.is_symlink());
    assert_eq!(
        reader.read_symlink(&short_link.inode).unwrap(),
        b"/bin/busybox"
    );
    let long_link = by_path["/long_link"];
    assert!(long_link.inode.is_symlink());
    assert_eq!(
        reader.read_symlink(&long_link.inode).unwrap(),
        long_target.as_bytes()
    );

    // Whiteout & special devices
    let wh = by_path["/deleted_file"];
    assert!(wh.is_whiteout);
    assert!(is_overlay_whiteout(&wh.inode));

    let dev_null = by_path["/dev_null"];
    assert!(dev_null.inode.is_char_dev());
    assert!(!dev_null.is_whiteout);
    assert_eq!(dev_null.inode.rdev(), (1, 3));

    let blk = by_path["/nvme_blk"];
    assert!(blk.inode.is_block_dev());
    assert_eq!(blk.inode.rdev(), (259, 300));

    let fifo = by_path["/pipe"];
    assert!(fifo.inode.is_fifo());

    // Opaque dir + external xattr block
    let opaque = by_path["/opaque_dir"];
    assert!(opaque.inode.is_dir());
    assert!(opaque.is_opaque);
    assert!(is_overlay_opaque(&opaque.xattrs));
    assert!(is_overlay_internal_xattr(b"trusted.overlay.opaque"));
    assert!(!is_overlay_internal_xattr(b"user.big"));
    assert!(
        opaque
            .xattrs
            .iter()
            .any(|(k, v)| k == b"user.big" && v == &big_xattr_val)
    );
    assert!(by_path.contains_key("/opaque_dir/inner.txt"));
}

#[test]
fn jbd2_journal_overlay_replays_committed_respects_revokes_escape_and_discards_uncommitted() {
    const BS: usize = 4096;
    let mut jblocks: HashMap<u32, Vec<u8>> = HashMap::new();

    // Journal superblock at jblock 0: s_first=1, s_maxlen=16, s_sequence=10, s_start=1
    let mut sb = vec![0u8; BS];
    sb[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    sb[4..8].copy_from_slice(&JBD2_SUPERBLOCK_V2.to_be_bytes());
    sb[12..16].copy_from_slice(&(BS as u32).to_be_bytes());
    sb[16..20].copy_from_slice(&16u32.to_be_bytes());
    sb[20..24].copy_from_slice(&1u32.to_be_bytes());
    sb[24..28].copy_from_slice(&10u32.to_be_bytes());
    sb[28..32].copy_from_slice(&1u32.to_be_bytes());
    let incompat = JBD2_FEATURE_INCOMPAT_64BIT | JBD2_FEATURE_INCOMPAT_CSUM_V3;
    sb[40..44].copy_from_slice(&incompat.to_be_bytes());
    jblocks.insert(0, sb);

    let make_tag3 = |fs_blk: u64, flags: u32| -> [u8; 16] {
        let mut t = [0u8; 16];
        t[0..4].copy_from_slice(&(fs_blk as u32).to_be_bytes());
        t[4..8].copy_from_slice(&flags.to_be_bytes());
        t[8..12].copy_from_slice(&((fs_blk >> 32) as u32).to_be_bytes());
        t
    };

    // Txn 10 (committed): writes fs_block 100 (plain), fs_block 101 (escaped), fs_block 102 (will be revoked in txn 11)
    let mut d10 = vec![0u8; BS];
    d10[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    d10[4..8].copy_from_slice(&JBD2_DESCRIPTOR_BLOCK.to_be_bytes());
    d10[8..12].copy_from_slice(&10u32.to_be_bytes());
    d10[12..28].copy_from_slice(&make_tag3(100, JBD2_FLAG_SAME_UUID));
    d10[28..44].copy_from_slice(&make_tag3(101, JBD2_FLAG_SAME_UUID | JBD2_FLAG_ESCAPE));
    d10[44..60].copy_from_slice(&make_tag3(102, JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG));
    jblocks.insert(1, d10);

    jblocks.insert(2, vec![0xAA; BS]);
    let mut b101 = vec![0xBB; BS];
    b101[0..4].copy_from_slice(&[0, 0, 0, 0]); // escaped JBD2_MAGIC
    jblocks.insert(3, b101);
    jblocks.insert(4, vec![0xCC; BS]);

    let mut c10 = vec![0u8; BS];
    c10[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    c10[4..8].copy_from_slice(&JBD2_COMMIT_BLOCK.to_be_bytes());
    c10[8..12].copy_from_slice(&10u32.to_be_bytes());
    jblocks.insert(5, c10);

    // Txn 11 (committed): revokes fs_block 102
    let mut r11 = vec![0u8; BS];
    r11[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    r11[4..8].copy_from_slice(&JBD2_REVOKE_BLOCK.to_be_bytes());
    r11[8..12].copy_from_slice(&11u32.to_be_bytes());
    r11[12..16].copy_from_slice(&24u32.to_be_bytes()); // 16 header + 8 bytes for one 64-bit block
    r11[16..24].copy_from_slice(&102u64.to_be_bytes());
    jblocks.insert(6, r11);

    let mut c11 = vec![0u8; BS];
    c11[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    c11[4..8].copy_from_slice(&JBD2_COMMIT_BLOCK.to_be_bytes());
    c11[8..12].copy_from_slice(&11u32.to_be_bytes());
    jblocks.insert(7, c11);

    // Txn 12 (UNCOMMITTED tail): writes fs_block 100 and 103, no commit block!
    let mut d12 = vec![0u8; BS];
    d12[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
    d12[4..8].copy_from_slice(&JBD2_DESCRIPTOR_BLOCK.to_be_bytes());
    d12[8..12].copy_from_slice(&12u32.to_be_bytes());
    d12[12..28].copy_from_slice(&make_tag3(100, JBD2_FLAG_SAME_UUID));
    d12[28..44].copy_from_slice(&make_tag3(103, JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG));
    jblocks.insert(8, d12);
    jblocks.insert(9, vec![0xFF; BS]);
    jblocks.insert(10, vec![0xEE; BS]);

    let overlay = load_journal_overlay(|jblk| {
        Ok(jblocks.get(&jblk).cloned().unwrap_or_else(|| vec![0u8; BS]))
    })
    .expect("load_journal_overlay");

    assert_eq!(overlay.len(), 2);
    assert_eq!(overlay[&100], vec![0xAA; BS]);
    assert_eq!(&overlay[&101][0..4], &JBD2_MAGIC.to_be_bytes());
    assert_eq!(&overlay[&101][4..], &vec![0xBB; BS - 4][..]);
    assert!(
        !overlay.contains_key(&102),
        "block 102 was revoked in txn 11"
    );
    assert!(
        !overlay.contains_key(&103),
        "block 103 was in uncommitted txn 12"
    );
}

#[test]
fn ext4_reader_applies_journal_overlay_to_disk_block_without_mutating_file() {
    let dir = TempDir::new().expect("tempdir");
    let upper_path = dir.path().join("journaled.ext4");
    // >= 8 MiB (2048 blocks) so ext4_writer allocates a JBD2 journal inode.
    build_root_upper(8 * 1024 * 1024, &upper_path).expect("build_root_upper");

    // Find journal inode's first physical block so we can inject a synthetic committed transaction.
    let initial_reader = Ext4Reader::open(&upper_path).expect("open initial");
    let j_inode = initial_reader.read_inode(8).expect("journal inode");
    let j_map = initial_reader
        .resolve_all_block_map(&j_inode)
        .expect("journal map");
    let j_sb_phys = j_map[&0].expect("journal sb physical block");
    let j_blk1_phys = j_map[&1].expect("journal block 1 physical block");
    let j_blk2_phys = j_map[&2].expect("journal block 2 physical block");
    let j_blk3_phys = j_map[&3].expect("journal block 3 physical block");
    drop(initial_reader);

    const BS: usize = 4096;
    let target_fs_blk: u64 = 500;
    let sentinel = vec![0x5A; BS];

    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&upper_path)
            .expect("open rw");
        let mut sb = vec![0u8; BS];
        file.read_exact_at(&mut sb, j_sb_phys * BS as u64).unwrap();
        // Set s_sequence=1, s_start=1, incompat=64BIT|CSUM_V3
        sb[24..28].copy_from_slice(&1u32.to_be_bytes());
        sb[28..32].copy_from_slice(&1u32.to_be_bytes());
        let incompat = JBD2_FEATURE_INCOMPAT_64BIT | JBD2_FEATURE_INCOMPAT_CSUM_V3;
        sb[40..44].copy_from_slice(&incompat.to_be_bytes());
        file.write_all_at(&sb, j_sb_phys * BS as u64).unwrap();

        let mut desc = vec![0u8; BS];
        desc[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
        desc[4..8].copy_from_slice(&JBD2_DESCRIPTOR_BLOCK.to_be_bytes());
        desc[8..12].copy_from_slice(&1u32.to_be_bytes());
        desc[12..16].copy_from_slice(&(target_fs_blk as u32).to_be_bytes());
        desc[16..20].copy_from_slice(&(JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG).to_be_bytes());
        file.write_all_at(&desc, j_blk1_phys * BS as u64).unwrap();

        file.write_all_at(&sentinel, j_blk2_phys * BS as u64)
            .unwrap();

        let mut commit = vec![0u8; BS];
        commit[0..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
        commit[4..8].copy_from_slice(&JBD2_COMMIT_BLOCK.to_be_bytes());
        commit[8..12].copy_from_slice(&1u32.to_be_bytes());
        file.write_all_at(&commit, j_blk3_phys * BS as u64).unwrap();
    }

    let reader = Ext4Reader::open(&upper_path).expect("open journaled");
    assert_eq!(reader.journal_overlay_len(), 1);
    assert_eq!(reader.read_block(target_fs_blk).unwrap(), sentinel);
    // Underlying raw block on disk was never mutated!
    assert_ne!(reader.read_raw_block(target_fs_blk).unwrap(), sentinel);
}

#[test]
fn crafted_ext4_superblock_inode_size_and_gdt_overflow_are_rejected() {
    let dir = TempDir::new().expect("tempdir");

    // 1. inode_size > block_size must fail at open time instead of panicking in read_inode.
    let bad_ino_path = dir.path().join("bad_inode_size.ext4");
    build_root_upper(2 * 1024 * 1024, &bad_ino_path).expect("build_root_upper");
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&bad_ino_path)
            .expect("open rw");
        // s_inode_size at superblock offset 0x58 -> 8192 (> 4096 block_size).
        file.write_all_at(&8192u16.to_le_bytes(), super::EXT4_SUPER_OFFSET + 0x58)
            .unwrap();
    }
    let err = Ext4Reader::open(&bad_ino_path).unwrap_err();
    assert!(err.contains("inode_size"), "unexpected error: {err}");

    // 2. Huge s_blocks_count requiring GDT blocks past EOF must fail before allocating GDT.
    let bad_gdt_path = dir.path().join("bad_gdt.ext4");
    build_root_upper(2 * 1024 * 1024, &bad_gdt_path).expect("build_root_upper");
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&bad_gdt_path)
            .expect("open rw");
        // Set s_blocks_count_hi (0x150) to 0x0010_0000 so GDT overflows the 2 MiB file.
        file.write_all_at(
            &0x0010_0000u32.to_le_bytes(),
            super::EXT4_SUPER_OFFSET + 0x150,
        )
        .unwrap();
    }
    let err = Ext4Reader::open(&bad_gdt_path).unwrap_err();
    assert!(err.contains("GDT"), "unexpected error: {err}");
}

#[test]
fn crafted_ext4_directory_cycle_is_rejected_without_stack_overflow() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("cycle.ext4");
    build_root_upper(2 * 1024 * 1024, &path).expect("build_root_upper");

    let reader = Ext4Reader::open(&path).expect("open");
    let upper_ino = reader.lookup_path("/upper").unwrap().unwrap();
    let upper_inode = reader.read_inode(upper_ino).unwrap();
    let upper_blocks = reader.resolve_all_block_map(&upper_inode).unwrap();
    let dir_phys = upper_blocks[&0].expect("upper dir physical block");
    drop(reader);

    // Append a forged child dirent named "loop" inside `/upper` pointing back to `upper_ino`.
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open rw");
        let mut blk = vec![0u8; 4096];
        file.read_exact_at(&mut blk, dir_phys * 4096).unwrap();
        // Entry 0 is "." (rec_len = 12), entry 1 is ".." (fills rest of block up to csum tail).
        let dot_len = u16::from_le_bytes([blk[4], blk[5]]) as usize;
        let dotdot_len = u16::from_le_bytes([blk[dot_len + 4], blk[dot_len + 5]]) as usize;
        assert!(dotdot_len >= 32);
        // Shrink ".." to 12 bytes and place "loop" -> upper_ino right after it.
        blk[dot_len + 4..dot_len + 6].copy_from_slice(&12u16.to_le_bytes());
        let loop_off = dot_len + 12;
        let rem_len = (dotdot_len - 12) as u16;
        blk[loop_off..loop_off + 4].copy_from_slice(&upper_ino.to_le_bytes());
        blk[loop_off + 4..loop_off + 6].copy_from_slice(&rem_len.to_le_bytes());
        blk[loop_off + 6] = 4; // name_len = 4
        blk[loop_off + 7] = 2; // FT_DIR
        blk[loop_off + 8..loop_off + 12].copy_from_slice(b"loop");
        file.write_all_at(&blk, dir_phys * 4096).unwrap();
    }

    let reader = Ext4Reader::open(&path).expect("reopen");
    let err = reader.walk_upper().unwrap_err();
    assert!(err.contains("cycle"), "unexpected error: {err}");
}
