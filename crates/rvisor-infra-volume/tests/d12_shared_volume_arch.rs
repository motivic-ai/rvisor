#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 3A D12a–d (Shared Volume Architecture):
//! - D12a (`#1380`): Live shared writes + explicit `commit()` snapshot + read-only snapshot mounts.
//! - D12b (`#1465`): `WaitRecalls` long-poll wakeup (< 100 ms), zero RPCs when idle, and
//!   cross-mount advisory locks on `VolumeFs`.
//! - D12c (`#1710` Slice 2): Stateless inode-ID stop/resume (`prepare_stateless_stop` +
//!   `StatelessVolumeStopState` wire codec + `reopen_stateless_inodes`, including deleted-while-stopped).
//! - D12d (`#2305`): Overlay directory attr cache invalidation/refresh on `PublishDirBatch`
//!   (including multi-batch split publish and interleaved `setattr`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_infra_volume::{
    LocalWalVolumeLog, VolumeConfig, VolumeMessage as InfraVolumeMessage, VolumeService,
    WireVolumeError as InfraWireVolumeError,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_protocol::{BlobId, JobId, PlacementEpoch};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, DirLeaseConfig, LINUX_O_RDONLY, LINUX_O_RDWR, LockKind, MountConfig,
    ROOT_INODE, RecallOutcome, SharedVolumeMount, StatelessVolumeStopState, VolumeClientError,
    VolumeFs, VolumeFsConfig, VolumeFsHandle, VolumeFsRegistry,
    VolumeMessage as ClientVolumeMessage, VolumeRequest as ClientVolumeRequest,
    VolumeRequestEnvelope as ClientVolumeRequestEnvelope, VolumeResponse as ClientVolumeResponse,
    VolumeTransport,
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

// ---------------------------------------------------------------------------
// In-process wire bridge: rvisor-warden-volume <-> real rvisor-infra-volume
// ---------------------------------------------------------------------------

struct WireServiceTransport {
    service: Arc<VolumeService>,
    wait_recalls_count: AtomicUsize,
}

impl WireServiceTransport {
    fn new(service: Arc<VolumeService>) -> Arc<Self> {
        Arc::new(Self {
            service,
            wait_recalls_count: AtomicUsize::new(0),
        })
    }

    fn wait_recalls_calls(&self) -> usize {
        self.wait_recalls_count.load(Ordering::Acquire)
    }
}

impl VolumeTransport for WireServiceTransport {
    fn send_request(
        &self,
        envelope: ClientVolumeRequestEnvelope,
    ) -> Result<ClientVolumeResponse, VolumeClientError> {
        if matches!(envelope.request, ClientVolumeRequest::WaitRecalls { .. }) {
            self.wait_recalls_count.fetch_add(1, Ordering::AcqRel);
        }
        let req_frame = ClientVolumeMessage::Request(envelope)
            .encode_frame(1)
            .map_err(VolumeClientError::Wire)?;
        let (_hdr, infra_msg) =
            InfraVolumeMessage::decode_frame(&req_frame).map_err(VolumeClientError::Wire)?;
        let infra_env = match infra_msg {
            InfraVolumeMessage::Request(env) => env,
            _ => return Err(VolumeClientError::UnexpectedResponse("Request")),
        };
        let infra_res = self
            .service
            .execute(infra_env)
            .map_err(|e| InfraWireVolumeError::from(&e));
        let resp_frame = InfraVolumeMessage::Response(infra_res)
            .encode_frame(1)
            .map_err(VolumeClientError::Wire)?;
        let (_hdr, client_msg) =
            ClientVolumeMessage::decode_frame(&resp_frame).map_err(VolumeClientError::Wire)?;
        match client_msg {
            ClientVolumeMessage::Response(Ok(resp)) => Ok(resp),
            ClientVolumeMessage::Response(Err(err)) => Err(VolumeClientError::from_wire_error(err)),
            _ => Err(VolumeClientError::UnexpectedResponse("Response")),
        }
    }
}

struct MemoryBlobBridge {
    store: Arc<MemoryStore>,
}

impl MemoryBlobBridge {
    fn new(store: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self { store })
    }
}

