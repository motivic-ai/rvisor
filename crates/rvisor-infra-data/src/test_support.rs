use crate::ManualClock;
use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use std::sync::Arc;

pub(crate) fn advancing_blob_store(
    clock: &Arc<ManualClock>,
    advance_on_get_ms: u64,
) -> Arc<dyn BlobStore> {
    Arc::new(ClockAdvancingBlobStore {
        inner: MemoryStore::new(),
        clock: Arc::clone(clock),
        advance_on_get_ms,
    })
}

struct ClockAdvancingBlobStore {
    inner: MemoryStore,
    clock: Arc<ManualClock>,
    advance_on_get_ms: u64,
}

impl rvisor_blob::BlobStore for ClockAdvancingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.clock.advance_ms(self.advance_on_get_ms);
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}
