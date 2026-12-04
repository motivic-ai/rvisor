//! Shared end-to-end workload harness for smoke tests and `volume_workload_bench`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, SystemClock, VolumeConfig, VolumeServer,
    VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_ring::{RingConfig, RingEndpoint, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, DirLeaseConfig, InodeId, LockKind, LockResult, MountConfig,
    OpenFlags, RingVolumeTransport, SharedVolumeMount, VolumeClientError, VolumeFsyncMode,
};
use rvisor_worker_pager::{SocketVolumeRelayBackend, VolumeRelayBackend};

// SQLite POSIX byte-range lock offsets (standard SQLite 3 lock byte protocol).
pub const SQLITE_PENDING_BYTE: u64 = 0x4000_0000;
pub const SQLITE_RESERVED_BYTE: u64 = SQLITE_PENDING_BYTE + 1;
pub const SQLITE_SHARED_FIRST: u64 = SQLITE_PENDING_BYTE + 2;
pub const SQLITE_SHARED_SIZE: u64 = 510;
pub const SQLITE_LOCK_OWNER: u64 = 1;

pub const PAGE_SIZE: usize = 4096;
pub const RVVM_HEADER_LEN: usize = 20;
pub const RVVM_MSG_REQUEST: u16 = 3;

// ---------------------------------------------------------------------------
// RAII Temporary Directory & Full-Stack Harness
// ---------------------------------------------------------------------------

pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        Self::under(std::env::temp_dir(), label)
    }

    pub fn under(base: impl AsRef<Path>, label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.as_ref().join(format!(
            "rvisor-v7-bench-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Content-addressed blob uploader/reader backed directly by the server's `LocalDirStore`.
pub struct LocalDirBlobBridge {
    pub store: Arc<LocalDirStore>,
}

impl BlobUploader for LocalDirBlobBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let (blob_id, _meta) = self
            .store
            .put_data(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for LocalDirBlobBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        self.store
            .get_range(blob, u64::from(offset), len as usize)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))
    }
}

/// Live client connected through `RingVolumeTransport` -> `RingPair` -> `SocketVolumeRelayBackend`
/// -> TCP `VolumeServer`. Automatically closes the ring and joins its relay thread on drop.
pub struct RingRelayClient {
    pub mount: SharedVolumeMount<
        Arc<RingVolumeTransport>,
        Arc<LocalDirBlobBridge>,
        Arc<LocalDirBlobBridge>,
    >,
    pub transport: Arc<RingVolumeTransport>,
    pub stop: Arc<AtomicBool>,
    pub relay_thread: Option<JoinHandle<()>>,
    pub rpcs: Arc<AtomicUsize>,
}

impl RingRelayClient {
    pub fn rpc_count(&self) -> usize {
        self.rpcs.load(Ordering::Acquire)
    }
}

impl Drop for RingRelayClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.transport.close();
        if let Some(handle) = self.relay_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Full shipping shared-volume stack instance backed by durable `LocalWalVolumeLog` + `LocalDirStore`
/// exposed over a real ephemeral TCP `VolumeServer`.
pub struct FullStackHarness {
    pub _tmp: TempDir,
    pub store: Arc<LocalDirStore>,
    pub relay_backend: Arc<SocketVolumeRelayBackend>,
    pub _server: VolumeServerHandle,
    pub volume_id: u64,
    pub next_job_seq: AtomicU64,
}