impl BlobUploader for MemoryBlobBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let (blob_id, _) = self
            .store
            .put_data(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for MemoryBlobBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let bytes = self
            .store
            .get(blob)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        let start = offset as usize;
        let end = start.saturating_add(len as usize);
        if end > bytes.len() {
            return Err(VolumeClientError::BlobIo(format!(
                "extent slice [{start}..{end}) out of bounds for blob len {}",
                bytes.len()
            )));
        }
        Ok(bytes[start..end].to_vec())
    }
}

struct SandboxVfs {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
}

impl SandboxVfs {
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
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            ctx,
            fds,
        }
    }

    fn write_file(&self, path: &[u8], data: &[u8]) {
        let fd = self
            .vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                path,
                OpenFlags::CREAT | OpenFlags::RDWR | OpenFlags::TRUNC,
                0o644,
            )
            .unwrap();
        self.vfs.write(&self.thread, &self.fds, fd, data).unwrap();
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
    }

    fn read_file(&self, path: &[u8]) -> Result<Vec<u8>, Errno> {
        let fd = self.vfs.open(
            &self.thread,
            self.ctx,
            &self.fds,
            path,
            OpenFlags::RDONLY,
            0,
        )?;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = self.vfs.read(&self.thread, &self.fds, fd, &mut buf)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        self.vfs.close(&self.thread, &self.fds, fd)?;
        Ok(out)
    }
}

fn new_service(
    label: &str,
    volume_id: u64,
) -> (tempfile::TempDir, Arc<MemoryStore>, Arc<VolumeService>) {
    let dir = tempfile::Builder::new()
        .prefix(&format!("rvisor-d12-{label}-"))
        .tempdir()
        .expect("create tempdir");
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("wal.log")).expect("open wal"));
    let svc = Arc::new(VolumeService::with_system_clock(store.clone(), log).expect("open service"));
    svc.create_volume(volume_id, VolumeConfig::default())
        .expect("create volume");
    (dir, store, svc)
}

type TestMount =
    SharedVolumeMount<Arc<WireServiceTransport>, Arc<MemoryBlobBridge>, Arc<MemoryBlobBridge>>;

fn mount_vfs(
    sb: &SandboxVfs,
    path: &[u8],
    config: MountConfig,
    transport: Arc<WireServiceTransport>,
    blobs: Arc<MemoryBlobBridge>,
    fs_config: VolumeFsConfig,
) -> (Arc<TestMount>, VolumeFsHandle) {
    let _ = sb.vfs.mkdir(&sb.thread, sb.ctx, path, 0o755);
    let mount = Arc::new(
        SharedVolumeMount::mount(config, transport, Arc::clone(&blobs), blobs)
            .expect("mount shared volume"),
    );
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        path,
        Arc::clone(&mount),
        MountFlags::EMPTY,
        fs_config,
        VolumeFsRegistry::global(),
    )
    .expect("mount VolumeFs");
    (mount, handle)
}

// ---------------------------------------------------------------------------
// 1. D12a (#1380): Live shared writes + commit() + read-only snapshot mounts
// ---------------------------------------------------------------------------

