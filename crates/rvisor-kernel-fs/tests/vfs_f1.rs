#![forbid(unsafe_code)]

//! Comprehensive tests for Package F1 (`rvisor-kernel-fs`):
//! - Lock-free path walk (`.`, `..`, repeated slashes, symlinks, `ELOOP`, chroot, scoped, leaf-only pin)
//! - Concurrent lock-free walkers vs concurrent writers & renamers
//! - Cross-directory rename cycle stress test (Hazard A:F4 / O:D2.4) & `rmdir` vs `create` race
//! - Multiple independent mounted filesystems with overlapping local indices (Hazard A:F7.1)
//! - Dentry evictor & table memory budget reclamation back to `Host` (Hazards A:F5.3, O:D2.5)
//! - `FdTable`, `FileDescription`, `FsContext`, concurrent `get_and_pin` + `close`,
//!   per-`FileKind` `FileOps`, and `SCM_RIGHTS` external-vs-inflight GC pins (Issue #13, O:D11.4)
//! - `Inode` <-> `Handle<FileContent>` contract (`rvisor-kernel-mm` M2 Step 0)
//! - Attribute-file framework (`show`, `store`, `TransactionAttr`, `EventCounterAttr` / `notify`)

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_fs::{
    AttrContext, AttrNotifier, AttrReadMode, AttrTree, BackingEntry, CreateInodeSpec,
    EventCounterAttr, ExternalPin, FD_CLOEXEC, FdTable, FileDescDropAction, FileDescSpec, FileKind,
    FileOpContext, FileOps, Filesystem, FilesystemConfig, FsBacking, FsBudget, GcCandidateHook,
    GcKill, LookupFlags, MemFs, MountFlags, NAME_MAX, O_CLOEXEC, OpenFlags, PollEvents, PollPin,
    RENAME_NOREPLACE, ReadOnlyAttr, ReadWriteAttr, ReadinessListener, S_IFDIR, S_IFLNK, S_IFMT,
    S_IFREG, SeekFrom, TableMemoryTracker, TransactionAttr, Vfs,
};
use rvisor_kernel_table::{GlobalLock, Handle, QuiescenceDomain, TableConfig};

// ---------------------------------------------------------------------------
// 100% safe `#![forbid(unsafe_code)]` Rule-H1 TestHost with poison-byte fill
// ---------------------------------------------------------------------------

