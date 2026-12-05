#![forbid(unsafe_code)]

//! End-to-end integration tests mounting [`BucketFs`] backed by [`PagerBucketBackend`]
//! inside a real [`rvisor_kernel_fs::Vfs`] talking over a real Unix socket +
//! `rvisor-ring` `RingPair` to a real `PagerDaemon` + `ExternalCache` +
//! `ExternalRangeStore` + `MockS3Server`.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rvisor_blob::{
    BucketMountGrant, BucketUri, ExternalRangeStore, MemoryStore, MockS3Server,
    MultipartUploadConfig, S3Credentials,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, UtimeSpec, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    BucketBackend, BucketFs, BucketFsConfig, BucketFsHandle, BucketFsRegistry, PagerBucketBackend,
    PagerBucketReconnectConfig,
};
use rvisor_worker_pager::{
    ExternalFetcher, ExternalRangeStoreFetcher, PagerAdminClient, PagerClient, PagerConfig,
    PagerDaemon, PlainBlobStore,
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
        let mut names = Vec::new();
        loop {
            let batch = self.vfs.readdir(&self.thread, &self.fds, fd, 128).unwrap();
            if batch.is_empty() {
                break;
            }
            for e in batch {
                let name = String::from_utf8(e.name).unwrap();
                if name != "." && name != ".." {
                    names.push(name);
                }
            }
        }
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
        names.sort();
        names
    }

    fn read_all(&self, fd: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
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

    fn write_all(&self, fd: u32, mut data: &[u8]) {
        while !data.is_empty() {
            let n = self.vfs.write(&self.thread, &self.fds, fd, data).unwrap();
            assert!(n > 0);
            data = &data[n..];
        }
    }
}

fn start_pager_daemon(cache_dir: &Path, sock_path: &Path, admin_sock: &Path) -> PagerDaemon {
    let mut cfg = PagerConfig::new(cache_dir);
    cfg.fetch_unit_bytes = 4096;

    let ext_store = Arc::new(ExternalRangeStore::new_tls());
    let mp_cfg = MultipartUploadConfig::for_testing(4096, 4096).unwrap();
    let fetcher: Arc<dyn ExternalFetcher> =
        Arc::new(ExternalRangeStoreFetcher::new(ext_store).with_multipart_config(mp_cfg));
    let backing = Arc::new(PlainBlobStore(Arc::new(MemoryStore::new())));
    let daemon = PagerDaemon::with_external_fetcher(cfg, backing, fetcher).unwrap();
    daemon.bind_unix(sock_path).unwrap();
    daemon.bind_admin_unix(admin_sock).unwrap();
    daemon
}

fn make_grant(
    uri: &str,
    tenant_id: u64,
    grant_id: u32,
    endpoint: &str,
    creds: S3Credentials,
    read_only: bool,
) -> BucketMountGrant {
    BucketUri::parse(uri)
        .unwrap()
        .into_grant(
            tenant_id,
            grant_id,
            Some(endpoint),
            Some("us-east-1"),
            None,
            creds,
            read_only,
        )
        .unwrap()
}

// ---------------------------------------------------------------------------
// 1. V1 Read-Only E2E over PagerDaemon + ExternalCache + MockS3Server
// ---------------------------------------------------------------------------

