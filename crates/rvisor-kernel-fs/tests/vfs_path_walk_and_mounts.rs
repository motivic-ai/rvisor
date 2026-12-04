#![forbid(unsafe_code)]

//! Package F1 lock-free path walk, mount table, quiescence, and scoped lookup integration tests.

mod vfs_common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    BackingEntry, FdTable, FileKind, Filesystem, FilesystemConfig, LookupFlags, MemFs, MountFlags,
    NAME_MAX, OpenFlags, S_IFDIR,
};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, RwLock};
use std::thread;
use std::time::Duration;

use vfs_common::{MapBacking, setup_vfs};

#[test]
fn lockfree_path_walk_dots_slashes_symlinks_eloop_and_chroot() {
    let (_domain, vfs, root_mem, thread, ctx) = setup_vfs();
    let root_fs = root_mem.filesystem();

    // Build /a/b/c/hello.txt + a 255-byte NAME_MAX filename (spanning multiple FrozenStr chunks).
    vfs.mkdir(&thread, ctx, b"/a", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/a/b", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/a/b/c", 0o755).unwrap();

    let fds = FdTable::with_default_limit();
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/a/b/c/hello.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, fd, b"rvisor-vfs").unwrap(), 10);
    vfs.close(&thread, &fds, fd).unwrap();

    // Long filename (255 bytes = NAME_MAX) and 256 bytes (ENAMETOOLONG).
    let long_name = vec![b'x'; NAME_MAX];
    let mut long_path = b"/a/b/c/".to_vec();
    long_path.extend_from_slice(&long_name);
    let long_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            &long_path,
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, long_fd, b"long-ok").unwrap(), 7);
    vfs.close(&thread, &fds, long_fd).unwrap();

    let mut too_long = b"/a/b/c/".to_vec();
    too_long.extend_from_slice(&vec![b'y'; NAME_MAX + 1]);
    assert_eq!(
        vfs.lookup_path(&thread, ctx, &too_long, LookupFlags::FOLLOW_LAST_SYMLINK)
            .unwrap_err(),
        Errno::ENAMETOOLONG
    );

    // Check leaf-only pinning: intermediate dirs (/a, /a/b, /a/b/c) stay at pin_count == 0!
    let p_a = vfs
        .lookup_path(&thread, ctx, b"/a", LookupFlags::FOLLOW_LAST_SYMLINK)
        .unwrap();
    let d_a = p_a.dentry;
    vfs.unpin_path(&thread, p_a);
    assert_eq!(root_fs.dentry_pin_count(&thread, d_a), Some(0));

    let (lf_before, _) = vfs.walk_stats().snapshot();
    let leaf = vfs
        .lookup_path(
            &thread,
            ctx,
            b"///a//./b/../b/c/./hello.txt",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    let (lf_after, _) = vfs.walk_stats().snapshot();
    assert!(
        lf_after > lf_before,
        "expected lock-free path walk fast path"
    );
    assert_eq!(root_fs.dentry_pin_count(&thread, d_a), Some(0));
    assert_eq!(root_fs.dentry_pin_count(&thread, leaf.dentry), Some(1));
    vfs.unpin_path(&thread, leaf);

    // Lookup long 255-byte name via lock-free walk.
    let long_leaf = vfs
        .lookup_path(&thread, ctx, &long_path, LookupFlags::FOLLOW_LAST_SYMLINK)
        .unwrap();
    assert_eq!(root_fs.stat_inode(long_leaf.inode).unwrap().size, 7);
    vfs.unpin_path(&thread, long_leaf);

    // Relative (with `..`) and absolute symlinks.
    vfs.symlink(&thread, ctx, b"../a/b/c/hello.txt", b"/a/rel_link")
        .unwrap();
    vfs.symlink(&thread, ctx, b"/a/b/c", b"/abs_dir_link")
        .unwrap();
    assert_eq!(
        vfs.readlink(&thread, ctx, b"/a/rel_link").unwrap(),
        b"../a/b/c/hello.txt"
    );

    let st_follow = vfs.stat(&thread, ctx, b"/a/rel_link").unwrap();
    let st_lstat = vfs.lstat(&thread, ctx, b"/a/rel_link").unwrap();
    assert_eq!(st_follow.size, 10);
    assert_ne!(st_follow.ino, st_lstat.ino);

    // Following symlink through directory component + trailing slash on dir symlink.
    let via_dir_link = vfs
        .lookup_path(
            &thread,
            ctx,
            b"/abs_dir_link/hello.txt",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    assert_eq!(
        root_fs.stat_inode(via_dir_link.inode).unwrap().ino,
        st_follow.ino
    );
    vfs.unpin_path(&thread, via_dir_link);

    // Trailing slash on regular file symlink -> ENOTDIR.
    assert_eq!(
        vfs.lookup_path(&thread, ctx, b"/a/rel_link/", LookupFlags::EMPTY)
            .unwrap_err(),
        Errno::ENOTDIR
    );

    // Symlink loop -> ELOOP (MAXSYMLINKS = 40).
    vfs.symlink(&thread, ctx, b"loop_b", b"/loop_a").unwrap();
    vfs.symlink(&thread, ctx, b"loop_a", b"/loop_b").unwrap();
    assert_eq!(
        vfs.lookup_path(&thread, ctx, b"/loop_a", LookupFlags::FOLLOW_LAST_SYMLINK)
            .unwrap_err(),
        Errno::ELOOP
    );

    // Chain of 40 symlinks succeeds, 41st fails with ELOOP.
    vfs.mkdir(&thread, ctx, b"/chain", 0o755).unwrap();
    let target_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/chain/s0",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.close(&thread, &fds, target_fd).unwrap();
    for i in 1..=41 {
        let link = format!("/chain/s{i}");
        let prev = format!("s{}", i - 1);
        vfs.symlink(&thread, ctx, prev.as_bytes(), link.as_bytes())
            .unwrap();
    }
    let ok40 = vfs
        .lookup_path(
            &thread,
            ctx,
            b"/chain/s40",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    vfs.unpin_path(&thread, ok40);
    assert_eq!(
        vfs.lookup_path(
            &thread,
            ctx,
            b"/chain/s41",
            LookupFlags::FOLLOW_LAST_SYMLINK
        )
        .unwrap_err(),
        Errno::ELOOP
    );

    // Chroot clamping & SCOPED_BENEATH / SCOPED_IN_ROOT.
    let child_ctx = vfs
        .fs_contexts()
        .clone_context(&thread, vfs.mounts(), ctx)
        .unwrap();
    vfs.chroot(&thread, child_ctx, b"/a/b").unwrap();
    vfs.chdir(&thread, child_ctx, b"/").unwrap();

    // `..` at chroot root stays clamped at `/a/b` (so `/../../c/hello.txt` resolves to `/a/b/c/hello.txt`).
    let clamped = vfs
        .lookup_path(
            &thread,
            child_ctx,
            b"/../../../c/hello.txt",
            LookupFlags::FOLLOW_LAST_SYMLINK,
        )
        .unwrap();
    assert_eq!(
        root_fs.stat_inode(clamped.inode).unwrap().ino,
        st_follow.ino
    );
    vfs.unpin_path(&thread, clamped);

    // SCOPED_BENEATH rejects escaping above start or absolute paths with EXDEV.
    assert_eq!(
        vfs.lookup_path(
            &thread,
            ctx,
            b"/a/b",
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );
    vfs.chdir(&thread, ctx, b"/a/b").unwrap();
    assert_eq!(
        vfs.lookup_path(
            &thread,
            ctx,
            b"../b",
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );

    vfs.unpin_fs_context(&thread, child_ctx);
    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn multiple_independent_mounted_filesystems_hazard_a_f7_1() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/mnt", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/mnt/a", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/mnt/b", 0o755).unwrap();

    // Build two completely independent MemFs instances BEFORE mounting them.
    let fs_a = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    let fs_b = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    let fs_c = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();

    let (a_file_d, a_file_i) = fs_a
        .create_file_with_bytes(
            &thread,
            fs_a.filesystem().root_dentry(),
            b"id.txt",
            0o644,
            b"from-fs-A",
        )
        .unwrap();
    let (b_file_d, b_file_i) = fs_b
        .create_file_with_bytes(
            &thread,
            fs_b.filesystem().root_dentry(),
            b"id.txt",
            0o644,
            b"from-fs-B",
        )
        .unwrap();
    let _ = fs_a
        .create_dir(&thread, fs_a.filesystem().root_dentry(), b"nested", 0o755)
        .unwrap();
    let _ = fs_c
        .create_file_with_bytes(
            &thread,
            fs_c.filesystem().root_dentry(),
            b"deep.txt",
            0o644,
            b"from-fs-C",
        )
        .unwrap();

    // Prove overlapping local table indices (`0..N`) across the two independent images!
    assert_eq!(
        fs_a.filesystem().root_dentry().index,
        fs_b.filesystem().root_dentry().index
    );
    assert_eq!(a_file_d.index, b_file_d.index);
    assert_eq!(a_file_i.index, b_file_i.index);
    assert_ne!(
        fs_a.filesystem().table_set().id(),
        fs_b.filesystem().table_set().id()
    );

    // Mount all three filesystems (including nested mount /mnt/a/nested!).
    let mnt_a = vfs
        .mount_at(
            &thread,
            ctx,
            b"/mnt/a",
            fs_a.filesystem(),
            MountFlags::EMPTY,
        )
        .unwrap();
    let mnt_b = vfs
        .mount_at(
            &thread,
            ctx,
            b"/mnt/b",
            fs_b.filesystem(),
            MountFlags::EMPTY,
        )
        .unwrap();
    let mnt_c = vfs
        .mount_at(
            &thread,
            ctx,
            b"/mnt/a/nested",
            fs_c.filesystem(),
            MountFlags::EMPTY,
        )
        .unwrap();
    assert_ne!(mnt_a, mnt_b);
    assert_ne!(mnt_a, mnt_c);

    // Read forward across mount boundaries.
    let fds = FdTable::with_default_limit();
    let read_all = |path: &[u8]| -> Vec<u8> {
        let fd = vfs
            .open(&thread, ctx, &fds, path, OpenFlags::RDONLY, 0)
            .unwrap();
        let mut buf = vec![0u8; 64];
        let n = vfs.read(&thread, &fds, fd, &mut buf).unwrap();
        vfs.close(&thread, &fds, fd).unwrap();
        buf.truncate(n);
        buf
    };

    assert_eq!(read_all(b"/mnt/a/id.txt"), b"from-fs-A");
    assert_eq!(read_all(b"/mnt/b/id.txt"), b"from-fs-B");
    assert_eq!(read_all(b"/mnt/a/nested/deep.txt"), b"from-fs-C");

    // Walk backwards (`..`) across mount boundaries in both single and nested mounts!
    assert_eq!(read_all(b"/mnt/a/../b/id.txt"), b"from-fs-B");
    assert_eq!(read_all(b"/mnt/a/nested/../id.txt"), b"from-fs-A");
    assert_eq!(read_all(b"/mnt/a/nested/../../b/id.txt"), b"from-fs-B");

    // Distinct `st_dev` per mounted filesystem.
    let st_a = vfs.stat(&thread, ctx, b"/mnt/a/id.txt").unwrap();
    let st_b = vfs.stat(&thread, ctx, b"/mnt/b/id.txt").unwrap();
    assert_ne!(st_a.dev, st_b.dev);

    // Cross-mount rename and link must fail with EXDEV.
    assert_eq!(
        vfs.rename(&thread, ctx, b"/mnt/a/id.txt", b"/mnt/b/moved.txt", 0)
            .unwrap_err(),
        Errno::EXDEV
    );
    assert_eq!(
        vfs.link(&thread, ctx, b"/mnt/a/id.txt", b"/mnt/b/linked.txt")
            .unwrap_err(),
        Errno::EXDEV
    );

    // Busy unmount checks:
    // 1. Cannot unmount root mount -> EBUSY.
    assert_eq!(
        vfs.mounts()
            .umount(&thread, vfs.mounts().root_mount())
            .unwrap_err(),
        Errno::EBUSY
    );
    // 2. Cannot unmount /mnt/a while /mnt/a/nested is mounted underneath -> EBUSY.
    assert_eq!(
        vfs.umount_at(&thread, ctx, b"/mnt/a").unwrap_err(),
        Errno::EBUSY
    );
    // 3. Cannot unmount /mnt/b while an open FD holds a file inside /mnt/b -> EBUSY.
    let held_fd = vfs
        .open(&thread, ctx, &fds, b"/mnt/b/id.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    assert_eq!(
        vfs.umount_at(&thread, ctx, b"/mnt/b").unwrap_err(),
        Errno::EBUSY
    );
    vfs.close(&thread, &fds, held_fd).unwrap();

    // 4. Clean unmount once no longer busy, and detached mount rejects new pins (Hazard O:D2.2).
    vfs.umount_at(&thread, ctx, b"/mnt/a/nested").unwrap();
    vfs.umount_at(&thread, ctx, b"/mnt/a").unwrap();
    vfs.umount_at(&thread, ctx, b"/mnt/b").unwrap();

    {
        let pin = thread.pin();
        assert!(!vfs.mounts().try_pin_mount(&pin, mnt_b));
        assert!(!vfs.mounts().try_pin_mount(&pin, mnt_c));
    }

    // After unmounting /mnt/b, /mnt/b/id.txt is gone again!
    assert_eq!(
        vfs.stat(&thread, ctx, b"/mnt/b/id.txt").unwrap_err(),
        Errno::ENOENT
    );

    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn audit_3_mount_fs_slot_quiescence_prevents_aba_and_reclaims_after_quiesce() {
    let (domain, vfs, _root_mem, mut thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/mnt", 0o755).unwrap();

    // Register a second online thread that simulates a lock-free walker staying online
    // across unmount + remount without passing a quiescent point yet.
    let mut online_walker = domain.register();

    let fs1 = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    let m1 = vfs
        .mount_at(&thread, ctx, b"/mnt", fs1.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let slot1 = {
        let pin = online_walker.pin();
        vfs.mounts().meta_lockfree(&pin, m1).unwrap().fs_slot
    };

    // Unmount `fs1` and immediately mount `fs2` while `online_walker` is still online!
    vfs.umount_at(&thread, ctx, b"/mnt").unwrap();
    let fs2 = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    let m2 = vfs
        .mount_at(&thread, ctx, b"/mnt", fs2.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let slot2 = {
        let pin = thread.pin();
        vfs.mounts().meta_lockfree(&pin, m2).unwrap().fs_slot
    };

    // CRITICAL (Audit #3): `slot1` MUST NOT be immediately recycled while `online_walker`
    // is still online at the pre-retirement epoch!
    assert_ne!(
        slot1, slot2,
        "fs_slot was recycled before quiescence while an online walker was active!"
    );
    assert!(
        vfs.mounts().get_fs_for_thread(&online_walker, m1).is_none(),
        "stale mount handle must never resolve to a newly mounted filesystem"
    );

    // Once EVERY registered thread passes quiescence and `poll_reclaim()` runs, `slot1`
    // becomes safe to recycle cleanly!
    online_walker.quiesce();
    thread.quiesce_and_advance();
    online_walker.quiesce();
    thread.quiesce_and_advance();
    vfs.mounts().poll_reclaim();

    vfs.mkdir(&thread, ctx, b"/mnt2", 0o755).unwrap();
    let fs3 = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    let m3 = vfs
        .mount_at(&thread, ctx, b"/mnt2", fs3.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let slot3 = {
        let pin = thread.pin();
        vfs.mounts().meta_lockfree(&pin, m3).unwrap().fs_slot
    };
    assert_eq!(
        slot3, slot1,
        "quiesced fs_slot should be recycled after all online threads pass quiescence"
    );

    // Stress concurrent mount/umount vs lock-free walkers verifying no stale cross-FS errors.
    vfs.umount_at(&thread, ctx, b"/mnt2").unwrap();
    vfs.umount_at(&thread, ctx, b"/mnt").unwrap();

    let fs_alpha = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    fs_alpha
        .create_file_with_bytes(
            &thread,
            fs_alpha.filesystem().root_dentry(),
            b"probe",
            0o644,
            b"alpha",
        )
        .unwrap();
    let fs_beta = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    fs_beta
        .create_file_with_bytes(
            &thread,
            fs_beta.filesystem().root_dentry(),
            b"other",
            0o644,
            b"beta",
        )
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(5)); // 3 walkers + 1 mounter + main
    let mut joins = Vec::new();
    for _ in 0..3 {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0).unwrap();
            b.wait();
            let mut walks = 0usize;
            while !s.load(Ordering::Relaxed) {
                match v.lookup_path(&rt, my_ctx, b"/mnt/probe", LookupFlags::FOLLOW_LAST_SYMLINK) {
                    Ok(p) => v.unpin_path(&rt, p),
                    Err(Errno::ENOENT) => {}
                    Err(other) => panic!("unexpected mount-race lookup error: {other:?}"),
                }
                walks += 1;
                if (walks & 31) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            walks
        }));
    }
    {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        let fa = fs_alpha.filesystem();
        let fb = fs_beta.filesystem();
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0).unwrap();
            b.wait();
            let mut toggles = 0usize;
            let mut mounted = false;
            while !s.load(Ordering::Relaxed) {
                if !mounted {
                    let target_fs = if (toggles & 1) == 0 {
                        Arc::clone(&fa)
                    } else {
                        Arc::clone(&fb)
                    };
                    if v.mount_at(&rt, my_ctx, b"/mnt", target_fs, MountFlags::EMPTY)
                        .is_ok()
                    {
                        mounted = true;
                    }
                } else if v.umount_at(&rt, my_ctx, b"/mnt").is_ok() {
                    mounted = false;
                    toggles += 1;
                }
                if (toggles & 15) == 0 {
                    rt.quiesce();
                }
            }
            while mounted {
                if v.umount_at(&rt, my_ctx, b"/mnt").is_ok() {
                    mounted = false;
                } else {
                    thread::yield_now();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            toggles
        }));
    }

    drop(online_walker);
    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(150));
    });
    stop.store(true, Ordering::Relaxed);
    let ops: usize = joins.into_iter().map(|j| j.join().unwrap()).sum();
    assert!(ops > 200);
    let _ = vfs.umount_at(&thread, ctx, b"/mnt");
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 14. Audit #4 regression: SCOPED_BENEATH & SCOPED_IN_ROOT bypasses closed
// ---------------------------------------------------------------------------

#[test]
fn audit_4_scoped_beneath_and_in_root_mountpoint_overmount_and_rename_race() {
    let (domain, vfs, root_mem, mut thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/mnt", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/mnt/sub", 0o755).unwrap();
    let fds = FdTable::with_default_limit();
    // Create a file INSIDE `/mnt/sub` on root_fs BEFORE overmounting it.
    let under_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/mnt/sub/under.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.close(&thread, &fds, under_fd).unwrap();

    // Capture a handle to `/mnt/sub` BEFORE mounting over it (simulates `chdir` before overmount).
    let overmounted_start = vfs
        .lookup_path(&thread, ctx, b"/mnt/sub", LookupFlags::EMPTY)
        .unwrap();

    // Build and mount `sub_fs` on `/mnt/sub`, plus a nested mount `nested_fs` on `/mnt/sub/nested`!
    let sub_fs = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    sub_fs
        .create_dir(&thread, sub_fs.filesystem().root_dentry(), b"child", 0o755)
        .unwrap();
    sub_fs
        .create_dir(&thread, sub_fs.filesystem().root_dentry(), b"nested", 0o755)
        .unwrap();
    sub_fs
        .create_file_with_bytes(
            &thread,
            sub_fs.filesystem().root_dentry(),
            b"over.txt",
            0o644,
            b"over",
        )
        .unwrap();
    vfs.mount_at(
        &thread,
        ctx,
        b"/mnt/sub",
        sub_fs.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    let nested_fs = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_at(
        &thread,
        ctx,
        b"/mnt/sub/nested",
        nested_fs.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    let root_h = vfs.fs_contexts().snapshot(ctx).unwrap().root();

    // 1. Overmounted relative `start` does NOT follow mounts at walk entry (Linux chdir semantics)!
    let under_resolved = vfs
        .lookup_path_from(
            &thread,
            root_h,
            overmounted_start.as_handle(),
            b"under.txt",
            LookupFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(under_resolved.mount, vfs.mounts().root_mount());
    vfs.unpin_path(&thread, under_resolved);
    // And `..` with `SCOPED_BENEATH` from overmounted `start` MUST return `EXDEV`!
    assert_eq!(
        vfs.lookup_path_from(
            &thread,
            root_h,
            overmounted_start.as_handle(),
            b"..",
            LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );
    vfs.unpin_path(&thread, overmounted_start);

    // 2. `SCOPED_BENEATH` from mounted root `start` (`/mnt/sub`):
    //    - `..` -> `EXDEV`
    //    - `nested/..` -> lands on `/mnt/sub`, succeeds!
    //    - `nested/../..` -> climbs out of `nested` onto `start`, then tries to go above `start` -> `EXDEV`!
    let mp_start = vfs
        .lookup_path(&thread, ctx, b"/mnt/sub", LookupFlags::EMPTY)
        .unwrap();
    assert_eq!(
        vfs.lookup_path_from(
            &thread,
            root_h,
            mp_start.as_handle(),
            b"..",
            LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );
    let back_to_mp = vfs
        .lookup_path_from(
            &thread,
            root_h,
            mp_start.as_handle(),
            b"nested/..",
            LookupFlags::SCOPED_BENEATH,
        )
        .unwrap();
    assert_eq!(back_to_mp.as_handle(), mp_start.as_handle());
    vfs.unpin_path(&thread, back_to_mp);

    assert_eq!(
        vfs.lookup_path_from(
            &thread,
            root_h,
            mp_start.as_handle(),
            b"nested/../..",
            LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );

    // 3. `SCOPED_BENEATH` when `start == root`: `..` MUST still return `EXDEV` (not clamp)!
    assert_eq!(
        vfs.lookup_path_from(&thread, root_h, root_h, b"..", LookupFlags::SCOPED_BENEATH,)
            .unwrap_err(),
        Errno::EXDEV
    );

    // 4. `SCOPED_IN_ROOT` on mountpoint `start`: clamps `..` and `/` cleanly to `start`!
    let clamped_mp = vfs
        .lookup_path_from(
            &thread,
            root_h,
            mp_start.as_handle(),
            b"nested/../../..",
            LookupFlags::SCOPED_IN_ROOT,
        )
        .unwrap();
    assert_eq!(clamped_mp.as_handle(), mp_start.as_handle());
    vfs.unpin_path(&thread, clamped_mp);

    let via_in_root_abs = vfs
        .lookup_path_from(
            &thread,
            root_h,
            mp_start.as_handle(),
            b"/../../over.txt",
            LookupFlags::SCOPED_IN_ROOT,
        )
        .unwrap();
    assert_eq!(via_in_root_abs.mount, mp_start.mount);
    vfs.unpin_path(&thread, via_in_root_abs);
    vfs.unpin_path(&thread, mp_start);

    // 5. Pinned fallback path (`MapBacking` with `supports_lookup_miss() == true`) enforces
    //    `SCOPED_BENEATH` and `SCOPED_IN_ROOT` mountpoint checks identically!
    let mut backing_map = HashMap::new();
    backing_map.insert(
        (1u64, b"lazy_dir".to_vec()),
        BackingEntry {
            ino: 10,
            mode: S_IFDIR | 0o755,
            uid: 0,
            gid: 0,
            nlink: 2,
            size: 0,
            rdev: 0,
            file_kind: FileKind::DIRECTORY,
            backend_id: 0,
            symlink_target: None,
        },
    );
    let lazy_fs = Filesystem::new(
        Arc::clone(&domain),
        &thread,
        FilesystemConfig::compact("lazy-scoped"),
        Some(Arc::new(MapBacking {
            entries: RwLock::new(backing_map),
        })),
    )
    .unwrap();
    vfs.mkdir(&thread, ctx, b"/lazy", 0o755).unwrap();
    vfs.mount_at(&thread, ctx, b"/lazy", lazy_fs, MountFlags::EMPTY)
        .unwrap();
    let lazy_start = vfs
        .lookup_path(&thread, ctx, b"/lazy", LookupFlags::EMPTY)
        .unwrap();
    // `lazy_dir` is uncached so lockfree returns `NeedFallback` -> exercises `lookup_path_pinned`!
    let (_, fb_before) = vfs.walk_stats().snapshot();
    assert_eq!(
        vfs.lookup_path_from(
            &thread,
            root_h,
            lazy_start.as_handle(),
            b"lazy_dir/../..",
            LookupFlags::SCOPED_BENEATH,
        )
        .unwrap_err(),
        Errno::EXDEV
    );
    let (_, fb_after) = vfs.walk_stats().snapshot();
    assert!(
        fb_after > fb_before,
        "expected pinned fallback walk for lazy-backed SCOPED_BENEATH test"
    );
    vfs.unpin_path(&thread, lazy_start);

    // 6. Concurrent scoped walk (`SCOPED_BENEATH` + `SCOPED_IN_ROOT`) racing with rename
    //    moving a traversed subdirectory outside `start`: MUST NEVER escape `start`!
    vfs.mkdir(&thread, ctx, b"/jail", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/jail/inner", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/jail/inner/deep", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/outside", 0o755).unwrap();
    let sec_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/outside/secret",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o600,
        )
        .unwrap();
    let secret_ino = vfs.fstat(&thread, &fds, sec_fd).unwrap().ino;
    vfs.close(&thread, &fds, sec_fd).unwrap();

    let jail_start = vfs
        .lookup_path(&thread, ctx, b"/jail", LookupFlags::EMPTY)
        .unwrap();
    let jail_handle = jail_start.as_handle();

    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(5)); // 3 scoped walkers + 1 adversarial renamer + main
    let eagain_seen = Arc::new(AtomicUsize::new(0));
    let mut joins = Vec::new();

    for tid in 0..3 {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        let ea = Arc::clone(&eagain_seen);
        let rfs = root_mem.filesystem();
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let flags = if tid == 0 {
                LookupFlags::SCOPED_BENEATH
            } else {
                LookupFlags::SCOPED_IN_ROOT
            };
            let mut iters = 0usize;
            while !s.load(Ordering::Relaxed) {
                match v.lookup_path_from(&rt, root_h, jail_handle, b"inner/deep/../../secret", flags)
                {
                    Ok(p) => {
                        let st = rfs.stat_inode(p.inode).unwrap();
                        v.unpin_path(&rt, p);
                        assert_ne!(
                            st.ino, secret_ino,
                            "SANDBOX ESCAPE: scoped walk reached /outside/secret during concurrent rename!"
                        );
                    }
                    Err(Errno::EAGAIN) => {
                        ea.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(Errno::ENOENT | Errno::EXDEV) => {}
                    Err(other) => panic!("unexpected scoped race error: {other:?}"),
                }
                iters += 1;
                if (iters & 31) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            iters
        }));
    }

    // Adversarial renamer moving `/jail/inner/deep` <-> `/outside/deep` continuously!
    {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0).unwrap();
            b.wait();
            let mut n = 0usize;
            while !s.load(Ordering::Relaxed) {
                let _ = v.rename(&rt, my_ctx, b"/jail/inner/deep", b"/outside/deep", 0);
                let _ = v.rename(&rt, my_ctx, b"/outside/deep", b"/jail/inner/deep", 0);
                n += 1;
                if (n & 31) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            n
        }));
    }

    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(150));
    });
    stop.store(true, Ordering::Relaxed);
    let total_iters: usize = joins.into_iter().map(|j| j.join().unwrap()).sum();
    assert!(total_iters > 500);
    // Clean up.
    vfs.unpin_path(&thread, jail_start);
    vfs.umount_at(&thread, ctx, b"/lazy").unwrap();
    vfs.umount_at(&thread, ctx, b"/mnt/sub/nested").unwrap();
    vfs.umount_at(&thread, ctx, b"/mnt/sub").unwrap();
    vfs.unpin_fs_context(&thread, ctx);
}