thread_local! {
    /// Net bytes allocated minus released by the current thread. The Host is process-global and
    /// `cargo test` runs the tests of this binary concurrently, so a test that asserts chunk
    /// release reads this per-thread counter instead of the shared `live_bytes` total.
    static THREAD_LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTestHost {
    next_id: AtomicU64,
    live_bytes: AtomicUsize,
    alloc_count: AtomicUsize,
    release_count: AtomicUsize,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            live_bytes: AtomicUsize::new(0),
            alloc_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    /// Net Host bytes allocated by the calling thread (see `THREAD_LIVE_BYTES`).
    fn thread_live_bytes(&self) -> isize {
        THREAD_LIVE_BYTES.with(Cell::get)
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        // Poison freshly allocated pages with 0xA5 so uninitialized column reads fail loudly.
        let backing = vec![AlignedPage([0xA5u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        self.alloc_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_add(actual_len, Ordering::AcqRel);
        THREAD_LIVE_BYTES.with(|c| c.set(c.get() + actual_len as isize));
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let removed = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        let len = removed.len() * 4096;
        self.release_count.fetch_add(1, Ordering::AcqRel);
        self.live_bytes.fetch_sub(len, Ordering::AcqRel);
        THREAD_LIVE_BYTES.with(|c| c.set(c.get() - len as isize));
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, byte) in buf.iter_mut().enumerate() {
            *byte = (idx as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn test_host() -> &'static SafeTestHost {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTestHost::new);
    let _ = init_host(h);
    h
}

/// Helper setting up a fresh `Vfs` mounted with a `MemFs` root and default root `FsContext`.
fn setup_vfs() -> (
    Arc<QuiescenceDomain>,
    Arc<Vfs>,
    MemFs,
    rvisor_kernel_table::RegisteredThread,
    Handle<rvisor_kernel_core::kind::FsContext>,
) {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    let root_mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    (domain, vfs, root_mem, thread, ctx)
}

// ---------------------------------------------------------------------------
// 1. Lock-free path walk, `.`, `..`, symlinks, `ELOOP`, long names, chroot
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 2. Concurrent lock-free walkers vs writers & renamers
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 4. Multiple independent mounted filesystems (Hazard A:F7.1 & O:D2.2)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 5. Dentry evictor & table memory budget (Hazards A:F5.3 & O:D2.5)
// ---------------------------------------------------------------------------

struct MapBacking {
    /// Map `(parent_ino, name)` -> `BackingEntry`.
    entries: RwLock<HashMap<(u64, Vec<u8>), BackingEntry>>,
}

impl FsBacking for MapBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn lookup(&self, parent_ino: u64, name: &[u8]) -> Result<Option<BackingEntry>, Errno> {
        Ok(self
            .entries
            .read()
            .unwrap()
            .get(&(parent_ino, name.to_vec()))
            .cloned())
    }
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

// ---------------------------------------------------------------------------
// 6. FD table, FileDescription, fork, O_CLOEXEC, concurrency & SCM_RIGHTS GC
// ---------------------------------------------------------------------------

struct MockUnixSocketOps {
    released: AtomicUsize,
    flushed: AtomicUsize,
    ioctls: AtomicUsize,
}

impl MockUnixSocketOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            released: AtomicUsize::new(0),
            flushed: AtomicUsize::new(0),
            ioctls: AtomicUsize::new(0),
        })
    }
}

impl FileOps for MockUnixSocketOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let msg = format!("sock:{}", ctx.backend_id);
        let bytes = msg.as_bytes();
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.ioctls.fetch_add(1, Ordering::AcqRel);
        Ok(ctx.backend_id + cmd + arg)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::OUT
    }

    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        self.flushed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn release(&self, _ctx: &FileOpContext<'_>) {
        self.released.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn fd_table_file_description_fork_cloexec_concurrency_and_scm_rights_gc() {
    let (domain, vfs, _root_mem, mut thread, ctx) = setup_vfs();

    // --- Basic FD allocation, dup/dup2/dup3, O_CLOEXEC, RLIMIT_NOFILE, sparse high FD ---
    let fds = FdTable::new(65_536);
    let fd0 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/f0.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(fd0, 0);
    let fd1 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/f1.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::CLOEXEC,
            0o644,
        )
        .unwrap();
    assert_eq!(fd1, 1);
    assert_eq!(fds.get_fd_flags(fd0).unwrap(), 0);
    assert_eq!(fds.get_fd_flags(fd1).unwrap(), FD_CLOEXEC);

    // dup2(fd1, fd1) is a no-op that PRESERVES FD_CLOEXEC!
    assert_eq!(vfs.dup2(&thread, &fds, fd1, fd1).unwrap(), fd1);
    assert_eq!(fds.get_fd_flags(fd1).unwrap(), FD_CLOEXEC);

    // dup3(fd1, fd1, 0) -> EINVAL; invalid flag -> EINVAL.
    assert_eq!(
        vfs.dup3(&thread, &fds, fd1, fd1, 0).unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        vfs.dup3(&thread, &fds, fd1, 2, 0xDEAD).unwrap_err(),
        Errno::EINVAL
    );

    // dup3 with O_CLOEXEC to a sparse high FD (50_000) via SparseRadixArray!
    let high_fd = vfs.dup3(&thread, &fds, fd0, 50_000, O_CLOEXEC).unwrap();
    assert_eq!(high_fd, 50_000);
    assert_eq!(fds.get_fd_flags(50_000).unwrap(), FD_CLOEXEC);
    // SparseRadixArray must allocate only touched chunks, NOT 50,000 slots!
    assert!(
        fds.allocated_bytes() < 64 * 1024,
        "sparse FD table allocated {} bytes (expected < 64 KiB)",
        fds.allocated_bytes()
    );

    // Write via fd0, seek/read via dup'd high_fd (shared FileDescription offset!).
    assert_eq!(vfs.write(&thread, &fds, fd0, b"shared-offset").unwrap(), 13);
    assert_eq!(
        vfs.lseek(&thread, &fds, high_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let mut rbuf = [0u8; 32];
    let n = vfs.read(&thread, &fds, high_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"shared-offset");

    // Fork clone_fd_table copies all open FDs including sparse high FD and CLOEXEC flags!
    let child_fds = vfs.clone_fd_table(&thread, &fds).unwrap();
    assert_eq!(child_fds.open_count(), fds.open_count());
    assert_eq!(child_fds.get_fd_flags(50_000).unwrap(), FD_CLOEXEC);

    // execve close_on_exec in child closes fd1 and 50_000, leaving fd0 intact!
    let closed_cnt = vfs.close_on_exec(&thread, &child_fds);
    assert_eq!(closed_cnt, 2);
    assert_eq!(child_fds.open_count(), 1);
    assert_eq!(
        vfs.read(&thread, &child_fds, 50_000, &mut rbuf)
            .unwrap_err(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.pread(&thread, &child_fds, fd0, 0, &mut rbuf).unwrap(),
        13
    );
    vfs.close_all_fds(&thread, &child_fds);

    // Open-but-unlinked file semantics: unlink while open -> still readable/writable -> close frees!
    vfs.unlink(&thread, ctx, b"/f0.txt").unwrap();
    assert_eq!(
        vfs.stat(&thread, ctx, b"/f0.txt").unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(vfs.pread(&thread, &fds, fd0, 0, &mut rbuf).unwrap(), 13);
    vfs.close(&thread, &fds, fd0).unwrap();
    vfs.close(&thread, &fds, 50_000).unwrap();
    vfs.close(&thread, &fds, fd1).unwrap();

    // RLIMIT_NOFILE ceiling enforcement (EMFILE).
    let tiny_fds = FdTable::new(3);
    for i in 0..3 {
        let p = format!("/lim_{i}");
        let fd = vfs
            .open(
                &thread,
                ctx,
                &tiny_fds,
                p.as_bytes(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .unwrap();
        assert_eq!(fd, i);
    }
    assert_eq!(
        vfs.open(
            &thread,
            ctx,
            &tiny_fds,
            b"/lim_3",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap_err(),
        Errno::EMFILE
    );
    // Closing fd 1 frees lowest available slot -> next alloc_fd returns 1!
    vfs.close(&thread, &tiny_fds, 1).unwrap();
    let reused = vfs
        .open(
            &thread,
            ctx,
            &tiny_fds,
            b"/lim_3",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(reused, 1);
    vfs.close_all_fds(&thread, &tiny_fds);

    // --- Issue #13 cross-swath seam: custom FileKind::UNIX_SOCKET FileOps + SCM_RIGHTS GC pins ---
    let sock_ops = MockUnixSocketOps::new();
    vfs.register_file_ops(
        FileKind::UNIX_SOCKET,
        Arc::clone(&sock_ops) as Arc<dyn FileOps>,
    );

    let sock_fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 42, 0)
        .unwrap();
    let n = vfs.read(&thread, &fds, sock_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"sock:42");
    assert_eq!(vfs.ioctl(&thread, &fds, sock_fd, 10, 5).unwrap(), 57);
    assert_eq!(sock_ops.ioctls.load(Ordering::Acquire), 1);

    // Verify SCM_RIGHTS external_pins vs inflight_count (Hazard O:D11.4: blocked recvmsg survives GC!).
    let pinned_sock = fds.get_and_pin(&thread, vfs.file_table(), sock_fd).unwrap();
    let sock_h = pinned_sock.handle();
    {
        let pin = thread.pin();
        // Currently: 1 FD table ref + 1 blocker/syscall pin (`pinned_sock`) = 2 external, 0 inflight.
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 2);
        assert_eq!(c.inflight_count, 0);
        assert!(c.is_externally_rooted());
        assert!(!c.is_gc_candidate());

        // Queue into SCM_RIGHTS receive buffer (`inflight` 0 -> 1).
        assert!(vfs.file_table().add_inflight(&pin, sock_h));
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 2);
        assert_eq!(c.inflight_count, 1);
        assert!(!c.is_gc_candidate());
    }

    // Close the FD table entry while `pinned_sock` simulates a task blocked in `recvmsg`!
    vfs.close(&thread, &fds, sock_fd).unwrap();
    assert_eq!(sock_ops.flushed.load(Ordering::Acquire), 1);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 0); // MUST stay alive!

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 1); // blocker pin keeps it externally rooted!
        assert_eq!(c.inflight_count, 1);
        assert!(c.is_externally_rooted());
        assert!(!c.is_gc_candidate());
        // GC MUST refuse to kill it while blocked recvmsg holds external pin (Hazard O:D11.4)!
        assert_eq!(vfs.file_table().try_gc_kill(&pin, sock_h), GcKill::Refused);
    }

    // Now blocker exits `recvmsg` without taking the FD -> external_pins drops 1 -> 0 while inflight == 1!
    let action = {
        let pin = thread.pin();
        vfs.file_table().unpin_external(&pin, sock_h)
    };
    assert_eq!(action, FileDescDropAction::BecameGcCandidate);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 0);

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c.external_pins, 0);
        assert_eq!(c.inflight_count, 1);
        assert!(!c.is_externally_rooted());
        assert!(c.is_gc_candidate());

        // Test atomic `transfer_inflight_to_external` -> rescues back to external root!
        assert!(vfs.file_table().transfer_inflight_to_external(&pin, sock_h));
        let c2 = vfs.file_table().pin_counts(&pin, sock_h).unwrap();
        assert_eq!(c2.external_pins, 1);
        assert_eq!(c2.inflight_count, 0);

        // Put back in flight and drop external pin so GC can sweep an unreachable cycle!
        assert!(vfs.file_table().add_inflight(&pin, sock_h));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, sock_h),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(
            vfs.file_table().try_gc_kill(&pin, sock_h),
            GcKill::ReleaseNow
        );
        // Once killed by GC, no speculative pin may land!
        assert!(!vfs.file_table().try_pin_external(&pin, sock_h));
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), sock_h);
    assert_eq!(sock_ops.released.load(Ordering::Acquire), 1);

    // --- Concurrent lock-free `get_and_pin` vs `close` & `dup2` stress ---
    let shared_fds = FdTable::with_default_limit();
    let stop = Arc::new(AtomicBool::new(false));
    let bar = Arc::new(Barrier::new(7));
    let mut joins = Vec::new();

    for tid in 0..4usize {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let sf = Arc::clone(&shared_fds);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut hits = 0usize;
            while !s.load(Ordering::Relaxed) {
                let fd = (tid % 2) as u32;
                if let Ok(pf) = sf.get_and_pin(&rt, v.file_table(), fd) {
                    let mut tmp = [0u8; 16];
                    let _ =
                        v.with_pinned_file_ops(&rt, pf.handle(), |ops, c| ops.read(c, &mut tmp));
                    v.unpin_file(&rt, pf);
                    hits += 1;
                }
                if (hits & 63) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            hits
        }));
    }

    for tid in 0..2usize {
        let dom = Arc::clone(&domain);
        let v = Arc::clone(&vfs);
        let sf = Arc::clone(&shared_fds);
        let s = Arc::clone(&stop);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let mut rt = dom.register();
            b.wait();
            let mut n = 0usize;
            while !s.load(Ordering::Relaxed) {
                if let Ok(f) =
                    v.create_anon_file(&rt, FileKind::UNIX_SOCKET, OpenFlags::RDWR, tid as u64, 0)
                {
                    if let Ok(Some(old)) = sf.install_at(tid as u32, f.handle(), false) {
                        let _ = v.file_table().unpin_and_release(
                            &rt,
                            v.mounts(),
                            v.ops_registry(),
                            old,
                        );
                    }
                    let _ = v.close(&rt, &sf, tid as u32);
                }
                n += 1;
                if (n & 31) == 0 {
                    rt.quiesce();
                }
            }
            rt.quiesce();
            n
        }));
    }

    bar.wait();
    thread.while_offline(|| {
        thread::sleep(Duration::from_millis(150));
    });
    stop.store(true, Ordering::Relaxed);
    for j in joins {
        let _ = j.join().unwrap();
    }
    vfs.close_all_fds(&thread, &shared_fds);
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 7. M2 Step 0 contract: Inode optional `Handle<FileContent>` for `rvisor-kernel-mm`
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 8. Attribute-file framework (`show`, `store`, `TransactionAttr`, `notify`)
// ---------------------------------------------------------------------------

