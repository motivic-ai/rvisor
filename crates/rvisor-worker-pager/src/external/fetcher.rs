//! Pluggable external object store fetcher trait and default [`ExternalRangeStore`]-backed
//! implementation.

use std::fs::File;
use std::io::{self, Read};
use std::sync::Arc;

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;

use rvisor_blob::{
    BlobError, BucketMountGrant, ExternalListPage, ExternalObjectMeta, ExternalObjectRef,
    ExternalPin, ExternalRangeStore, MultipartUploadConfig,
};

use super::normalize_etag_str;

/// Pluggable backend for content-pinned ranged reads, metadata, listings, and writes against
/// external object stores.
pub trait ExternalFetcher: Send + Sync {
    /// Register a worker-authorized [`BucketMountGrant`].
    fn register_grant(&self, grant: BucketMountGrant) -> Result<(), BlobError> {
        let _ = grant;
        Ok(())
    }

    /// Revoke a previously registered grant for `(tenant_id, grant_id)`.
    fn revoke_grant(&self, tenant_id: u64, grant_id: u32) {
        let _ = (tenant_id, grant_id);
    }

    /// Resolve the total byte size of a content-pinned external object.
    ///
    /// Must return [`BlobError::ExternalContentChanged`] if an unversioned object's current ETag
    /// no longer matches `pin`. Returning `Ok(None)` indicates the pinned object exists (e.g. a
    /// non-latest version on a versioned bucket) and its range should be fetched directly.
    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError>;

    /// Perform a content-pinned ranged read of `[offset, offset + len)`.
    ///
    /// Must return [`BlobError::ExternalContentChanged`] if the pinned version or ETag no longer
    /// matches.
    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError>;

    /// Issue an unpinned `HeadObject` to resolve size, content pin, and last-modified timestamp.
    fn head_object(
        &self,
        grant: &BucketMountGrant,
        key: &str,
    ) -> Result<(ExternalObjectRef, ExternalObjectMeta), BlobError> {
        let _ = (grant, key);
        Err(BlobError::InvalidConfig(
            "head_object not supported by this ExternalFetcher".into(),
        ))
    }

