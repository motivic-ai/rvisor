//! Decoupled cloud-bucket backend trait and in-memory test backend.
//!
//! Defines [`BucketBackend`], consumed by [`super::BucketFs`] and implemented both by
//! [`MemoryBucketBackend`] (for tests) and [`super::PagerBucketBackend`] (for production
//! `rvisor-worker-pager` mounts).

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::sync::RwLock;

use rvisor_kernel_abi::errno::Errno;

/// Immutable content pin returned by a bucket backend for an open object.
///
/// Used on every range read so external overwrites surface `BucketError::ContentChanged`
/// (`Errno::EIO`) rather than delivering torn reads across two object generations.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum BucketPin {
    /// Bucket-versioned object `VersionId`.
    VersionId(String),
    /// Unversioned object strong `ETag`.
    Etag(String),
}

impl fmt::Display for BucketPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionId(v) => write!(f, "version:{v}"),
            Self::Etag(e) => write!(f, "etag:{e}"),
        }
    }
}

/// Metadata for a single cloud-bucket object returned by [`BucketBackend::head_object`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BucketObjectMeta {
    pub key: String,
    pub size: u64,
    pub pin: BucketPin,
    pub last_modified_unix_ms: Option<u64>,
}

/// One object entry returned by [`BucketBackend::list_objects`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BucketListEntry {
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
    pub last_modified_unix_ms: Option<u64>,
}

/// One page of results returned by [`BucketBackend::list_objects`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BucketListPage {
    pub entries: Vec<BucketListEntry>,
    pub common_prefixes: Vec<String>,
    pub next_continuation_token: Option<String>,
    pub is_truncated: bool,
}

/// Cached read-only file descriptor slice resolved by [`BucketBackend::resolve_range`].
///
/// The bytes at file offset `[present_offset .. present_offset + present_len)` of `file`
/// correspond to object byte range `[present_offset .. present_offset + present_len)` of
/// an object whose total byte length is `total_len` (matching
/// `rvisor-worker-pager::ResolvedRange` sparse cache files zero-copy).
#[derive(Debug)]
pub struct ResolvedBucketRange {
    pub file: File,
    pub present_offset: u64,
    pub present_len: u64,
    pub total_len: u64,
}

/// Error returned by [`BucketBackend`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BucketError {
    NotFound(String),
    Unauthorized(String),
    ReadOnly,
    ContentChanged { key: String, expected_pin: String },
    Unsupported(String),
    InvalidArgument(String),
    OutOfBounds { offset: u64, len: u64, total: u64 },
    Io(String),
}

impl BucketError {
    /// Map this backend error to the corresponding Linux [`Errno`].
    pub const fn to_errno(&self) -> Errno {
        match self {
            Self::NotFound(_) => Errno::ENOENT,
            Self::Unauthorized(_) => Errno::EACCES,
            Self::ReadOnly => Errno::EROFS,
            Self::ContentChanged { .. } | Self::Io(_) => Errno::EIO,
            Self::Unsupported(_) => Errno::EOPNOTSUPP,
            Self::InvalidArgument(_) | Self::OutOfBounds { .. } => Errno::EINVAL,
        }
    }
}

impl fmt::Display for BucketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(k) => write!(f, "bucket object not found: {k}"),
            Self::Unauthorized(msg) => write!(f, "bucket access unauthorized: {msg}"),
            Self::ReadOnly => write!(f, "bucket mount is read-only"),
            Self::ContentChanged { key, expected_pin } => {
                write!(f, "bucket object changed: {key} (expected {expected_pin})")
            }
            Self::Unsupported(op) => write!(f, "unsupported bucket operation: {op}"),
            Self::InvalidArgument(msg) => write!(f, "invalid bucket argument: {msg}"),
            Self::OutOfBounds { offset, len, total } => {
                write!(
                    f,
                    "bucket range out of bounds: offset={offset}, len={len}, total={total}"
                )
            }
            Self::Io(msg) => write!(f, "bucket I/O error: {msg}"),
        }
    }
}

impl std::error::Error for BucketError {}

/// Decoupled cloud-bucket backend interface consumed by [`super::BucketFs`].
pub trait BucketBackend: Send + Sync {
    fn head_object(&self, grant_id: u32, key: &str) -> Result<BucketObjectMeta, BucketError>;

    fn list_objects(
        &self,
        grant_id: u32,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<BucketListPage, BucketError>;

    fn resolve_range(
        &self,
        grant_id: u32,
        key: &str,
        pin: &BucketPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBucketRange, BucketError>;

    fn put_object_fd(
        &self,
        grant_id: u32,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<BucketPin, BucketError>;

    fn delete_object(&self, grant_id: u32, key: &str) -> Result<(), BucketError>;
}

// ---------------------------------------------------------------------------
// Portable positional file I/O helpers (zero unsafe)
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub(super) fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(not(unix))]
pub(super) fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read(buf)
}

#[cfg(unix)]
pub(super) fn read_exact_file_at(file: &File, offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut pos = offset;
    while !buf.is_empty() {
        let n = file.read_at(buf, pos)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short read from staging file",
            ));
        }
        pos = pos.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn read_exact_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read_exact(buf)
}