struct RecordingListener {
    notified: AtomicU32,
    calls: AtomicUsize,
}

impl ReadinessListener for RecordingListener {
    fn on_ready(&self, events: PollEvents) {
        self.notified.fetch_or(events.bits(), Ordering::AcqRel);
        self.calls.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn attribute_file_framework_show_store_transaction_and_notify() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/proc", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/run", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/run/rvisor", 0o755).unwrap();

    // Mount synthetic `/proc` tree (models procfs / sysfs / cgroupfs / `/proc/net`).
    let proc_tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "procfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    // 1. ReadOnlyAttr with dynamic state (multi-chunk read + seek-to-0 refresh!).
    let uptime_ticks = Arc::new(AtomicU64::new(100));
    let uptime_ref = Arc::clone(&uptime_ticks);
    let uptime_attr = ReadOnlyAttr::with_mode(
        0o444,
        AttrReadMode::FreshOnOffsetZero,
        move |_ctx: &AttrContext, out: &mut Vec<u8>| {
            let t = uptime_ref.load(Ordering::Acquire);
            out.extend_from_slice(format!("uptime={t}\n").as_bytes());
            Ok(())
        },
    );
    proc_tree
        .add_file(&thread, b"/uptime", uptime_attr)
        .unwrap();

    // 2. ReadWriteAttr (`show` + `store` validation + mutation).
    let sysctl_val = Arc::new(AtomicU64::new(1));
    let sv_r = Arc::clone(&sysctl_val);
    let sv_w = Arc::clone(&sysctl_val);
    let ip_forward_attr = ReadWriteAttr::new(
        0o644,
        move |_ctx, out| {
            out.extend_from_slice(format!("{}\n", sv_r.load(Ordering::Acquire)).as_bytes());
            Ok(())
        },
        move |_ctx, data| {
            let s = core::str::from_utf8(data)
                .map_err(|_| Errno::EINVAL)?
                .trim();
            let v: u64 = s.parse().map_err(|_| Errno::EINVAL)?;
            if v > 1 {
                return Err(Errno::EINVAL);
            }
            sv_w.store(v, Ordering::Release);
            Ok(data.len())
        },
    );
    proc_tree
        .add_file(&thread, b"/sys/net/ipv4/ip_forward", ip_forward_attr)
        .unwrap();

    vfs.mount_at(
        &thread,
        ctx,
        b"/proc",
        proc_tree.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    // Mount `/run/rvisor` guestfs tree (TransactionAttr knob + EventCounterAttr notifier!).
    let guest_tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "guestfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    let snap_exec_count = Arc::new(AtomicUsize::new(0));
    let snap_ctr = Arc::clone(&snap_exec_count);
    let snapshot_knob = TransactionAttr::new(0o600, move |_ctx, data| {
        let req = core::str::from_utf8(data)
            .map_err(|_| Errno::EINVAL)?
            .trim();
        if req.is_empty() {
            return Err(Errno::EINVAL);
        }
        let id = snap_ctr.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(format!("ok:{req}:snap-{id}\n").into_bytes())
    });
    guest_tree
        .add_file(&thread, b"/snapshot", snapshot_knob)
        .unwrap();

    let events_attr = EventCounterAttr::new("cloned");
    guest_tree
        .add_file(&thread, b"/events", Arc::clone(&events_attr) as _)
        .unwrap();

    vfs.mount_at(
        &thread,
        ctx,
        b"/run/rvisor",
        guest_tree.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    let fds = FdTable::with_default_limit();

    // Test 1: Multi-chunk read of `/proc/uptime`, then mutate and seek to 0 for fresh snapshot!
    let up_fd = vfs
        .open(&thread, ctx, &fds, b"/proc/uptime", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut chunk = [0u8; 4];
    let mut assembled = Vec::new();
    loop {
        let n = vfs.read(&thread, &fds, up_fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        // Mutating mid-read must NOT tear the in-progress continuation snapshot!
        uptime_ticks.store(250, Ordering::Release);
        assembled.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(assembled, b"uptime=100\n");

    // Seek back to 0 -> regenerates fresh value `250`!
    assert_eq!(
        vfs.lseek(&thread, &fds, up_fd, SeekFrom::Start(0)).unwrap(),
        0
    );
    let mut full = [0u8; 32];
    let n = vfs.read(&thread, &fds, up_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"uptime=250\n");
    vfs.close(&thread, &fds, up_fd).unwrap();

    // Test 2: ReadWriteAttr `/proc/sys/net/ipv4/ip_forward` validation + store + show!
    let fwd_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/proc/sys/net/ipv4/ip_forward",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let n = vfs.read(&thread, &fds, fwd_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"1\n");
    assert_eq!(
        vfs.write(&thread, &fds, fwd_fd, b"invalid").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        vfs.write(&thread, &fds, fwd_fd, b"9\n").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(vfs.write(&thread, &fds, fwd_fd, b"0\n").unwrap(), 2);
    assert_eq!(
        vfs.lseek(&thread, &fds, fwd_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, fwd_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"0\n");
    vfs.close(&thread, &fds, fwd_fd).unwrap();

    // Test 3: TransactionAttr `/run/rvisor/snapshot` executes AT MOST ONCE per open FD!
    let tx_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    // Reading before write returns 0 bytes (nothing committed yet).
    assert_eq!(vfs.read(&thread, &fds, tx_fd, &mut full).unwrap(), 0);
    // Invalid write does NOT consume the transaction slot.
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"   ").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 0);

    // Valid write executes transaction ONCE!
    assert_eq!(vfs.write(&thread, &fds, tx_fd, b"ckpt-a\n").unwrap(), 7);
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);

    // Read response in small chunks.
    let mut tx_out = Vec::new();
    loop {
        let n = vfs.read(&thread, &fds, tx_fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        tx_out.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(tx_out, b"ok:ckpt-a:snap-1\n");

    // Seek back to 0 and re-read: returns the SAME response without re-executing!
    assert_eq!(
        vfs.lseek(&thread, &fds, tx_fd, SeekFrom::Start(0)).unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, tx_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"ok:ckpt-a:snap-1\n");
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);

    // Second write on the SAME open FD MUST fail with EBUSY and NEVER re-trigger!
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"ckpt-retry\n")
            .unwrap_err(),
        Errno::EBUSY
    );
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);
    vfs.close(&thread, &fds, tx_fd).unwrap();

    // Opening a brand-new FD executes a fresh independent transaction!
    let tx_fd2 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, tx_fd2, b"ckpt-b").unwrap(), 6);
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 2);
    let n = vfs.read(&thread, &fds, tx_fd2, &mut full).unwrap();
    assert_eq!(&full[..n], b"ok:ckpt-b:snap-2\n");
    vfs.close(&thread, &fds, tx_fd2).unwrap();

