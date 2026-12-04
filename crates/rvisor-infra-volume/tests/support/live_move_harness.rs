//! Shared live-move session handoff harness.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, SystemClock, VolumeConfig, VolumeServer,
    VolumeServerHandle, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_ring::{RingConfig, RingError, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, HeldLease, MountConfig, RingVolumeTransport, SharedVolumeMount,
    VolumeClientError, VolumeMessage, VolumeMountSnapshot, WireVolumeError, wire_code,
};
use rvisor_worker_pager::{PagerError, SocketVolumeRelayBackend, VolumeRelayBackend};

// ---------------------------------------------------------------------------
// RAII Test Harness: TempDir, Blob Adapter, Ring+Socket Relay, VolumeServer
// ---------------------------------------------------------------------------

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vol-live-move-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Adapts `LocalDirStore` directly to `rvisor-warden-volume`'s `BlobUploader` / `BlobReader`.
pub struct LocalDirBlobAdapter {
    pub store: Arc<LocalDirStore>,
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
pub struct RingRelayHandle {
    pub transport: Arc<RingVolumeTransport>,
    pub stop: Arc<AtomicBool>,
    pub join: Option<JoinHandle<()>>,
}

impl RingRelayHandle {
    pub fn spawn(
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

pub type FullStackMount =
    SharedVolumeMount<Arc<RingVolumeTransport>, Arc<LocalDirBlobAdapter>, Arc<LocalDirBlobAdapter>>;

/// Full-stack test environment.
///
/// Field drop order is strictly:
/// 1. `relays` (close all rings & join all worker relay threads),
/// 2. `server` (stop TCP accept loop & join all server connection threads),
/// 3. `_tmp` (remove temp directories only after all threads have exited).
pub struct TestVolumeStack {
    pub relays: Mutex<Vec<RingRelayHandle>>,
    pub server: VolumeServerHandle,
    pub service: Arc<VolumeService>,
    pub blobs: Arc<LocalDirBlobAdapter>,
    pub addr: String,
    pub _tmp: TempDir,
}

impl TestVolumeStack {
    pub fn new(label: &str, svc_cfg: VolumeServiceConfig) -> Self {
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

    pub fn create_volume(&self, volume_id: u64) {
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
    pub fn connect_relay(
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

    pub fn mount(&self, volume_id: u64, job_id: JobId, epoch: PlacementEpoch) -> FullStackMount {
        let transport = self.connect_relay(volume_id, job_id, epoch);
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job_id, epoch),
            transport,
            Arc::clone(&self.blobs),
            Arc::clone(&self.blobs),
        )
        .expect("mount SharedVolumeMount over full stack")
    }

    pub fn restore_resume(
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

    pub fn restore_clone(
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

    pub fn shutdown(self) {
        // Explicit drop enforces relays -> server -> temp dir cleanup order.
        let _ = self.server.bound_addr();
        drop(self);
    }
}

// ---------------------------------------------------------------------------
// 1. Live-Move Resume Hand-Off + Epoch Fencing
// ---------------------------------------------------------------------------