impl FullStackHarness {
    pub fn new(label: &str, volume_id: u64) -> Self {
        let tmp = TempDir::new(label);
        let blob_dir = tmp.path().join("blobs");
        let wal_dir = tmp.path().join("wal");
        fs::create_dir_all(&blob_dir).expect("create blob dir");
        fs::create_dir_all(&wal_dir).expect("create wal dir");

        let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let blob_store: Arc<dyn BlobStore> = store.clone();
        let wal = Arc::new(LocalWalVolumeLog::open(&wal_dir).expect("open LocalWalVolumeLog"));
        let service = Arc::new(
            VolumeService::open(
                blob_store,
                wal,
                Arc::new(SystemClock),
                None,
                VolumeServiceConfig::default(),
            )
            .expect("open VolumeService"),
        );
        service
            .create_volume(
                volume_id,
                VolumeConfig {
                    tenant_id: 7,
                    ..VolumeConfig::default()
                },
            )
            .expect("create volume");

        let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), service)
            .expect("bind VolumeServer on 127.0.0.1:0")
            .spawn();
        let addr: SocketAddr = match server.bound_addr() {
            BoundAddress::Tcp(sa) => *sa,
            #[cfg(unix)]
            BoundAddress::Unix(p) => panic!("expected TCP bound addr, got unix://{}", p.display()),
        };

        let relay_backend = Arc::new(
            SocketVolumeRelayBackend::parse(&addr.to_string())
                .expect("construct SocketVolumeRelayBackend"),
        );

        Self {
            _tmp: tmp,
            store,
            relay_backend,
            _server: server,
            volume_id,
            next_job_seq: AtomicU64::new(1),
        }
    }

    pub fn connect_client(
        &self,
        fsync_mode: VolumeFsyncMode,
        dir_lease: DirLeaseConfig,
    ) -> RingRelayClient {
        let job_num = self.next_job_seq.fetch_add(1, Ordering::Relaxed);
        let job_id = JobId::new(1, job_num);
        let tenant_id: TenantId = 7;
        let epoch = PlacementEpoch(1);
        let volume_id = self.volume_id;

        let ring_cfg = RingPairConfig::symmetric(
            RingConfig::new(512 * 1024, 128 * 1024)
                .expect("valid ring config")
                .with_spin_iters(2048),
        );
        let (client_ep, peer_ep) = RingPair::create(ring_cfg).expect("create RingPair");
        let transport = Arc::new(RingVolumeTransport::with_timeout(
            client_ep,
            Some(Duration::from_secs(30)),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let backend_bg = Arc::clone(&self.relay_backend);
        let rpcs = Arc::new(AtomicUsize::new(0));
        let rpcs_bg = Arc::clone(&rpcs);

        let relay_thread = thread::Builder::new()
            .name(format!("v7-ring-relay-{job_num}"))
            .spawn(move || {
                run_ring_to_socket_relay(
                    peer_ep, backend_bg, job_id, tenant_id, epoch, volume_id, stop_bg, rpcs_bg,
                );
            })
            .expect("spawn ring-to-socket relay thread");

        assert_eq!(
            transport.handshake().expect("RVVM handshake through relay"),
            rvisor_infra_volume::VOLUME_PROTO_VERSION
        );

        let blobs = Arc::new(LocalDirBlobBridge {
            store: Arc::clone(&self.store),
        });
        let cfg = MountConfig::new(volume_id, job_id, epoch)
            .with_fsync_mode(fsync_mode)
            .with_dir_lease_config(dir_lease);
        let mount =
            SharedVolumeMount::mount(cfg, Arc::clone(&transport), Arc::clone(&blobs), blobs)
                .expect("mount SharedVolumeMount");

        RingRelayClient {
            mount,
            transport,
            stop,
            relay_thread: Some(relay_thread),
            rpcs,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_ring_to_socket_relay(
    mut peer_ep: RingEndpoint,
    backend: Arc<SocketVolumeRelayBackend>,
    job_id: JobId,
    tenant_id: TenantId,
    epoch: PlacementEpoch,
    volume_id: u64,
    stop: Arc<AtomicBool>,
    rpcs: Arc<AtomicUsize>,
) {
    let mut recv_buf = Vec::with_capacity(4096);
    let timeout = Some(Duration::from_secs(30));
    while !stop.load(Ordering::Acquire) {
        let len = match peer_ep.recv_blocking(&mut recv_buf, timeout) {
            Ok(n) => n,
            Err(_) => break,
        };
        let frame = &recv_buf[..len];
        let seq = extract_rvvm_seq(frame);
        rpcs.fetch_add(1, Ordering::Relaxed);
        let reply = match backend.forward(job_id, tenant_id, epoch, volume_id, seq, frame) {
            Ok(bytes) => bytes,
            Err(err) => {
                // Surface relay errors cleanly instead of hanging the client.
                let corr_id = if frame.len() >= RVVM_HEADER_LEN {
                    u64::from_le_bytes(frame[12..20].try_into().expect("8 bytes"))
                } else {
                    0
                };
                let wire_err =
                    VolumeClientError::Disconnected(format!("relay forward failed: {err}"))
                        .to_wire_error();
                rvisor_warden_volume::VolumeMessage::Response(Err(wire_err))
                    .encode_frame(corr_id)
                    .expect("encode error frame")
            }
        };
        if peer_ep.send_blocking(&reply, timeout).is_err() {
            break;
        }
    }
    peer_ep.close();
}

/// Extract `VolumeRequestEnvelope.seq` from a raw `RVVM` wire frame (`0` for `Hello`).
pub fn extract_rvvm_seq(frame: &[u8]) -> u64 {
    if frame.len() < RVVM_HEADER_LEN + 16 {
        return 0;
    }
    let msg_type = u16::from_le_bytes([frame[6], frame[7]]);
    if msg_type == RVVM_MSG_REQUEST {
        u64::from_le_bytes(
            frame[RVVM_HEADER_LEN + 8..RVVM_HEADER_LEN + 16]
                .try_into()
                .expect("8 bytes"),
        )
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Deterministic Payload Helpers
// ---------------------------------------------------------------------------

pub fn make_page_payload(tx_id: usize, page_idx: usize) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    let tag = ((tx_id as u64) << 32) | (page_idx as u64);
    for (chunk_idx, chunk) in buf.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let word = tag
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(chunk_idx as u64);
        *chunk = word.to_le_bytes();
    }
    buf
}

pub fn make_small_file_payload(dir_idx: usize, file_idx: usize, size: usize) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    let seed = ((dir_idx as u64) << 32) ^ (file_idx as u64) ^ 0xA5A5_5A5A_1234_5678;
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = (seed.wrapping_add((i as u64).wrapping_mul(31)) & 0xFF) as u8;
    }
    buf
}

// ---------------------------------------------------------------------------
// SQLite Rollback-Journal Workload Helpers
// ---------------------------------------------------------------------------

pub fn run_sqlite_rollback_txs_shared_volume(
    client: &RingRelayClient,
    dir_ino: InodeId,
    db_ino: InodeId,
    db_open_flags: OpenFlags,
    tx_count: usize,
    db_pages: usize,
) -> (Duration, usize, Vec<[u8; PAGE_SIZE]>) {
    let mut expected_pages = vec![[0u8; PAGE_SIZE]; db_pages];
    let db_handle = client
        .mount
        .open(db_ino, db_open_flags)
        .expect("open db file");

    let rpcs_before = client.rpc_count();
    let t0 = Instant::now();

    for tx in 0..tx_count {
        let page_idx = tx % db_pages;
        let page_off = (page_idx * PAGE_SIZE) as u64;
        let new_page = make_page_payload(tx + 1, page_idx);

        // 1. UNLOCKED -> SHARED
        assert_eq!(
            client
                .mount
                .lock(
                    db_ino,
                    SQLITE_LOCK_OWNER,
                    LockKind::Shared,
                    SQLITE_PENDING_BYTE,
                    1
                )
                .expect("lock PENDING shared"),
            LockResult::Acquired
        );
        assert_eq!(
            client
                .mount
                .lock(
                    db_ino,
                    SQLITE_LOCK_OWNER,
                    LockKind::Shared,
                    SQLITE_SHARED_FIRST,
                    SQLITE_SHARED_SIZE,
                )
                .expect("lock SHARED range"),
            LockResult::Acquired
        );
        client
            .mount
            .unlock(db_ino, SQLITE_LOCK_OWNER, SQLITE_PENDING_BYTE, 1)
            .expect("unlock PENDING");

        // 2. SHARED -> RESERVED
        assert_eq!(
            client
                .mount
                .lock(
                    db_ino,
                    SQLITE_LOCK_OWNER,
                    LockKind::Exclusive,
                    SQLITE_RESERVED_BYTE,
                    1,
                )
                .expect("lock RESERVED"),
            LockResult::Acquired
        );

        // 3. Create + write + fsync + close rollback journal (.db-journal)
        let j_attr = client
            .mount
            .create(dir_ino, "app.db-journal", 0o644, 0, 0)
            .expect("create .db-journal");
        let j_handle = client
            .mount
            .open(j_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
            .expect("open .db-journal");
        let journal_bytes = expected_pages[page_idx];
        assert_eq!(
            client
                .mount
                .write(j_handle, 0, &journal_bytes)
                .expect("write .db-journal"),
            PAGE_SIZE
        );
        client.mount.fsync(j_handle).expect("fsync .db-journal");
        client.mount.close(j_handle).expect("close .db-journal");

        // 4. RESERVED -> EXCLUSIVE
        assert_eq!(
            client
                .mount
                .lock(
                    db_ino,
                    SQLITE_LOCK_OWNER,
                    LockKind::Exclusive,
                    SQLITE_PENDING_BYTE,
                    1,
                )
                .expect("lock PENDING exclusive"),
            LockResult::Acquired
        );
        assert_eq!(
            client
                .mount
                .lock(
                    db_ino,
                    SQLITE_LOCK_OWNER,
                    LockKind::Exclusive,
                    SQLITE_SHARED_FIRST,
                    SQLITE_SHARED_SIZE,
                )
                .expect("lock SHARED exclusive"),
            LockResult::Acquired
        );

        // 5. Write modified 4 KiB DB page + fsync DB
        assert_eq!(
            client
                .mount
                .write(db_handle, page_off, &new_page)
                .expect("write db page"),
            PAGE_SIZE
        );
        client.mount.fsync(db_handle).expect("fsync db");
        expected_pages[page_idx] = new_page;

        // 6. Commit by unlinking .db-journal
        client
            .mount
            .unlink(dir_ino, "app.db-journal", false)
            .expect("unlink .db-journal");

        // 7. EXCLUSIVE -> UNLOCKED
        client
            .mount
            .unlock(
                db_ino,
                SQLITE_LOCK_OWNER,
                SQLITE_PENDING_BYTE,
                2 + SQLITE_SHARED_SIZE,
            )
            .expect("unlock all SQLite bytes");
    }

    client.mount.close(db_handle).expect("close db handle");
    let elapsed = t0.elapsed();
    let rpcs = client.rpc_count() - rpcs_before;
    (elapsed, rpcs, expected_pages)
}

pub fn run_sqlite_rollback_txs_posix(
    dir: &Path,
    tx_count: usize,
    db_pages: usize,
    do_fsync: bool,
) -> Duration {
    let db_path = dir.join("app.db");
    let journal_path = dir.join("app.db-journal");
    let mut db_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&db_path)
        .expect("open posix db");
    let mut expected_pages = vec![[0u8; PAGE_SIZE]; db_pages];

    let t0 = Instant::now();
    for tx in 0..tx_count {
        let page_idx = tx % db_pages;
        let page_off = (page_idx * PAGE_SIZE) as u64;
        let new_page = make_page_payload(tx + 1, page_idx);

        // Create + write + optional fsync + close rollback journal
        {
            let mut jf = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&journal_path)
                .expect("create posix .db-journal");
            jf.write_all(&expected_pages[page_idx])
                .expect("write posix .db-journal");
            if do_fsync {
                jf.sync_data().expect("fsync posix .db-journal");
            }
        }

        // Write 4 KiB DB page + optional fsync
        db_file
            .seek(SeekFrom::Start(page_off))
            .expect("seek posix db");
        db_file.write_all(&new_page).expect("write posix db page");
        if do_fsync {
            db_file.sync_data().expect("fsync posix db");
        }
        expected_pages[page_idx] = new_page;

        // Commit by unlinking .db-journal
        fs::remove_file(&journal_path).expect("unlink posix .db-journal");
    }
    if do_fsync {
        db_file.sync_data().expect("final fsync posix db");
    }
    drop(db_file);
    t0.elapsed()
}

// ---------------------------------------------------------------------------
// Small-File Tree Unpack Helpers
// ---------------------------------------------------------------------------

pub fn run_unpack_posix(
    root: &Path,
    num_dirs: usize,
    files_per_dir: usize,
    file_size: usize,
    do_fsync: bool,
) -> Duration {
    let t0 = Instant::now();
    for d in 0..num_dirs {
        let subdir = root.join(format!("pkg_{d:02}"));
        fs::create_dir(&subdir).expect("mkdir posix subdir");
        for f in 0..files_per_dir {
            let file_path = subdir.join(format!("mod_{f:03}.py"));
            let payload = make_small_file_payload(d, f, file_size);
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&file_path)
                .expect("create posix file");
            file.write_all(&payload).expect("write posix file");
            if do_fsync {
                file.sync_data().expect("fsync posix file");
            }
        }
    }
    t0.elapsed()
}