    // Test 4: EventCounterAttr + AttrNotifier (`notify`, `poll_readiness`, `register_waiter`, `wait_since`)!
    let ev_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::EMPTY
    );

    let listener = Arc::new(RecordingListener {
        notified: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let tok = vfs
        .register_waiter(
            &thread,
            &fds,
            ev_fd,
            Arc::clone(&listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    let seen_seq = events_attr.event_notifier().sequence();
    let ev_clone = Arc::clone(&events_attr);
    let bumper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        ev_clone.bump()
    });

    let new_seq = events_attr
        .event_notifier()
        .wait_since(seen_seq, Some(Duration::from_secs(2)))
        .expect("notifier wait_since must wake on bump()");
    assert_eq!(bumper.join().unwrap(), 1);
    assert!(new_seq > seen_seq);
    assert_eq!(listener.calls.load(Ordering::Acquire), 1);
    assert_eq!(
        PollEvents(listener.notified.load(Ordering::Acquire)),
        PollEvents::IN | PollEvents::PRI
    );
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::IN | PollEvents::PRI
    );

    let n = vfs.read(&thread, &fds, ev_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"cloned 1\n");

    events_attr.clear_readiness();
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::EMPTY
    );
    vfs.unregister_waiter(&thread, &fds, ev_fd, tok).unwrap();
    vfs.close(&thread, &fds, ev_fd).unwrap();

    // Directory listing on `/proc` includes `.`, `..`, `uptime`, `sys`.
    let dir_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/proc",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let ents = vfs.readdir(&thread, &fds, dir_fd, 16).unwrap();
    let names: Vec<&[u8]> = ents.iter().map(|e| e.name.as_slice()).collect();
    assert!(names.contains(&b".".as_slice()));
    assert!(names.contains(&b"..".as_slice()));
    assert!(names.contains(&b"uptime".as_slice()));
    assert!(names.contains(&b"sys".as_slice()));
    // Second readdir at EOF returns empty!
    assert!(vfs.readdir(&thread, &fds, dir_fd, 16).unwrap().is_empty());
    vfs.close(&thread, &fds, dir_fd).unwrap();

    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 9. Hard links, O_APPEND/O_TRUNC/O_EXCL, RO mounts, and CLONE_FS vs fork FsContext
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 10. Evictor concurrent pin-vs-kill race (Hazard O:D2.5) + bottom-up subdir wave
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 12. Audit #2 regression: FileDescriptionTable at-most-once ReleaseNow
// ---------------------------------------------------------------------------

#[test]
fn audit_2_file_desc_gc_kill_and_remove_inflight_releases_exactly_once() {
    let (_domain, vfs, root_mem, thread, ctx) = setup_vfs();
    let root_fs = root_mem.filesystem();

    // Register a custom tracking FileOps so we can verify `FileOps::release` count
    // alongside real `(mount, dentry)` pin counts!
    let custom_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 1);
    let tracking_ops = MockUnixSocketOps::new();
    vfs.register_file_ops(custom_kind, Arc::clone(&tracking_ops) as Arc<dyn FileOps>);

    // Create a backing file so our FileDescription owns a real (mount, dentry) pin!
    let (file_dentry, file_inode) = root_mem
        .create_file_with_bytes(&thread, root_fs.root_dentry(), b"gc_target", 0o644, b"x")
        .unwrap();
    let root_mount = vfs.mounts().root_mount();

    // Helper: allocate a FileDescription pinned to (root_mount, file_dentry).
    let alloc_backed = || {
        let pp = vfs
            .mounts()
            .pin_path(
                &thread,
                rvisor_kernel_fs::PathHandle {
                    mount: root_mount,
                    dentry: file_dentry,
                    inode: file_inode,
                },
            )
            .unwrap();
        vfs.file_table()
            .alloc(
                &thread,
                FileDescSpec {
                    kind: custom_kind,
                    flags: OpenFlags::RDWR,
                    mount: pp.mount,
                    dentry: pp.dentry,
                    inode: pp.inode,
                    backend_id: 77,
                    backend_aux: 0,
                },
            )
            .unwrap()
    };

    // Case A: `try_gc_kill` claims teardown BEFORE `remove_inflight` drains inflight 2 -> 1 -> 0.
    // `remove_inflight` MUST NOT return `ReleaseNow` a second time, and `finish_release` /
    // `FileOps::release` / `unpin_dentry` MUST run EXACTLY ONCE!
    let mnt_pins_before = vfs.mounts().mount_pin_count(&thread, root_mount).unwrap();
    let h1 = alloc_backed();
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(1));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before + 1)
    );

    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h1));
        assert!(vfs.file_table().add_inflight(&pin, h1));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h1),
            FileDescDropAction::BecameGcCandidate
        );
        // GC claims ownership of teardown by setting FILE_DESC_DEAD_BIT (0 -> 1).
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h1), GcKill::ReleaseNow);
        // Second GC kill attempt must fail.
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h1), GcKill::Refused);
        // Draining both inflight refs while FILE_DESC_DEAD_BIT is already set MUST return Alive!
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h1),
            FileDescDropAction::Alive
        );
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h1),
            FileDescDropAction::Alive
        );
        let counts = vfs.file_table().pin_counts(&pin, h1).unwrap();
        assert!(counts.dead);
        assert_eq!(counts.external_pins, 0);
        assert_eq!(counts.inflight_count, 0);
    }

    // Only the GC winner runs `finish_release` -> runs EXACTLY ONCE!
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h1);
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 1);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before)
    );

    // Case B: `try_gc_kill` -> `finish_release` BEFORE `remove_inflight` -> still releases ONCE!
    let h2 = alloc_backed();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h2));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h2),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h2), GcKill::ReleaseNow);
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h2);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h2),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 2);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));

    // Case C: Non-GC teardown via `remove_inflight` still returns `ReleaseNow` cleanly once!
    let h3 = alloc_backed();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h3));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h3),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h3),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h3);
    assert_eq!(tracking_ops.released.load(Ordering::Acquire), 3);
    assert_eq!(root_fs.dentry_pin_count(&thread, file_dentry), Some(0));
    assert_eq!(
        vfs.mounts().mount_pin_count(&thread, root_mount),
        Some(mnt_pins_before)
    );

    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn try_pin_external_nonzero_fails_at_zero_external_pins_while_try_pin_external_succeeds() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);

    {
        let pin = thread.pin();
        // While externally rooted (`ext == 1`), `try_pin_external_nonzero` succeeds (`1 -> 2`).
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Pinned
        );
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count), (2, 0));
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::Alive
        );

        // Place in flight (`inflight: 0 -> 1`) and drop the last external pin (`1 -> 0`).
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();

    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));

        // With `external_pins == 0` and `inflight_count == 1`, `try_pin_external_nonzero` MUST fail.
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
        let c_after = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!(c_after.external_pins, 0);

        // `try_pin_external` still succeeds from zero (needed by MSG_PEEK / epoll / restore).
        assert!(vfs.file_table().try_pin_external(&pin, h));
        let c_pinned = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c_pinned.external_pins, c_pinned.inflight_count), (1, 1));

        // Once back at `external_pins == 1`, `try_pin_external_nonzero` succeeds again.
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Pinned
        );
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::Alive
        );
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::BecameGcCandidate
        );

        // Drop the remaining in-flight ref -> dead; both pin methods must fail.
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
        assert!(!vfs.file_table().try_pin_external(&pin, h));
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    vfs.unpin_fs_context(&thread, ctx);
}

