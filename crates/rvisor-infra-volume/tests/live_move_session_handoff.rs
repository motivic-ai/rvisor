#![forbid(unsafe_code)]

//! End-to-end live-move & clone `VolumeSession` hand-off integration suite.
//!
//! Exercises the real full stack:
//! `SharedVolumeMount` -> `RingVolumeTransport` (over `rvisor_ring::RingPair`)
//! -> worker relay thread -> `SocketVolumeRelayBackend`
//! -> TCP `VolumeServer` backed by `LocalWalVolumeLog` + `LocalDirStore`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, ROOT_INODE, SystemClock, VolumeConfig,
    VolumeServer, VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_ring::{RingConfig, RingError, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, HeldLease, LeaseMode, LockKind, LockResult, MountConfig, OpenFlags,
    RingVolumeTransport, SharedVolumeMount, VOLUME_SNAPSHOT_MAGIC, VolumeClientError,
    VolumeMessage, VolumeMountSnapshot, WireVolumeError, wire_code,
};
use rvisor_worker_pager::{PagerError, SocketVolumeRelayBackend, VolumeRelayBackend};

// ---------------------------------------------------------------------------
// RAII Test Harness: TempDir, Blob Adapter, Ring+Socket Relay, VolumeServer
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vol-live-move-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Adapts `LocalDirStore` directly to `rvisor-warden-volume`'s `BlobUploader` / `BlobReader`.
struct LocalDirBlobAdapter {
    store: Arc<LocalDirStore>,
}

impl BlobUploader for LocalDirBlobAdapter {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let (blob_id, _meta) = self
            .store
            .put_data(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        let len = u32::try_from(bytes.len())
            .map_err(|_| VolumeClientError::BlobIo("extent exceeds u32".into()))?;
        Ok((blob_id, 0, len))
    }
}

impl BlobReader for LocalDirBlobAdapter {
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

/// RAII handle for one worker-side relay thread bridging a `RingPair` into a
/// `SocketVolumeRelayBackend` pointed at the live TCP `VolumeServer`.
struct RingRelayHandle {
    transport: Arc<RingVolumeTransport>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RingRelayHandle {
    fn spawn(
        server_addr: String,
        volume_id: u64,
        job_id: JobId,
        tenant_id: TenantId,
        epoch: PlacementEpoch,
    ) -> Self {
        let cfg = RingPairConfig::symmetric(RingConfig {
            capacity: 256 * 1024,
            max_msg_len: 64 * 1024,
            ..RingConfig::default()
        });
        let (client_ep, mut peer_ep) = RingPair::create(cfg).expect("create RingPair");
        let transport = Arc::new(RingVolumeTransport::with_timeout(
            client_ep,
            Some(Duration::from_secs(5)),
        ));
        let backend = Arc::new(
            SocketVolumeRelayBackend::parse(&server_addr).expect("parse volume server addr"),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name(format!("vol-ring-relay-e{}", epoch.0))
            .spawn(move || {
                let mut recv_buf = Vec::with_capacity(8192);
                while !stop_bg.load(Ordering::Relaxed) {
                    match peer_ep.recv_blocking(&mut recv_buf, Some(Duration::from_millis(25))) {
                        Ok(_) => {
                            let corr_id = if recv_buf.len() >= 20 {
                                u64::from_le_bytes(recv_buf[12..20].try_into().expect("8 bytes"))
                            } else {
                                0
                            };
                            let msg_type = if recv_buf.len() >= 8 {
                                u16::from_le_bytes([recv_buf[6], recv_buf[7]])
                            } else {
                                0
                            };
                            // `VolumeMessage::Request` has msg_type == 3; envelope layout inside
                            // body (starting at offset 20) is `session_id(8) + seq(8) + ...`.
                            let seq = if msg_type == 3 && recv_buf.len() >= 36 {
                                u64::from_le_bytes(recv_buf[28..36].try_into().expect("8 bytes"))
                            } else {
                                0
                            };
                            let reply = match backend
                                .forward(job_id, tenant_id, epoch, volume_id, seq, &recv_buf)
                            {
                                Ok(bytes) => bytes,
                                Err(err) => {
                                    let code = match err {
                                        PagerError::Unauthorized(_) => wire_code::PERMISSION_DENIED,
                                        PagerError::InvalidRequest(_) => {
                                            wire_code::INVALID_ARGUMENT
                                        }
                                        _ => wire_code::IO,
                                    };
                                    VolumeMessage::Response(Err(WireVolumeError {
                                        code,
                                        message: err.to_string(),
                                    }))
                                    .encode_frame(corr_id)
                                    .expect("encode relay error frame")
                                }
                            };
                            if peer_ep
                                .send_blocking(&reply, Some(Duration::from_secs(5)))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(RingError::TimedOut) => continue,
                        Err(RingError::Closed) => break,
                        Err(_) => break,
                    }
                }
                peer_ep.close();
            })
            .expect("spawn ring relay thread");

        Self {
            transport,
            stop,
            join: Some(join),
        }
    }
}

impl Drop for RingRelayHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.transport.close();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

type FullStackMount =
    SharedVolumeMount<Arc<RingVolumeTransport>, Arc<LocalDirBlobAdapter>, Arc<LocalDirBlobAdapter>>;

/// Full-stack test environment.
///
/// Field drop order is strictly:
/// 1. `relays` (close all rings & join all worker relay threads),
/// 2. `server` (stop TCP accept loop & join all server connection threads),
/// 3. `_tmp` (remove temp directories only after all threads have exited).
struct TestVolumeStack {
    relays: Mutex<Vec<RingRelayHandle>>,
    server: VolumeServerHandle,
    service: Arc<VolumeService>,
    blobs: Arc<LocalDirBlobAdapter>,
    addr: String,
    _tmp: TempDir,
}

impl TestVolumeStack {
    fn new(label: &str, svc_cfg: VolumeServiceConfig) -> Self {
        let tmp = TempDir::new(label);
        let blob_dir = tmp.path().join("blobs");
        let wal_dir = tmp.path().join("wal");
        fs::create_dir_all(&blob_dir).expect("create blob dir");
        fs::create_dir_all(&wal_dir).expect("create wal dir");

        let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let wal = Arc::new(LocalWalVolumeLog::open(&wal_dir).expect("open LocalWalVolumeLog"));
        let service = Arc::new(
            VolumeService::open(store.clone(), wal, Arc::new(SystemClock), None, svc_cfg)
                .expect("open VolumeService"),
        );

        let srv = VolumeServer::bind(
            ListenEndpoint::Tcp("127.0.0.1:0".into()),
            Arc::clone(&service),
        )
        .expect("bind TCP VolumeServer on ephemeral port");
        let addr = match srv.bound_addr() {
            BoundAddress::Tcp(sa) => sa.to_string(),
            other => panic!("expected TCP bound address, got {other:?}"),
        };
        let server = srv.spawn();

        Self {
            relays: Mutex::new(Vec::new()),
            server,
            service,
            blobs: Arc::new(LocalDirBlobAdapter { store }),
            addr,
            _tmp: tmp,
        }
    }

    fn create_volume(&self, volume_id: u64) {
        self.service
            .create_volume(
                volume_id,
                VolumeConfig {
                    tenant_id: 1,
                    ..VolumeConfig::default()
                },
            )
            .expect("create volume");
    }

    /// Spawn a brand-new `RingPair` + `SocketVolumeRelayBackend` worker relay for
    /// `(volume_id, job_id, epoch)` and perform the `RVVM` version handshake.
    fn connect_relay(
        &self,
        volume_id: u64,
        job_id: JobId,
        epoch: PlacementEpoch,
    ) -> Arc<RingVolumeTransport> {
        let handle = RingRelayHandle::spawn(self.addr.clone(), volume_id, job_id, 1, epoch);
        let transport = Arc::clone(&handle.transport);
        assert_eq!(
            transport
                .handshake()
                .expect("RVVM Hello/HelloAck handshake"),
            rvisor_infra_volume::VOLUME_PROTO_VERSION
        );
        self.relays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle);
        transport
    }

    fn mount(&self, volume_id: u64, job_id: JobId, epoch: PlacementEpoch) -> FullStackMount {
        let transport = self.connect_relay(volume_id, job_id, epoch);
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job_id, epoch),
            transport,
            Arc::clone(&self.blobs),
            Arc::clone(&self.blobs),
        )
        .expect("mount SharedVolumeMount over full stack")
    }

