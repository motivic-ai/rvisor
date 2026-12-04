//! Shared test helpers for `volume_service` integration tests.

use std::process::Child;
use std::sync::Arc;

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    ExtentBacking, ExtentDelta, ExternalObjectStore, LocalWalVolumeLog, ManualClock, SessionId,
    VolumeError, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeService,
    VolumeServiceConfig,
};
use rvisor_protocol::JobId;

pub(crate) fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-infra-volume-it-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct ChildGuard(pub(crate) Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

pub(crate) fn call(
    svc: &VolumeService,
    session_id: SessionId,
    seq: u64,
    request: VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq,
        request,
    })
}

pub(crate) fn put_extent(store: &dyn BlobStore, file_offset: u64, bytes: &[u8]) -> ExtentDelta {
    let (blob_id, _) = store.put_data(bytes).expect("put_data");
    ExtentDelta {
        file_offset,
        len: bytes.len() as u64,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id,
            offset: 0,
            len: bytes.len() as u32,
        }),
    }
}

pub(crate) fn make_service(
    dir: &tempfile::TempDir,
    clock: Arc<ManualClock>,
    bucket: Option<Arc<dyn ExternalObjectStore>>,
    cfg: VolumeServiceConfig,
) -> (
    Arc<LocalDirStore>,
    Arc<LocalWalVolumeLog>,
    Arc<VolumeService>,
) {
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).expect("open wal"));
    let svc = Arc::new(
        VolumeService::open(store.clone(), log.clone(), clock, bucket, cfg)
            .expect("open volume service"),
    );
    (store, log, svc)
}
