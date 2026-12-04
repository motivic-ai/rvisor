//! ExtentFs audit regression tests: MAP_SHARED persistence, concurrent eviction/rename,
//! mid-page truncate, unlink frame reclamation, and write/mmap coherence.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use core::sync::atomic::{AtomicBool, Ordering};
use extentfs_proc_common::{PAGE_U64, TestEnv, TestPlatform, new_standalone_host};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::MAP_SHARED;
use rvisor_kernel_core::{Access, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{
    ExtentFsConfig, FdTable, FileContentHost, FsBudget, MemoryImageBuilder, OpenFlags,
    RENAME_NOREPLACE, SeekFrom, StandaloneFileContentHost,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{TableSet, held_lock_count};
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn audit_1_extentfs_map_shared_persists_across_munmap_and_dentry_eviction() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mm_evict", 0o755)
        .unwrap();

    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let baseline_frames = pool.live_frames();

    let mut initial = vec![0u8; 3 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..].fill(0x33);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"shared.bin", 0o644, &initial);
    for i in 0..8 {
        b.add_file(1, format!("cold_{i}.bin").as_bytes(), 0o644, b"cold");
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/mm_evict",
            b.build(),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(2),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Open `/mm_evict/shared.bin`, map MAP_SHARED, write page 1 ONLY through mmap (never Vfs::write!).
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm_evict/shared.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("Handle<FileContent>");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();
    mm.handle_fault(as_h, va + PAGE_U64, Access::WRITE).unwrap();
    mm.copy_out(as_h, va + PAGE_U64, &[0xAB; 64]).unwrap();

    // Even after snapshot write-protect (which re-marks extents cow_on_write = true),
    // sticky dirtiness MUST still protect the file across munmap + dentry eviction!
    mm.write_protect_file_content(fc).unwrap();
    assert!(mm.file_content_is_dirty(fc));

    // Close FD and unmap completely so pin count and rmap both drop to 0.
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.munmap(&env.thread, as_h, va, 3 * PAGE_U64).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();

    // Populate extra cold dentries and evict aggressively to budget!
    for i in 0..8 {
        let _ = env
            .vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                format!("/mm_evict/cold_{i}.bin").as_bytes(),
            )
            .unwrap();
    }
    let report = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(report.evicted_dentries >= 7);
    assert!(efs.filesystem().memory_stats().dentry_live_rows <= 2);

    // Re-open `/mm_evict/shared.bin` after dentry eviction: MAP_SHARED writes MUST persist!
    let fd2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm_evict/shared.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut read_back = vec![0u8; 3 * PAGE_SIZE];
    let n = env
        .vfs
        .pread(&env.thread, &env.fds, fd2, 0, &mut read_back)
        .unwrap();
    assert_eq!(n, 3 * PAGE_SIZE);
    assert!(read_back[..PAGE_SIZE].iter().all(|&x| x == 0x11));
    assert!(
        read_back[PAGE_SIZE..PAGE_SIZE + 64]
            .iter()
            .all(|&x| x == 0xAB)
    );
    assert!(
        read_back[PAGE_SIZE + 64..2 * PAGE_SIZE]
            .iter()
            .all(|&x| x == 0x22)
    );
    assert!(read_back[2 * PAGE_SIZE..].iter().all(|&x| x == 0x33));
    env.vfs.close(&env.thread, &env.fds, fd2).unwrap();

    // Cleanly unmount and reclaim shared MmManager FileContents.
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/mm_evict")
        .unwrap();
    efs.unmount(&env.thread).unwrap();
    assert_eq!(pool.live_frames(), baseline_frames);
    drop(efs);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}
