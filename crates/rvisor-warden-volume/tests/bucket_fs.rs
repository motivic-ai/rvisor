#![forbid(unsafe_code)]

//! End-to-end integration tests mounting [`BucketFs`] inside a real
//! [`rvisor_kernel_fs::Vfs`] and driving POSIX syscall sequences for V1 RO,
//! V2 RW, snapshot/resume remount, and multi-mount isolation.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, OpenFlags, S_IFDIR, S_IFMT, S_IFREG, SeekFrom, UtimeSpec, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_warden_volume::{
    BucketBackend, BucketFs, BucketFsConfig, BucketFsHandle, BucketFsRegistry, BucketMountSnapshot,
    MemoryBucketBackend,
};

// ---------------------------------------------------------------------------
// Safe Rule-H1 TestHost (`#![forbid(unsafe_code)]`)
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct TestHost {
    next_id: AtomicU64,
    monotonic_ns: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl TestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            monotonic_ns: AtomicU64::new(1_000_000_000),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for TestHost {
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
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_ns.fetch_add(1_000_000, Ordering::AcqRel)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<TestHost> = OnceLock::new();
    let h = HOST.get_or_init(TestHost::new);
    let _ = init_host(h);
}

struct TestSandbox {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    registry: Arc<BucketFsRegistry>,
}

impl TestSandbox {
    fn new() -> Self {
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let registry = BucketFsRegistry::new();
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            ctx,
            fds,
            registry,
        }
    }

    fn mount_bucket(
        &self,
        mount_path: &[u8],
        backend: Arc<dyn BucketBackend>,
        config: BucketFsConfig,
    ) -> BucketFsHandle {
        self.vfs
            .mkdir(&self.thread, self.ctx, mount_path, 0o755)
            .unwrap();
        BucketFs::mount_with_registry(
            &self.vfs,
            &self.thread,
            self.ctx,
            mount_path,
            backend,
            config,
            MountFlags::EMPTY,
            Arc::clone(&self.registry),
        )
        .unwrap()
    }

    fn list_names(&self, path: &[u8]) -> Vec<String> {
        let fd = self
            .vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                path,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                0,
            )
            .unwrap();
        let entries = self.vfs.readdir(&self.thread, &self.fds, fd, 128).unwrap();
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
        let mut names: Vec<String> = entries
            .into_iter()
            .map(|e| String::from_utf8(e.name).unwrap())
            .filter(|n| n != "." && n != "..")
            .collect();
        names.sort();
        names
    }

    fn read_all(&self, fd: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = self
                .vfs
                .read(&self.thread, &self.fds, fd, &mut buf)
                .unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// V1 Read-Only Cloud Bucket Mount Tests
// ---------------------------------------------------------------------------

#[test]
fn v1_ro_readdir_stat_range_reads_ttl_cache_and_erofs() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true).with_max_resolve_chunk_len(16));
    let payload: Vec<u8> = (0u8..100).collect();
    backend.put_bytes("data/alpha.bin", payload.clone());
    backend.put_bytes("data/sub/nested/deep.txt", b"hello nested".to_vec());
    backend.put_bytes("data/sub/sibling.txt", b"sib".to_vec());

    let handle = sb.mount_bucket(
        b"/bucket",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(1, "data").with_metadata_ttl(Duration::from_secs(60)),
    );

    // 1. Nested virtual directory enumeration.
    assert_eq!(sb.list_names(b"/bucket"), vec!["alpha.bin", "sub"]);
    assert_eq!(sb.list_names(b"/bucket/sub"), vec!["nested", "sibling.txt"]);
    assert_eq!(sb.list_names(b"/bucket/sub/nested"), vec!["deep.txt"]);

    // 2. Stat regular file & virtual dir + metadata TTL cache hit vs invalidation.
    let st_dir = sb.vfs.stat(&sb.thread, sb.ctx, b"/bucket/sub").unwrap();
    assert_eq!(st_dir.mode & S_IFMT, S_IFDIR);

    let st1 = sb
        .vfs
        .stat(&sb.thread, sb.ctx, b"/bucket/alpha.bin")
        .unwrap();
    assert_eq!(st1.mode & S_IFMT, S_IFREG);
    assert_eq!(st1.size, 100);

    let heads_after_first = backend.head_call_count();
    let st2 = sb
        .vfs
        .stat(&sb.thread, sb.ctx, b"/bucket/alpha.bin")
        .unwrap();
    assert_eq!(st2.size, 100);
    assert_eq!(
        backend.head_call_count(),
        heads_after_first,
        "second stat within TTL must hit metadata cache"
    );
    assert!(handle.stats().metadata_cache_hits > 0);

    // External update is hidden until cache invalidation, then observed immediately.
    backend.put_bytes("data/sub/sibling.txt", b"updated-sibling".to_vec());
    handle.invalidate_metadata_cache();
    let st_sib = sb
        .vfs
        .stat(&sb.thread, sb.ctx, b"/bucket/sub/sibling.txt")
        .unwrap();
    assert_eq!(st_sib.size, b"updated-sibling".len() as u64);

    // 3. Open + read + pread across 16-byte range chunk boundaries.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/bucket/alpha.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let read_back = sb.read_all(fd);
    assert_eq!(read_back, payload);

    let mut slice = [0u8; 30];
    let n = sb
        .vfs
        .pread(&sb.thread, &sb.fds, fd, 25, &mut slice)
        .unwrap();
    assert_eq!(n, 30);
    assert_eq!(&slice[..], &payload[25..55]);
    assert!(handle.stats().range_reads > 2);
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // 4. All mutating operations on a V1 RO mount return EROFS.
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/bucket/alpha.bin",
            OpenFlags::WRONLY,
            0,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/bucket/alpha.bin",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/bucket/new.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT,
            0o644,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.mkdir(&sb.thread, sb.ctx, b"/bucket/newdir", 0o755),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.unlink(&sb.thread, sb.ctx, b"/bucket/alpha.bin"),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.rename(
            &sb.thread,
            sb.ctx,
            b"/bucket/alpha.bin",
            b"/bucket/b.bin",
            0
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.truncate(&sb.thread, sb.ctx, b"/bucket/alpha.bin", 0),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs
            .chmod(&sb.thread, sb.ctx, b"/bucket/alpha.bin", 0o600),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.chown(
            &sb.thread,
            sb.ctx,
            b"/bucket/alpha.bin",
            Some(1000),
            None,
            true
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb.vfs.utimens(
            &sb.thread,
            sb.ctx,
            b"/bucket/alpha.bin",
            UtimeSpec::Now,
            UtimeSpec::Now,
            true,
        ),
        Err(Errno::EROFS)
    );
}