#[test]
fn v1_ro_pager_bridge_e2e_sparse_reads_pagination_cache_sharing_and_erofs() {
    let s3 = MockS3Server::start_with_bucket("tenant-bucket", false).unwrap();
    let creds = S3Credentials::new("ak-e2e-ro", "sk-e2e-ro");
    s3.add_credentials(creds.clone());
    s3.set_require_auth(true);

    // 16 KiB deterministic object (4 x 4 KiB fetch units) to verify sparse offset alignment.
    let alpha_data: Vec<u8> = (0usize..16_384)
        .map(|i| ((i.wrapping_mul(37)) ^ (i >> 8).wrapping_mul(13)) as u8)
        .collect();
    s3.put_raw_object("tenant-bucket", "t1/alpha.bin", alpha_data.clone());
    s3.put_raw_object(
        "tenant-bucket",
        "t1/sub/nested/deep.txt",
        b"deep-ok".to_vec(),
    );

    // Seed >300 files in one virtual directory to test automatic ring-safe pagination.
    let mut expected_bigdir = Vec::with_capacity(320);
    for i in 0..320u32 {
        let name = format!("item-{i:04}.txt");
        s3.put_raw_object("tenant-bucket", format!("t1/bigdir/{name}"), b"v".to_vec());
        expected_bigdir.push(name);
    }
    expected_bigdir.sort();

    // Seed an 8 KiB object for concurrent-overwrite detection across fetch units.
    let mut pinned_v1 = vec![0x11u8; 4096];
    pinned_v1.extend_from_slice(&[0x22u8; 4096]);
    s3.put_raw_object("tenant-bucket", "t1/pinned.bin", pinned_v1);

    // Seed tenant 2's prefix.
    s3.put_raw_object("tenant-bucket", "t2/secret.bin", b"tenant2-secret".to_vec());

    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("admin.sock");
    let daemon = start_pager_daemon(&tmp.path().join("cache"), &sock_path, &admin_sock);

    let job_t1_a = JobId::new(1, 1);
    let job_t1_b = JobId::new(1, 2);
    let job_t2 = JobId::new(1, 3);

    let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
    admin
        .register_sandbox(job_t1_a, 100, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_t1_b, 100, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_t2, 200, PlacementEpoch(1), &[])
        .unwrap();

    let t1_grant = make_grant(
        "s3://tenant-bucket/t1/",
        100,
        1,
        &s3.endpoint(),
        creds.clone(),
        true,
    );
    let t2_grant = make_grant(
        "s3://tenant-bucket/t2/",
        200,
        1,
        &s3.endpoint(),
        creds,
        true,
    );

    admin.add_bucket_grant(job_t1_a, &t1_grant).unwrap();
    admin.add_bucket_grant(job_t1_b, &t1_grant).unwrap();
    admin.add_bucket_grant(job_t2, &t2_grant).unwrap();

    let backend_a = Arc::new(PagerBucketBackend::connect_unix(job_t1_a, &sock_path).unwrap());
    let backend_b = Arc::new(PagerBucketBackend::connect_unix(job_t1_b, &sock_path).unwrap());
    let backend_t2 = Arc::new(PagerBucketBackend::connect_unix(job_t2, &sock_path).unwrap());

    let sb_a = TestSandbox::new();
    let sb_b = TestSandbox::new();
    let sb_t2 = TestSandbox::new();

    let _h_a = sb_a.mount_bucket(
        b"/bucket",
        Arc::clone(&backend_a) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(1, "t1"),
    );
    let _h_b = sb_b.mount_bucket(
        b"/bucket",
        Arc::clone(&backend_b) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(1, "t1"),
    );
    // Tenant 2 tries to mount tenant 1's prefix using its own grant 1 (scoped to t2/).
    let _h_t2 = sb_t2.mount_bucket(
        b"/bucket",
        Arc::clone(&backend_t2) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_only(1, "t1"),
    );

    // 1. Multi-chunk pread at non-zero offsets spanning 4 KiB fetch units.
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/bucket/alpha.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    let mut chunk0 = vec![0u8; 4096];
    assert_eq!(
        sb_a.vfs
            .pread(&sb_a.thread, &sb_a.fds, fd_a, 0, &mut chunk0)
            .unwrap(),
        4096
    );
    assert_eq!(chunk0, alpha_data[0..4096]);

    let mut chunk1 = vec![0u8; 4096];
    assert_eq!(
        sb_a.vfs
            .pread(&sb_a.thread, &sb_a.fds, fd_a, 4096, &mut chunk1)
            .unwrap(),
        4096
    );
    assert_eq!(chunk1, alpha_data[4096..8192]);

    let mut cross = vec![0u8; 6000];
    assert_eq!(
        sb_a.vfs
            .pread(&sb_a.thread, &sb_a.fds, fd_a, 7000, &mut cross)
            .unwrap(),
        6000
    );
    assert_eq!(cross, alpha_data[7000..13_000]);

    // Full sequential read populates every fetch unit in ExternalCache.
    assert_eq!(sb_a.read_all(fd_a), alpha_data);
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a).unwrap();

    // 2. Nested virtual directory enumeration + >300-entry paginated directory.
    assert_eq!(
        sb_a.list_names(b"/bucket"),
        vec!["alpha.bin", "bigdir", "pinned.bin", "sub"]
    );
    assert_eq!(sb_a.list_names(b"/bucket/sub"), vec!["nested"]);
    assert_eq!(sb_a.list_names(b"/bucket/sub/nested"), vec!["deep.txt"]);
    assert_eq!(sb_a.list_names(b"/bucket/bigdir"), expected_bigdir);

    // 3. Same-tenant sandbox B reads from shared ExternalCache with zero upstream S3 requests.
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/bucket/alpha.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let reqs_before_b_read = s3.request_count();
    let read_b = sb_b.read_all(fd_b);
    assert_eq!(read_b, alpha_data);
    assert_eq!(
        s3.request_count(),
        reqs_before_b_read,
        "second sandbox of same tenant must read cached bytes with zero S3 requests"
    );
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    // Tenant 2 is isolated from tenant 1's prefix.
    let t2_err = sb_t2
        .vfs
        .open(
            &sb_t2.thread,
            sb_t2.ctx,
            &sb_t2.fds,
            b"/bucket/alpha.bin",
            OpenFlags::RDONLY,
            0,
        )
        .expect_err("tenant 2 must not access tenant 1 prefix");
    assert!(matches!(t2_err, Errno::EACCES | Errno::ENOENT));

    // 4. Concurrent external S3 overwrite mid-read -> Errno::EIO (zero torn reads).
    let fd_pin = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/bucket/pinned.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut first_half = vec![0u8; 4096];
    assert_eq!(
        sb_a.vfs
            .pread(&sb_a.thread, &sb_a.fds, fd_pin, 0, &mut first_half)
            .unwrap(),
        4096
    );
    assert_eq!(first_half, vec![0x11u8; 4096]);

    // External writer overwrites pinned.bin in S3.
    s3.put_raw_object("tenant-bucket", "t1/pinned.bin", vec![0x99u8; 8192]);

    let mut second_half = vec![0u8; 4096];
    assert_eq!(
        sb_a.vfs
            .pread(&sb_a.thread, &sb_a.fds, fd_pin, 4096, &mut second_half),
        Err(Errno::EIO)
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_pin).unwrap();

    // 5. All mutating syscalls on RO mount return EROFS.
    assert_eq!(
        sb_a.vfs.open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/bucket/alpha.bin",
            OpenFlags::WRONLY,
            0,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs.open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/bucket/new.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT,
            0o644,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs
            .mkdir(&sb_a.thread, sb_a.ctx, b"/bucket/newdir", 0o755),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs
            .unlink(&sb_a.thread, sb_a.ctx, b"/bucket/alpha.bin"),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs.rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/bucket/alpha.bin",
            b"/bucket/moved.bin",
            0,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs
            .truncate(&sb_a.thread, sb_a.ctx, b"/bucket/alpha.bin", 0),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs
            .chmod(&sb_a.thread, sb_a.ctx, b"/bucket/alpha.bin", 0o600),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs.chown(
            &sb_a.thread,
            sb_a.ctx,
            b"/bucket/alpha.bin",
            Some(1000),
            None,
            true,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_a.vfs.utimens(
            &sb_a.thread,
            sb_a.ctx,
            b"/bucket/alpha.bin",
            UtimeSpec::Now,
            UtimeSpec::Now,
            true,
        ),
        Err(Errno::EROFS)
    );

    backend_a.client().lock().unwrap().close();
    backend_b.client().lock().unwrap().close();
    backend_t2.client().lock().unwrap().close();
    daemon.shutdown();
}

