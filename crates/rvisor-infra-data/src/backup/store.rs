//! Content-addressed object-store abstraction for Raft snapshot backups and adapters
//! over `rvisor-blob` backends ([`S3Store`], `LocalDirStore`, `MemoryStore`).

use std::fmt;
use std::sync::Arc;

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobStore, S3Config, S3RequestCounter, S3Store};

use crate::error::DataError;

/// Map a [`BlobError`] from an underlying backup object store into [`DataError`].
#[inline]
pub(crate) fn map_blob_err(err: BlobError) -> DataError {
    match err {
        BlobError::NotFound(id) => DataError::NotFound(format!("backup blob not found: {id:?}")),
        other => DataError::Io(format!("backup object store error: {other}")),
    }
}

/// Content-addressed object-store trait for immutable Raft snapshot backup artifacts.
///
/// Snapshot payloads (`RVDS` v6) and spilled primitive blobs are stored under
/// [`BlobClass::Data`], while `RVBK` v1 backup manifests are stored under
/// [`BlobClass::Index`] so listing cluster backups scans only manifest records.
pub trait BackupObjectStore: Send + Sync {
    /// Store immutable bytes under content-addressed `id`.
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> Result<(), DataError>;

    /// Read bytes for `id`.
    fn get_blob(&self, id: &BlobId) -> Result<Vec<u8>, DataError>;

    /// List all stored blob IDs in `class` (or all classes when `None`).
    fn list_blobs(&self, class: Option<BlobClass>) -> Result<Vec<BlobId>, DataError>;

    /// Delete a blob by `id` (returns `true` if deleted, `false` if absent).
    fn delete_blob(&self, id: &BlobId) -> Result<bool, DataError>;
}

impl<T: BackupObjectStore + ?Sized> BackupObjectStore for Arc<T> {
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> Result<(), DataError> {
        (**self).put_blob(id, bytes)
    }

    fn get_blob(&self, id: &BlobId) -> Result<Vec<u8>, DataError> {
        (**self).get_blob(id)
    }

    fn list_blobs(&self, class: Option<BlobClass>) -> Result<Vec<BlobId>, DataError> {
        (**self).list_blobs(class)
    }

    fn delete_blob(&self, id: &BlobId) -> Result<bool, DataError> {
        (**self).delete_blob(id)
    }
}

/// [`BackupObjectStore`] adapter wrapping any `rvisor-blob` [`BlobStore`]
/// (`S3Store`, `LocalDirStore`, `MemoryStore`, etc.).
pub struct BlobStoreBackupAdapter<B: BlobStore + ?Sized> {
    inner: Arc<B>,
}

impl<B: BlobStore + ?Sized> Clone for BlobStoreBackupAdapter<B> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<B: BlobStore + ?Sized> fmt::Debug for BlobStoreBackupAdapter<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobStoreBackupAdapter")
            .finish_non_exhaustive()
    }
}

impl<B: BlobStore + ?Sized> BlobStoreBackupAdapter<B> {
    /// Wrap an existing `Arc<B>` as a [`BackupObjectStore`].
    pub fn new(inner: Arc<B>) -> Self {
        Self { inner }
    }

    /// Borrow the underlying [`BlobStore`] handle.
    pub fn inner(&self) -> &Arc<B> {
        &self.inner
    }
}

impl<B: BlobStore> BlobStoreBackupAdapter<B> {
    /// Wrap an owned [`BlobStore`] instance inside an [`Arc`].
    pub fn from_store(store: B) -> Self {
        Self::new(Arc::new(store))
    }
}

impl<B: BlobStore + ?Sized> BackupObjectStore for BlobStoreBackupAdapter<B> {
    fn put_blob(&self, id: &BlobId, bytes: &[u8]) -> Result<(), DataError> {
        self.inner.put(id, bytes).map(|_| ()).map_err(map_blob_err)
    }

    fn get_blob(&self, id: &BlobId) -> Result<Vec<u8>, DataError> {
        self.inner.get(id).map_err(map_blob_err)
    }

    fn list_blobs(&self, class: Option<BlobClass>) -> Result<Vec<BlobId>, DataError> {
        self.inner
            .list(class)
            .map(|entries| entries.into_iter().map(|(id, _)| id).collect())
            .map_err(map_blob_err)
    }

    fn delete_blob(&self, id: &BlobId) -> Result<bool, DataError> {
        self.inner.delete(id, None).map_err(map_blob_err)
    }
}

/// Real S3 / S3-compatible [`BackupObjectStore`] backed by [`rvisor_blob::S3Store`].
pub type S3BackupStore = BlobStoreBackupAdapter<S3Store>;

impl S3BackupStore {
    /// Construct an [`S3BackupStore`] from an [`S3Config`].
    pub fn from_s3_config(cfg: S3Config) -> Result<Self, DataError> {
        let store = S3Store::new(cfg).map_err(map_blob_err)?;
        Ok(Self::from_store(store))
    }

    /// Per-API counter of S3 requests sent by the underlying [`S3Store`].
    pub fn request_counter(&self) -> &Arc<S3RequestCounter> {
        self.inner.request_counter()
    }
}
