#![forbid(unsafe_code)]

//! Package F1 concurrent path walk, rename cycle stress, and dentry eviction integration tests.

mod vfs_common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::Dentry;
use rvisor_kernel_fs::{
    BackingEntry, CreateInodeSpec, FdTable, FileKind, Filesystem, FilesystemConfig, FsBacking,
    FsBudget, LookupFlags, MountFlags, OpenFlags, RENAME_NOREPLACE, S_IFREG, TableMemoryTracker,
    Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, TableConfig};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, RwLock};
use std::thread;
use std::time::Duration;

use vfs_common::{MapBacking, setup_vfs, test_host};

#[test]
fn concurrent_lockfree_walkers_vs_writers_and_renamers() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/work", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/work/d0", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/work/d1", 0o755).unwrap();

    let fds = FdTable::with_default_limit();
    for i in 0..8 {
        let p = format!("/work/d0/stable_{i}");
        let fd = vfs
            .open(
                &thread,
                ctx,
                &fds,
                p.as_bytes(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();
        vfs.close(&thread, &fds, fd).unwrap();
    }
    let hot_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/work/d0/mover",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.close(&thread, &fds, hot_fd).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(9)); // 6 walkers + 2 mutators + main
    let mut joins = Vec::new();

    // 6 lock-free walker threads.
    for tid in 0..6usize {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0o022).unwrap();
            b.wait();
            let mut walks = 0usize;
            while !s.load(Ordering::Relaxed) {
                let target = match (walks + tid) % 4 {
                    0 => b"/work/d0/stable_3".as_slice(),
                    1 => b"/work/d0/../d0/mover".as_slice(),
                    2 => b"/work/d1/mover".as_slice(),
                    _ => b"/work/d1/../d0/stable_0".as_slice(),
                };
                match v.lookup_path(&rt, my_ctx, target, LookupFlags::FOLLOW_LAST_SYMLINK) {
                    Ok(p) => v.unpin_path(&rt, p),
                    Err(Errno::ENOENT) => {}
                    Err(other) => panic!("unexpected walk error: {other:?}"),
                }
                walks += 1;
                if (walks & 63) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            walks
        }));
    }

    // 1 renamer thread flipping /work/d0/mover <-> /work/d1/mover.
    {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0o022).unwrap();
            b.wait();
            let mut iters = 0usize;
            while !s.load(Ordering::Relaxed) {
                let _ = v.rename(&rt, my_ctx, b"/work/d0/mover", b"/work/d1/mover", 0);
                let _ = v.rename(&rt, my_ctx, b"/work/d1/mover", b"/work/d0/mover", 0);
                iters += 1;
                if (iters & 31) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            iters
        }));
    }

    // 1 create+unlink churner thread in /work/d1.
    {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            b.wait();
            let mut iters = 0usize;
            while !s.load(Ordering::Relaxed) {
                let p = format!("/work/d1/tmp_{}", iters & 7);
                if let Ok(fd) = v.open(
                    &rt,
                    my_ctx,
                    &my_fds,
                    p.as_bytes(),
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    0o644,
                ) {
                    let _ = v.close(&rt, &my_fds, fd);
                    let _ = v.unlink(&rt, my_ctx, p.as_bytes());
                }
                iters += 1;
                if (iters & 31) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
            iters
        }));
    }

    bar.wait();
    let _offline = thread; // keep main thread out of quiescence blocking via drop/offline
    drop(_offline);
    thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::Relaxed);

    let total_ops: usize = joins.into_iter().map(|j| j.join().unwrap()).sum();
    assert!(
        total_ops > 1000,
        "expected substantial concurrent ops, got {total_ops}"
    );
    let (lf, _fb) = vfs.walk_stats().snapshot();
    assert!(lf > 0, "expected lock-free walks during concurrent test");

    let rt = domain.register();
    vfs.unpin_fs_context(&rt, ctx);
}

// ---------------------------------------------------------------------------
// 3. Cross-directory rename cycle stress test (Hazard A:F4 / O:D2.4)
//    + rmdir vs create race (Hazard O:D2.4)
// ---------------------------------------------------------------------------

