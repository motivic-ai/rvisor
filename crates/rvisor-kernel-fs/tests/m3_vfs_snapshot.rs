#![forbid(unsafe_code)]

//! Comprehensive round-trip tests for M2/M3 VFS state snapshot capture, `RVFS0001`
//! binary codec, and restore (`rvisor_kernel_fs::snapshot`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{
    DevFs, DevPtsFs, DirChildSnapshot, ECHO, EFD_NONBLOCK, EFD_SEMAPHORE, EPOLL_CTL_ADD, EPOLLIN,
    EpollEvent, EpollWaitOutcome, FD_CLOEXEC, FdTable, FileKind, ICANON, ISIG, InodePayload,
    InodeSnapshot, MountFlags, MountFsKind, MountSnapshot, O_NONBLOCK, OpenFileSnapshot,
    OpenFileTarget, OpenFlags, PTY_BUF_CAPACITY, PipeSnapshot, PollEvents, PollFd, PtyIoctl,
    PtyIoctlResult, PtySlaveRecordSnapshot, S_ALLPERMS, S_IFDIR, S_IFIFO, S_IFMT, S_IFREG,
    SeekFrom, StandaloneFileContentHost, TIOCPKT_DATA, TIOCPKT_FLUSHREAD, Termios, TmpFs,
    TmpFsConfig, UtimeSpec, VFS_SNAPSHOT_MAGIC, VFS_SNAPSHOT_VERSION, Vfs, VfsSnapshot,
    VfsSnapshotError, Winsize,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{ClockId, Deadline, TaskHandleSet, TaskTables};

// ---------------------------------------------------------------------------
// Minimal 100% safe Rule-H1 TestHost
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SnapTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SnapTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for SnapTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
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
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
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
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37) ^ 0x5A) as u8) | 1;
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
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<SnapTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SnapTestHost::new);
    let _ = init_host(h);
}