/// At the maximum external pin count every increment refuses and changes nothing:
/// lookups and `dup` answer `EMFILE`, and a table clone rolls back what it had pinned.
#[test]
fn external_pin_count_refuses_at_its_maximum() {
    const MAX: u32 = (1 << 31) - 1;
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let anon = |id| {
        vfs.create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, id, 0)
            .unwrap()
    };
    let (other_fd, fd, spare_fd) = (anon(1), anon(2), anon(3));
    let handle = |fd| {
        let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
        let h = pinned.handle();
        vfs.unpin_file(&thread, pinned);
        h
    };
    let (other, h, spare) = (handle(other_fd), handle(fd), handle(spare_fd));
    let external = |h| {
        let pin = thread.pin();
        vfs.file_table().pin_counts(&pin, h).unwrap().external_pins
    };

    {
        let pin = thread.pin();
        let files = vfs.file_table();
        files.set_external_pins_for_test(&pin, h, MAX - 1);
        assert_eq!(files.try_pin_external_nonzero(&pin, h), ExternalPin::Pinned);
        assert_eq!(files.try_pin_external_nonzero(&pin, h), ExternalPin::Full);
        assert!(!files.try_pin_external(&pin, h));
        assert!(files.add_inflight(&pin, h));
        assert!(!files.transfer_inflight_to_external(&pin, h));
        assert_eq!(files.remove_inflight(&pin, h), FileDescDropAction::Alive);
    }
    assert_eq!(external(h), MAX);

    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EMFILE)
    );
    assert_eq!(vfs.dup(&thread, &fds, fd), Err(Errno::EMFILE));
    assert_eq!(vfs.dup2(&thread, &fds, fd, spare_fd), Err(Errno::EMFILE));
    assert_eq!(vfs.dup3(&thread, &fds, fd, spare_fd, 0), Err(Errno::EMFILE));
    assert_eq!(handle(spare_fd), spare, "dup2 left its target in place");
    assert_eq!(
        fds.clone_table(&thread, vfs.file_table()).err(),
        Some(Errno::EMFILE)
    );
    assert_eq!((external(other), external(h), external(spare)), (1, MAX, 1));

    {
        let pin = thread.pin();
        vfs.file_table().set_external_pins_for_test(&pin, h, 1);
    }
    let child = fds.clone_table(&thread, vfs.file_table()).unwrap();
    assert_eq!((external(other), external(h), external(spare)), (2, 2, 2));
    vfs.close_all_fds(&thread, &child);
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn get_and_pin_refuses_a_slot_whose_description_has_no_external_pin() {
    // The state a lookup sees when it read the slot before a concurrent `close` removed the
    // descriptor and dropped its pin, with the description still in flight: the slot value
    // names a live description that only a queue holds. Taking a pin from zero here would
    // hand a descriptor-table reference to something a collection may already be emptying.
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);

    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
        // Drop the descriptor's pin and leave the slot naming `h`.
        assert_eq!(
            vfs.file_table().unpin_external(&pin, h),
            FileDescDropAction::BecameGcCandidate
        );
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));
    }

    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EBADF)
    );
    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!((c.external_pins, c.inflight_count, c.dead), (0, 1, false));
    }

    // The same lookup while an `epoll` readiness check holds its pin on the description
    // (the third task of the interleaving): the poll pin is not an external pin, so the
    // lookup is refused all the same and nothing is pinned.
    {
        let pin = thread.pin();
        assert_eq!(vfs.file_table().try_pin_poll(&pin, h), PollPin::Pinned);
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
    }
    assert_eq!(
        fds.get_and_pin(&thread, vfs.file_table(), fd).err(),
        Some(Errno::EBADF)
    );
    {
        let pin = thread.pin();
        let c = vfs.file_table().pin_counts(&pin, h).unwrap();
        assert_eq!(
            (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
            (0, 1, 1, false)
        );
        assert_eq!(
            vfs.file_table().unpin_poll(&pin, h),
            FileDescDropAction::Alive
        );
    }

    assert_eq!(fds.remove_fd(fd), Ok(h));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    vfs.unpin_fs_context(&thread, ctx);
}

struct CountingCandidateHook(AtomicUsize);

