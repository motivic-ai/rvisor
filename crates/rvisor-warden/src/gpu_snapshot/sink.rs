//! [`CustomStorageSink`] implementation backed directly by [`BlobStore`].

use rvisor_blob::BlobStore;
use rvisor_kernel_core::{ExtentRun, RegionId};
use rvisor_warden_gpu::nvidia::GpuUuid;
#[cfg(doc)]
use rvisor_warden_gpu::snapshot::{CheckpointStorageMode, GpuSnapshotOrchestrator};
use rvisor_warden_gpu::snapshot::{
    CudaDriverError, CustomStorageSink, GpuExtentRef, SnapshotError as GpuSnapshotError,
};

/// Default reserved GPU VRAM overhead for the CUDA checkpoint helper's primary context (64 MiB).
pub const DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES: u64 = 64 * 1024 * 1024;

/// [`CustomStorageSink`] backed directly by a [`BlobStore`].
///
/// Streams GPU VRAM checkpoint chunks into `store` as content-addressed
/// [`rvisor_blob::BlobClass::Data`] blobs so [`GpuSnapshotOrchestrator`] in
/// [`CheckpointStorageMode::CustomStorage`] persists extents directly to
/// `rvisor-blob` with zero guest RAM headroom overhead.
pub struct BlobStoreCustomStorageSink<'a> {
    store: &'a dyn BlobStore,
    next_region_id: u64,
    helper_overhead_bytes: u64,
}

impl<'a> BlobStoreCustomStorageSink<'a> {
    /// Create a new sink backed by `store` with [`DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES`].
    pub fn new(store: &'a dyn BlobStore) -> Self {
        Self::with_helper_overhead(store, DEFAULT_HELPER_CONTEXT_OVERHEAD_BYTES)
    }

    /// Create a new sink backed by `store` with an explicit helper-context VRAM overhead.
    pub fn with_helper_overhead(store: &'a dyn BlobStore, helper_overhead_bytes: u64) -> Self {
        Self {
            store,
            next_region_id: 1,
            helper_overhead_bytes,
        }
    }
}

impl CustomStorageSink for BlobStoreCustomStorageSink<'_> {
    fn write_gpu_extent(
        &mut self,
        tgid: u32,
        gpu_uuid: GpuUuid,
        data: &[u8],
    ) -> Result<GpuExtentRef, GpuSnapshotError> {
        let (blob_id, _meta) = self
            .store
            .put_data(data)
            .map_err(|e| GpuSnapshotError::Driver(CudaDriverError::StorageError(e.to_string())))?;
        let region_id = self.next_region_id;
        self.next_region_id = self.next_region_id.saturating_add(1);
        let byte_len = data.len() as u64;
        Ok(GpuExtentRef {
            blob_id,
            extent: ExtentRun {
                region: RegionId(region_id),
                offset: 0,
                len: byte_len,
            },
            gpu_uuid,
            tgid,
            byte_len,
        })
    }

    fn read_gpu_extent(&self, extent_ref: &GpuExtentRef) -> Result<Vec<u8>, GpuSnapshotError> {
        let bytes = self
            .store
            .get_verified(&extent_ref.blob_id)
            .map_err(|e| GpuSnapshotError::Driver(CudaDriverError::StorageError(e.to_string())))?;
        if bytes.len() as u64 != extent_ref.byte_len {
            return Err(GpuSnapshotError::Driver(CudaDriverError::StorageError(
                format!(
                    "GPU extent blob {:?} length mismatch: expected {} bytes, got {}",
                    extent_ref.blob_id,
                    extent_ref.byte_len,
                    bytes.len()
                ),
            )));
        }
        Ok(bytes)
    }

    fn helper_context_overhead_bytes(&self) -> u64 {
        self.helper_overhead_bytes
    }
}