// ---------------------------------------------------------------------------
// MemoryBucketBackend (in-memory test & local development backend)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct StoredObject {
    data: Vec<u8>,
    pin: BucketPin,
    last_modified_unix_ms: u64,
}

/// In-memory [`BucketBackend`] supporting versioned/unversioned pins, range chunking,
/// external mutation hooks (for testing `ContentChanged`), and fault injection.
pub struct MemoryBucketBackend {
    versioned: bool,
    max_resolve_chunk_len: Option<u64>,
    objects: RwLock<BTreeMap<String, StoredObject>>,
    next_gen: AtomicU64,
    clock_ms: AtomicU64,
    fail_puts: AtomicBool,
    head_calls: AtomicU64,
    list_calls: AtomicU64,
    resolve_calls: AtomicU64,
    put_calls: AtomicU64,
    delete_calls: AtomicU64,
}

impl Default for MemoryBucketBackend {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MemoryBucketBackend {
    /// Create a new in-memory bucket backend.
    ///
    /// When `versioned` is `true`, objects receive [`BucketPin::VersionId`] pins;
    /// otherwise they receive [`BucketPin::Etag`] pins.
    pub fn new(versioned: bool) -> Self {
        Self {
            versioned,
            max_resolve_chunk_len: None,
            objects: RwLock::new(BTreeMap::new()),
            next_gen: AtomicU64::new(1),
            clock_ms: AtomicU64::new(1_750_000_000_000),
            fail_puts: AtomicBool::new(false),
            head_calls: AtomicU64::new(0),
            list_calls: AtomicU64::new(0),
            resolve_calls: AtomicU64::new(0),
            put_calls: AtomicU64::new(0),
            delete_calls: AtomicU64::new(0),
        }
    }

    /// Cap the number of bytes returned per [`BucketBackend::resolve_range`] call
    /// so tests can exercise multi-chunk range reads.
    pub fn with_max_resolve_chunk_len(mut self, max_chunk: u64) -> Self {
        self.max_resolve_chunk_len = Some(max_chunk.max(1));
        self
    }

    /// Directly insert or overwrite an object outside VFS (simulating an external writer).
    pub fn put_bytes(&self, key: impl Into<String>, data: impl Into<Vec<u8>>) -> BucketPin {
        let key = key.into();
        let data = data.into();
        let pin = self.next_pin();
        let now = self.clock_ms.fetch_add(1_000, Ordering::Relaxed);
        self.objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                key,
                StoredObject {
                    data,
                    pin: pin.clone(),
                    last_modified_unix_ms: now,
                },
            );
        pin
    }

    /// Read back the current raw bytes of `key`, if present.
    pub fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|o| o.data.clone())
    }

    /// Remove `key` directly outside VFS.
    pub fn remove_bytes(&self, key: &str) -> bool {
        self.objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
            .is_some()
    }

    /// Toggle fault injection on [`BucketBackend::put_object_fd`].
    pub fn set_fail_puts(&self, fail: bool) {
        self.fail_puts.store(fail, Ordering::Release);
    }

    pub fn head_call_count(&self) -> u64 {
        self.head_calls.load(Ordering::Acquire)
    }

    pub fn list_call_count(&self) -> u64 {
        self.list_calls.load(Ordering::Acquire)
    }

    pub fn resolve_call_count(&self) -> u64 {
        self.resolve_calls.load(Ordering::Acquire)
    }

    pub fn put_call_count(&self) -> u64 {
        self.put_calls.load(Ordering::Acquire)
    }

    pub fn delete_call_count(&self) -> u64 {
        self.delete_calls.load(Ordering::Acquire)
    }

    fn next_pin(&self) -> BucketPin {
        let g = self.next_gen.fetch_add(1, Ordering::Relaxed);
        if self.versioned {
            BucketPin::VersionId(format!("v{g}"))
        } else {
            BucketPin::Etag(format!("etag-{g}"))
        }
    }
}

impl BucketBackend for MemoryBucketBackend {
    fn head_object(&self, _grant_id: u32, key: &str) -> Result<BucketObjectMeta, BucketError> {
        self.head_calls.fetch_add(1, Ordering::AcqRel);
        let guard = self.objects.read().unwrap_or_else(|e| e.into_inner());
        let obj = guard
            .get(key)
            .ok_or_else(|| BucketError::NotFound(key.to_owned()))?;
        Ok(BucketObjectMeta {
            key: key.to_owned(),
            size: obj.data.len() as u64,
            pin: obj.pin.clone(),
            last_modified_unix_ms: Some(obj.last_modified_unix_ms),
        })
    }