impl GcCandidateHook for CountingCandidateHook {
    fn on_gc_candidate(
        &self,
        _thread: &rvisor_kernel_table::RegisteredThread,
        _file: Handle<rvisor_kernel_core::kind::FileDescription>,
    ) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn poll_pins_are_counted_apart_and_the_description_is_released_exactly_once() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 7);
    let ops = MockUnixSocketOps::new();
    vfs.register_file_ops(kind, Arc::clone(&ops) as Arc<dyn FileOps>);
    let hook = Arc::new(CountingCandidateHook(AtomicUsize::new(0)));
    vfs.file_table()
        .register_gc_candidate_hook(Arc::clone(&hook) as Arc<dyn GcCandidateHook>);
    let fds = FdTable::with_default_limit();
    let baseline = vfs.file_table().stats().live_rows;
    let released = || ops.released.load(Ordering::Acquire);
    let open = || {
        let fd = vfs
            .create_anon_fd(&thread, &fds, kind, OpenFlags::RDWR, 7, 0)
            .unwrap();
        let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
        let h = pinned.handle();
        vfs.unpin_file(&thread, pinned);
        (fd, h)
    };
    let counts = |h| {
        let pin = thread.pin();
        vfs.file_table()
            .pin_counts(&pin, h)
            .map(|c| (c.external_pins, c.inflight_count, c.poll_pins, c.dead))
    };
    let pin_poll = |h| {
        let pin = thread.pin();
        vfs.file_table().try_pin_poll(&pin, h)
    };

    // A. A poll pin beside a descriptor: dropping it changes nothing else.
    let (fd, h) = open();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(counts(h), Some((1, 0, 1, false)));
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(counts(h), Some((1, 0, 0, false)));
    assert_eq!(released(), 0);

    // B. The poll pin is the last reference: `close` does not release under the poller and
    // no later readiness check can pin, so the poll unpin releases, once.
    assert_eq!(pin_poll(h), PollPin::Pinned);
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(counts(h), Some((0, 0, 1, true)));
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(released(), 0);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().try_pin_external_nonzero(&pin, h),
            ExternalPin::Gone
        );
    }
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 1);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // C. In flight only and polled: the poll unpin reports no candidate and fires no hook;
    // the last in-flight reference releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(hook.0.load(Ordering::Acquire), 1);
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(counts(h), Some((0, 1, 1, false)));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().unpin_poll(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(pin_poll(h), PollPin::Pinned);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(hook.0.load(Ordering::Acquire), 1);
    assert_eq!(counts(h), Some((0, 1, 0, false)));
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::ReleaseNow
        );
    }
    vfs.file_table()
        .finish_release(&thread, vfs.mounts(), vfs.ops_registry(), h);
    assert_eq!(released(), 2);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // D. In flight only, polled, and the last in-flight reference goes first: the poll
    // unpin releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(counts(h), Some((0, 0, 1, true)));
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(released(), 2);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 3);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);

    // E. A kill while two readiness checks hold poll pins: the kill succeeds, nothing is
    // released under a poller, no new poll pin lands, and the last poll unpin releases.
    let (fd, h) = open();
    {
        let pin = thread.pin();
        assert!(vfs.file_table().add_inflight(&pin, h));
    }
    vfs.close(&thread, &fds, fd).unwrap();
    assert_eq!(pin_poll(h), PollPin::Pinned);
    assert_eq!(pin_poll(h), PollPin::Pinned);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().try_gc_kill(&pin, h),
            GcKill::ReleaseAtLastPollUnpin
        );
        assert_eq!(vfs.file_table().try_gc_kill(&pin, h), GcKill::Refused);
        assert!(!vfs.file_table().try_pin_external(&pin, h));
        assert!(!vfs.file_table().add_inflight(&pin, h));
    }
    assert_eq!(pin_poll(h), PollPin::Gone);
    assert_eq!(counts(h), Some((0, 1, 2, true)));
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 3);
    {
        let pin = thread.pin();
        assert_eq!(
            vfs.file_table().remove_inflight(&pin, h),
            FileDescDropAction::Alive
        );
    }
    assert_eq!(released(), 3);
    vfs.unpin_file_poll(&thread, h);
    assert_eq!(released(), 4);
    assert_eq!(counts(h), None);
    assert_eq!(vfs.file_table().stats().live_rows, baseline);
    assert_eq!(hook.0.load(Ordering::Acquire), 3);

    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn poll_pin_and_inflight_fields_refuse_at_their_maximum_without_touching_the_others() {
    let (_domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();
    let pinned = fds.get_and_pin(&thread, vfs.file_table(), fd).unwrap();
    let h = pinned.handle();
    vfs.unpin_file(&thread, pinned);
    let files = vfs.file_table();
    let pin = thread.pin();

    const POLL_MAX: u32 = (1 << 12) - 1;
    const INFLIGHT_MAX: u32 = (1 << 20) - 1;

    for _ in 0..POLL_MAX {
        assert_eq!(files.try_pin_poll(&pin, h), PollPin::Pinned);
    }
    assert_eq!(files.try_pin_poll(&pin, h), PollPin::Full);
    for _ in 0..INFLIGHT_MAX {
        assert!(files.add_inflight(&pin, h));
    }
    assert!(!files.add_inflight(&pin, h));
    let c = files.pin_counts(&pin, h).unwrap();
    assert_eq!(
        (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
        (1, INFLIGHT_MAX, POLL_MAX, false)
    );

    // One poll pin dropped: the next readiness check gets its pin.
    assert_eq!(files.unpin_poll(&pin, h), FileDescDropAction::Alive);
    assert_eq!(files.try_pin_poll(&pin, h), PollPin::Pinned);
    assert!(files.transfer_inflight_to_external(&pin, h));
    assert!(files.add_inflight(&pin, h));
    assert_eq!(files.unpin_external(&pin, h), FileDescDropAction::Alive);

    for _ in 0..POLL_MAX {
        assert_eq!(files.unpin_poll(&pin, h), FileDescDropAction::Alive);
    }
    for _ in 0..INFLIGHT_MAX {
        assert_eq!(files.remove_inflight(&pin, h), FileDescDropAction::Alive);
    }
    let c = files.pin_counts(&pin, h).unwrap();
    assert_eq!(
        (c.external_pins, c.inflight_count, c.poll_pins, c.dead),
        (1, 0, 0, false)
    );
    vfs.close(&thread, &fds, fd).unwrap();
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 13. Audit #3 regression: quiesced fs_slot reuse & concurrent mount/umount walks
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// 15. Audit #5 regression: SnapshotOnOpen immutability & TransactionAttr lock drop
// ---------------------------------------------------------------------------

#[test]
fn audit_5_attr_snapshot_on_open_and_transaction_drops_lock_during_transact() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/attr", 0o755).unwrap();
    let tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "attrfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    // 1. SnapshotOnOpen: captured ONCE per open FD, NEVER regenerated on lseek(0)/read/pread!
    let live_val = Arc::new(AtomicU64::new(10));
    let val_ref = Arc::clone(&live_val);
    let snap_attr =
        ReadOnlyAttr::with_mode(0o444, AttrReadMode::SnapshotOnOpen, move |_ctx, out| {
            out.extend_from_slice(format!("snap={}\n", val_ref.load(Ordering::Acquire)).as_bytes());
            Ok(())
        });
    tree.add_file(&thread, b"/snap", snap_attr).unwrap();

    // 2. TransactionAttr that pauses mid-`transact` on barriers so another thread can prove
    //    `open_arc` lock is DROPPED during `transact` (concurrent write gets EBUSY immediately!).
    let entered_tx = Arc::new(Barrier::new(2));
    let release_tx = Arc::new(Barrier::new(2));
    let b_enter = Arc::clone(&entered_tx);
    let b_release = Arc::clone(&release_tx);
    let tx_calls = Arc::new(AtomicUsize::new(0));
    let tx_ctr = Arc::clone(&tx_calls);
    let slow_tx = TransactionAttr::new(0o600, move |_ctx, data| {
        tx_ctr.fetch_add(1, Ordering::AcqRel);
        b_enter.wait();
        b_release.wait();
        let mut resp = b"tx:".to_vec();
        resp.extend_from_slice(data);
        Ok(resp)
    });
    tree.add_file(&thread, b"/slow_tx", slow_tx).unwrap();

    vfs.mount_at(&thread, ctx, b"/attr", tree.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fds = FdTable::with_default_limit();

    // Test SnapshotOnOpen via read -> mutate -> lseek(0) + read -> pread(0).
    let fd1 = vfs
        .open(&thread, ctx, &fds, b"/attr/snap", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut buf = [0u8; 32];
    let n = vfs.read(&thread, &fds, fd1, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");

    // Mutate underlying value AFTER first read.
    live_val.store(999, Ordering::Release);

    // Seeking to 0 and reading again MUST return the original snapshot `snap=10\n`!
    assert_eq!(
        vfs.lseek(&thread, &fds, fd1, SeekFrom::Start(0)).unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, fd1, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");

    // `pread` at offset 0 AND non-zero offset MUST ALSO return the original snapshot!
    let n = vfs.pread(&thread, &fds, fd1, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");
    let n = vfs.pread(&thread, &fds, fd1, 5, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"10\n");
    vfs.close(&thread, &fds, fd1).unwrap();

    // Second open FD starting with `pread(0)` caches `snap=999\n` once, ignoring later mutation!
    let fd2 = vfs
        .open(&thread, ctx, &fds, b"/attr/snap", OpenFlags::RDONLY, 0)
        .unwrap();
    let n = vfs.pread(&thread, &fds, fd2, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    live_val.store(1234, Ordering::Release);
    let n = vfs.read(&thread, &fds, fd2, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    let n = vfs.pread(&thread, &fds, fd2, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    vfs.close(&thread, &fds, fd2).unwrap();

    // Test TransactionAttr non-blocking concurrent EBUSY while `transact` is InProgress!
    let tx_fd = vfs
        .open(&thread, ctx, &fds, b"/attr/slow_tx", OpenFlags::RDWR, 0)
        .unwrap();
    let dom1 = Arc::clone(&domain);
    let v1 = Arc::clone(&vfs);
    let fds1 = Arc::clone(&fds);
    let t_writer = thread::spawn(move || {
        let rt = dom1.register();
        v1.write(&rt, &fds1, tx_fd, b"first")
    });

    // Wait until `t_writer` is INSIDE `node.transact(...)`.
    entered_tx.wait();
    // If `open_arc` were still locked across `transact`, either of these calls would DEADLOCK!
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"second").unwrap_err(),
        Errno::EBUSY
    );
    assert_eq!(vfs.read(&thread, &fds, tx_fd, &mut buf).unwrap(), 0);

    // Release `t_writer` to finish committing.
    release_tx.wait();
    assert_eq!(t_writer.join().unwrap().unwrap(), 5);
    assert_eq!(tx_calls.load(Ordering::Acquire), 1);

    let n = vfs.read(&thread, &fds, tx_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"tx:first");
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"third").unwrap_err(),
        Errno::EBUSY
    );
    vfs.close(&thread, &fds, tx_fd).unwrap();

    // Verify all per-open attribute states were cleanly released (no leak!).
    assert_eq!(vfs.attr_store().active_open_count(), 0);
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 16. Audit #6 regression: AttrNotifier lock-order enforcement & no lost wakeups
// ---------------------------------------------------------------------------

#[test]
fn audit_6_attr_notifier_lock_order_and_monotonic_wakeups() {
    let _ = test_host();
    let notifier = Arc::new(AttrNotifier::new(PollEvents::EMPTY));
    let listener = Arc::new(RecordingListener {
        notified: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let _tok = notifier.subscribe(Arc::clone(&listener) as Arc<dyn ReadinessListener>);

    // 1. Synchronous `notify()` while holding ANY kernel lock MUST panic (Hazard O:D6.2)!
    let test_lock = GlobalLock::new(LockLevel::FdTable);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = test_lock.write();
        let _ = notifier.notify(PollEvents::IN);
    }));
    assert!(
        panicked.is_err(),
        "AttrNotifier::notify must panic when called while holding a kernel lock"
    );

    // 2. `notify_deferred()` is safe under a kernel lock; `dispatch()` runs after dropping it!
    let deferred = {
        let _guard = test_lock.write();
        let (seq, deferred) = notifier.notify_deferred(PollEvents::IN | PollEvents::PRI);
        assert_eq!(seq, 1);
        assert_eq!(listener.calls.load(Ordering::Acquire), 0);
        deferred
    };
    deferred.dispatch();
    assert_eq!(listener.calls.load(Ordering::Acquire), 1);

    // 3. Concurrent out-of-order `notify()` stress vs `wait_since()` (zero lost wakeups,
    //    and Rule H1 `Host::monotonic_nanos()` timeout works cleanly!).
    assert_eq!(
        notifier.wait_since(notifier.sequence(), Some(Duration::from_millis(5))),
        None
    );

    let bar = Arc::new(Barrier::new(5)); // 4 notifiers + 1 waiter
    let mut joins = Vec::new();
    for _ in 0..4 {
        let n = Arc::clone(&notifier);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            b.wait();
            for _ in 0..50 {
                let _ = n.notify(PollEvents::IN);
            }
        }));
    }

    let base_seq = notifier.sequence();
    bar.wait();
    let mut seen = base_seq;
    let target = base_seq + 200;
    while seen < target {
        let next = notifier
            .wait_since(seen, Some(Duration::from_secs(2)))
            .expect("AttrNotifier::wait_since lost a wakeup under concurrent notify!");
        assert!(next > seen);
        seen = next;
    }
    for j in joins {
        j.join().unwrap();
    }
    assert_eq!(notifier.sequence(), target);
}

// ---------------------------------------------------------------------------
// 17. Audit #7 & #8 regressions: POSIX semantics, multi-mount, O_PATH, cleanups
// ---------------------------------------------------------------------------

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
fn vfs_drop_breaks_task_tables_signalfd_cycle() {
    let _ = test_host();
    let domain = QuiescenceDomain::new();
    let tasks = Arc::new(rvisor_kernel_task::TaskTables::new(Arc::clone(&domain)).unwrap());
    assert_eq!(Arc::strong_count(&tasks), 1);

    {
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        assert!(Arc::strong_count(&tasks) > 1);
        drop(vfs);
    }

    assert_eq!(
        Arc::strong_count(&tasks),
        1,
        "dropping Vfs must release all strong references to TaskTables (no SignalFdStore cycle)"
    );
}

fn wait_for_signalfd_sleeper(
    tasks: &rvisor_kernel_task::TaskTables,
    task: Handle<rvisor_kernel_core::kind::Task>,
) -> bool {
    let start = Instant::now();
    while !tasks.waiters().is_in_interruptible_wait(task) {
        if start.elapsed() >= Duration::from_secs(10) {
            return false;
        }
        thread::yield_now();
    }
    true
}

/// A thread asleep in `read` on a signalfd has a signal of its own pending that the
/// descriptor's mask does not include. Another thread, with nothing pending, widens the mask
/// to include it: the reader returns with the signal.
#[test]
fn signalfd_mask_update_wakes_a_reader_with_its_own_pending_signal() {
    use rvisor_kernel_abi::signal::{SIGUSR1, SIGUSR2, SigInfo, SigSet};
    use rvisor_kernel_task::TaskHandleSet;

    let (domain, vfs, _root_mem, thread, _ctx) = setup_vfs();
    let tasks = Arc::clone(vfs.tasks());
    let both = SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0);
    let a = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let b = tasks
        .clone_thread(a.thread_group, both, &thread, TaskHandleSet::default())
        .unwrap();
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .signalfd4(&thread, &fds, &a.owner, -1, SigSet::of(SIGUSR1), 0)
        .unwrap();
    tasks
        .queue_task_signal(b.task, SIGUSR2, SigInfo::default(), &thread)
        .unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn({
        let (domain, vfs, fds, tasks) = (
            Arc::clone(&domain),
            Arc::clone(&vfs),
            Arc::clone(&fds),
            Arc::clone(&tasks),
        );
        let owner = b.owner;
        move || {
            let mut reg = domain.register();
            let mut buf = [0u8; 128];
            let n = vfs.read_blocking(&fds, fd, &mut buf, &owner, &mut reg);
            let signo = u32::from_le_bytes(buf[..4].try_into().unwrap());
            let _ = tx.send((n, signo));
            let _ = tasks.exit_task(owner, 0, &reg);
        }
    });
    let asleep = wait_for_signalfd_sleeper(&tasks, b.task);
    let got = asleep.then(|| {
        vfs.signalfd4(&thread, &fds, &a.owner, fd as i32, both, 0)
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5))
    });
    if !matches!(got, Some(Ok(_))) {
        let _ = tasks.queue_task_signal(b.task, SIGUSR1, SigInfo::default(), &thread);
        tasks.wake_task(b.task);
    }
    reader.join().unwrap();
    assert!(asleep, "reader never entered its wait");
    assert_eq!(got, Some(Ok((Ok(128), SIGUSR2 as u32))));
    vfs.close(&thread, &fds, fd).unwrap();
    let _ = tasks.exit_task(a.owner, 0, &thread);
}