pub fn run_unpack_shared_volume(
    client: &RingRelayClient,
    unpack_root: InodeId,
    num_dirs: usize,
    files_per_dir: usize,
    file_size: usize,
    use_dir_lease: bool,
    open_flags: OpenFlags,
) -> (Duration, usize) {
    let rpcs_before = client.rpc_count();
    let t0 = Instant::now();

    let leased_epoch = if use_dir_lease {
        Some(
            client
                .mount
                .acquire_dir_lease(unpack_root)
                .expect("acquire dir lease"),
        )
    } else {
        None
    };

    for d in 0..num_dirs {
        let subdir = client
            .mount
            .mkdir(unpack_root, &format!("pkg_{d:02}"), 0o755, 0, 0)
            .expect("mkdir subdir")
            .inode;
        for f in 0..files_per_dir {
            let payload = make_small_file_payload(d, f, file_size);
            let attr = client
                .mount
                .create(subdir, &format!("mod_{f:03}.py"), 0o644, 0, 0)
                .expect("create file");
            let h = client
                .mount
                .open(attr.inode, open_flags)
                .expect("open file");
            assert_eq!(
                client.mount.write(h, 0, &payload).expect("write file"),
                payload.len()
            );
            client.mount.close(h).expect("close file");
        }
    }

    if let Some(ep) = leased_epoch {
        client
            .mount
            .handle_dir_recall(unpack_root, ep)
            .expect("flush and release dir lease");
    }

    let elapsed = t0.elapsed();
    let rpcs = client.rpc_count() - rpcs_before;
    (elapsed, rpcs)
}