#[test]
fn v1_ro_external_overwrite_mid_read_surfaces_eio_zero_torn_reads() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true));
    backend.put_bytes("pinned.bin", b"FIRST_GENERATION_BYTES".to_vec());

    let _handle = sb.mount_bucket(
        b"/ro",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(2, ""),
    );

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/ro/pinned.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    // First read succeeds against generation 1.
    let mut part1 = [0u8; 5];
    assert_eq!(sb.vfs.read(&sb.thread, &sb.fds, fd, &mut part1).unwrap(), 5);
    assert_eq!(&part1, b"FIRST");

    // External writer overwrites the object with generation 2.
    backend.put_bytes("pinned.bin", b"SECOND_GENERATION_DATA".to_vec());

    // Continuing to read on the pinned fd MUST fail with EIO (never a torn read!).
    let mut part2 = [0u8; 8];
    assert_eq!(
        sb.vfs.read(&sb.thread, &sb.fds, fd, &mut part2),
        Err(Errno::EIO)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
}

// ---------------------------------------------------------------------------
// V2 Read/Write Cloud Bucket Mount Tests
// ---------------------------------------------------------------------------

#[test]
fn v2_rw_create_write_fsync_close_append_unlink_and_virtual_dirs() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true));

    let handle = sb.mount_bucket(
        b"/rw",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(3, "ws"),
    );

    // 1. Create + sequential writes + fsync publishes object immediately.
    let fd1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/file1.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, fd1, b"part1-").unwrap(),
        6
    );
    assert_eq!(sb.vfs.write(&sb.thread, &sb.fds, fd1, b"part2").unwrap(), 5);
    // Not published until fsync/close.
    assert_eq!(backend.get_bytes("ws/file1.txt"), None);
    sb.vfs
        .fsync(&sb.thread, &sb.fds, fd1 as i32, false)
        .unwrap();
    assert_eq!(
        backend.get_bytes("ws/file1.txt").as_deref(),
        Some(&b"part1-part2"[..])
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd1).unwrap();

    // 2. Create + write + close flushes whole object.
    let fd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/file2.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, fd2, b"close-flushed")
            .unwrap(),
        13
    );
    assert_eq!(backend.get_bytes("ws/file2.txt"), None);
    sb.vfs.close(&sb.thread, &sb.fds, fd2).unwrap();
    assert_eq!(
        backend.get_bytes("ws/file2.txt").as_deref(),
        Some(&b"close-flushed"[..])
    );
    assert!(handle.stats().staged_flushes >= 2);

    // 3. O_APPEND appends to existing object and flushes whole object on close.
    let fd_app = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/file1.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, fd_app, b"-part3")
            .unwrap(),
        6
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd_app).unwrap();
    assert_eq!(
        backend.get_bytes("ws/file1.txt").as_deref(),
        Some(&b"part1-part2-part3"[..])
    );

    // 4. Virtual mkdir / rmdir (ENOTEMPTY when non-empty, succeeds when empty).
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/rw/vdir", 0o755)
        .unwrap();
    assert!(sb.list_names(b"/rw").contains(&"vdir".to_owned()));
    let fd_in = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/vdir/child.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd_in, b"x").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_in).unwrap();

    assert_eq!(
        sb.vfs.rmdir(&sb.thread, sb.ctx, b"/rw/vdir"),
        Err(Errno::ENOTEMPTY)
    );

    // 5. Unlink deletes object, then rmdir succeeds.
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/rw/vdir/child.txt")
        .unwrap();
    assert_eq!(backend.get_bytes("ws/vdir/child.txt"), None);
    assert_eq!(handle.stats().deletes, 1);

    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/rw/vdir").unwrap();
    assert!(!sb.list_names(b"/rw").contains(&"vdir".to_owned()));
    assert_eq!(handle.take_last_error(), None);
}