mod signalfd_mask_update {
    use super::*;
    use rvisor_kernel_abi::signal::{KernelSigAction, SIGUSR1, SIGUSR2, SigInfo, SigSet};
    use rvisor_kernel_fs::{
        EPOLL_CTL_ADD, EPOLLET, EPOLLIN, EpollEvent, EpollWaitOutcome, PollFd, PollOutcome,
    };
    use rvisor_kernel_table::RegisteredThread;
    use rvisor_kernel_task::{ClockId, ForkOptions, SpawnedTask, TaskHandleSet};
    use std::sync::mpsc::{Receiver, Sender, channel};

    fn both() -> SigSet {
        SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0)
    }

    fn watch(
        vfs: &Vfs,
        reg: &RegisteredThread,
        fds: &FdTable,
        fd: u32,
        task: &SpawnedTask,
        events: u32,
    ) -> u32 {
        let ep = vfs.epoll_create1(reg, fds, 0).unwrap();
        vfs.epoll_ctl_for_task(
            reg,
            fds,
            &task.owner,
            ep,
            EPOLL_CTL_ADD,
            fd,
            Some(EpollEvent { events, data: 1 }),
        )
        .unwrap();
        ep
    }

    fn wait(
        vfs: &Vfs,
        reg: &mut RegisteredThread,
        fds: &FdTable,
        ep: u32,
        task: &SpawnedTask,
    ) -> EpollWaitOutcome {
        let deadline = vfs
            .tasks()
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, 0);
        let mut out = [EpollEvent::default()];
        vfs.epoll_wait(fds, ep, &mut out, Some(deadline), &task.owner, reg)
            .unwrap()
    }

    fn descriptor(vfs: &Vfs, reg: &RegisteredThread) -> (SpawnedTask, Arc<FdTable>, u32) {
        let tasks = vfs.tasks();
        let mut parent = tasks
            .spawn_init_process(reg, TaskHandleSet::default())
            .unwrap();
        tasks.set_blocked_mask(&mut parent.owner, both());
        let fds = FdTable::with_default_limit();
        let fd = vfs
            .signalfd4(reg, &fds, &parent.owner, -1, SigSet::of(SIGUSR1), 0)
            .unwrap();
        (parent, fds, fd)
    }

    #[test]
    fn parent_mask_update_leaves_child_edge_consumed() {
        let (_domain, vfs, _root, mut reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        let inherited = vfs.clone_fd_table(&reg, &fds).unwrap();
        let ep = watch(&vfs, &reg, &inherited, fd, &child, EPOLLIN | EPOLLET);
        tasks
            .queue_group_signal(child.thread_group, SIGUSR1, SigInfo::default(), &reg)
            .unwrap();
        let initial = wait(&vfs, &mut reg, &inherited, ep, &child);
        let consumed = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let after_parent = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.signalfd4(&reg, &inherited, &child.owner, fd as i32, both(), 0)
            .unwrap();
        let after_child = wait(&vfs, &mut reg, &inherited, ep, &child);
        vfs.close(&reg, &inherited, ep).unwrap();
        vfs.close(&reg, &inherited, fd).unwrap();
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(child.owner, 0, &reg);
        tasks.exit_task(parent.owner, 0, &reg);
        use EpollWaitOutcome::{Ready, TimedOut};
        assert_eq!(
            [initial, consumed, after_parent, after_child],
            [Ready(1), TimedOut, TimedOut, Ready(1)]
        );
    }

    #[test]
    fn inherited_poll_rechecks_its_own_pending_signal_until_deadline() {
        use rvisor_kernel_fs::{PollFd, PollOutcome};
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let a = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        for matches in [true, false] {
            vfs.signalfd4(&reg, &fds, &a.owner, fd as i32, SigSet::of(SIGUSR1), 0)
                .unwrap();
            let b = tasks
                .clone_thread(a.thread_group, both(), &reg, TaskHandleSet::default())
                .unwrap();
            tasks
                .queue_task_signal(b.task, SIGUSR2, SigInfo::default(), &reg)
                .unwrap();
            let task = b.task;
            let (tx, rx) = std::sync::mpsc::channel();
            let poller = thread::spawn({
                let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
                move || {
                    let mut reg = domain.register();
                    let clock = vfs.tasks().clock_rebase();
                    let ns = if matches {
                        10_000_000_000
                    } else {
                        1_500_000_000
                    };
                    let deadline = clock.deadline_after(ClockId::Monotonic, ns);
                    let mut poll = [PollFd {
                        fd: fd as i32,
                        events: EPOLLIN as u16,
                        revents: 0,
                    }];
                    let outcome = vfs.poll_fds(&fds, &mut poll, Some(deadline), &b.owner, &mut reg);
                    let _ = tx.send((outcome, poll[0].revents, clock.is_expired(deadline)));
                    vfs.tasks().exit_task(b.owner, 0, &reg);
                }
            });
            let asleep = wait_for_signalfd_sleeper(tasks, task);
            let mask = if matches { both() } else { SigSet::of(SIGUSR1) };
            vfs.signalfd4(&reg, &fds, &a.owner, fd as i32, mask, 0)
                .unwrap();
            let got = rx.recv_timeout(Duration::from_secs(5));
            if got.is_err() {
                tasks.request_task_stop(task);
            }
            poller.join().unwrap();
            assert!(asleep);
            let expected = if matches {
                (Ok(PollOutcome::Ready(1)), EPOLLIN as u16, false)
            } else {
                (Ok(PollOutcome::TimedOut), 0, true)
            };
            assert_eq!(got, Ok(expected));
        }
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(a.owner, 0, &reg);
        tasks.exit_task(parent.owner, 0, &reg);
    }

    type Record = (Result<usize, Errno>, u32);

    fn reader(
        domain: &Arc<QuiescenceDomain>,
        vfs: &Arc<Vfs>,
        fds: &Arc<FdTable>,
        fd: u32,
        child: SpawnedTask,
    ) -> (thread::JoinHandle<()>, std::sync::mpsc::Receiver<Record>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
        let handle = thread::spawn(move || {
            let mut reg = domain.register();
            let mut buf = [0; 128];
            let n = vfs.read_blocking(&fds, fd, &mut buf, &child.owner, &mut reg);
            let _ = tx.send((n, u32::from_le_bytes(buf[..4].try_into().unwrap())));
            vfs.tasks().exit_task(child.owner, 0, &reg);
        });
        (handle, rx)
    }

    #[test]
    fn mask_update_wakes_a_reader_that_shares_the_handler_table() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let shared = ForkOptions {
            share_sighand: true,
            ..ForkOptions::default()
        };
        let child = tasks.fork_process(&parent.owner, shared, &reg).unwrap();
        let task = child.task;
        tasks
            .queue_task_signal(task, SIGUSR2, SigInfo::default(), &reg)
            .unwrap();
        let (reader, rx) = reader(&domain, &vfs, &fds, fd, child);
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5));
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        reader.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok((Ok(128), SIGUSR2 as u32)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    /// Linux leaves a forked child asleep through its parent's mask updates, so a mask that
    /// was wider for a moment does not decide which signal the child reads.
    #[test]
    fn mask_update_in_another_process_leaves_a_reader_asleep() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &reg)
            .unwrap();
        let task = child.task;
        tasks
            .queue_task_signal(task, SIGUSR2, SigInfo::default(), &reg)
            .unwrap();
        let (reader, rx) = reader(&domain, &vfs, &fds, fd, child);
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, both(), 0)
            .unwrap();
        let early = rx.recv_timeout(Duration::from_millis(200));
        vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, SigSet::of(SIGUSR1), 0)
            .unwrap();
        let _ = tasks.queue_task_signal(task, SIGUSR1, SigInfo::default(), &reg);
        let got = early.or_else(|_| rx.recv_timeout(Duration::from_secs(5)));
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        reader.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok((Ok(128), SIGUSR1 as u32)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    #[test]
    fn repeated_mask_updates_do_not_carry_a_poll_past_its_deadline() {
        let (domain, vfs, _root, reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (parent, fds, fd) = descriptor(&vfs, &reg);
        let b = tasks
            .clone_thread(parent.thread_group, both(), &reg, TaskHandleSet::default())
            .unwrap();
        let task = b.task;
        let (tx, rx) = std::sync::mpsc::channel();
        let poller = thread::spawn({
            let (domain, vfs, fds) = (domain.clone(), vfs.clone(), fds.clone());
            move || {
                let mut reg = domain.register();
                let clock = vfs.tasks().clock_rebase();
                let deadline = clock.deadline_after(ClockId::Monotonic, 150_000_000);
                let mut poll = [PollFd {
                    fd: fd as i32,
                    events: EPOLLIN as u16,
                    revents: 0,
                }; 1024];
                let outcome = vfs.poll_fds(&fds, &mut poll, Some(deadline), &b.owner, &mut reg);
                let _ = tx.send(outcome);
                vfs.tasks().exit_task(b.owner, 0, &reg);
            }
        });
        let asleep = wait_for_signalfd_sleeper(tasks, task);
        let start = Instant::now();
        let got = loop {
            vfs.signalfd4(&reg, &fds, &parent.owner, fd as i32, SigSet::of(SIGUSR1), 0)
                .unwrap();
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty)
                    if start.elapsed() < Duration::from_secs(3) => {}
                got => break got,
            }
        };
        if got.is_err() {
            tasks.request_task_stop(task);
        }
        poller.join().unwrap();
        assert!(asleep);
        assert_eq!(got, Ok(Ok(PollOutcome::TimedOut)));
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(parent.owner, 0, &reg);
    }

    struct Gate {
        visits: AtomicUsize,
        scanning: Sender<()>,
        resume: Mutex<Receiver<()>>,
    }

    impl FileOps for Gate {
        fn read(&self, _: &FileOpContext<'_>, _: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn write(&self, _: &FileOpContext<'_>, _: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn poll_readiness(&self, _: &FileOpContext<'_>) -> PollEvents {
            if self.visits.fetch_add(1, Ordering::Relaxed) == 1 {
                self.scanning.send(()).unwrap();
                let resume = self.resume.lock().unwrap();
                resume.recv_timeout(Duration::from_secs(4)).unwrap();
            }
            PollEvents::EMPTY
        }
    }

    /// Polls the signalfd (for `events`) and a second descriptor. `signal` is queued while the
    /// first rescan is past the signalfd, and that scan ends only after the deadline.
    fn poll_scan_straddles_deadline(signal: i32, caught: bool, events: u16) -> (PollOutcome, u16) {
        let (domain, vfs, _root, mut reg, _ctx) = setup_vfs();
        let tasks = vfs.tasks();
        let (mut task, fds, fd) = descriptor(&vfs, &reg);
        if caught {
            tasks.set_blocked_mask(&mut task.owner, SigSet(both().0 & !SigSet::of(signal).0));
            let handler = KernelSigAction {
                handler: 0x401000,
                ..Default::default()
            };
            tasks
                .sigaction(task.thread_group, signal, Some(handler), &reg)
                .unwrap();
        }
        let (begin, scanning) = channel();
        let (resume, paused) = channel();
        let kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 1);
        vfs.register_file_ops(
            kind,
            Arc::new(Gate {
                visits: AtomicUsize::new(0),
                scanning: begin,
                resume: Mutex::new(paused),
            }),
        );
        let gate = vfs
            .create_anon_fd(&reg, &fds, kind, OpenFlags::RDWR, 0, 0)
            .unwrap();
        let mut slots = [fd, gate].map(|fd| PollFd {
            fd: fd as i32,
            events,
            revents: 0,
        });
        let deadline = tasks
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, 400_000_000);
        let producer = thread::spawn({
            let (tasks, target) = (tasks.clone(), task.task);
            move || {
                let reg = domain.register();
                scanning.recv_timeout(Duration::from_secs(4)).unwrap();
                tasks
                    .queue_task_signal(target, signal, SigInfo::default(), &reg)
                    .unwrap();
                let left = tasks.clock_rebase().remaining_nanos(deadline);
                thread::sleep(Duration::from_nanos(left) + Duration::from_millis(10));
                resume.send(()).unwrap();
                left
            }
        });
        let outcome = vfs
            .poll_fds(&fds, &mut slots, Some(deadline), &task.owner, &mut reg)
            .unwrap();
        assert!(producer.join().unwrap() > 0, "queued after the deadline");
        vfs.close(&reg, &fds, gate).unwrap();
        vfs.close(&reg, &fds, fd).unwrap();
        tasks.exit_task(task.owner, 0, &reg);
        (outcome, slots[0].revents)
    }

    #[test]
    fn poll_reports_a_descriptor_that_became_ready_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR1, false, EPOLLIN as u16),
            (PollOutcome::Ready(1), EPOLLIN as u16)
        );
    }

    #[test]
    fn poll_is_interrupted_by_a_signal_caught_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR2, true, EPOLLIN as u16),
            (PollOutcome::InterruptedBySignal, 0)
        );
    }

    #[test]
    fn poll_is_interrupted_by_a_caught_signal_that_also_woke_it_before_the_deadline() {
        assert_eq!(
            poll_scan_straddles_deadline(SIGUSR1, true, 0),
            (PollOutcome::InterruptedBySignal, 0)
        );
    }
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