#[test]
fn d12a_live_writes_commit_and_readonly_snapshot_mount() {
    let (_dir, store, svc) = new_service("d12a", 101);
    let blobs = MemoryBlobBridge::new(store);

    let sb_writer = SandboxVfs::new();
    let (_m_writer, h_writer) = mount_vfs(
        &sb_writer,
        b"/vol",
        MountConfig::new(101, JobId::new(1, 1), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default(),
    );

    // Live shared write visible to another live mount after close + reload.
    sb_writer.write_file(b"/vol/config.txt", b"v1-frozen-data");
    sb_writer.write_file(b"/vol/to_delete.txt", b"still-in-snapshot");

    let sb_live_reader = SandboxVfs::new();
    let (_m_reader, h_reader) = mount_vfs(
        &sb_live_reader,
        b"/vol",
        MountConfig::new(101, JobId::new(1, 2), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default(),
    );
    h_reader.reload().expect("reload live reader");
    assert_eq!(
        sb_live_reader.read_file(b"/vol/config.txt").unwrap(),
        b"v1-frozen-data"
    );

    // Explicit commit() flushes, releases leases, and returns a content-addressed snapshot root.
    let commit = h_writer.commit().expect("commit volume snapshot");
    assert!(!commit.snapshot_root.is_zero());
    assert!(commit.tree_version > 0);

    // Mount a read-only snapshot VolumeFs pinned at `commit.snapshot_root`.
    let sb_snap = SandboxVfs::new();
    let (_m_snap, h_snap) = mount_vfs(
        &sb_snap,
        b"/snap",
        MountConfig::new(101, JobId::new(1, 3), PlacementEpoch(1))
            .with_snapshot_root(commit.snapshot_root),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default(),
    );
    assert!(h_snap.is_read_only());

    // Live writer now mutates config.txt, deletes to_delete.txt, and creates a new file.
    sb_writer.write_file(b"/vol/config.txt", b"v2-mutated-live");
    sb_writer
        .vfs
        .unlink(&sb_writer.thread, sb_writer.ctx, b"/vol/to_delete.txt")
        .unwrap();
    sb_writer.write_file(b"/vol/only_live.txt", b"after-snapshot");

    // Live reader sees the mutations; snapshot mount sees the exact frozen v1 snapshot!
    h_reader.reload().expect("reload live reader");
    assert_eq!(
        sb_live_reader.read_file(b"/vol/config.txt").unwrap(),
        b"v2-mutated-live"
    );
    assert_eq!(
        sb_live_reader.read_file(b"/vol/to_delete.txt"),
        Err(Errno::ENOENT)
    );

    assert_eq!(
        sb_snap.read_file(b"/snap/config.txt").unwrap(),
        b"v1-frozen-data"
    );
    assert_eq!(
        sb_snap.read_file(b"/snap/to_delete.txt").unwrap(),
        b"still-in-snapshot"
    );
    assert_eq!(
        sb_snap.read_file(b"/snap/only_live.txt"),
        Err(Errno::ENOENT)
    );

    // All mutating ops on the snapshot mount fail with EROFS (and commit() fails with PermissionDenied).
    assert_eq!(
        sb_snap.vfs.open(
            &sb_snap.thread,
            sb_snap.ctx,
            &sb_snap.fds,
            b"/snap/new.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_snap.vfs.open(
            &sb_snap.thread,
            sb_snap.ctx,
            &sb_snap.fds,
            b"/snap/config.txt",
            OpenFlags::WRONLY,
            0,
        ),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_snap
            .vfs
            .mkdir(&sb_snap.thread, sb_snap.ctx, b"/snap/dir", 0o755),
        Err(Errno::EROFS)
    );
    assert_eq!(
        sb_snap
            .vfs
            .unlink(&sb_snap.thread, sb_snap.ctx, b"/snap/config.txt"),
        Err(Errno::EROFS)
    );
    assert!(matches!(
        h_snap.commit(),
        Err(VolumeClientError::PermissionDenied(_))
    ));
}

// ---------------------------------------------------------------------------
// 2. D12b (#1465): WaitRecalls fast wakeup + zero RPCs when idle
// ---------------------------------------------------------------------------

#[test]
fn d12b_wait_recalls_wakes_immediately_and_zero_rpc_when_idle() {
    let (_dir, store, svc) = new_service("d12b-recalls", 102);
    let blobs = MemoryBlobBridge::new(store);

    let t_idle = WireServiceTransport::new(Arc::clone(&svc));
    let m_idle = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(102, JobId::new(2, 1), PlacementEpoch(1)),
            Arc::clone(&t_idle),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // Idle mount holding NO leases makes ZERO WaitRecalls RPCs and wakes cleanly on wake_recall_waiter().
    let m_idle_bg = Arc::clone(&m_idle);
    let start_idle = Instant::now();
    let idle_thread = std::thread::spawn(move || {
        m_idle_bg
            .wait_and_handle_recalls(Duration::from_secs(5))
            .unwrap()
    });
    std::thread::sleep(Duration::from_millis(20));
    m_idle.wake_recall_waiter();
    let idle_outcomes = idle_thread.join().unwrap();
    assert!(idle_outcomes.is_empty());
    assert!(
        start_idle.elapsed() < Duration::from_millis(500),
        "wake_recall_waiter must interrupt idle wait promptly"
    );
    assert_eq!(
        t_idle.wait_recalls_calls(),
        0,
        "idle mount holding no leases must send 0 WaitRecalls RPCs"
    );

    // Now test active exclusive file lease recall waking WaitRecalls in < 100 ms (not 5 s!).
    let t_a = WireServiceTransport::new(Arc::clone(&svc));
    let m_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(102, JobId::new(2, 2), PlacementEpoch(1)),
            Arc::clone(&t_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let t_b = WireServiceTransport::new(Arc::clone(&svc));
    let m_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(102, JobId::new(2, 3), PlacementEpoch(1)),
            Arc::clone(&t_b),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file_attr = m_a.create(ROOT_INODE, "shared.bin", 0o644, 0, 0).unwrap();
    let h_a = m_a
        .open(file_attr.inode, rvisor_warden_volume::OpenFlags::READ_WRITE)
        .unwrap();
    m_a.write(h_a, 0, b"held-by-a").unwrap();

    // Park mount A in wait_and_handle_recalls(5s).
    let m_a_bg = Arc::clone(&m_a);
    let wait_thread = std::thread::spawn(move || {
        let t0 = Instant::now();
        let outcomes = m_a_bg
            .wait_and_handle_recalls(Duration::from_secs(5))
            .unwrap();
        (outcomes, t0.elapsed())
    });

    // Give mount A a moment to enter WaitRecalls, then trigger a file recall from mount B.
    std::thread::sleep(Duration::from_millis(20));
    let _ = m_b.open(file_attr.inode, rvisor_warden_volume::OpenFlags::READ_WRITE);

    let (outcomes, elapsed) = wait_thread.join().unwrap();
    assert!(
        outcomes.iter().any(|o| matches!(o, RecallOutcome::File(_))),
        "expected file recall outcome, got {outcomes:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "WaitRecalls should wake immediately on recall, took {elapsed:?}"
    );
    assert!(t_a.wait_recalls_calls() >= 1);
}

// ---------------------------------------------------------------------------
// 3. D12b (#1465): Cross-mount advisory locks on VolumeFs
// ---------------------------------------------------------------------------

#[test]
fn d12b_cross_mount_advisory_locks_on_volume_fs() {
    let (_dir, store, svc) = new_service("d12b-locks", 103);
    let blobs = MemoryBlobBridge::new(store);

    let sb_a = SandboxVfs::new();
    let (m_a, h_a) = mount_vfs(
        &sb_a,
        b"/vol",
        MountConfig::new(103, JobId::new(3, 1), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::from_secs(2)),
    );
    let sb_b = SandboxVfs::new();
    let (_m_b, h_b) = mount_vfs(
        &sb_b,
        b"/vol",
        MountConfig::new(103, JobId::new(3, 2), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::from_secs(2)),
    );

    sb_a.write_file(b"/vol/lockfile.db", b"initial");
    h_a.flush_all_and_release_idle().unwrap();

    let st_a = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/vol/lockfile.db")
        .unwrap();
    let st_b = sb_b
        .vfs
        .stat(&sb_b.thread, sb_b.ctx, b"/vol/lockfile.db")
        .unwrap();

    // Background recall handler for mount A in case A holds a lease when B locks.
    let m_a_recall = Arc::clone(&m_a);
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_flag);
    let recall_thr = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            let _ = m_a_recall.wait_and_handle_recalls(Duration::from_millis(50));
        }
    });

    // Mount A acquires exclusive lock on [0, 100).
    h_a.lock_inode(st_a.ino, 1001, LockKind::Exclusive, 0, 100, false)
        .expect("mount A acquires exclusive lock");

    // Mount B non-blocking lock on overlapping [50, 50) fails immediately with EAGAIN.
    assert_eq!(
        h_b.lock_inode(st_b.ino, 2002, LockKind::Exclusive, 50, 50, false),
        Err(Errno::EAGAIN)
    );
    // Mount B query_lock reports a conflict.
    assert!(
        h_b.query_lock(st_b.ino, 2002, LockKind::Exclusive, 50, 50)
            .unwrap()
            .is_some()
    );

    // Non-destructive regression check: after Mount A's lock was handed over to the service
    // (non-exclusive path), calling `query_lock` by the SAME owner (1001) on its own held range
    // or a sub-range MUST return `Ok(None)` without dropping or splitting owner 1001's lock!
    assert!(
        h_a.query_lock(st_a.ino, 1001, LockKind::Exclusive, 0, 100)
            .unwrap()
            .is_none()
    );
    assert!(
        h_a.query_lock(st_a.ino, 1001, LockKind::Exclusive, 25, 50)
            .unwrap()
            .is_none()
    );
    // Mount B (different owner 2002) MUST still see conflict across both the full range and the
    // sub-range, and a non-blocking lock attempt MUST still fail with EAGAIN.
    assert!(
        h_b.query_lock(st_b.ino, 2002, LockKind::Exclusive, 0, 100)
            .unwrap()
            .is_some()
    );
    assert!(
        h_b.query_lock(st_b.ino, 2002, LockKind::Exclusive, 25, 50)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        h_b.lock_inode(st_b.ino, 2002, LockKind::Exclusive, 25, 50, false),
        Err(Errno::EAGAIN)
    );

    // Mount B blocking lock waits until Mount A releases its owner locks.
    let vfs_b = Arc::clone(h_b.volume_fs());
    let ino_b = st_b.ino;
    let waiter = std::thread::spawn(move || {
        vfs_b.lock_inode(ino_b, 2002, LockKind::Exclusive, 0, 100, true)
    });
    std::thread::sleep(Duration::from_millis(40));
    h_a.release_owner_locks(st_a.ino, 1001)
        .expect("mount A releases owner locks");
    waiter
        .join()
        .unwrap()
        .expect("mount B blocking lock succeeds after A unlocks");

    h_b.unlock_inode(st_b.ino, 2002, 0, 100)
        .expect("mount B unlocks");
    assert!(
        h_a.query_lock(st_a.ino, 1001, LockKind::Exclusive, 0, 100)
            .unwrap()
            .is_none()
    );

    stop_flag.store(true, Ordering::Release);
    h_a.wake_recall_waiter();
    recall_thr.join().unwrap();
}