#[test]
fn v2_rw_unsupported_operations_return_eopnotsupp() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true));
    backend.put_bytes("existing.txt", b"0123456789".to_vec());

    let _handle = sb.mount_bucket(
        b"/rw",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(4, ""),
    );

    // 1. Mid-file random pwrite & backward lseek write -> EOPNOTSUPP.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/seq.bin",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd, b"abcdef").unwrap();
    assert_eq!(
        sb.vfs.pwrite(&sb.thread, &sb.fds, fd, 2, b"XX"),
        Err(Errno::EOPNOTSUPP)
    );
    sb.vfs
        .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Start(0))
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, fd, b"ZZ"),
        Err(Errno::EOPNOTSUPP)
    );

    // 2. Non-zero ftruncate -> EOPNOTSUPP; ftruncate(0) succeeds.
    assert_eq!(
        sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 3),
        Err(Errno::EOPNOTSUPP)
    );
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 0).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // 3. In-place write to existing non-empty file opened without O_TRUNC/O_APPEND -> EOPNOTSUPP.
    let fd_ex = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/existing.txt",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, fd_ex, b"overwrite"),
        Err(Errno::EOPNOTSUPP)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd_ex).unwrap();

    // 4. Symlink and rename -> EOPNOTSUPP.
    assert_eq!(
        sb.vfs
            .symlink(&sb.thread, sb.ctx, b"/rw/existing.txt", b"/rw/link.txt"),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.vfs.rename(
            &sb.thread,
            sb.ctx,
            b"/rw/existing.txt",
            b"/rw/renamed.txt",
            0,
        ),
        Err(Errno::EOPNOTSUPP)
    );

    // 5. Hard link refused (`FsBacking::allows_hard_links() == false` -> EPERM in Vfs).
    let link_err = sb
        .vfs
        .link(&sb.thread, sb.ctx, b"/rw/existing.txt", b"/rw/hard.txt")
        .expect_err("hard links must be refused");
    assert!(matches!(link_err, Errno::EPERM | Errno::EOPNOTSUPP));
}