#[test]
fn audit_3_5_9_extentfs_concurrent_eviction_relookup_rename_unlink_and_hardlinks() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/hl", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/race", 0o755)
        .unwrap();

    // Part A (Finding 9): Concurrent cold lookup of 32 hardlink pairs in different dirs
    // must ALWAYS deduplicate to a SINGLE live `Handle<Inode>` per base `ino`!
    const PAIRS: usize = 32;
    let mut b_hl = MemoryImageBuilder::new();
    let d1 = b_hl.add_dir(1, b"d1", 0o755);
    let d2 = b_hl.add_dir(1, b"d2", 0o755);
    for i in 0..PAIRS {
        let name = format!("f{i}");
        let ino = b_hl.add_file(d1, name.as_bytes(), 0o644, format!("pair-{i}").as_bytes());
        b_hl.add_hardlink(d2, name.as_bytes(), ino);
    }
    let efs_hl = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/hl",
            b_hl.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();

    for i in 0..PAIRS {
        let barrier = Arc::new(Barrier::new(2));
        let v1 = Arc::clone(&env.vfs);
        let q1 = Arc::clone(&env.quiescence);
        let b1 = Arc::clone(&barrier);
        let fs_ctx = env.fs_ctx;
        let p1 = format!("/hl/d1/f{i}").into_bytes();
        let t1 = thread::spawn(move || {
            let thr = q1.register();
            b1.wait();
            let pp = v1
                .lookup_path(&thr, fs_ctx, &p1, rvisor_kernel_fs::LookupFlags::EMPTY)
                .unwrap();
            let ih = pp.inode;
            v1.unpin_path(&thr, pp);
            ih
        });
        let p2 = format!("/hl/d2/f{i}").into_bytes();
        barrier.wait();
        let pp2 = env
            .vfs
            .lookup_path(
                &env.thread,
                fs_ctx,
                &p2,
                rvisor_kernel_fs::LookupFlags::EMPTY,
            )
            .unwrap();
        let ih2 = pp2.inode;
        env.vfs.unpin_path(&env.thread, pp2);
        let ih1 = t1.join().unwrap();
        assert_eq!(
            ih1, ih2,
            "concurrent cold lookup of base hardlinks for pair {i} allocated distinct Handle<Inode>"
        );
    }
    // Root + d1 + d2 + PAIRS unique file inodes (never 2 * PAIRS!).
    assert_eq!(
        efs_hl.filesystem().memory_stats().inode_live_rows,
        3 + PAIRS
    );

    // Part B (Findings 3 & 5): Concurrent eviction racing with `rename(RENAME_NOREPLACE)`,
    // `unlink`, and `open/read` re-lookup!
    let mut b_race = MemoryImageBuilder::new();
    b_race.add_file(1, b"dest_keep", 0o644, b"MUST_NOT_BE_REPLACED");
    b_race.add_file(1, b"src_keep", 0o644, b"SRC_DATA");
    for i in 0..16 {
        b_race.add_file(
            1,
            format!("read_{i}").as_bytes(),
            0o644,
            format!("payload-{i:04}").as_bytes(),
        );
        b_race.add_file(
            1,
            format!("unlink_{i}").as_bytes(),
            0o644,
            b"to-be-unlinked",
        );
    }

    let efs_race = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/race",
            b_race.build(),
            new_standalone_host(),
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(4),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_ev = Arc::clone(&stop);
    let fs_ev = efs_race.filesystem();
    let q_ev = Arc::clone(&env.quiescence);
    let evictor = thread::spawn(move || {
        let thr = q_ev.register();
        while !stop_ev.load(Ordering::Acquire) {
            let _ = fs_ev.evict_unpinned(&thr, 32);
            thread::yield_now();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Worker 1: repeatedly attempt `rename(RENAME_NOREPLACE)` over `dest_keep` under eviction!
    let v_ren = Arc::clone(&env.vfs);
    let q_ren = Arc::clone(&env.quiescence);
    let ctx_ren = env.fs_ctx;
    let renamer = thread::spawn(move || {
        let thr = q_ren.register();
        for _ in 0..200 {
            let err = v_ren
                .rename(
                    &thr,
                    ctx_ren,
                    b"/race/src_keep",
                    b"/race/dest_keep",
                    RENAME_NOREPLACE,
                )
                .unwrap_err();
            assert_eq!(
                err,
                Errno::EEXIST,
                "RENAME_NOREPLACE raced with eviction and failed with {err:?}"
            );
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Worker 2: repeatedly open/read/close base files racing against `evict_unpinned` (Finding 3).
    let v_rd = Arc::clone(&env.vfs);
    let q_rd = Arc::clone(&env.quiescence);
    let ctx_rd = env.fs_ctx;
    let reader = thread::spawn(move || {
        let thr = q_rd.register();
        let fds = FdTable::new(64);
        let mut buf = [0u8; 32];
        for round in 0..200 {
            let idx = round % 16;
            let path = format!("/race/read_{idx}");
            let expected = format!("payload-{idx:04}");
            let fd = v_rd
                .open(&thr, ctx_rd, &fds, path.as_bytes(), OpenFlags::RDONLY, 0)
                .unwrap();
            let n = v_rd.read(&thr, &fds, fd, &mut buf).unwrap();
            assert_eq!(&buf[..n], expected.as_bytes());
            v_rd.close(&thr, &fds, fd).unwrap();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Main thread: unlink all 16 `unlink_*` files while eviction hammers the same mount (Finding 5).
    for i in 0..16 {
        let path = format!("/race/unlink_{i}");
        env.vfs
            .unlink(&env.thread, env.fs_ctx, path.as_bytes())
            .unwrap();
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, path.as_bytes())
                .unwrap_err(),
            Errno::ENOENT
        );
    }

    renamer.join().unwrap();
    reader.join().unwrap();
    stop.store(true, Ordering::Release);
    evictor.join().unwrap();

    // `dest_keep` and `src_keep` MUST both still exist untouched.
    assert_eq!(
        env.read_to_string(b"/race/dest_keep").unwrap(),
        "MUST_NOT_BE_REPLACED"
    );
    assert_eq!(env.read_to_string(b"/race/src_keep").unwrap(), "SRC_DATA");

    // Part C (Finding 10): `O_CREAT` publishes `Handle<FileContent>` atomically and
    // concurrent writes + truncates keep `stat().size` synchronized with `FileContent::size`.
    let created_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/race/atomic_new.bin",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    let created_fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, created_fd)
        .unwrap();
    assert!(created_fc.is_some());
    env.vfs.close(&env.thread, &env.fds, created_fd).unwrap();

    let v_w1 = Arc::clone(&env.vfs);
    let q_w1 = Arc::clone(&env.quiescence);
    let ctx_w1 = env.fs_ctx;
    let t_write = thread::spawn(move || {
        let thr = q_w1.register();
        let fds = FdTable::new(16);
        let fd = v_w1
            .open(
                &thr,
                ctx_w1,
                &fds,
                b"/race/atomic_new.bin",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        for i in 1..=64u64 {
            let payload = vec![0x5A; (i * 64) as usize];
            let _ = v_w1.pwrite(&thr, &fds, fd, 0, &payload).unwrap();
        }
        v_w1.close(&thr, &fds, fd).unwrap();
    });
    for i in 1..=64u64 {
        env.vfs
            .truncate(&env.thread, env.fs_ctx, b"/race/atomic_new.bin", i * 32)
            .unwrap();
    }
    t_write.join().unwrap();

    let st_final = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/race/atomic_new.bin")
        .unwrap();
    let fd_chk = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/race/atomic_new.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let seek_end = env
        .vfs
        .lseek(&env.thread, &env.fds, fd_chk, SeekFrom::End(0))
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_chk).unwrap();
    assert_eq!(st_final.size, seek_end);
    assert_eq!(held_lock_count(), 0);
}
#[test]
fn audit_6_standalone_host_mid_page_truncate_shrink_and_grow_zeroes_tail() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/trunc", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    let payload = vec![0xAA; 2 * PAGE_SIZE];
    b.add_file(1, b"data.bin", 0o644, &payload);

    let _efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/trunc",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Do NOT read page 0 beforehand (remains uncached in StandaloneFileContentHost!).
    // Shrink mid-page to 100 bytes, then grow back to 2 full pages.
    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/trunc/data.bin", 100)
        .unwrap();
    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/trunc/data.bin", 2 * PAGE_U64)
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/trunc/data.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let mut out = vec![0xFFu8; 2 * PAGE_SIZE];
    let n = env
        .vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut out)
        .unwrap();
    assert_eq!(n, 2 * PAGE_SIZE);
    assert!(out[..100].iter().all(|&x| x == 0xAA));
    assert!(
        out[100..].iter().all(|&x| x == 0x00),
        "bytes past mid-page shrink point must read as zero, never resurrected base bytes"
    );

    // Subsequent write within `[0..10]` must also keep `[100..]` zeroed.
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0xBB; 10])
        .unwrap();
    let n2 = env
        .vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut out)
        .unwrap();
    assert_eq!(n2, 2 * PAGE_SIZE);
    assert!(out[..10].iter().all(|&x| x == 0xBB));
    assert!(out[10..100].iter().all(|&x| x == 0xAA));
    assert!(out[100..].iter().all(|&x| x == 0x00));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_7_extentfs_unlink_modified_base_reclaims_frames_and_unmount_cleans_mm() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/reclaim", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/reclaim_mm", 0o755)
        .unwrap();

    // Part A: Unlinking a modified/copied-up base file (`nlink == 0`) immediately reclaims
    // its `FileContent`, `ExtentFileStore` handle, and `ExtentPool` frames (`live_frames == 0`).
    let pool = Arc::new(ExtentPool::new());
    let host = StandaloneFileContentHost::new(Arc::clone(&pool));
    let mut b = MemoryImageBuilder::new();
    let ino = b.add_file(1, b"big.bin", 0o644, &vec![0x33; 4 * PAGE_SIZE]);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/reclaim",
            b.build(),
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    env.write_all(b"/reclaim/big.bin", b"modified-base-data")
        .unwrap();
    assert!(pool.live_frames() > 0);
    assert!(efs.file_content_for_ino(ino).is_some());
    assert!(env.vfs.extent_store().active_file_count() > 0);

    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/reclaim/big.bin")
        .unwrap();
    assert_eq!(
        pool.live_frames(),
        0,
        "unlinking a modified base file (nlink == 0) must reclaim all ExtentPool frames"
    );
    assert!(efs.file_content_for_ino(ino).is_none());
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);

    // Part B: `ExtentFs::unmount(&thread)` cleans up all remaining `FileContent` rows in a
    // shared `MmManager` when a mount with dirty base/overlay files is unmounted.
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm_pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&mm_pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let mm_baseline_frames = mm_pool.live_frames();

    let mut b2 = MemoryImageBuilder::new();
    b2.add_file(1, b"stay.bin", 0o644, &vec![0x77; 2 * PAGE_SIZE]);
    let efs_mm = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/reclaim_mm",
            b2.build(),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();
    env.write_all(b"/reclaim_mm/stay.bin", b"dirty-on-mm")
        .unwrap();
    assert!(mm_pool.live_frames() > mm_baseline_frames);

    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/reclaim_mm")
        .unwrap();
    efs_mm.unmount(&env.thread).unwrap();
    assert_eq!(mm_pool.live_frames(), mm_baseline_frames);
    drop(efs_mm);
    drop(mm);
    assert_eq!(mm_pool.live_frames(), 0);
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_8_extentfs_write_preserves_concurrent_map_shared_page_in_same_unit() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/copyup_mm", 0o755)
        .unwrap();

    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let baseline_frames = pool.live_frames();

    // 4-page single extent (`16 KiB`): pages 0..4 have distinct base bytes.
    let mut initial = vec![0u8; 4 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..3 * PAGE_SIZE].fill(0x33);
    initial[3 * PAGE_SIZE..].fill(0x44);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"unit.bin", 0o644, &initial);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/copyup_mm",
            b.build(),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/copyup_mm/unit.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("FileContent");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let va = mm
        .mmap_file(&env.thread, as_h, 0, 4 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();

    // Dirty page 2 via MAP_SHARED BEFORE any Vfs::pwrite on the unit.
    mm.handle_fault(as_h, va + 2 * PAGE_U64, Access::WRITE)
        .unwrap();
    mm.copy_out(as_h, va + 2 * PAGE_U64, &1u64.to_le_bytes())
        .unwrap();

    // Concurrently hammer monotonic u64 stores onto already-writable MAP_SHARED page 2
    // while the main thread triggers copy-up of the same CopyUpUnit via pwrite to page 0!
    let barrier = Arc::new(Barrier::new(2));
    let b_bg = Arc::clone(&barrier);
    let mm_bg = Arc::clone(&mm);
    let bg = thread::spawn(move || {
        b_bg.wait();
        for seq in 2u64..=2000 {
            mm_bg
                .copy_out(as_h, va + 2 * PAGE_U64, &seq.to_le_bytes())
                .unwrap();
        }
    });

    barrier.wait();
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0x99; 32])
        .unwrap();
    bg.join().unwrap();

    // Page 2 MUST hold final sequence `2000` (never clobbered by copy-up of page 0!),
    // while pages 0, 1, 3 hold expected pwrite/base bytes!
    let mut seq_bytes = [0u8; 8];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 2 * PAGE_U64, &mut seq_bytes)
        .unwrap();
    assert_eq!(u64::from_le_bytes(seq_bytes), 2000);

    let mut page0 = [0u8; 32];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut page0)
        .unwrap();
    assert!(page0.iter().all(|&x| x == 0x99));

    let mut page1 = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, PAGE_U64, &mut page1)
        .unwrap();
    assert!(page1.iter().all(|&x| x == 0x22));

    let mut page3 = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 3 * PAGE_U64, &mut page3)
        .unwrap();
    assert!(page3.iter().all(|&x| x == 0x44));

    // Only the 3 non-writable pages (0, 1, 3) were copied up — page 2 was skipped!
    assert_eq!(efs.stats().data_extents_copied_up, 1);
    assert_eq!(efs.stats().data_bytes_copied_up, 3 * PAGE_U64);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.munmap(&env.thread, as_h, va, 4 * PAGE_U64).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/copyup_mm")
        .unwrap();
    efs.unmount(&env.thread).unwrap();
    assert_eq!(pool.live_frames(), baseline_frames);
    drop(efs);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}