    /// Issue a `ListObjectsV2` request under `prefix` within `grant`.
    fn list_objects(
        &self,
        grant: &BucketMountGrant,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<ExternalListPage, BlobError> {
        let _ = (grant, prefix, delimiter, continuation_token, max_keys);
        Err(BlobError::InvalidConfig(
            "list_objects not supported by this ExternalFetcher".into(),
        ))
    }

    /// Stream `[offset, offset + len)` from `file` into `(grant, key)` without mutating `file`'s
    /// seek cursor.
    fn put_object_file(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<ExternalObjectRef, BlobError> {
        let _ = (grant, key, file, offset, len);
        Err(BlobError::InvalidConfig(
            "put_object_file not supported by this ExternalFetcher".into(),
        ))
    }

    /// Delete `(grant, key)` from the external bucket.
    fn delete_object(&self, grant: &BucketMountGrant, key: &str) -> Result<(), BlobError> {
        let _ = (grant, key);
        Err(BlobError::InvalidConfig(
            "delete_object not supported by this ExternalFetcher".into(),
        ))
    }
}

/// Default [`ExternalFetcher`] backed by [`rvisor_blob::ExternalRangeStore`].
#[derive(Debug)]
pub struct ExternalRangeStoreFetcher {
    store: Arc<ExternalRangeStore>,
    multipart_config: MultipartUploadConfig,
}

impl ExternalRangeStoreFetcher {
    /// Wrap an [`ExternalRangeStore`] with default [`MultipartUploadConfig`].
    pub fn new(store: Arc<ExternalRangeStore>) -> Self {
        Self {
            store,
            multipart_config: MultipartUploadConfig::default(),
        }
    }

    /// Override the [`MultipartUploadConfig`] used by [`ExternalFetcher::put_object_file`].
    pub fn with_multipart_config(mut self, config: MultipartUploadConfig) -> Self {
        self.multipart_config = config;
        self
    }

    /// Return the underlying [`ExternalRangeStore`].
    pub fn store(&self) -> &Arc<ExternalRangeStore> {
        &self.store
    }
}

impl ExternalFetcher for ExternalRangeStoreFetcher {
    fn register_grant(&self, grant: BucketMountGrant) -> Result<(), BlobError> {
        self.store.register_grant(grant)
    }

    fn revoke_grant(&self, tenant_id: u64, grant_id: u32) {
        let _ = self.store.revoke_grant(tenant_id, grant_id);
    }

    fn head_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        let (obj_ref, meta) = self
            .store
            .head_and_pin(grant.tenant_id, grant.grant_id, key)?;
        match (pin, &obj_ref.pin) {
            (ExternalPin::Etag(expected), ExternalPin::Etag(actual)) => {
                if normalize_etag_str(expected) != normalize_etag_str(actual) {
                    return Err(BlobError::ExternalContentChanged {
                        bucket: grant.bucket.clone(),
                        key: key.to_owned(),
                        expected_pin: pin.to_string(),
                    });
                }
                Ok(Some(meta.size))
            }
            (ExternalPin::Etag(_), ExternalPin::VersionId(_)) => {
                // Verify ETag conditionally via 0-byte pinned check.
                let obj = ExternalObjectRef {
                    grant_id: grant.grant_id,
                    key: key.to_owned(),
                    pin: pin.clone(),
                };
                self.store.get_range(grant.tenant_id, &obj, 0, 0)?;
                Ok(Some(meta.size))
            }
            (ExternalPin::VersionId(expected), ExternalPin::VersionId(actual)) => {
                if expected == actual {
                    Ok(Some(meta.size))
                } else {
                    // Older pinned version on a versioned bucket: confirm it still exists.
                    let obj = ExternalObjectRef {
                        grant_id: grant.grant_id,
                        key: key.to_owned(),
                        pin: pin.clone(),
                    };
                    self.store.get_range(grant.tenant_id, &obj, 0, 0)?;
                    Ok(None)
                }
            }
            (ExternalPin::VersionId(_), ExternalPin::Etag(_)) => {
                Err(BlobError::ExternalContentChanged {
                    bucket: grant.bucket.clone(),
                    key: key.to_owned(),
                    expected_pin: pin.to_string(),
                })
            }
        }
    }

    fn get_range_pinned(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let obj = ExternalObjectRef {
            grant_id: grant.grant_id,
            key: key.to_owned(),
            pin: pin.clone(),
        };
        self.store.get_range(grant.tenant_id, &obj, offset, len)
    }

    fn head_object(
        &self,
        grant: &BucketMountGrant,
        key: &str,
    ) -> Result<(ExternalObjectRef, ExternalObjectMeta), BlobError> {
        self.store
            .head_and_pin(grant.tenant_id, grant.grant_id, key)
    }

    fn list_objects(
        &self,
        grant: &BucketMountGrant,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<ExternalListPage, BlobError> {
        self.store.list_objects(
            grant.tenant_id,
            grant.grant_id,
            prefix,
            delimiter,
            continuation_token,
            max_keys,
        )
    }

    fn put_object_file(
        &self,
        grant: &BucketMountGrant,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<ExternalObjectRef, BlobError> {
        let mut reader = FileSliceReader {
            file,
            offset,
            remaining: len,
        };
        self.store.put_object_from_reader(
            grant.tenant_id,
            grant.grant_id,
            key,
            &mut reader,
            len,
            &self.multipart_config,
        )
    }

    fn delete_object(&self, grant: &BucketMountGrant, key: &str) -> Result<(), BlobError> {
        self.store
            .delete_object(grant.tenant_id, grant.grant_id, key)
    }
}

/// Bounded positional reader over a [`File`] using `pread(2)` (`FileExt::read_at`) on Unix so the
/// caller's file offset is never mutated and large uploads stream directly without buffering the
/// entire object in memory.
struct FileSliceReader<'a> {
    file: &'a File,
    offset: u64,
    remaining: u64,
}

impl Read for FileSliceReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let to_read = (buf.len() as u64).min(self.remaining) as usize;
        #[cfg(unix)]
        let n = self.file.read_at(&mut buf[..to_read], self.offset)?;
        #[cfg(not(unix))]
        let n = {
            let mut f = self.file;
            f.seek(SeekFrom::Start(self.offset))?;
            f.read(&mut buf[..to_read])?
        };
        self.offset = self.offset.saturating_add(n as u64);
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}
