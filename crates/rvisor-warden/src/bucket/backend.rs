#![forbid(unsafe_code)]

//! [`BucketBackend`] implementation wired over [`WardenPagerBlobStore`].

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};

use rvisor_blob::{
    BlobError, ExternalListEntry, ExternalListPage, ExternalObjectMeta, ExternalPin,
};
use rvisor_warden_volume::{
    BucketBackend, BucketError, BucketListEntry, BucketListPage, BucketObjectMeta, BucketPin,
    ResolvedBucketRange,
};
use rvisor_worker_pager::{ErrorCode, PagerError, ResolvedRange};

use crate::pager_session::WardenPagerBlobStore;

/// Upper bound on cached `(grant_id, key, pin) -> size` entries used to clamp
/// oversized read requests before calling `PagerClient::resolve_external`.
const MAX_KNOWN_SIZE_ENTRIES: usize = 4096;

/// [`BucketBackend`] backed by a sandbox's reconnect-aware [`WardenPagerBlobStore`].
#[derive(Debug)]
pub struct PagerBucketBackend {
    pager: Arc<WardenPagerBlobStore>,
    known_sizes: Mutex<HashMap<(u32, String, BucketPin), u64>>,
}

impl PagerBucketBackend {
    /// Wrap `pager` as a [`BucketBackend`] for `BucketFs`.
    pub fn new(pager: Arc<WardenPagerBlobStore>) -> Self {
        Self {
            pager,
            known_sizes: Mutex::new(HashMap::new()),
        }
    }

    fn record_size(&self, grant_id: u32, key: &str, pin: &BucketPin, size: u64) {
        let mut guard = self.known_sizes.lock().unwrap_or_else(|e| e.into_inner());
        let cache_key = (grant_id, key.to_owned(), pin.clone());
        if guard.len() >= MAX_KNOWN_SIZE_ENTRIES && !guard.contains_key(&cache_key) {
            guard.clear();
        }
        guard.insert(cache_key, size);
    }

    fn lookup_size(&self, grant_id: u32, key: &str, pin: &BucketPin) -> Option<u64> {
        self.known_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(grant_id, key.to_owned(), pin.clone()))
            .copied()
    }

    fn purge_key_sizes(&self, grant_id: u32, key: &str) {
        self.known_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(gid, k, _), _| !(*gid == grant_id && k == key));
    }
}

impl BucketBackend for PagerBucketBackend {
    fn head_object(&self, grant_id: u32, key: &str) -> Result<BucketObjectMeta, BucketError> {
        let meta: ExternalObjectMeta = self
            .pager
            .head_external(grant_id, key)
            .map_err(|err| map_pager_error(err, key, None))?;
        let pin = external_pin_to_bucket_pin(meta.pin);
        self.record_size(grant_id, key, &pin, meta.size);
        Ok(BucketObjectMeta {
            key: key.to_owned(),
            size: meta.size,
            pin,
            last_modified_unix_ms: meta.last_modified_unix_ms,
        })
    }