fn new_vfs_with_root_tmpfs() -> (Arc<Vfs>, RegisteredThread, Handle<FsContext>) {
    ensure_host();
    let q = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
    let vfs = Vfs::with_tasks(tasks).unwrap();
    let thread = q.register();
    let root_tmpfs = TmpFs::new(
        Arc::clone(&q),
        &thread,
        TmpFsConfig::default(),
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_root(&thread, root_tmpfs.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    (vfs, thread, fs_ctx)
}

fn read_all_fd(vfs: &Vfs, thread: &RegisteredThread, fd_table: &FdTable, fd: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = vfs.read(thread, fd_table, fd, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

// ---------------------------------------------------------------------------
// Test 1: Multi-mount TmpFs tree, hard links, symlinks, metadata, unlinked-open
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_multi_mount_tmpfs_tree_hardlinks_symlinks_unlinked_open() {
    let (vfs, thread, fs_ctx) = new_vfs_with_root_tmpfs();
    let fds = FdTable::with_default_limit();

    // Create mountpoints and mount `/tmp` (with explicit quotas), `/dev/shm`, and `/dev`.
    vfs.mkdir(&thread, fs_ctx, b"/tmp", 0o755).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).unwrap();
    let _dev = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/shm", 0o755).unwrap();

    let tmp_cfg = TmpFsConfig {
        max_bytes: Some(1024 * 1024),
        max_inodes: Some(128),
        root_mode: 0o1777,
    };
    let _tmpfs = vfs.mount_tmpfs(&thread, fs_ctx, b"/tmp", tmp_cfg).unwrap();
    let _shm = vfs
        .mount_tmpfs(
            &thread,
            fs_ctx,
            b"/shm",
            TmpFsConfig::with_limits(Some(512 * 1024), Some(64)),
        )
        .unwrap();

    // Nested dirs + inline regular file + custom mode/uid/gid/timestamps.
    vfs.mkdir(&thread, fs_ctx, b"/tmp/dir", 0o750).unwrap();
    let fd_a = vfs
        .open(
            &thread,
            fs_ctx,
            &fds,
            b"/tmp/dir/link_a",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o640,
        )
        .unwrap();
    vfs.write(&thread, &fds, fd_a, b"initial-hardlink-data")
        .unwrap();
    vfs.close(&thread, &fds, fd_a).unwrap();

    // Hard link `/tmp/dir/link_b` -> `/tmp/dir/link_a`.
    vfs.link(&thread, fs_ctx, b"/tmp/dir/link_a", b"/tmp/dir/link_b")
        .unwrap();
    vfs.chmod(&thread, fs_ctx, b"/tmp/dir/link_a", 0o644)
        .unwrap();
    vfs.chown(
        &thread,
        fs_ctx,
        b"/tmp/dir/link_a",
        Some(1000),
        Some(1001),
        true,
    )
    .unwrap();
    vfs.utimens(
        &thread,
        fs_ctx,
        b"/tmp/dir/link_a",
        UtimeSpec::Set(1_700_000_000_000_000_111),
        UtimeSpec::Set(1_700_000_000_000_000_222),
        true,
    )
    .unwrap();
    let st_before = vfs.stat(&thread, fs_ctx, b"/tmp/dir/link_a").unwrap();
    assert_eq!(st_before.nlink, 2);

    // Symlink in `/shm`.
    vfs.symlink(&thread, fs_ctx, b"/tmp/dir/link_a", b"/shm/sym_a")
        .unwrap();

    // Unlinked-but-open regular file in `/tmp`.
    let fd_unlinked = vfs
        .open(
            &thread,
            fs_ctx,
            &fds,
            b"/tmp/ephemeral.bin",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o600,
        )
        .unwrap();
    vfs.write(&thread, &fds, fd_unlinked, b"ghost-payload-12345")
        .unwrap();
    vfs.lseek(&thread, &fds, fd_unlinked, SeekFrom::Start(6))
        .unwrap();
    vfs.unlink(&thread, fs_ctx, b"/tmp/ephemeral.bin").unwrap();
    assert_eq!(vfs.fstat(&thread, &fds, fd_unlinked).unwrap().nlink, 0);

    // Also open `/dev/null` to verify standard char device round-trip.
    let fd_null = vfs
        .open(&thread, fs_ctx, &fds, b"/dev/null", OpenFlags::RDWR, 0)
        .unwrap();

    // Capture -> encode -> decode -> restore into a fresh Vfs.
    assert_eq!(held_lock_count(), 0);
    let snap = VfsSnapshot::capture(&vfs, &thread, &[(1, fs_ctx)], &[(1, &fds)]).unwrap();
    let encoded = snap.encode();
    assert_eq!(&encoded[..8], &VFS_SNAPSHOT_MAGIC);
    assert_eq!(
        u32::from_le_bytes(encoded[8..12].try_into().unwrap()),
        VFS_SNAPSHOT_VERSION
    );
    let decoded = VfsSnapshot::decode(&encoded).unwrap();
    assert_eq!(snap, decoded);

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    assert_eq!(held_lock_count(), 0);

    let ctx2 = restored.fs_contexts[&1];
    let fds2 = &restored.fd_tables[&1];

    // Verify metadata, timestamps, uid/gid, and hard link nlink == 2.
    let st_a = vfs2.stat(&thread2, ctx2, b"/tmp/dir/link_a").unwrap();
    let st_b = vfs2.stat(&thread2, ctx2, b"/tmp/dir/link_b").unwrap();
    assert_eq!(st_a.ino, st_b.ino);
    assert_eq!(st_a.nlink, 2);
    assert_eq!(st_a.mode & 0o7777, 0o644);
    assert_eq!(st_a.uid, 1000);
    assert_eq!(st_a.gid, 1001);
    assert_eq!(st_a.atime_ns, 1_700_000_000_000_000_111);
    assert_eq!(st_a.mtime_ns, 1_700_000_000_000_000_222);

    // Mutate via link A, verify immediately visible through link B!
    let wfd = vfs2
        .open(
            &thread2,
            ctx2,
            fds2,
            b"/tmp/dir/link_a",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    vfs2.write(&thread2, fds2, wfd, b"+mutated").unwrap();
    vfs2.close(&thread2, fds2, wfd).unwrap();

    let rfd = vfs2
        .open(
            &thread2,
            ctx2,
            fds2,
            b"/tmp/dir/link_b",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        read_all_fd(&vfs2, &thread2, fds2, rfd),
        b"initial-hardlink-data+mutated"
    );
    vfs2.close(&thread2, fds2, rfd).unwrap();

    // Verify symlink target and resolution.
    assert_eq!(
        vfs2.readlink(&thread2, ctx2, b"/shm/sym_a").unwrap(),
        b"/tmp/dir/link_a"
    );

    // Verify unlinked-but-open regular file: nlink == 0, offset preserved at 6, freed on close.
    assert_eq!(
        vfs2.stat(&thread2, ctx2, b"/tmp/ephemeral.bin")
            .unwrap_err(),
        Errno::ENOENT
    );
    let st_u = vfs2.fstat(&thread2, fds2, fd_unlinked).unwrap();
    assert_eq!(st_u.nlink, 0);
    assert_eq!(st_u.size, b"ghost-payload-12345".len() as u64);
    assert_eq!(
        read_all_fd(&vfs2, &thread2, fds2, fd_unlinked),
        b"payload-12345"
    );
    vfs2.lseek(&thread2, fds2, fd_unlinked, SeekFrom::Start(0))
        .unwrap();
    assert_eq!(
        read_all_fd(&vfs2, &thread2, fds2, fd_unlinked),
        b"ghost-payload-12345"
    );
    vfs2.close(&thread2, fds2, fd_unlinked).unwrap();

    // Verify `/dev/null` FD works after restore.
    assert_eq!(vfs2.write(&thread2, fds2, fd_null, b"discard").unwrap(), 7);
    let mut b = [0u8; 16];
    assert_eq!(vfs2.read(&thread2, fds2, fd_null, &mut b).unwrap(), 0);

    // Cleanup.
    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, ctx2);
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, fs_ctx);
}

// ---------------------------------------------------------------------------
// Test 2: F3 FileContent-backed paged TmpFs file round-trip + zero leaked frames
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_f3_paged_tmpfs_file_roundtrip_zero_frame_leaks() {
    ensure_host();
    let q1 = QuiescenceDomain::new();
    let pool1 = Arc::new(ExtentPool::new());
    let host1 = StandaloneFileContentHost::new(Arc::clone(&pool1));
    let vfs1 =
        Vfs::with_content_host(Arc::new(TaskTables::new(Arc::clone(&q1)).unwrap()), host1).unwrap();
    let thread1 = q1.register();

    let root1 = TmpFs::new(
        Arc::clone(&q1),
        &thread1,
        TmpFsConfig::default(),
        Arc::clone(vfs1.mem_store()),
    )
    .unwrap();
    vfs1.mount_root(&thread1, root1.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx1 = vfs1.create_root_fs_context(&thread1, 0).unwrap();
    let fds1 = FdTable::with_default_limit();

    // Create a multi-page file with holes/offsets and promote it to F3 FileContent.
    let fd = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/paged.dat",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    let head = b"PAGE0-HEADER-BYTES";
    let tail_off = (3 * PAGE_SIZE + 17) as u64;
    let tail = b"PAGE3-TAIL-AFTER-HOLE";
    vfs1.pwrite(&thread1, &fds1, fd, 0, head).unwrap();
    vfs1.pwrite(&thread1, &fds1, fd, tail_off, tail).unwrap();

    // Promote to F3 FileContent (as mmap would).
    let fc = vfs1.file_content_for_fd(&thread1, &fds1, fd).unwrap();
    assert!(fc.is_some());
    assert!(vfs1.mem_store().ever_paged());
    assert!(pool1.live_frames() > 0);

    // Mutate one byte on page 2 after promotion to exercise paged writes too.
    let mid_off = (2 * PAGE_SIZE + 5) as u64;
    vfs1.pwrite(&thread1, &fds1, fd, mid_off, b"MID!").unwrap();

    let expected_len = tail_off as usize + tail.len();
    let mut expected = vec![0u8; expected_len];
    expected[..head.len()].copy_from_slice(head);
    expected[mid_off as usize..mid_off as usize + 4].copy_from_slice(b"MID!");
    expected[tail_off as usize..tail_off as usize + tail.len()].copy_from_slice(tail);

    // Capture -> encode -> decode -> restore into fresh Vfs + fresh ExtentPool.
    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    let wire = snap.encode();
    let decoded = VfsSnapshot::decode(&wire).unwrap();

    let q2 = QuiescenceDomain::new();
    let pool2 = Arc::new(ExtentPool::new());
    let host2 = StandaloneFileContentHost::new(Arc::clone(&pool2));
    let vfs2 =
        Vfs::with_content_host(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap()), host2).unwrap();
    let thread2 = q2.register();
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    let ctx2 = restored.fs_contexts[&1];
    let fds2 = &restored.fd_tables[&1];

    // Restored file should be promoted to paged F3 FileContent and byte-exact.
    assert!(vfs2.mem_store().ever_paged());
    assert!(pool2.live_frames() > 0);

    let got = read_all_fd(&vfs2, &thread2, fds2, fd);
    assert_eq!(got.len(), expected.len());
    assert_eq!(got, expected);

    // Teardown both Vfs instances and verify ZERO leaked frames in both ExtentPools.
    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    vfs1.release_file_contents(&thread1);
    assert_eq!(pool1.live_frames(), 0, "source ExtentPool leaked frames");

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, ctx2);
    vfs2.release_file_contents(&thread2);
    assert_eq!(pool2.live_frames(), 0, "restored ExtentPool leaked frames");
}

// ---------------------------------------------------------------------------
// Test 3: Multi-process FsContext (cwd, umask) + shared OpenFileDescription
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_multi_process_fs_context_and_shared_ofd() {
    let (vfs, thread, ctx_a) = new_vfs_with_root_tmpfs();
    vfs.mkdir(&thread, ctx_a, b"/work", 0o755).unwrap();
    vfs.mkdir(&thread, ctx_a, b"/work/a", 0o755).unwrap();
    vfs.mkdir(&thread, ctx_a, b"/work/b", 0o755).unwrap();

    // Process A: cwd = /work/a, umask = 0o027
    vfs.chdir(&thread, ctx_a, b"/work/a").unwrap();
    vfs.fs_contexts().set_umask(ctx_a, 0o027).unwrap();

    // Process B: cloned FsContext, cwd = /work/b, umask = 0o077
    let ctx_b = vfs
        .fs_contexts()
        .clone_context(&thread, vfs.mounts(), ctx_a)
        .unwrap();
    vfs.chdir(&thread, ctx_b, b"/work/b").unwrap();
    vfs.fs_contexts().set_umask(ctx_b, 0o077).unwrap();

    let fds_a = FdTable::with_default_limit();
    let fd_shared = vfs
        .open(
            &thread,
            ctx_a,
            &fds_a,
            b"/work/shared.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o666,
        )
        .unwrap();
    vfs.write(&thread, &fds_a, fd_shared, b"0123456789ABCDEF")
        .unwrap();
    vfs.lseek(&thread, &fds_a, fd_shared, SeekFrom::Start(4))
        .unwrap();

    // dup inside proc A with FD_CLOEXEC set ONLY on the dup'd FD!
    let fd_dup = vfs.dup(&thread, &fds_a, fd_shared).unwrap();
    fds_a.set_fd_flags(fd_dup, FD_CLOEXEC).unwrap();
    assert_eq!(fds_a.get_fd_flags(fd_shared).unwrap(), 0);
    assert_eq!(fds_a.get_fd_flags(fd_dup).unwrap(), FD_CLOEXEC);

    // Simulated fork(): clone FdTable for proc B sharing the same OpenFileDescription!
    let fds_b = vfs.clone_fd_table(&thread, &fds_a).unwrap();
    // Clear FD_CLOEXEC on proc B's fd_dup to prove per-FD independence across tables too.
    fds_b.set_fd_flags(fd_dup, 0).unwrap();

    // Capture both processes -> encode -> decode -> restore.
    let snap = VfsSnapshot::capture(
        &vfs,
        &thread,
        &[(10, ctx_a), (20, ctx_b)],
        &[(10, &fds_a), (20, &fds_b)],
    )
    .unwrap();
    assert_eq!(snap.open_files.len(), 1, "shared OFD must be deduplicated");
    let wire = snap.encode();
    let decoded = VfsSnapshot::decode(&wire).unwrap();

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    let restored = decoded.restore(&vfs2, &thread2).unwrap();

    let ctx_a2 = restored.fs_contexts[&10];
    let ctx_b2 = restored.fs_contexts[&20];
    let fds_a2 = &restored.fd_tables[&10];
    let fds_b2 = &restored.fd_tables[&20];

    // Check umasks and cwds via relative file creation.
    assert_eq!(vfs2.fs_contexts().umask(ctx_a2).unwrap(), 0o027);
    assert_eq!(vfs2.fs_contexts().umask(ctx_b2).unwrap(), 0o077);
    let fa_rel = vfs2
        .open(
            &thread2,
            ctx_a2,
            fds_a2,
            b"from_a",
            OpenFlags::WRONLY | OpenFlags::CREAT,
            0o666,
        )
        .unwrap();
    vfs2.close(&thread2, fds_a2, fa_rel).unwrap();
    assert_eq!(
        vfs2.stat(&thread2, ctx_a2, b"/work/a/from_a").unwrap().mode & 0o777,
        0o640
    );

    let fb_rel = vfs2
        .open(
            &thread2,
            ctx_b2,
            fds_b2,
            b"from_b",
            OpenFlags::WRONLY | OpenFlags::CREAT,
            0o666,
        )
        .unwrap();
    vfs2.close(&thread2, fds_b2, fb_rel).unwrap();
    assert_eq!(
        vfs2.stat(&thread2, ctx_b2, b"/work/b/from_b").unwrap().mode & 0o777,
        0o600
    );

    // Check per-FD FD_CLOEXEC preservation.
    assert_eq!(fds_a2.get_fd_flags(fd_shared).unwrap(), 0);
    assert_eq!(fds_a2.get_fd_flags(fd_dup).unwrap(), FD_CLOEXEC);
    assert_eq!(fds_b2.get_fd_flags(fd_shared).unwrap(), 0);
    assert_eq!(fds_b2.get_fd_flags(fd_dup).unwrap(), 0);

    // Check shared offset across proc A (fd_shared), proc A (fd_dup), and proc B (fd_shared):
    // Initial offset was 4 -> reading 4 bytes on proc A yields "4567" and advances offset to 8.
    let mut buf = [0u8; 4];
    assert_eq!(vfs2.read(&thread2, fds_a2, fd_shared, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"4567");

    // Reading 4 bytes on proc B's FD sees the advanced offset (8) -> "89AB", advancing to 12.
    assert_eq!(vfs2.read(&thread2, fds_b2, fd_shared, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"89AB");

    // Reading 4 bytes on proc A's dup'd FD sees offset 12 -> "CDEF".
    assert_eq!(vfs2.read(&thread2, fds_a2, fd_dup, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"CDEF");

    vfs2.close_all_fds(&thread2, fds_a2);
    vfs2.close_all_fds(&thread2, fds_b2);
    vfs2.unpin_fs_context(&thread2, ctx_a2);
    vfs2.unpin_fs_context(&thread2, ctx_b2);

    vfs.close_all_fds(&thread, &fds_a);
    vfs.close_all_fds(&thread, &fds_b);
    vfs.unpin_fs_context(&thread, ctx_a);
    vfs.unpin_fs_context(&thread, ctx_b);
}

/// An eventfd or an epoll instance has one open file description, whose release destroys
/// it: a snapshot in which two descriptions name the same one is refused. One description
/// in two descriptor slots is the ordinary `dup` and is accepted.
#[test]
fn m3_vfs_snapshot_refuses_two_descriptions_of_one_eventfd_or_epoll() {
    let (vfs, thread, ctx) = new_vfs_with_root_tmpfs();
    let fds = FdTable::with_default_limit();
    vfs.create_eventfd(&thread, &fds, 7, EFD_NONBLOCK).unwrap();
    vfs.epoll_create1(&thread, &fds, 0).unwrap();
    let snap = VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap();

    let second_slot = |snap: &mut VfsSnapshot, ofd_id: u32| {
        let mut slot = snap.fd_tables[0].entries[0].clone();
        slot.fd = 100;
        slot.ofd_id = ofd_id;
        snap.fd_tables[0].entries.push(slot);
    };
    let check = |name: &str, is_kind: fn(&OpenFileTarget) -> bool| {
        let ofd_id = snap
            .open_files
            .iter()
            .position(|ofd| is_kind(&ofd.target))
            .unwrap();

        let mut duped = snap.clone();
        second_slot(&mut duped, ofd_id as u32);
        VfsSnapshot::decode(&duped.encode()).unwrap();

        let mut twice = snap.clone();
        twice.open_files.push(snap.open_files[ofd_id].clone());
        second_slot(&mut twice, snap.open_files.len() as u32);
        match VfsSnapshot::decode(&twice.encode()) {
            Err(VfsSnapshotError::Corrupt(msg)) => {
                assert!(msg.contains(&format!("duplicate {name} OFD")), "{msg}")
            }
            other => panic!("{name}: {other:?}"),
        }
    };
    check("eventfd", |t| matches!(t, OpenFileTarget::EventFd { .. }));
    check("epoll", |t| matches!(t, OpenFileTarget::Epoll { .. }));
}

// ---------------------------------------------------------------------------
// Test 4: IPC round-trip (anonymous pipe, named FIFO, EventFd, Epoll)
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_ipc_pipe_fifo_eventfd_epoll_roundtrip() {
    let (vfs, thread, ctx) = new_vfs_with_root_tmpfs();
    let fds = FdTable::with_default_limit();

    // 1. Anonymous pipe with O_NONBLOCK, custom capacity, and wrapped ring-buffer bytes.
    let (rfd, wfd) = vfs.create_pipe(&thread, &fds, O_NONBLOCK).unwrap();
    let new_cap = vfs.pipe_set_size(&thread, &fds, wfd, 16 * 1024).unwrap();
    // Advance ring head partway so unread bytes wrap around the circular buffer.
    let pad = vec![b'x'; 12 * 1024];
    vfs.write(&thread, &fds, wfd, &pad).unwrap();
    let mut drain = vec![0u8; 12 * 1024];
    vfs.read(&thread, &fds, rfd, &mut drain).unwrap();
    let wrapped_msg: Vec<u8> = (0..6000).map(|i| (i % 251) as u8).collect();
    vfs.write(&thread, &fds, wfd, &wrapped_msg).unwrap();

    // 2. Named FIFO on root TmpFs with unread bytes.
    vfs.mknod(&thread, ctx, b"/myfifo", S_IFIFO | 0o600, 0)
        .unwrap();
    let fifo_r = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/myfifo",
            OpenFlags::RDONLY | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let fifo_w = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/myfifo",
            OpenFlags::WRONLY | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    vfs.write(&thread, &fds, fifo_w, b"fifo-bytes-ok").unwrap();

    // 3. EventFd with 64-bit counter (> u32::MAX) + EFD_SEMAPHORE | EFD_NONBLOCK.
    let efd = vfs
        .create_eventfd(&thread, &fds, 5, EFD_SEMAPHORE | EFD_NONBLOCK)
        .unwrap();
    let big_add: u64 = (1u64 << 33) + 7;
    vfs.write(&thread, &fds, efd, &big_add.to_le_bytes())
        .unwrap();

    // 4. Epoll watching anonymous pipe read end and EventFd.
    let epfd = vfs.epoll_create1(&thread, &fds, 0).unwrap();
    vfs.epoll_ctl(
        &thread,
        &fds,
        epfd,
        EPOLL_CTL_ADD,
        rfd,
        Some(EpollEvent {
            events: EPOLLIN,
            data: 0x1111_2222,
        }),
    )
    .unwrap();
    vfs.epoll_ctl(
        &thread,
        &fds,
        epfd,
        EPOLL_CTL_ADD,
        efd,
        Some(EpollEvent {
            events: EPOLLIN,
            data: 0x3333_4444,
        }),
    )
    .unwrap();

    // Capture -> encode -> decode -> restore into fresh Vfs.
    let snap = VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap();
    let wire = snap.encode();
    let decoded = VfsSnapshot::decode(&wire).unwrap();

    let q2 = QuiescenceDomain::new();
    let tasks2 = Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap());
    let vfs2 = Vfs::with_tasks(Arc::clone(&tasks2)).unwrap();
    let mut thread2 = q2.register();
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    let ctx2 = restored.fs_contexts[&1];
    let fds2 = &restored.fd_tables[&1];

    // Spawn a dummy task owner for epoll_wait with immediate deadline.
    let spawned = tasks2
        .spawn_init_process(&thread2, TaskHandleSet::default())
        .unwrap();
    let mut events = [EpollEvent::default(); 4];
    let outcome = vfs2
        .epoll_wait(
            fds2,
            epfd,
            &mut events,
            Some(Deadline::new(ClockId::Monotonic, 0)),
            &spawned.owner,
            &mut thread2,
        )
        .unwrap();
    assert_eq!(outcome, EpollWaitOutcome::Ready(2));
    let mut got_data: Vec<u64> = events[..2].iter().map(|e| e.data).collect();
    got_data.sort_unstable();
    assert_eq!(got_data, vec![0x1111_2222, 0x3333_4444]);

    // Verify anonymous pipe capacity, exact wrapped unread bytes, further writes, and EOF on close.
    assert_eq!(vfs2.pipe_get_size(&thread2, fds2, rfd).unwrap(), new_cap);
    let mut got_pipe = vec![0u8; wrapped_msg.len()];
    assert_eq!(
        vfs2.read(&thread2, fds2, rfd, &mut got_pipe).unwrap(),
        wrapped_msg.len()
    );
    assert_eq!(got_pipe, wrapped_msg);
    // Empty nonblock pipe -> EAGAIN.
    let mut one = [0u8; 8];
    assert_eq!(
        vfs2.read(&thread2, fds2, rfd, &mut one).unwrap_err(),
        Errno::EAGAIN
    );
    // Write more bytes, read them back, close writer -> EOF.
    vfs2.write(&thread2, fds2, wfd, b"after-restore").unwrap();
    let mut more = [0u8; 32];
    let n = vfs2.read(&thread2, fds2, rfd, &mut more).unwrap();
    assert_eq!(&more[..n], b"after-restore");
    vfs2.close(&thread2, fds2, wfd).unwrap();
    assert_eq!(vfs2.read(&thread2, fds2, rfd, &mut more).unwrap(), 0);

    // Verify named FIFO unread bytes.
    let mut fbuf = [0u8; 32];
    let fn_bytes = vfs2.read(&thread2, fds2, fifo_r, &mut fbuf).unwrap();
    assert_eq!(&fbuf[..fn_bytes], b"fifo-bytes-ok");

    // Verify EventFd 64-bit counter + semaphore semantics.
    let mut ebuf = [0u8; 8];
    assert_eq!(vfs2.read(&thread2, fds2, efd, &mut ebuf).unwrap(), 8);
    assert_eq!(u64::from_le_bytes(ebuf), 1);
    assert_eq!(vfs2.read(&thread2, fds2, efd, &mut ebuf).unwrap(), 8);
    assert_eq!(u64::from_le_bytes(ebuf), 1);
    // Remaining counter should be 5 + big_add - 2.
    let efd_id = {
        let pin = thread2.pin();
        let pf = fds2.get_and_pin(&thread2, vfs2.file_table(), efd).unwrap();
        let id = vfs2
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        vfs2.unpin_file(&thread2, pf);
        id
    };
    assert_eq!(
        vfs2.eventfd_store().get(efd_id).unwrap().counter(),
        5 + big_add - 2
    );

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, ctx2);
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// Test 5: Fail-closed UnsupportedFileKind & Corrupt RVFS0001 buffers
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_fail_closed_unsupported_and_corrupt_buffers() {
    let (vfs, thread, ctx) = new_vfs_with_root_tmpfs();
    let fds = FdTable::with_default_limit();

    // Install an unsupported FileKind (UNIX_SOCKET) into the FdTable.
    let sock_fd = vfs
        .create_anon_fd(&thread, &fds, FileKind::UNIX_SOCKET, OpenFlags::RDWR, 99, 0)
        .unwrap();

    let err = VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap_err();
    match err {
        VfsSnapshotError::UnsupportedFileKind { kind, fd, .. } => {
            assert_eq!(kind, FileKind::UNIX_SOCKET);
            assert_eq!(fd, Some(sock_fd));
        }
        other => panic!("expected UnsupportedFileKind, got {other:?}"),
    }
    vfs.close(&thread, &fds, sock_fd).unwrap();

    // Build a valid encoded snapshot for truncation/corruption fuzzing.
    let fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/hello",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.write(&thread, &fds, fd, b"hello world").unwrap();
    let snap = VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap();
    let valid = snap.encode();

    // 1. Every truncated prefix must return Err(Corrupt) without panicking.
    for len in 0..valid.len() {
        assert!(
            matches!(
                VfsSnapshot::decode(&valid[..len]),
                Err(VfsSnapshotError::Corrupt(_))
            ),
            "prefix len {len} should fail as Corrupt"
        );
    }

    // 2. Trailing garbage bytes must return Err(Corrupt).
    let mut with_trailing = valid.clone();
    with_trailing.push(0xFF);
    assert!(matches!(
        VfsSnapshot::decode(&with_trailing),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 3. Bad magic & bad version must return Err(Corrupt).
    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 0xFF;
    assert!(matches!(
        VfsSnapshot::decode(&bad_magic),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    for old in [1u32, 2u32] {
        let mut old_ver = valid.clone();
        old_ver[8..12].copy_from_slice(&old.to_le_bytes());
        match VfsSnapshot::decode(&old_ver) {
            Err(VfsSnapshotError::Corrupt(msg)) => {
                assert!(
                    msg.contains(&format!("unsupported RVFS snapshot version {old}")),
                    "unexpected version error: {msg}"
                );
            }
            other => panic!("expected Corrupt for version {old}, got {other:?}"),
        }
    }

    let mut bad_ver = valid.clone();
    bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        VfsSnapshot::decode(&bad_ver),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 4. Oversized count in header must return Err(Corrupt) without OOM/panic.
    let mut huge_count = Vec::new();
    huge_count.extend_from_slice(&VFS_SNAPSHOT_MAGIC);
    huge_count.extend_from_slice(&VFS_SNAPSHOT_VERSION.to_le_bytes());
    huge_count.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        VfsSnapshot::decode(&huge_count),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// Helpers for constructing synthetic VfsSnapshot test cases
// ---------------------------------------------------------------------------

fn synth_dir_inode(ino: u64, children: Vec<DirChildSnapshot>) -> InodeSnapshot {
    InodeSnapshot {
        ino,
        mode: S_IFDIR | 0o755,
        uid: 0,
        gid: 0,
        rdev: 0,
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        payload: InodePayload::Directory { children },
    }
}

fn synth_reg_inode(ino: u64, data: Vec<u8>) -> InodeSnapshot {
    InodeSnapshot {
        ino,
        mode: S_IFREG | 0o644,
        uid: 0,
        gid: 0,
        rdev: 0,
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        payload: InodePayload::Regular { data, paged: false },
    }
}

fn synth_fifo_inode(ino: u64) -> InodeSnapshot {
    InodeSnapshot {
        ino,
        mode: S_IFIFO | 0o600,
        uid: 0,
        gid: 0,
        rdev: 0,
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        payload: InodePayload::Fifo,
    }
}

fn synth_snapshot_with_inodes(inodes: Vec<InodeSnapshot>) -> VfsSnapshot {
    VfsSnapshot {
        mounts: vec![MountSnapshot {
            mountpoint: "/".to_owned(),
            fs_kind: MountFsKind::TmpFs,
            mount_flags: 0,
            max_bytes: None,
            max_inodes: None,
            root_ino: 1,
            inodes,
        }],
        fs_contexts: Vec::new(),
        pipes: Vec::new(),
        eventfds: Vec::new(),
        epolls: Vec::new(),
        pty_next_id: 1,
        ptys: Vec::new(),
        open_files: Vec::new(),
        fd_tables: Vec::new(),
        mount_devs: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Test 6: Directory cycle & hard-linked directory rejection
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_rejects_dir_cycles_and_hardlinked_dirs() {
    // 1. Disconnected 2-node directory cycle: dir(2) -> dir(3) -> dir(2), unreachable from root(1).
    let disconnected_cycle = synth_snapshot_with_inodes(vec![
        synth_dir_inode(1, vec![]),
        synth_dir_inode(
            2,
            vec![DirChildSnapshot {
                name: b"b".to_vec(),
                ino: 3,
            }],
        ),
        synth_dir_inode(
            3,
            vec![DirChildSnapshot {
                name: b"a".to_vec(),
                ino: 2,
            }],
        ),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&disconnected_cycle.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 2. Reachable directory cycle back to root: root(1) -> dir(2) -> root(1).
    let root_cycle = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"sub".to_vec(),
                ino: 2,
            }],
        ),
        synth_dir_inode(
            2,
            vec![DirChildSnapshot {
                name: b"back".to_vec(),
                ino: 1,
            }],
        ),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&root_cycle.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 3. Self-loop directory: root(1) -> dir(2) -> dir(2).
    let self_loop = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"sub".to_vec(),
                ino: 2,
            }],
        ),
        synth_dir_inode(
            2,
            vec![DirChildSnapshot {
                name: b"self".to_vec(),
                ino: 2,
            }],
        ),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&self_loop.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 4. Hard-linked directory: root(1) has two entries ("a", "b") targeting dir(2).
    let hardlinked_dir = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![
                DirChildSnapshot {
                    name: b"a".to_vec(),
                    ino: 2,
                },
                DirChildSnapshot {
                    name: b"b".to_vec(),
                    ino: 2,
                },
            ],
        ),
        synth_dir_inode(2, vec![]),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&hardlinked_dir.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 5. Non-empty unreachable (unlinked) directory must be rejected.
    let nonempty_orphan_dir = synth_snapshot_with_inodes(vec![
        synth_dir_inode(1, vec![]),
        synth_dir_inode(
            2,
            vec![DirChildSnapshot {
                name: b"file".to_vec(),
                ino: 3,
            }],
        ),
        synth_reg_inode(3, b"x".to_vec()),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&nonempty_orphan_dir.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 6. Dirent name containing NUL byte must be rejected.
    let nul_name = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"bad\0name".to_vec(),
                ino: 2,
            }],
        ),
        synth_reg_inode(2, vec![]),
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&nul_name.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));
}

// ---------------------------------------------------------------------------
// Test 7: Unlinked-but-open directory round-trip
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_unlinked_open_directory_roundtrip() {
    let (vfs, thread, ctx) = new_vfs_with_root_tmpfs();
    let fds = FdTable::with_default_limit();

    vfs.mkdir(&thread, ctx, b"/ghost_dir", 0o700).unwrap();
    let dir_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/ghost_dir",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    vfs.rmdir(&thread, ctx, b"/ghost_dir").unwrap();
    assert_eq!(
        vfs.stat(&thread, ctx, b"/ghost_dir").unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(vfs.fstat(&thread, &fds, dir_fd).unwrap().nlink, 0);

    // Capture -> encode -> decode -> restore into a fresh Vfs.
    let snap = VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap();
    let wire = snap.encode();
    let decoded = VfsSnapshot::decode(&wire).unwrap();

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    assert_eq!(held_lock_count(), 0);

    let ctx2 = restored.fs_contexts[&1];
    let fds2 = &restored.fd_tables[&1];

    // `/ghost_dir` must still be ENOENT and NO `.__rvfs_unlinked_*` entry may remain in `/`.
    assert_eq!(
        vfs2.stat(&thread2, ctx2, b"/ghost_dir").unwrap_err(),
        Errno::ENOENT
    );
    let root_fd = vfs2
        .open(
            &thread2,
            ctx2,
            fds2,
            b"/",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let entries = vfs2.readdir(&thread2, fds2, root_fd, 64).unwrap();
    for ent in &entries {
        assert!(
            !ent.name.starts_with(b".__rvfs_unlinked_"),
            "leaked temporary entry {:?} in root directory",
            String::from_utf8_lossy(&ent.name)
        );
    }
    vfs2.close(&thread2, fds2, root_fd).unwrap();

    // Restored unlinked directory FD remains valid with nlink == 0 and S_IFDIR mode.
    let st = vfs2.fstat(&thread2, fds2, dir_fd).unwrap();
    assert_eq!(st.nlink, 0);
    assert_eq!(st.mode & S_IFMT, S_IFDIR);
    assert_eq!(st.mode & 0o777, 0o700);

    // Closing cleans up cleanly with zero locks held.
    vfs2.close(&thread2, fds2, dir_fd).unwrap();
    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, ctx2);
    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
    assert_eq!(held_lock_count(), 0);
}

// ---------------------------------------------------------------------------
// Test 8: Cross-store type confusion rejection in VfsSnapshot::validate()
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_rejects_cross_store_type_confusion() {
    // 1. MountInode targeting a regular file with FileKind::PIPE / FileKind::EPOLL.
    for bad_kind in [
        FileKind::PIPE,
        FileKind::EPOLL,
        FileKind::EVENTFD,
        FileKind::UNIX_SOCKET,
        FileKind::DIRECTORY,
    ] {
        let mut snap = synth_snapshot_with_inodes(vec![
            synth_dir_inode(
                1,
                vec![DirChildSnapshot {
                    name: b"f".to_vec(),
                    ino: 2,
                }],
            ),
            synth_reg_inode(2, b"abc".to_vec()),
        ]);
        snap.open_files.push(OpenFileSnapshot {
            status_flags: 0,
            offset: 0,
            target: OpenFileTarget::MountInode {
                mount_idx: 0,
                ino: 2,
                file_kind: bad_kind.raw(),
            },
        });
        assert!(
            matches!(
                VfsSnapshot::decode(&snap.encode()),
                Err(VfsSnapshotError::Corrupt(_))
            ),
            "MountInode with mismatched FileKind {:?} must fail validation",
            bad_kind
        );
    }

    // 2. InodeSnapshot with mismatched mode & S_IFMT vs InodePayload.
    let bad_mode_special = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"s".to_vec(),
                ino: 2,
            }],
        ),
        InodeSnapshot {
            ino: 2,
            mode: S_IFREG | 0o644, // mismatches InodePayload::Special
            uid: 0,
            gid: 0,
            rdev: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            payload: InodePayload::Special,
        },
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&bad_mode_special.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    let bad_mode_reg = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"r".to_vec(),
                ino: 2,
            }],
        ),
        InodeSnapshot {
            ino: 2,
            mode: S_IFDIR | 0o755, // mismatches InodePayload::Regular
            uid: 0,
            gid: 0,
            rdev: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            payload: InodePayload::Regular {
                data: vec![],
                paged: false,
            },
        },
    ]);
    assert!(matches!(
        VfsSnapshot::decode(&bad_mode_reg.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 3. Invalid Pipe backend_aux end tag (3 > PIPE_END_BOTH).
    let mut bad_pipe_aux = synth_snapshot_with_inodes(vec![synth_dir_inode(1, vec![])]);
    bad_pipe_aux.pipes.push(PipeSnapshot {
        capacity: 4096,
        data: vec![],
        fifo_target: None,
        r_counter: 1,
        w_counter: 1,
    });
    bad_pipe_aux.open_files.push(OpenFileSnapshot {
        status_flags: 0,
        offset: 0,
        target: OpenFileTarget::Pipe {
            pipe_idx: 0,
            backend_aux: 3, // invalid end tag
            fifo_mount_inode: None,
        },
    });
    assert!(matches!(
        VfsSnapshot::decode(&bad_pipe_aux.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // 4. Duplicate PipeSnapshot.fifo_target across two pipes.
    let mut dup_fifo = synth_snapshot_with_inodes(vec![
        synth_dir_inode(
            1,
            vec![DirChildSnapshot {
                name: b"p".to_vec(),
                ino: 2,
            }],
        ),
        synth_fifo_inode(2),
    ]);
    dup_fifo.pipes.push(PipeSnapshot {
        capacity: 4096,
        data: vec![],
        fifo_target: Some((0, 2)),
        r_counter: 1,
        w_counter: 1,
    });
    dup_fifo.pipes.push(PipeSnapshot {
        capacity: 4096,
        data: vec![],
        fifo_target: Some((0, 2)),
        r_counter: 1,
        w_counter: 1,
    });
    assert!(matches!(
        VfsSnapshot::decode(&dup_fifo.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));
}

// ---------------------------------------------------------------------------
// Test 9: Mid-restore failure rollback with zero F3 frame leaks
// ---------------------------------------------------------------------------

#[test]
fn m3_vfs_snapshot_mid_restore_failure_rolls_back_zero_f3_frame_leaks() {
    ensure_host();
    let q1 = QuiescenceDomain::new();
    let pool1 = Arc::new(ExtentPool::new());
    let host1 = StandaloneFileContentHost::new(Arc::clone(&pool1));
    let vfs1 =
        Vfs::with_content_host(Arc::new(TaskTables::new(Arc::clone(&q1)).unwrap()), host1).unwrap();
    let thread1 = q1.register();

    let root1 = TmpFs::new(
        Arc::clone(&q1),
        &thread1,
        TmpFsConfig::default(),
        Arc::clone(vfs1.mem_store()),
    )
    .unwrap();
    vfs1.mount_root(&thread1, root1.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx1 = vfs1.create_root_fs_context(&thread1, 0).unwrap();
    let fds1 = FdTable::with_default_limit();

    // Create an F3 FileContent-backed paged file + live pipe + eventfd + epoll.
    let fd = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/paged_rollback.dat",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    vfs1.pwrite(&thread1, &fds1, fd, 0, b"FRAME-0-DATA")
        .unwrap();
    vfs1.pwrite(&thread1, &fds1, fd, (2 * PAGE_SIZE) as u64, b"FRAME-2-DATA")
        .unwrap();
    assert!(
        vfs1.file_content_for_fd(&thread1, &fds1, fd)
            .unwrap()
            .is_some()
    );
    assert!(pool1.live_frames() > 0);

    let (rfd, wfd) = vfs1.create_pipe(&thread1, &fds1, O_NONBLOCK).unwrap();
    vfs1.write(&thread1, &fds1, wfd, b"in-flight").unwrap();
    let _efd = vfs1
        .create_eventfd(&thread1, &fds1, 7, EFD_NONBLOCK)
        .unwrap();
    let epfd = vfs1.epoll_create1(&thread1, &fds1, 0).unwrap();
    vfs1.epoll_ctl(
        &thread1,
        &fds1,
        epfd,
        EPOLL_CTL_ADD,
        rfd,
        Some(EpollEvent {
            events: EPOLLIN,
            data: 42,
        }),
    )
    .unwrap();

    let base_snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();

    // Failure Case A: Fails in step 10 (FsContext lookup of missing cwd_path) AFTER
    // mount 0 (F3 paged file), pipes, eventfds, epolls, OFDs, and FdTables are restored.
    {
        let mut snap_fail_ctx = base_snap.clone();
        snap_fail_ctx.fs_contexts[0].cwd_path = "/nonexistent_dir_triggers_rollback".to_owned();

        let q2 = QuiescenceDomain::new();
        let pool2 = Arc::new(ExtentPool::new());
        let host2 = StandaloneFileContentHost::new(Arc::clone(&pool2));
        let vfs2 =
            Vfs::with_content_host(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap()), host2)
                .unwrap();
        let thread2 = q2.register();

        let err = snap_fail_ctx.restore(&vfs2, &thread2);
        assert!(
            err.is_err(),
            "expected mid-restore error on missing cwd_path"
        );
        assert_eq!(held_lock_count(), 0);
        assert_eq!(
            pool2.live_frames(),
            0,
            "mid-restore FsContext failure leaked F3 ExtentPool frames"
        );
        assert_eq!(
            vfs2.pipe_store().active_count(),
            0,
            "mid-restore FsContext failure leaked PipeStore entries"
        );
    }

    // Failure Case B: Fails in step 1 (restore_mount_fs quota exceeded ENOSPC) on a second
    // mount AFTER mount 0 (F3 paged file) has already been allocated and mounted.
    {
        let mut snap_fail_quota = base_snap.clone();
        snap_fail_quota.mounts.push(MountSnapshot {
            mountpoint: "/tight".to_owned(),
            fs_kind: MountFsKind::TmpFs,
            mount_flags: 0,
            max_bytes: Some(8),
            max_inodes: Some(16),
            root_ino: 1,
            inodes: vec![
                synth_dir_inode(
                    1,
                    vec![DirChildSnapshot {
                        name: b"too_big".to_vec(),
                        ino: 2,
                    }],
                ),
                synth_reg_inode(2, vec![b'Z'; 64]),
            ],
        });

        let q3 = QuiescenceDomain::new();
        let pool3 = Arc::new(ExtentPool::new());
        let host3 = StandaloneFileContentHost::new(Arc::clone(&pool3));
        let vfs3 =
            Vfs::with_content_host(Arc::new(TaskTables::new(Arc::clone(&q3)).unwrap()), host3)
                .unwrap();
        let thread3 = q3.register();

        let err = snap_fail_quota.restore(&vfs3, &thread3).err();
        assert_eq!(
            err,
            Some(VfsSnapshotError::Errno(Errno::ENOSPC)),
            "expected ENOSPC on quota-exceeded second mount, got {err:?}"
        );
        assert_eq!(held_lock_count(), 0);
        assert_eq!(
            pool3.live_frames(),
            0,
            "mid-restore second-mount ENOSPC failure leaked F3 ExtentPool frames"
        );
    }

    // Teardown source Vfs and verify zero leaked frames there too.
    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    vfs1.release_file_contents(&thread1);
    assert_eq!(pool1.live_frames(), 0);
}

// ---------------------------------------------------------------------------
// Test 10: PTY registry round-trip, /dev/tty, epoll, hang-up, index alloc & v1 reject
// ---------------------------------------------------------------------------

fn mount_dev_and_pts(vfs: &Arc<Vfs>, thread: &RegisteredThread, ctx: Handle<FsContext>) {
    let _ = vfs.mkdir(thread, ctx, b"/dev", 0o755);
    let devfs = DevFs::new(Arc::clone(vfs.quiescence()), thread).unwrap();
    vfs.mount_at(thread, ctx, b"/dev", devfs.filesystem(), MountFlags::RDONLY)
        .unwrap();
    let devpts = DevPtsFs::new(Arc::clone(vfs.quiescence()), thread, vfs.pty_registry()).unwrap();
    vfs.mount_at(
        thread,
        ctx,
        b"/dev/pts",
        devpts.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();
}

#[test]
fn m3_vfs_snapshot_pty_full_state_roundtrip_and_v1_rejection() {
    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    mount_dev_and_pts(&vfs1, &thread1, ctx1);
    let fds1 = FdTable::with_default_limit();

    // Open and close index 0 first so the live ptys hold indices 1, 2, 3, and we
    // verify restored indices are preserved and skipped by future allocations.
    let tmp_m = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let m_a = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let m_b = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let m_closed = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let m_locked = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    vfs1.close(&thread1, &fds1, tmp_m).unwrap();

    let PtyIoctlResult::U32(idx_a) = vfs1
        .pty_ioctl(&thread1, &fds1, m_a, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    let PtyIoctlResult::U32(idx_b) = vfs1
        .pty_ioctl(&thread1, &fds1, m_b, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    let PtyIoctlResult::U32(idx_closed) = vfs1
        .pty_ioctl(&thread1, &fds1, m_closed, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    let PtyIoctlResult::U32(idx_locked) = vfs1
        .pty_ioctl(&thread1, &fds1, m_locked, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    assert_eq!((idx_a, idx_b, idx_closed, idx_locked), (1, 2, 3, 4));

    // Unlock A, B, closed; keep `m_locked` locked (`TIOCSPTLCK = 1`).
    for m in [m_a, m_b, m_closed] {
        vfs1.pty_ioctl(&thread1, &fds1, m, PtyIoctl::TiocSPtlck(false))
            .unwrap();
    }
    vfs1.pty_ioctl(&thread1, &fds1, m_locked, PtyIoctl::TiocSPtlck(true))
        .unwrap();

    // Customize `/dev/pts/1` mode and uid/gid.
    let pts_a_path = format!("/dev/pts/{idx_a}");
    vfs1.chmod(&thread1, ctx1, pts_a_path.as_bytes(), 0o600)
        .unwrap();
    vfs1.chown(
        &thread1,
        ctx1,
        pts_a_path.as_bytes(),
        Some(1000),
        Some(5),
        true,
    )
    .unwrap();

    // Open slaves for A, B, and closed.
    let s_a = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            pts_a_path.as_bytes(),
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let s_b = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            format!("/dev/pts/{idx_b}").as_bytes(),
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let s_closed = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            format!("/dev/pts/{idx_closed}").as_bytes(),
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();

    // PTY A: canonical mode, custom winsize, session + fg_pgrp, controlling tty + `/dev/tty` open,
    // completed unread line + partial canonical line, queued master output, pending signal event.
    let (pty_a_id, _) = vfs1.pty_of_fd(&thread1, &fds1, m_a).unwrap();
    vfs1.pty_registry().set_session(pty_a_id, 42, 77).unwrap();
    vfs1.set_controlling_tty(ctx1, Some(pty_a_id)).unwrap();
    let dev_tty_fd = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/tty",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let custom_ws = Winsize {
        ws_row: 43,
        ws_col: 132,
        ws_xpixel: 800,
        ws_ypixel: 600,
    };
    vfs1.pty_ioctl(&thread1, &fds1, m_a, PtyIoctl::TiocSWinsz(custom_ws))
        .unwrap();
    // Write completed line + partial line from master -> slave; echo queues on master_read_buf.
    vfs1.write(&thread1, &fds1, m_a, b"first\npart").unwrap();
    // Also queue slave -> master output.
    vfs1.write(&thread1, &fds1, s_a, b"OUT\n").unwrap();

    // PTY B: raw termios, packet mode with pending flush status, epoll watching slave.
    let mut raw_t = Termios::default();
    raw_t.c_lflag &= !(ICANON | ECHO | ISIG);
    vfs1.pty_ioctl(&thread1, &fds1, s_b, PtyIoctl::TcSets(raw_t))
        .unwrap();
    vfs1.pty_ioctl(&thread1, &fds1, m_b, PtyIoctl::TiocPkt(true))
        .unwrap();
    // Trigger TCFLSH(TCIFLUSH=0) so pkt_status carries TIOCPKT_FLUSHREAD.
    vfs1.pty_ioctl(&thread1, &fds1, s_b, PtyIoctl::TcFlush(0))
        .unwrap();
    vfs1.write(&thread1, &fds1, s_b, b"raw-out").unwrap();

    let ep_fd = vfs1.epoll_create1(&thread1, &fds1, 0).unwrap();
    vfs1.epoll_ctl(
        &thread1,
        &fds1,
        ep_fd,
        EPOLL_CTL_ADD,
        s_b,
        Some(EpollEvent {
            events: EPOLLIN,
            data: 0xBEEF,
        }),
    )
    .unwrap();

    // Close `m_closed` before snapshot so `s_closed` sees hang-up after restore.
    vfs1.close(&thread1, &fds1, m_closed).unwrap();

    // Capture, encode, decode, and verify old version 1 is rejected.
    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    let encoded = snap.encode();
    let mut v1_bytes = encoded.clone();
    v1_bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        VfsSnapshot::decode(&v1_bytes),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    let decoded = VfsSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    // Restore into a fresh VFS with `/dev` and `/dev/pts` mounted in `after_root`.
    let q2 = QuiescenceDomain::new();
    let tasks2 = Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap());
    let vfs2 = Vfs::with_tasks(Arc::clone(&tasks2)).unwrap();
    let mut thread2 = q2.register();
    let restored = decoded
        .restore_with_post_root(&vfs2, &thread2, |vfs, th| {
            let rctx = vfs.create_root_fs_context(th, 0)?;
            mount_dev_and_pts(vfs, th, rctx);
            vfs.unpin_fs_context(th, rctx);
            Ok(())
        })
        .unwrap();
    let ctx2 = restored.fs_contexts[&1];
    let fds2 = &restored.fd_tables[&1];
    let spawned2 = tasks2
        .spawn_init_process(&thread2, TaskHandleSet::default())
        .unwrap();

    // 1. Verify PTY indices and `/dev/pts/1` mode & ownership.
    let PtyIoctlResult::U32(r_idx_a) = vfs2
        .pty_ioctl(&thread2, fds2, m_a, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    let PtyIoctlResult::U32(r_idx_b) = vfs2
        .pty_ioctl(&thread2, fds2, m_b, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    assert_eq!((r_idx_a, r_idx_b), (1, 2));
    let st_a = vfs2.stat(&thread2, ctx2, pts_a_path.as_bytes()).unwrap();
    assert_eq!(st_a.mode & S_ALLPERMS, 0o600);
    assert_eq!((st_a.uid, st_a.gid), (1000, 5));

    // 2. Verify winsize, session, fg_pgrp, controlling tty, and pending SIGWINCH event on PTY A.
    let PtyIoctlResult::Winsize(ws2) = vfs2
        .pty_ioctl(&thread2, fds2, s_a, PtyIoctl::TiocGWinsz)
        .unwrap()
    else {
        panic!("expected TiocGWinsz");
    };
    assert_eq!(ws2, custom_ws);
    assert_eq!(vfs2.pty_registry().session(pty_a_id), Some((42, 77)));
    assert_eq!(vfs2.pty_registry().session_tty(42), Some(pty_a_id));
    let PtyIoctlResult::I32(pgrp2) = vfs2
        .pty_ioctl(&thread2, fds2, s_a, PtyIoctl::TiocGPgrp)
        .unwrap()
    else {
        panic!("expected TiocGPgrp");
    };
    assert_eq!(pgrp2, 77);
    assert_eq!(vfs2.controlling_tty(ctx2).unwrap(), Some(pty_a_id));
    let drained_sigs = vfs2.pty_registry().get(pty_a_id).unwrap().take_signals();
    assert!(
        drained_sigs
            .iter()
            .any(|ev| ev.pty_index == idx_a && ev.pgrp == 77),
        "expected restored pending SIGWINCH event, got {drained_sigs:?}"
    );

    // 3. Verify canonical completed line + partial line + `/dev/tty` + master output buffer.
    let mut buf = [0u8; 64];
    let n1 = vfs2.read(&thread2, fds2, s_a, &mut buf).unwrap();
    assert_eq!(&buf[..n1], b"first\n");
    // Partial line is not readable until newline arrives.
    assert_eq!(vfs2.read(&thread2, fds2, s_a, &mut buf), Err(Errno::EAGAIN));
    // Complete the partial line and read via `/dev/tty` fd!
    vfs2.write(&thread2, fds2, m_a, b"ial\n").unwrap();
    let n2 = vfs2.read(&thread2, fds2, dev_tty_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n2], b"partial\n");
    // Master buffer should contain the pre-snapshot echo + "OUT\r\n" + post-restore echo "ial\r\n".
    let nm = vfs2.read(&thread2, fds2, m_a, &mut buf).unwrap();
    assert_eq!(&buf[..nm], b"first\r\npartOUT\r\nial\r\n");

    // 4. Verify PTY B raw termios, packet mode + pending TIOCPKT_FLUSHREAD, then data packet.
    let PtyIoctlResult::Termios(t_b2) = vfs2
        .pty_ioctl(&thread2, fds2, s_b, PtyIoctl::TcGets)
        .unwrap()
    else {
        panic!("expected TcGets");
    };
    assert_eq!(t_b2, raw_t);
    let PtyIoctlResult::U32(pkt2) = vfs2
        .pty_ioctl(&thread2, fds2, m_b, PtyIoctl::TiocGPkt)
        .unwrap()
    else {
        panic!("expected TiocGPkt");
    };
    assert_eq!(pkt2, 1);
    // First master read returns pending status byte (TIOCPKT_FLUSHREAD).
    let np1 = vfs2.read(&thread2, fds2, m_b, &mut buf).unwrap();
    assert_eq!(&buf[..np1], &[TIOCPKT_FLUSHREAD]);
    // Second master read returns TIOCPKT_DATA + "raw-out".
    let np2 = vfs2.read(&thread2, fds2, m_b, &mut buf).unwrap();
    assert_eq!(buf[0], TIOCPKT_DATA);
    assert_eq!(&buf[1..np2], b"raw-out");

    // 5. Verify epoll on PTY B slave fires after restore when master writes input.
    let mut events = [EpollEvent::default(); 4];
    assert_eq!(
        vfs2.epoll_wait(
            fds2,
            ep_fd,
            &mut events,
            Some(Deadline::new(ClockId::Monotonic, 0)),
            &spawned2.owner,
            &mut thread2,
        )
        .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    vfs2.write(&thread2, fds2, m_b, b"xy").unwrap();
    assert_eq!(
        vfs2.epoll_wait(
            fds2,
            ep_fd,
            &mut events,
            Some(Deadline::new(ClockId::Monotonic, 0)),
            &spawned2.owner,
            &mut thread2,
        )
        .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(events[0].data, 0xBEEF);
    assert!((events[0].events & EPOLLIN) != 0);
    let nb = vfs2.read(&thread2, fds2, s_b, &mut buf).unwrap();
    assert_eq!(&buf[..nb], b"xy");

    // 6. Verify locked PTY stays locked.
    assert_eq!(
        vfs2.open(
            &thread2,
            ctx2,
            fds2,
            format!("/dev/pts/{idx_locked}").as_bytes(),
            OpenFlags::RDWR,
            0
        ),
        Err(Errno::EIO)
    );

    // 7. Verify PTY whose master was closed before snapshot stays hung up.
    assert_eq!(vfs2.read(&thread2, fds2, s_closed, &mut buf), Ok(0));
    let mut pfd = [PollFd {
        fd: s_closed as i32,
        events: PollEvents::IN.bits() as u16,
        revents: 0,
    }];
    let _ = vfs2
        .poll_fds(
            fds2,
            &mut pfd,
            Some(Deadline::new(ClockId::Monotonic, 0)),
            &spawned2.owner,
            &mut thread2,
        )
        .unwrap();
    assert!(
        PollEvents(pfd[0].revents as u32).contains(PollEvents::HUP),
        "expected POLLHUP on hung-up slave, got revents={:#x}",
        pfd[0].revents
    );

    // 8. Verify index allocation after restore picks 0 first, then 5 (skipping restored 1, 2, 3, 4).
    let new_m0 = vfs2
        .open(
            &thread2,
            ctx2,
            fds2,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let new_m5 = vfs2
        .open(
            &thread2,
            ctx2,
            fds2,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let PtyIoctlResult::U32(new_idx0) = vfs2
        .pty_ioctl(&thread2, fds2, new_m0, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    let PtyIoctlResult::U32(new_idx5) = vfs2
        .pty_ioctl(&thread2, fds2, new_m5, PtyIoctl::TiocGPtn)
        .unwrap()
    else {
        panic!("expected TiocGPtn");
    };
    assert_eq!(new_idx0, 0);
    assert_eq!(new_idx5, 5);

    // Clean teardown and zero leaked PTYs.
    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, ctx2);
    assert_eq!(vfs2.pty_registry().active_count(), 0);

    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    assert_eq!(vfs1.pty_registry().active_count(), 0);
}

#[test]
fn m3_vfs_snapshot_pty_fail_closed_and_rollback() {
    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    mount_dev_and_pts(&vfs1, &thread1, ctx1);
    let fds_master = FdTable::with_default_limit();
    let fds_slave = FdTable::with_default_limit();

    let m = vfs1
        .open(
            &thread1,
            ctx1,
            &fds_master,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    vfs1.pty_ioctl(&thread1, &fds_master, m, PtyIoctl::TiocSPtlck(false))
        .unwrap();
    let _s = vfs1
        .open(
            &thread1,
            ctx1,
            &fds_slave,
            b"/dev/pts/0",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();

    // Capturing only `fds_slave` omits the live master -> must fail closed.
    assert!(matches!(
        VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds_slave)]),
        Err(VfsSnapshotError::UnsupportedFileKind {
            kind: FileKind::PTY_MASTER,
            ..
        })
    ));
    // Capturing only `fds_master` omits the live slave -> must fail closed.
    assert!(matches!(
        VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds_master)]),
        Err(VfsSnapshotError::UnsupportedFileKind {
            kind: FileKind::PTY_SLAVE,
            ..
        })
    ));

    // Capturing both succeeds; verify rollback on a subsequent FsContext failure leaks 0 PTYs.
    let mut snap = VfsSnapshot::capture(
        &vfs1,
        &thread1,
        &[(1, ctx1)],
        &[(1, &fds_master), (2, &fds_slave)],
    )
    .unwrap();
    snap.fs_contexts[0].cwd_path = "/does_not_exist".to_owned();
    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    assert!(snap.restore(&vfs2, &thread2).is_err());
    assert_eq!(held_lock_count(), 0);
    assert_eq!(vfs2.pty_registry().active_count(), 0);

    vfs1.close_all_fds(&thread1, &fds_master);
    vfs1.close_all_fds(&thread1, &fds_slave);
    vfs1.unpin_fs_context(&thread1, ctx1);
    assert_eq!(vfs1.pty_registry().active_count(), 0);
}

fn capture_single_pty_pair_snapshot() -> VfsSnapshot {
    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    mount_dev_and_pts(&vfs1, &thread1, ctx1);
    let fds1 = FdTable::with_default_limit();
    let m = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    vfs1.pty_ioctl(&thread1, &fds1, m, PtyIoctl::TiocSPtlck(false))
        .unwrap();
    let _s = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/pts/0",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    assert_eq!(vfs1.pty_registry().active_count(), 0);
    snap
}

fn assert_corrupt_decode_and_restore_no_pty_leak(snap: &VfsSnapshot, label: &str) {
    let encoded = snap.encode();
    assert!(
        matches!(
            VfsSnapshot::decode(&encoded),
            Err(VfsSnapshotError::Corrupt(_))
        ),
        "{label}: expected decode Corrupt"
    );
    let q = QuiescenceDomain::new();
    let vfs = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q)).unwrap())).unwrap();
    let thread = q.register();
    let res = snap.restore_with_post_root(&vfs, &thread, |v, th| {
        let rctx = v.create_root_fs_context(th, 0)?;
        mount_dev_and_pts(v, th, rctx);
        v.unpin_fs_context(th, rctx);
        Ok(())
    });
    assert!(
        matches!(res, Err(VfsSnapshotError::Corrupt(_))),
        "{label}: expected restore Corrupt"
    );
    assert_eq!(held_lock_count(), 0);
    assert_eq!(
        vfs.pty_registry().active_count(),
        0,
        "{label}: failed restore leaked a PTY"
    );
}

#[test]
fn m3_vfs_snapshot_pty_rejects_o_path_and_leaks_no_pty() {
    let base = capture_single_pty_pair_snapshot();

    // O_PATH on PtyMaster must fail decode and restore without registering any PTY.
    let mut bad_master = base.clone();
    let master_ofd = bad_master
        .open_files
        .iter_mut()
        .find(|o| matches!(o.target, OpenFileTarget::PtyMaster { .. }))
        .expect("PtyMaster OFD");
    master_ofd.status_flags |= OpenFlags::PATH.bits();
    assert_corrupt_decode_and_restore_no_pty_leak(&bad_master, "O_PATH on PtyMaster");

    // O_PATH on PtySlave must fail decode and restore without registering any PTY.
    let mut bad_slave = base;
    let slave_ofd = bad_slave
        .open_files
        .iter_mut()
        .find(|o| matches!(o.target, OpenFileTarget::PtySlave { .. }))
        .expect("PtySlave OFD");
    slave_ofd.status_flags |= OpenFlags::PATH.bits();
    assert_corrupt_decode_and_restore_no_pty_leak(&bad_slave, "O_PATH on PtySlave");
}

#[test]
fn m3_vfs_snapshot_pty_external_master_cross_validation() {
    let base = capture_single_pty_pair_snapshot();
    let pty_id = base.ptys[0].id;

    // Guest-owned master: accepted with no external masters; refused if claimed externally.
    assert!(base.validate_external_master_ptys(&[]).is_ok());
    assert!(matches!(
        base.validate_external_master_ptys(&[pty_id]),
        Err(VfsSnapshotError::Corrupt(_))
    ));
    // Missing PTY id is refused.
    assert!(matches!(
        base.validate_external_master_ptys(&[pty_id + 99]),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // External-master snapshot: remove guest PtyMaster OFD and FD entry referencing it.
    let mut external_snap = base.clone();
    let master_ofd_idx = external_snap
        .open_files
        .iter()
        .position(|o| matches!(o.target, OpenFileTarget::PtyMaster { .. }))
        .unwrap() as u32;
    external_snap.fd_tables[0]
        .entries
        .retain(|e| e.ofd_id != master_ofd_idx);
    external_snap.open_files.remove(master_ofd_idx as usize);
    for e in &mut external_snap.fd_tables[0].entries {
        if e.ofd_id > master_ofd_idx {
            e.ofd_id -= 1;
        }
    }
    let external_snap = VfsSnapshot::decode(&external_snap.encode()).unwrap();

    // Accepted with matching external master; refused with empty, duplicate, or wrong id.
    assert!(
        external_snap
            .validate_external_master_ptys(&[pty_id])
            .is_ok()
    );
    assert!(matches!(
        external_snap.validate_external_master_ptys(&[]),
        Err(VfsSnapshotError::Corrupt(_))
    ));
    assert!(matches!(
        external_snap.validate_external_master_ptys(&[pty_id, pty_id]),
        Err(VfsSnapshotError::Corrupt(_))
    ));
    assert!(matches!(
        external_snap.validate_external_master_ptys(&[pty_id + 1]),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    // Closed master with open slave: accepted with `&[]`, refused if claimed as external live master.
    let mut closed_snap = external_snap.clone();
    closed_snap.ptys[0].master_open = false;
    closed_snap.ptys[0].hung_up = true;
    closed_snap.ptys[0].pts_unpublished = true;
    let closed_snap = VfsSnapshot::decode(&closed_snap.encode()).unwrap();
    assert!(closed_snap.validate_external_master_ptys(&[]).is_ok());
    assert!(matches!(
        closed_snap.validate_external_master_ptys(&[pty_id]),
        Err(VfsSnapshotError::Corrupt(_))
    ));
}

#[test]
fn m3_vfs_snapshot_pty_id_overflow_and_exhaustion() {
    let base = capture_single_pty_pair_snapshot();

    // An exhausted registry has `pty_next_id == u64::MAX`; its snapshot must decode.
    let mut exhausted = base.clone();
    exhausted.pty_next_id = u64::MAX;
    VfsSnapshot::decode(&exhausted.encode()).expect("exhausted registry decodes");

    // validate() refuses u64::MAX in PtySnapshot.id and ctty_pty_id.

    let mut bad_pty_id = base.clone();
    bad_pty_id.ptys[0].id = u64::MAX;
    assert_corrupt_decode_and_restore_no_pty_leak(&bad_pty_id, "PtySnapshot.id == u64::MAX");

    let mut bad_ctty = base.clone();
    bad_ctty.fs_contexts[0].ctty_pty_id = u64::MAX;
    assert_corrupt_decode_and_restore_no_pty_leak(&bad_ctty, "ctty_pty_id == u64::MAX");

    // Exhaustion via `pty_next_id == u64::MAX - 1`: one open_ptmx succeeds, next returns ENOSPC.
    let (vfs_empty, th_empty, ctx_empty) = new_vfs_with_root_tmpfs();
    let empty_fds = FdTable::with_default_limit();
    let mut near_max =
        VfsSnapshot::capture(&vfs_empty, &th_empty, &[(1, ctx_empty)], &[(1, &empty_fds)]).unwrap();
    vfs_empty.unpin_fs_context(&th_empty, ctx_empty);
    near_max.pty_next_id = u64::MAX - 1;
    let decoded_near = VfsSnapshot::decode(&near_max.encode()).unwrap();

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let th2 = q2.register();
    let restored2 = decoded_near
        .restore_with_post_root(&vfs2, &th2, |v, th| {
            let rctx = v.create_root_fs_context(th, 0)?;
            mount_dev_and_pts(v, th, rctx);
            v.unpin_fs_context(th, rctx);
            Ok(())
        })
        .unwrap();
    let ctx2 = restored2.fs_contexts[&1];
    let fds2 = &restored2.fd_tables[&1];

    let fd_last = vfs2
        .open(
            &th2,
            ctx2,
            fds2,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .expect("opening id u64::MAX - 1 should succeed");
    assert_eq!(vfs2.pty_of_fd(&th2, fds2, fd_last).unwrap().0, u64::MAX - 1);
    assert_eq!(
        vfs2.open(
            &th2,
            ctx2,
            fds2,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(vfs2.pty_registry().active_count(), 1);
    vfs2.close_all_fds(&th2, fds2);
    vfs2.unpin_fs_context(&th2, ctx2);
    assert_eq!(vfs2.pty_registry().active_count(), 0);

    // Exhaustion via restored `PtySnapshot.id == u64::MAX - 1`: first open_ptmx returns ENOSPC.
    let mut restored_max_minus_one = base;
    restored_max_minus_one.ptys[0].id = u64::MAX - 1;
    restored_max_minus_one.pty_next_id = 1;
    let decoded_m1 = VfsSnapshot::decode(&restored_max_minus_one.encode()).unwrap();

    let q3 = QuiescenceDomain::new();
    let vfs3 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q3)).unwrap())).unwrap();
    let th3 = q3.register();
    let restored3 = decoded_m1
        .restore_with_post_root(&vfs3, &th3, |v, th| {
            let rctx = v.create_root_fs_context(th, 0)?;
            mount_dev_and_pts(v, th, rctx);
            v.unpin_fs_context(th, rctx);
            Ok(())
        })
        .unwrap();
    let ctx3 = restored3.fs_contexts[&1];
    let fds3 = &restored3.fd_tables[&1];
    assert_eq!(
        vfs3.open(
            &th3,
            ctx3,
            fds3,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(vfs3.pty_registry().active_count(), 1);
    vfs3.close_all_fds(&th3, fds3);
    vfs3.unpin_fs_context(&th3, ctx3);
    assert_eq!(vfs3.pty_registry().active_count(), 0);
}

#[test]
fn m3_vfs_snapshot_pty_validation_invariants_and_decode_ready_bound() {
    let base = capture_single_pty_pair_snapshot();

    // Negative fg_pgrp refused.
    let mut neg_pgrp = base.clone();
    neg_pgrp.ptys[0].fg_pgrp = -1;
    assert_corrupt_decode_and_restore_no_pty_leak(&neg_pgrp, "negative fg_pgrp");

    // Empty Line and Raw slave_ready records refused.
    let mut empty_line = base.clone();
    empty_line.ptys[0]
        .slave_ready
        .push(PtySlaveRecordSnapshot::Line(Vec::new()));
    assert_corrupt_decode_and_restore_no_pty_leak(&empty_line, "empty Line slave_ready");

    let mut empty_raw = base.clone();
    empty_raw.ptys[0]
        .slave_ready
        .push(PtySlaveRecordSnapshot::Raw(Vec::new()));
    assert_corrupt_decode_and_restore_no_pty_leak(&empty_raw, "empty Raw slave_ready");

    // A live system can have two PTYs naming one session (`set_session` does not enforce uniqueness).
    let mut dup_session = base.clone();
    let mut second = dup_session.ptys[0].clone();
    second.id += 1;
    second.index += 1;
    dup_session.ptys[0].session = 42;
    second.session = 42;
    dup_session.ptys.push(second);
    VfsSnapshot::decode(&dup_session.encode()).expect("two PTYs may name one session");

    // Cumulative slave_ready bytes exceeding PTY_BUF_CAPACITY refused in decode() before copying.
    let mut oversized = base.clone();
    oversized.ptys[0].slave_ready = vec![
        PtySlaveRecordSnapshot::Line(vec![b'a'; PTY_BUF_CAPACITY - 1]),
        PtySlaveRecordSnapshot::Line(vec![b'b'; 2]),
    ];
    assert_corrupt_decode_and_restore_no_pty_leak(&oversized, "oversized cumulative slave_ready");

    // Truncated wire blob whose second record claims `PTY_BUF_CAPACITY` bytes after a 10-byte
    // first record must fail with "exceeds limit" (not "unexpected end of buffer"), proving
    // decode() bounds cumulative ready bytes before allocating or copying the payload.
    let mut two_rec = base;
    two_rec.ptys[0].slave_ready = vec![
        PtySlaveRecordSnapshot::Line(vec![b'x'; 10]),
        PtySlaveRecordSnapshot::Line(vec![b'y'; 4]),
    ];
    let mut wire = two_rec.encode();
    let needle = [
        1u8, 10, 0, 0, 0, b'x', b'x', b'x', b'x', b'x', b'x', b'x', b'x', b'x', b'x', 1, 4, 0, 0, 0,
    ];
    let pos = wire
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("locate slave_ready records in wire bytes");
    let second_len_off = pos + 16;
    wire[second_len_off..second_len_off + 4]
        .copy_from_slice(&(PTY_BUF_CAPACITY as u32).to_le_bytes());
    wire.truncate(second_len_off + 4);
    let err = VfsSnapshot::decode(&wire).expect_err("expected cumulative bound error before copy");
    let msg = format!("{err}");
    assert!(
        msg.contains("exceeds limit"),
        "expected decode() cumulative limit error before read_exact, got: {msg}"
    );
}

#[test]
fn m3_vfs_snapshot_pty_unpublished_pts_preserves_chmod_chown() {
    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    mount_dev_and_pts(&vfs1, &thread1, ctx1);
    let fds1 = FdTable::with_default_limit();

    let m = vfs1
        .open(
            &thread1,
            ctx1,
            &fds1,
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    vfs1.pty_ioctl(&thread1, &fds1, m, PtyIoctl::TiocSPtlck(false))
        .unwrap();
    vfs1.chmod(&thread1, ctx1, b"/dev/pts/0", 0o600).unwrap();
    vfs1.chown(&thread1, ctx1, b"/dev/pts/0", Some(1234), Some(56), true)
        .unwrap();
    let (peer_fd, _) = vfs1
        .open_pty_peer(&thread1, &fds1, m, OpenFlags::RDWR | OpenFlags::NONBLOCK)
        .unwrap();
    // Closing the master unpublishes `/dev/pts/0` while the Peer slave remains open.
    vfs1.close(&thread1, &fds1, m).unwrap();
    assert_eq!(vfs1.stat(&thread1, ctx1, b"/dev/pts/0"), Err(Errno::ENOENT));

    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    let decoded = VfsSnapshot::decode(&snap.encode()).unwrap();
    assert_eq!(decoded.ptys.len(), 1);
    assert!(decoded.ptys[0].pts_unpublished);
    assert_eq!(decoded.ptys[0].pts_mode, 0o600);
    assert_eq!(
        (decoded.ptys[0].pts_uid, decoded.ptys[0].pts_gid),
        (1234, 56)
    );

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    let restored = decoded
        .restore_with_post_root(&vfs2, &thread2, |v, th| {
            let rctx = v.create_root_fs_context(th, 0)?;
            mount_dev_and_pts(v, th, rctx);
            v.unpin_fs_context(th, rctx);
            Ok(())
        })
        .unwrap();
    let fds2 = &restored.fd_tables[&1];
    let st = vfs2.fstat(&thread2, fds2, peer_fd).unwrap();
    assert_eq!(st.mode & S_ALLPERMS, 0o600);
    assert_eq!((st.uid, st.gid), (1234, 56));

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(vfs2.pty_registry().active_count(), 0);

    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    assert_eq!(vfs1.pty_registry().active_count(), 0);
}

#[test]
fn m3_vfs_snapshot_unix_socket_seam_roundtrip_sharing_and_corruption() {
    use core::sync::atomic::AtomicUsize;
    use rvisor_kernel_fs::{FileOpContext, FileOps};

    struct StubUnixOps {
        restored: AtomicUsize,
        released: AtomicUsize,
    }

    impl FileOps for StubUnixOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
        fn release(&self, _ctx: &FileOpContext<'_>) {
            self.released.fetch_add(1, Ordering::Relaxed);
        }
        fn snapshot_capture(&self, backend_id: u64, backend_aux: u64) -> Result<Vec<u8>, String> {
            if backend_id == 999 {
                return Err("connected Unix socket is not supported".to_owned());
            }
            let mut out = Vec::with_capacity(16);
            out.extend_from_slice(&backend_id.to_le_bytes());
            out.extend_from_slice(&backend_aux.to_le_bytes());
            Ok(out)
        }
        fn snapshot_restore(
            &self,
            _thread: &RegisteredThread,
            bytes: &[u8],
        ) -> Result<(u64, u64), String> {
            if bytes.len() != 16 {
                return Err("bad stub socket record length".to_owned());
            }
            let id = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
            let aux = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            self.restored.fetch_add(1, Ordering::Relaxed);
            Ok((id + 1000, aux))
        }
    }

    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    let ops1 = Arc::new(StubUnixOps {
        restored: AtomicUsize::new(0),
        released: AtomicUsize::new(0),
    });
    vfs1.register_file_ops(FileKind::UNIX_SOCKET, ops1);

    let fds_parent = FdTable::with_default_limit();

    let bad_fd = vfs1
        .create_anon_fd(
            &thread1,
            &fds_parent,
            FileKind::UNIX_SOCKET,
            OpenFlags::RDWR,
            999,
            5,
        )
        .unwrap();
    match VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds_parent)]).unwrap_err() {
        VfsSnapshotError::UnsupportedFileKind { kind, fd, detail } => {
            assert_eq!(kind, FileKind::UNIX_SOCKET);
            assert_eq!(fd, Some(bad_fd));
            assert!(detail.contains("connected"), "unexpected detail: {detail}");
        }
        other => panic!("expected UnsupportedFileKind, got {other:?}"),
    }
    vfs1.close(&thread1, &fds_parent, bad_fd).unwrap();

    let sock_fd = vfs1
        .create_anon_fd(
            &thread1,
            &fds_parent,
            FileKind::UNIX_SOCKET,
            OpenFlags::RDWR | OpenFlags::NONBLOCK | OpenFlags::CLOEXEC,
            42,
            5,
        )
        .unwrap();
    let fds_child = vfs1.clone_fd_table(&thread1, &fds_parent).unwrap();
    vfs1.dup2(&thread1, &fds_child, sock_fd, 15).unwrap();
    vfs1.close(&thread1, &fds_child, sock_fd).unwrap();

    let snap = VfsSnapshot::capture(
        &vfs1,
        &thread1,
        &[(1, ctx1)],
        &[(1, &fds_parent), (2, &fds_child)],
    )
    .unwrap();
    assert_eq!(snap.open_files.len(), 1);
    let wire = snap.encode();
    let decoded = VfsSnapshot::decode(&wire).unwrap();
    assert_eq!(snap, decoded);

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let ops2 = Arc::new(StubUnixOps {
        restored: AtomicUsize::new(0),
        released: AtomicUsize::new(0),
    });
    vfs2.register_file_ops(FileKind::UNIX_SOCKET, Arc::clone(&ops2) as Arc<dyn FileOps>);
    let thread2 = q2.register();

    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    assert_eq!(held_lock_count(), 0);
    assert_eq!(ops2.restored.load(Ordering::Relaxed), 1);

    let p2 = &restored.fd_tables[&1];
    let c2 = &restored.fd_tables[&2];
    assert_eq!(p2.get_fd_flags(sock_fd).unwrap(), FD_CLOEXEC);
    assert_eq!(c2.get_fd_flags(15).unwrap(), 0);
    let p_pin = p2
        .get_and_pin(&thread2, vfs2.file_table(), sock_fd)
        .unwrap();
    let c_pin = c2.get_and_pin(&thread2, vfs2.file_table(), 15).unwrap();
    assert_eq!(p_pin.handle(), c_pin.handle());
    {
        let pin = thread2.pin();
        assert!(
            vfs2.file_table()
                .status_flags(&pin, p_pin.handle())
                .unwrap()
                .contains(OpenFlags::NONBLOCK)
        );
        vfs2.file_table()
            .set_status_flags(&pin, p_pin.handle(), OpenFlags::RDWR)
            .unwrap();
        assert!(
            !vfs2
                .file_table()
                .status_flags(&pin, c_pin.handle())
                .unwrap()
                .contains(OpenFlags::NONBLOCK)
        );
    }
    vfs2.unpin_file(&thread2, p_pin);
    vfs2.unpin_file(&thread2, c_pin);

    vfs2.close(&thread2, p2, sock_fd).unwrap();
    assert_eq!(ops2.released.load(Ordering::Relaxed), 0);
    vfs2.close(&thread2, c2, 15).unwrap();
    assert_eq!(ops2.released.load(Ordering::Relaxed), 1);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);

    let mut empty_snap = snap.clone();
    empty_snap.open_files[0].target = OpenFileTarget::Opaque {
        file_kind: FileKind::UNIX_SOCKET.raw(),
        data: Vec::new(),
    };
    assert!(matches!(
        VfsSnapshot::decode(&empty_snap.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    let mut bad_kind_snap = snap.clone();
    bad_kind_snap.open_files[0].target = OpenFileTarget::Opaque {
        file_kind: FileKind::REGULAR.raw(),
        data: vec![1, 2, 3, 4],
    };
    assert!(matches!(
        VfsSnapshot::decode(&bad_kind_snap.encode()),
        Err(VfsSnapshotError::Corrupt(_))
    ));

    let mut trunc_snap = snap.clone();
    trunc_snap.open_files[0].target = OpenFileTarget::Opaque {
        file_kind: FileKind::UNIX_SOCKET.raw(),
        data: vec![1, 2, 3],
    };
    let q3 = QuiescenceDomain::new();
    let vfs3 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q3)).unwrap())).unwrap();
    vfs3.register_file_ops(
        FileKind::UNIX_SOCKET,
        Arc::new(StubUnixOps {
            restored: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
        }),
    );
    let thread3 = q3.register();
    assert!(matches!(
        trunc_snap.restore(&vfs3, &thread3),
        Err(VfsSnapshotError::Corrupt(_))
    ));
    assert_eq!(held_lock_count(), 0);

    vfs1.close_all_fds(&thread1, &fds_parent);
    vfs1.close_all_fds(&thread1, &fds_child);
    vfs1.unpin_fs_context(&thread1, ctx1);
}

#[test]
fn m3_vfs_snapshot_default_file_ops_capture_fails_closed() {
    use rvisor_kernel_fs::{FileOpContext, FileOps};

    struct DefaultSnapOps;
    impl FileOps for DefaultSnapOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
    }

    let custom_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 7);
    let (vfs, thread, ctx) = new_vfs_with_root_tmpfs();
    vfs.register_file_ops(custom_kind, Arc::new(DefaultSnapOps));
    let fds = FdTable::with_default_limit();
    let fd = vfs
        .create_anon_fd(&thread, &fds, custom_kind, OpenFlags::RDWR, 1, 0)
        .unwrap();

    match VfsSnapshot::capture(&vfs, &thread, &[(1, ctx)], &[(1, &fds)]).unwrap_err() {
        VfsSnapshotError::UnsupportedFileKind {
            kind,
            fd: Some(err_fd),
            detail,
        } => {
            assert_eq!(kind, custom_kind);
            assert_eq!(err_fd, fd);
            assert!(detail.contains("snapshot not supported"), "{detail}");
        }
        other => panic!("expected UnsupportedFileKind, got {other:?}"),
    }

    vfs.close_all_fds(&thread, &fds);
    vfs.unpin_fs_context(&thread, ctx);
}

#[test]
fn m3_vfs_snapshot_opaque_missing_restore_fails_closed() {
    use rvisor_kernel_fs::{FileOpContext, FileOps};

    struct CaptureOnlyOps;
    impl FileOps for CaptureOnlyOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EOPNOTSUPP)
        }
        fn snapshot_capture(&self, backend_id: u64, _backend_aux: u64) -> Result<Vec<u8>, String> {
            Ok(backend_id.to_le_bytes().to_vec())
        }
    }

    let custom_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 8);
    let (vfs1, thread1, ctx1) = new_vfs_with_root_tmpfs();
    vfs1.register_file_ops(custom_kind, Arc::new(CaptureOnlyOps));
    let fds1 = FdTable::with_default_limit();
    let _fd = vfs1
        .create_anon_fd(&thread1, &fds1, custom_kind, OpenFlags::RDWR, 77, 0)
        .unwrap();

    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    let decoded = VfsSnapshot::decode(&snap.encode()).unwrap();

    // Case 1: no FileOps registered for the kind at restore time.
    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    match decoded.restore(&vfs2, &thread2) {
        Err(VfsSnapshotError::UnsupportedFileKind { kind, .. }) => assert_eq!(kind, custom_kind),
        Ok(_) => panic!("restore must fail when FileOps is unregistered"),
        Err(other) => panic!("expected UnsupportedFileKind, got {other:?}"),
    }
    assert_eq!(held_lock_count(), 0);

    // Case 2: FileOps registered, but snapshot_restore left at default (refusing).
    let q3 = QuiescenceDomain::new();
    let vfs3 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q3)).unwrap())).unwrap();
    vfs3.register_file_ops(custom_kind, Arc::new(CaptureOnlyOps));
    let thread3 = q3.register();
    match decoded.restore(&vfs3, &thread3) {
        Err(VfsSnapshotError::Corrupt(msg)) => {
            assert!(msg.contains("snapshot restore not supported"), "{msg}");
        }
        Ok(_) => panic!("restore must fail when snapshot_restore is not implemented"),
        Err(other) => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(held_lock_count(), 0);

    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
}