    fn restore_resume(
        &self,
        snapshot: &VolumeMountSnapshot,
        new_epoch: PlacementEpoch,
    ) -> Result<(FullStackMount, Vec<HeldLease>), VolumeClientError> {
        let transport = self.connect_relay(snapshot.volume_id, snapshot.job_id, new_epoch);
        SharedVolumeMount::restore_resume(
            snapshot,
            new_epoch,
            transport,
            Arc::clone(&self.blobs),
            Arc::clone(&self.blobs),
        )
    }

    fn restore_clone(
        &self,
        snapshot: &VolumeMountSnapshot,
        new_job_id: JobId,
        new_epoch: PlacementEpoch,
    ) -> Result<FullStackMount, VolumeClientError> {
        let transport = self.connect_relay(snapshot.volume_id, new_job_id, new_epoch);
        SharedVolumeMount::restore_clone(
            snapshot,
            new_job_id,
            new_epoch,
            transport,
            Arc::clone(&self.blobs),
            Arc::clone(&self.blobs),
        )
    }

    fn shutdown(self) {
        // Explicit drop enforces relays -> server -> temp dir cleanup order.
        let _ = self.server.bound_addr();
        drop(self);
    }
}

// ---------------------------------------------------------------------------
// 1. Live-Move Resume Hand-Off + Epoch Fencing
// ---------------------------------------------------------------------------

#[test]
fn live_move_resume_hands_off_session_dirty_extents_locks_and_fences_old_epoch() {
    let stack = TestVolumeStack::new("resume-handoff", VolumeServiceConfig::default());
    let vol_id = 101u64;
    stack.create_volume(vol_id);

    let job_a = JobId::new(1, 1001);
    let job_verifier = JobId::new(1, 2002);

    // Source Worker A connects at PlacementEpoch(1).
    let worker_a = stack.mount(vol_id, job_a, PlacementEpoch(1));

    // Create a file on the server, open under Exclusive lease, acquire a POSIX byte-range
    // write lock, and write both 4 KiB-aligned (pages 0 & 1 = 8192 B) and sub-page (offset
    // 8192, 513 B) unpublished dirty extents.
    let file_attr = worker_a
        .create(ROOT_INODE, "migrated.bin", 0o644, 0, 0)
        .unwrap();
    let handle_a = worker_a
        .open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (lease_mode, lease_epoch) = worker_a
        .file_lease(file_attr.inode)
        .expect("exclusive lease held");
    assert_eq!(lease_mode, LeaseMode::Exclusive);

    assert_eq!(
        worker_a
            .lock(file_attr.inode, 42, LockKind::Exclusive, 0, 16384)
            .unwrap(),
        LockResult::Acquired
    );

    let aligned_8k: Vec<u8> = (0..8192usize)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let subpage_513: Vec<u8> = (0..513usize).map(|i| ((i * 13 + 3) & 0xff) as u8).collect();
    assert_eq!(worker_a.write(handle_a, 0, &aligned_8k).unwrap(), 8192);
    assert_eq!(worker_a.write(handle_a, 8192, &subpage_513).unwrap(), 513);

    // Stage pending V3 directory-lease creates under a subdirectory (unpublished on server).
    let dir_attr = worker_a
        .mkdir(ROOT_INODE, "batch_dir", 0o755, 0, 0)
        .unwrap();
    let dir_epoch = worker_a.acquire_dir_lease(dir_attr.inode).unwrap();
    for i in 0..5 {
        let name = format!("staged_{i}.txt");
        let f = worker_a.create(dir_attr.inode, &name, 0o644, 0, 0).unwrap();
        let h = worker_a.open(f.inode, OpenFlags::READ_WRITE).unwrap();
        let body = format!("dir-lease-payload-{i}");
        worker_a.write(h, 0, body.as_bytes()).unwrap();
        worker_a.close(h).unwrap();
    }
    assert_eq!(worker_a.pending_dir_ops(dir_attr.inode), 5);

    // Serialize VolumeMountSnapshot ("RVVS") on Source Worker A and decode on Destination Worker B.
    let snap = worker_a.export_mount_state();
    let encoded = snap.encode().expect("encode RVVS snapshot");
    assert_eq!(&encoded[0..4], &VOLUME_SNAPSHOT_MAGIC);
    let decoded = VolumeMountSnapshot::decode(&encoded).expect("decode RVVS snapshot");
    assert_eq!(decoded, snap);

    // Destination Worker B connects over a brand-new RingPair + SocketVolumeRelayBackend and
    // calls restore_resume at PlacementEpoch(2) against the SAME live VolumeServer.
    let (worker_b, revoked) = stack
        .restore_resume(&decoded, PlacementEpoch(2))
        .expect("restore_resume at epoch 2");
    assert!(
        revoked.is_empty(),
        "no leases should be revoked during clean live move: {revoked:?}"
    );
    assert_eq!(worker_b.session_info().job_id, job_a);
    assert_eq!(worker_b.session_info().placement_epoch, PlacementEpoch(2));
    assert_eq!(
        worker_b.file_lease(file_attr.inode),
        Some((LeaseMode::Exclusive, lease_epoch))
    );
    assert_eq!(worker_b.dir_lease(dir_attr.inode), Some(dir_epoch));
    assert_eq!(worker_b.local_locks(file_attr.inode).len(), 1);
    assert_eq!(worker_b.pending_dir_ops(dir_attr.inode), 5);

    // 1. Source Worker A (PlacementEpoch(1)) MUST be fenced cleanly by VolumeServer and cannot
    //    mutate or corrupt server state.
    let stale_create_err = worker_a
        .create(ROOT_INODE, "zombie_from_old_epoch.txt", 0o644, 0, 0)
        .unwrap_err();
    assert!(
        matches!(
            stale_create_err,
            VolumeClientError::StalePlacementEpoch { .. } | VolumeClientError::StaleSession(_)
        ),
        "expected stale epoch/session fencing error for Worker A, got {stale_create_err:?}"
    );
    let stale_publish_err = worker_a.publish_dirty(file_attr.inode).unwrap_err();
    assert!(
        matches!(
            stale_publish_err,
            VolumeClientError::StalePlacementEpoch { .. } | VolumeClientError::StaleSession(_)
        ),
        "expected stale epoch/session fencing error on Worker A publish, got {stale_publish_err:?}"
    );

    // 2. Destination Worker B retains its unpublished dirty extents, open handle, and lock;
    //    verify local read, write an additional page at offset 12288, unlock, flush, and close!
    assert_eq!(worker_b.read(handle_a, 0, 8192).unwrap(), aligned_8k);
    assert_eq!(worker_b.read(handle_a, 8192, 513).unwrap(), subpage_513);

    let extra_page: Vec<u8> = (0..4096usize)
        .map(|i| ((i * 7 + 99) & 0xff) as u8)
        .collect();
    assert_eq!(worker_b.write(handle_a, 12288, &extra_page).unwrap(), 4096);

    worker_b.unlock(file_attr.inode, 42, 0, 16384).unwrap();
    assert!(worker_b.local_locks(file_attr.inode).is_empty());
    worker_b.close(handle_a).unwrap();
    assert_eq!(worker_b.dirty_bytes(file_attr.inode), 0);

    // Flush the staged V3 directory-lease creates to the server and release the dir lease so
    // an independent third client can read the directory without triggering a pending recall.
    let applied = worker_b.flush_dir_batch(dir_attr.inode).unwrap();
    assert_eq!(applied, 5);
    assert_eq!(worker_b.pending_dir_ops(dir_attr.inode), 0);
    worker_b
        .handle_dir_recall(dir_attr.inode, dir_epoch)
        .unwrap();
    assert!(worker_b.dir_lease(dir_attr.inode).is_none());

    // 3. Independent third client verifies EVERY byte of migrated.bin, every staged dir-lease
    //    file, and confirms Worker A's fenced zombie file was never created!
    let verifier = stack.mount(vol_id, job_verifier, PlacementEpoch(1));

    assert!(
        matches!(
            verifier.lookup(ROOT_INODE, "zombie_from_old_epoch.txt"),
            Err(VolumeClientError::NotFound(_))
        ),
        "fenced Worker A must not have created any file on the server"
    );

    let v_attr = verifier.lookup(ROOT_INODE, "migrated.bin").unwrap();
    assert_eq!(v_attr.size, 16384);
    let vh = verifier.open(v_attr.inode, OpenFlags::READ_ONLY).unwrap();
    let full_bytes = verifier.read(vh, 0, 16384).unwrap();
    verifier.close(vh).unwrap();

    let mut expected = Vec::with_capacity(16384);
    expected.extend_from_slice(&aligned_8k);
    expected.extend_from_slice(&subpage_513);
    expected.resize(12288, 0u8); // hole between 8192+513 and 12288
    expected.extend_from_slice(&extra_page);
    assert_eq!(full_bytes, expected);

    let v_dir = verifier.lookup(ROOT_INODE, "batch_dir").unwrap();
    for i in 0..5 {
        let name = format!("staged_{i}.txt");
        let f = verifier.lookup(v_dir.inode, &name).unwrap();
        let h = verifier.open(f.inode, OpenFlags::READ_ONLY).unwrap();
        let content = verifier.read(h, 0, 64).unwrap();
        verifier.close(h).unwrap();
        assert_eq!(content, format!("dir-lease-payload-{i}").as_bytes());
    }

    stack.shutdown();
}

// ---------------------------------------------------------------------------
// 2. Clone Restore Strips Leases & Detects Concurrent Extent Version Conflict
// ---------------------------------------------------------------------------

#[test]
fn clone_restore_strips_leases_and_detects_concurrent_extent_conflict() {
    // Use a short recall_silence_ms (60 ms) so the frozen template parent's unresponded
    // leases expire cleanly on the live VolumeServer without any test-only backdoor.
    let stack = TestVolumeStack::new(
        "clone-conflict",
        VolumeServiceConfig {
            recall_silence_ms: 60,
            ..VolumeServiceConfig::default()
        },
    );
    let vol_id = 202u64;
    stack.create_volume(vol_id);

    let job_a = JobId::new(1, 1);
    let job_c = JobId::new(1, 2);
    let job_d = JobId::new(1, 3);
    let job_other = JobId::new(1, 4);
    let job_reader = JobId::new(1, 5);

    let clone_clean_bytes = vec![0xAAu8; 4096];
    let clone_race_bytes = vec![0xBBu8; 4096];

    // Source Worker A creates two files with initial committed v1 extents so base_extent_version = 1.
    let worker_a = stack.mount(vol_id, job_a, PlacementEpoch(1));

    let f_clean = worker_a
        .create(ROOT_INODE, "clean_clone.bin", 0o644, 0, 0)
        .unwrap();
    let hc_init = worker_a
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    worker_a.write(hc_init, 0, &[0x11u8; 4096]).unwrap();
    worker_a.close(hc_init).unwrap();

    let f_race = worker_a
        .create(ROOT_INODE, "raced_clone.bin", 0o644, 0, 0)
        .unwrap();
    let hr_init = worker_a
        .open(f_race.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    worker_a.write(hr_init, 0, &[0x22u8; 4096]).unwrap();
    worker_a.close(hr_init).unwrap();

    // Worker A re-opens both files under Exclusive leases, acquires a byte-range lock,
    // and writes unpublished dirty extents (preserving base_extent_version == 1).
    let hc = worker_a
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let hr = worker_a
        .open(f_race.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(
        worker_a
            .lock(f_clean.inode, 7, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    worker_a.write(hc, 0, &clone_clean_bytes).unwrap();
    worker_a.write(hr, 0, &clone_race_bytes).unwrap();

    // Capture RVVS snapshot while Worker A holds leases & locks, then freeze/stop Worker A.
    let encoded = worker_a.export_mount_state().encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    drop(worker_a);

    // --- Subcase A (no concurrent write on f_clean) ---
    let clone_c = stack
        .restore_clone(&decoded, job_c, PlacementEpoch(1))
        .expect("restore_clone for Worker C");
    assert_eq!(clone_c.session_info().job_id, job_c);
    // Clone MUST strip ALL inherited leases and locks!
    assert!(clone_c.file_lease(f_clean.inode).is_none());
    assert!(clone_c.file_lease(f_race.inode).is_none());
    assert!(clone_c.local_locks(f_clean.inode).is_empty());
    assert_eq!(
        clone_c.mmap_shared_writable(f_clean.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );
    // Clone still observes its inherited dirty extent locally.
    assert_eq!(clone_c.read(hc, 0, 4096).unwrap(), clone_clean_bytes);

    // Wait for template Worker A's unresponded Exclusive lease to expire via recall, then
    // Clone C acquires a fresh lease and publishes f_clean cleanly!
    let deadline = Instant::now() + Duration::from_secs(3);
    let published = loop {
        match clone_c.publish_dirty(f_clean.inode) {
            Ok(n) => break n,
            Err(VolumeClientError::LeasePendingRecall { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("unexpected error publishing f_clean on Clone C: {err:?}"),
        }
    };
    assert_eq!(published, 4096);
    assert_eq!(clone_c.dirty_bytes(f_clean.inode), 0);

    // Verify independent reader observes Clone C's published bytes on f_clean.
    let reader = stack.mount(vol_id, job_reader, PlacementEpoch(1));
    let rc = reader.open(f_clean.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(reader.read(rc, 0, 4096).unwrap(), clone_clean_bytes);
    reader.close(rc).unwrap();

    // --- Subcase B (concurrent write conflict on f_race) ---
    // Another client overwrites f_race extent 0 on the live VolumeServer (bumping extent_version 1 -> 2).
    let concurrent_writer = stack.mount(vol_id, job_other, PlacementEpoch(1));
    let concurrent_bytes = vec![0xCCu8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    let h_other = loop {
        match concurrent_writer.open(f_race.inode, OpenFlags::EXCLUSIVE_WRITE) {
            Ok(h) => break h,
            Err(VolumeClientError::LeasePendingRecall { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("unexpected error opening f_race on concurrent writer: {err:?}"),
        }
    };
    concurrent_writer
        .write(h_other, 0, &concurrent_bytes)
        .unwrap();
    concurrent_writer.close(h_other).unwrap();

    // Clone Worker D restores from the SAME snapshot and attempts to publish f_race:
    // MUST fail cleanly with ExtentVersionConflict (expected: 1, actual: 2) and NEVER clobber!
    let clone_d = stack
        .restore_clone(&decoded, job_d, PlacementEpoch(1))
        .expect("restore_clone for Worker D");
    assert!(clone_d.file_lease(f_race.inode).is_none());
    assert!(clone_d.local_locks(f_clean.inode).is_empty());

    let conflict_err = clone_d
        .publish_dirty(f_race.inode)
        .expect_err("Clone D publish must fail with ExtentVersionConflict");
    assert_eq!(
        conflict_err,
        VolumeClientError::ExtentVersionConflict {
            inode: f_race.inode,
            file_offset: 0,
            expected: 1,
            actual: 2,
        }
    );

    // Verify concurrent writer's data on f_race remains completely intact on the server!
    let rr = reader.open(f_race.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(reader.read(rr, 0, 4096).unwrap(), concurrent_bytes);
    reader.close(rr).unwrap();

    stack.shutdown();
}

// ---------------------------------------------------------------------------
// 3. Resume After Lease Revoked While Paused Reports Revocation & Preserves Other Writer
// ---------------------------------------------------------------------------

#[test]
fn resume_after_lease_revoked_while_paused_reports_revocation_and_preserves_other_writer() {
    let stack = TestVolumeStack::new(
        "revoked-while-paused",
        VolumeServiceConfig {
            recall_silence_ms: 60,
            ..VolumeServiceConfig::default()
        },
    );
    let vol_id = 303u64;
    stack.create_volume(vol_id);

    let job_a = JobId::new(1, 301);
    let job_b = JobId::new(1, 302);
    let job_reader = JobId::new(1, 303);

    // Source Worker A creates file, commits initial v1 data, then opens under Exclusive lease,
    // writes local dirty data, and captures RVVS snapshot before pausing.
    let worker_a = stack.mount(vol_id, job_a, PlacementEpoch(1));
    let file_attr = worker_a
        .create(ROOT_INODE, "contended.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = worker_a
        .open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    worker_a.write(h_init, 0, b"initial-committed-v1").unwrap();
    worker_a.close(h_init).unwrap();

    let h_a = worker_a
        .open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (mode_a, epoch_a) = worker_a.file_lease(file_attr.inode).unwrap();
    assert_eq!(mode_a, LeaseMode::Exclusive);
    worker_a
        .write(h_a, 0, b"worker-a-unpublished-while-paused")
        .unwrap();

    let encoded = worker_a.export_mount_state().encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    drop(worker_a);

    // While Worker A is paused, Client B opens & writes the same file under Exclusive lease,
    // triggering server-side recall + expiry after the 60 ms silence window.
    let client_b = stack.mount(vol_id, job_b, PlacementEpoch(1));
    let deadline = Instant::now() + Duration::from_secs(3);
    let h_b = loop {
        match client_b.open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE) {
            Ok(h) => break h,
            Err(VolumeClientError::LeasePendingRecall { .. }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("Client B open failed unexpectedly: {err:?}"),
        }
    };
    let client_b_data = b"client-b-committed-while-a-paused";
    client_b.write(h_b, 0, client_b_data).unwrap();
    client_b.close(h_b).unwrap();

    // Destination Worker B resumes Worker A's snapshot at PlacementEpoch(2).
    // Server MUST report Worker A's revoked file lease in `revoked`.
    let (resumed_a, revoked) = stack
        .restore_resume(&decoded, PlacementEpoch(2))
        .expect("restore_resume must succeed and report revoked leases");
    assert_eq!(
        revoked,
        vec![HeldLease::File {
            inode: file_attr.inode,
            mode: LeaseMode::Exclusive,
            epoch: epoch_a,
        }]
    );
    assert!(resumed_a.is_lease_revoked(file_attr.inode));
    assert!(resumed_a.file_lease(file_attr.inode).is_none());
    // Local dirty bytes were preserved rather than silently dropped, and attempting to publish
    // them fails with ExtentVersionConflict rather than clobbering Client B!
    assert_eq!(
        resumed_a.dirty_bytes(file_attr.inode),
        b"worker-a-unpublished-while-paused".len() as u64
    );
    assert!(matches!(
        resumed_a.publish_dirty(file_attr.inode),
        Err(VolumeClientError::ExtentVersionConflict { .. })
    ));

    // Independent reader confirms Client B's committed writes remain intact on the server!
    let reader = stack.mount(vol_id, job_reader, PlacementEpoch(1));
    let hr = reader.open(file_attr.inode, OpenFlags::READ_ONLY).unwrap();
    let on_server = reader.read(hr, 0, 128).unwrap();
    reader.close(hr).unwrap();
    assert_eq!(on_server, client_b_data);

    stack.shutdown();
}

// ---------------------------------------------------------------------------
// 4. Ignored `--release` 3-Trial Live-Move Hand-Off Microbenchmark
// ---------------------------------------------------------------------------

fn percentile_us(sorted_us: &[f64], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * (sorted_us.len() as f64 - 1.0)).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

#[test]
#[ignore = "bench: run with cargo test --release -p rvisor-infra-volume --test live_move_session_handoff -- --ignored --nocapture --test-threads=1"]
fn bench_live_move_volume_handoff() {
    const TRIALS: usize = 3;
    const HANDOFFS_PER_TRIAL: usize = 20;
    const DIRTY_BYTES: usize = 64 * 1024;
    const PENDING_DIR_CREATES: usize = 10;

    let payload: Vec<u8> = (0..DIRTY_BYTES)
        .map(|i| ((i * 29 + 11) & 0xff) as u8)
        .collect();

    println!(
        "\n=== bench_live_move_volume_handoff ({TRIALS} trials x {HANDOFFS_PER_TRIAL} handoffs; {} KiB dirty + {PENDING_DIR_CREATES} dir creates + 1 exclusive lock) ===",
        DIRTY_BYTES / 1024
    );

    let mut trial_snap_p50 = Vec::with_capacity(TRIALS);
    let mut trial_resume_p50 = Vec::with_capacity(TRIALS);
    let mut trial_flush_p50 = Vec::with_capacity(TRIALS);

    for trial in 1..=TRIALS {
        let stack =
            TestVolumeStack::new(&format!("bench-t{trial}"), VolumeServiceConfig::default());
        let vol_id = 900 + trial as u64;
        stack.create_volume(vol_id);

        let mut snap_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);
        let mut resume_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);
        let mut flush_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);

        for iter in 0..HANDOFFS_PER_TRIAL {
            let job_id = JobId::new(1, (trial * 1000 + iter + 1) as u64);
            let src = stack.mount(vol_id, job_id, PlacementEpoch(1));

            let f_name = format!("bench_file_{iter}.bin");
            let file_attr = src.create(ROOT_INODE, &f_name, 0o644, 0, 0).unwrap();
            let h = src
                .open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            assert_eq!(
                src.lock(
                    file_attr.inode,
                    1,
                    LockKind::Exclusive,
                    0,
                    DIRTY_BYTES as u64
                )
                .unwrap(),
                LockResult::Acquired
            );
            assert_eq!(src.write(h, 0, &payload).unwrap(), DIRTY_BYTES);

            let d_name = format!("bench_dir_{iter}");
            let dir_attr = src.mkdir(ROOT_INODE, &d_name, 0o755, 0, 0).unwrap();
            src.acquire_dir_lease(dir_attr.inode).unwrap();
            for c in 0..PENDING_DIR_CREATES {
                src.create(dir_attr.inode, &format!("f_{c}.txt"), 0o644, 0, 0)
                    .unwrap();
            }

            // Phase 1: snapshot + encode ("RVVS")
            let t0 = Instant::now();
            let snap = src.export_mount_state();
            let encoded = snap.encode().unwrap();
            snap_us.push(t0.elapsed().as_secs_f64() * 1e6);

            // Pre-connect destination relay so Phase 2 measures decode + restore_resume RPC
            // (including server epoch fence & lease handover) without thread-spawn jitter.
            let dst_transport = stack.connect_relay(vol_id, job_id, PlacementEpoch(2));

            // Phase 2: decode + restore_resume
            let t1 = Instant::now();
            let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
            let (dst, revoked) = SharedVolumeMount::restore_resume(
                &decoded,
                PlacementEpoch(2),
                dst_transport,
                Arc::clone(&stack.blobs),
                Arc::clone(&stack.blobs),
            )
            .unwrap();
            resume_us.push(t1.elapsed().as_secs_f64() * 1e6);
            assert!(revoked.is_empty());

            // Phase 3: flush_dirty_extents (publish 64 KiB dirty extents + 10 pending dir creates)
            let t2 = Instant::now();
            let pub_bytes = dst.publish_dirty(file_attr.inode).unwrap();
            let dir_applied = dst.flush_dir_batch(dir_attr.inode).unwrap();
            flush_us.push(t2.elapsed().as_secs_f64() * 1e6);
            assert_eq!(pub_bytes, DIRTY_BYTES as u64);
            assert_eq!(dir_applied, PENDING_DIR_CREATES as u32);

            dst.unlock(file_attr.inode, 1, 0, DIRTY_BYTES as u64)
                .unwrap();
            dst.close(h).unwrap();
            drop(src);
        }

        snap_us.sort_by(f64::total_cmp);
        resume_us.sort_by(f64::total_cmp);
        flush_us.sort_by(f64::total_cmp);

        let s_p50 = percentile_us(&snap_us, 50.0);
        let s_p95 = percentile_us(&snap_us, 95.0);
        let r_p50 = percentile_us(&resume_us, 50.0);
        let r_p95 = percentile_us(&resume_us, 95.0);
        let f_p50 = percentile_us(&flush_us, 50.0);
        let f_p95 = percentile_us(&flush_us, 95.0);

        trial_snap_p50.push(s_p50);
        trial_resume_p50.push(r_p50);
        trial_flush_p50.push(f_p50);

        println!(
            "trial {trial}: snapshot+encode p50={s_p50:.1}us p95={s_p95:.1}us | decode+restore_resume p50={r_p50:.1}us p95={r_p95:.1}us | flush_dirty_extents p50={f_p50:.1}us p95={f_p95:.1}us"
        );

        stack.shutdown();
    }

    trial_snap_p50.sort_by(f64::total_cmp);
    trial_resume_p50.sort_by(f64::total_cmp);
    trial_flush_p50.sort_by(f64::total_cmp);

    println!(
        "3-trial median p50: snapshot+encode={:.1}us | decode+restore_resume={:.1}us | flush_dirty_extents={:.1}us",
        percentile_us(&trial_snap_p50, 50.0),
        percentile_us(&trial_resume_p50, 50.0),
        percentile_us(&trial_flush_p50, 50.0),
    );
}

#[test]
fn concurrent_same_extent_subpage_rebase_over_real_volume_server() {
    let stack = TestVolumeStack::new("subpage-rebase-real-srv", VolumeServiceConfig::default());
    let vol_id = 404u64;
    stack.create_volume(vol_id);

    let mount_a = stack.mount(vol_id, JobId::new(1, 401), PlacementEpoch(1));
    let mount_b = stack.mount(vol_id, JobId::new(1, 402), PlacementEpoch(1));
    let reader = stack.mount(vol_id, JobId::new(1, 403), PlacementEpoch(1));

    // Seed a 512-byte file at extent version 1.
    let attr = mount_a
        .create(ROOT_INODE, "shared-page.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'0'; 512]).unwrap();
    mount_a.close(h_init).unwrap();

    // Both sandboxes open concurrently under SharedWrite, acquire disjoint POSIX byte-range locks
    // inside page 0, and write disjoint 256-byte slots based on version 1.
    let h_a = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount_a
            .lock(attr.inode, 1, LockKind::Exclusive, 0, 256)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_b
            .lock(attr.inode, 2, LockKind::Exclusive, 256, 256)
            .unwrap(),
        LockResult::Acquired
    );
    mount_a.write(h_a, 0, &vec![b'A'; 256]).unwrap();
    mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();

    // A unlocks first (commits v1 -> v2), then B unlocks against stale v1:
    // server returns RVVM ExtentVersionConflict, B rebases ONLY [256..512) onto v2, and commits v3!
    mount_a.unlock(attr.inode, 1, 0, 256).unwrap();
    mount_b.unlock(attr.inode, 2, 256, 256).unwrap();
    mount_a.close(h_a).unwrap();
    mount_b.close(h_b).unwrap();

    // Independent reader verifies BOTH disjoint sub-page writes survived on the real server.
    let h_r = reader.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let final_bytes = reader.read(h_r, 0, 512).unwrap();
    reader.close(h_r).unwrap();
    assert_eq!(&final_bytes[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&final_bytes[256..512], &vec![b'B'; 256][..]);

    stack.shutdown();
}

#[test]
fn bucket_import_recalls_the_lease_covering_each_existing_parent() {
    use rvisor_infra_volume::{RecallNotice, RecallReason, VolumeError};
    for nested in [false, true] {
        let stack = TestVolumeStack::new("import-recall", VolumeServiceConfig::default());
        stack.create_volume(1);
        let mount = stack.mount(1, JobId::new(1, 1), PlacementEpoch(1));
        let (parent, key) = if nested {
            (
                mount.mkdir(ROOT_INODE, "dir", 0o755, 0, 0).unwrap().inode,
                "dir/link/child",
            )
        } else {
            (ROOT_INODE, "link/child")
        };
        let epoch = mount.acquire_dir_lease(parent).unwrap();
        let link = mount.symlink(parent, "link", b"s", 0o777, 0, 0).unwrap();
        let import = || import_empty_key(&stack, key);
        let result = import();
        assert!(
            matches!(result, Err(VolumeError::DirLeasePendingRecall { dir_inode, .. }) if dir_inode == parent),
            "{result:?}"
        );
        assert_eq!(
            stack.service.poll_recalls(1, JobId::new(1, 1)),
            vec![RecallNotice::DirRecall {
                volume_id: 1,
                dir_inode: parent,
                epoch,
                reason: RecallReason::DirMutation
            }]
        );
        mount.handle_dir_recall(parent, epoch).unwrap();
        assert!(matches!(import(), Err(VolumeError::NotDir(i)) if i == link.inode));
    }
}

#[test]
fn leased_creations_report_canonical_owners_through_publication() {
    use rvisor_infra_volume::OwnershipMap;
    for ownership in [
        OwnershipMap::Squash { uid: 123, gid: 456 },
        OwnershipMap::Offset {
            uid_offset: 123,
            gid_offset: 456,
        },
        OwnershipMap::Passthrough,
    ] {
        let stack = TestVolumeStack::new("lease-owner", VolumeServiceConfig::default());
        stack
            .service
            .create_volume(
                1,
                VolumeConfig {
                    tenant_id: 1,
                    ownership,
                    ..VolumeConfig::default()
                },
            )
            .unwrap();
        let mount = stack.mount(1, JobId::new(1, 1), PlacementEpoch(1));
        let direct = mount
            .symlink(ROOT_INODE, "direct", b"s", 0o777, 1, 2)
            .unwrap();
        let owner = (direct.uid, direct.gid);
        assert_eq!(owner, ownership.map_to_canonical(1, 2).unwrap());
        let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let entries = [
            (
                "link",
                mount
                    .symlink(ROOT_INODE, "link", b"s", 0o777, 1, 2)
                    .unwrap(),
            ),
            (
                "file",
                mount.create(ROOT_INODE, "file", 0o644, 1, 2).unwrap(),
            ),
            ("dir", mount.mkdir(ROOT_INODE, "dir", 0o755, 1, 2).unwrap()),
        ];
        for (_, attr) in &entries {
            assert_eq!((attr.uid, attr.gid), owner);
        }
        let check = |mount: &FullStackMount| {
            for (name, _) in &entries {
                let attr = mount.lookup(ROOT_INODE, name).unwrap();
                assert_eq!((attr.uid, attr.gid), owner);
                let stat = mount.getattr(attr.inode).unwrap();
                assert_eq!((stat.uid, stat.gid), owner);
            }
        };
        check(&mount);
        let snapshot =
            VolumeMountSnapshot::decode(&mount.export_mount_state().encode().unwrap()).unwrap();
        drop(mount);
        let (mount, revoked) = stack.restore_resume(&snapshot, PlacementEpoch(2)).unwrap();
        assert!(revoked.is_empty());
        check(&mount);
        mount.flush_dir_batch(ROOT_INODE).unwrap();
        check(&mount);
        mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
        check(&mount);
    }
}

fn import_empty_key_in(
    stack: &TestVolumeStack,
    target_dir: rvisor_infra_volume::InodeId,
    key: &str,
) -> Result<rvisor_infra_volume::VolumeResponse, rvisor_infra_volume::VolumeError> {
    use rvisor_infra_volume::{
        ExternalPin, ImportedBucketObject, VolumeRequest, VolumeRequestEnvelope,
    };
    stack.service.execute(VolumeRequestEnvelope {
        session_id: 0,
        seq: 0,
        request: VolumeRequest::ImportBucketPrefix {
            volume_id: 1,
            grant_id: 1,
            bucket: "b".into(),
            prefix: String::new(),
            target_dir,
            eager: false,
            objects: vec![ImportedBucketObject {
                key: key.into(),
                size: 0,
                pin: ExternalPin::ETag("empty".into()),
                mtime_unix_ms: 1,
            }],
        },
    })
}

fn import_empty_key(
    stack: &TestVolumeStack,
    key: &str,
) -> Result<rvisor_infra_volume::VolumeResponse, rvisor_infra_volume::VolumeError> {
    import_empty_key_in(stack, ROOT_INODE, key)
}

#[test]
fn bucket_import_recalls_exclusive_holder_before_replacing_extents() {
    use rvisor_infra_volume::{RecallNotice, RecallReason, VolumeError};
    let stack = TestVolumeStack::new("import-file-lease", VolumeServiceConfig::default());
    stack.create_volume(1);
    let job = JobId::new(1, 1);
    let mount = stack.mount(1, job, PlacementEpoch(1));
    let inode = mount.create(ROOT_INODE, "file", 0o644, 0, 0).unwrap().inode;
    let handle = mount.open(inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(handle, 0, b"abc").unwrap();
    mount.fsync(handle).unwrap();
    let (_, epoch) = mount.file_lease(inode).unwrap();
    let result = import_empty_key(&stack, "file");
    assert!(
        matches!(result, Err(VolumeError::LeasePendingRecall {inode: i, holder_job_id}) if i == inode && holder_job_id == job),
        "{result:?}"
    );
    assert_eq!(stack.service.read_file_bytes(1, inode).unwrap(), b"abc");
    assert_eq!(
        stack.service.poll_recalls(1, job),
        vec![RecallNotice::FileRecall {
            volume_id: 1,
            inode,
            epoch,
            reason: RecallReason::TruncateConflict
        }]
    );
    mount.handle_file_recall(inode, epoch).unwrap();
    import_empty_key(&stack, "file").unwrap();
    assert_eq!(mount.getattr(inode).unwrap().size, 0);
    mount.close(handle).unwrap();
}

#[test]
fn bucket_import_passes_nonempty_ancestor_outside_root_lease() {
    let stack = TestVolumeStack::new("import-ancestor", VolumeServiceConfig::default());
    stack.create_volume(1);
    let job = JobId::new(1, 1);
    let mount = stack.mount(1, job, PlacementEpoch(1));
    let a = mount.mkdir(ROOT_INODE, "a", 0o755, 0, 0).unwrap();
    mount.create(a.inode, "existing", 0o644, 0, 0).unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    import_empty_key(&stack, "a/b").unwrap();
    assert!(stack.service.poll_recalls(1, job).is_empty());
    mount.lookup(a.inode, "b").unwrap();
}

#[test]
fn bucket_import_recalls_parent_of_an_empty_directory_pending_removal() {
    use rvisor_infra_volume::VolumeError;
    let stack = TestVolumeStack::new("import-rmdir", VolumeServiceConfig::default());
    stack.create_volume(1);
    let mount = stack.mount(1, JobId::new(1, 1), PlacementEpoch(1));
    mount.mkdir(ROOT_INODE, "a", 0o755, 0, 0).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.unlink(ROOT_INODE, "a", true).unwrap();
    assert!(matches!(
        import_empty_key(&stack, "a/b"),
        Err(VolumeError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            ..
        })
    ));
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    import_empty_key(&stack, "a/b").unwrap();
}

#[test]
fn bucket_import_recalls_shared_write_holders_before_replacing_extents() {
    use rvisor_infra_volume::{RecallNotice, RecallReason, VolumeError};
    let stack = TestVolumeStack::new("import-shared-file-lease", VolumeServiceConfig::default());
    stack.create_volume(1);
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    let mount_a = stack.mount(1, job_a, PlacementEpoch(1));
    let mount_b = stack.mount(1, job_b, PlacementEpoch(1));
    let inode = mount_a
        .create(ROOT_INODE, "file", 0o644, 0, 0)
        .unwrap()
        .inode;
    let handle_a = mount_a.open(inode, OpenFlags::SHARED_WRITE).unwrap();
    let handle_b = mount_b.open(inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(handle_a, 0, b"abc").unwrap();
    let (_, epoch_a) = mount_a.file_lease(inode).unwrap();
    let (_, epoch_b) = mount_b.file_lease(inode).unwrap();

    // First import recalls every active SHARED_WRITE holder before replacing the file.
    let result = import_empty_key(&stack, "file");
    assert!(
        matches!(
            result,
            Err(VolumeError::LeasePendingRecall {
                inode: i,
                holder_job_id,
            }) if i == inode && holder_job_id == job_a
        ),
        "{result:?}"
    );
    assert_eq!(
        stack.service.poll_recalls(1, job_a),
        vec![RecallNotice::FileRecall {
            volume_id: 1,
            inode,
            epoch: epoch_a,
            reason: RecallReason::TruncateConflict,
        }]
    );
    assert_eq!(
        stack.service.poll_recalls(1, job_b),
        vec![RecallNotice::FileRecall {
            volume_id: 1,
            inode,
            epoch: epoch_b,
            reason: RecallReason::TruncateConflict,
        }]
    );

    // Releasing only the first holder flushes its dirty bytes; the import still waits on job_b.
    mount_a.handle_file_recall(inode, epoch_a).unwrap();
    assert_eq!(stack.service.read_file_bytes(1, inode).unwrap(), b"abc");
    let result = import_empty_key(&stack, "file");
    assert!(
        matches!(
            result,
            Err(VolumeError::LeasePendingRecall {
                inode: i,
                holder_job_id,
            }) if i == inode && holder_job_id == job_b
        ),
        "{result:?}"
    );

    // Once all holders release, the import commits and a subsequent fsync cannot clobber it.
    mount_b.handle_file_recall(inode, epoch_b).unwrap();
    import_empty_key(&stack, "file").unwrap();
    assert!(stack.service.read_file_bytes(1, inode).unwrap().is_empty());
    assert_eq!(mount_a.getattr(inode).unwrap().size, 0);
    mount_a.fsync(handle_a).unwrap();
    assert!(stack.service.read_file_bytes(1, inode).unwrap().is_empty());
    assert_eq!(mount_a.getattr(inode).unwrap().size, 0);

    mount_a.close(handle_a).unwrap();
    mount_b.close(handle_b).unwrap();
}

#[test]
fn bucket_import_into_target_dir_recalls_parent_lease_pending_removal() {
    use rvisor_infra_volume::{RecallNotice, RecallReason, VolumeError};
    let stack = TestVolumeStack::new(
        "import-target-dir-parent-lease",
        VolumeServiceConfig::default(),
    );
    stack.create_volume(1);
    let job = JobId::new(1, 1);
    let mount = stack.mount(1, job, PlacementEpoch(1));

    // Case A: empty directory `a` has a pending rmdir under ROOT_INODE's lease.
    let a = mount.mkdir(ROOT_INODE, "a", 0o755, 0, 0).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.unlink(ROOT_INODE, "a", true).unwrap();
    let result = import_empty_key_in(&stack, a.inode, "b");
    assert!(
        matches!(
            result,
            Err(VolumeError::DirLeasePendingRecall {
                dir_inode: ROOT_INODE,
                holder_job_id,
            }) if holder_job_id == job
        ),
        "{result:?}"
    );
    assert_eq!(
        stack.service.poll_recalls(1, job),
        vec![RecallNotice::DirRecall {
            volume_id: 1,
            dir_inode: ROOT_INODE,
            epoch,
            reason: RecallReason::DirMutation,
        }]
    );
    // Flushing the recalled lease completes rmdir("a") cleanly without NotEmpty,
    // and retrying the import against the removed inode reports NotFound.
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    let result = import_empty_key_in(&stack, a.inode, "b");
    assert!(
        matches!(result, Err(VolumeError::NotFound(_))),
        "{result:?}"
    );

    // Case B: if the empty target directory stays when the parent lease is released,
    // retrying the import commits cleanly.
    let c = mount.mkdir(ROOT_INODE, "c", 0o755, 0, 0).unwrap();
    let epoch2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let result = import_empty_key_in(&stack, c.inode, "b");
    assert!(
        matches!(
            result,
            Err(VolumeError::DirLeasePendingRecall {
                dir_inode: ROOT_INODE,
                holder_job_id,
            }) if holder_job_id == job
        ),
        "{result:?}"
    );
    mount.handle_dir_recall(ROOT_INODE, epoch2).unwrap();
    import_empty_key_in(&stack, c.inode, "b").unwrap();
    mount.lookup(c.inode, "b").unwrap();
}

#[test]
fn a_directory_created_under_a_lease_reports_its_creation_attributes_until_revalidated() {
    use std::sync::mpsc;

    use rvisor_warden_volume::{RelayVolumeTransport, VolumeRequest, VolumeRequestEnvelope};

    let stack = TestVolumeStack::new("dir-attr", VolumeServiceConfig::default());
    stack.create_volume(1);
    let job = JobId::new(1, 1);
    let epoch = PlacementEpoch(1);
    let backend = SocketVolumeRelayBackend::parse(&stack.addr).unwrap();
    let (entered, publishing) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let timeout = Duration::from_secs(10);
    let requests = AtomicU64::new(0);
    let relay = RelayVolumeTransport::new(1, |volume, seq, frame| {
        if matches!(
            VolumeMessage::decode_frame(frame)?.1,
            VolumeMessage::Request(VolumeRequestEnvelope {
                request: VolumeRequest::PublishDirBatch { .. },
                ..
            })
        ) {
            entered.send(()).unwrap();
            released.lock().unwrap().recv_timeout(timeout).unwrap();
        }
        requests.fetch_add(1, Ordering::Relaxed);
        backend
            .forward(job, 1, epoch, volume, seq, frame)
            .map_err(|e| VolumeClientError::Disconnected(e.to_string()))
    });
    relay.handshake().unwrap();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, job, epoch),
        relay,
        stack.blobs.clone(),
        stack.blobs.clone(),
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let p = mount.mkdir(ROOT_INODE, "p", 0o755, 0, 0).unwrap();
    mount.mkdir(p.inode, "a", 0o755, 0, 0).unwrap();
    let calls = || requests.load(Ordering::Relaxed);
    let before = calls();
    assert_eq!(p.nlink, 2);
    assert_eq!(mount.lookup(ROOT_INODE, "p").unwrap(), p);
    assert_eq!(mount.getattr(p.inode).unwrap(), p);
    assert_eq!(calls(), before);

    thread::scope(|scope| {
        let flush = scope.spawn(|| mount.flush_dir_batch(ROOT_INODE).unwrap());
        publishing.recv_timeout(timeout).unwrap();
        let lookup = scope.spawn(|| mount.lookup(ROOT_INODE, "p").unwrap());
        let getattr = scope.spawn(|| mount.getattr(p.inode).unwrap());
        assert_eq!(lookup.join().unwrap(), p);
        assert_eq!(getattr.join().unwrap(), p);
        assert_eq!(calls(), before);
        release.send(()).unwrap();
        assert_eq!(flush.join().unwrap(), 2);
    });

    assert_eq!(mount.lookup(ROOT_INODE, "p").unwrap(), p);
    assert_eq!(calls(), before + 1);
    let published = mount.getattr(p.inode).unwrap();
    assert_eq!(published.nlink, 3);
    assert_eq!(calls(), before + 2);
    assert_eq!(mount.lookup(ROOT_INODE, "p").unwrap(), published);
    assert_eq!(calls(), before + 2);
}

#[test]
fn relay_frame_budget_matches_pager_payload() {
    use rvisor_warden_volume::{RelayVolumeTransport, VolumeTransport};
    let relay = RelayVolumeTransport::new(1, |_, _, _: &[u8]| unreachable!());
    assert_eq!(
        relay.max_frame_len(),
        rvisor_worker_pager::proto::MAX_VOLUME_RELAY_PAYLOAD
    );
    assert_eq!(relay.max_frame_len(), 122_880);
}