    fn list_objects(
        &self,
        grant_id: u32,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<BucketListPage, BucketError> {
        let page: ExternalListPage = self
            .pager
            .list_external(grant_id, prefix, delimiter, continuation_token, max_keys)
            .map_err(|err| map_pager_error(err, prefix, None))?;
        Ok(external_list_page_to_bucket_page(page))
    }

    fn resolve_range(
        &self,
        grant_id: u32,
        key: &str,
        pin: &BucketPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBucketRange, BucketError> {
        let ext_pin = bucket_pin_to_external_pin(pin);
        let cached_total = self.lookup_size(grant_id, key, pin);
        let request_len = match cached_total {
            Some(total) if offset <= total => len.min(total - offset),
            _ => len,
        };

        let resolved =
            match self
                .pager
                .resolve_external(grant_id, key, ext_pin.clone(), offset, request_len)
            {
                Ok(resolved) => resolved,
                Err(err) if cached_total.is_none() && is_out_of_bounds_error(&err) => {
                    // `BucketFs` may pass a guest read buffer larger than the remaining bytes in
                    // the object, whereas `PagerDaemon::resolve_external` requires
                    // `offset + len <= total_len`. Resolve the exact size once and clamp.
                    let head = self
                        .pager
                        .head_external(grant_id, key)
                        .map_err(|e| map_pager_error(e, key, Some(pin)))?;
                    let head_pin = external_pin_to_bucket_pin(head.pin);
                    if head_pin != *pin {
                        return Err(BucketError::ContentChanged {
                            key: key.to_owned(),
                            expected_pin: pin.to_string(),
                        });
                    }
                    self.record_size(grant_id, key, pin, head.size);
                    if offset > head.size {
                        return Err(BucketError::OutOfBounds {
                            offset,
                            len,
                            total: head.size,
                        });
                    }
                    let clamped = len.min(head.size - offset);
                    self.pager
                        .resolve_external(grant_id, key, ext_pin, offset, clamped)
                        .map_err(|e| map_pager_error(e, key, Some(pin)))?
                }
                Err(err) => return Err(map_pager_error(err, key, Some(pin))),
            };

        // Do NOT overwrite `known_sizes` from `resolved.total_len`: on a versioned bucket,
        // `ExternalCache::resolve` returns a partial `total_len` (`offset + bytes.len()`) when
        // reading a non-latest pinned `VersionId` after an external overwrite. Exact sizes come
        // solely from `head_object`, `put_object_fd`, and the `OutOfBounds` `head_external`
        // fallback above.
        let known_total = self.lookup_size(grant_id, key, pin);
        convert_resolved_range(resolved, offset, known_total)
    }

    fn put_object_fd(
        &self,
        grant_id: u32,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<BucketPin, BucketError> {
        let pin = self
            .pager
            .put_external_fd(grant_id, key, file.as_fd(), offset, len)
            .map_err(|err| map_pager_error(err, key, None))?;
        let bucket_pin = external_pin_to_bucket_pin(pin);
        self.record_size(grant_id, key, &bucket_pin, len);
        Ok(bucket_pin)
    }

    fn delete_object(&self, grant_id: u32, key: &str) -> Result<(), BucketError> {
        self.pager
            .delete_external(grant_id, key)
            .map_err(|err| map_pager_error(err, key, None))?;
        self.purge_key_sizes(grant_id, key);
        Ok(())
    }
}

/// Convert a sparse cache [`ResolvedRange`] returned by `PagerDaemon` into a
/// [`ResolvedBucketRange`] for `BucketFs`.
///
/// `PagerDaemon`'s `ExternalCache` populates bytes for `[present_offset .. present_offset + present_len)`
/// at file offset `present_offset` inside the sparse cache file, whereas `BucketFs` reads
/// `resolved.file` at `cur_off - resolved.present_offset`. Reporting `present_offset = 0` and
/// `present_len = present_offset + present_len` lets `BucketFs` read directly at file offset
/// `cur_off` with zero copies while staying strictly within the fetched range.
pub(crate) fn convert_resolved_range(
    resolved: ResolvedRange,
    requested_offset: u64,
    known_total_len: Option<u64>,
) -> Result<ResolvedBucketRange, BucketError> {
    let total_len =
        known_total_len.map_or(resolved.total_len, |known| known.max(resolved.total_len));
    if resolved.present_len == 0 {
        return Ok(ResolvedBucketRange {
            file: resolved.file,
            present_offset: 0,
            present_len: 0,
            total_len,
        });
    }
    let present_end = resolved
        .present_offset
        .checked_add(resolved.present_len)
        .ok_or_else(|| BucketError::Io("resolved range overflow".into()))?;
    if requested_offset < resolved.present_offset || requested_offset >= present_end {
        return Err(BucketError::Io(format!(
            "pager resolved range [{}..{}) does not cover requested offset {requested_offset}",
            resolved.present_offset, present_end
        )));
    }
    Ok(ResolvedBucketRange {
        file: resolved.file,
        present_offset: 0,
        present_len: present_end,
        total_len,
    })
}

fn is_out_of_bounds_error(err: &PagerError) -> bool {
    matches!(
        err,
        PagerError::OutOfBounds { .. }
            | PagerError::Remote {
                code: ErrorCode::OutOfBounds,
                ..
            }
            | PagerError::Blob(BlobError::OutOfBounds { .. })
    )
}

pub(crate) fn external_pin_to_bucket_pin(pin: ExternalPin) -> BucketPin {
    match pin {
        ExternalPin::VersionId(v) => BucketPin::VersionId(v),
        ExternalPin::Etag(e) => BucketPin::Etag(e),
    }
}

pub(crate) fn bucket_pin_to_external_pin(pin: &BucketPin) -> ExternalPin {
    match pin {
        BucketPin::VersionId(v) => ExternalPin::VersionId(v.clone()),
        BucketPin::Etag(e) => ExternalPin::Etag(e.clone()),
    }
}

fn external_list_page_to_bucket_page(page: ExternalListPage) -> BucketListPage {
    BucketListPage {
        entries: page
            .entries
            .into_iter()
            .map(|e: ExternalListEntry| BucketListEntry {
                key: e.key,
                size: e.size,
                etag: e.etag,
                last_modified_unix_ms: e.last_modified_unix_ms,
            })
            .collect(),
        common_prefixes: page.common_prefixes,
        next_continuation_token: page.next_continuation_token,
        is_truncated: page.is_truncated,
    }
}

/// Map a [`PagerError`] to the corresponding [`BucketError`].
pub(crate) fn map_pager_error(
    err: PagerError,
    key: &str,
    expected_pin: Option<&BucketPin>,
) -> BucketError {
    match err {
        PagerError::NotFound(msg)
        | PagerError::Remote {
            code: ErrorCode::NotFound,
            message: msg,
        } => BucketError::NotFound(msg),
        PagerError::Unauthorized(msg)
        | PagerError::Remote {
            code: ErrorCode::Unauthorized,
            message: msg,
        } => BucketError::Unauthorized(msg),
        PagerError::ExternalContentChanged(_)
        | PagerError::Remote {
            code: ErrorCode::ExternalContentChanged,
            ..
        } => BucketError::ContentChanged {
            key: key.to_owned(),
            expected_pin: expected_pin.map_or_else(String::new, ToString::to_string),
        },
        PagerError::OutOfBounds { offset, len, total } => {
            BucketError::OutOfBounds { offset, len, total }
        }
        PagerError::Remote {
            code: ErrorCode::OutOfBounds,
            ..
        } => BucketError::OutOfBounds {
            offset: 0,
            len: 0,
            total: 0,
        },
        PagerError::InvalidRequest(msg)
        | PagerError::InvalidConfig(msg)
        | PagerError::Remote {
            code: ErrorCode::InvalidRequest,
            message: msg,
        } => BucketError::InvalidArgument(msg),
        PagerError::Blob(blob_err) => match blob_err {
            BlobError::ExternalNotFound { .. } | BlobError::NotFound(_) => {
                BucketError::NotFound(blob_err.to_string())
            }
            BlobError::Unauthorized(msg) => BucketError::Unauthorized(msg),
            BlobError::ExternalContentChanged {
                key: blob_key,
                expected_pin: ep,
                ..
            } => BucketError::ContentChanged {
                key: blob_key,
                expected_pin: ep,
            },
            BlobError::OutOfBounds { offset, len, total } => {
                BucketError::OutOfBounds { offset, len, total }
            }
            other => BucketError::Io(other.to_string()),
        },
        other => BucketError::Io(other.to_string()),
    }
}
