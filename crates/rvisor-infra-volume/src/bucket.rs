//! External object-storage bucket abstraction for lazy bucket-backed volumes (`V5`).
//!
//! Objects imported from versioned buckets are pinned by `ExternalPin::VersionId`; objects
//! imported from unversioned buckets are pinned by `ExternalPin::ETag`. Any ranged read whose
//! pin no longer matches the stored object fails with [`VolumeError::ExternalPinMismatch`]
//! instead of returning torn data.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use rvisor_blob::{hash_data, hex_encode};

use crate::error::VolumeError;
use crate::proto::ExternalPin;

/// Metadata for a single object discovered while listing an external bucket prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExternalObjectMeta {
    pub key: String,
    pub size: u64,
    pub pin: ExternalPin,
    pub mtime_unix_ms: u64,
}

/// External object-storage backend consumed by bucket-backed volume import and safe export.
pub trait ExternalObjectStore: Send + Sync {
    /// List objects under `(bucket, prefix)` sorted deterministically by key.
    fn list_prefix(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<ExternalObjectMeta>, VolumeError>;

    /// Read `[offset, offset + len)` from `(bucket, key)` strictly verifying `pin`.
    ///
    /// If the object was overwritten and no longer matches `pin`, MUST return
    /// [`VolumeError::ExternalPinMismatch`] (never torn bytes).
    fn get_range_pinned(
        &self,
        bucket: &str,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError>;

    /// Write or overwrite `(bucket, key)` with `data`, returning its new [`ExternalPin`].
    fn put_object(
        &self,
        bucket: &str,
        key: &str,
        data: &[u8],
        mtime_unix_ms: u64,
    ) -> Result<ExternalPin, VolumeError>;
}

#[derive(Clone, Debug)]
struct StoredVersion {
    pin: ExternalPin,
    data: Vec<u8>,
    mtime_unix_ms: u64,
}

#[derive(Clone, Debug)]
struct BucketState {
    versioned: bool,
    next_version_seq: u64,
    /// Current latest object per key.
    current: BTreeMap<String, StoredVersion>,
    /// Historical versions per `(key, version_id)` when `versioned == true`.
    history: HashMap<(String, String), StoredVersion>,
}

impl BucketState {
    fn new(versioned: bool) -> Self {
        Self {
            versioned,
            next_version_seq: 1,
            current: BTreeMap::new(),
            history: HashMap::new(),
        }
    }
}

/// Thread-safe in-memory [`ExternalObjectStore`] supporting both versioned buckets (immutable
/// `VersionId` pins) and unversioned buckets (`ETag` pins that fail on overwrite).
#[derive(Debug, Default)]
pub struct InMemoryBucketStore {
    buckets: Mutex<BTreeMap<String, BucketState>>,
}

impl InMemoryBucketStore {
    /// Create an empty [`InMemoryBucketStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Create or configure a bucket with explicit versioning mode.
    pub fn create_bucket(&self, bucket: impl Into<String>, versioned: bool) {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(bucket.into())
            .or_insert_with(|| BucketState::new(versioned));
    }

    /// Return the current object bytes and pin for `(bucket, key)`, if present.
    pub fn get_current(&self, bucket: &str, key: &str) -> Option<(Vec<u8>, ExternalPin)> {
        let guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(bucket)
            .and_then(|b| b.current.get(key))
            .map(|v| (v.data.clone(), v.pin.clone()))
    }
}

impl ExternalObjectStore for InMemoryBucketStore {
    fn list_prefix(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<ExternalObjectMeta>, VolumeError> {
        let guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(b) = guard.get(bucket) else {
            return Err(VolumeError::ExternalStore(format!(
                "bucket not found: {bucket}"
            )));
        };

        let mut out = Vec::new();
        for (key, ver) in &b.current {
            if key.starts_with(prefix) {
                out.push(ExternalObjectMeta {
                    key: key.clone(),
                    size: ver.data.len() as u64,
                    pin: ver.pin.clone(),
                    mtime_unix_ms: ver.mtime_unix_ms,
                });
            }
        }
        Ok(out)
    }

    fn get_range_pinned(
        &self,
        bucket: &str,
        key: &str,
        pin: &ExternalPin,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, VolumeError> {
        let guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let Some(b) = guard.get(bucket) else {
            return Err(VolumeError::ExternalStore(format!(
                "bucket not found: {bucket}"
            )));
        };

        let stored = match pin {
            ExternalPin::VersionId(vid) if b.versioned => b
                .history
                .get(&(key.to_owned(), vid.clone()))
                .ok_or_else(|| VolumeError::ExternalPinMismatch {
                    bucket: bucket.to_owned(),
                    key: key.to_owned(),
                    expected: vid.clone(),
                    actual: b.current.get(key).map(|v| v.pin.as_str().to_owned()),
                })?,
            _ => {
                let current =
                    b.current
                        .get(key)
                        .ok_or_else(|| VolumeError::ExternalPinMismatch {
                            bucket: bucket.to_owned(),
                            key: key.to_owned(),
                            expected: pin.as_str().to_owned(),
                            actual: None,
                        })?;
                if &current.pin != pin {
                    return Err(VolumeError::ExternalPinMismatch {
                        bucket: bucket.to_owned(),
                        key: key.to_owned(),
                        expected: pin.as_str().to_owned(),
                        actual: Some(current.pin.as_str().to_owned()),
                    });
                }
                current
            }
        };

        let end = offset
            .checked_add(len)
            .ok_or_else(|| VolumeError::InvalidArgument("external object range overflow".into()))?;
        if end > stored.data.len() as u64 {
            return Err(VolumeError::InvalidArgument(format!(
                "external range [{offset}, {end}) out of bounds for {bucket}/{key} (len {})",
                stored.data.len()
            )));
        }
        Ok(stored.data[offset as usize..end as usize].to_vec())
    }

    fn put_object(
        &self,
        bucket: &str,
        key: &str,
        data: &[u8],
        mtime_unix_ms: u64,
    ) -> Result<ExternalPin, VolumeError> {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let b = guard
            .entry(bucket.to_owned())
            .or_insert_with(|| BucketState::new(false));

        let pin = if b.versioned {
            let seq = b.next_version_seq;
            b.next_version_seq = b.next_version_seq.saturating_add(1);
            ExternalPin::VersionId(format!("v{seq}"))
        } else {
            let id = hash_data(data);
            ExternalPin::ETag(format!("\"{}\"", hex_encode(&id.digest)))
        };

        let ver = StoredVersion {
            pin: pin.clone(),
            data: data.to_vec(),
            mtime_unix_ms,
        };
        if let ExternalPin::VersionId(vid) = &pin {
            b.history.insert((key.to_owned(), vid.clone()), ver.clone());
        }
        b.current.insert(key.to_owned(), ver);
        Ok(pin)
    }
}
