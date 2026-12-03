use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LeafManifest, LocalDirStore};
use rvisor_worker_pager::PagerBlobStore;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub sidecar: u64,
    pub sidecar_bytes: u64,
    pub head: u64,
    pub get: u64,
    pub get_bytes: u64,
    pub range: u64,
    pub range_bytes: u64,
}

pub struct CountingStore {
    inner: Arc<LocalDirStore>,
    reads: Mutex<Reads>,
}

impl CountingStore {
    pub fn new(inner: Arc<LocalDirStore>) -> Self {
        Self {
            inner,
            reads: Mutex::default(),
        }
    }

    pub fn reads(&self) -> Reads {
        *self.reads.lock().unwrap()
    }
}

impl BlobStore for CountingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.reads.lock().unwrap().head += 1;
        self.inner.head(id)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get(id)?;
        let mut reads = self.reads.lock().unwrap();
        reads.get += 1;
        reads.get_bytes += bytes.len() as u64;
        Ok(bytes)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let bytes = self.inner.get_range(id, offset, len)?;
        let mut reads = self.reads.lock().unwrap();
        reads.range += 1;
        reads.range_bytes += bytes.len() as u64;
        Ok(bytes)
    }

    fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

impl PagerBlobStore for CountingStore {
    fn get_leaf_manifest_sidecar(&self, id: &BlobId) -> Result<Option<LeafManifest>, BlobError> {
        let manifest = self.inner.get_leaf_manifest_sidecar(id)?;
        let mut reads = self.reads.lock().unwrap();
        reads.sidecar += 1;
        if let Some(m) = &manifest {
            reads.sidecar_bytes += m.encode().len() as u64;
        }
        Ok(manifest)
    }
}