// ---------------------------------------------------------------------------
// 2. V2 Read/Write E2E over PagerDaemon + ExternalRangeStore + MockS3Server
// ---------------------------------------------------------------------------

#[test]
fn v2_rw_pager_bridge_e2e_single_put_multipart_append_truncate_unlink_and_unsupported() {
    let s3 = MockS3Server::start_with_bucket("rw-bucket", false).unwrap();
    let creds = S3Credentials::new("ak-e2e-rw", "sk-e2e-rw");
    s3.add_credentials(creds.clone());
    s3.set_require_auth(true);

    s3.put_raw_object("rw-bucket", "ws/existing.txt", b"initial-".to_vec());

    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("admin.sock");
    let daemon = start_pager_daemon(&tmp.path().join("cache"), &sock_path, &admin_sock);

    let job_id = JobId::new(2, 1);
    let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
    admin
        .register_sandbox(job_id, 300, PlacementEpoch(1), &[])
        .unwrap();
    let rw_grant = make_grant("s3://rw-bucket/ws/", 300, 1, &s3.endpoint(), creds, false);
    admin.add_bucket_grant(job_id, &rw_grant).unwrap();

    // Exercise `from_client` construction mode with a shared `Arc<Mutex<PagerClient>>`.
    let shared_client = Arc::new(Mutex::new(
        PagerClient::connect_unix(job_id, &sock_path).unwrap(),
    ));
    let backend = Arc::new(PagerBucketBackend::from_client(Arc::clone(&shared_client)));

    let sb = TestSandbox::new();
    let _handle = sb.mount_bucket(
        b"/rw",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(1, "ws"),
    );

    // 1. Single PUT (<= 4 KiB threshold): create + sequential writes + fsync.
    let fd_small = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/small.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.write_all(fd_small, b"hello ");
    sb.write_all(fd_small, b"pager-bridge");
    sb.vfs
        .fsync(&sb.thread, &sb.fds, fd_small as i32, false)
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_small).unwrap();

    let fd_small_ro = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/small.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(fd_small_ro), b"hello pager-bridge");
    sb.vfs.close(&sb.thread, &sb.fds, fd_small_ro).unwrap();

    // 2. Multipart Upload (> 4 KiB threshold): create + write 10 KiB + close.
    let large_payload: Vec<u8> = (0usize..10_000)
        .map(|i| ((i.wrapping_mul(11)) & 0xFF) as u8)
        .collect();
    let fd_large = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/large.bin",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.write_all(fd_large, &large_payload);
    sb.vfs.close(&sb.thread, &sb.fds, fd_large).unwrap();
    assert_eq!(s3.active_multipart_uploads(), 0);

    let fd_large_ro = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/large.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(fd_large_ro), large_payload);
    sb.vfs.close(&sb.thread, &sb.fds, fd_large_ro).unwrap();

    // 3. O_APPEND onto existing S3 object + close flushes concatenated object.
    let fd_app = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/existing.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    sb.write_all(fd_app, b"appended");
    sb.vfs.close(&sb.thread, &sb.fds, fd_app).unwrap();

    let fd_app_ro = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/existing.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(fd_app_ro), b"initial-appended");
    sb.vfs.close(&sb.thread, &sb.fds, fd_app_ro).unwrap();

    // 4. truncate(path, 0) publishes 0-byte object; unlink deletes from S3 and invalidates cache.
    sb.vfs
        .truncate(&sb.thread, sb.ctx, b"/rw/existing.txt", 0)
        .unwrap();
    let fd_empty = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/rw/existing.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert!(sb.read_all(fd_empty).is_empty());
    sb.vfs.close(&sb.thread, &sb.fds, fd_empty).unwrap();

    assert!(daemon.external_cache().tenant_bytes(300) > 0);
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/rw/small.txt").unwrap();
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/rw/large.bin").unwrap();
    assert_eq!(daemon.external_cache().tenant_bytes(300), 0);
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/rw/small.txt"),
        Err(Errno::ENOENT)
    );

    // 5. Unsupported operations: mid-file random pwrite, symlink, rename, hardlink.
    let fd_seq = sb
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
    sb.write_all(fd_seq, b"abcdef");
    assert_eq!(
        sb.vfs.pwrite(&sb.thread, &sb.fds, fd_seq, 2, b"XX"),
        Err(Errno::EOPNOTSUPP)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd_seq).unwrap();

    assert_eq!(
        sb.vfs
            .symlink(&sb.thread, sb.ctx, b"/rw/seq.bin", b"/rw/sym.bin"),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/rw/seq.bin", b"/rw/renamed.bin", 0),
        Err(Errno::EOPNOTSUPP)
    );
    let link_err = sb
        .vfs
        .link(&sb.thread, sb.ctx, b"/rw/seq.bin", b"/rw/hard.bin")
        .expect_err("hard links must be refused");
    assert!(matches!(link_err, Errno::EPERM | Errno::EOPNOTSUPP));

    shared_client.lock().unwrap().close();
    daemon.shutdown();
}