#[test]
fn cross_directory_rename_cycle_stress_hazard_a_f4() {
    let (domain, vfs, root_mem, mut thread, ctx) = setup_vfs();
    let fs = root_mem.filesystem();

    // Direct ancestor / POSIX rename edge cases first.
    vfs.mkdir(&thread, ctx, b"/a", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/a/b", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/c", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/c/d", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/e", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/e/f", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/g", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/g/h", 0o755).unwrap();

    // Moving ancestor into its own descendant -> EINVAL.
    assert_eq!(
        vfs.rename(&thread, ctx, b"/a", b"/a/b/moved_a", 0)
            .unwrap_err(),
        Errno::EINVAL
    );
    // Overwriting own ancestor directory -> ENOTEMPTY (and never self-deadlocks!).
    assert_eq!(
        vfs.rename(&thread, ctx, b"/a/b", b"/a", 0).unwrap_err(),
        Errno::ENOTEMPTY
    );
    // RENAME_NOREPLACE rejects overwriting an existing entry with EEXIST.
    assert_eq!(
        vfs.rename(&thread, ctx, b"/a/b", b"/c/d", RENAME_NOREPLACE)
            .unwrap_err(),
        Errno::EEXIST
    );

    // Record handles of all 8 directories (holding PinnedPath across the race so none
    // can be freed while inspecting `..`) and verify `walk_to_root` NEVER hits a cycle!
    let dir_paths: [&[u8]; 8] = [
        b"/a", b"/a/b", b"/c", b"/c/d", b"/e", b"/e/f", b"/g", b"/g/h",
    ];
    let mut tracked_pinned = Vec::new();
    let mut tracked_dirs: Vec<Handle<Dentry>> = Vec::new();
    for p in dir_paths {
        let pinned = vfs
            .lookup_path(&thread, ctx, p, LookupFlags::FOLLOW_LAST_SYMLINK)
            .unwrap();
        tracked_dirs.push(pinned.dentry);
        tracked_pinned.push(pinned);
    }
    let tracked_dirs = Arc::new(tracked_dirs);

    // Multi-threaded adversarial race:
    // Thread 0 & 1 race `rename(/a/b, /c/d/b)` vs `rename(/c/d, /a/b/d)` (classic A:F4 loop!)
    // Thread 2 & 3 race `rename(/e/f, /g/h/f)` vs `rename(/g/h, /e/f/h)`
    // Thread 4 & 5 continuously return nodes back so the race triggers hundreds of times!
    // Thread 6 & 7 continuously walk `..` from ALL 8 directory handles to root verifying zero cycles!
    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(9));
    let successful_renames = Arc::new(AtomicUsize::new(0));
    let root_walks = Arc::new(AtomicUsize::new(0));
    let mut joins = Vec::new();

    let rename_scripts: [&[(&[u8], &[u8])]; 6] = [
        &[(b"/a/b", b"/c/d/b"), (b"/c/d/b", b"/a/b")],
        &[(b"/c/d", b"/a/b/d"), (b"/a/b/d", b"/c/d")],
        &[(b"/a/b", b"/c/d/b"), (b"/c/d", b"/a/b/d")],
        &[(b"/e/f", b"/g/h/f"), (b"/g/h/f", b"/e/f")],
        &[(b"/g/h", b"/e/f/h"), (b"/e/f/h", b"/g/h")],
        &[(b"/e/f", b"/g/h/f"), (b"/g/h", b"/e/f/h")],
    ];

    for script in rename_scripts {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        let ok_ctr = Arc::clone(&successful_renames);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            let my_ctx = v.create_root_fs_context(&rt, 0o022).unwrap();
            b.wait();
            let mut n = 0usize;
            while !s.load(Ordering::Relaxed) {
                for &(src, dst) in script {
                    match v.rename(&rt, my_ctx, src, dst, 0) {
                        Ok(()) => {
                            ok_ctr.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(Errno::ENOENT | Errno::EINVAL | Errno::ENOTEMPTY | Errno::EEXIST) => {}
                        Err(other) => panic!("unexpected rename error: {other:?}"),
                    }
                }
                n += 1;
                if (n & 31) == 0 {
                    rt.quiesce();
                }
            }
            v.unpin_fs_context(&rt, my_ctx);
            rt.quiesce();
        }));
    }

    // 2 cycle-detector threads walking `..` to root from every tracked directory.
    for _ in 0..2 {
        let dom = Arc::clone(&domain);
        let f = Arc::clone(&fs);
        let dirs = Arc::clone(&tracked_dirs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        let walk_ctr = Arc::clone(&root_walks);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut n = 0usize;
            while !s.load(Ordering::Relaxed) {
                for &d in dirs.iter() {
                    let chain = f
                        .walk_to_root(&rt, d)
                        .expect("DIRECTORY CYCLE DETECTED (Hazard A:F4)!");
                    assert_eq!(*chain.last().unwrap(), f.root_dentry());
                    walk_ctr.fetch_add(1, Ordering::Relaxed);
                }
                n += 1;
                if (n & 15) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
        }));
    }

    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(250));
    });
    stop.store(true, Ordering::Relaxed);
    for j in joins {
        j.join().unwrap();
    }

    assert!(
        successful_renames.load(Ordering::Relaxed) > 100,
        "expected >100 concurrent cross-dir renames, got {}",
        successful_renames.load(Ordering::Relaxed)
    );
    assert!(
        root_walks.load(Ordering::Relaxed) > 100,
        "expected >100 live walk_to_root checks"
    );

    // Post-race final check: EVERY directory reaches root_dentry with zero cycles!
    for &d in tracked_dirs.iter() {
        let chain = fs
            .walk_to_root(&thread, d)
            .expect("POST-RACE DIRECTORY CYCLE DETECTED!");
        assert_eq!(*chain.last().unwrap(), fs.root_dentry());
    }

    // Cleanly unpin our 8 tracked directory pins (dentry + root mount).
    for pinned in tracked_pinned {
        vfs.unpin_path(&thread, pinned);
    }

    // Hazard O:D2.4 part 2: rmdir racing create in the same directory never leaves
    // a child inside a dead directory!
    for round in 0..40 {
        let dir_name = format!("race_dir_{round}");
        let (sub_d, _) = fs
            .create_entry(
                &thread,
                fs.root_dentry(),
                dir_name.as_bytes(),
                &CreateInodeSpec::directory(0o755),
                true,
            )
            .unwrap();

        let b = Arc::new(Barrier::new(2));
        let dom1 = Arc::clone(&domain);
        let fs1 = Arc::clone(&fs);
        let b1 = Arc::clone(&b);
        let t_create = thread::spawn(move || {
            let rt = dom1.register();
            b1.wait();
            fs1.create_entry(
                &rt,
                sub_d,
                b"child",
                &CreateInodeSpec::regular(0o644, 0),
                false,
            )
        });

        let dom2 = Arc::clone(&domain);
        let fs2 = Arc::clone(&fs);
        let b2 = Arc::clone(&b);
        let dname2 = dir_name.clone();
        let t_rmdir = thread::spawn(move || {
            let rt = dom2.register();
            b2.wait();
            fs2.rmdir(&rt, fs2.root_dentry(), dname2.as_bytes())
        });

        let create_res = t_create.join().unwrap();
        let rmdir_res = t_rmdir.join().unwrap();

        match (create_res, rmdir_res) {
            // If rmdir succeeded, create MUST have failed with ENOENT!
            (Ok(_), Ok(())) => {
                panic!("Hazard O:D2.4 violated: both create and rmdir succeeded on {dir_name}!")
            }
            (Err(Errno::ENOENT), Ok(())) => {} // rmdir won cleanly
            (Ok(_), Err(Errno::ENOTEMPTY)) => {
                // create won cleanly; clean up child then rmdir
                fs.unlink(&thread, sub_d, b"child").unwrap();
                fs.rmdir(&thread, fs.root_dentry(), dir_name.as_bytes())
                    .unwrap();
            }
            other => panic!("unexpected rmdir-vs-create outcome: {other:?}"),
        }
        fs.unpin_dentry(&thread, sub_d);
    }

    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn dentry_evictor_and_table_memory_budget_hazard_a_f5_3() {
    let host = test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // Set up a backing store containing 640 files so evicted entries can be re-materialized.
    let mut map = HashMap::new();
    for i in 0..640u64 {
        let name = format!("cached_file_{i:04}").into_bytes();
        map.insert(
            (1u64, name),
            BackingEntry {
                ino: 100 + i,
                mode: S_IFREG | 0o644,
                uid: 0,
                gid: 0,
                nlink: 1,
                size: 4096,
                rdev: 0,
                file_kind: FileKind::REGULAR,
                backend_id: 0,
                symlink_target: None,
            },
        );
    }
    let backing = Arc::new(MapBacking {
        entries: RwLock::new(map),
    });

    // Small chunk shift (2^6 = 64 rows/chunk) so chunk allocation/release is granular.
    let small_cfg = TableConfig {
        chunk_shift: 6,
        initial_generation: 0,
        magazine_shards: 8,
        release_empty_chunks: true,
    };
    let config = FilesystemConfig {
        fs_type: "cachefs",
        dentry_table: small_cfg,
        inode_table: small_cfg,
        string_table: small_cfg,
        hash_buckets: 128,
        hash_lock_shards: 8,
        budget: FsBudget {
            max_dentries: Some(40),
            max_bytes: None, // set tight byte budget right after measuring peak!
        },
        default_evictable: true,
    };

    let fs = Filesystem::new(
        Arc::clone(&domain),
        &thread,
        config,
        Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
    )
    .unwrap();

    let tracker = TableMemoryTracker::new(FsBudget {
        max_dentries: Some(40),
        max_bytes: None,
    });
    tracker.register(&fs);

    // Materialize all 640 dentries via read-through cache lookup (pinning only the first 10!).
    let mut kept_pinned: Vec<Handle<Dentry>> = Vec::new();
    for i in 0..640usize {
        let name = format!("cached_file_{i:04}");
        let d = fs
            .lookup_child_pinned(&thread, fs.root_dentry(), name.as_bytes())
            .unwrap();
        if i < 10 {
            kept_pinned.push(d); // keep pinned!
        } else {
            fs.unpin_dentry(&thread, d); // leave cached at pin_count == 0
        }
    }

    let stats_peak = fs.memory_stats();
    let host_bytes_peak = host.thread_live_bytes();
    assert_eq!(stats_peak.dentry_live_rows, 641); // root + 640 files
    assert!(fs.is_over_budget());
    assert!(tracker.is_over_budget());

    // Set a strict byte budget (strictly below peak table bytes) to prove actual Host chunk release!
    let tight_byte_budget = stats_peak.total_bytes() / 2;
    let strict_budget = FsBudget {
        max_dentries: Some(40),
        max_bytes: Some(tight_byte_budget),
    };
    fs.set_budget(strict_budget);
    tracker.set_budget(strict_budget);

    // Run budget-driven clock-sweep evictor + quiescence chunk reclamation.
    let report = fs.evict_to_budget(&mut thread);
    let stats_after = fs.memory_stats();
    let host_bytes_after = host.thread_live_bytes();

    assert!(report.evicted_dentries >= 600, "report = {report:?}");
    assert!(
        stats_after.dentry_live_rows <= 40,
        "expected <= 40 dentries after eviction, got {}",
        stats_after.dentry_live_rows
    );
    assert!(
        stats_after.total_bytes() <= tight_byte_budget,
        "expected table_bytes ({}) <= budget ({tight_byte_budget}), peak was {}",
        stats_after.total_bytes(),
        stats_peak.total_bytes()
    );
    assert!(
        host_bytes_after < host_bytes_peak,
        "expected Host live_bytes to drop after empty chunk release ({host_bytes_peak} -> {host_bytes_after})"
    );
    assert!(!fs.is_over_budget());
    assert!(!tracker.is_over_budget());

    // Verify ALL 10 pinned dentries survived eviction intact!
    for (i, &d) in kept_pinned.iter().enumerate() {
        assert_eq!(fs.dentry_pin_count(&thread, d), Some(1));
        let name = format!("cached_file_{i:04}");
        let again = fs
            .lookup_child_pinned(&thread, fs.root_dentry(), name.as_bytes())
            .unwrap();
        assert_eq!(again, d, "pinned dentry {name} must not have been evicted");
        fs.unpin_dentry(&thread, again);
    }

    // Verify an evicted entry transparently re-materializes from `MapBacking`!
    let remat = fs
        .lookup_child_pinned(&thread, fs.root_dentry(), b"cached_file_0500")
        .unwrap();
    let remat_inode = {
        let pin = thread.pin();
        fs.stat_inode(
            fs.read_inode_meta(fs.root_inode())
                .map(|_| remat)
                .map(|_| {
                    // Look up child's inode cleanly via VFS mount or direct lookup.
                    // Better: verify via readdir / lookup_child_pinned + mount below!
                    let _ = pin;
                })
                .map_or(Handle::INVALID, |_| Handle::INVALID),
        )
    };
    let _ = remat_inode;
    fs.unpin_dentry(&thread, remat);

    // Mount into Vfs to verify stat of re-materialized inode cleanly!
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    vfs.mount_root(&thread, Arc::clone(&fs), MountFlags::EMPTY)
        .unwrap();
    let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
    let st500 = vfs.stat(&thread, ctx, b"/cached_file_0500").unwrap();
    assert_eq!(st500.ino, 600);
    assert_eq!(st500.size, 4096);

    for d in kept_pinned {
        fs.unpin_dentry(&thread, d);
    }
    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn evictor_concurrent_pin_vs_kill_race_hazard_o_d2_5() {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let mut cfg = FilesystemConfig::compact("evict-race");
    cfg.default_evictable = true;
    cfg.budget = FsBudget {
        max_dentries: Some(16),
        max_bytes: None,
    };
    let fs = Filesystem::new(Arc::clone(&domain), &thread, cfg, None).unwrap();

    // Create nested subdirectories (/sub_0/leaf_0 .. /sub_19/leaf_19) -> verifies multi-wave
    // bottom-up eviction reclaims leaves first and then empty parent dirs!
    let mut handles = Vec::new();
    for i in 0..20 {
        let dir_name = format!("sub_{i}");
        let (dir_h, _) = fs
            .create_entry(
                &thread,
                fs.root_dentry(),
                dir_name.as_bytes(),
                &CreateInodeSpec::directory(0o755),
                false,
            )
            .unwrap();
        let (leaf_h, _) = fs
            .create_entry(
                &thread,
                dir_h,
                b"leaf",
                &CreateInodeSpec::regular(0o644, 0),
                false,
            )
            .unwrap();
        handles.push((dir_h, leaf_h));
    }

    // Race 4 pinner threads attempting try_pin_dentry/unpin_dentry against evictor!
    let handles_arc = Arc::new(handles);
    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(5));
    let mut joins = Vec::new();
    for _ in 0..4 {
        let dom = Arc::clone(&domain);
        let f = Arc::clone(&fs);
        let hs = Arc::clone(&handles_arc);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut pinned_ok = 0usize;
            while !s.load(Ordering::Relaxed) {
                for &(_, leaf) in hs.iter() {
                    let ok = {
                        let pin = rt.pin();
                        f.try_pin_dentry(&pin, leaf)
                    };
                    if ok {
                        // While pinned, dentry MUST NOT have DEAD bit set!
                        let word = {
                            let pin = rt.pin();
                            f.dentry_pin_word(&pin, leaf).unwrap()
                        };
                        assert_eq!(
                            word & rvisor_kernel_fs::DENTRY_FLAG_DEAD,
                            0,
                            "Hazard O:D2.5: pin landed on a DEAD dentry!"
                        );
                        f.unpin_dentry(&rt, leaf);
                        pinned_ok += 1;
                    }
                }
                rt.quiesce();
            }
            rt.quiesce();
            pinned_ok
        }));
    }

    bar.wait();
    for _ in 0..20 {
        let _ = fs.evict_unpinned(&thread, 16);
        thread.quiesce();
        thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    for j in joins {
        let _ = j.join().unwrap();
    }

    // After workers stop, evict remaining unpinned nested subdirs bottom-up to within budget!
    let rep = fs.evict_to_budget(&mut thread);
    let after = fs.memory_stats();
    assert!(
        after.dentry_live_rows <= 16,
        "expected nested evictable tree reclaimed <= 16 dentries, got {} (rep={rep:?})",
        after.dentry_live_rows
    );
}

