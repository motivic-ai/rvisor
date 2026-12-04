//! Audit regression tests for procfs/extentfs validation and cold-lookup vs unlink/rename.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use core::sync::atomic::{AtomicBool, Ordering};
use extentfs_proc_common::{PAGE_U64, TestEnv, new_standalone_host};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{
    ExtentFsConfig, ExtentImageSource, FdTable, FileContentHost, FsBudget, ImageBlobId,
    ImageDirEntry, ImageExtentDesc, ImageInodeInfo, MAX_PROC_FD, MemoryImageBuilder, OpenFlags,
    ProcFsConfig, ProcMemorySnapshot, ProcSystemStats, S_IFDIR, S_IFREG, StandaloneFileContentHost,
};
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskHandleSet;
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn audit_13_14_15_16_17_procfs_comm_fd_deleted_meminfo_and_extentfs_validation() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/tmp", 0o755)
        .unwrap();

    // Finding 13: extreme/saturating memory stats never overflow `/proc/meminfo`.
    struct SaturatingStats;
    impl ProcSystemStats for SaturatingStats {
        fn memory_snapshot(&self) -> ProcMemorySnapshot {
            ProcMemorySnapshot {
                total_bytes: u64::MAX,
                free_bytes: 0,
                available_bytes: u64::MAX,
                buffers_bytes: u64::MAX,
                cached_bytes: u64::MAX,
                slab_bytes: u64::MAX,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            }
        }
    }

    let _init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                system_stats: Some(Arc::new(SaturatingStats)),
                ..ProcFsConfig::default()
            },
        )
        .unwrap();
    let reg = procfs.process_registry().expect("default registry");

    let meminfo = env.read_to_string(b"/proc/meminfo").unwrap();
    assert!(meminfo.contains("AnonPages:"));

    // Finding 14: embedded `\n`, `\r`, `\0` in `/proc/<pid>/comm` are sanitized (truncated)
    // so `/proc/<pid>/stat` and `/proc/<pid>/status` cannot be injected!
    for (raw, expected) in [
        (&b"evil\nState:\tZ\n"[..], "evil"),
        (&b"cr_name\rInjected"[..], "cr_name"),
        (&b"nul_name\0Extra"[..], "nul_name"),
        (&b"\nonly_newline"[..], "rvisor"),
    ] {
        env.write_all(b"/proc/1/comm", raw).unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/1/comm").unwrap(),
            format!("{expected}\n")
        );
        let status = env.read_to_string(b"/proc/1/status").unwrap();
        assert!(status.starts_with(&format!("Name:\t{expected}\n")));
        assert_eq!(
            status.lines().filter(|l| l.starts_with("State:")).count(),
            1,
            "status must not contain injected State: lines: {status}"
        );
        let stat_line = env.read_to_string(b"/proc/1/stat").unwrap();
        assert_eq!(stat_line.lines().count(), 1);
        assert!(stat_line.contains(&format!("({expected})")));
    }

    // Finding 15: `set_custom_fd` rejects `fd >= (1 << 24)` so inode encoding cannot alias.
    assert_eq!(
        reg.set_custom_fd(1, 1 << 24, "pipe:[99]").unwrap_err(),
        Errno::EINVAL
    );
    assert!(reg.set_custom_fd(1, MAX_PROC_FD, "pipe:[77]").is_ok());
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{MAX_PROC_FD}").as_bytes()
            )
            .unwrap(),
        b"pipe:[77]"
    );

    // Finding 16: `readlink("/proc/<pid>/fd/<n>")` appends `" (deleted)"` for unlinked open files!
    let proc_fds = Arc::new(FdTable::new(32));
    reg.set_fd_table(1, Arc::clone(&proc_fds));
    let open_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &proc_fds,
            b"/tmp/del_target.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{open_fd}").as_bytes()
            )
            .unwrap(),
        b"/tmp/del_target.txt"
    );
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/tmp/del_target.txt")
        .unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{open_fd}").as_bytes()
            )
            .unwrap(),
        b"/tmp/del_target.txt (deleted)"
    );
    env.vfs.close(&env.thread, &proc_fds, open_fd).unwrap();

    // Finding 17: Defensive ExtentImageSource validation (unsorted extents sorted cleanly;
    // overlapping extents and out-of-range image inode IDs rejected with EIO!).
    struct CustomImage {
        root_id: u64,
        child_id: u64,
        extents: Vec<ImageExtentDesc>,
        blob: Vec<u8>,
    }
    impl ExtentImageSource for CustomImage {
        fn root_inode(&self) -> u64 {
            self.root_id
        }
        fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
            if parent_id == self.root_id && name == b"f" {
                Ok(Some(self.child_id))
            } else {
                Ok(None)
            }
        }
        fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
            if dir_id == self.root_id {
                Ok(vec![ImageDirEntry {
                    name: b"f".to_vec(),
                    inode_id: self.child_id,
                    d_type: 8,
                }])
            } else {
                Ok(Vec::new())
            }
        }
        fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
            if id == self.root_id {
                Ok(Some(ImageInodeInfo {
                    id,
                    mode: S_IFDIR | 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_ns: 0,
                    nlink: 2,
                    rdev: 0,
                }))
            } else if id == self.child_id {
                Ok(Some(ImageInodeInfo {
                    id,
                    mode: S_IFREG | 0o644,
                    uid: 0,
                    gid: 0,
                    size: 2 * PAGE_U64,
                    mtime_ns: 0,
                    nlink: 1,
                    rdev: 0,
                }))
            } else {
                Ok(None)
            }
        }
        fn read_symlink(&self, _id: u64) -> Result<Vec<u8>, Errno> {
            Err(Errno::EINVAL)
        }
        fn file_extents(&self, _id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
            Ok(self.extents.clone())
        }
        fn read_blob_range(
            &self,
            _blob_id: ImageBlobId,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<usize, Errno> {
            let off = offset as usize;
            if off >= self.blob.len() {
                return Ok(0);
            }
            let n = (self.blob.len() - off).min(dst.len());
            dst[..n].copy_from_slice(&self.blob[off..off + n]);
            Ok(n)
        }
    }

    // 17a. Unsorted non-overlapping extents work cleanly after defensive sort!
    let mut blob = vec![0x11u8; PAGE_SIZE];
    blob.extend(vec![0x22u8; PAGE_SIZE]);
    let unsorted_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 2,
        extents: vec![
            ImageExtentDesc {
                file_offset: PAGE_U64,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: PAGE_U64,
            },
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
        ],
        blob: blob.clone(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_unsorted", 0o755)
        .unwrap();
    let _efs_u = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_unsorted",
            unsorted_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    let fd_u = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/img_unsorted/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut u_buf = vec![0u8; 2 * PAGE_SIZE];
    assert_eq!(
        env.vfs
            .pread(&env.thread, &env.fds, fd_u, 0, &mut u_buf)
            .unwrap(),
        2 * PAGE_SIZE
    );
    assert!(u_buf[..PAGE_SIZE].iter().all(|&x| x == 0x11));
    assert!(u_buf[PAGE_SIZE..].iter().all(|&x| x == 0x22));
    env.vfs.close(&env.thread, &env.fds, fd_u).unwrap();

    // 17b. Overlapping extents rejected with EIO!
    let overlap_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 2,
        extents: vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: PAGE_U64 / 2,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
        ],
        blob: blob.clone(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_overlap", 0o755)
        .unwrap();
    let _efs_o = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_overlap",
            overlap_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_overlap/f")
            .unwrap_err(),
        Errno::EIO
    );

    // 17c. Out-of-range base inode IDs (`>= OVERLAY_INO_BASE = 1 << 48`) rejected with EIO!
    let bad_root_img = Arc::new(CustomImage {
        root_id: 1u64 << 48,
        child_id: 2,
        extents: Vec::new(),
        blob: Vec::new(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_badroot", 0o755)
        .unwrap();
    assert!(
        env.vfs
            .mount_extentfs(
                &env.thread,
                env.fs_ctx,
                b"/img_badroot",
                bad_root_img,
                new_standalone_host(),
                ExtentFsConfig::default(),
            )
            .is_err()
    );

    let bad_child_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 1u64 << 48,
        extents: Vec::new(),
        blob,
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_badchild", 0o755)
        .unwrap();
    let _efs_bc = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_badchild",
            bad_child_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_badchild/f")
            .unwrap_err(),
        Errno::EIO
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_residual_cold_lookup_vs_unlink_rename_no_resurrection_or_leak() {
    use rvisor_kernel_core::kind::FileContent;
    use rvisor_kernel_mm::FileBacking;

    struct HookedFileContentHost {
        inner: Arc<StandaloneFileContentHost>,
        arm_file_size_pause: AtomicBool,
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl FileContentHost for HookedFileContentHost {
        fn create_file_content(
            &self,
            thread: &RegisteredThread,
            size: u64,
            backing: Option<Arc<dyn FileBacking>>,
        ) -> Result<Handle<FileContent>, Errno> {
            self.inner.create_file_content(thread, size, backing)
        }
        fn read_file(
            &self,
            fc: Handle<FileContent>,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<usize, Errno> {
            self.inner.read_file(fc, offset, dst)
        }
        fn write_file(
            &self,
            fc: Handle<FileContent>,
            offset: u64,
            src: &[u8],
        ) -> Result<usize, Errno> {
            self.inner.write_file(fc, offset, src)
        }
        fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
            self.inner.truncate_file(fc, new_size)
        }
        fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
            if self.arm_file_size_pause.swap(false, Ordering::AcqRel) {
                self.entered.wait();
                self.release.wait();
            }
            self.inner.file_size(fc)
        }
        fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
            self.inner.is_page_dirty_writable(fc, file_page)
        }
        fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
            self.inner.has_dirty_pages(fc)
        }
        fn resident_page_runs(
            &self,
            fc: Handle<FileContent>,
        ) -> Result<Vec<(u64, u64, bool)>, Errno> {
            self.inner.resident_page_runs(fc)
        }
        fn destroy_file_content(
            &self,
            thread: &RegisteredThread,
            fc: Handle<FileContent>,
        ) -> Result<(), Errno> {
            self.inner.destroy_file_content(thread, fc)
        }
        fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
            self.inner.release_file_content(thread, fc)
        }
    }

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/resurrect", 0o755)
        .unwrap();

    // Part A: Deterministic cold-lookup pause right after `get_or_create_base_file`
    // (`in_flight_lookups == 1`) and before `parent_guard`, while `unlink` installs a
    // whiteout and drops `nlink == 0` on an evicted dirty base file.
    let pool = Arc::new(ExtentPool::new());
    let inner_host = StandaloneFileContentHost::new(Arc::clone(&pool));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let hooked_host = Arc::new(HookedFileContentHost {
        inner: Arc::clone(&inner_host),
        arm_file_size_pause: AtomicBool::new(false),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });

    let mut b = MemoryImageBuilder::new();
    let dirty_ino = b.add_file(1, b"dirty_race.bin", 0o644, &vec![0x42u8; 2 * PAGE_SIZE]);
    for i in 0..8 {
        b.add_file(1, format!("pad_{i}.bin").as_bytes(), 0o644, b"pad");
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/resurrect",
            b.build(),
            Arc::clone(&hooked_host) as Arc<dyn FileContentHost>,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(2),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Materialize `dirty_race.bin`, dirty its `FileContent` directly (simulating a
    // `MAP_SHARED` write + `munmap` where the dentry remains evictable), then evict dentries.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/resurrect/dirty_race.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("FileContent");
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    inner_host.write_file(fc, 0, &[0xEE; 64]).unwrap();
    assert!(pool.live_frames() > 0);

    for i in 0..8 {
        let _ = env
            .vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                format!("/resurrect/pad_{i}.bin").as_bytes(),
            )
            .unwrap();
    }
    let _ = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(efs.file_content_for_ino(dirty_ino).is_some());

    // Arm one-shot pause inside `file_size()` on the next cold lookup, then spawn racer.
    hooked_host
        .arm_file_size_pause
        .store(true, Ordering::Release);
    let v_racer = Arc::clone(&env.vfs);
    let q_racer = Arc::clone(&env.quiescence);
    let ctx_racer = env.fs_ctx;
    let racer = thread::spawn(move || {
        let thr = q_racer.register();
        let fds = FdTable::new(16);
        let res = v_racer.open(
            &thr,
            ctx_racer,
            &fds,
            b"/resurrect/dirty_race.bin",
            OpenFlags::RDONLY,
            0,
        );
        assert_eq!(held_lock_count(), 0);
        res
    });

    // Wait until racer is paused inside `lookup_with_thread` with `in_flight_lookups == 1`.
    entered.wait();

    // Unlink `dirty_race.bin` to completion while racer holds `in_flight_lookups == 1`.
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/resurrect/dirty_race.bin")
        .unwrap();
    // Teardown MUST have been deferred (`pending_unlink_reclaim = true`) while racer is live.
    assert!(
        pool.live_frames() > 0,
        "dirty FileContent must stay alive until racing lookup exits"
    );
    assert!(efs.file_content_for_ino(dirty_ino).is_some());

    // Release racer: `is_hidden_in_backing` under `parent_guard` rejects resurrection with
    // `ENOENT`, and `on_lookup_complete` immediately reclaims the deferred dirty `FileContent`!
    release.wait();
    let racer_res = racer.join().unwrap();
    assert_eq!(
        racer_res.unwrap_err(),
        Errno::ENOENT,
        "racing cold lookup must observe ENOENT and never resurrect a whiteout'd entry"
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/resurrect/dirty_race.bin")
            .unwrap_err(),
        Errno::ENOENT,
        "whiteout'd base file must stay ENOENT after racing cold lookup exits"
    );
    assert_eq!(
        pool.live_frames(),
        0,
        "deferred dirty nlink==0 FileContent must be reclaimed once racing lookup completes"
    );
    assert!(efs.file_content_for_ino(dirty_ino).is_none());
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);

    // Part B: Multi-threaded concurrent stress racing cold `open` against `unlink` & `rename`
    // across 32 evicted base files (half unlinked, half renamed) under live eviction.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/resurrect_stress", 0o755)
        .unwrap();
    let stress_pool = Arc::new(ExtentPool::new());
    let stress_host = StandaloneFileContentHost::new(Arc::clone(&stress_pool));
    let mut b2 = MemoryImageBuilder::new();
    for i in 0..32usize {
        let payload = format!("base-payload-{i:02}");
        b2.add_file(
            1,
            format!("item_{i:02}.bin").as_bytes(),
            0o644,
            payload.as_bytes(),
        );
    }
    let efs2 = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/resurrect_stress",
            b2.build(),
            stress_host,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(4),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Evict any cached entries so all 32 targets start cold.
    let _ = efs2.filesystem().evict_to_budget(&mut env.thread);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let v = Arc::clone(&env.vfs);
        let q = Arc::clone(&env.quiescence);
        let ctx = env.fs_ctx;
        let st = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let thr = q.register();
            let fds = FdTable::new(64);
            let mut buf = [0u8; 32];
            let mut round = 0usize;
            while !st.load(Ordering::Acquire) {
                let idx = round % 32;
                round += 1;
                let path = format!("/resurrect_stress/item_{idx:02}.bin");
                match v.open(&thr, ctx, &fds, path.as_bytes(), OpenFlags::RDONLY, 0) {
                    Ok(fd) => {
                        let expected = format!("base-payload-{idx:02}");
                        let n = v.read(&thr, &fds, fd, &mut buf).unwrap();
                        assert_eq!(&buf[..n], expected.as_bytes());
                        v.close(&thr, &fds, fd).unwrap();
                    }
                    Err(Errno::ENOENT) => {}
                    Err(other) => panic!("unexpected error racing cold open: {other:?}"),
                }
            }
            assert_eq!(held_lock_count(), 0);
        }));
    }

    let fs_ev = efs2.filesystem();
    let q_ev = Arc::clone(&env.quiescence);
    let stop_ev = Arc::clone(&stop);
    let evictor = thread::spawn(move || {
        let thr = q_ev.register();
        while !stop_ev.load(Ordering::Acquire) {
            let _ = fs_ev.evict_unpinned(&thr, 16);
            thread::yield_now();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Unlink even indices and rename odd indices concurrently with cold readers & evictor.
    for i in 0..32usize {
        let src = format!("/resurrect_stress/item_{i:02}.bin");
        if i % 2 == 0 {
            env.vfs
                .unlink(&env.thread, env.fs_ctx, src.as_bytes())
                .unwrap();
        } else {
            let dst = format!("/resurrect_stress/moved_{i:02}.bin");
            env.vfs
                .rename(&env.thread, env.fs_ctx, src.as_bytes(), dst.as_bytes(), 0)
                .unwrap();
        }
    }

    stop.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }
    evictor.join().unwrap();

    // Every single original `item_*` path MUST strictly be ENOENT (zero whiteout resurrection!),
    // and every odd `moved_*` path MUST retain its exact content.
    for i in 0..32usize {
        let src = format!("/resurrect_stress/item_{i:02}.bin");
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, src.as_bytes())
                .unwrap_err(),
            Errno::ENOENT,
            "whiteout'd base path {src} was resurrected!"
        );
        if i % 2 == 1 {
            let dst = format!("/resurrect_stress/moved_{i:02}.bin");
            assert_eq!(
                env.read_to_string(dst.as_bytes()).unwrap(),
                format!("base-payload-{i:02}")
            );
            env.vfs
                .unlink(&env.thread, env.fs_ctx, dst.as_bytes())
                .unwrap();
        }
    }
    assert_eq!(stress_pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}