#[test]
fn snapshot_descriptor_roundtrip_and_remount_into_fresh_vfs() {
    let backend = Arc::new(MemoryBucketBackend::new(true));

    // Sandbox 1: mount RW, write & commit an object, capture snapshot descriptor.
    let encoded_snap = {
        let sb1 = TestSandbox::new();
        let h1 = sb1.mount_bucket(
            b"/data",
            Arc::clone(&backend) as Arc<dyn BucketBackend>,
            BucketFsConfig::read_write(99, "ckpt/run1"),
        );
        let fd = sb1
            .vfs
            .open(
                &sb1.thread,
                sb1.ctx,
                &sb1.fds,
                b"/data/result.json",
                OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                0o644,
            )
            .unwrap();
        sb1.vfs
            .write(&sb1.thread, &sb1.fds, fd, br#"{"ok":true}"#)
            .unwrap();
        sb1.vfs.close(&sb1.thread, &sb1.fds, fd).unwrap();

        let snap = h1.snapshot_descriptor();
        assert_eq!(snap.mount_path, "/data");
        assert_eq!(snap.grant_id, 99);
        assert_eq!(snap.prefix, "ckpt/run1/");
        assert!(!snap.read_only);
        snap.encode().unwrap()
    };

    // Sandbox 2 (simulated resume/clone/move): decode descriptor and remount cleanly.
    let decoded = BucketMountSnapshot::decode(&encoded_snap).unwrap();
    let sb2 = TestSandbox::new();
    let _h2 = sb2.mount_bucket(
        decoded.mount_path.as_bytes(),
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::from_snapshot(&decoded),
    );
    let fd = sb2
        .vfs
        .open(
            &sb2.thread,
            sb2.ctx,
            &sb2.fds,
            b"/data/result.json",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb2.read_all(fd), br#"{"ok":true}"#);
    sb2.vfs.close(&sb2.thread, &sb2.fds, fd).unwrap();
}

#[test]
fn multi_mount_isolation_ro_and_rw_in_same_vfs() {
    let sb = TestSandbox::new();
    let ro_backend = Arc::new(MemoryBucketBackend::new(true));
    let rw_backend = Arc::new(MemoryBucketBackend::new(true));
    ro_backend.put_bytes("shared.txt", b"from-ro-bucket".to_vec());

    let _ro = sb.mount_bucket(
        b"/mnt_ro",
        Arc::clone(&ro_backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(10, ""),
    );
    let _rw = sb.mount_bucket(
        b"/mnt_rw",
        Arc::clone(&rw_backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(20, ""),
    );

    // Write same filename in RW mount; RO mount stays isolated and read-only.
    let fd_w = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt_rw/shared.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd_w, b"from-rw-bucket")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_w).unwrap();

    let fd_ro = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt_ro/shared.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let fd_rw = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt_rw/shared.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    assert_eq!(sb.read_all(fd_ro), b"from-ro-bucket");
    assert_eq!(sb.read_all(fd_rw), b"from-rw-bucket");
    sb.vfs.close(&sb.thread, &sb.fds, fd_ro).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_rw).unwrap();

    // RO mount still rejects writes.
    assert_eq!(
        sb.vfs.unlink(&sb.thread, sb.ctx, b"/mnt_ro/shared.txt"),
        Err(Errno::EROFS)
    );
}

#[test]
fn v2_rw_standalone_truncate_zero_publishes_empty_object_and_rejects_unstaged_ftruncate() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true));
    backend.put_bytes("existing.bin", b"non-empty-payload".to_vec());

    let _mnt = sb.mount_bucket(
        b"/data",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(1, ""),
    );

    // ftruncate(fd, 0) on an existing file opened O_RDWR without O_TRUNC must return EOPNOTSUPP.
    let fd_unstaged = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/data/existing.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.ftruncate(&sb.thread, &sb.fds, fd_unstaged, 0),
        Err(Errno::EOPNOTSUPP)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd_unstaged).unwrap();

    // Standalone truncate(path, 0) with no unstaged handle publishes a 0-byte object cleanly.
    sb.vfs
        .truncate(&sb.thread, sb.ctx, b"/data/existing.bin", 0)
        .unwrap();
    assert_eq!(backend.get_bytes("existing.bin").as_deref(), Some(&[][..]));

    let fd_ro = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/data/existing.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert!(sb.read_all(fd_ro).is_empty());
    sb.vfs.close(&sb.thread, &sb.fds, fd_ro).unwrap();
}

