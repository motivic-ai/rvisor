//! ExtentFs core tests: read-only base image, sparse holes, symlinks, hardlinks,
//! 100 MiB single-extent copy-up, metadata-only copy-up, and directory overlay/whiteouts.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use extentfs_proc_common::{PAGE_U64, TestEnv, new_standalone_host};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_fs::{
    ExtentFsConfig, ImageBlobId, ImageExtentDesc, MemoryImageBuilder, OpenFlags, S_ALLPERMS,
    UtimeSpec,
};
use rvisor_kernel_table::held_lock_count;

#[test]
fn extentfs_readonly_reads_sparse_holes_symlinks_hardlinks_and_readdir() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    let etc = b.add_dir(1, b"etc", 0o755);
    let hello_ino = b.add_file(etc, b"hello.txt", 0o644, b"hello extentfs\n");
    b.set_inode_attrs(hello_ino, 1000, 1000, 0);
    b.add_hardlink(etc, b"hello_link.txt", hello_ino);
    b.add_symlink(1, b"latest", b"etc/hello.txt");

    // Sparse file: 4 KiB data @ offset 0, 16 KiB zero hole @ 4..20 KiB, 4 KiB data @ 20..24 KiB.
    let blob_a = b.add_blob(vec![0xAB; PAGE_SIZE]);
    let blob_b = b.add_blob(vec![0xCD; PAGE_SIZE]);
    b.add_file_with_extents(
        1,
        b"sparse.bin",
        0o644,
        6 * PAGE_U64,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: blob_a,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: 5 * PAGE_U64,
                len: PAGE_U64,
                blob_id: blob_b,
                blob_offset: 0,
            },
        ],
    );
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Regular read + symlink follow + readlink.
    assert_eq!(
        env.read_to_string(b"/img/etc/hello.txt").unwrap(),
        "hello extentfs\n"
    );
    assert_eq!(
        env.read_to_string(b"/img/latest").unwrap(),
        "hello extentfs\n"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/img/latest")
            .unwrap(),
        b"etc/hello.txt"
    );

    // Hardlink shares exact image-local inode ID and nlink == 2.
    let st1 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img/etc/hello.txt")
        .unwrap();
    let st2 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img/etc/hello_link.txt")
        .unwrap();
    assert_eq!(st1.ino, st2.ino);
    assert_eq!(st1.nlink, 2);
    assert_eq!(st1.uid, 1000);
    assert_eq!(st1.gid, 1000);

    // Sparse file reads data at start/end and pure zeroes across the 16 KiB hole.
    let sparse = env.read_all(b"/img/sparse.bin").unwrap();
    assert_eq!(sparse.len(), 6 * PAGE_SIZE);
    assert!(sparse[..PAGE_SIZE].iter().all(|&x| x == 0xAB));
    assert!(sparse[PAGE_SIZE..5 * PAGE_SIZE].iter().all(|&x| x == 0));
    assert!(sparse[5 * PAGE_SIZE..].iter().all(|&x| x == 0xCD));

    // Readdir sees merged entries.
    assert_eq!(
        env.readdir_names(b"/img").unwrap(),
        vec![".", "..", "etc", "latest", "sparse.bin"]
    );
    assert_eq!(
        env.readdir_names(b"/img/etc").unwrap(),
        vec![".", "..", "hello.txt", "hello_link.txt"]
    );

    // Zero copy-ups occurred during read-only operations!
    let stats = efs.stats();
    assert_eq!(stats.metadata_copyups, 0);
    assert_eq!(stats.data_extents_copied_up, 0);
    assert_eq!(stats.data_bytes_copied_up, 0);
    assert_eq!(stats.whiteouts_created, 0);
    assert!(stats.base_bytes_read >= 2 * PAGE_U64);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_100mib_single_extent_copyup_proof() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/big", 0o755)
        .unwrap();

    // Construct a 100 MiB file composed of 50 x 2 MiB extents (distinct byte stamp per extent!).
    const EXTENT_SIZE: u64 = 2 * 1024 * 1024;
    const NUM_EXTENTS: u64 = 50;
    const FILE_SIZE: u64 = EXTENT_SIZE * NUM_EXTENTS; // 100 MiB

    // Use a single 2 MiB + 64-byte striped blob so every extent has a unique deterministic
    // byte value (extent_idx as u8) without allocating 100 MiB of host RAM in tests:
    // Actually 50 distinct 2 MiB blobs is only 100 MiB, OR even cleaner:
    // create 50 distinct extents where each extent is 2 MiB backed by 50 small or distinct
    // blobs? Wait: `ImageExtentDesc` takes `len = 2 MiB` referencing a `blob_id` of length 2 MiB.
    // Let's allocate 10 distinct 2 MiB pattern blobs (only 20 MiB total RAM) reused across the
    // 50 extents (`blob_ids[i % 10]`), so every extent is a genuine 2 MiB extent and total test
    // RAM stays tiny (~20 MiB)!
    let mut b = MemoryImageBuilder::new();
    let mut blobs: Vec<ImageBlobId> = Vec::new();
    for pat in 0..10u8 {
        blobs.push(b.add_blob(vec![0x10 + pat; EXTENT_SIZE as usize]));
    }
    let mut extents = Vec::with_capacity(NUM_EXTENTS as usize);
    for i in 0..NUM_EXTENTS {
        extents.push(ImageExtentDesc {
            file_offset: i * EXTENT_SIZE,
            len: EXTENT_SIZE,
            blob_id: blobs[(i % 10) as usize],
            blob_offset: 0,
        });
    }
    b.add_file_with_extents(1, b"dataset.bin", 0o644, FILE_SIZE, extents);
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/big",
            image,
            host,
            ExtentFsConfig {
                max_copyup_extent_size: EXTENT_SIZE,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/big/dataset.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let st = env.vfs.fstat(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(st.size, FILE_SIZE);

    // Read samples from extent 0, extent 25, and extent 49 -> zero copy-ups!
    let mut sample = [0u8; PAGE_SIZE];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x10));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 25 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 49 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x19));
    assert_eq!(efs.stats().data_extents_copied_up, 0);
    assert_eq!(efs.stats().data_bytes_copied_up, 0);

    // Overwrite ONLY 4 KiB in the middle of extent #25 inside the 100 MiB file!
    let patch_offset = 25 * EXTENT_SIZE + 16 * 1024;
    let patch = vec![0xEE; PAGE_SIZE];
    let n = env
        .vfs
        .pwrite(&env.thread, &env.fds, fd, patch_offset, &patch)
        .unwrap();
    assert_eq!(n, PAGE_SIZE);

    // MATHEMATICAL PROOF: EXACTLY 1 extent (2 MiB) copied up, NOT 50 extents / 100 MiB!
    let stats_after_first = efs.stats();
    assert_eq!(stats_after_first.data_extents_copied_up, 1);
    assert_eq!(stats_after_first.data_bytes_copied_up, EXTENT_SIZE);
    assert_eq!(stats_after_first.metadata_copyups, 0);

    // Verify patched 4 KiB, surrounding bytes in extent #25, and untouched extents #0 and #49.
    env.vfs
        .pread(&env.thread, &env.fds, fd, patch_offset, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0xEE));
    env.vfs
        .pread(
            &env.thread,
            &env.fds,
            fd,
            patch_offset - PAGE_U64,
            &mut sample,
        )
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(
            &env.thread,
            &env.fds,
            fd,
            patch_offset + PAGE_U64,
            &mut sample,
        )
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x10));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 49 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x19));

    // Second write inside the ALREADY copied-up extent #25 must NOT trigger another copy-up!
    let patch2 = vec![0x77; PAGE_SIZE];
    env.vfs
        .pwrite(
            &env.thread,
            &env.fds,
            fd,
            25 * EXTENT_SIZE + 64 * 1024,
            &patch2,
        )
        .unwrap();
    let stats_after_second = efs.stats();
    assert_eq!(stats_after_second.data_extents_copied_up, 1);
    assert_eq!(stats_after_second.data_bytes_copied_up, EXTENT_SIZE);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_metadata_only_copyup_zero_data_bytes() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/meta", 0o755)
        .unwrap();

    const FILE_SIZE: u64 = 100 * 1024 * 1024;
    let mut b = MemoryImageBuilder::new();
    let blob = b.add_blob(vec![0x42; 64 * 1024]);
    b.add_file_with_extents(
        1,
        b"huge.bin",
        0o644,
        FILE_SIZE,
        vec![ImageExtentDesc {
            file_offset: 0,
            len: 64 * 1024,
            blob_id: blob,
            blob_offset: 0,
        }],
    );
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/meta",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Perform chmod, chown, and utimens on the 100 MiB base file.
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/meta/huge.bin", 0o750)
        .unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/meta/huge.bin",
            Some(1001),
            Some(2002),
            true,
        )
        .unwrap();
    env.vfs
        .utimens(
            &env.thread,
            env.fs_ctx,
            b"/meta/huge.bin",
            UtimeSpec::Set(123_456_789),
            UtimeSpec::Set(987_654_321),
            true,
        )
        .unwrap();

    let st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/meta/huge.bin")
        .unwrap();
    assert_eq!(st.mode & S_ALLPERMS, 0o750);
    assert_eq!(st.uid, 1001);
    assert_eq!(st.gid, 2002);
    assert_eq!(st.atime_ns, 123_456_789);
    assert_eq!(st.mtime_ns, 987_654_321);
    assert_eq!(st.size, FILE_SIZE);

    // Proof: metadata-only copy-up copied ZERO data bytes and ZERO data extents!
    let stats = efs.stats();
    assert_eq!(stats.metadata_copyups, 1);
    assert_eq!(stats.data_extents_copied_up, 0);
    assert_eq!(stats.data_bytes_copied_up, 0);
    assert_eq!(stats.base_bytes_read, 0);

    // Reading base data still works cleanly without data copy-up.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/meta/huge.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut buf = [0u8; 16];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, fd, &mut buf).unwrap(),
        16
    );
    assert!(buf.iter().all(|&x| x == 0x42));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 0);
}

