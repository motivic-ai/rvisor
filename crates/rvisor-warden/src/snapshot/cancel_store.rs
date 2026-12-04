use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, IndexEnvelope, LeafManifest};

/// Wrapper around a [`BlobStore`] that aborts subsequent Phase 2 writes once
/// `cancelled` is set (e.g. when the post-Phase-1 GPU resume hook fails).
pub(super) struct CancellableBlobStore {
    pub(super) inner: Arc<dyn BlobStore>,
    pub(super) cancelled: Arc<AtomicBool>,
}

impl CancellableBlobStore {
    #[inline]
    fn check_cancelled(&self) -> Result<(), BlobError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(BlobError::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "snapshot Phase 2 aborted after post-Phase-1 hook failure",
            )));
        }
        Ok(())
    }
}

impl BlobStore for CancellableBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.check_cancelled()?;
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        self.inner.get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        self.inner.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.check_cancelled()?;
        self.inner.store_leaf_manifest(id, manifest)
    }

    fn put_data(&self, data: &[u8]) -> Result<(BlobId, BlobMeta), BlobError> {
        self.check_cancelled()?;
        self.inner.put_data(data)
    }

    fn put_index(&self, env: &IndexEnvelope) -> Result<(BlobId, BlobMeta), BlobError> {
        self.check_cancelled()?;
        self.inner.put_index(env)
    }
}
