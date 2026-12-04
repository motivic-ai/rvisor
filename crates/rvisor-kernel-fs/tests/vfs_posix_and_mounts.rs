#![forbid(unsafe_code)]

//! Package F1 POSIX semantics, hard links, `O_PATH`, multi-mount, and `Inode`/`FileContent` contract tests.

mod vfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent};
use rvisor_kernel_fs::{
    FdTable, LookupFlags, MemFs, MountFlags, OpenFlags, RENAME_NOREPLACE, S_IFDIR, S_IFLNK, S_IFMT,
    S_IFREG, SeekFrom,
};
use rvisor_kernel_table::Handle;
use std::sync::{Arc, Barrier};
use std::thread;

use vfs_common::setup_vfs;

#[test]
fn inode_file_content_mm_contract() {
    let (_domain, _vfs, root_mem, thread, _ctx) = setup_vfs();
    let fs = root_mem.filesystem();
    let (_, inode_h) = root_mem
        .create_file_with_bytes(&thread, fs.root_dentry(), b"mmap.bin", 0o644, b"hello")
        .unwrap();

    // Initially no FileContent attached.
    {
        let pin = thread.pin();
        assert_eq!(fs.file_content_of(&pin, inode_h), None);
    }
    assert_eq!(
        fs.read_inode_meta(inode_h).unwrap().content,
        Handle::INVALID
    );

    // Attach a typed `Handle<FileContent>` (from rvisor-kernel-mm's table set).
    let content_h = Handle::<FileContent>::from_raw_parts(7, 3);
    let prev = fs.attach_file_content(inode_h, content_h).unwrap();
    assert_eq!(prev, Handle::INVALID);
    {
        let pin = thread.pin();
        assert_eq!(fs.file_content_of(&pin, inode_h), Some(content_h));
    }
    assert_eq!(fs.read_inode_meta(inode_h).unwrap().content, content_h);

    // Detach cleanly.
    let prev2 = fs.attach_file_content(inode_h, Handle::INVALID).unwrap();
    assert_eq!(prev2, content_h);
    {
        let pin = thread.pin();
        assert_eq!(fs.file_content_of(&pin, inode_h), None);
    }
}
#[test]
fn hardlinks_open_flags_readonly_mount_and_fs_context_sharing() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();

    // O_CREAT | O_EXCL creates once and fails with EEXIST on second attempt.
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/orig.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o666,
        )
        .unwrap();
    assert_eq!(
        vfs.open(
            &thread,
            ctx,
            &fds,
            b"/orig.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o666,
        )
        .unwrap_err(),
        Errno::EEXIST
    );
    // umask 0o022 masked 0o666 -> 0o644!
    assert_eq!(vfs.fstat(&thread, &fds, fd).unwrap().mode & 0o777, 0o644);
    assert_eq!(vfs.write(&thread, &fds, fd, b"hello").unwrap(), 5);
    vfs.close(&thread, &fds, fd).unwrap();

    // O_APPEND always appends to EOF regardless of seek offset.
    let app_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/orig.txt",
            OpenFlags::RDWR | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, app_fd, b"-world").unwrap(), 6);
    assert_eq!(
        vfs.lseek(&thread, &fds, app_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let mut buf = [0u8; 32];
    let n = vfs.read(&thread, &fds, app_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello-world");
    vfs.close(&thread, &fds, app_fd).unwrap();

    // Hard link shares inode and increments nlink; unlinking original preserves data.
    vfs.link(&thread, ctx, b"/orig.txt", b"/hard.txt").unwrap();
    let st_orig = vfs.stat(&thread, ctx, b"/orig.txt").unwrap();
    let st_hard = vfs.stat(&thread, ctx, b"/hard.txt").unwrap();
    assert_eq!(st_orig.ino, st_hard.ino);
    assert_eq!(st_hard.nlink, 2);

    vfs.unlink(&thread, ctx, b"/orig.txt").unwrap();
    let st_after = vfs.stat(&thread, ctx, b"/hard.txt").unwrap();
    assert_eq!(st_after.nlink, 1);

    // O_TRUNC truncates existing file to 0 bytes.
    let tr_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/hard.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(vfs.fstat(&thread, &fds, tr_fd).unwrap().size, 0);
    vfs.close(&thread, &fds, tr_fd).unwrap();

    // Read-only mount rejects writes/mutations with EROFS while permitting reads.
    vfs.mkdir(&thread, ctx, b"/ro", 0o755).unwrap();
    let ro_fs = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    ro_fs
        .create_file_with_bytes(
            &thread,
            ro_fs.filesystem().root_dentry(),
            b"readme",
            0o444,
            b"immutable",
        )
        .unwrap();
    vfs.mount_at(&thread, ctx, b"/ro", ro_fs.filesystem(), MountFlags::RDONLY)
        .unwrap();
    assert_eq!(
        vfs.mkdir(&thread, ctx, b"/ro/sub", 0o755).unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        vfs.unlink(&thread, ctx, b"/ro/readme").unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        vfs.open(&thread, ctx, &fds, b"/ro/readme", OpenFlags::RDWR, 0)
            .unwrap_err(),
        Errno::EROFS
    );
    let ro_fd = vfs
        .open(&thread, ctx, &fds, b"/ro/readme", OpenFlags::RDONLY, 0)
        .unwrap();
    let n = vfs.read(&thread, &fds, ro_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"immutable");
    vfs.close(&thread, &fds, ro_fd).unwrap();

    // CLONE_FS shared FsContext vs fork-cloned FsContext.
    vfs.mkdir(&thread, ctx, b"/dir1", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/dir2", 0o755).unwrap();
    let shared_ctx = vfs.fs_contexts().share(&thread, ctx).unwrap();
    let forked_ctx = vfs
        .fs_contexts()
        .clone_context(&thread, vfs.mounts(), ctx)
        .unwrap();

    vfs.chdir(&thread, shared_ctx, b"/dir1").unwrap();
    vfs.fs_contexts().set_umask(shared_ctx, 0o077).unwrap();
    // `ctx` shares `shared_ctx` -> sees `/dir1` and `0o077`!
    assert_eq!(vfs.fs_contexts().umask(ctx).unwrap(), 0o077);
    assert_eq!(
        vfs.fs_contexts().snapshot(ctx).unwrap().cwd_dentry,
        vfs.fs_contexts().snapshot(shared_ctx).unwrap().cwd_dentry
    );
    // `forked_ctx` is independent -> still sees `/` and `0o022`!
    assert_eq!(vfs.fs_contexts().umask(forked_ctx).unwrap(), 0o022);
    assert_ne!(
        vfs.fs_contexts().snapshot(forked_ctx).unwrap().cwd_dentry,
        vfs.fs_contexts().snapshot(ctx).unwrap().cwd_dentry
    );

    vfs.unpin_fs_context(&thread, forked_ctx);
    vfs.unpin_fs_context(&thread, shared_ctx);
    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn audit_7_8_posix_semantics_multimount_o_path_and_cleanups() {
    let (domain, vfs, root_mem, mut thread, ctx) = setup_vfs();
    let root_fs = root_mem.filesystem();
    let fds = FdTable::with_default_limit();

    // 1. Symlink target trailing slash: `/link_reg_slash -> "dir/regfile/"` -> ENOTDIR!
    vfs.mkdir(&thread, ctx, b"/dir", 0o755).unwrap();
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/dir/regfile",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, fd, b"payload").unwrap(), 7);
    vfs.close(&thread, &fds, fd).unwrap();

    vfs.symlink(&thread, ctx, b"dir/regfile/", b"/link_reg_slash")
        .unwrap();
    vfs.symlink(&thread, ctx, b"dir/", b"/link_dir_slash")
        .unwrap();
    assert_eq!(
        vfs.lookup_path(
            &thread,
            ctx,
            b"/link_reg_slash",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap_err(),
        Errno::ENOTDIR
    );
    // `lstat` (no follow) still inspects the symlink itself.
    assert_eq!(
        vfs.lstat(&thread, ctx, b"/link_reg_slash").unwrap().mode & S_IFMT,
        S_IFLNK
    );
    // Symlink to directory with trailing slash works BOTH standalone and as intermediate!
    let p_dir = vfs
        .lookup_path(
            &thread,
            ctx,
            b"/link_dir_slash",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    vfs.unpin_path(&thread, p_dir);
    let p_file = vfs
        .lookup_path(
            &thread,
            ctx,
            b"/link_dir_slash/regfile",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    assert_eq!(root_fs.stat_inode(p_file.inode).unwrap().size, 7);
    vfs.unpin_path(&thread, p_file);

    // 2. Hard-link self-rename is a POSIX no-op returning Ok(()) without changing nlink!
    vfs.link(&thread, ctx, b"/dir/regfile", b"/dir/hard1")
        .unwrap();
    vfs.mkdir(&thread, ctx, b"/dir2", 0o755).unwrap();
    vfs.link(&thread, ctx, b"/dir/regfile", b"/dir2/hard2")
        .unwrap();
    let ino_before = vfs.stat(&thread, ctx, b"/dir/regfile").unwrap().ino;
    assert_eq!(vfs.stat(&thread, ctx, b"/dir/regfile").unwrap().nlink, 3);
    // Same-dir hard-link rename -> no-op.
    vfs.rename(&thread, ctx, b"/dir/regfile", b"/dir/hard1", 0)
        .unwrap();
    // Cross-dir hard-link rename -> no-op.
    vfs.rename(&thread, ctx, b"/dir/regfile", b"/dir2/hard2", 0)
        .unwrap();
    assert_eq!(vfs.stat(&thread, ctx, b"/dir/regfile").unwrap().nlink, 3);
    assert_eq!(
        vfs.stat(&thread, ctx, b"/dir/hard1").unwrap().ino,
        ino_before
    );
    assert_eq!(
        vfs.stat(&thread, ctx, b"/dir2/hard2").unwrap().ino,
        ino_before
    );
    // RENAME_NOREPLACE still rejects overwriting existing hard link with EEXIST.
    assert_eq!(
        vfs.rename(
            &thread,
            ctx,
            b"/dir/regfile",
            b"/dir/hard1",
            RENAME_NOREPLACE,
        )
        .unwrap_err(),
        Errno::EEXIST
    );

    // 3. Trailing slash rejected in `Vfs::link` and on non-dir in `Vfs::rename`!
    assert_eq!(
        vfs.link(&thread, ctx, b"/dir/regfile", b"/dir/badlink/")
            .unwrap_err(),
        Errno::ENOTDIR
    );
    assert_eq!(
        vfs.rename(&thread, ctx, b"/dir/regfile/", b"/dir/other", 0)
            .unwrap_err(),
        Errno::ENOTDIR
    );
    assert_eq!(
        vfs.rename(&thread, ctx, b"/dir/regfile", b"/dir/other/", 0)
            .unwrap_err(),
        Errno::ENOTDIR
    );
    assert_eq!(
        vfs.rename(&thread, ctx, b"/dir/regfile/", b"/dir/regfile", 0)
            .unwrap_err(),
        Errno::ENOTDIR
    );
    // Renaming a directory with trailing slash IS valid.
    vfs.mkdir(&thread, ctx, b"/moveme", 0o755).unwrap();
    vfs.rename(&thread, ctx, b"/moveme/", b"/moved_dir/", 0)
        .unwrap();
    assert_eq!(
        vfs.stat(&thread, ctx, b"/moved_dir").unwrap().mode & S_IFMT,
        S_IFDIR
    );

    // 4. Stale same-index dirs in `Filesystem::rename` return ENOENT cleanly (no panic!).
    let live_dir = vfs
        .lookup_path(&thread, ctx, b"/moved_dir", LookupFlags::EMPTY)
        .unwrap();
    let stale_same_idx = Handle::<Dentry>::from_raw_parts(
        live_dir.dentry.index,
        live_dir.dentry.generation.wrapping_add(2),
    );
    assert_ne!(stale_same_idx, live_dir.dentry);
    assert_eq!(stale_same_idx.index, live_dir.dentry.index);
    assert_eq!(
        root_fs
            .rename(&thread, stale_same_idx, b"a", live_dir.dentry, b"b", 0)
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        root_fs
            .rename(&thread, live_dir.dentry, b"a", stale_same_idx, b"b", 0)
            .unwrap_err(),
        Errno::ENOENT
    );
    vfs.unpin_path(&thread, live_dir);

    // 5. `Vfs::umount_at("/")` returns `EBUSY` (not `EINVAL`); non-mount subdir returns `EINVAL`.
    assert_eq!(vfs.umount_at(&thread, ctx, b"/").unwrap_err(), Errno::EBUSY);
    assert_eq!(
        vfs.umount_at(&thread, ctx, b"/dir").unwrap_err(),
        Errno::EINVAL
    );

    // 6. Multi-mount `MountTable::umount`: same `Arc<Filesystem>` mounted at `/m1` and `/m2`!
    vfs.mkdir(&thread, ctx, b"/m1", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/m2", 0o755).unwrap();
    let shared_mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    shared_mem
        .create_file_with_bytes(
            &thread,
            shared_mem.filesystem().root_dentry(),
            b"data.txt",
            0o644,
            b"shared-fs",
        )
        .unwrap();
    let shared_arc = shared_mem.filesystem();
    vfs.mount_at(
        &thread,
        ctx,
        b"/m1",
        Arc::clone(&shared_arc),
        MountFlags::EMPTY,
    )
    .unwrap();
    vfs.mount_at(
        &thread,
        ctx,
        b"/m2",
        Arc::clone(&shared_arc),
        MountFlags::EMPTY,
    )
    .unwrap();

    // Open a file via `/m1`: `/m1` is EBUSY, but `/m2` MUST unmount cleanly!
    let m1_fd = vfs
        .open(&thread, ctx, &fds, b"/m1/data.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    assert_eq!(
        vfs.umount_at(&thread, ctx, b"/m1").unwrap_err(),
        Errno::EBUSY
    );
    vfs.umount_at(&thread, ctx, b"/m2").unwrap();
    // `/m1/data.txt` still works after `/m2` is unmounted.
    let mut buf = [0u8; 32];
    let n = vfs.read(&thread, &fds, m1_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"shared-fs");
    vfs.close(&thread, &fds, m1_fd).unwrap();
    // Now `/m1` unmounts cleanly too!
    vfs.umount_at(&thread, ctx, b"/m1").unwrap();

    // 7. `O_CREAT` on dangling symlink (with/without O_EXCL/O_NOFOLLOW) + concurrent O_CREAT race!
    vfs.symlink(&thread, ctx, b"created_via_sym.txt", b"/dangling_sym")
        .unwrap();
    assert_eq!(
        vfs.open(
            &thread,
            ctx,
            &fds,
            b"/dangling_sym",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap_err(),
        Errno::EEXIST
    );
    assert_eq!(
        vfs.open(
            &thread,
            ctx,
            &fds,
            b"/dangling_sym",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::NOFOLLOW,
            0o644,
        )
        .unwrap_err(),
        Errno::ELOOP
    );
    let sym_created_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/dangling_sym",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        vfs.write(&thread, &fds, sym_created_fd, b"born").unwrap(),
        4
    );
    vfs.close(&thread, &fds, sym_created_fd).unwrap();
    assert_eq!(
        vfs.stat(&thread, ctx, b"/created_via_sym.txt")
            .unwrap()
            .size,
        4
    );

    // Concurrent `O_CREAT` race across 8 threads -> ALL succeed with the exact same inode!
    let race_bar = Arc::new(Barrier::new(8));
    let mut race_joins = Vec::new();
    for _ in 0..8 {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let b = Arc::clone(&race_bar);
        race_joins.push(thread::spawn(move || {
            let rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            b.wait();
            let fd = v
                .open(
                    &rt,
                    my_ctx,
                    &my_fds,
                    b"/raced_creat.txt",
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    0o644,
                )
                .expect("concurrent O_CREAT without O_EXCL must never fail with EEXIST");
            let ino = v.fstat(&rt, &my_fds, fd).unwrap().ino;
            v.close(&rt, &my_fds, fd).unwrap();
            v.unpin_fs_context(&rt, my_ctx);
            ino
        }));
    }
    let race_inos: Vec<u64> = race_joins.into_iter().map(|j| j.join().unwrap()).collect();
    assert!(race_inos.iter().all(|&ino| ino == race_inos[0]));

    // 8. `O_PATH` FD dispatch on symlink, regular file, and directory!
    let path_sym_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/dangling_sym",
            OpenFlags::PATH | OpenFlags::NOFOLLOW,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.fstat(&thread, &fds, path_sym_fd).unwrap().mode & S_IFMT,
        S_IFLNK
    );
    assert_eq!(
        vfs.read(&thread, &fds, path_sym_fd, &mut buf).unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.write(&thread, &fds, path_sym_fd, b"x").unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.lseek(&thread, &fds, path_sym_fd, SeekFrom::Start(0))
            .unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.readdir(&thread, &fds, path_sym_fd, 8).unwrap_err(),
        Errno::EBADF
    );
    vfs.close(&thread, &fds, path_sym_fd).unwrap();

    let path_reg_fd = vfs
        .open(&thread, ctx, &fds, b"/dir/regfile", OpenFlags::PATH, 0)
        .unwrap();
    assert_eq!(
        vfs.fstat(&thread, &fds, path_reg_fd).unwrap().mode & S_IFMT,
        S_IFREG
    );
    assert_eq!(
        vfs.read(&thread, &fds, path_reg_fd, &mut buf).unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.write(&thread, &fds, path_reg_fd, b"x").unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.lseek(&thread, &fds, path_reg_fd, SeekFrom::Start(0))
            .unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.readdir(&thread, &fds, path_reg_fd, 8).unwrap_err(),
        Errno::EBADF
    );
    vfs.close(&thread, &fds, path_reg_fd).unwrap();

    let path_dir_fd = vfs
        .open(&thread, ctx, &fds, b"/dir", OpenFlags::PATH, 0)
        .unwrap();
    assert_eq!(
        vfs.fstat(&thread, &fds, path_dir_fd).unwrap().mode & S_IFMT,
        S_IFDIR
    );
    assert_eq!(
        vfs.lseek(&thread, &fds, path_dir_fd, SeekFrom::Start(0))
            .unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.readdir(&thread, &fds, path_dir_fd, 8).unwrap_err(),
        Errno::EBADF
    );
    vfs.close(&thread, &fds, path_dir_fd).unwrap();

    // 9. Audit #8: MemFs & AttrTree ENOENT stay on lock-free fast path (zero fallback)!
    let (lf0, fb0) = vfs.walk_stats().snapshot();
    assert_eq!(
        vfs.lookup_path(&thread, ctx, b"/dir/does_not_exist", LookupFlags::EMPTY)
            .unwrap_err(),
        Errno::ENOENT
    );
    let (lf1, fb1) = vfs.walk_stats().snapshot();
    assert!(lf1 > lf0, "MemFs ENOENT must stay on lock-free fast path");
    assert_eq!(fb1, fb0, "MemFs ENOENT must NOT trigger pinned fallback");

    // 10. Audit #8: `FdTable::remove_fd` prunes empty sparse chunks immediately!
    let sparse_fds = FdTable::new(65_536);
    let low_fd = vfs
        .open(
            &thread,
            ctx,
            &sparse_fds,
            b"/dir/regfile",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let _high_fd = vfs.dup2(&thread, &sparse_fds, low_fd, 50_000).unwrap();
    assert_eq!(sparse_fds.active_chunk_count(), 2);
    vfs.close(&thread, &sparse_fds, 50_000).unwrap();
    assert_eq!(
        sparse_fds.active_chunk_count(),
        1,
        "closing the last FD in a sparse chunk must prune active_chunks"
    );
    vfs.close(&thread, &sparse_fds, low_fd).unwrap();
    assert_eq!(sparse_fds.active_chunk_count(), 0);

    thread.quiesce();
    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn naming_the_root_fails_with_the_errno_linux_gives() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/f",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.close(&thread, &fds, fd).unwrap();

    for root in [&b"/"[..], b"///"] {
        assert_eq!(
            vfs.mkdir(&thread, ctx, root, 0o755).unwrap_err(),
            Errno::EEXIST
        );
        assert_eq!(
            vfs.mknod(&thread, ctx, root, S_IFREG | 0o644, 0)
                .unwrap_err(),
            Errno::EEXIST
        );
        assert_eq!(
            vfs.symlink(&thread, ctx, b"/f", root).unwrap_err(),
            Errno::EEXIST
        );
        assert_eq!(
            vfs.link(&thread, ctx, b"/f", root).unwrap_err(),
            Errno::EEXIST
        );
        assert_eq!(vfs.rmdir(&thread, ctx, root).unwrap_err(), Errno::EBUSY);
        assert_eq!(vfs.unlink(&thread, ctx, root).unwrap_err(), Errno::EISDIR);
        assert_eq!(
            vfs.rename(&thread, ctx, b"/f", root, 0).unwrap_err(),
            Errno::EBUSY
        );
        assert_eq!(
            vfs.rename(&thread, ctx, b"/f", root, RENAME_NOREPLACE)
                .unwrap_err(),
            Errno::EEXIST
        );
        assert_eq!(
            vfs.rename(&thread, ctx, root, b"/g", RENAME_NOREPLACE)
                .unwrap_err(),
            Errno::EBUSY
        );
        for (flags, errno) in [
            (OpenFlags::CREAT | OpenFlags::EXCL, Errno::EEXIST),
            (OpenFlags::CREAT, Errno::EISDIR),
        ] {
            assert_eq!(
                vfs.open(&thread, ctx, &fds, root, OpenFlags::RDWR | flags, 0o644)
                    .unwrap_err(),
                errno
            );
        }
    }

    vfs.unpin_fs_context(&thread, ctx);
}
