#![forbid(unsafe_code)]

//! M9 V7 End-to-End Shared Volume Workload Comparator & Smoke Suite.
//!
//! Exercises the full shipping shared-volume stack end-to-end:
//! `SharedVolumeMount` (`rvisor-warden-volume`)
//!   -> `RingVolumeTransport` (`rvisor-ring::RingPair`)
//!   -> `SocketVolumeRelayBackend` (`rvisor-worker-pager`)
//!   -> real TCP `VolumeServer` (`rvisor-infra-volume`)
//!   -> `VolumeService` backed by `LocalWalVolumeLog` + `LocalDirStore` (`rvisor-blob`)
//!
//! Default (non-ignored) smoke tests verify SQLite rollback-journal transactions and
//! nested small-file unpack + close-to-open dir-lease recall byte-for-byte.
//!
//! Run the 3-trial `--release` comparator benchmark with:
//! ```sh
//! cargo test --release -p rvisor-infra-volume --test v7_workload_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Set `RVISOR_NFS_BENCH_DIR=/path/to/nfs/mount` to enable the optional NFS column;
//! when unset, the NFS column is reported as `skipped (RVISOR_NFS_BENCH_DIR unset)`.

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
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, ROOT_INODE, SystemClock, VolumeConfig,
    VolumeServer, VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_ring::{RingConfig, RingEndpoint, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, DirLeaseConfig, InodeId, LockKind, LockResult, MountConfig,
    OpenFlags, RingVolumeTransport, SharedVolumeMount, VolumeClientError, VolumeFsyncMode,
};
use rvisor_worker_pager::{SocketVolumeRelayBackend, VolumeRelayBackend};

// SQLite POSIX byte-range lock offsets (standard SQLite 3 lock byte protocol).
const SQLITE_PENDING_BYTE: u64 = 0x4000_0000;
const SQLITE_RESERVED_BYTE: u64 = SQLITE_PENDING_BYTE + 1;
const SQLITE_SHARED_FIRST: u64 = SQLITE_PENDING_BYTE + 2;
const SQLITE_SHARED_SIZE: u64 = 510;
const SQLITE_LOCK_OWNER: u64 = 1;

const PAGE_SIZE: usize = 4096;
const RVVM_HEADER_LEN: usize = 20;
const RVVM_MSG_REQUEST: u16 = 3;