    fn list_objects(
        &self,
        _grant_id: u32,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<BucketListPage, BucketError> {
        self.list_calls.fetch_add(1, Ordering::AcqRel);
        let start_idx: usize = match continuation_token {
            None => 0,
            Some(tok) => tok
                .parse::<usize>()
                .map_err(|_| BucketError::InvalidArgument(format!("bad token: {tok}")))?,
        };
        let limit = max_keys.map_or(usize::MAX, |m| m as usize);
        let guard = self.objects.read().unwrap_or_else(|e| e.into_inner());

        enum ListItem {
            Entry(BucketListEntry),
            Prefix(String),
        }

        let mut items: Vec<ListItem> = Vec::new();
        let mut seen_prefixes: BTreeSet<String> = BTreeSet::new();

        for (key, obj) in guard.range(prefix.to_owned()..) {
            if !key.starts_with(prefix) {
                break;
            }
            let rest = &key[prefix.len()..];
            if let Some(delim) = delimiter
                && !delim.is_empty()
                && let Some(pos) = rest.find(delim)
            {
                let cp = format!("{prefix}{}", &rest[..pos + delim.len()]);
                if seen_prefixes.insert(cp.clone()) {
                    items.push(ListItem::Prefix(cp));
                }
                continue;
            }
            let etag = match &obj.pin {
                BucketPin::Etag(e) => Some(e.clone()),
                BucketPin::VersionId(v) => Some(v.clone()),
            };
            items.push(ListItem::Entry(BucketListEntry {
                key: key.clone(),
                size: obj.data.len() as u64,
                etag,
                last_modified_unix_ms: Some(obj.last_modified_unix_ms),
            }));
        }

        let total = items.len();
        let end_idx = if limit == usize::MAX {
            total
        } else {
            start_idx.saturating_add(limit).min(total)
        };
        let is_truncated = end_idx < total;
        let next_continuation_token = is_truncated.then(|| end_idx.to_string());

        let mut entries = Vec::new();
        let mut common_prefixes = Vec::new();
        if start_idx < end_idx {
            for item in items.into_iter().skip(start_idx).take(end_idx - start_idx) {
                match item {
                    ListItem::Entry(e) => entries.push(e),
                    ListItem::Prefix(p) => common_prefixes.push(p),
                }
            }
        }

        Ok(BucketListPage {
            entries,
            common_prefixes,
            next_continuation_token,
            is_truncated,
        })
    }

    fn resolve_range(
        &self,
        _grant_id: u32,
        key: &str,
        pin: &BucketPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedBucketRange, BucketError> {
        self.resolve_calls.fetch_add(1, Ordering::AcqRel);
        let guard = self.objects.read().unwrap_or_else(|e| e.into_inner());
        let obj = guard
            .get(key)
            .ok_or_else(|| BucketError::NotFound(key.to_owned()))?;
        if obj.pin != *pin {
            return Err(BucketError::ContentChanged {
                key: key.to_owned(),
                expected_pin: pin.to_string(),
            });
        }
        let total_len = obj.data.len() as u64;
        if offset > total_len {
            return Err(BucketError::OutOfBounds {
                offset,
                len,
                total: total_len,
            });
        }
        let avail = total_len.saturating_sub(offset);
        let mut to_copy = len.min(avail);
        if let Some(cap) = self.max_resolve_chunk_len {
            to_copy = to_copy.min(cap);
        }

        let mut tmp = tempfile::tempfile().map_err(|e| BucketError::Io(e.to_string()))?;
        if to_copy > 0 {
            let start = offset as usize;
            let end = start + to_copy as usize;
            if offset > 0 {
                tmp.seek(SeekFrom::Start(offset))
                    .map_err(|e| BucketError::Io(e.to_string()))?;
            }
            tmp.write_all(&obj.data[start..end])
                .map_err(|e| BucketError::Io(e.to_string()))?;
            tmp.flush().map_err(|e| BucketError::Io(e.to_string()))?;
        }
        Ok(ResolvedBucketRange {
            file: tmp,
            present_offset: offset,
            present_len: to_copy,
            total_len,
        })
    }

    fn put_object_fd(
        &self,
        _grant_id: u32,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<BucketPin, BucketError> {
        self.put_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_puts.load(Ordering::Acquire) {
            return Err(BucketError::Io("injected put failure".to_owned()));
        }
        let len_usize = usize::try_from(len)
            .map_err(|_| BucketError::InvalidArgument(format!("object too large: {len}")))?;
        let mut buf = vec![0u8; len_usize];
        if len_usize > 0 {
            read_exact_file_at(file, offset, &mut buf)
                .map_err(|e| BucketError::Io(e.to_string()))?;
        }
        Ok(self.put_bytes(key.to_owned(), buf))
    }

    fn delete_object(&self, _grant_id: u32, key: &str) -> Result<(), BucketError> {
        self.delete_calls.fetch_add(1, Ordering::AcqRel);
        let removed = self
            .objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        if removed.is_none() {
            return Err(BucketError::NotFound(key.to_owned()));
        }
        Ok(())
    }
}