#[test]
fn extentfs_directory_overlay_whiteouts_rmdir_and_rename() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"base_a.txt", 0o644, b"original-a");
    b.add_file(1, b"base_b.txt", 0o644, b"original-b");
    let sub = b.add_dir(1, b"sub", 0o755);
    b.add_file(sub, b"child.txt", 0o644, b"sub-child");
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/ov",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Create a new overlay file in root.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/ov/new.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd, b"overlay-new")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(env.read_to_string(b"/ov/new.txt").unwrap(), "overlay-new");

    // Unlink base_a.txt -> creates whiteout and hides it from lookup and readdir.
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_a.txt"));
    assert_eq!(efs.stats().whiteouts_created, 1);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.readdir_names(b"/ov").unwrap(),
        vec![".", "..", "base_b.txt", "new.txt", "sub"]
    );

    // Recreate base_a.txt -> clears whiteout and produces a fresh empty overlay file.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/ov/base_a.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    assert!(!efs.has_whiteout(1, b"base_a.txt"));
    env.vfs
        .write(&env.thread, &env.fds, fd, b"recreated")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(env.read_to_string(b"/ov/base_a.txt").unwrap(), "recreated");

    // Unlinking recreated base_a.txt MUST re-install whiteout so original base never resurrects!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_a.txt"));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
            .unwrap_err(),
        Errno::ENOENT
    );

    // `rmdir` on base dir `/ov/sub` with un-cached base child MUST fail with `-ENOTEMPTY`!
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/ov/sub")
            .unwrap_err(),
        Errno::ENOTEMPTY
    );
    // Unlink the base child, then `rmdir` succeeds!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/sub/child.txt")
        .unwrap();
    env.vfs.rmdir(&env.thread, env.fs_ctx, b"/ov/sub").unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/sub")
            .unwrap_err(),
        Errno::ENOENT
    );
    // Recreating `/ov/sub` produces an opaque empty overlay directory!
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov/sub", 0o755)
        .unwrap();
    assert_eq!(env.readdir_names(b"/ov/sub").unwrap(), vec![".", ".."]);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/sub/child.txt")
            .unwrap_err(),
        Errno::ENOENT
    );

    // Rename base_b.txt over new.txt, verify whiteout on source and content at destination.
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/ov/base_b.txt",
            b"/ov/new.txt",
            0,
        )
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_b.txt"));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_b.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(env.read_to_string(b"/ov/new.txt").unwrap(), "original-b");

    // Rename a base directory itself!
    let mut b2 = MemoryImageBuilder::new();
    let d1 = b2.add_dir(1, b"dir1", 0o755);
    b2.add_file(d1, b"inner.txt", 0o644, b"moved-dir-file");
    b2.add_dir(1, b"dest", 0o755);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov2", 0o755)
        .unwrap();
    let _efs2 = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/ov2",
            b2.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/ov2/dir1",
            b"/ov2/dest/dir1_moved",
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov2/dir1")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.read_to_string(b"/ov2/dest/dir1_moved/inner.txt")
            .unwrap(),
        "moved-dir-file"
    );
    assert_eq!(held_lock_count(), 0);
}