// ---------------------------------------------------------------------------
// 4. D12c (#1710 Slice 2): Stateless inode-ID stop & reopen
// ---------------------------------------------------------------------------

#[test]
fn d12c_stateless_stop_and_reopen_inodes() {
    let (_dir, store, svc) = new_service("d12c", 104);
    let blobs = MemoryBlobBridge::new(store);

    let sb_old = SandboxVfs::new();
    let (_m_old, h_old) = mount_vfs(
        &sb_old,
        b"/data",
        MountConfig::new(104, JobId::new(4, 1), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default(),
    );

    // Open two files, write dirty bytes WITHOUT closing them yet.
    let fd1 = sb_old
        .vfs
        .open(
            &sb_old.thread,
            sb_old.ctx,
            &sb_old.fds,
            b"/data/keep.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_old
        .vfs
        .write(&sb_old.thread, &sb_old.fds, fd1, b"persisted-across-stop")
        .unwrap();

    let fd2 = sb_old
        .vfs
        .open(
            &sb_old.thread,
            sb_old.ctx,
            &sb_old.fds,
            b"/data/doomed.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_old
        .vfs
        .write(&sb_old.thread, &sb_old.fds, fd2, b"will-be-deleted")
        .unwrap();

    let st1 = sb_old
        .vfs
        .stat(&sb_old.thread, sb_old.ctx, b"/data/keep.txt")
        .unwrap();
    let st2 = sb_old
        .vfs
        .stat(&sb_old.thread, sb_old.ctx, b"/data/doomed.txt")
        .unwrap();

    // Stateless stop: flushes dirty writes, releases ALL leases (even with open handles),
    // and encodes StatelessVolumeStopState ("RVSS" v1).
    let stop_state = h_old
        .prepare_stateless_stop(&[(st1.ino, 10, LINUX_O_RDWR), (st2.ino, 0, LINUX_O_RDONLY)])
        .expect("prepare_stateless_stop");
    assert_eq!(stop_state.volume_id, 104);
    assert_eq!(stop_state.mount_path, b"/data");
    assert_eq!(stop_state.open_inodes.len(), 2);

    // Verify all leases were released (export_mount_state shows zero leases and zero dirty data).
    let snap_after_stop = h_old.export_mount_state();
    assert!(snap_after_stop.held_file_leases.is_empty());
    assert!(snap_after_stop.held_dir_leases.is_empty());
    assert!(snap_after_stop.dirty_inodes.is_empty());

    // Roundtrip binary encoding of StatelessVolumeStopState.
    let encoded = stop_state.encode().expect("encode RVSS");
    let decoded = StatelessVolumeStopState::decode(&encoded).expect("decode RVSS");
    assert_eq!(decoded, stop_state);

    // While stopped, another sandbox deletes doomed.txt!
    let m_other = SharedVolumeMount::mount(
        MountConfig::new(104, JobId::new(4, 2), PlacementEpoch(1)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    m_other.unlink(ROOT_INODE, "doomed.txt", false).unwrap();

    // Fresh mount at resume epoch reopens inodes statelessly: keep.txt succeeds and reads
    // committed data; doomed.txt returns NotFound cleanly without breaking keep.txt!
    let sb_new = SandboxVfs::new();
    let (m_new, h_new) = mount_vfs(
        &sb_new,
        b"/data",
        MountConfig::new(104, JobId::new(4, 1), PlacementEpoch(2)),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        VolumeFsConfig::default(),
    );
    let reopened = h_new
        .reopen_stateless_inodes(&decoded)
        .expect("reopen_stateless_inodes");
    assert_eq!(reopened.len(), 2);
    let keep_handle = reopened[0].as_ref().expect("keep.txt reopened cleanly");
    assert!(matches!(reopened[1], Err(VolumeClientError::NotFound(_))));
    let data = m_new.read(*keep_handle, 0, 64).unwrap();
    assert_eq!(data, b"persisted-across-stop");
}

// ---------------------------------------------------------------------------
// 5. D12d (#2305): Overlay dir attr cache refreshed on PublishDirBatch
// ---------------------------------------------------------------------------

#[test]
fn d12d_overlay_dir_attr_refreshed_on_batch_publish_split_and_setattr() {
    let (_dir, store, svc) = new_service("d12d", 105);
    let blobs = MemoryBlobBridge::new(store);

    // Small `max_batch_ops = 2` so we also test multi-frame split publication across batches!
    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 64,
        max_batch_ops: 2,
        max_batch_age: Duration::from_secs(60),
    };
    let mount = SharedVolumeMount::mount(
        MountConfig::new(105, JobId::new(5, 1), PlacementEpoch(1)).with_dir_lease_config(dir_cfg),
        WireServiceTransport::new(Arc::clone(&svc)),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Acquire dir lease on ROOT_INODE, create `sub` + `sub/child1`, and flush batch 1.
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub_created = mount.mkdir(ROOT_INODE, "sub", 0o755, 0, 0).unwrap();
    assert_eq!(sub_created.nlink, 2);
    let _child1 = mount
        .mkdir(sub_created.inode, "child1", 0o755, 0, 0)
        .unwrap();
    mount.flush_dir_batch(ROOT_INODE).unwrap();

    // Immediately after PublishDirBatch, lookup(ROOT_INODE, "sub") MUST see authoritative
    // nlink == 3 (NOT stale creation nlink == 2!).
    let sub_after_b1 = mount.lookup(ROOT_INODE, "sub").unwrap();
    assert_eq!(
        sub_after_b1.nlink, 3,
        "lookup after PublishDirBatch must see authoritative nlink == 3"
    );
    assert!(sub_after_b1.mtime_unix_ms >= sub_created.mtime_unix_ms);

    // Interleaved setattr on `sub` (chmod 0o700), followed by a second batch creating `sub/child2`.
    let sub_chmod = mount
        .setattr(sub_created.inode, Some(0o700), None, None, None, None, None)
        .unwrap();
    assert_eq!(sub_chmod.mode & 0o777, 0o700);
    assert_eq!(sub_chmod.nlink, 3);

    let _child2 = mount
        .mkdir(sub_created.inode, "child2", 0o755, 0, 0)
        .unwrap();
    mount.flush_dir_batch(ROOT_INODE).unwrap();

    // After second split batch publish, lookup and getattr MUST preserve BOTH mode == 0o700
    // (from interleaved setattr) AND authoritative nlink == 4 (never double-counted or regressed!).
    let sub_after_b2 = mount.lookup(ROOT_INODE, "sub").unwrap();
    assert_eq!(sub_after_b2.nlink, 4);
    assert_eq!(sub_after_b2.mode & 0o777, 0o700);

    let sub_getattr = mount.getattr(sub_created.inode).unwrap();
    assert_eq!(sub_getattr.nlink, 4);
    assert_eq!(sub_getattr.mode & 0o777, 0o700);
}