#[test]
fn v2_rw_append_enforces_max_staging_bytes_before_download() {
    let sb = TestSandbox::new();
    let backend = Arc::new(MemoryBucketBackend::new(true));
    backend.put_bytes("big.bin", vec![b'A'; 4096]);

    let mut cfg = BucketFsConfig::read_write(1, "");
    cfg.max_staging_bytes = Some(1024);
    let _mnt = sb.mount_bucket(
        b"/data",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        cfg,
    );

    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/data/big.bin",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        ),
        Err(Errno::ENOSPC)
    );
}

#[test]
fn v1_ro_misaligned_present_offset_returns_eio() {
    use rvisor_warden_volume::bucket::{
        BucketError, BucketListPage, BucketObjectMeta, BucketPin, ResolvedBucketRange,
    };
    use std::io::Write;

    struct MisalignedBackend;
    impl BucketBackend for MisalignedBackend {
        fn head_object(&self, _grant_id: u32, key: &str) -> Result<BucketObjectMeta, BucketError> {
            if key == "obj.bin" {
                Ok(BucketObjectMeta {
                    key: key.to_owned(),
                    size: 16,
                    pin: BucketPin::Etag("e1".into()),
                    last_modified_unix_ms: None,
                })
            } else {
                Err(BucketError::NotFound(key.to_owned()))
            }
        }
        fn list_objects(
            &self,
            _grant_id: u32,
            _prefix: &str,
            _delimiter: Option<&str>,
            _continuation_token: Option<&str>,
            _max_keys: Option<u32>,
        ) -> Result<BucketListPage, BucketError> {
            Ok(BucketListPage::default())
        }
        fn resolve_range(
            &self,
            _grant_id: u32,
            _key: &str,
            _pin: &BucketPin,
            offset: u64,
            _len: u64,
        ) -> Result<ResolvedBucketRange, BucketError> {
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(b"0123456789abcdef").unwrap();
            // Intentionally return present_offset > requested offset.
            Ok(ResolvedBucketRange {
                file: f,
                present_offset: offset + 4,
                present_len: 12,
                total_len: 16,
            })
        }
        fn put_object_fd(
            &self,
            _grant_id: u32,
            _key: &str,
            _file: &std::fs::File,
            _offset: u64,
            _len: u64,
        ) -> Result<BucketPin, BucketError> {
            Err(BucketError::ReadOnly)
        }
        fn delete_object(&self, _grant_id: u32, _key: &str) -> Result<(), BucketError> {
            Err(BucketError::ReadOnly)
        }
    }

    let sb = TestSandbox::new();
    let _mnt = sb.mount_bucket(
        b"/data",
        Arc::new(MisalignedBackend),
        BucketFsConfig::read_only(1, ""),
    );
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/data/obj.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(
        sb.vfs.read(&sb.thread, &sb.fds, fd, &mut buf),
        Err(Errno::EIO)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
}