// ---------------------------------------------------------------------------
// 3. Pager Daemon Restart & Transparent Reconnect
// ---------------------------------------------------------------------------

#[test]
fn pager_daemon_restart_transparent_reconnect_through_mounted_bucket_fs() {
    let s3 = MockS3Server::start_with_bucket("restart-bucket", false).unwrap();
    let creds = S3Credentials::new("ak-e2e-restart", "sk-e2e-restart");
    s3.add_credentials(creds.clone());
    s3.set_require_auth(true);

    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("admin.sock");
    let cache_dir = tmp.path().join("cache");

    let job_id = JobId::new(3, 1);
    let grant = make_grant(
        "s3://restart-bucket/app/",
        400,
        1,
        &s3.endpoint(),
        creds,
        false,
    );

    // Start pager daemon #1 and register sandbox + grant.
    let daemon1 = start_pager_daemon(&cache_dir, &sock_path, &admin_sock);
    {
        let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
        admin
            .register_sandbox(job_id, 400, PlacementEpoch(1), &[])
            .unwrap();
        admin.add_bucket_grant(job_id, &grant).unwrap();
    }

    let reconnect_cfg = PagerBucketReconnectConfig {
        max_attempts: 20,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(25),
    };
    let backend = Arc::new(
        PagerBucketBackend::connect_unix_with_reconnect(job_id, &sock_path, reconnect_cfg).unwrap(),
    );

    let sb = TestSandbox::new();
    let handle = sb.mount_bucket(
        b"/mnt",
        Arc::clone(&backend) as Arc<dyn BucketBackend>,
        BucketFsConfig::read_write(1, "app"),
    );

    // Write & read before restart.
    let fd_w1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt/before.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.write_all(fd_w1, b"written-before-restart");
    sb.vfs.close(&sb.thread, &sb.fds, fd_w1).unwrap();
    assert_eq!(backend.reconnect_count(), 0);

    // Shut down pager daemon #1 completely and drop it to release the cache-dir lock.
    daemon1.shutdown();
    drop(daemon1);
    let _ = std::fs::remove_file(&sock_path);
    let _ = std::fs::remove_file(&admin_sock);

    // Start fresh pager daemon #2 on the same socket paths and re-register sandbox + grant.
    let daemon2 = start_pager_daemon(&cache_dir, &sock_path, &admin_sock);
    {
        let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
        admin
            .register_sandbox(job_id, 400, PlacementEpoch(1), &[])
            .unwrap();
        admin.add_bucket_grant(job_id, &grant).unwrap();
    }

    // Force fresh backend RPCs through the SAME mounted BucketFs without remounting.
    handle.invalidate_metadata_cache();

    let fd_r = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt/before.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(fd_r), b"written-before-restart");
    sb.vfs.close(&sb.thread, &sb.fds, fd_r).unwrap();

    // Subsequent write through the reconnected session also succeeds.
    let fd_w2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt/after.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb.write_all(fd_w2, b"written-after-restart");
    sb.vfs.close(&sb.thread, &sb.fds, fd_w2).unwrap();

    let fd_r2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/mnt/after.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(fd_r2), b"written-after-restart");
    sb.vfs.close(&sb.thread, &sb.fds, fd_r2).unwrap();

    assert!(
        backend.reconnect_count() >= 1,
        "expected transparent reconnect after pager daemon restart"
    );

    backend.client().lock().unwrap().close();
    daemon2.shutdown();
}