// ---------------------------------------------------------------------------
// Close-to-Open Handoff Helpers
// ---------------------------------------------------------------------------

pub struct LatencyStats {
    pub p50_us: f64,
    pub p95_us: f64,
    pub max_us: f64,
    pub mean_us: f64,
    pub rpcs: usize,
}

pub fn summarize_latencies(mut samples_ns: Vec<u64>, rpcs: usize) -> LatencyStats {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let sum: u64 = samples_ns.iter().sum();
    let p50 = samples_ns[n / 2] as f64 / 1_000.0;
    let p95 = samples_ns[((n * 95) / 100).min(n - 1)] as f64 / 1_000.0;
    let max = samples_ns[n - 1] as f64 / 1_000.0;
    let mean = (sum as f64 / n as f64) / 1_000.0;
    LatencyStats {
        p50_us: p50,
        p95_us: p95,
        max_us: max,
        mean_us: mean,
        rpcs,
    }
}

pub fn run_handoff_posix(dir: &Path, rounds: usize, do_fsync: bool) -> LatencyStats {
    let path = dir.join("handoff.bin");
    let mut samples = Vec::with_capacity(rounds);
    let mut read_buf = vec![0u8; PAGE_SIZE];

    for r in 0..rounds {
        let payload = make_page_payload(r + 1, 0);
        let t0 = Instant::now();
        {
            let mut wf = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .expect("open handoff write");
            wf.write_all(&payload).expect("write handoff");
            if do_fsync {
                wf.sync_data().expect("fsync handoff");
            }
        }
        {
            let mut rf = File::open(&path).expect("open handoff read");
            rf.read_exact(&mut read_buf).expect("read handoff");
        }
        assert_eq!(read_buf.as_slice(), payload.as_slice());
        samples.push(t0.elapsed().as_nanos() as u64);
    }

    summarize_latencies(samples, 0)
}