// ---------------------------------------------------------------------------
// RAII Temporary Directory & Full-Stack Harness
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        Self::under(std::env::temp_dir(), label)
    }

    fn under(base: impl AsRef<Path>, label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.as_ref().join(format!(
            "rvisor-v7-bench-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Content-addressed blob uploader/reader backed directly by the server's `LocalDirStore`.
struct LocalDirBlobBridge {
    store: Arc<LocalDirStore>,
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
struct RingRelayClient {
    mount: SharedVolumeMount<
        Arc<RingVolumeTransport>,
        Arc<LocalDirBlobBridge>,
        Arc<LocalDirBlobBridge>,
    >,
    transport: Arc<RingVolumeTransport>,
    stop: Arc<AtomicBool>,
    relay_thread: Option<JoinHandle<()>>,
    rpcs: Arc<AtomicUsize>,
}

impl RingRelayClient {
    fn rpc_count(&self) -> usize {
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
struct FullStackHarness {
    _tmp: TempDir,
    store: Arc<LocalDirStore>,
    relay_backend: Arc<SocketVolumeRelayBackend>,
    _server: VolumeServerHandle,
    volume_id: u64,
    next_job_seq: AtomicU64,
}

impl FullStackHarness {
    fn new(label: &str, volume_id: u64) -> Self {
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

    fn connect_client(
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
fn run_ring_to_socket_relay(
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
fn extract_rvvm_seq(frame: &[u8]) -> u64 {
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

fn make_page_payload(tx_id: usize, page_idx: usize) -> [u8; PAGE_SIZE] {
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

fn make_small_file_payload(dir_idx: usize, file_idx: usize, size: usize) -> Vec<u8> {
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

fn run_sqlite_rollback_txs_shared_volume(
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

fn run_sqlite_rollback_txs_posix(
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

fn run_unpack_posix(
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

fn run_unpack_shared_volume(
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

struct LatencyStats {
    p50_us: f64,
    p95_us: f64,
    max_us: f64,
    mean_us: f64,
    rpcs: usize,
}

fn summarize_latencies(mut samples_ns: Vec<u64>, rpcs: usize) -> LatencyStats {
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

fn run_handoff_posix(dir: &Path, rounds: usize, do_fsync: bool) -> LatencyStats {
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

fn run_handoff_shared_volume_close_to_open(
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

fn run_handoff_shared_volume_active_recall(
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

#[test]
fn v7_smoke_sqlite_rollback_journal_end_to_end() {
    let harness = FullStackHarness::new("smoke-sqlite", 7001);
    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 256,
        max_batch_ops: 64,
        max_batch_age: Duration::from_secs(10),
    };
    let client1 = harness.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);

    let db_dir = client1
        .mount
        .mkdir(ROOT_INODE, "sqlite", 0o755, 0, 0)
        .expect("mkdir sqlite")
        .inode;
    let db_attr = client1
        .mount
        .create(db_dir, "app.db", 0o644, 0, 0)
        .expect("create app.db");
    let dir_ep = client1
        .mount
        .acquire_dir_lease(db_dir)
        .expect("acquire dir lease on sqlite dir");

    let tx_count = 20;
    let db_pages = 8;
    let (_elapsed, _rpcs, expected_pages) = run_sqlite_rollback_txs_shared_volume(
        &client1,
        db_dir,
        db_attr.inode,
        OpenFlags::EXCLUSIVE_WRITE,
        tx_count,
        db_pages,
    );
    client1
        .mount
        .handle_dir_recall(db_dir, dir_ep)
        .expect("release dir lease");

    // Second client opens the DB and verifies byte-for-byte durability & close-to-open consistency.
    let client2 = harness.connect_client(VolumeFsyncMode::RemoteDurable, DirLeaseConfig::default());
    let looked_dir = client2
        .mount
        .lookup(ROOT_INODE, "sqlite")
        .expect("lookup sqlite dir");
    let looked_db = client2
        .mount
        .lookup(looked_dir.inode, "app.db")
        .expect("lookup app.db");
    assert_eq!(looked_db.size, (db_pages * PAGE_SIZE) as u64);

    // Journal must be unlinked (committed).
    assert!(matches!(
        client2.mount.lookup(looked_dir.inode, "app.db-journal"),
        Err(VolumeClientError::NotFound(_))
    ));

    let h2 = client2
        .mount
        .open(looked_db.inode, OpenFlags::READ_ONLY)
        .expect("client2 open app.db");
    for (page_idx, expected) in expected_pages.iter().enumerate() {
        let actual = client2
            .mount
            .read(h2, (page_idx * PAGE_SIZE) as u64, PAGE_SIZE)
            .expect("client2 read db page");
        assert_eq!(
            actual.as_slice(),
            expected.as_slice(),
            "mismatch on DB page {page_idx}"
        );
    }
    client2.mount.close(h2).expect("client2 close app.db");
}

#[test]
fn v7_smoke_small_file_unpack_and_close_to_open_recall() {
    let harness = FullStackHarness::new("smoke-unpack", 7002);
    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 256,
        max_batch_ops: 256,
        max_batch_age: Duration::from_secs(10),
    };
    let client1 = harness.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
    let client2 = harness.connect_client(VolumeFsyncMode::RemoteDurable, DirLeaseConfig::default());

    let unpack_root = client1
        .mount
        .mkdir(ROOT_INODE, "venv", 0o755, 0, 0)
        .expect("mkdir venv")
        .inode;

    let num_dirs = 5;
    let files_per_dir = 10; // 50 files total
    let file_size = 2048;

    let _dir_ep = client1
        .mount
        .acquire_dir_lease(unpack_root)
        .expect("acquire dir lease on venv");

    for d in 0..num_dirs {
        let subdir = client1
            .mount
            .mkdir(unpack_root, &format!("pkg_{d:02}"), 0o755, 0, 0)
            .expect("mkdir pkg subdir")
            .inode;
        for f in 0..files_per_dir {
            let payload = make_small_file_payload(d, f, file_size);
            let attr = client1
                .mount
                .create(subdir, &format!("mod_{f:03}.py"), 0o644, 0, 0)
                .expect("create batched file");
            let h = client1
                .mount
                .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .expect("open batched file");
            assert_eq!(
                client1.mount.write(h, 0, &payload).expect("write batched"),
                file_size
            );
            client1.mount.close(h).expect("close batched file");
        }
    }

    // All 55 ops (5 subdirs + 50 files) are still buffered under the dir-lease (cap=256).
    assert_eq!(client1.mount.pending_dir_ops(unpack_root), 55);

    // Client 2 looks up inside `venv` -> server triggers DirLeasePendingRecall on Client 1!
    let first_lookup = client2.mount.lookup(unpack_root, "pkg_00");
    assert!(
        matches!(
            first_lookup,
            Err(VolumeClientError::DirLeasePendingRecall { .. })
        ),
        "expected DirLeasePendingRecall, got {first_lookup:?}"
    );

    // Client 1 polls and handles the recall -> flushes all 55 ops + 50 file blobs and releases lease.
    let outcomes = client1
        .mount
        .poll_and_handle_recalls(true)
        .expect("client1 handle dir recall");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(client1.mount.pending_dir_ops(unpack_root), 0);

    // Client 2 immediately reads every single file and verifies byte-for-byte content.
    for d in 0..num_dirs {
        let subdir = client2
            .mount
            .lookup(unpack_root, &format!("pkg_{d:02}"))
            .expect("client2 lookup subdir");
        for f in 0..files_per_dir {
            let expected = make_small_file_payload(d, f, file_size);
            let file_attr = client2
                .mount
                .lookup(subdir.inode, &format!("mod_{f:03}.py"))
                .expect("client2 lookup file");
            assert_eq!(file_attr.size, file_size as u64);
            let h = client2
                .mount
                .open(file_attr.inode, OpenFlags::READ_ONLY)
                .expect("client2 open file");
            let actual = client2
                .mount
                .read(h, 0, file_size)
                .expect("client2 read file");
            assert_eq!(
                actual, expected,
                "content mismatch on pkg_{d:02}/mod_{f:03}.py"
            );
            client2.mount.close(h).expect("client2 close file");
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Ignored 3-Trial `--release` Comparator Benchmark
// ---------------------------------------------------------------------------

fn median_min_max(values: &[f64]) -> (f64, f64, f64) {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted[sorted.len() / 2];
    (mid, sorted[0], sorted[sorted.len() - 1])
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-infra-volume --test v7_workload_bench -- --ignored --nocapture --test-threads=1"]
fn bench_v7_shared_volume_vs_local_posix() {
    const TRIALS: usize = 3;
    let sqlite_txs: usize = if cfg!(debug_assertions) { 20 } else { 200 };
    let sqlite_db_pages: usize = 16;
    let unpack_dirs: usize = 20;
    let unpack_files_per_dir: usize = if cfg!(debug_assertions) { 10 } else { 50 }; // 1,000 files in release
    let unpack_total_files = unpack_dirs * unpack_files_per_dir;
    let unpack_file_size: usize = 2048;
    let handoff_rounds: usize = if cfg!(debug_assertions) { 10 } else { 50 };

    let nfs_dir: Option<PathBuf> = std::env::var_os("RVISOR_NFS_BENCH_DIR").map(PathBuf::from);

    // Per-trial metrics vectors (seconds for W1 & W2; (p50_us, p95_us, max_us) for W3).
    let mut w1_posix_fsync = Vec::with_capacity(TRIALS);
    let mut w1_posix_nofsync = Vec::with_capacity(TRIALS);
    let mut w1_sv_excl = Vec::with_capacity(TRIALS);
    let mut w1_sv_excl_rpcs = Vec::with_capacity(TRIALS);
    let mut w1_sv_sw = Vec::with_capacity(TRIALS);
    let mut w1_sv_sw_rpcs = Vec::with_capacity(TRIALS);
    let mut w1_nfs = Vec::with_capacity(TRIALS);

    let mut w2_posix_fsync = Vec::with_capacity(TRIALS);
    let mut w2_posix_nofsync = Vec::with_capacity(TRIALS);
    let mut w2_sv_batched = Vec::with_capacity(TRIALS);
    let mut w2_sv_batched_rpcs = Vec::with_capacity(TRIALS);
    let mut w2_sv_unbatched = Vec::with_capacity(TRIALS);
    let mut w2_sv_unbatched_rpcs = Vec::with_capacity(TRIALS);
    let mut w2_nfs = Vec::with_capacity(TRIALS);

    let mut w3_posix_fsync: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_posix_nofsync: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_sv_c2o: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_sv_recall: Vec<LatencyStats> = Vec::with_capacity(TRIALS);
    let mut w3_nfs: Vec<LatencyStats> = Vec::with_capacity(TRIALS);

    for trial in 0..TRIALS {
        let dir_cfg = DirLeaseConfig {
            reserved_ino_count: 2048,
            max_batch_ops: 256,
            max_batch_age: Duration::from_secs(30),
        };

        // --- Workload 1: SQLite rollback-journal transactions ---
        {
            let tmp_f = TempDir::new(&format!("w1-posix-fsync-t{trial}"));
            w1_posix_fsync.push(
                run_sqlite_rollback_txs_posix(tmp_f.path(), sqlite_txs, sqlite_db_pages, true)
                    .as_secs_f64(),
            );

            let tmp_nf = TempDir::new(&format!("w1-posix-nofsync-t{trial}"));
            w1_posix_nofsync.push(
                run_sqlite_rollback_txs_posix(tmp_nf.path(), sqlite_txs, sqlite_db_pages, false)
                    .as_secs_f64(),
            );

            // SharedVolume (Exclusive + dir-lease)
            let h_ex = FullStackHarness::new(&format!("w1-sv-excl-t{trial}"), 8100 + trial as u64);
            let c_ex = h_ex.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let d_ex = c_ex
                .mount
                .mkdir(ROOT_INODE, "db", 0o755, 0, 0)
                .unwrap()
                .inode;
            let f_ex = c_ex
                .mount
                .create(d_ex, "app.db", 0o644, 0, 0)
                .unwrap()
                .inode;
            let ep_ex = c_ex.mount.acquire_dir_lease(d_ex).unwrap();
            let (el_ex, rpcs_ex, _) = run_sqlite_rollback_txs_shared_volume(
                &c_ex,
                d_ex,
                f_ex,
                OpenFlags::EXCLUSIVE_WRITE,
                sqlite_txs,
                sqlite_db_pages,
            );
            c_ex.mount.handle_dir_recall(d_ex, ep_ex).unwrap();
            w1_sv_excl.push(el_ex.as_secs_f64());
            w1_sv_excl_rpcs.push(rpcs_ex);

            // SharedVolume (SharedWrite / unbatched, 2-client contention)
            let h_sw = FullStackHarness::new(&format!("w1-sv-sw-t{trial}"), 8200 + trial as u64);
            let c_sw1 = h_sw.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let c_sw2 = h_sw.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let d_sw = c_sw1
                .mount
                .mkdir(ROOT_INODE, "db", 0o755, 0, 0)
                .unwrap()
                .inode;
            let f_sw = c_sw1
                .mount
                .create(d_sw, "app.db", 0o644, 0, 0)
                .unwrap()
                .inode;
            // Client 2 holds a concurrent SharedWrite open so Client 1 operates in SharedWrite mode.
            let h_peer = c_sw2.mount.open(f_sw, OpenFlags::SHARED_WRITE).unwrap();
            let (el_sw, rpcs_sw, _) = run_sqlite_rollback_txs_shared_volume(
                &c_sw1,
                d_sw,
                f_sw,
                OpenFlags::SHARED_WRITE,
                sqlite_txs,
                sqlite_db_pages,
            );
            c_sw2.mount.close(h_peer).unwrap();
            w1_sv_sw.push(el_sw.as_secs_f64());
            w1_sv_sw_rpcs.push(rpcs_sw);

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w1-nfs-t{trial}"));
                w1_nfs.push(
                    run_sqlite_rollback_txs_posix(
                        tmp_nfs.path(),
                        sqlite_txs,
                        sqlite_db_pages,
                        true,
                    )
                    .as_secs_f64(),
                );
            }
        }

        // --- Workload 2: Small-file tree unpack (20 dirs x 50 files x 2 KiB = 1,000 files) ---
        {
            let tmp_f = TempDir::new(&format!("w2-posix-fsync-t{trial}"));
            w2_posix_fsync.push(
                run_unpack_posix(
                    tmp_f.path(),
                    unpack_dirs,
                    unpack_files_per_dir,
                    unpack_file_size,
                    true,
                )
                .as_secs_f64(),
            );

            let tmp_nf = TempDir::new(&format!("w2-posix-nofsync-t{trial}"));
            w2_posix_nofsync.push(
                run_unpack_posix(
                    tmp_nf.path(),
                    unpack_dirs,
                    unpack_files_per_dir,
                    unpack_file_size,
                    false,
                )
                .as_secs_f64(),
            );

            let h_b =
                FullStackHarness::new(&format!("w2-sv-batched-t{trial}"), 8300 + trial as u64);
            let c_b = h_b.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let root_b = c_b
                .mount
                .mkdir(ROOT_INODE, "tree", 0o755, 0, 0)
                .unwrap()
                .inode;
            let (el_b, rpcs_b) = run_unpack_shared_volume(
                &c_b,
                root_b,
                unpack_dirs,
                unpack_files_per_dir,
                unpack_file_size,
                true,
                OpenFlags::EXCLUSIVE_WRITE,
            );
            w2_sv_batched.push(el_b.as_secs_f64());
            w2_sv_batched_rpcs.push(rpcs_b);

            let h_u =
                FullStackHarness::new(&format!("w2-sv-unbatched-t{trial}"), 8400 + trial as u64);
            let c_u = h_u.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let root_u = c_u
                .mount
                .mkdir(ROOT_INODE, "tree", 0o755, 0, 0)
                .unwrap()
                .inode;
            let (el_u, rpcs_u) = run_unpack_shared_volume(
                &c_u,
                root_u,
                unpack_dirs,
                unpack_files_per_dir,
                unpack_file_size,
                false,
                OpenFlags::SHARED_WRITE,
            );
            w2_sv_unbatched.push(el_u.as_secs_f64());
            w2_sv_unbatched_rpcs.push(rpcs_u);

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w2-nfs-t{trial}"));
                w2_nfs.push(
                    run_unpack_posix(
                        tmp_nfs.path(),
                        unpack_dirs,
                        unpack_files_per_dir,
                        unpack_file_size,
                        true,
                    )
                    .as_secs_f64(),
                );
            }
        }

        // --- Workload 3: Close-to-open cross-client handoff latency (50 rounds x 4 KiB) ---
        {
            let tmp_f = TempDir::new(&format!("w3-posix-fsync-t{trial}"));
            w3_posix_fsync.push(run_handoff_posix(tmp_f.path(), handoff_rounds, true));

            let tmp_nf = TempDir::new(&format!("w3-posix-nofsync-t{trial}"));
            w3_posix_nofsync.push(run_handoff_posix(tmp_nf.path(), handoff_rounds, false));

            let h_c2o = FullStackHarness::new(&format!("w3-sv-c2o-t{trial}"), 8500 + trial as u64);
            let ca = h_c2o.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let cb = h_c2o.connect_client(VolumeFsyncMode::RemoteDurable, dir_cfg);
            let f_c2o = ca
                .mount
                .create(ROOT_INODE, "handoff.bin", 0o644, 0, 0)
                .unwrap()
                .inode;
            w3_sv_c2o.push(run_handoff_shared_volume_close_to_open(
                &ca,
                &cb,
                f_c2o,
                handoff_rounds,
            ));

            let f_rec = ca
                .mount
                .create(ROOT_INODE, "recall.bin", 0o644, 0, 0)
                .unwrap()
                .inode;
            w3_sv_recall.push(run_handoff_shared_volume_active_recall(
                &ca,
                &cb,
                f_rec,
                handoff_rounds,
            ));

            if let Some(ref nfs_root) = nfs_dir {
                let tmp_nfs = TempDir::under(nfs_root, &format!("w3-nfs-t{trial}"));
                w3_nfs.push(run_handoff_posix(tmp_nfs.path(), handoff_rounds, true));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Print Structured Comparator Tables (3 trials, median + min-max spread)
    // -----------------------------------------------------------------------
    println!(
        "\n=========================================================================================="
    );
    println!("M9 V7 End-to-End Shared Volume Stack Comparator ({TRIALS} interleaved trials)");
    println!(
        "Stack: SharedVolumeMount -> RingVolumeTransport -> SocketVolumeRelayBackend -> TCP VolumeServer(LocalWalVolumeLog + LocalDirStore)"
    );
    println!(
        "=========================================================================================="
    );

    println!(
        "\n--- Workload 1: SQLite Rollback-Journal Transactions (n={sqlite_txs} txs, 4 KiB page + 4 KiB journal + lock cycle + fsync + unlink) ---"
    );
    let print_w1 = |label: &str, secs: &[f64], rpcs: Option<&[usize]>| {
        let (med, min, max) = median_min_max(secs);
        let med_tx_s = sqlite_txs as f64 / med;
        let med_ms_tx = (med * 1_000.0) / sqlite_txs as f64;
        let rpc_str = match rpcs {
            Some(r) => format!(
                "rpcs={:5} ({:.1}/tx)",
                r[0],
                r[0] as f64 / sqlite_txs as f64
            ),
            None => "rpcs=    -".to_string(),
        };
        println!(
            "  {label:<38} | med={med:7.4}s [{min:.4}..{max:.4}s] | {med_ms_tx:7.3} ms/tx | {med_tx_s:8.1} tx/s | {rpc_str}"
        );
    };
    print_w1("Local POSIX (sync_data)", &w1_posix_fsync, None);
    print_w1("Local POSIX (no fsync)", &w1_posix_nofsync, None);
    print_w1(
        "SharedVolume (Exclusive + dir-lease)",
        &w1_sv_excl,
        Some(&w1_sv_excl_rpcs),
    );
    print_w1(
        "SharedVolume (SharedWrite / unbatched)",
        &w1_sv_sw,
        Some(&w1_sv_sw_rpcs),
    );
    if nfs_dir.is_some() {
        print_w1("NFS (RVISOR_NFS_BENCH_DIR)", &w1_nfs, None);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }

    println!(
        "\n--- Workload 2: Small-File Tree Unpack ({unpack_total_files} x {unpack_file_size} B files across {unpack_dirs} dirs) ---"
    );
    let print_w2 = |label: &str, secs: &[f64], rpcs: Option<&[usize]>| {
        let (med, min, max) = median_min_max(secs);
        let med_files_s = unpack_total_files as f64 / med;
        let med_us_file = (med * 1_000_000.0) / unpack_total_files as f64;
        let rpc_str = match rpcs {
            Some(r) => format!(
                "rpcs={:5} ({:.2}/file)",
                r[0],
                r[0] as f64 / unpack_total_files as f64
            ),
            None => "rpcs=    -".to_string(),
        };
        println!(
            "  {label:<38} | med={med:7.4}s [{min:.4}..{max:.4}s] | {med_us_file:7.1} us/file | {med_files_s:8.1} files/s | {rpc_str}"
        );
    };
    print_w2("Local POSIX (sync_data)", &w2_posix_fsync, None);
    print_w2("Local POSIX (no fsync)", &w2_posix_nofsync, None);
    print_w2(
        "SharedVolume (Exclusive + dir-lease)",
        &w2_sv_batched,
        Some(&w2_sv_batched_rpcs),
    );
    print_w2(
        "SharedVolume (SharedWrite / unbatched)",
        &w2_sv_unbatched,
        Some(&w2_sv_unbatched_rpcs),
    );
    if nfs_dir.is_some() {
        print_w2("NFS (RVISOR_NFS_BENCH_DIR)", &w2_nfs, None);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }

    println!(
        "\n--- Workload 3: Close-to-Open Cross-Client Handoff Latency ({handoff_rounds} rounds x 4 KiB) ---"
    );
    let print_w3 = |label: &str, stats: &[LatencyStats]| {
        let p50s: Vec<f64> = stats.iter().map(|s| s.p50_us).collect();
        let p95s: Vec<f64> = stats.iter().map(|s| s.p95_us).collect();
        let maxs: Vec<f64> = stats.iter().map(|s| s.max_us).collect();
        let means: Vec<f64> = stats.iter().map(|s| s.mean_us).collect();
        let (p50_med, p50_min, p50_max) = median_min_max(&p50s);
        let (p95_med, _, _) = median_min_max(&p95s);
        let (max_med, _, _) = median_min_max(&maxs);
        let (mean_med, _, _) = median_min_max(&means);
        let rpcs = stats[0].rpcs;
        let rpc_str = if rpcs > 0 {
            format!(
                "rpcs={rpcs:4} ({:.1}/round)",
                rpcs as f64 / handoff_rounds as f64
            )
        } else {
            "rpcs=   -".to_string()
        };
        println!(
            "  {label:<38} | p50={p50_med:7.1} us [{p50_min:.1}..{p50_max:.1}] | p95={p95_med:7.1} us | max={max_med:7.1} us | mean={mean_med:7.1} us | {rpc_str}"
        );
    };
    print_w3("Local POSIX (sync_data)", &w3_posix_fsync);
    print_w3("Local POSIX (no fsync)", &w3_posix_nofsync);
    print_w3("SharedVolume (Exclusive c2o)", &w3_sv_c2o);
    print_w3("SharedVolume (Active recall+flush)", &w3_sv_recall);
    if nfs_dir.is_some() {
        print_w3("NFS (RVISOR_NFS_BENCH_DIR)", &w3_nfs);
    } else {
        println!(
            "  {:<38} | skipped (RVISOR_NFS_BENCH_DIR unset)",
            "NFS (RVISOR_NFS_BENCH_DIR)"
        );
    }
}