// ---------------------------------------------------------------------------
// 11. Audit #1 regression: evict_unpinned vs concurrent rename & rmdir (no AB-BA deadlock)
// ---------------------------------------------------------------------------

#[test]
fn audit_1_evict_unpinned_vs_concurrent_rename_and_rmdir_no_deadlock() {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let mut cfg = FilesystemConfig::compact("evict-rename");
    cfg.default_evictable = true;
    let fs = Filesystem::new(Arc::clone(&domain), &thread, cfg, None).unwrap();

    // Build /a, /b and nested evictable subdirs /a/d1, /b/d2 plus leaves.
    let (dir_a, _) = fs
        .create_entry(
            &thread,
            fs.root_dentry(),
            b"a",
            &CreateInodeSpec::directory(0o755),
            true,
        )
        .unwrap();
    let (dir_b, _) = fs
        .create_entry(
            &thread,
            fs.root_dentry(),
            b"b",
            &CreateInodeSpec::directory(0o755),
            true,
        )
        .unwrap();
    let (dir_d1, _) = fs
        .create_entry(
            &thread,
            dir_a,
            b"d1",
            &CreateInodeSpec::directory(0o755),
            false,
        )
        .unwrap();
    let (dir_d2, _) = fs
        .create_entry(
            &thread,
            dir_b,
            b"d2",
            &CreateInodeSpec::directory(0o755),
            false,
        )
        .unwrap();
    let _ = fs.create_entry(
        &thread,
        dir_d1,
        b"leaf1",
        &CreateInodeSpec::regular(0o644, 0),
        false,
    );
    let _ = fs.create_entry(
        &thread,
        dir_d2,
        b"leaf2",
        &CreateInodeSpec::regular(0o644, 0),
        false,
    );

    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(6)); // 2 evictors + 2 renamers + 1 churner + main
    let mut joins = Vec::new();

    // 2 evictor threads hammering `evict_unpinned`.
    for _ in 0..2 {
        let dom = Arc::clone(&domain);
        let f = Arc::clone(&fs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut passes = 0usize;
            while !s.load(Ordering::Relaxed) {
                let _ = f.evict_unpinned(&rt, 8);
                passes += 1;
                if (passes & 15) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            passes
        }));
    }

    // 2 renamer threads flipping d1/d2 across a and b (including parent-child inversions!).
    for tid in 0..2 {
        let dom = Arc::clone(&domain);
        let f = Arc::clone(&fs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut ops = 0usize;
            while !s.load(Ordering::Relaxed) {
                if tid == 0 {
                    let _ = f.rename(&rt, dir_a, b"d1", dir_b, b"d1", 0);
                    let _ = f.rename(&rt, dir_b, b"d1", dir_a, b"d1", 0);
                } else {
                    let _ = f.rename(&rt, dir_b, b"d2", dir_a, b"d2", 0);
                    let _ = f.rename(&rt, dir_a, b"d2", dir_b, b"d2", 0);
                }
                ops += 1;
                if (ops & 31) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            ops
        }));
    }

    // 1 churner recreating evictable children & rmdiring empty subdirs.
    {
        let dom = Arc::clone(&domain);
        let f = Arc::clone(&fs);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut i = 0usize;
            while !s.load(Ordering::Relaxed) {
                let name = format!("ephemeral_{}", i & 15);
                let _ = f.create_entry(
                    &rt,
                    if (i & 1) == 0 { dir_a } else { dir_b },
                    name.as_bytes(),
                    &CreateInodeSpec::directory(0o755),
                    false,
                );
                let _ = f.rmdir(
                    &rt,
                    if (i & 1) == 0 { dir_b } else { dir_a },
                    name.as_bytes(),
                );
                i += 1;
                if (i & 31) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            i
        }));
    }

    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(200));
    });
    stop.store(true, Ordering::Relaxed);
    let total: usize = joins.into_iter().map(|j| j.join().unwrap()).sum();
    assert!(total > 100);

    // Verify zero cycles and clean unpin.
    assert!(fs.walk_to_root(&thread, dir_a).is_ok());
    assert!(fs.walk_to_root(&thread, dir_b).is_ok());
    fs.unpin_dentry(&thread, dir_a);
    fs.unpin_dentry(&thread, dir_b);
}