pub fn run_handoff_shared_volume_close_to_open(
    client_a: &RingRelayClient,
    client_b: &RingRelayClient,
    file_ino: InodeId,
    rounds: usize,
) -> LatencyStats {
    let rpcs_before = client_a.rpc_count() + client_b.rpc_count();
    let mut samples = Vec::with_capacity(rounds);

    for r in 0..rounds {
        let payload = make_page_payload(r + 1, 0);
        let t0 = Instant::now();

        let ha = client_a
            .mount
            .open(file_ino, OpenFlags::EXCLUSIVE_WRITE)
            .expect("client A open");
        assert_eq!(
            client_a
                .mount
                .write(ha, 0, &payload)
                .expect("client A write"),
            PAGE_SIZE
        );
        client_a.mount.close(ha).expect("client A close");

        let hb = client_b
            .mount
            .open(file_ino, OpenFlags::READ_ONLY)
            .expect("client B open");
        let got = client_b
            .mount
            .read(hb, 0, PAGE_SIZE)
            .expect("client B read");
        assert_eq!(got.as_slice(), payload.as_slice());
        client_b.mount.close(hb).expect("client B close");

        samples.push(t0.elapsed().as_nanos() as u64);
    }

    let rpcs = (client_a.rpc_count() + client_b.rpc_count()) - rpcs_before;
    summarize_latencies(samples, rpcs)
}