#[test]
fn m3_vfs_snapshot_preserves_fs_ids_across_restore() {
    ensure_host();
    let q1 = QuiescenceDomain::new();
    let vfs1 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q1)).unwrap())).unwrap();
    let thread1 = q1.register();
    let root1 = TmpFs::new(
        Arc::clone(&q1),
        &thread1,
        TmpFsConfig::default(),
        Arc::clone(vfs1.mem_store()),
    )
    .unwrap();
    vfs1.mount_root(&thread1, root1.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let ctx1 = vfs1.create_root_fs_context(&thread1, 0).unwrap();
    vfs1.mkdir(&thread1, ctx1, b"/tmp", 0o1777).unwrap();
    vfs1.mkdir(&thread1, ctx1, b"/dev", 0o755).unwrap();
    let _tmp1 = vfs1
        .mount_tmpfs(&thread1, ctx1, b"/tmp", TmpFsConfig::default())
        .unwrap();
    let _dev1 = vfs1.mount_devfs(&thread1, ctx1, b"/dev").unwrap();

    let st_root_before = vfs1.stat(&thread1, ctx1, b"/").unwrap();
    let st_tmp_before = vfs1.stat(&thread1, ctx1, b"/tmp").unwrap();
    let st_dev_before = vfs1.stat(&thread1, ctx1, b"/dev/zero").unwrap();

    let fds1 = FdTable::new(64);
    let snap = VfsSnapshot::capture(&vfs1, &thread1, &[(1, ctx1)], &[(1, &fds1)]).unwrap();
    let decoded = VfsSnapshot::decode(&snap.encode()).unwrap();

    // Burn several FsIds so a naive restore would assign different device numbers.
    for _ in 0..10 {
        let _ = rvisor_kernel_fs::FsId::next();
    }

    let q2 = QuiescenceDomain::new();
    let vfs2 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q2)).unwrap())).unwrap();
    let thread2 = q2.register();
    let restored = decoded
        .restore_with_post_root(&vfs2, &thread2, |vfs, thread| {
            let root_ctx = vfs.create_root_fs_context(thread, 0)?;
            let _ = vfs.mkdir(thread, root_ctx, b"/dev", 0o755);
            let _ = vfs.mount_devfs(thread, root_ctx, b"/dev")?;
            vfs.unpin_fs_context(thread, root_ctx);
            Ok(())
        })
        .unwrap();
    let ctx2 = restored.fs_contexts[&1];

    assert_eq!(
        vfs2.stat(&thread2, ctx2, b"/").unwrap().dev,
        st_root_before.dev
    );
    assert_eq!(
        vfs2.stat(&thread2, ctx2, b"/tmp").unwrap().dev,
        st_tmp_before.dev
    );
    assert_eq!(
        vfs2.stat(&thread2, ctx2, b"/dev/zero").unwrap().dev,
        st_dev_before.dev
    );

    // Collision check: if an uncaptured mount receives an auto-assigned FsId matching a
    // claimed mount_devs entry during restore, apply_mount_devs reassigns it so every live
    // mount keeps a unique st_dev.
    let q3 = QuiescenceDomain::new();
    let vfs3 = Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q3)).unwrap())).unwrap();
    let thread3 = q3.register();
    let mut colliding = decoded.clone();
    colliding.mount_devs.retain(|(p, _)| p != "/dev");
    let dev_claimed = colliding
        .mount_devs
        .iter()
        .find(|(p, _)| p == "/")
        .unwrap()
        .1;
    let restored3 = colliding
        .restore_with_post_root(&vfs3, &thread3, |vfs, thread| {
            let root_ctx = vfs.create_root_fs_context(thread, 0)?;
            let _ = vfs.mkdir(thread, root_ctx, b"/dev", 0o755);
            let _ = vfs.mount_devfs(thread, root_ctx, b"/dev")?;
            // Force /dev (uncaptured in `colliding.mount_devs`) to collide with `/`!
            let dev_mount = vfs
                .mounts()
                .list_mounts(thread)
                .into_iter()
                .find(|m| m.mountpoint == "/dev")
                .expect("/dev mount exists")
                .mount;
            vfs.mounts()
                .get_fs_for_thread(thread, dev_mount)
                .unwrap()
                .set_id(rvisor_kernel_fs::FsId(dev_claimed));
            vfs.unpin_fs_context(thread, root_ctx);
            Ok(())
        })
        .unwrap();
    let ctx3 = restored3.fs_contexts[&1];
    let root3_dev = vfs3.stat(&thread3, ctx3, b"/").unwrap().dev;
    let dev3_dev = vfs3.stat(&thread3, ctx3, b"/dev/zero").unwrap().dev;
    assert_eq!(root3_dev, dev_claimed);
    assert_ne!(
        dev3_dev, root3_dev,
        "uncaptured mount colliding with restored FsId must be reassigned a unique st_dev"
    );

    // Validation rejections for hostile mount_devs entries.
    for (label, mutate) in [
        (
            "dev == 0",
            Box::new(|s: &mut VfsSnapshot| s.mount_devs.push(("/zero".to_owned(), 0)))
                as Box<dyn Fn(&mut VfsSnapshot)>,
        ),
        (
            "dev == u64::MAX",
            Box::new(|s: &mut VfsSnapshot| s.mount_devs.push(("/max".to_owned(), u64::MAX))),
        ),
        (
            "relative mountpoint",
            Box::new(|s: &mut VfsSnapshot| s.mount_devs.push(("rel".to_owned(), 999_991))),
        ),
        (
            "empty mountpoint",
            Box::new(|s: &mut VfsSnapshot| s.mount_devs.push((String::new(), 999_992))),
        ),
        (
            "duplicate mountpoint",
            Box::new(|s: &mut VfsSnapshot| s.mount_devs.push(("/".to_owned(), 999_993))),
        ),
        (
            "duplicate FsId",
            Box::new(move |s: &mut VfsSnapshot| {
                s.mount_devs.push(("/dup-dev".to_owned(), dev_claimed));
            }),
        ),
    ] {
        let mut bad = decoded.clone();
        mutate(&mut bad);
        let q_bad = QuiescenceDomain::new();
        let vfs_bad =
            Vfs::with_tasks(Arc::new(TaskTables::new(Arc::clone(&q_bad)).unwrap())).unwrap();
        let t_bad = q_bad.register();
        assert!(
            matches!(
                bad.restore(&vfs_bad, &t_bad),
                Err(VfsSnapshotError::Corrupt(_))
            ),
            "expected Corrupt validation error on restore for {label}"
        );
        let bytes_bad = bad.encode();
        assert!(
            matches!(
                VfsSnapshot::decode(&bytes_bad),
                Err(VfsSnapshotError::Corrupt(_))
            ),
            "expected Corrupt validation error on decode for {label}"
        );
    }

    vfs1.close_all_fds(&thread1, &fds1);
    vfs1.unpin_fs_context(&thread1, ctx1);
    vfs2.unpin_fs_context(&thread2, ctx2);
    vfs3.unpin_fs_context(&thread3, ctx3);
}