pub fn run_handoff_shared_volume_active_recall(
    client_a: &RingRelayClient,
    client_b: &RingRelayClient,
    file_ino: InodeId,
    rounds: usize,
) -> LatencyStats {
    let rpcs_before = client_a.rpc_count() + client_b.rpc_count();
    let mut samples = Vec::with_capacity(rounds);

    for r in 0..rounds {
        let payload = make_page_payload(r + 1000, 0);
        // Client A holds an active Exclusive lease with dirty data and has NOT closed yet.
        let ha = client_a
            .mount
            .open(file_ino, OpenFlags::EXCLUSIVE_WRITE)
            .expect("client A open exclusive");
        assert_eq!(
            client_a
                .mount
                .write(ha, 0, &payload)
                .expect("client A write"),
            PAGE_SIZE
        );

        // Measure full recall + flush + read handoff latency (Client B takes over Exclusive lease).
        let t0 = Instant::now();
        let first_attempt = client_b.mount.open(file_ino, OpenFlags::EXCLUSIVE_WRITE);
        assert!(
            matches!(
                first_attempt,
                Err(VolumeClientError::LeasePendingRecall { .. })
            ),
            "expected LeasePendingRecall while client A holds Exclusive lease, got {first_attempt:?}"
        );
        let outcomes = client_a
            .mount
            .poll_and_handle_recalls(true)
            .expect("client A handle file recall");
        assert_eq!(outcomes.len(), 1, "expected exactly 1 file recall handled");

        let hb = client_b
            .mount
            .open(file_ino, OpenFlags::EXCLUSIVE_WRITE)
            .expect("client B open after recall");
        let got = client_b
            .mount
            .read(hb, 0, PAGE_SIZE)
            .expect("client B read after recall");
        assert_eq!(got.as_slice(), payload.as_slice());
        client_b.mount.close(hb).expect("client B close");
        samples.push(t0.elapsed().as_nanos() as u64);

        client_a.mount.close(ha).expect("client A close handle");
    }

    let rpcs = (client_a.rpc_count() + client_b.rpc_count()) - rpcs_before;
    summarize_latencies(samples, rpcs)
}

// ---------------------------------------------------------------------------
// 1. Default (Non-Ignored) End-to-End Smoke & Correctness Tests
// ---------------------------------------------------------------------------
